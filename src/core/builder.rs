use super::*;

impl Engine {
    /// Создаёт каталог один раз: раньше `create_dir_all` вызывался на каждый файл.
    pub(super) fn ensure_dir(&self, cache: &Mutex<HashSet<PathBuf>>, dir: &Path) {
        if cache.lock().unwrap().contains(dir) {
            return;
        }
        // Захват один: между проверкой и вставкой другой поток уже мог создать каталог.
        if fs::create_dir_all(long_path(dir)).is_ok() {
            cache.lock().unwrap().insert(dir.to_path_buf());
        }
    }

    /// Пишет в журнал первые ошибки записи: раньше они терялись, а отчёт
    /// показывал несуществующие файлы как собранные.
    pub(super) fn log_write_error(&self, rel: &str, err: &std::io::Error) {
        if self.write_errors.fetch_add(1, Ordering::Relaxed) < 10 {
            let reason = explain_io_error(err);
            self.shared.log(crate::tr::pick(
                format!("не удалось записать {rel}: {reason}"),
                format!("cannot write {rel}: {reason}"),
            ));
        }
    }

    // ------------------------------------------------------------ build
    /// Перенести счётчики одной сборки в накопленные (Д-56).
    ///
    /// Сборка после добора считается второй раз: без переноса отчёт удваивал
    /// «не страница», «перекодировано» и «адресов оставлено».
    pub(super) fn flush_build_counters(&mut self) {
        self.foreign_total += self.foreign_built.swap(0, Ordering::Relaxed);
        self.left_total += self.shared.counters.left.swap(0, Ordering::Relaxed);
        self.script_left_total += self.shared.counters.script_left.swap(0, Ordering::Relaxed);
        if let Ok(mut current) = self.enc_stats.lock()
            && let Ok(mut total) = self.enc_total.lock()
        {
            for (label, count) in current.drain() {
                *total.entry(label).or_insert(0) += count;
            }
        }
    }

    /// Страницы, которые ссылались на указанные ключи (ФТ-153).
    ///
    /// Обратное отображение строится по журналу сборки: там у каждой страницы
    /// уже записан список целей `targets`, отдельная карта не нужна.
    pub(super) fn pages_for(&self, keys: &HashSet<String>) -> HashSet<String> {
        // Журнал уже собран в память предыдущей сборкой: читать файл заново
        // незачем, а на большой копии это лишние мегабайты и время.
        let journal = self.journal.lock().unwrap();
        let mut pages = HashSet::new();
        for (rel, entry) in journal.iter() {
            if !entry.page {
                continue;
            }
            if entry.targets.iter().any(|key| keys.contains(key)) {
                pages.insert(rel.clone());
            }
        }
        pages
    }

    /// Собирает файлы и возвращает счётчики только завершённого прохода.
    pub(super) fn build(&self) -> Result<BuildSummary, String> {
        self.build_dirty(None)
    }

    /// Сборка с явным списком страниц, которые надо пересобрать (ФТ-153).
    ///
    /// Пропуск по размеру и времени изменения не даёт переписать страницу после
    /// добора: ссылка, оставленная абсолютной, так и осталась бы абсолютной.
    /// Поэтому «грязные» страницы проверку пропуска не проходят.
    pub(super) fn build_dirty(
        &self,
        dirty: Option<&HashSet<String>>,
    ) -> Result<BuildSummary, String> {
        self.ensure_not_cancelled()?;
        let files = self.mirror_list();
        let index = Index::of(&files, &self.mirror);
        let total = files.len().max(1);

        let journal = self.load_journal();
        let incremental = !journal.is_empty();
        // Добавление или исчезновение ресурса меняет разрешение ссылок даже
        // у страниц с неизменившимися байтами (включая подстановки по имени).
        let index_changed = files.len() != journal.len()
            || files.iter().any(|path| {
                path.strip_prefix(&self.mirror).is_ok_and(|rel| {
                    !journal.contains_key(&rel.to_string_lossy().replace('\\', "/"))
                })
            });
        if !incremental && long_path(&self.site_dir).exists() {
            // remove_dir_all спотыкается о длинные пути Windows (глубокие каталоги
            // архивных сайтов): чистим своим обходом, добавляя префикс \\?\.
            remove_tree(&self.site_dir);
        }
        fs::create_dir_all(long_path(&self.site_dir)).map_err(|e| explain_io_error(&e))?;

        // Ведущий пробел (группа 1) обязателен: без него шаблон ловил JS-выражения
        // вида `location.href = x` и `k.src = r,` (П-Д2).
        let link_rx = Regex::new(
            r#"(?i)(\s)(href|src|data-src|data-bg|poster|action|data-original|srcset|data-srcset)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'<>`=]+))"#,
        )
        .unwrap();
        let css_rx = Regex::new(r#"url\(\s*["']?([^"')]+)["']?\s*\)"#).unwrap();
        let base_rx = Regex::new(r"(?i)<base\b[^>]*>").unwrap();
        // Сегменты HTML: комментарии, <script>...</script> и <style>...</style> обрабатываются
        // отдельно от обычной разметки, чтобы не портить inline-JS (П-Д2).
        let html_seg_rx = Regex::new(
            r"(?is)<!--.*?-->|<script\b([^>]*)>(.*?)</script\s*>|<style\b([^>]*)>(.*?)</style\s*>",
        )
        .unwrap();
        // Поддержка основного хоста, www и поддоменов (Д-142, П-8).
        let site_rx = Regex::new(&format!(
            r#"(?i)^(?:https?:)?//(?:[a-z0-9-]+\.)*{}(?::\d+)?(/[^"'\s<>()\\]*)"#,
            regex::escape(&self.host)
        ))
        .unwrap();
        // Для .js и <script> якорь ^ снимается, но сохраняется граница домена (Р3-2).
        let js_site_rx = Regex::new(&format!(
            r#"(?i)(^|["'`\s(,=:])((?:https?:)?//(?:[a-z0-9-]+\.)*{}(?::\d+)?(/[^"'\s<>()\\`]*))"#,
            regex::escape(&self.host)
        ))
        .unwrap();
        // Кэш склеенных минификаторов `/min/?f=a.css,b.css` (Д-143, П-9).
        let minifier_cache: Mutex<HashMap<String, Option<String>>> = Mutex::new(HashMap::new());

        let dirs: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());
        let done = AtomicUsize::new(0);
        let pages = AtomicUsize::new(0);
        let skipped = AtomicUsize::new(0);

        let results: Vec<(String, JournalEntry)> = self.in_pool(|| {
            files
                .par_iter()
                .filter_map(|src| {
                    if self.shared.cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    // Файл вне зеркала в этом списке — ошибка сборки, а не повод
                    // собрать его по абсолютному пути: `site_dir.join(abs)` подменил
                    // бы базу и перезаписал файл зеркала (найдено на код-ревью).
                    let Ok(rel) = src.strip_prefix(&self.mirror) else {
                        return None;
                    };
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    let dst = self
                        .site_dir
                        .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));

                    // Дата снимка файла: записывается в журнал, показывается в отчёте (ФТ-129).
                    let snapshot = self
                        .shared
                        .snapshots
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&rel).map(|capture| capture.stamp.clone()))
                        .or_else(|| journal.get(&rel).map(|prev| prev.snapshot.clone()))
                        .unwrap_or_default();
                    let meta = fs::metadata(long_path(src)).ok()?;
                    let size = meta.len();
                    let journal_digest = match mirror_digest(src) {
                        Ok(digest) => digest,
                        Err(err) => {
                            self.log_write_error(&rel, &err);
                            self.bump_build(&done, total);
                            return None;
                        }
                    };
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);

                    let lower = rel.to_lowercase();
                    let is_page = lower.ends_with(".html") || lower.ends_with(".htm");
                    let rewrites_links =
                        is_page || lower.ends_with(".css") || lower.ends_with(".js");
                    let dirty_page = dirty.is_some_and(|set| set.contains(&rel));
                    if let Some(prev) = journal.get(&rel)
                        && prev.size == size
                        && prev.digest == journal_digest
                        && !(dirty_page || index_changed && rewrites_links)
                        && !prev.depends_on_bundle
                        && !prev.output_digest.is_empty()
                        && mirror_digest(&dst).is_ok_and(|hash| hash == prev.output_digest)
                    {
                        if self.text_limit > 0 && size > self.text_limit as u64 && rewrites_links {
                            self.text_skipped.fetch_add(1, Ordering::Relaxed);
                        }
                        skipped.fetch_add(1, Ordering::Relaxed);
                        if prev.page {
                            pages.fetch_add(1, Ordering::Relaxed);
                        }
                        if prev.foreign {
                            self.foreign_built.fetch_add(1, Ordering::Relaxed);
                        }
                        self.bump_build(&done, total);
                        let mut entry = prev.clone();
                        entry.snapshot = snapshot;
                        if self.shared.checked_captures.lock().unwrap().contains(&rel) {
                            entry.checked = now_secs();
                        }
                        return Some((rel, entry));
                    }
                    let checked = journal
                        .get(&rel)
                        .filter(|_| !self.shared.checked_captures.lock().unwrap().contains(&rel))
                        .map_or_else(now_secs, |entry| entry.checked);

                    if let Some(parent) = dst.parent() {
                        self.ensure_dir(&dirs, parent);
                    }
                    let src_dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");

                    if rewrites_links {
                        if self.text_limit > 0 && size > self.text_limit as u64 {
                            // ФТ-142 / ФТ-143: огромный текстовый файл не читается в память
                            // и копируется без переписывания ссылок.
                            let copied = match fs::copy(long_path(src), long_path(&dst)) {
                                Ok(_) => true,
                                Err(e) => {
                                    self.log_write_error(&rel, &e);
                                    false
                                }
                            };
                            if copied {
                                self.text_skipped.fetch_add(1, Ordering::Relaxed);
                                if self.text_skipped_logged.fetch_add(1, Ordering::Relaxed) < 10 {
                                    self.shared.log(crate::tr::pick(
                                        format!("текст больше предела: не переписан — {rel}"),
                                        format!("text exceeds limit: copied as-is — {rel}"),
                                    ));
                                }
                                if is_page {
                                    pages.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            self.bump_build(&done, total);
                            if !copied {
                                return None;
                            }
                            return Some((
                                rel.clone(),
                                JournalEntry {
                                    output_digest: String::new(),
                                    depends_on_bundle: false,
                                    size,
                                    digest: journal_digest.clone(),
                                    mtime,
                                    targets: Arc::new(Vec::new()),
                                    page: is_page,
                                    foreign: false,
                                    snapshot,
                                    checked,
                                },
                            ));
                        }
                        let mut data = match fs::read(long_path(src)) {
                            Ok(d) => d,
                            Err(e) => {
                                self.log_write_error(&rel, &e);
                                return None;
                            }
                        };
                        if data.starts_with(&[0x1F, 0x8B]) {
                            match gunzip_bytes_limited(&data, 64 * 1024 * 1024) {
                                Some(plain) => {
                                    data = plain;
                                    self.build_gunzipped.fetch_add(1, Ordering::Relaxed);
                                }
                                None => {
                                    self.build_gunzip_failed.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        if !is_page && is_html_doc_head(&data) {
                            self.build_mismatched.fetch_add(1, Ordering::Relaxed);
                        }
                        if crate::encoding::looks_binary(&data) {
                            // под расширением .html в архиве бывает картинка или PDF:
                            // копируем байты как есть, иначе файл будет испорчен
                            let copied = match fs::copy(long_path(src), long_path(&dst)) {
                                Ok(_) => true,
                                Err(e) => {
                                    self.log_write_error(&rel, &e);
                                    false
                                }
                            };
                            if copied && is_page {
                                self.foreign_built.fetch_add(1, Ordering::Relaxed);
                            }
                            self.bump_build(&done, total);
                            if !copied {
                                return None;
                            }
                            return Some((
                                rel.clone(),
                                JournalEntry {
                                    output_digest: String::new(),
                                    depends_on_bundle: false,
                                    size,
                                    digest: journal_digest.clone(),
                                    mtime,
                                    targets: Arc::new(Vec::new()),
                                    page: false,
                                    foreign: is_page,
                                    snapshot,
                                    checked,
                                },
                            ));
                        }
                        let ct = self.shared.content_types.lock().unwrap().get(&rel).cloned();
                        let decoded = crate::encoding::decode_document(&data, ct.as_deref());
                        if decoded.was_converted() {
                            *self
                                .enc_stats
                                .lock()
                                .unwrap()
                                .entry(decoded.label)
                                .or_insert(0) += 1;
                            if console_verbose()
                                && self.enc_logged.fetch_add(1, Ordering::Relaxed) < 3
                            {
                                self.shared.log(crate::tr::pick(
                                    format!(
                                        "кодировка: {} ({}, {}%) — {rel}",
                                        decoded.label, decoded.source, decoded.confidence
                                    ),
                                    format!(
                                        "encoding: {} ({}, {}%) — {rel}",
                                        decoded.label, decoded.source, decoded.confidence
                                    ),
                                ));
                            }
                        }

                        let mut text = decoded.text;
                        // Цели ссылок страницы: проверка обойдётся без второго чтения и разбора.
                        let mut targets: Vec<String> = Vec::new();
                        let mut collect = |raw: &str, quoted: bool| {
                            if is_page
                                && quoted
                                && let Some(key) = self.ref_key(raw, src_dir)
                            {
                                targets.push(key);
                            }
                        };
                        let rewrite_js = |chunk: &str| -> String {
                            js_site_rx
                                .replace_all(chunk, |caps: &regex::Captures| {
                                    let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                                    let full = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                                    let out = self.rewrite_ref_inner(
                                        full,
                                        src_dir,
                                        &index,
                                        &site_rx,
                                        Some(&minifier_cache),
                                        false,
                                    );
                                    if out == full {
                                        self.shared
                                            .counters
                                            .script_left
                                            .fetch_add(1, Ordering::Relaxed);
                                        if self.script_left_logged.fetch_add(1, Ordering::Relaxed)
                                            < 3
                                        {
                                            self.shared.log(crate::tr::pick(
                                                format!(
                                                    "скрипт: оставлен абсолютный адрес — {full}"
                                                ),
                                                format!("script: left absolute URL — {full}"),
                                            ));
                                        }
                                    }
                                    format!("{prefix}{out}")
                                })
                                .into_owned()
                        };
                        let mut rewrite_html_attrs = |chunk: &str| -> String {
                            link_rx
                                .replace_all(chunk, |caps: &regex::Captures| {
                                    let ws = &caps[1];
                                    let attr = &caps[2];
                                    // Кавычки: 3 — двойные, 4 — одинарные, 5 — без кавычек.
                                    let quoted = caps.get(5).is_none();
                                    let quote = if caps.get(3).is_some() {
                                        "\""
                                    } else if caps.get(4).is_some() {
                                        "'"
                                    } else {
                                        "\""
                                    };
                                    let value = caps
                                        .get(3)
                                        .or_else(|| caps.get(4))
                                        .or_else(|| caps.get(5))
                                        .map(|m| m.as_str())
                                        .unwrap_or("");
                                    let is_set = attr.eq_ignore_ascii_case("srcset")
                                        || attr.eq_ignore_ascii_case("data-srcset");
                                    if is_set && quoted {
                                        let items: Vec<String> = srcset_candidates(value)
                                            .map(|(url, descriptor)| {
                                                let new_url = self.rewrite_ref_inner(
                                                    url,
                                                    src_dir,
                                                    &index,
                                                    &site_rx,
                                                    Some(&minifier_cache),
                                                    true,
                                                );
                                                let target = if url.starts_with('/')
                                                    && !url.starts_with("//")
                                                    && new_url.starts_with("http")
                                                {
                                                    url
                                                } else {
                                                    &new_url
                                                };
                                                collect(target, quoted);
                                                if descriptor.is_empty() {
                                                    new_url
                                                } else {
                                                    format!("{new_url} {descriptor}")
                                                }
                                            })
                                            .collect();
                                        return format!(
                                            "{ws}{attr}={quote}{}{quote}",
                                            items.join(", ")
                                        );
                                    }
                                    let new_value = self.rewrite_ref_inner(
                                        value,
                                        src_dir,
                                        &index,
                                        &site_rx,
                                        Some(&minifier_cache),
                                        true,
                                    );
                                    // Цели считаем по ИТОГОВОЙ ссылке, а для корневой ссылки,
                                    // превращённой в `https://...` (П-3), берём исходный ключ,
                                    // чтобы verify() и rescue() сохранили точность.
                                    let trimmed = value.trim();
                                    let min_paths = if new_value.starts_with("http") {
                                        minifier_param_paths(trimmed)
                                    } else {
                                        Vec::new()
                                    };
                                    if !min_paths.is_empty() {
                                        for mp in min_paths {
                                            collect(&format!("/{mp}"), quoted);
                                        }
                                    } else {
                                        let collect_src = if trimmed.starts_with('/')
                                            && !trimmed.starts_with("//")
                                            && new_value.starts_with("http")
                                        {
                                            trimmed
                                        } else {
                                            new_value.as_str()
                                        };
                                        collect(collect_src, quoted);
                                    }
                                    format!("{ws}{attr}={quote}{new_value}{quote}")
                                })
                                .into_owned()
                        };
                        let rewrite_css = |chunk: &str| -> String {
                            css_rx
                                .replace_all(chunk, |caps: &regex::Captures| {
                                    let url = &caps[1];
                                    format!(
                                        "url({})",
                                        self.rewrite_ref_inner(
                                            url,
                                            src_dir,
                                            &index,
                                            &site_rx,
                                            Some(&minifier_cache),
                                            true,
                                        )
                                    )
                                })
                                .into_owned()
                        };
                        if lower.ends_with(".js") {
                            text = rewrite_js(&text);
                        } else if lower.ends_with(".css") {
                            text = rewrite_css(&text);
                            text = crate::encoding::normalize_utf8(&text);
                        } else {
                            // HTML: переписываем атрибуты и <base> только вне <!--...-->, <script> и <style>.
                            let mut out = String::with_capacity(text.len());
                            let mut pos = 0usize;
                            for m in html_seg_rx.find_iter(&text) {
                                if m.start() > pos {
                                    let plain = &text[pos..m.start()];
                                    let plain = rewrite_html_attrs(plain);
                                    let plain = rewrite_css(&plain);
                                    let plain = base_rx.replace_all(&plain, "");
                                    out.push_str(&plain);
                                }
                                let seg = m.as_str();
                                if seg.starts_with("<!--") {
                                    out.push_str(seg);
                                } else if let Some(caps) = html_seg_rx.captures(seg) {
                                    if let Some(script_body) = caps.get(2) {
                                        let open_end = seg.find('>').map(|i| i + 1).unwrap_or(0);
                                        let close_start = seg.rfind('<').unwrap_or(seg.len());
                                        let open_tag = rewrite_html_attrs(&seg[..open_end]);
                                        let js_body = rewrite_js(script_body.as_str());
                                        out.push_str(&open_tag);
                                        out.push_str(&js_body);
                                        out.push_str(&seg[close_start..]);
                                    } else if let Some(style_body) = caps.get(4) {
                                        let open_end = seg.find('>').map(|i| i + 1).unwrap_or(0);
                                        let close_start = seg.rfind('<').unwrap_or(seg.len());
                                        out.push_str(&seg[..open_end]);
                                        out.push_str(&rewrite_css(style_body.as_str()));
                                        out.push_str(&seg[close_start..]);
                                    } else {
                                        out.push_str(seg);
                                    }
                                }
                                pos = m.end();
                            }
                            if pos < text.len() {
                                let tail = &text[pos..];
                                // Защита на случай незакрытого <script> без </script>.
                                let lower_tail = tail.to_ascii_lowercase();
                                if let Some(unclosed) = lower_tail.find("<script") {
                                    let head = &tail[..unclosed];
                                    let head = rewrite_html_attrs(head);
                                    let head = rewrite_css(&head);
                                    let head = base_rx.replace_all(&head, "");
                                    out.push_str(&head);
                                    out.push_str(&tail[unclosed..]);
                                } else {
                                    let tail = rewrite_html_attrs(tail);
                                    let tail = rewrite_css(&tail);
                                    let tail = base_rx.replace_all(&tail, "");
                                    out.push_str(&tail);
                                }
                            }
                            text = crate::encoding::normalize_utf8(&out);
                        }
                        // Страницу считаем записанной: иначе отчёт покажет файлы,
                        // которых на диске нет, а журнал запомнит их собранными.
                        let written = match fs::write(long_path(&dst), text.as_bytes()) {
                            Ok(()) => true,
                            Err(e) => {
                                self.log_write_error(&rel, &e);
                                false
                            }
                        };
                        if written && is_page {
                            pages.fetch_add(1, Ordering::Relaxed);
                        }
                        self.bump_build(&done, total);
                        if !written {
                            return None;
                        }
                        return Some((
                            rel.clone(),
                            JournalEntry {
                                // Сборные CSS/JS зависят от других файлов зеркала.
                                depends_on_bundle: text.contains("_min/"),
                                output_digest: String::new(),
                                size,
                                digest: journal_digest.clone(),
                                mtime,
                                targets: Arc::new(targets),
                                page: is_page,
                                foreign: false,
                                snapshot,
                                checked,
                            },
                        ));
                    }

                    let mut handled_gzip = false;
                    if is_gzip_text_ext(&lower)
                        && size <= 16 * 1024 * 1024
                        && let Ok(raw) = fs::read(long_path(src))
                        && raw.starts_with(&[0x1F, 0x8B])
                    {
                        match gunzip_bytes_limited(&raw, 64 * 1024 * 1024) {
                            Some(plain) => {
                                if let Err(e) = fs::write(long_path(&dst), &plain) {
                                    self.log_write_error(&rel, &e);
                                    self.bump_build(&done, total);
                                    return None;
                                }
                                self.build_gunzipped.fetch_add(1, Ordering::Relaxed);
                                handled_gzip = true;
                            }
                            None => {
                                self.build_gunzip_failed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    if !handled_gzip && let Err(e) = fs::copy(long_path(src), long_path(&dst)) {
                        self.log_write_error(&rel, &e);
                        self.bump_build(&done, total);
                        return None;
                    }
                    self.bump_build(&done, total);
                    Some((
                        rel.clone(),
                        JournalEntry {
                            output_digest: String::new(),
                            depends_on_bundle: false,
                            size,
                            digest: journal_digest.clone(),
                            mtime,
                            targets: Arc::new(Vec::new()),
                            page: false,
                            foreign: false,
                            snapshot,
                            checked,
                        },
                    ))
                })
                .filter_map(|(rel, mut entry)| {
                    if !entry.depends_on_bundle && entry.output_digest.is_empty() {
                        match mirror_digest(&self.site_dir.join(&rel)) {
                            Ok(digest) => entry.output_digest = digest,
                            Err(e) => {
                                self.log_write_error(&rel, &e);
                                return None;
                            }
                        }
                    }
                    Some((rel, entry))
                })
                .collect()
        });

        self.ensure_not_cancelled()?;
        let failed = files
            .len()
            .saturating_sub(results.len())
            .max(self.write_errors.load(Ordering::Relaxed));
        if failed > 0 || (results.is_empty() && !self.items.is_empty()) {
            return Err(crate::tr::pick(
                format!(
                    "Сборка не завершена. Обработано {} из {}, ошибок {failed}",
                    results.len(),
                    files.len()
                ),
                format!(
                    "Build incomplete. Processed {} of {}, errors {failed}",
                    results.len(),
                    files.len()
                ),
            ));
        }
        // Один обход готовой копии на все нужды: уборка сирот, проверка и отчёт.
        let (site_files, unreadable) = walk_files_detailed(&self.site_dir);
        self.note_unreadable(&self.site_dir.clone(), &unreadable);
        let site_files = Arc::new(site_files);
        self.site_files.store(site_files.len(), Ordering::Relaxed);
        *self.site_cache.lock().unwrap() = Some(Arc::clone(&site_files));
        let mut journal_new = HashMap::with_capacity(results.len());
        let mut targets_all: Vec<Arc<Vec<String>>> = Vec::with_capacity(results.len());
        for (rel, entry) in results {
            if !entry.targets.is_empty() {
                targets_all.push(Arc::clone(&entry.targets));
            }
            journal_new.insert(rel, entry);
        }
        *self.ref_targets.lock().unwrap() = targets_all;
        *self.journal.lock().unwrap() = journal_new;
        self.pages
            .store(pages.load(Ordering::Relaxed), Ordering::Relaxed);

        // Осиротевшие файлы прошлой копии убираем только при полном прогоне:
        // при ограничении числа адресов часть зеркала просто не скачана.
        if incremental && self.limit == 0 {
            self.drop_orphans(&files, &site_files);
            let (final_files, unreadable) = walk_files_detailed(&self.site_dir);
            self.note_unreadable(&self.site_dir.clone(), &unreadable);
            let final_files = Arc::new(final_files);
            self.site_files.store(final_files.len(), Ordering::Relaxed);
            *self.site_cache.lock().unwrap() = Some(Arc::clone(&final_files));
        }
        self.save_journal()?;

        let summary = self.enc_summary();
        if !summary.is_empty() {
            self.shared.log(crate::tr::pick(
                format!("перекодировано в UTF-8: {summary}"),
                format!("converted to UTF-8: {summary}"),
            ));
        }
        if skipped.load(Ordering::Relaxed) > 0 {
            self.shared.log(crate::tr::pick(
                format!(
                    "сборка: без изменений {}, обновлено {}",
                    skipped.load(Ordering::Relaxed),
                    total.saturating_sub(skipped.load(Ordering::Relaxed))
                ),
                format!(
                    "build: unchanged {}, updated {}",
                    skipped.load(Ordering::Relaxed),
                    total.saturating_sub(skipped.load(Ordering::Relaxed))
                ),
            ));
        }
        let reused = skipped.load(Ordering::Relaxed);
        Ok(BuildSummary {
            planned: files.len(),
            written: files.len() - reused,
            reused,
        })
    }

    /// Считает прогресс сборки и сообщает его не чаще, чем раз в 25 файлов.
    pub(super) fn bump_build(&self, done: &AtomicUsize, total: usize) {
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(25) || n == total {
            self.emit(
                "build",
                86.0 + 9.0 * n as f32 / total as f32,
                &format!("{n}/{total}"),
                true,
            );
        }
    }

    /// Удаляет из копии файлы, которых нет в зеркале. Список файлов копии уже снят:
    /// второй обход дерева на этом шаге не нужен.
    pub(super) fn drop_orphans(&self, files: &[PathBuf], site_files: &[PathBuf]) {
        let keep: HashSet<String> = files
            .iter()
            .filter_map(|p| {
                p.strip_prefix(&self.mirror)
                    .ok()
                    .map(|r| r.to_string_lossy().replace('\\', "/").to_lowercase())
            })
            .collect();
        for path in site_files {
            let rel = path
                .strip_prefix(&self.site_dir)
                .unwrap_or(path.as_path())
                .to_string_lossy()
                .replace('\\', "/")
                .to_lowercase();
            if !rel.starts_with("_min/") && !keep.contains(&rel) {
                let _ = fs::remove_file(long_path(path));
            }
        }
    }
}
