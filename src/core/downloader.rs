use super::*;

impl Engine {
    // ------------------------------------------------------------ download
    pub(super) fn order_interleaved(items: &[Item]) -> Vec<Item> {
        let mut buckets: HashMap<&'static str, Vec<Item>> = HashMap::new();
        for item in items {
            buckets.entry(item.kind).or_default().push(item.clone());
        }
        for list in buckets.values_mut() {
            list.sort_by(|a, b| a.url.cmp(&b.url));
        }
        let order = ["html", "code", "img", "other"];
        let mut out = Vec::with_capacity(items.len());
        let mut idx = 0;
        loop {
            let mut added = false;
            for kind in order {
                if let Some(item) = buckets.get(kind).and_then(|l| l.get(idx)) {
                    out.push(item.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
            idx += 1;
        }
        out
    }

    pub(super) fn download(&mut self) -> Result<(), String> {
        fs::create_dir_all(long_path(&self.mirror)).map_err(|e| explain_io_error(&e))?;
        // Что перекачать заново: снимок старше срока свежести (ФТ-130).
        let mut refresh = self.stale_paths();
        let mode = self.snapshot.tag();
        let policy_path = self.data_dir.join("capture-mode");
        let previous_mode = match fs::read_to_string(long_path(&policy_path)) {
            Ok(value) => value,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => "newest".to_string(),
            Err(err) => return Err(explain_io_error(&err)),
        };
        let captures = self.shared.snapshots.lock().unwrap();
        refresh.extend(self.items.iter().filter_map(|item| {
            let path = self.mirror.join(&item.path);
            let current_file = capture_file_id(&path)?;
            let matches = match captures.get(&item.path) {
                Some(capture) if !capture.mode.is_empty() => {
                    capture.mode == mode
                        && capture.file_id == current_file
                        && (capture.url.is_empty() || capture.url == item.url)
                }
                // Старое зеркало без отметки режима годится для прежнего
                // режима по умолчанию. Не используем такие файлы после смены.
                _ => previous_mode == "newest" && mode == "newest",
            };
            (self.refresh || !matches).then(|| item.path.clone())
        }));
        drop(captures);
        if previous_mode != mode {
            let temp = policy_path.with_extension("part");
            fs::create_dir_all(long_path(&self.data_dir)).map_err(|e| explain_io_error(&e))?;
            fs::write(long_path(&temp), &mode).map_err(|e| explain_io_error(&e))?;
            fs::rename(long_path(&temp), long_path(&policy_path))
                .map_err(|e| explain_io_error(&e))?;
        }
        if !refresh.is_empty() {
            self.shared.log(crate::tr::pick(
                format!(
                    "свежесть: {} файлов старше {} дней, перекачиваю",
                    refresh.len(),
                    self.refresh_days
                ),
                format!(
                    "freshness: {} files older than {} days, re-downloading",
                    refresh.len(),
                    self.refresh_days
                ),
            ));
            if let Ok(mut set) = self.shared.refresh.lock() {
                *set = refresh;
            }
        }
        let mut todo: Vec<Item> = Vec::new();
        let mut already = 0usize;
        for item in &self.items {
            let full = self.mirror.join(&item.path);
            match fs::metadata(long_path(&full)) {
                Ok(meta) if meta.len() > 0 => {
                    let stale = self
                        .shared
                        .refresh
                        .lock()
                        .map(|set| set.contains(&item.path))
                        .unwrap_or(false);
                    if stale {
                        todo.push(item.clone());
                    } else {
                        already += 1;
                        self.shared.types.lock().unwrap().slot(item.kind)[0] += 1;
                    }
                }
                _ => todo.push(item.clone()),
            }
        }
        self.shared.counters.done.store(already, Ordering::Relaxed);
        self.shared.counters.ok.store(already, Ordering::Relaxed);
        self.shared
            .counters
            .baseline
            .store(already, Ordering::Relaxed);
        self.started = Instant::now();
        self.shared.log(crate::tr::pick(
            format!("уже в папке: {already}, к скачиванию: {}", todo.len()),
            format!("already on disk: {already}, to download: {}", todo.len()),
        ));
        if todo.is_empty() {
            self.emit("download", 85.0, "", true);
            return Ok(());
        }

        let mut plan = self.path_plan();
        // Файлы появятся в зеркале: список, снятый при уборке, больше не годится.
        *self.mirror_cache.lock().unwrap() = None;
        let queue = Arc::new(Queue::new(Self::order_interleaved(&todo), already));
        queue.mark_seen(self.items.iter().map(|i| i.path.as_str()));
        let stop = Arc::new(AtomicBool::new(false));
        // Адреса, добавленные добором: после загрузки войдут в список прогона.
        let added_log: Arc<Mutex<Vec<Item>>> = Arc::new(Mutex::new(Vec::new()));

        // Оптимизированный AIMD-контроллер (Д-135)
        let controller = {
            let shared = Arc::clone(&self.shared);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut bad_streak = 0usize;
                let mut baseline_ms = 0.0f64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..10 {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    let bytes = shared.counters.win_bytes.swap(0, Ordering::Relaxed) as f64;
                    let files = shared.counters.win_files.swap(0, Ordering::Relaxed);
                    let n429 = shared.counters.win_429.swap(0, Ordering::Relaxed);
                    let n_over = shared.counters.win_overload.swap(0, Ordering::Relaxed);
                    let req_ms = shared.counters.win_req_ms.swap(0, Ordering::Relaxed);
                    let req_cnt = shared.counters.win_req_cnt.swap(0, Ordering::Relaxed);
                    let bps = bytes / 2.0;
                    *shared.counters.bps.lock().unwrap() = bps;
                    let avg_ms = if req_cnt > 0 {
                        req_ms as f64 / req_cnt as f64
                    } else {
                        0.0
                    };
                    let limit = shared.gate.limit();
                    let cap = shared.gate.cap();
                    let (next_limit, trigger_pause) = aimd_step(
                        limit,
                        cap,
                        &mut bad_streak,
                        &mut baseline_ms,
                        files,
                        bytes,
                        n429,
                        n_over,
                        avg_ms,
                    );
                    if trigger_pause {
                        shared.gate.set_limit(next_limit);
                        shared.log(crate::tr::pick(
                            format!("много 429 — пауза 120 с, потоков: {next_limit}"),
                            format!("many 429 — pause 120s, threads: {next_limit}"),
                        ));
                        shared.pause(120.0);
                    } else if next_limit != limit {
                        shared.gate.set_limit(next_limit);
                    }
                }
            })
        };

        // поток прогресса
        let progress_thread = {
            let shared = Arc::clone(&self.shared);
            let queue = Arc::clone(&queue);
            let stop = Arc::clone(&stop);
            let cb = shared.cb.get().cloned();
            let started = self.started;
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(cb) = &cb {
                        let done = shared.counters.done.load(Ordering::Relaxed);
                        let elapsed = started.elapsed().as_secs_f64().max(0.001);
                        let bps = *shared.counters.bps.lock().unwrap();
                        let types = shared.types.lock().unwrap().as_array();
                        cb(&Progress {
                            stage: "download",
                            overall: 10.0 + 75.0 * done as f32 / queue.planned().max(1) as f32,
                            text: crate::tr::pick(
                                format!("Скачано {done} из {}", queue.planned()),
                                format!("Downloaded {done} of {}", queue.planned()),
                            ),
                            done,
                            total: queue.planned(),
                            ok: shared.counters.ok.load(Ordering::Relaxed),
                            missing: shared.counters.missing.load(Ordering::Relaxed),
                            errors: shared.counters.errors.load(Ordering::Relaxed),
                            bytes: shared.counters.bytes.load(Ordering::Relaxed),
                            bps,
                            files_per_sec: (done
                                .saturating_sub(shared.counters.baseline.load(Ordering::Relaxed))
                                as f64
                                / elapsed) as f32,
                            pause: shared.pause_left(),
                            threads: shared.gate.limit(),
                            eta: if done > 0
                                && queue.planned() > done
                                && !shared.cancel.load(Ordering::Relaxed)
                            {
                                ((queue.planned().saturating_sub(done)) as f64
                                    / (done as f64 / elapsed))
                                    as u64
                            } else {
                                0
                            },
                            types,
                        });
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            })
        };

        // Добор на ходу (ФТ-152): индекс живёт, поэтому раз в две минуты
        // спрашиваем всё, что появилось после водяного знака, и ставим в очередь.
        let recheck = {
            let shared = Arc::clone(&self.shared);
            let queue = Arc::clone(&queue);
            let added_log = Arc::clone(&added_log);
            let host = self.host.clone();
            for item in &self.items {
                plan.reserve(item.path.clone());
            }
            let from = stamp_from_secs(self.watermark);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                loop {
                    // Сон дробится на секунды: иначе join ждал бы его конца и
                    // добавлял до двух минут к прогону (замер: 183 с вместо ~60).
                    // Проверка запускается по времени (120 с) или раньше, если
                    // прошло 500 файлов: на быстрой сети две минуты — это тысячи
                    // файлов, и пропущенное не вернуть (ФТ-152).
                    let mut last_seen = shared.counters.ok.load(Ordering::Relaxed);
                    for _ in 0..120 {
                        if stop.load(Ordering::Relaxed) || shared.cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_secs(1));
                        let now = shared.counters.ok.load(Ordering::Relaxed);
                        if now.saturating_sub(last_seen) >= 500 {
                            last_seen = now;
                            break;
                        }
                    }
                    let extra = format!(
                        "output=json&fl=timestamp,original,mimetype,statuscode,length,digest&filter=statuscode:200&collapse=urlkey&from={from}"
                    );
                    // Режим берём текущий: после 504 основной запрос уже перешёл на
                    // prefix, и добор должен идти так же.
                    let mode = match *shared.match_type.lock().unwrap() {
                        MatchType::Domain => "domain",
                        MatchType::Prefix => "prefix",
                    };
                    let query = format!(
                        "{}/cdx/search/cdx?url={}&matchType={mode}&{}",
                        shared.archive_base(),
                        urlencode(&host),
                        extra
                    );
                    let fetched = match shared.fetch_stream_until(&query, &stop, &mut |_, _| {}) {
                        Ok(fetched) => fetched,
                        Err(err) if err == "cancelled" => return,
                        Err(err) => {
                            // Та же человеческая причина, что и в остальных местах:
                            // сырой текст с кодом оставался только здесь.
                            let reason = explain_net(&err);
                            shared.log(crate::tr::pick(
                                format!("добор: запрос не удался — {reason}"),
                                format!("live: request failed — {reason}"),
                            ));
                            continue;
                        }
                    };
                    if fetched.status != 200 {
                        shared.log(crate::tr::pick(
                            format!("добор: индекс ответил {}", fetched.status),
                            format!("live: index answered {}", fetched.status),
                        ));
                        continue;
                    }
                    let mut best: HashMap<String, (String, String, String, u64, String)> =
                        HashMap::new();
                    for row in parse_rows(&fetched.body) {
                        fold_row(&mut best, &host, &row, &fetched.body, true);
                    }
                    let mut added = 0usize;
                    for (url, (ts, orig, mime, len, digest)) in best {
                        let item = Item {
                            path: plan.reserve(paths::url_to_local_path_in(&url, &host)),
                            kind: paths::file_type(&url),
                            url,
                            ts,
                            orig,
                            mime,
                            len,
                            digest,
                            same_as: String::new(),
                        };
                        if queue.push(item.clone()) {
                            shared.types.lock().unwrap().slot(item.kind)[1] += 1;
                            // Список адресов прогона пополняется вместе с очередью:
                            // без этого ok и файлы копии росли бы, а items, инвентарь
                            // и unique_paths — нет, и отчёт противоречил бы себе.
                            if let Ok(mut log) = added_log.lock() {
                                log.push(item);
                            }
                            added += 1;
                        }
                    }
                    if added > 0 {
                        shared
                            .counters
                            .added_live
                            .fetch_add(added, Ordering::Relaxed);
                        shared.log(crate::tr::pick(
                            format!("добор: в индекс добавилось {added} адресов"),
                            format!("live: {added} new addresses from the index"),
                        ));
                    }
                }
            })
        };

        let mut handles = Vec::new();
        let worker_count = self.workers.min(MAX_THREADS);
        for _ in 0..worker_count {
            let shared = Arc::clone(&self.shared);
            let queue = Arc::clone(&queue);
            handles.push(std::thread::spawn(move || {
                // Адрес берётся из очереди с ожиданием: пока идёт добор, очередь
                // может пополниться, и воркер не должен выходить раньше времени.
                // GateSlot захватывается только внутри сетевых шагов `fetch_one`.
                while let Some(item) = queue.pop() {
                    if shared.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    shared.fetch_one(&item);
                }
            }));
        }

        // Ждём, пока вся работа выполнена: очередь может пополняться добором,
        // поэтому закрывать её сразу нельзя — добавленные адреса потерялись бы.
        let mut last_space_check = already;
        let mut last_meta_flush = already;
        loop {
            std::thread::sleep(Duration::from_millis(300));
            if self.shared.cancel.load(Ordering::Relaxed) {
                break;
            }
            // До закрытия очереди рабочий поток не должен завершиться сам.
            if handles.iter().any(std::thread::JoinHandle::is_finished) {
                break;
            }
            let done_now = self.shared.counters.done.load(Ordering::Relaxed);
            if done_now.saturating_sub(last_meta_flush) >= 200 {
                last_meta_flush = done_now;
                self.save_content_types();
                self.save_no_snapshot();
                self.save_snapshots();
            }
            if done_now.saturating_sub(last_space_check) >= 500 {
                last_space_check = done_now;
                if let Some(free) = self.free_space()
                    && free < MIN_FREE_DURING_RUN
                {
                    let msg = crate::tr::pick(
                        format!(
                            "недостаточно места на диске во время загрузки (свободно {} МБ) — останавливаю прогон",
                            free / 1_048_576
                        ),
                        format!(
                            "not enough disk space during download ({} MB free) — stopping",
                            free / 1_048_576
                        ),
                    );
                    self.shared.log(msg.clone());
                    if let Ok(mut slot) = self.shared.disk_full_error.lock() {
                        *slot = Some(msg);
                    }
                    self.shared.cancel.store(true, Ordering::Relaxed);
                    break;
                }
            }
            if done_now >= queue.planned() {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        // Добор останавливается на ближайшей секунде и закрывает очередь;
        // воркеры выходят по закрытию, а не по «индекс за концом».
        let mut worker_failed = recheck.join().is_err();
        queue.close();
        for handle in handles {
            worker_failed |= handle.join().is_err();
        }
        // Добранные адреса становятся частью прогона: инвентарь и отчёт считаются
        // по одному списку, поэтому числа не расходятся (ФТ-154).
        let live: Vec<Item> = added_log.lock().map(|log| log.clone()).unwrap_or_default();
        if !live.is_empty() {
            let known: HashSet<String> = self.items.iter().map(|i| i.path.clone()).collect();
            let fresh = live
                .into_iter()
                .filter(|i| !known.contains(&i.path))
                .count();
            let mut all = std::mem::take(&mut self.items);
            all.extend(added_log.lock().map(|log| log.clone()).unwrap_or_default());
            all.sort_by(|a, b| a.url.cmp(&b.url));
            self.items = all;
            self.index_total += fresh;
        }
        worker_failed |= progress_thread.join().is_err();
        worker_failed |= controller.join().is_err();
        if worker_failed {
            return Err(crate::tr::t(
                "Аварийное завершение потока загрузки",
                "Download thread failed",
            )
            .into());
        }
        self.save_content_types();
        self.save_no_snapshot();
        self.save_snapshots();
        self.emit("download", 85.0, "", true);
        if let Ok(slot) = self.shared.disk_full_error.lock()
            && let Some(err) = slot.as_ref()
        {
            return Err(err.clone());
        }
        self.ensure_not_cancelled()?;
        if self.shared.counters.done.load(Ordering::Relaxed) < queue.planned() {
            return Err(
                crate::tr::t("Очередь загрузки не завершена", "Download queue incomplete").into(),
            );
        }
        Ok(())
    }
}

impl Shared {
    /// Получает снимок адреса: сначала самый свежий пригодный, затем — добор к более
    /// старым (ФТ-126, ФТ-127). Старые снимки запрашиваются только при непригодности
    /// свежего; сбой сети добором не заменяется.
    /// Взять файл ссылкой на уже скачанный (ФТ-146).
    ///
    /// Возвращает размер, если ссылка поставлена. Жёсткая ссылка работает только
    /// внутри одного тома (проверено: другой том даёт `CrossesDevices`, предел
    /// NTFS — 1024 ссылки), поэтому при отказе файл копируется: содержимое важнее
    /// экономии места.
    pub(super) fn link_shared(&self, item: &Item, canon: &str) -> Option<usize> {
        if canon == item.path {
            return None;
        }
        let from = self.mirror.join(canon);
        let to = self.mirror.join(&item.path);
        fs::metadata(long_path(&from))
            .ok()
            .filter(|m| m.len() > 0)?;
        fs::create_dir_all(long_path(to.parent()?)).ok()?;
        let tmp = self.stage_path(&to).ok()?;
        let _ = fs::remove_file(long_path(&tmp));
        let result = fs::hard_link(long_path(&from), long_path(&tmp))
            .or_else(|_| fs::copy(long_path(&from), long_path(&tmp)).map(|_| ()))
            .and_then(|_| fs::rename(long_path(&tmp), long_path(&to)));
        if result.is_err() {
            let _ = fs::remove_file(long_path(&tmp));
            return None;
        }
        let size = fs::metadata(long_path(&to)).ok()?.len() as usize;
        if let Ok(mut map) = self.shared_paths.lock() {
            map.insert(item.path.clone(), canon.to_string());
        }
        if let Ok(ct) = self.content_types.lock()
            && let Some(value) = ct.get(canon).cloned()
        {
            drop(ct);
            self.content_types
                .lock()
                .unwrap()
                .insert(item.path.clone(), value);
        }
        Some(size)
    }

    pub(super) fn fetch_one(&self, item: &Item) {
        if self.cancel.load(Ordering::Relaxed) {
            return;
        }
        let mode = self.snapshot.lock().unwrap().clone();
        let target = mode.target(&item.ts);
        let full = self.mirror.join(&item.path);
        if let Ok(meta) = fs::metadata(long_path(&full))
            && meta.len() > 0
        {
            let stale = self
                .refresh
                .lock()
                .map(|set| set.contains(&item.path))
                .unwrap_or(false);
            if !stale {
                self.counters.done.fetch_add(1, Ordering::Relaxed);
                self.counters.ok.fetch_add(1, Ordering::Relaxed);
                self.types.lock().unwrap().slot(item.kind)[0] += 1;
                return;
            }
        }

        // Уже скачанное содержимое: второй запрос не нужен (ФТ-145, ФТ-146).
        // Отпечаток приходит из индекса, поэтому проверка дешёвая.
        // Ссылка ставится только при совпадении отпечатка И снимка: отпечаток
        // относится к записи индекса, а скачивается конкретный снимок (ФТ-145).
        if !item.digest.is_empty()
            && target == item.ts
            && let Some(canon) = self
                .dedup
                .lock()
                .ok()
                .and_then(|m| m.get(&(item.digest.clone(), item.kind)).cloned())
            && canon.stamp == item.ts
            && self.link_shared(item, &canon.path).is_some()
        {
            self.counters.done.fetch_add(1, Ordering::Relaxed);
            self.counters.ok.fetch_add(1, Ordering::Relaxed);
            self.counters.shared.fetch_add(1, Ordering::Relaxed);
            self.types.lock().unwrap().slot(item.kind)[0] += 1;
            self.remember_capture(item, item.ts.clone(), &mode);
            if console_verbose() {
                self.log(crate::tr::pick(
                    format!("shared:{} — {}", canon.path, item.path),
                    format!("shared:{} — {}", canon.path, item.path),
                ));
            }
            return;
        }

        let stub = self.stub_bytes.load(Ordering::Relaxed);
        let depth = self.fallback_depth.load(Ordering::Relaxed);

        let mut result = self.attempt(item, &target, stub);
        let mut used_stamp = target.clone();
        let mut fell_back = false;

        // Добор запускается только при отсутствии или непригодности (ФТ-127).
        if depth > 0 && matches!(result, Attempt::Absent | Attempt::Unusable) {
            for stamp in self.recent_stamps(item, depth) {
                if self.cancel.load(Ordering::Relaxed) {
                    return;
                }
                if stamp == target {
                    continue;
                }
                if let Attempt::Saved { .. } = result {
                    break;
                }
                result = self.attempt(item, &stamp, stub);
                used_stamp = stamp;
                fell_back = true;
                if matches!(result, Attempt::Saved { .. } | Attempt::Failed) {
                    break;
                }
            }
        }

        self.counters.done.fetch_add(1, Ordering::Relaxed);
        match result {
            Attempt::Saved { memento } => {
                self.counters.ok.fetch_add(1, Ordering::Relaxed);
                self.counters.win_files.fetch_add(1, Ordering::Relaxed);
                self.types.lock().unwrap().slot(item.kind)[0] += 1;
                if fell_back {
                    self.counters.fallbacks.fetch_add(1, Ordering::Relaxed);
                    if console_verbose() {
                        self.log(crate::tr::pick(
                            format!(
                                "snapshot:fallback:{} — {}",
                                memento.as_deref().unwrap_or(&used_stamp),
                                item.path
                            ),
                            format!(
                                "snapshot:fallback:{} — {}",
                                memento.as_deref().unwrap_or(&used_stamp),
                                item.path
                            ),
                        ));
                    }
                }
                // Отпечаток CDX относится к точному снимку, а не к ответу
                // с другой датой или к ответу без подтверждённой даты.
                if !item.digest.is_empty()
                    && memento.as_deref() == Some(item.ts.as_str())
                    && let Ok(mut map) = self.dedup.lock()
                {
                    map.entry((item.digest.clone(), item.kind))
                        .or_insert_with(|| DedupSource {
                            path: item.path.clone(),
                            stamp: item.ts.clone(),
                        });
                }
                self.remember_capture(item, memento.unwrap_or(used_stamp), &mode);
            }
            Attempt::Absent => {
                self.counters.missing.fetch_add(1, Ordering::Relaxed);
                self.counters.no_snapshot.fetch_add(1, Ordering::Relaxed);
                if !long_path(&full).is_file() {
                    self.note_no_snapshot(item);
                }
                self.log(crate::tr::pick(
                    format!("snapshot:none — {}", item.path),
                    format!("snapshot:none — {}", item.path),
                ));
            }
            Attempt::Unusable => {
                self.counters.missing.fetch_add(1, Ordering::Relaxed);
                self.counters.no_snapshot.fetch_add(1, Ordering::Relaxed);
                if !long_path(&full).is_file() {
                    self.note_no_snapshot(item);
                }
                self.log(crate::tr::pick(
                    format!("snapshot:unusable — {}", item.path),
                    format!("snapshot:unusable — {}", item.path),
                ));
            }
            Attempt::Failed => {
                self.counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Одна попытка: `/web/<отпечаток>id_/<адрес>`.
    pub(super) fn attempt(&self, item: &Item, stamp: &str, stub: usize) -> Attempt {
        let url = format!("{}/web/{stamp}id_/{}", self.archive_base(), item.url);
        let mut transport_failed = false;
        let mut slot = GateSlot::acquire(&self.gate);
        for attempt in 0..2u32 {
            if self.cancel.load(Ordering::Relaxed) {
                return Attempt::Failed;
            }
            if self.paused.load(Ordering::Relaxed) {
                slot.suspend();
                self.wait_for_pause();
                slot.resume();
            }
            // Один запрос на файл: заголовки решают, что делать с телом, и оно же
            // пишется на диск. Раньше здесь сначала шёл `fetch` (тело в память),
            // а затем `save_to` качал тот же файл вторым запросом — трафик ×2.
            let (head, body) = match self.open(false, &url) {
                Ok(pair) => pair,
                Err(err) => {
                    if err == "cancelled" {
                        return Attempt::Failed;
                    }
                    transport_failed = true;
                    self.counters.win_overload.fetch_add(1, Ordering::Relaxed);
                    let reason = explain_net(&err);
                    self.log(crate::tr::pick(
                        format!("сеть: {reason}"),
                        format!("network: {reason}"),
                    ));
                    // Другая схема — только при отказе соединения, не при медленном ответе.
                    self.archive_failed("сеть недоступна", &err.to_string());
                    if attempt == 0 {
                        slot.suspend();
                        self.sleep(0.6);
                        slot.resume();
                    }
                    continue;
                }
            };
            let status = head.status;
            if status == 429 {
                drain_short(body);
                self.counters.win_429.fetch_add(1, Ordering::Relaxed);
                // Ограничение частоты — состояние транспорта. Раньше после двух
                // 429 адрес помечался как «снимка нет» и выпадал из прогонов на
                // неделю (TTL), хотя снимок в архиве есть.
                transport_failed = true;
                let wait = head.retry_after.unwrap_or(20.0 * (attempt + 1) as f64);
                self.log(crate::tr::pick(
                    format!("429: пауза {wait:.0} с"),
                    format!("429: pause {wait:.0}s"),
                ));
                if attempt == 0 {
                    slot.suspend();
                    self.sleep(wait);
                    slot.resume();
                }
                continue;
            }
            if status == 404 {
                drain_short(body);
                return Attempt::Absent;
            }
            if status == 200 {
                // 200 — тело того же ответа пишется в файл потоком.
                match self.save_body(head, body, &self.mirror.join(&item.path)) {
                    Ok(saved) => {
                        return match self.commit(item, &saved, stub) {
                            Ok(Some(done)) => done,
                            Ok(None) => Attempt::Unusable,
                            Err(err) => {
                                let _ = fs::remove_file(long_path(&saved.tmp));
                                let reason = explain_io_error(&err);
                                self.log(crate::tr::pick(
                                    format!("запись: {reason}"),
                                    format!("write: {reason}"),
                                ));
                                Attempt::Failed
                            }
                        };
                    }
                    Err(SaveErr::Cancelled) => return Attempt::Failed,
                    Err(SaveErr::Io(err)) => {
                        self.log(crate::tr::pick(
                            format!("запись: {err}"),
                            format!("write: {err}"),
                        ));
                        return Attempt::Failed;
                    }
                    Err(SaveErr::Stream(err)) => {
                        transport_failed = true;
                        self.counters.win_overload.fetch_add(1, Ordering::Relaxed);
                        let reason = explain_net(&err);
                        self.log(crate::tr::pick(
                            format!("сеть (поток): {reason}"),
                            format!("network (stream): {reason}"),
                        ));
                        if attempt == 0 {
                            slot.suspend();
                            self.sleep(0.6);
                            slot.resume();
                        }
                        continue;
                    }
                }
            }
            drain_short(body);
            // 3xx без пригодного содержимого и прочие коды: содержимого нет.
            if (300..400).contains(&status) {
                return Attempt::Unusable;
            }
            transport_failed = true;
            if status >= 500 {
                self.counters.win_overload.fetch_add(1, Ordering::Relaxed);
            }
            if attempt == 0 {
                slot.suspend();
                self.sleep(head.retry_after.unwrap_or(0.8));
                slot.resume();
            }
        }
        if transport_failed {
            Attempt::Failed
        } else {
            Attempt::Unusable
        }
    }
}
