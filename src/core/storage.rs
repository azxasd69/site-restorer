use super::*;

impl Engine {
    /// Учесть непрочитанные каталоги дерева ровно один раз за прогон (Д-107).
    ///
    /// Одно и то же дерево обходится несколько раз (кэш списка зеркала, кэш копии,
    /// пересчёт после сборки). Без этой проверки число в отчёте складывалось бы из
    /// повторных обходов и завышалось.
    pub(super) fn note_unreadable(&self, root: &Path, details: &[(PathBuf, String)]) {
        if details.is_empty() {
            return;
        }
        let Ok(mut seen) = self.unreadable_seen.lock() else {
            return;
        };
        if seen.insert(root.to_path_buf()) {
            self.shared
                .counters
                .unreadable
                .fetch_add(details.len(), Ordering::Relaxed);
            if let Ok(mut list) = self.unreadable_paths.lock() {
                for (path, err) in details {
                    let line = format!("{} ({err})", show_path(path));
                    if list.len() < 20 {
                        list.push(line.clone());
                    }
                    if list.len() <= 5 {
                        self.shared.log(crate::tr::pick(
                            format!("каталог не прочитан: {line}"),
                            format!("directory unreadable: {line}"),
                        ));
                    }
                }
            }
        }
    }

    /// Список файлов зеркала: один обход на прогон (раньше дерево обходилось восемь раз).
    pub(super) fn mirror_list(&self) -> Arc<Vec<PathBuf>> {
        let mut cache = self.mirror_cache.lock().unwrap();
        if let Some(list) = cache.as_ref() {
            return Arc::clone(list);
        }
        let (list, unreadable) = walk_files_detailed(&self.mirror);
        self.note_unreadable(&self.mirror.clone(), &unreadable);
        let list = Arc::new(list);
        self.mirror_files.store(list.len(), Ordering::Relaxed);
        *cache = Some(Arc::clone(&list));
        list
    }

    /// Список файлов копии; сбрасывается после сборки.
    pub(super) fn site_list(&self) -> Arc<Vec<PathBuf>> {
        let mut cache = self.site_cache.lock().unwrap();
        if let Some(list) = cache.as_ref() {
            return Arc::clone(list);
        }
        let (list, unreadable) = walk_files_detailed(&self.site_dir);
        self.note_unreadable(&self.site_dir.clone(), &unreadable);
        let list = Arc::new(list);
        self.site_files.store(list.len(), Ordering::Relaxed);
        *cache = Some(Arc::clone(&list));
        list
    }

    /// Заголовки ответов (кодировки) пригодятся при сборке: meta в документе
    /// может отсутствовать, а заголовок архива — врать.
    pub(super) fn content_types_path(&self) -> PathBuf {
        self.data_dir.join("content-types.tsv")
    }

    pub(super) fn load_content_types(&self) {
        let path = self.content_types_path();
        let Ok(text) = fs::read_to_string(long_path(&path)) else {
            return;
        };
        let mut map = self.shared.content_types.lock().unwrap();
        for line in text.lines() {
            if let Some((rel, ct)) = line.split_once('\t') {
                map.insert(rel.to_string(), ct.to_string());
            }
        }
    }

    pub(super) fn save_content_types(&self) {
        let map = self.shared.content_types.lock().unwrap().clone();
        if map.is_empty() {
            return;
        }
        let mut out = String::new();
        for (rel, ct) in map {
            out.push_str(&rel);
            out.push('\t');
            out.push_str(&ct.replace(['\t', '\n', '\r'], " "));
            out.push('\n');
        }
        self.save_cache(&self.content_types_path(), out);
    }

    fn save_cache(&self, path: &Path, body: String) {
        let tmp = path.with_extension("tsv.part");
        let saved = fs::create_dir_all(long_path(&self.data_dir))
            .and_then(|_| fs::write(long_path(&tmp), body))
            .and_then(|_| fs::rename(long_path(&tmp), long_path(path)));
        if let Err(e) = saved {
            let reason = explain_io_error(&e);
            let name = show_path(path);
            self.shared.log(crate::tr::pick(
                format!("Не сохранён кэш {name}: {reason}"),
                format!("Cannot save cache {name}: {reason}"),
            ));
        }
    }

    // ------------------------------------------------------------ inventory
    /// Путь к списку адресов без снимка.
    pub(super) fn no_snapshot_path(&self) -> PathBuf {
        self.data_dir.join("no-snapshot.tsv")
    }

    /// Путь к справочнику дат снимков.
    pub(super) fn snapshots_path(&self) -> PathBuf {
        self.data_dir.join("snapshots.tsv")
    }

    /// Прочитать даты снимков: `путь`, табуляция, отпечаток снимка.
    ///
    /// Журнал сборки описывает и логику переписывания, поэтому при смене версии
    /// программы он отвергается целиком — вместе с датами снимков. Справочник
    /// хранит только даты и переживает обновление: иначе в отчёте «Годы снимков»
    /// пустеет после каждого выпуска.
    pub(super) fn load_snapshots(&self) {
        let Ok(text) = fs::read_to_string(long_path(&self.snapshots_path())) else {
            return;
        };
        let mut map = self.shared.snapshots.lock().unwrap();
        for line in text.lines() {
            let mut fields = line.splitn(5, '\t');
            if let (Some(path), Some(stamp)) = (fields.next(), fields.next())
                && !path.is_empty()
                && stamp.len() >= 8
            {
                map.entry(path.to_string()).or_insert_with(|| Capture {
                    stamp: stamp.to_string(),
                    mode: fields.next().unwrap_or_default().to_string(),
                    file_id: fields.next().unwrap_or_default().to_string(),
                    url: fields.next().unwrap_or_default().to_string(),
                });
            }
        }
    }

    /// Сохранить даты и режимы фактически загруженных снимков.
    pub(super) fn save_snapshots(&self) {
        let all = self.shared.snapshots.lock().unwrap().clone();
        if all.is_empty() {
            return;
        }
        let mut keys: Vec<&String> = all.keys().collect();
        keys.sort();
        let mut out = String::with_capacity(all.len() * 80);
        for key in keys {
            out.push_str(key);
            out.push('\t');
            out.push_str(&all[key].stamp);
            out.push('\t');
            out.push_str(&all[key].mode);
            out.push('\t');
            out.push_str(&all[key].file_id);
            out.push('\t');
            out.push_str(&all[key].url.replace(['\t', '\n', '\r'], ""));
            out.push('\n');
        }
        self.save_cache(&self.snapshots_path(), out);
    }

    /// Прочитать список адресов без снимка: `url`, табуляция, время проверки.
    pub(super) fn load_no_snapshot(&self) -> HashMap<String, u64> {
        let Ok(text) = fs::read_to_string(long_path(&self.no_snapshot_path())) else {
            return HashMap::new();
        };
        text.lines()
            .filter_map(|line| {
                let (url, stamp) = line.split_once('\t')?;
                Some((url.to_string(), stamp.trim().parse().ok()?))
            })
            .collect()
    }

    /// Сохранить список, выбросив записи старше срока повтора.
    pub(super) fn save_no_snapshot(&self) {
        let Ok(fresh) = self.shared.no_snapshot.lock().map(|map| map.clone()) else {
            return;
        };
        if fresh.is_empty() {
            return;
        }
        let mut all = self.load_no_snapshot();
        for (url, stamp) in fresh.iter() {
            all.insert(url.clone(), *stamp);
        }
        let ttl = u64::from(self.retry_missing_days) * 86_400;
        let now = now_secs();
        let mut out = String::with_capacity(all.len() * 80);
        for (url, stamp) in all {
            if self.retry_missing_days > 0 && now.saturating_sub(stamp) > ttl.saturating_mul(4) {
                continue;
            }
            out.push_str(&url);
            out.push('\t');
            out.push_str(&stamp.to_string());
            out.push('\n');
        }
        self.save_cache(&self.no_snapshot_path(), out);
    }

    /// Файлы, чей снимок старше `--refresh-days` или которые нужно проверить заново (ФТ-130).
    /// Работает только в режиме «самый свежий»: в режиме `oldest` журнал ведёт себя как в 3.4.0.
    pub(super) fn stale_paths(&self) -> HashSet<String> {
        if self.snapshot == SnapshotMode::Oldest && !self.refresh {
            return HashSet::new();
        }
        let journal = self.load_journal();
        if journal.is_empty() {
            return HashSet::new();
        }
        let ttl_secs = if self.refresh {
            0
        } else {
            u64::from(self.refresh_days) * 86_400
        };
        let now = now_secs();
        journal
            .into_iter()
            .filter(|(path, entry)| {
                if !long_path(&self.mirror.join(path)).exists() {
                    return false;
                }
                // Срок считается от последней проверки, а не от даты снимка:
                // у мёртвого сайта свежих снимков нет, но проверять их всё равно надо.
                now.saturating_sub(entry.checked) >= ttl_secs
            })
            .map(|(path, _)| path)
            .collect()
    }

    /// Свободное место на диске, где лежит папка результата (Д-15).
    pub(super) fn free_space(&self) -> Option<u64> {
        free_bytes(&self.out)
    }

    /// Потребность в месте: длина записей индекса (сжатые байты) с запасом на распаковку
    /// и вторую копию дерева.
    pub(super) fn estimate_bytes(&self) -> u64 {
        let sum: u64 = self.items.iter().map(|item| item.len).sum();
        sum.saturating_mul(3)
    }

    /// Удалить временные файлы прошлых прогонов (Д-16, ОШ-15).
    ///
    /// Убираем временные загрузки только в data/, чтобы не затронуть архивные файлы .part.
    pub(super) fn cleanup_temp(&self) -> usize {
        *self.mirror_cache.lock().unwrap() = None;
        clean_temp_dir(&self.data_dir)
    }

    pub(super) fn output_file(&self, n: usize, live: PathBuf) -> PathBuf {
        if self.site_dir == self.out.join("site") {
            live
        } else {
            publication::Publication::new(self).next(n)
        }
    }

    pub(super) fn journal_path(&self) -> PathBuf {
        self.output_file(1, self.data_dir.join("build.jsonl"))
    }

    pub(super) fn load_journal(&self) -> HashMap<String, JournalEntry> {
        let mut path = self.journal_path();
        if !long_path(&path).exists() {
            path = self.data_dir.join("build.jsonl");
        }
        let Ok(text) = fs::read_to_string(long_path(&path)) else {
            return HashMap::new();
        };
        // Метка формата: журнал другой версии программы описывает иную логику
        // переписывания, поэтому его записи не годятся — нужна полная сборка.
        let mut lines = text.lines();
        if journal_label(lines.next()).as_deref() != Some(self.journal_tag().as_str()) {
            return HashMap::new();
        }
        lines.filter_map(parse_journal_line).collect()
    }

    /// Метка журнала: формат, версия сборки, хост, режим снимка и окно адресов.
    /// Смена режима или окна делает журнал непригодным: копия собирается заново.
    pub(super) fn journal_tag(&self) -> String {
        format!(
            "#journal {} {} {} {} {} limit={} hosts={}",
            JOURNAL_FORMAT,
            env!("CARGO_PKG_VERSION"),
            self.host,
            self.snapshot.tag(),
            self.since.as_deref().unwrap_or("-"),
            self.text_limit,
            self.include_hosts.join(",")
        )
    }

    pub(super) fn save_journal(&self) -> Result<(), String> {
        let journal = self.journal.lock().unwrap();
        let mut out = String::with_capacity(journal.len() * 128);
        out.push_str(&self.journal_tag());
        out.push('\n');
        for (rel, entry) in journal.iter() {
            out.push_str("{\"path\":\"");
            out.push_str(&json_escape(rel));
            out.push_str(&format!(
                "\",\"size\":{},\"mtime\":{},\"page\":{},\"foreign\":{},\"digest\":\"{}\",\"snapshot\":\"{}\",\"checked\":{},\"bundle\":{},\"output\":\"{}\",\"targets\":[",
                entry.size,
                entry.mtime,
                entry.page,
                entry.foreign,
                json_escape(&entry.digest),
                json_escape(&entry.snapshot),
                entry.checked,
                entry.depends_on_bundle,
                json_escape(&entry.output_digest)
            ));
            for (i, key) in entry.targets.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('"');
                out.push_str(&json_escape(key));
                out.push('"');
            }
            out.push_str("]}\n");
        }
        let path = self.journal_path();
        // Каталог данных может отсутствовать (сборка без загрузки) — создаём сами,
        // иначе журнал молча не сохранялся и повторный прогон собирал всё заново.
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(long_path(parent));
        }
        let tmp = path.with_extension("jsonl.part");
        fs::write(long_path(&tmp), out)
            .and_then(|_| fs::rename(long_path(&tmp), long_path(&path)))
            .map_err(|e| explain_io_error(&e))
    }

    /// Проверка свободного места до загрузки (Д-15). Оценка — по длине записей индекса
    /// с запасом: распаковка и вторая копия дерева.
    pub(super) fn check_space(&self) -> Result<(), String> {
        let Some(free) = self.free_space() else {
            return Ok(());
        };
        let need = self.estimate_bytes();
        if need == 0 {
            self.shared.log(crate::tr::t(
                "место на диске: оценка объёма недоступна, предварительная проверка пропущена",
                "disk space: size estimate unavailable, pre-check skipped",
            ));
            return Ok(());
        }
        if need <= free {
            return Ok(());
        }
        let message = crate::tr::pick(
            format!(
                "недостаточно места: нужно около {} МБ, свободно {} МБ. Укажите другую папку или освободите место",
                need / 1_048_576,
                free / 1_048_576
            ),
            format!(
                "not enough space: about {} MB needed, {} MB free. Choose another folder or free some space",
                need / 1_048_576,
                free / 1_048_576
            ),
        );
        self.shared.log(message.clone());
        Err(message)
    }
}

impl Shared {
    /// Скачать тело сразу в файл, не собирая его в памяти (Д-50, ПР-11).
    ///
    /// Тело пишется в `.part` рядом с целевым файлом: недокачанный файл не должен
    /// выглядеть готовым. `head_bytes` — первые `HEAD_BYTES` байт, по ним потом
    /// проверяется пригодность; счётчики байтов здесь НЕ трогаются, иначе AIMD
    /// увидел бы двойную скорость (байты начисляются один раз по размеру файла).
    /// Записать уже открытое тело в файл (тот же `save_to`, но без второго запроса).
    pub(super) fn save_body(
        &self,
        head: Head,
        body: ureq::Body,
        dest: &Path,
    ) -> Result<Saved, SaveErr> {
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(long_path(parent));
        }
        let tmp = self
            .stage_path(dest)
            .map_err(|e| SaveErr::Io(explain_io_error(&e)))?;
        let mut file =
            fs::File::create(long_path(&tmp)).map_err(|e| SaveErr::Io(explain_io_error(&e)))?;
        let mut reader = body.into_reader();
        let mut chunk = [0u8; 64 * 1024];
        let mut len: u64 = 0;
        let mut head_bytes: Vec<u8> = Vec::new();
        let cleanup = |tmp: &Path| {
            let _ = fs::remove_file(long_path(tmp));
        };
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                drop(file);
                cleanup(&tmp);
                return Err(SaveErr::Cancelled);
            }
            let read = match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    drop(file);
                    cleanup(&tmp);
                    return Err(SaveErr::Stream(err.to_string()));
                }
            };
            let part = &chunk[..read];
            if head_bytes.len() < HEAD_BYTES {
                let take = (HEAD_BYTES - head_bytes.len()).min(read);
                head_bytes.extend_from_slice(&part[..take]);
            }
            if let Err(err) = file.write_all(part) {
                drop(file);
                cleanup(&tmp);
                return Err(SaveErr::Io(explain_io_error(&err)));
            }
            self.counters
                .bytes
                .fetch_add(read as u64, Ordering::Relaxed);
            self.counters
                .win_bytes
                .fetch_add(read as u64, Ordering::Relaxed);
            len += read as u64;
        }
        drop(file);
        Ok(Saved {
            head,
            len,
            head_bytes,
            tmp,
        })
    }

    /// Проверяет пригодность скачанного и ставит файл на место.
    /// `None` — содержимое непригодно, временный файл удаляется.
    pub(super) fn commit(
        &self,
        item: &Item,
        saved: &Saved,
        stub: usize,
    ) -> std::io::Result<Option<Attempt>> {
        let mut unpacked_head: Option<Vec<u8>> = None;
        let mut actual_len = saved.len;
        // П-1 / Д-138: архив нередко отдаёт валидный gzip без `Content-Encoding`.
        // Распаковываем текстовые файлы копии (CSS/JS/SVG/HTML/...) по магии `1f 8b`.
        if saved.head_bytes.starts_with(&[0x1F, 0x8B])
            && is_gzip_text_ext(&item.path)
            && saved.len <= 16 * 1024 * 1024
            && let Ok(raw) = fs::read(long_path(&saved.tmp))
        {
            match gunzip_bytes_limited(&raw, 64 * 1024 * 1024) {
                Some(plain) => {
                    fs::write(long_path(&saved.tmp), &plain)?;
                    actual_len = plain.len() as u64;
                    let take = plain.len().min(HEAD_BYTES);
                    unpacked_head = Some(plain[..take].to_vec());
                    self.counters.gunzipped.fetch_add(1, Ordering::Relaxed);
                }
                None => {
                    self.counters.gunzip_failed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let head = unpacked_head.as_deref().unwrap_or(&saved.head_bytes);
        let html = item.kind == "html";
        // П-4 / Д-140: если под видом .css/.js/.ico/.svg/.png отдаётся HTML-заглушка,
        // снимок непригоден — позволяем fallback подобрать настоящий ресурс.
        let html_ct = saved
            .head
            .content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
        if !html
            && is_non_html_resource(&item.path)
            && (html_ct || is_html_doc_head(head))
            && is_html_doc_head(head)
        {
            self.counters.mismatched.fetch_add(1, Ordering::Relaxed);
            let _ = fs::remove_file(long_path(&saved.tmp));
            return Ok(None);
        }
        // «Пустая страница» проверяется по полному размеру, остальное — по голове.
        let small_page = html && (actual_len < stub.max(20) as u64 || !looks_like_markup(head));
        let usable = actual_len > 0 && !is_error_page(head) && !small_page;
        if !usable {
            let _ = fs::remove_file(long_path(&saved.tmp));
            return Ok(None);
        }
        let full = self.mirror.join(&item.path);
        fs::rename(long_path(&saved.tmp), long_path(&full))?;
        if html && crate::encoding::looks_binary(head) {
            self.note_foreign();
            if console_verbose() && self.foreign_logged.fetch_add(1, Ordering::Relaxed) < 3 {
                self.log(crate::tr::pick(
                    format!("вместо страницы — двоичный файл: {}", item.path),
                    format!("binary content behind a page path: {}", item.path),
                ));
            }
        }
        if let Some(ct) = &saved.head.content_type {
            self.content_types
                .lock()
                .unwrap()
                .insert(item.path.clone(), ct.clone());
        }
        Ok(Some(Attempt::Saved {
            memento: saved.head.memento.clone(),
        }))
    }

    /// Последние снимки адреса по индексу, от свежего к старому (для добора).
    pub(super) fn stage_path(&self, dest: &Path) -> std::io::Result<PathBuf> {
        let rel = dest
            .strip_prefix(&self.mirror)
            .unwrap_or_else(|_| dest.file_name().map(Path::new).unwrap_or(Path::new("file")));
        let path = tmp_path(&self.staging.join(rel));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(long_path(parent))?;
        }
        Ok(path)
    }

    pub(super) fn remember_capture(&self, item: &Item, stamp: String, mode: &SnapshotMode) {
        self.snapshots.lock().unwrap().insert(
            item.path.clone(),
            Capture {
                url: item.url.clone(),
                stamp,
                mode: mode.tag(),
                file_id: capture_file_id(&self.mirror.join(&item.path)).unwrap_or_default(),
            },
        );
        self.checked_captures
            .lock()
            .unwrap()
            .insert(item.path.clone());
    }
}

/// Прочитать инвентарь с диска. Понимает и прежний формат (адрес, путь, тип),
/// и текущий (с меткой снимка, исходным адресом и типом содержимого): файл
/// прежней версии должен читаться новой.
#[allow(dead_code)]
pub fn read_inventory(file: &Path) -> Vec<Item> {
    let Ok(text) = fs::read_to_string(long_path(file)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let url = json_field(line, "url")?;
            let path = json_field(line, "path")
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| paths::url_to_local_path(&url));
            Some(Item {
                kind: paths::file_type(&url),
                ts: json_field(line, "ts").unwrap_or_default(),
                orig: json_field(line, "orig").unwrap_or_else(|| url.clone()),
                mime: json_field(line, "mime").unwrap_or_default(),
                len: json_number(line, "len").unwrap_or(0),
                url,
                path,
                digest: json_field(line, "digest").unwrap_or_default(),
                same_as: json_field(line, "same_as").unwrap_or_default(),
            })
        })
        .collect()
}

/// Значение строкового поля из строки JSON: `"key":"value"`.
/// Числовое поле журнала: `"size":1997` (без кавычек вокруг значения).
pub(super) fn json_number(line: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let digits: String = line[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

pub(super) fn json_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let mut out = String::new();
    let mut escaped = false;
    for ch in line[start..].chars() {
        if escaped {
            out.push(match ch {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                c => c,
            });
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some(out),
            c => out.push(c),
        }
    }
    None
}

/// Свободное место на диске для каталога: платформенный вызов без внешних зависимостей
/// (Д-15). Возвращает `None`, если каталога ещё нет или система не ответила.
#[cfg(windows)]
pub(super) fn free_bytes(path: &Path) -> Option<u64> {
    if !long_path(path).exists() {
        return None;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_available: *mut u64,
            total: *mut u64,
            free_total: *mut u64,
        ) -> i32;
    }
    let mut wide: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
    wide.push(0);
    let mut free_available = 0u64;
    // SAFETY: строка с завершающим нулём, все указатели ведут на локальные переменные.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free_available)
}

/// То же для Linux и прочих unix: `statvfs` даёт свободные блоки и размер блока.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
pub(super) fn free_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    if !long_path(path).exists() {
        return None;
    }
    let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    // SAFETY: структура целиком заполняется вызовом statvfs, путь корректен.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: указатель на корректный C-путь и на локальную структуру.
    let ok = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
    // c_ulong на 32-битном Linux уже u32, на 64-битном — u64: приведение нужно в обоих случаях.
    (ok == 0).then(|| (stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(not(any(windows, unix)))]
pub(super) fn free_bytes(path: &Path) -> Option<u64> {
    let _ = path;
    None
}

/// Отпечаток байтов зеркала, включая обновления без надёжной записи CDX.
pub(super) fn mirror_digest(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(long_path(path))?;
    let mut buffer = [0; 64 * 1024];
    let mut digest = DefaultHasher::new();
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(format!("{:016x}", digest.finish()));
        }
        digest.write(&buffer[..n]);
    }
}

/// Связать запись о снимке с опубликованным файлом, даже после аварийного выхода.
pub(super) fn capture_file_id(path: &Path) -> Option<String> {
    let meta = fs::metadata(long_path(path)).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let time = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!("{}:{}", meta.len(), time.as_nanos()))
}

/// Конец списка целей: `]` внутри строки (путь вида `a[1].html`) списком не считается.
pub(super) fn targets_end(text: &str) -> Option<usize> {
    let mut in_str = false;
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' if in_str => escaped = true,
            '"' => in_str = !in_str,
            ']' if !in_str => return Some(index),
            _ => {}
        }
    }
    None
}

/// Разбирает строку журнала сборки: путь, размер, время изменения, страница ли, цели ссылок.
pub(super) fn parse_journal_line(line: &str) -> Option<(String, JournalEntry)> {
    if line.trim().is_empty() {
        return None;
    }
    let path = json_field(line, "path")?;
    let size = json_number(line, "size")?;
    let mtime = json_number(line, "mtime")?;
    let page = line.contains("\"page\":true");
    let foreign = line.contains("\"foreign\":true");
    let digest = json_field(line, "digest").unwrap_or_default();
    let mut targets = Vec::new();
    if let Some(start) = line.find("\"targets\":[") {
        let rest = &line[start + "\"targets\":[".len()..];
        if let Some(end) = targets_end(rest) {
            let mut buf = String::new();
            let mut in_str = false;
            let mut chars = rest[..end].chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => {
                        if in_str {
                            targets.push(std::mem::take(&mut buf));
                        }
                        in_str = !in_str;
                    }
                    '\\' if in_str => {
                        if let Some(next) = chars.next() {
                            buf.push(next);
                        }
                    }
                    _ if in_str => buf.push(c),
                    _ => {}
                }
            }
        }
    }
    Some((
        path,
        JournalEntry {
            output_digest: json_field(line, "output").unwrap_or_default(),
            depends_on_bundle: line.contains(r#""bundle":true"#),
            size,
            digest,
            mtime,
            targets: Arc::new(targets),
            page,
            foreign,
            snapshot: json_field(line, "snapshot").unwrap_or_default(),
            checked: json_number(line, "checked").unwrap_or(0),
        },
    ))
}

/// Первая строка журнала: `#journal <формат> <версия> <хост>`.
pub(super) fn journal_label(line: Option<&str>) -> Option<String> {
    let line = line?.trim();
    line.starts_with("#journal ").then(|| line.to_string())
}
