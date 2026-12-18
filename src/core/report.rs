use super::*;

impl Engine {
    /// Самый старый и самый новый снимок копии по журналу (ФТ-129).
    pub(super) fn snapshot_range(&self) -> (String, String) {
        let journal = self.journal.lock().unwrap();
        let mut oldest = String::new();
        let mut newest = String::new();
        for entry in journal.values() {
            if entry.snapshot.len() < 8 {
                continue;
            }
            if oldest.is_empty() || entry.snapshot < oldest {
                oldest = entry.snapshot.clone();
            }
            if newest.is_empty() || entry.snapshot > newest {
                newest = entry.snapshot.clone();
            }
        }
        (stamp_readable(&oldest), stamp_readable(&newest))
    }

    /// Сколько файлов копии старше трёх лет и их доля в процентах (ФТ-129).
    /// Счётчики кодировок за весь прогон: накопленное плюс текущая сборка.
    pub(super) fn enc_totals(&self) -> HashMap<&'static str, usize> {
        let mut out = self.enc_total.lock().map(|m| m.clone()).unwrap_or_default();
        if let Ok(current) = self.enc_stats.lock() {
            for (label, count) in current.iter() {
                *out.entry(label).or_insert(0) += *count;
            }
        }
        out
    }

    pub(super) fn old_share(&self, years: u32) -> (usize, usize) {
        let journal = self.journal.lock().unwrap();
        let mut old = 0usize;
        let mut total = 0usize;
        for entry in journal.values() {
            if entry.snapshot.len() < 8 {
                continue;
            }
            total += 1;
            if stamp_age_days(&entry.snapshot).is_some_and(|days| days > years * 365) {
                old += 1;
            }
        }
        (old, total)
    }

    /// «windows-1251: 120, koi8-r: 2» — для журнала и отчёта.
    /// HTML-фрагмент про перекодировку (пустая строка, если конвертировать не пришлось).
    pub(super) fn report_encodings(&self) -> String {
        let summary = self.enc_summary();
        if summary.is_empty() {
            return String::new();
        }
        let label = crate::tr::pick(
            "Перекодировано в UTF-8".to_string(),
            "Converted to UTF-8".to_string(),
        );
        format!("<tr><td>{label}</td><td class=\"n\">{summary}</td></tr>")
    }

    pub(super) fn enc_summary(&self) -> String {
        let stats = self.enc_totals();
        let mut pairs: Vec<(&&'static str, &usize)> = stats.iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(a.1));
        pairs
            .iter()
            .map(|(label, count)| format!("{label}: {count}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    // ------------------------------------------------------------ report
    pub(super) fn report(&self, stats: Stats) -> Result<PathBuf, String> {
        if self.shared.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let types = self.shared.types.lock().unwrap().as_array();
        let mut rows = String::new();
        for (name, ok, total) in types {
            let share = if total > 0 {
                100.0 * ok as f32 / total as f32
            } else {
                0.0
            };
            rows.push_str(&format!(
                "<tr><td>{}</td><td class='n'>{ok}</td><td class='n'>{total}</td><td class='n'>{share:.0}%</td></tr>",
                label(name)
            ));
        }
        let ok = self.shared.counters.ok.load(Ordering::Relaxed);
        let total = self.items.len();
        // объём считаем по готовой копии: при докачке счётчик сессии показал бы
        // только докачанные файлы
        let site_list = self.site_list();
        let bytes: u64 = site_list
            .iter()
            .filter_map(|f| fs::metadata(long_path(f)).ok())
            .map(|m| m.len())
            .sum();
        // Адресов в инвентаре может быть больше, чем файлов: разные адреса
        // (варианты с параметрами, повторы адреса) ведут на один файл (ОШ-6).
        let site_files = site_list.len();
        let mirror_files = self.mirror_list().len();
        let unique_paths = self
            .items
            .iter()
            .map(|i| i.path.as_str())
            .collect::<HashSet<&str>>()
            .len();
        let tr2 = |ru: &str, en: &str| crate::tr::pick(ru.to_string(), en.to_string());
        let (oldest, newest) = self.snapshot_range();
        let (old_n, old_total) = self.old_share(3);
        let old_pct = 100.0 * old_n as f32 / old_total.max(1) as f32;
        // Копия не может быть свежее архива: если больше половины файлов старше трёх лет,
        // это надо сказать прямо, а не прятать в таблице (ФТ-129).
        let mut warns: Vec<String> = Vec::new();
        if old_total > 0 && old_n * 2 > old_total {
            warns.push(tr2(
                &format!(
                    "Больше половины файлов копии старше трёх лет ({old_n} из {old_total}): архив не содержит более свежих снимков этих адресов."
                ),
                &format!(
                    "More than half of the copy is older than three years ({old_n} of {old_total}): the archive holds no fresher snapshots for these addresses."
                ),
            ));
        }
        let has_css = site_list.iter().any(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("css"))
        });
        if !has_css && stats.pages > 0 && stats.broken > 0 {
            warns.push(tr2(
                "Внимание: в копии нет ни одного CSS-файла, страницы могут отображаться без оформления (проверьте --include-host для CDN-поддомена или увеличьте --rescue-budget).",
                "Warning: the copy has no CSS files; pages may render unstyled (check --include-host for a CDN subdomain or increase --rescue-budget).",
            ));
        }
        let fresh_warn = warns.join("<br>");
        let gunzip_ok = self.shared.counters.gunzipped.load(Ordering::Relaxed)
            + self.build_gunzipped.load(Ordering::Relaxed);
        let gunzip_bad = self.shared.counters.gunzip_failed.load(Ordering::Relaxed)
            + self.build_gunzip_failed.load(Ordering::Relaxed);
        let mismatched = self.shared.counters.mismatched.load(Ordering::Relaxed)
            + self.build_mismatched.load(Ordering::Relaxed);
        let min_built = self.minifier_built.load(Ordering::Relaxed);
        let doc = REPORT_TMPL
            .replace("{{lang}}", if crate::tr::is_english() { "en" } else { "ru" })
            .replace("{{t_title}}", &tr2("Отчёт:", "Report:"))
            .replace("{{t_h1}}", &tr2("Копия сайта:", "Copy of"))
            .replace("{{t_sub}}", &tr2("Отчёт о покрытии архива", "Archive coverage report"))
            .replace("{{t_downloaded}}", &tr2("Скачано", "Downloaded"))
            .replace("{{t_coverage}}", &tr2("Покрытие", "Coverage"))
            .replace("{{t_size}}", &tr2("Объём", "Size"))
            .replace("{{t_pages}}", &tr2("Страниц", "Pages"))
            .replace("{{t_files}}", &tr2("Файлов в копии", "Files in copy"))
            .replace("{{t_mirror}}", &tr2("Файлов в зеркале", "Files in mirror"))
            .replace("{{t_unique}}", &tr2("Уникальных путей в инвентаре", "Unique paths in inventory"))
            .replace("{{t_foreign}}", &tr2("Под видом страницы не страница", "Not a page behind a page name"))
            .replace(
                "{{t_files_note}}",
                &tr2(
                    "Скачанных адресов может быть больше, чем файлов: разные адреса (варианты с параметрами) ведут на один файл. В готовую копию попадают файлы, на которые ссылаются страницы; остальные остаются в папке mirror.",
                    "There can be more downloaded addresses than files: different addresses (query variants) lead to one file. The copy gets the files that pages reference; the rest stay in the mirror folder.",
                ),
            )
            .replace("{{unit_mb}}", &tr2("МБ", "MB"))
            .replace("{{t_types}}", &tr2("По типам файлов", "By file type"))
            .replace("{{t_type}}", &tr2("Тип", "Type"))
            .replace("{{t_total}}", &tr2("Всего", "Total"))
            .replace("{{t_share}}", &tr2("Доля", "Share"))
            .replace("{{t_integrity}}", &tr2("Целостность", "Integrity"))
            .replace("{{t_refs}}", &tr2("Внутренних ссылок", "Internal links"))
            .replace("{{t_broken}}", &tr2("Битых ссылок", "Broken links"))
            .replace("{{t_broken_note}}", &tr2("(нет в копии)", "(missing from copy)"))
            .replace("{{t_404}}", &tr2("Отказов 404 при загрузке", "404 responses on download"))
            .replace("{{t_errors}}", &tr2("Ошибок загрузки", "Download errors"))
            .replace(
                "{{t_footer}}",
                &tr2(
                    &format!(
                        "Статическая копия: корзина, вход и AJAX исходного сайта не работают. Откройте кнопкой «Открыть копию» в программе или командой: site-restorer --serve \"{}\"",
                        show_path(&self.out.join("site"))
                    ),
                    &format!(
                        "Static copy: the original cart, sign-in and AJAX do not work. Open via the 'Open copy' button or run: site-restorer --serve \"{}\"",
                        show_path(&self.out.join("site"))
                    ),
                ),
            )
            .replace("{{host}}", &self.host)
            .replace("{{ok}}", &ok.to_string())
            .replace("{{total}}", &total.to_string())
            .replace(
                "{{pct}}",
                &format!("{:.1}", 100.0 * ok as f32 / total.max(1) as f32),
            )
            .replace("{{mb}}", &format!("{:.1}", bytes as f64 / 1_048_576.0))
            .replace("{{pages}}", &stats.pages.to_string())
            .replace("{{site_files}}", &site_files.to_string())
            .replace("{{mirror_files}}", &mirror_files.to_string())
            .replace("{{unique_paths}}", &unique_paths.to_string())
            .replace("{{foreign}}", &stats.foreign.to_string())
            .replace("{{refs}}", &stats.refs.to_string())
            .replace("{{broken}}", &stats.broken.to_string())
            .replace(
                "{{missing}}",
                &self
                    .shared
                    .counters
                    .missing
                    .load(Ordering::Relaxed)
                    .to_string(),
            )
            .replace(
                "{{errors}}",
                &self
                    .shared
                    .counters
                    .errors
                    .load(Ordering::Relaxed)
                    .to_string(),
            )
            .replace("{{rows}}", &rows)
            .replace("{{t_snap_new}}", &tr2("Самый новый снимок", "Newest snapshot"))
            .replace("{{t_snap_old}}", &tr2("Самый старый снимок", "Oldest snapshot"))
            .replace("{{t_snap_range}}", &tr2("Годы снимков", "Snapshot years"))
            .replace(
                "{{t_archive}}",
                &tr2("Схема доступа к архиву", "Archive access scheme"),
            )
            .replace(
                "{{t_unreadable}}",
                &tr2("Каталогов не прочитано", "Directories not read"),
            )
            .replace("{{unreadable}}", &{
                let cnt = self.shared.counters.unreadable.load(Ordering::Relaxed);
                let details = self
                    .unreadable_paths
                    .lock()
                    .map(|l| l.clone())
                    .unwrap_or_default();
                if cnt == 0 || details.is_empty() {
                    cnt.to_string()
                } else {
                    let escaped: Vec<String> = details.iter().map(|s| html_escape(s)).collect();
                    format!("{cnt} ({})", escaped.join("; "))
                }
            })
            .replace(
                "{{archive}}",
                &format!(
                    "{} · {} {}",
                    self.shared.archive_scheme(),
                    self.shared.archive_requests(),
                    tr2("запросов", "requests")
                ),
            )
            .replace("{{t_old}}", &tr2("Файлов старше трёх лет", "Files older than three years"))
            .replace("{{t_fallbacks}}", &tr2("Добрано к старым снимкам", "Fell back to older snapshots"))
            .replace("{{t_no_snapshot}}", &tr2("Без пригодного снимка", "No usable snapshot"))
            .replace("{{t_collisions}}", &tr2("Перезаписей путей", "Path collisions"))
            .replace("{{t_rescued}}", &tr2("Добрано по ссылкам", "Rescued by links"))
            .replace(
                "{{t_shared}}",
                &tr2("Взято ссылкой на дубль", "Linked to a duplicate"),
            )
            .replace(
                "{{t_left}}",
                &tr2("Адресов оставлено (нет в копии)", "Links left absolute (not in copy)"),
            )
            .replace("{{t_build}}", &tr2("Сборка", "Build"))
            .replace(
                "{{build}}",
                &format!(
                    "site-restorer {} · CPU: {}",
                    crate::APP_VERSION,
                    crate::isa::describe()
                ),
            )
            .replace("{{t_index}}", &tr2("Полнота индекса", "Index completeness"))
            .replace("{{t_index_total}}", &tr2("Адресов в индексе", "Addresses in the index"))
            .replace("{{t_index_pages}}", &tr2("Страниц индекса обойдено", "Index pages walked"))
            .replace("{{t_index_state}}", &tr2("Состояние индекса", "Index state"))
            .replace(
                "{{t_index_skipped}}",
                &tr2("Пропущено по лимиту", "Skipped by the limit"),
            )
            .replace("{{t_added_live}}", &tr2("Добрано при загрузке", "Added while downloading"))
            .replace("{{t_added_build}}", &tr2("Добрано при сборке", "Added while building"))
            .replace("{{t_sum_check}}", &tr2("Сверка категорий", "Category check"))
            .replace("{{left}}", &{
                let all_left = self.left_total + self.shared.counters.left.load(Ordering::Relaxed);
                let sc_left = self.script_left_total
                    + self.shared.counters.script_left.load(Ordering::Relaxed);
                let skipped_txt = self.text_skipped.load(Ordering::Relaxed);
                let mut s = if sc_left > 0 {
                    format!(
                        "{all_left} ({} {sc_left})",
                        tr2("в скриптах:", "in scripts:")
                    )
                } else {
                    all_left.to_string()
                };
                if skipped_txt > 0 {
                    s.push_str(&format!(
                        " · {} {skipped_txt}",
                        tr2("текст > предела:", "text > limit:")
                    ));
                }
                s
            })
            .replace("{{index_total}}", &self.index_total.to_string())
            .replace(
                "{{index_pages}}",
                &if self.index_expected_pages > self.index_pages {
                    format!(
                        "{} {}",
                        self.index_pages,
                        tr2(
                            &format!("из {}", self.index_expected_pages),
                            &format!("of {}", self.index_expected_pages)
                        )
                    )
                } else {
                    self.index_pages.to_string()
                },
            )
            .replace("{{t_serve_title}}", &tr2("Как открыть копию", "How to open the copy"))
            .replace(
                "{{serve_cmd}}",
                &html_escape(&format!("site-restorer --serve \"{}\"", show_path(&self.out))),
            )
            .replace(
                "{{t_serve_note}}",
                &tr2(
                    "Нажмите «Открыть копию» в окне программы или выполните команду в консоли (внешний сервер не нужен):",
                    "Click 'Open copy' in the app window or run in a terminal (no external server needed):",
                ),
            )
            .replace("{{t_gunzipped}}", &tr2("Распаковано сжатых файлов", "Decompressed gzip files"))
            .replace(
                "{{gunzipped}}",
                &if gunzip_bad > 0 {
                    tr2(
                        &format!("{gunzip_ok} (не удалось: {gunzip_bad})"),
                        &format!("{gunzip_ok} (failed: {gunzip_bad})"),
                    )
                } else {
                    gunzip_ok.to_string()
                },
            )
            .replace(
                "{{t_mismatched}}",
                &tr2("Подменено содержимое ресурсов", "Mismatched resource content"),
            )
            .replace("{{mismatched}}", &mismatched.to_string())
            .replace(
                "{{t_minifier}}",
                &tr2("Собрано бандлов минификатора", "Minifier bundles assembled"),
            )
            .replace("{{minifier}}", &min_built.to_string())
            .replace(
                "{{index_state}}",
                &if self.inv_failed {
                    tr2("не получен", "failed")
                } else if self.index_truncated {
                    tr2("обрезан", "truncated")
                } else {
                    tr2("полон", "complete")
                },
            )
            .replace("{{limit_skipped}}", &self.limit_skipped.to_string())
            .replace(
                "{{added_live}}",
                &self.shared.counters.added_live.load(Ordering::Relaxed).to_string(),
            )
            .replace("{{added_build}}", &self.added_build.to_string())
            .replace(
                "{{sum_check}}",
                &{
                    // Сумма категорий обязана сходиться с числом адресов (ФТ-154).
                    // Сумма категорий сверяется с числом адресов ИНДЕКСА: items уже
                    // усечён --limit, поэтому при лимите сверка с ним всегда «N из N».
                    let ok = self.shared.counters.ok.load(Ordering::Relaxed);
                    let missing = self.shared.counters.missing.load(Ordering::Relaxed);
                    let errors = self.shared.counters.errors.load(Ordering::Relaxed);
                    let skipped = self.limit_skipped;
                    let sum = ok + missing + errors + skipped;
                    tr2(
                        &format!(
                            "{sum} из {} (скачано {ok}, пропущено {missing}, ошибок {errors}, по лимиту {skipped})",
                            self.index_total
                        ),
                        &format!(
                            "{sum} of {} (saved {ok}, missing {missing}, errors {errors}, over limit {skipped})",
                            self.index_total
                        ),
                    )
                },
            )
            .replace("{{t_snapshot}}", &tr2("Снимки", "Snapshots"))
            .replace("{{t_fresh}}", &tr2("Свежесть копии", "Copy freshness"))
            .replace("{{snap_new}}", &newest)
            .replace("{{snap_old}}", &oldest)
            .replace("{{snap_range}}", &format!("{oldest} — {newest}"))
            .replace("{{old_files}}", &format!("{old_n} ({old_pct:.0}%)"))
            .replace(
                "{{fallbacks}}",
                &self
                    .shared
                    .counters
                    .fallbacks
                    .load(Ordering::Relaxed)
                    .to_string(),
            )
            .replace(
                "{{no_snapshot}}",
                &self
                    .shared
                    .counters
                    .no_snapshot
                    .load(Ordering::Relaxed)
                    .to_string(),
            )
            .replace(
                "{{shared}}",
                &self
                    .shared
                    .counters
                    .shared
                    .load(Ordering::Relaxed)
                    .to_string(),
            )
            .replace(
                "{{collisions}}",
                &self
                    .shared
                    .counters
                    .collisions
                    .load(Ordering::Relaxed)
                    .to_string(),
            )
            .replace("{{rescued}}", &self.rescued.load(Ordering::Relaxed).to_string())
            .replace("{{fresh_warn}}", &fresh_warn)
            .replace("{{encodings}}", &self.report_encodings());
        let path = self.output_file(2, self.out.join("report.html"));
        fs::write(long_path(&path), doc).map_err(|e| explain_io_error(&e))?;
        Ok(path)
    }
}

pub(super) fn label(kind: &str) -> &'static str {
    let english = crate::tr::is_english();
    match kind {
        "html" => "HTML",
        "code" => "CSS/JS/XML",
        "img" => {
            if english {
                "Images"
            } else {
                "Изображения"
            }
        }
        _ => {
            if english {
                "Other"
            } else {
                "Прочее"
            }
        }
    }
}

/// Экранирование для HTML-отчёта.
pub(super) fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const REPORT_TMPL: &str = r#"<!DOCTYPE html><html lang="{{lang}}"><head><meta charset="utf-8">
<title>{{t_title}} {{host}}</title>
<style>body{font:15px/1.5 "Segoe UI",Arial;background:#f7f8fa;color:#16181d;margin:0}
.w{max-width:860px;margin:0 auto;padding:36px 22px}h1{font-size:26px;margin:0 0 4px}
.s{color:#6b7280;margin-bottom:24px}.g{display:grid;grid-template-columns:repeat(auto-fit,minmax(160px,1fr));gap:12px}
.c{background:#fff;border:1px solid #e5e7eb;border-radius:10px;padding:14px 16px}
.k{font-size:12px;text-transform:uppercase;letter-spacing:.07em;color:#6b7280}
.v{font-size:24px;font-weight:650}table{width:100%;border-collapse:collapse;background:#fff;border:1px solid #e5e7eb;border-radius:10px;margin-top:14px}
th,td{padding:9px 12px;border-bottom:1px solid #eee;text-align:left}th{background:#fafbfc}
.n{text-align:right;font-variant-numeric:tabular-nums}h2{font-size:18px;margin:28px 0 8px}</style></head><body><div class="w">
<h1>{{t_h1}} {{host}}</h1><div class="s">{{t_sub}}</div>
<div class="g"><div class="c"><div class="k">{{t_downloaded}}</div><div class="v">{{ok}} / {{total}}</div></div>
<div class="c"><div class="k">{{t_coverage}}</div><div class="v">{{pct}}%</div></div>
<div class="c"><div class="k">{{t_size}}</div><div class="v">{{mb}} {{unit_mb}}</div></div>
<div class="c"><div class="k">{{t_pages}}</div><div class="v">{{pages}}</div></div>
<div class="c"><div class="k">{{t_files}}</div><div class="v">{{site_files}}</div></div></div>
<div style="background:#eff6ff;border:1px solid #bfdbfe;border-radius:10px;padding:12px 16px;margin-top:16px">
<div style="font-weight:600;margin-bottom:4px">{{t_serve_title}}</div>
<div style="color:#374151;font-size:14px;margin-bottom:6px">{{t_serve_note}}</div>
<code style="display:inline-block;background:#fff;border:1px solid #dbeafe;border-radius:6px;padding:4px 8px;font-size:13px">{{serve_cmd}}</code>
</div>
<h2>{{t_types}}</h2><table><tr><th>{{t_type}}</th><th class="n">{{t_downloaded}}</th><th class="n">{{t_total}}</th><th class="n">{{t_share}}</th></tr>{{rows}}</table>
<h2>{{t_fresh}}</h2><table>
<tr><td>{{t_snap_range}}</td><td class="n">{{snap_range}}</td></tr>
<tr><td>{{t_old}}</td><td class="n">{{old_files}}</td></tr>
<tr><td>{{t_fallbacks}}</td><td class="n">{{fallbacks}}</td></tr>
<tr><td>{{t_no_snapshot}}</td><td class="n">{{no_snapshot}}</td></tr>
<tr><td>{{t_collisions}}</td><td class="n">{{collisions}}</td></tr>
<tr><td>{{t_rescued}}</td><td class="n">{{rescued}}</td></tr>
<tr><td>{{t_shared}}</td><td class="n">{{shared}}</td></tr>
<tr><td>{{t_left}}</td><td class="n">{{left}}</td></tr>
<tr><td>{{t_archive}}</td><td class="n">{{archive}}</td></tr>
<tr><td>{{t_unreadable}}</td><td class="n">{{unreadable}}</td></tr></table>

<h2>{{t_index}}</h2>
<table>
<tr><td>{{t_index_total}}</td><td class="n">{{index_total}}</td></tr>
<tr><td>{{t_index_pages}}</td><td class="n">{{index_pages}}</td></tr>
<tr><td>{{t_index_state}}</td><td>{{index_state}}</td></tr>
<tr><td>{{t_index_skipped}}</td><td class="n">{{limit_skipped}}</td></tr>
<tr><td>{{t_added_live}}</td><td class="n">{{added_live}}</td></tr>
<tr><td>{{t_added_build}}</td><td class="n">{{added_build}}</td></tr>
<tr><td>{{t_sum_check}}</td><td>{{sum_check}}</td></tr>
</table>
<h2>{{t_integrity}}</h2><table>
<tr><td>{{t_mirror}}</td><td class="n">{{mirror_files}}</td></tr>
<tr><td>{{t_unique}}</td><td class="n">{{unique_paths}}</td></tr>
<tr><td>{{t_foreign}}</td><td class="n">{{foreign}}</td></tr>
<tr><td>{{t_refs}}</td><td class="n">{{refs}}</td></tr>
<tr><td>{{t_broken}} <span style="color:#6b7280">{{t_broken_note}}</span></td><td class="n">{{broken}}</td></tr>
{{encodings}}
<tr><td>{{t_404}}</td><td class="n">{{missing}}</td></tr>
<tr><td>{{t_gunzipped}}</td><td class="n">{{gunzipped}}</td></tr>
<tr><td>{{t_mismatched}}</td><td class="n">{{mismatched}}</td></tr>
<tr><td>{{t_minifier}}</td><td class="n">{{minifier}}</td></tr>
<tr><td>{{t_errors}}</td><td class="n">{{errors}}</td></tr>
<tr><td>{{t_build}}</td><td>{{build}}</td></tr></table>
<p style="color:#b45309;margin-top:10px">{{fresh_warn}}</p>
<p style="color:#6b7280;margin-top:10px">{{t_files_note}}</p>
<p style="color:#6b7280;margin-top:24px">{{t_footer}}</p>
</div></body></html>"#;
