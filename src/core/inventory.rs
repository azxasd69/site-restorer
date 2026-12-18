use super::*;

impl Engine {
    /// Запрос списка адресов: одна строка на адрес, самый ранний снимок, длина записи.
    pub(super) fn quick_query(&self, from: Option<&str>) -> String {
        let mut extra = String::from(
            "output=json&fl=timestamp,original,mimetype,statuscode,length,digest&filter=statuscode:200&collapse=urlkey",
        );
        extra.push_str("&limit=");
        extra.push_str(&QUICK_LIMIT.to_string());
        if let Some(from) = from {
            extra.push_str("&from=");
            extra.push_str(from);
        }
        if let Some(to) = self.window_to() {
            extra.push_str("&to=");
            extra.push_str(&to);
        }
        self.cdx_query(&extra)
    }

    /// Страница индекса в резервном постраничном обходе.
    pub(super) fn paged_query(&self, page: usize) -> String {
        let mut extra = format!(
            "output=json&fl=timestamp,original,mimetype,statuscode,length,digest&filter=statuscode:200&collapse=urlkey&limit={PAGE_LIMIT}&page={page}"
        );
        if let Some(from) = &self.since {
            extra.push_str("&from=");
            extra.push_str(from);
        }
        if let Some(to) = self.window_to() {
            extra.push_str("&to=");
            extra.push_str(&to);
        }
        self.cdx_query(&extra)
    }

    /// Запрос к CDX для основного адреса.
    pub(super) fn cdx_query(&self, extra: &str) -> String {
        let match_type = match *self.shared.match_type.lock().unwrap() {
            MatchType::Domain => "domain",
            MatchType::Prefix => "prefix",
        };
        format!(
            "{}/cdx/search/cdx?url={}&matchType={}&{}",
            self.shared.archive_base(),
            urlencode(&self.host),
            match_type,
            extra
        )
    }

    /// Текущий режим сопоставления (для сравнения до и после переключения).
    pub(super) fn match_type_now(&self) -> MatchType {
        *self.shared.match_type.lock().unwrap()
    }

    /// Переключить режим сопоставления (ФТ-149): на 504 домен не отдаётся,
    /// а префикс отвечает. Пишем в журнал один раз, чтобы не засорять вывод.
    pub(super) fn switch_match_type(&self, reason: &str) {
        let mut current = self.shared.match_type.lock().unwrap();
        if *current == MatchType::Domain {
            *current = MatchType::Prefix;
            self.shared.log(crate::tr::pick(
                format!("CDX: режим domain недоступен ({reason}), переключаюсь на prefix"),
                format!("CDX: domain mode unavailable ({reason}), switching to prefix"),
            ));
        }
    }

    /// Верхняя граница окна индекса (ФТ-151): время старта инвентаризации.
    ///
    /// Нужна, чтобы «полнота» была проверяемой: индекс живёт, и один и тот же
    /// запрос в разные минуты отдаёт разное число строк.
    pub(super) fn window_to(&self) -> Option<String> {
        (self.watermark > 0).then(|| stamp_from_secs(self.watermark))
    }

    pub(super) fn inventory(&mut self) -> Result<(), String> {
        // Водяной знак фиксируется до первого запроса: всё, что появится в архиве
        // позже, добрается отдельным проходом (ФТ-151, ФТ-152).
        self.watermark = now_secs();
        self.index_truncated = false;
        self.emit(
            "inventory",
            2.0,
            crate::tr::t("оценка объёма архива", "estimating archive size"),
            true,
        );
        let mut pages = 1usize;
        // Известна ли оценка объёма: без неё пустой ответ нельзя считать
        // доказательством «страниц нет вовсе».
        let mut estimate_ok = false;
        for est_try in 0..3u32 {
            match self
                .shared
                .fetch(&self.cdx_query("showNumPages=true&output=json"))
            {
                Ok(fetched) if fetched.status == 200 => {
                    if let Some(n) = parse_pages(&String::from_utf8_lossy(&fetched.body)) {
                        pages = n;
                        estimate_ok = true;
                        self.index_expected_pages = n;
                    }
                    break;
                }
                Ok(fetched) if (fetched.status == 429 || fetched.status >= 500) && est_try < 2 => {
                    self.shared.log(format!(
                        "CDX: оценка недоступна (HTTP {}), повтор {}/3",
                        fetched.status,
                        est_try + 2
                    ));
                    let wait = fetched.retry_after.unwrap_or(2.0 * (est_try + 1) as f64);
                    self.shared.sleep(wait);
                }
                Ok(fetched) => {
                    self.shared
                        .log(format!("CDX: оценка недоступна (HTTP {})", fetched.status));
                    break;
                }
                Err(err) => {
                    if self.shared.cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".to_string());
                    }
                    self.shared.archive_failed("оценка недоступна", &err);
                    if est_try < 2 {
                        self.shared.sleep(2.0 * (est_try + 1) as f64);
                    } else {
                        let reason = explain_net(&err);
                        self.shared.log(crate::tr::pick(
                            format!("CDX: оценка — {reason}"),
                            format!("CDX: estimate failed: {reason}"),
                        ));
                    }
                }
            }
        }

        // Быстрый запрос выполняется ВСЕГДА: постраничный режим (`page=N`) у
        // web.archive.org поддерживается не для всех сайтов и бывает пустым,
        // а запрос с limit=50000 отдаёт те же данные.
        // Строки индекса свёртываются в карту сразу, а не копятся в Vec:
        // 200 страниц по 20 000 строк давали до 4 млн строк в памяти (2.4).
        let mut best: HashMap<String, (String, String, String, u64, String)> = HashMap::new();
        // Сколько строк разобрано: для проверки усечения и для отчёта.
        let mut parsed_rows = 0usize;
        // Если showNumPages точно говорит, что страниц больше одной, быстрый запрос
        // без &page= может отдать только первый блок (наблюдалось на prokupol.ru:
        // 518 вместо 1639) — идём сразу на постраничный обход 0..pages (П-Д1).
        let force_paging = estimate_ok && pages > 1;
        if !force_paging {
            self.emit(
                "inventory",
                4.0,
                crate::tr::t("получение списка адресов", "fetching the address list"),
                true,
            );
        }
        for attempt in 0..ARCHIVE_TRIES {
            if force_paging {
                break;
            }
            // Запрос собирается на каждой попытке: при 504 режим сопоставления
            // переключается, и повтор должен уйти уже в новом режиме (ФТ-149).
            let quick = self.quick_query(self.since.as_deref());
            let result = {
                let started = Instant::now();
                let mut on_index = |bytes: u64, lines: usize| {
                    let secs = started.elapsed().as_secs_f64();
                    let overall = 4.0 + 4.0 * (1.0 - (-secs / 15.0).exp()) as f32;
                    self.emit(
                        "inventory",
                        overall,
                        &crate::tr::pick(
                            format!(
                                "{} · записей ~{} · {secs:.0} с",
                                size_text(bytes),
                                lines.saturating_sub(1)
                            ),
                            format!(
                                "{} · records ~{} · {secs:.0} s",
                                size_text(bytes),
                                lines.saturating_sub(1)
                            ),
                        ),
                        false,
                    );
                };
                self.shared.fetch_stream(&quick, &mut on_index)
            };
            match result {
                Ok(fetched) if fetched.status == 200 => {
                    let chunk = parse_rows(&fetched.body);
                    parsed_rows = chunk.len();
                    for row in &chunk {
                        fold_row(&mut best, &self.host, row, &fetched.body, true);
                    }
                    if !chunk.is_empty() {
                        break;
                    }
                }
                Ok(fetched) => {
                    let code = fetched.status;
                    let retry = fetched.retry_after;
                    self.shared.log(crate::tr::pick(
                        format!("CDX: список — HTTP {code}"),
                        format!("CDX: list — HTTP {code}"),
                    ));
                    // 504 на крупном домене — отказ режима domain: префикс отвечает.
                    if code == 504 {
                        self.switch_match_type("HTTP 504");
                    }
                    if code == 429 || code >= 500 {
                        // Отказ сервера, а не отсутствие страниц: иначе прогон
                        // заканчивался словами «archive has no pages». Признак
                        // снимается, если список всё же получен (ниже).
                        self.inv_failed = true;
                        let wait = retry.unwrap_or(10.0 * (attempt + 1) as f64);
                        self.shared.sleep(wait);
                        continue;
                    }
                    // Код ошибки вместо пустого ответа — отказ индекса, а не «нет страниц».
                    if code != 200 {
                        self.inv_failed = true;
                    }
                    break;
                }
                Err(err) => {
                    // Остановка пользователем — не ошибка списка: выходим сразу,
                    // иначе журнал заполняется «ошибка cancelled» и прогон ждёт паузу.
                    if self.shared.cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".to_string());
                    }
                    let reason = explain_net(&err);
                    self.shared.log(crate::tr::pick(
                        format!("CDX: список — {reason}"),
                        format!("CDX: list failed: {reason}"),
                    ));
                    self.shared
                        .archive_failed("список недоступен", &err.to_string());
                    self.inv_failed = true;
                    let wait = 5.0 * (1u32 << attempt.min(4)) as f64;
                    self.shared.log(crate::tr::pick(
                        format!(
                            "CDX: пауза {wait:.0} с, попытка {}/{ARCHIVE_TRIES}",
                            attempt + 2
                        ),
                        format!(
                            "CDX: pause {wait:.0}s, attempt {}/{ARCHIVE_TRIES}",
                            attempt + 2
                        ),
                    ));
                    self.shared.sleep(wait);
                    continue;
                }
            }
            break;
        }
        if !best.is_empty() {
            // Список получен, пусть и со второй попытки: отказом это не считаем.
            // Раньше признак ставился на первой сетевой ошибке и не снимался,
            // поэтому отчёт показывал «адресов 1638, индекс не получен».
            self.inv_failed = false;
        }
        // Пустой ответ при известной оценке (одна страница) и без фильтров по
        // времени означает «в архиве нет страниц»: постраничный обход ничего не
        // найдёт, а стоит минуты ожидания на 4 % (визуальный тест 14.11.2026).
        let empty_for_sure = best.is_empty()
            && estimate_ok
            && pages <= 1
            && self.since.is_none()
            && self.window_to().is_none();
        let mut need_paging = force_paging;
        if force_paging {
            self.shared.log(crate::tr::pick(
                format!("CDX: индекс состоит из {pages} страниц — запускаю постраничный обход"),
                format!("CDX: index has {pages} pages — starting paged crawl"),
            ));
        } else if empty_for_sure {
            self.shared.log(crate::tr::t(
                "CDX: в архиве нет страниц для этого адреса",
                "CDX: the archive has no pages for this address",
            ));
        } else if best.is_empty() {
            self.shared.log(crate::tr::t(
                "CDX: быстрый запрос пуст — постраничный обход",
                "CDX: quick query empty — switching to paging",
            ));
            pages = pages.max(2);
            need_paging = true;
        } else if parsed_rows + QUICK_SLACK >= QUICK_LIMIT {
            // Оказаться у самой границы можно и на полном индексе: тогда обход
            // просто пройдёт целиком и снимет признак усечения (ниже).
            self.index_truncated = true;
            need_paging = true;
            self.shared.log(crate::tr::pick(
                format!("CDX: список обрезан на {QUICK_LIMIT} адресах"),
                format!("CDX: address list truncated at {QUICK_LIMIT}"),
            ));
        } else if !estimate_ok {
            // Если оценка числа страниц не ответила, проверяем page=1, чтобы
            // не принять 1-ю страницу за весь индекс (П-Д1).
            match self
                .shared
                .fetch_stream(&self.paged_query(1), &mut |_, _| {})
            {
                Ok(fetched) if fetched.status == 200 => {
                    let extra = parse_rows(&fetched.body);
                    if extra.is_empty() {
                        self.index_pages = 1;
                    } else {
                        self.shared.log(crate::tr::t(
                            "CDX: без оценки обнаружена следующая страница — запускаю полный обход",
                            "CDX: next page found without estimate — switching to full paging",
                        ));
                        best.clear();
                        pages = pages.max(2);
                        need_paging = true;
                    }
                }
                _ => {
                    self.index_pages = 1;
                    self.index_truncated = true;
                    self.shared.log(crate::tr::t(
                        "CDX: оценка недоступна, вторая страница не ответила — полнота индекса не подтверждена",
                        "CDX: estimate unavailable and page 2 failed — index completeness unverified",
                    ));
                }
            }
        } else {
            // Оценка показала 1 страницу и быстрый запрос уложился в порог.
            self.index_pages = 1;
        }
        let estimate_known = estimate_ok && pages > 1;
        if need_paging {
            let max_pages = if self.index_max_pages == 0 {
                if estimate_known { pages } else { usize::MAX }
            } else if estimate_known {
                pages.min(self.index_max_pages).max(1)
            } else {
                self.index_max_pages
            };
            let shown_pages = if max_pages == usize::MAX {
                pages.max(2)
            } else {
                max_pages
            };
            if estimate_known && max_pages < pages {
                self.index_truncated = true;
                self.shared.log(crate::tr::pick(
                    format!(
                        "CDX: индекс обрезан: {max_pages} страниц из {pages} (--index-max-pages)"
                    ),
                    format!(
                        "CDX: index truncated: {max_pages} pages of {pages} (--index-max-pages)"
                    ),
                ));
            }
            // Обход закончился на странице короче PAGE_LIMIT — индекс собран целиком.
            let mut finished = false;
            let mut restarted = false;
            if estimate_known && max_pages > 1 {
                // Параллельный обход известных страниц (Д-136): 2 потока при старте,
                // сброс до 1 при 503/429 и до ARCHIVE_TRIES (5) попыток на страницу.
                'restart_par: loop {
                    if self.shared.cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".to_string());
                    }
                    let next_page = AtomicUsize::new(0);
                    let cdx_limit = AtomicUsize::new(2usize.min(max_pages));
                    let cdx_inflight = Mutex::new(0usize);
                    let cdx_cv = Condvar::new();
                    let abort_restart = AtomicBool::new(false);
                    let done_pages = AtomicUsize::new(0);
                    let ok_pages = AtomicUsize::new(0);
                    let failed_any = AtomicBool::new(false);
                    let empty_early = AtomicBool::new(false);
                    let best_lock = Mutex::new(&mut best);

                    let n_workers = 2usize.min(max_pages);
                    std::thread::scope(|s| {
                        for wid in 0..n_workers {
                            let next_page = &next_page;
                            let cdx_limit = &cdx_limit;
                            let cdx_inflight = &cdx_inflight;
                            let cdx_cv = &cdx_cv;
                            let abort_restart = &abort_restart;
                            let done_pages = &done_pages;
                            let ok_pages = &ok_pages;
                            let failed_any = &failed_any;
                            let empty_early = &empty_early;
                            let best_lock = &best_lock;
                            let this = &*self;
                            s.spawn(move || {
                                if wid > 0 {
                                    std::thread::sleep(Duration::from_millis(150));
                                }
                                loop {
                                    if this.shared.cancel.load(Ordering::Relaxed)
                                        || abort_restart.load(Ordering::Relaxed)
                                    {
                                        return;
                                    }
                                    let page_no = next_page.fetch_add(1, Ordering::Relaxed);
                                    if page_no >= max_pages {
                                        return;
                                    }
                                    let query = this.paged_query(page_no);
                                    let mut attempts = 0u32;
                                    loop {
                                        if this.shared.cancel.load(Ordering::Relaxed)
                                            || abort_restart.load(Ordering::Relaxed)
                                        {
                                            return;
                                        }
                                        {
                                            let mut inf = cdx_inflight.lock().unwrap();
                                            while *inf >= cdx_limit.load(Ordering::Relaxed) {
                                                inf = cdx_cv.wait(inf).unwrap();
                                            }
                                            *inf += 1;
                                        }
                                        this.emit(
                                            "inventory",
                                            4.0 + 4.0 * page_no as f32 / shown_pages as f32,
                                            &crate::tr::pick(
                                                format!("CDX: страница {} из {}", page_no + 1, max_pages),
                                                format!("CDX: page {} of {}", page_no + 1, max_pages),
                                            ),
                                            true,
                                        );
                                        let result = {
                                            let started = Instant::now();
                                            let mut on_page = |bytes: u64, lines: usize| {
                                                let secs = started.elapsed().as_secs_f64();
                                                let inner = 1.0 - (-secs / 15.0).exp();
                                                let overall = 4.0
                                                    + 4.0 * (page_no as f32 + inner as f32)
                                                        / shown_pages as f32;
                                                this.emit(
                                                    "inventory",
                                                    overall,
                                                    &crate::tr::pick(
                                                        format!(
                                                            "CDX: страница {} · {} · записей ~{} · {secs:.0} с",
                                                            page_no + 1,
                                                            size_text(bytes),
                                                            lines.saturating_sub(1)
                                                        ),
                                                        format!(
                                                            "CDX: page {} · {} · records ~{} · {secs:.0} s",
                                                            page_no + 1,
                                                            size_text(bytes),
                                                            lines.saturating_sub(1)
                                                        ),
                                                    ),
                                                    false,
                                                );
                                            };
                                            this.shared.fetch_stream(&query, &mut on_page)
                                        };
                                        {
                                            let mut inf = cdx_inflight.lock().unwrap();
                                            *inf = inf.saturating_sub(1);
                                            cdx_cv.notify_all();
                                        }
                                        match result {
                                            Ok(fetched) if fetched.status == 200 => {
                                                let chunk = parse_rows(&fetched.body);
                                                if chunk.is_empty() {
                                                    if page_no == 0 && !restarted {
                                                        let before = this.match_type_now();
                                                        this.switch_match_type("пустая первая страница");
                                                        if this.match_type_now() != before {
                                                            abort_restart.store(true, Ordering::Relaxed);
                                                            return;
                                                        }
                                                    }
                                                    empty_early.store(true, Ordering::Relaxed);
                                                    done_pages.fetch_add(1, Ordering::Relaxed);
                                                    break;
                                                }
                                                {
                                                    let mut guard = best_lock.lock().unwrap();
                                                    for row in &chunk {
                                                        fold_row(
                                                            *guard,
                                                            &this.host,
                                                            row,
                                                            &fetched.body,
                                                            true,
                                                        );
                                                    }
                                                }
                                                ok_pages.fetch_add(1, Ordering::Relaxed);
                                                done_pages.fetch_add(1, Ordering::Relaxed);
                                                break;
                                            }
                                            Ok(fetched) => {
                                                let code = fetched.status;
                                                let retry = fetched.retry_after;
                                                if code == 504 && !restarted {
                                                    let before = this.match_type_now();
                                                    this.switch_match_type("HTTP 504 на странице");
                                                    if this.match_type_now() != before {
                                                        abort_restart.store(true, Ordering::Relaxed);
                                                        return;
                                                    }
                                                }
                                                if code == 429 || code >= 500 {
                                                    cdx_limit.store(1, Ordering::Relaxed);
                                                    attempts += 1;
                                                    if attempts >= ARCHIVE_TRIES {
                                                        this.shared.log(format!(
                                                            "CDX: страница {} — HTTP {code} после {attempts} попыток, пропускаю",
                                                            page_no + 1
                                                        ));
                                                        failed_any.store(true, Ordering::Relaxed);
                                                        done_pages.fetch_add(1, Ordering::Relaxed);
                                                        break;
                                                    }
                                                    let wait = retry.unwrap_or(10.0 * attempts as f64).min(30.0);
                                                    this.shared.log(crate::tr::pick(
                                                        format!("CDX: HTTP {code} (стр. {}), пауза {wait:.0} с", page_no + 1),
                                                        format!("CDX: HTTP {code} (page {}), pause {wait:.0}s", page_no + 1),
                                                    ));
                                                    this.shared.sleep(wait);
                                                    continue;
                                                }
                                                this.shared.log(crate::tr::pick(
                                                    format!("CDX: страница {} — HTTP {code}", page_no + 1),
                                                    format!("CDX: page {} — HTTP {code}", page_no + 1),
                                                ));
                                                failed_any.store(true, Ordering::Relaxed);
                                                done_pages.fetch_add(1, Ordering::Relaxed);
                                                break;
                                            }
                                            Err(err) => {
                                                if this.shared.cancel.load(Ordering::Relaxed) {
                                                    return;
                                                }
                                                cdx_limit.store(1, Ordering::Relaxed);
                                                attempts += 1;
                                                this.shared.archive_failed(
                                                    "страница недоступна",
                                                    &err.to_string(),
                                                );
                                                if attempts >= ARCHIVE_TRIES {
                                                    let reason = explain_net(&err);
                                                    this.shared.log(crate::tr::pick(
                                                        format!("CDX: страница {} — {reason}", page_no + 1),
                                                        format!("CDX: page {} failed: {reason}", page_no + 1),
                                                    ));
                                                    failed_any.store(true, Ordering::Relaxed);
                                                    done_pages.fetch_add(1, Ordering::Relaxed);
                                                    break;
                                                }
                                                this.shared.sleep(5.0 * attempts as f64);
                                                continue;
                                            }
                                        }
                                    }
                                }
                            });
                        }
                    });
                    if self.shared.cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".to_string());
                    }
                    if abort_restart.load(Ordering::Relaxed) && !restarted {
                        restarted = true;
                        best.clear();
                        self.index_pages = 0;
                        continue 'restart_par;
                    }
                    self.index_pages = ok_pages.load(Ordering::Relaxed);
                    if empty_early.load(Ordering::Relaxed) {
                        self.index_truncated = true;
                        self.shared.log(crate::tr::t(
                            "CDX: пустая страница — индекс остаётся обрезанным",
                            "CDX: empty page — the index stays truncated",
                        ));
                    }
                    if failed_any.load(Ordering::Relaxed) {
                        self.inv_failed = true;
                    } else if self.index_pages >= pages
                        && max_pages >= pages
                        && !empty_early.load(Ordering::Relaxed)
                    {
                        finished = true;
                    }
                    break 'restart_par;
                }
            } else {
                let mut page = 0usize;
                let mut attempts = 0u32;
                while page < max_pages {
                    if self.shared.cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".to_string());
                    }
                    let query = self.paged_query(page);
                    let page_no = page;
                    self.emit(
                        "inventory",
                        4.0 + 4.0 * page_no as f32 / shown_pages as f32,
                        &crate::tr::pick(
                            format!("CDX: страница {} из {}", page_no + 1, max_pages),
                            format!("CDX: page {} of {}", page_no + 1, max_pages),
                        ),
                        true,
                    );
                    let result = {
                        let started = Instant::now();
                        let mut on_page = |bytes: u64, lines: usize| {
                            let secs = started.elapsed().as_secs_f64();
                            let inner = 1.0 - (-secs / 15.0).exp();
                            let overall =
                                4.0 + 4.0 * (page_no as f32 + inner as f32) / shown_pages as f32;
                            self.emit(
                                "inventory",
                                overall,
                                &crate::tr::pick(
                                    format!(
                                        "CDX: страница {} · {} · записей ~{} · {secs:.0} с",
                                        page_no + 1,
                                        size_text(bytes),
                                        lines.saturating_sub(1)
                                    ),
                                    format!(
                                        "CDX: page {} · {} · records ~{} · {secs:.0} s",
                                        page_no + 1,
                                        size_text(bytes),
                                        lines.saturating_sub(1)
                                    ),
                                ),
                                false,
                            );
                        };
                        self.shared.fetch_stream(&query, &mut on_page)
                    };
                    match result {
                        Ok(fetched) if fetched.status == 200 => {
                            attempts = 0;
                            let chunk = parse_rows(&fetched.body);
                            let got = chunk.len();
                            if got == 0 && page == 0 {
                                let before = self.match_type_now();
                                self.switch_match_type("пустая первая страница");
                                if self.match_type_now() != before && !restarted {
                                    restarted = true;
                                    best.clear();
                                    attempts = 0;
                                    self.index_pages = 0;
                                    continue;
                                }
                                self.shared.log(crate::tr::t(
                                    "CDX: постраничный обход не отдаёт записей — индекс остаётся обрезанным",
                                    "CDX: paging returns nothing — the index stays truncated",
                                ));
                                break;
                            }
                            if got == 0 {
                                if !estimate_known {
                                    finished = true;
                                } else {
                                    self.index_truncated = true;
                                    self.shared.log(crate::tr::t(
                                        "CDX: пустая страница — индекс остаётся обрезанным",
                                        "CDX: empty page — the index stays truncated",
                                    ));
                                }
                                break;
                            }
                            for row in &chunk {
                                fold_row(&mut best, &self.host, row, &fetched.body, true);
                            }
                            page += 1;
                            self.index_pages = page;
                            if estimate_known && page >= pages && max_pages >= pages {
                                finished = true;
                                break;
                            }
                            continue;
                        }
                        Ok(fetched) => {
                            let code = fetched.status;
                            let retry = fetched.retry_after;
                            if code == 504 {
                                let before = self.match_type_now();
                                self.switch_match_type("HTTP 504 на странице");
                                if self.match_type_now() != before && !restarted {
                                    restarted = true;
                                    best.clear();
                                    page = 0;
                                    attempts = 0;
                                    continue;
                                }
                            }
                            if code == 429 || code >= 500 {
                                attempts += 1;
                                if attempts >= ARCHIVE_TRIES {
                                    self.shared.log(format!(
                                        "CDX: страница {} — HTTP {code} после {attempts} попыток, останавливаюсь",
                                        page + 1
                                    ));
                                    self.inv_failed = true;
                                    break;
                                }
                                let wait = retry.unwrap_or(15.0);
                                self.shared.log(crate::tr::pick(
                                    format!("CDX: HTTP {code}, пауза {wait:.0} с"),
                                    format!("CDX: HTTP {code}, pause {wait:.0}s"),
                                ));
                                self.shared.sleep(wait);
                                continue;
                            }
                            self.shared.log(crate::tr::pick(
                                format!("CDX: страница {} — HTTP {code}", page + 1),
                                format!("CDX: page {} — HTTP {code}", page + 1),
                            ));
                            self.inv_failed = true;
                            break;
                        }
                        Err(err) => {
                            attempts += 1;
                            self.shared
                                .archive_failed("страница недоступна", &err.to_string());
                            if attempts >= ARCHIVE_TRIES {
                                let reason = explain_net(&err);
                                self.shared.log(crate::tr::pick(
                                    format!("CDX: страница {} — {reason}", page + 1),
                                    format!("CDX: page {} failed: {reason}", page + 1),
                                ));
                                self.inv_failed = true;
                                break;
                            }
                            self.shared.sleep(5.0);
                            continue;
                        }
                    }
                }
            }
            if finished {
                // Обход прошёл до конца: прежнее усечение больше не действует,
                // а прежние сетевые отказы на страницах уже не важны.
                self.index_truncated = false;
                self.inv_failed = false;
            } else if self.index_truncated && !self.inv_failed {
                self.shared.log(crate::tr::pick(
                    format!(
                        "CDX: обход не дал полного индекса (страниц {}) — копия останется неполной",
                        self.index_pages
                    ),
                    format!(
                        "CDX: paging did not cover the index ({} pages) — the copy will stay incomplete",
                        self.index_pages
                    ),
                ));
            }
        }

        // Окно по дате (ФТ-128): страницы берутся из окна, ресурсы — из полной истории,
        // иначе современная страница останется без старых картинок и стилей.
        if let Some(since) = self.since.clone() {
            self.shared.log(crate::tr::pick(
                format!("адреса ограничены окном с {since}: страницы — из окна, ресурсы — вся история"),
                format!("address list limited from {since}: pages from the window, assets from full history"),
            ));
            let full = self.quick_query(None);
            if let Ok(fetched) = self.shared.fetch_stream(&full, &mut |_, _| {})
                && fetched.status == 200
            {
                // Из полной истории добираются только ресурсы: страницы уже взяты
                // из окна, поэтому `from_window = false`.
                for row in parse_rows(&fetched.body) {
                    fold_row(&mut best, &self.host, &row, &fetched.body, false);
                }
            }
        }

        // Дополнительные хосты/поддомены (--include-host или при переходе на prefix, Д-142).
        for inc in self.include_hosts.clone() {
            if inc == self.host {
                continue;
            }
            let extra = format!(
                "output=json&fl=timestamp,original,mimetype,statuscode,length,digest&filter=statuscode:200&collapse=urlkey&limit={QUICK_LIMIT}"
            );
            let q = format!(
                "{}/cdx/search/cdx?url={}&matchType=prefix&{}",
                self.shared.archive_base(),
                urlencode(&inc),
                extra
            );
            for _ in 0..3u32 {
                if let Ok(fetched) = self.shared.fetch_stream(&q, &mut |_, _| {})
                    && fetched.status == 200
                {
                    for row in parse_rows(&fetched.body) {
                        fold_row(&mut best, &self.host, &row, &fetched.body, true);
                    }
                    break;
                }
                self.shared.sleep(2.0);
            }
        }

        // Один путь копии — одна версия (ФТ-131): из адресов, дающих один файл,
        // остаётся самый свежий снимок; остальные не скачиваются вовсе.
        let mut by_path: HashMap<String, Item> = HashMap::with_capacity(best.len());
        let mut collisions = 0usize;
        for (url, (ts, orig, mime, len, digest)) in best {
            let item = Item {
                path: paths::url_to_local_path_in(&url, &self.host),
                kind: paths::file_type(&url),
                url,
                ts,
                orig,
                mime,
                len,
                digest,
                same_as: String::new(),
            };
            match by_path.get(&item.path) {
                Some(prev) if keep_previous(&item, prev) => {
                    collisions += 1;
                }
                Some(_) => {
                    collisions += 1;
                    by_path.insert(item.path.clone(), item);
                }
                None => {
                    by_path.insert(item.path.clone(), item);
                }
            }
        }
        self.shared
            .counters
            .collisions
            .store(collisions, Ordering::Relaxed);
        if collisions > 0 {
            self.shared.log(crate::tr::pick(
                format!("одна страница на несколько адресов: отброшено {collisions}"),
                format!("one file per several addresses: {collisions} dropped"),
            ));
        }

        let mut items: Vec<Item> = by_path.into_values().collect();
        items.sort_by(|a, b| a.url.cmp(&b.url));
        let mut plan = self.path_plan();
        for item in &mut items {
            item.path = plan.reserve(std::mem::take(&mut item.path));
        }
        drop(plan);
        // Адреса, у которых снимка нет, повторяются не каждый прогон (ФТ-135).
        if self.retry_missing_days > 0 && self.snapshot == SnapshotMode::Newest && !self.refresh {
            let known = self.load_no_snapshot();
            if !known.is_empty() {
                let ttl = u64::from(self.retry_missing_days) * 86_400;
                let now = now_secs();
                let before = items.len();
                items.retain(|item| match known.get(&item.url) {
                    Some(checked) => now.saturating_sub(*checked) >= ttl,
                    None => true,
                });
                let skipped = before - items.len();
                if skipped > 0 {
                    self.shared.log(crate::tr::pick(
                        format!(
                            "без снимка: {} адресов пропущено до повтора через {} дней",
                            skipped, self.retry_missing_days
                        ),
                        format!(
                            "no snapshot: {} addresses skipped until retry in {} days",
                            skipped, self.retry_missing_days
                        ),
                    ));
                }
            }
        }
        // Число адресов индекса фиксируется до пользовательского --limit (ФТ-154):
        // иначе при работе без лимита счётчик оставался нулевым.
        self.index_total = items.len();
        if self.limit > 0 {
            self.limit_skipped = items.len().saturating_sub(self.limit);
            // Д-103: по `urlkey` первыми идут мусорные адреса (`/%22`, `/%22Cern`),
            // поэтому проба на 20 адресах показывала не сайт, а его обломки. Порядок:
            // главная, затем корневые разделы по числу страниц, затем остальное.
            items = limit_order(items);
            items.truncate(self.limit);
        }
        {
            let mut types = self.shared.types.lock().unwrap();
            for item in &items {
                types.slot(item.kind)[1] += 1;
            }
        }
        fs::create_dir_all(long_path(&self.data_dir)).map_err(|e| explain_io_error(&e))?;
        self.write_inventory(&items)?;
        self.items = items;
        if self.items.is_empty() {
            return Err(if self.inv_failed {
                "archive unavailable".to_string()
            } else {
                "archive has no pages for this address".to_string()
            });
        }
        self.shared.log(crate::tr::pick(
            format!(
                "индекс: страниц {}, адресов {}, {}",
                self.index_pages,
                self.index_total,
                if self.inv_failed {
                    "не получен"
                } else if self.index_truncated {
                    "обрезан"
                } else {
                    "полон"
                }
            ),
            format!(
                "index: {} pages, {} addresses, {}",
                self.index_pages,
                self.index_total,
                if self.inv_failed {
                    "failed"
                } else if self.index_truncated {
                    "truncated"
                } else {
                    "complete"
                }
            ),
        ));
        self.shared.log(crate::tr::pick(
            format!("адресов найдено: {}", self.items.len()),
            format!("addresses found: {}", self.items.len()),
        ));
        // Отказ индекса (503 или ограничение частоты) выглядит как домен из одной страницы:
        // копия формально успешна, но пуста. Говорим об этом прямо.
        if self.items.len() == 1 && self.inv_failed {
            self.shared.log(crate::tr::pick(
                "архив отдал только главную страницу — вероятен отказ индекса (503 или предел частоты), повторите прогон позже"
                    .to_string(),
                "the archive returned the front page only — the index likely refused (503 or rate limit); retry later"
                    .to_string(),
            ));
        }
        self.emit("inventory", 8.0, "", true);
        Ok(())
    }

    /// Записать инвентарь: заголовок с состоянием индекса и строки адресов.
    ///
    /// Вызывается дважды: после сбора списка и повторно после загрузки — вторым
    /// проходом заполняется `same_as` у файлов, полученных ссылкой (ФТ-146).
    pub(super) fn write_inventory(&self, items: &[Item]) -> Result<(), String> {
        fs::create_dir_all(long_path(&self.data_dir)).map_err(|e| explain_io_error(&e))?;
        // Заголовок инвентаря (ФТ-151): водяной знак и состояние индекса.
        // `read_inventory` такие строки пропускает: в них нет поля `url`.
        let mut inv = format!(
            "{{\"index\":{{\"watermark\":{},\"pages\":{},\"total\":{},\"truncated\":{},\"failed\":{},\"skipped\":{}}}}}\n",
            self.watermark,
            self.index_pages,
            self.index_total,
            self.index_truncated,
            self.inv_failed,
            self.limit_skipped
        );
        let shared = self
            .shared
            .shared_paths
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        for item in items {
            // У файла из инвентаря прежнего прогона поле может быть уже заполнено.
            let same_as = if item.same_as.is_empty() {
                shared.get(&item.path).cloned().unwrap_or_default()
            } else {
                item.same_as.clone()
            };
            inv.push_str(&format!(
                "{{\"url\":\"{}\",\"ts\":\"{}\",\"orig\":\"{}\",\"mime\":\"{}\",\"path\":\"{}\",\"type\":\"{}\",\"len\":{},\"digest\":\"{}\",\"same_as\":\"{}\"}}\n",
                json_escape(&item.url),
                json_escape(&item.ts),
                json_escape(&item.orig),
                json_escape(&item.mime),
                json_escape(&item.path),
                item.kind,
                item.len,
                json_escape(&item.digest),
                json_escape(&same_as)
            ));
        }
        // Атомарная запись: прерванный прогон не оставит половину инвентаря
        // (тот же приём, что для файлов копии: .part + переименование).
        let path = self.data_dir.join("inventory.jsonl");
        let tmp = self.data_dir.join("inventory.jsonl.part");
        fs::write(long_path(&tmp), inv).map_err(|e| explain_io_error(&e))?;
        fs::rename(long_path(&tmp), long_path(&path))
            .map_err(|e| format!("inventory.jsonl: {}", explain_io_error(&e)))
    }

    pub(super) fn path_plan(&self) -> PathPlan {
        let mut plan = PathPlan::default();
        if !long_path(&self.mirror).is_dir() {
            return plan;
        }
        for path in self.mirror_list().iter() {
            if let Ok(rel) = path.strip_prefix(&self.mirror) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel
                    .rsplit('/')
                    .next()
                    .is_some_and(|s| s.starts_with("__sr_case_"))
                {
                    plan.variants.insert(rel.to_lowercase());
                } else {
                    plan.owners.insert(rel.to_lowercase(), rel);
                }
            }
        }
        plan
    }
}

/// Какую версию оставить, когда два адреса дают один путь копии (ФТ-131):
/// свежий снимок важнее; при равенстве — адрес каталога, затем более короткий адрес.
pub(super) fn keep_previous(candidate: &Item, current: &Item) -> bool {
    if candidate.ts != current.ts {
        return candidate.ts < current.ts;
    }
    let candidate_dir = candidate.url.ends_with('/');
    let current_dir = current.url.ends_with('/');
    if candidate_dir != current_dir {
        return current_dir;
    }
    candidate.url.len() >= current.url.len()
}

pub(super) fn fold_row(
    best: &mut HashMap<String, (String, String, String, u64, String)>,
    host: &str,
    row: &Row,
    body: &[u8],
    from_window: bool,
) {
    if row.len() < 3 {
        return;
    }
    let Some(orig) = row.field(body, 1) else {
        return;
    };
    let url = paths::normalize_url(&orig, host);
    if !from_window && paths::file_type(&url) == "html" && best.contains_key(&url) {
        return;
    }
    // Значения остаются срезами до момента вставки: строка, проигравшая по дате,
    // не порождает копий ts, mime и отпечатка. Адрес нормализуется до сравнения
    // (это нужно для поиска в карте) и там аллокация неизбежна.
    let ts = row.field(body, 0).unwrap_or_default();
    let mime = row.field(body, 2).unwrap_or_default();
    let len = row
        .field(body, 4)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    // Шестое поле запроса — отпечаток содержимого (ФТ-145); последняя строка
    // может прийти короче, тогда отпечатка просто нет.
    let digest = row.field(body, 5).unwrap_or_default();
    match best.get(&url) {
        Some((old_ts, _, _, _, _)) if old_ts.as_str() >= ts.as_ref() => {}
        _ => {
            best.insert(
                url,
                (
                    ts.into_owned(),
                    orig.into_owned(),
                    mime.into_owned(),
                    len,
                    digest.into_owned(),
                ),
            );
        }
    }
}

/// Порядок адресов для `--limit` (Д-103, Д-141 / П-7).
///
/// 1. Главная страница.
/// 2. Ключевые ассеты (`code`: CSS/JS/шрифты, сначала без `?query`) — чтобы у пробы была вёрстка.
/// 3. Равномерная выборка (round-robin) по корневым разделам (сначала чистые URL, затем `__q_`).
pub(super) fn limit_order(items: Vec<Item>) -> Vec<Item> {
    let mut front: Vec<Item> = Vec::new();
    let mut code_assets: Vec<Item> = Vec::new();
    let mut root_items: Vec<Item> = Vec::new();
    let mut sections: HashMap<String, Vec<Item>> = HashMap::new();

    for item in items {
        let rest = item.url.splitn(4, '/').nth(3).unwrap_or("");
        if (rest.is_empty() || rest == "index.html") && !item.path.contains("__q_") {
            front.push(item);
        } else if item.kind == "code" {
            code_assets.push(item);
        } else if !rest.contains('/') {
            root_items.push(item);
        } else {
            let key = rest.split('/').next().unwrap_or("").to_string();
            sections.entry(key).or_default().push(item);
        }
    }

    let clean_first = |list: &mut Vec<Item>| {
        list.sort_by(|a, b| {
            let qa = a.path.contains("__q_");
            let qb = b.path.contains("__q_");
            (qa, &a.url).cmp(&(qb, &b.url))
        });
    };
    front.sort_by(|a, b| a.url.cmp(&b.url));
    clean_first(&mut code_assets);
    clean_first(&mut root_items);

    let mut sec_keys: Vec<(usize, String)> =
        sections.iter().map(|(k, v)| (v.len(), k.clone())).collect();
    sec_keys.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut buckets: Vec<VecDeque<Item>> = Vec::with_capacity(sec_keys.len());
    for (_, k) in sec_keys {
        let mut list = sections.remove(&k).unwrap_or_default();
        clean_first(&mut list);
        buckets.push(list.into());
    }

    let total = front.len()
        + code_assets.len()
        + root_items.len()
        + buckets.iter().map(|b| b.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.extend(front);
    out.extend(root_items);
    // Часть CSS/JS ставим сразу за главной и корневыми страницами, чтобы вёрстка
    // попадала в любой `--limit`, а остальные равномерно чередуются с разделами.
    let mut code_q: VecDeque<Item> = code_assets.into();
    let head_code = (total / 8).clamp(32, 200).min(code_q.len());
    for _ in 0..head_code {
        if let Some(c) = code_q.pop_front() {
            out.push(c);
        }
    }
    loop {
        let mut added = false;
        if let Some(c) = code_q.pop_front() {
            out.push(c);
            added = true;
        }
        for b in &mut buckets {
            if let Some(item) = b.pop_front() {
                out.push(item);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    out
}
