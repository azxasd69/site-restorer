use super::*;

impl Shared {
    /// Действующий адрес архива: основной или запасной после переключения.
    pub(super) fn archive_base(&self) -> &str {
        if self.archive_switched.load(Ordering::Relaxed) {
            &self.archive_alt
        } else {
            &self.agent_archive
        }
    }

    /// Переключает схему доступа к архиву после сетевой ошибки (ОШ-2).
    ///
    /// Переключение «липкое» (ФТ-116, Д-97): схема, выбранная при первой неудаче,
    /// держится до конца прогона. Обратное переключение (`fetch_xor`) возвращало
    /// https после первого же удачного запроса, и прогон ходил по кругу: каждый
    /// третий запрос снова падал по таймауту. Новый прогон начинает с https.
    /// Сообщение в журнал — один раз на прогон, чтобы не засорять его.
    pub(super) fn switch_archive(&self, reason: &str) {
        let first = self
            .archive_switched
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();
        if first && !self.archive_switch_logged.swap(true, Ordering::Relaxed) {
            let to = self.archive_base().to_string();
            self.log(crate::tr::pick(
                format!("архив: {reason}, переключаюсь на {to}"),
                format!("archive: {reason}, switching to {to}"),
            ));
        }
    }

    /// Ошибка архива: менять ли схему (уточнено 14.11.2026 на живом прогоне).
    ///
    /// Переключение на запасную схему оправдано только тогда, когда адрес
    /// недоступен целиком: соединение не устанавливается, DNS не отвечает, TLS не
    /// согласуется. Медленный ответ живого сервера — не повод: https работал, просто
    /// долго, а порт 80 архива часто закрыт, и после «сдачи» схема до конца прогона
    /// оставалась нерабочей (прогон падал на инвентаризации).
    ///
    /// Если запасная схема тоже не отвечает несколько раз, программа возвращается
    /// на https: две неудачи подряд не должны закрывать прогон.
    pub(super) fn archive_failed(&self, reason: &str, err: &str) {
        if !scheme_switch_worthwhile(err) {
            return;
        }
        if self.archive_switched.load(Ordering::Relaxed) {
            let failures = self.alt_failures.fetch_add(1, Ordering::Relaxed) + 1;
            if failures >= ARCHIVE_ALT_TRIES && !self.archive_back.swap(true, Ordering::Relaxed) {
                self.archive_switched.store(false, Ordering::Relaxed);
                let to = self.archive_base().to_string();
                self.log(crate::tr::pick(
                    format!("архив: {reason} и на запасной схеме — возвращаюсь на {to}"),
                    format!("archive: {reason} on the fallback too — back to {to}"),
                ));
            }
            return;
        }
        self.switch_archive(reason);
    }

    /// Действующая схема доступа к архиву: `https` или `http` (Д-97).
    pub(super) fn archive_scheme(&self) -> &'static str {
        if self.archive_switched.load(Ordering::Relaxed) {
            "http"
        } else {
            "https"
        }
    }

    /// Сколько запросов к архиву сделано за прогон (Д-97).
    pub(super) fn archive_requests(&self) -> usize {
        self.archive_requests.load(Ordering::Relaxed)
    }

    /// Считает файл, пришедший не тем типом, чем обещал индекс (ОШ-5).
    /// Запомнить адрес, у которого не было пригодного снимка (ФТ-135):
    /// повторять его каждый прогон — это десятки лишних запросов к архиву.
    pub(super) fn note_no_snapshot(&self, item: &Item) {
        if let Ok(mut map) = self.no_snapshot.lock() {
            map.insert(item.url.clone(), now_secs());
        }
    }

    pub(super) fn note_foreign(&self) {
        self.foreign.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn log(&self, msg: impl Into<String>) {
        if let Some(cb) = self.cb.get() {
            cb(&Progress {
                stage: "log",
                text: msg.into(),
                ..Default::default()
            });
        }
    }

    /// Заголовки ответа: всё, что нужно вызывающему до чтения тела.
    ///
    /// Вынесено отдельно, чтобы `fetch`, `fetch_stream` и потоковая запись (Д-50)
    /// собирались одной шапкой: раньше она была скопирована дважды, и каждая
    /// новая доработка добавляла третью копию.
    pub(super) fn open(&self, index: bool, url: &str) -> Result<(Head, ureq::Body), String> {
        self.open_with_cancel(index, url, &self.cancel)
    }

    pub(super) fn open_with_cancel(
        &self,
        index: bool,
        url: &str,
        extra_cancel: &AtomicBool,
    ) -> Result<(Head, ureq::Body), String> {
        if self.cancel.load(Ordering::Relaxed) || extra_cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        // Счётчик запросов к архиву (Д-97): по нему в итоге видно, сколько раз
        // программа ходила за снимками, — иначе «долго» и «много запросов» не
        // различить по журналу.
        self.archive_requests.fetch_add(1, Ordering::Relaxed);
        self.wait_if_paused();
        self.rate_wait();
        if self.cancel.load(Ordering::Relaxed) || extra_cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let agent = if index {
            &self.agent_index
        } else {
            &self.agent
        };
        // Файл копии принимается без сжатия (Д-108): архив иногда помечает тело
        // `Content-Encoding: gzip`, хотя внутри не gzip, и файл терялся с ошибкой
        // «invalid gzip header». В зеркало должны попадать байты, которые отдал
        // архив, а не результат распаковки. Индекс — наоборот: JSON жмётся полезно.
        let encoding = if index { "gzip" } else { "identity" };
        let t0 = Instant::now();
        let resp = agent
            .get(url)
            .header("User-Agent", UA)
            .header("Accept", "*/*")
            .header("Accept-Encoding", encoding)
            .call()
            .map_err(|e| e.to_string())?;
        if !index {
            let ms = t0.elapsed().as_millis() as u64;
            self.counters.win_req_ms.fetch_add(ms, Ordering::Relaxed);
            self.counters.win_req_cnt.fetch_add(1, Ordering::Relaxed);
        }
        let head = Head {
            status: resp.status().as_u16(),
            retry_after: resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(retry_after_secs),
            content_type: resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_string()),
            memento: resp
                .headers()
                .get("memento-datetime")
                .and_then(|v| v.to_str().ok())
                .and_then(stamp_from_http_date),
            gzip: resp
                .headers()
                .get("content-encoding")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_ascii_lowercase().contains("gzip"))
                .unwrap_or(false),
        };
        Ok((head, resp.into_body()))
    }

    /// Прочитать тело целиком. Между блоками проверяется отмена (Д-23):
    /// остановка не ждёт таймаута запроса, соединение закрывается сразу.
    /// Побочно снимается потолок 10 МиБ, который был у `read_to_vec` в ureq 3.
    pub(super) fn read_body_limited(
        &self,
        body: ureq::Body,
        gzip: bool,
        tolerant_error: bool,
        extra_cancel: &AtomicBool,
        mut on_progress: Option<&mut dyn FnMut(u64, usize)>,
    ) -> Result<Vec<u8>, String> {
        let mut out: Vec<u8> = Vec::new();
        let mut lines = 0usize;
        let mut last = Instant::now();
        let raw = body.into_reader();
        let mut reader: Box<dyn std::io::Read + Send> = if gzip {
            Box::new(flate2::read::GzDecoder::new(raw))
        } else {
            Box::new(raw)
        };
        let mut chunk = [0u8; 64 * 1024];
        loop {
            if self.cancel.load(Ordering::Relaxed) || extra_cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_string());
            }
            let read = match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                // При ответе 429/503/504 с `Content-Encoding: gzip` и пустым/HTML телом
                // декодер падает до возврата статуса; статус и Retry-After важнее тела (Р3-1).
                Err(_) if tolerant_error => return Ok(Vec::new()),
                Err(err) => return Err(err.to_string()),
            };
            if out.len().saturating_add(read) > MAX_INDEX_BYTES {
                return Err(crate::tr::t(
                    "ответ архива слишком велик (> 512 МБ)",
                    "archive response exceeds 512 MB limit",
                )
                .to_string());
            }
            let part = &chunk[..read];
            out.extend_from_slice(part);
            lines += part.iter().filter(|b| **b == b'\n').count();
            if let Some(cb) = on_progress.as_deref_mut()
                && last.elapsed() >= Duration::from_millis(200)
            {
                cb(out.len() as u64, lines);
                last = Instant::now();
            }
        }
        if let Some(cb) = on_progress {
            cb(out.len() as u64, lines);
        }
        Ok(out)
    }

    pub(super) fn fetch(&self, url: &str) -> Result<Fetched, String> {
        let (head, body) = self.open(false, url)?;
        let err_status = head.status != 200;
        Ok(Fetched {
            status: head.status,
            body: self.read_body_limited(
                body,
                head.gzip && !err_status,
                err_status,
                &self.cancel,
                None,
            )?,
            retry_after: head.retry_after,
        })
    }

    /// То же, что `fetch`, но с отчётом о прогрессе чтения (индекс).
    pub(super) fn fetch_stream(
        &self,
        url: &str,
        on_progress: impl FnMut(u64, usize),
    ) -> Result<Fetched, String> {
        self.fetch_stream_until(url, &self.cancel, on_progress)
    }

    pub(super) fn fetch_stream_until(
        &self,
        url: &str,
        extra_cancel: &AtomicBool,
        mut on_progress: impl FnMut(u64, usize),
    ) -> Result<Fetched, String> {
        let (head, body) = self.open_with_cancel(true, url, extra_cancel)?;
        let err_status = head.status != 200;
        Ok(Fetched {
            status: head.status,
            body: self.read_body_limited(
                body,
                head.gzip && !err_status,
                err_status,
                extra_cancel,
                Some(&mut on_progress),
            )?,
            retry_after: head.retry_after,
        })
    }

    pub(super) fn recent_stamps(&self, item: &Item, depth: usize) -> Vec<String> {
        let _slot = GateSlot::acquire(&self.gate);
        let query = format!(
            "{}/cdx/search/cdx?url={}&output=json&fl=timestamp&filter=statuscode:200&limit=-{}",
            self.archive_base(),
            urlencode(&item.url),
            depth
        );
        let Ok(fetched) = self.fetch(&query) else {
            return Vec::new();
        };
        if fetched.status != 200 {
            return Vec::new();
        }
        let mut stamps: Vec<String> = parse_rows(&fetched.body)
            .iter()
            .filter_map(|row| row.field(&fetched.body, 0).map(Cow::into_owned))
            .collect();
        stamps.sort_by(|a, b| b.cmp(a));
        stamps
    }
}

/// Текстовое расширение, которое при магии `1f 8b` надо распаковывать (П-1, Д-138).
pub(super) fn is_gzip_text_ext(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    [
        ".html", ".htm", ".css", ".js", ".mjs", ".svg", ".xml", ".json", ".txt",
    ]
    .iter()
    .any(|ext| low.ends_with(ext))
}

/// Ресурсы, в которых не должно лежать HTML-содержимое (П-4, Д-140).
pub(super) fn is_non_html_resource(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    [
        ".css", ".js", ".mjs", ".svg", ".ico", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp",
        ".woff", ".woff2", ".ttf", ".otf", ".eot", ".pdf",
    ]
    .iter()
    .any(|ext| low.ends_with(ext))
}

/// Проверяет, начинается ли тело с реального HTML-документа (не SVG/XML-фрагмент).
pub(super) fn is_html_doc_head(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&head[..head.len().min(1024)]).to_ascii_lowercase();
    let t = text.trim_start();
    t.starts_with("<!doctype html")
        || t.starts_with("<html")
        || t.contains("<html") && t.contains("<head")
}

/// Распаковать gzip-тело с потолком размера; возвращает `None` при ошибке формата или превышении.
pub(super) fn gunzip_bytes_limited(raw: &[u8], max_out: usize) -> Option<Vec<u8>> {
    if !raw.starts_with(&[0x1F, 0x8B]) {
        return None;
    }
    let mut dec = flate2::read::GzDecoder::new(raw);
    let mut out = Vec::with_capacity(raw.len().saturating_mul(3).min(max_out));
    let mut chunk = [0u8; 32 * 1024];
    loop {
        match dec.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_out {
                    return None;
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(_) => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Дочитывает короткое тело ошибочных/пустых ответов (до 64 КБ), чтобы в
/// HTTP/1.1 соединение оставалось чистым и возвращалось в пул `ureq` (Д-134).
pub(super) fn drain_short(body: ureq::Body) {
    let mut reader = body.into_reader();
    let mut buf = [0u8; 8 * 1024];
    let mut left = 64 * 1024usize;
    while left > 0 {
        let want = buf.len().min(left);
        match reader.read(&mut buf[..want]) {
            Ok(0) | Err(_) => break,
            Ok(n) => left -= n,
        }
    }
}

/// Стоит ли менять схему архива из-за этой ошибки (Д-97, уточнено 14.11.2026).
///
/// Таймаут чтения означает «сервер отвечает медленно», а не «адрес недоступен»,
/// поэтому схему из-за него не меняем. Соединение, DNS, TLS — меняем.
pub(super) fn scheme_switch_worthwhile(err: &str) -> bool {
    let low = err.to_lowercase();
    // Любой таймаут — признак перегрузки или медленного канала, а не закрытого
    // порта: 14.11.2026 на живом прогоне `timeout: connect` уводил программу на
    // http, где порт 80 недоступен вовсе, и ошибок только прибавлялось.
    if low.contains("timeout") || low.contains("timed out") {
        return false;
    }
    // Обрыв посреди тела («connection closed while reading») сюда не входит: сервер
    // принял запрос и начал отвечать, значит адрес живой — помогает повтор, а не
    // смена схемы.
    // Ключи намеренно узкие: «connection closed while reading» — обрыв посреди тела,
    // адрес при этом живой, помогает повтор, а не смена схемы. Поэтому здесь
    // «connection refused», а не «connect».
    [
        "connection refused",
        "connect error",
        "connect:",
        "10061",
        "10051",
        "dns",
        "no route",
        "unreachable",
    ]
    .iter()
    .any(|key| low.contains(key))
}

/// Понятная причина сетевой ошибки.
///
/// Текст берётся из системной библиотеки, поэтому на Windows и Linux он разный и
/// с кодом. Рядом ставим человеческую формулировку, код оставляем в скобках:
/// журнал читают, а не диагностируют по нему сетевой стек.
pub(super) fn explain_net(err: &str) -> String {
    let low = err.to_lowercase();
    let phrase = if low.contains("10061") || low.contains("connection refused") {
        Some(crate::tr::pick(
            "архив отклонил подключение".to_string(),
            "the archive refused the connection".to_string(),
        ))
    } else if low.contains("10054") || low.contains("reset by peer") {
        Some(crate::tr::pick(
            "соединение сброшено архивом".to_string(),
            "the archive reset the connection".to_string(),
        ))
    } else if low.contains("10060") || low.contains("timeout") || low.contains("timed out") {
        Some(crate::tr::pick(
            "архив не ответил за отведённое время".to_string(),
            "the archive did not answer in time".to_string(),
        ))
    } else if low.contains("10051") || low.contains("unreachable") || low.contains("no route") {
        Some(crate::tr::pick(
            "нет маршрута к архиву".to_string(),
            "no route to the archive".to_string(),
        ))
    } else if low.contains("certificate")
        || low.contains("invalidpeer")
        || low.contains("unknownissuer")
        || low.contains("expired")
        || low.contains("tls")
    {
        Some(crate::tr::pick(
            "ошибка сертификата архива — проверьте дату системы, прокси или антивирус".to_string(),
            "archive certificate error — check system clock, proxy or antivirus".to_string(),
        ))
    } else if low.contains("dns") || low.contains("resolve") {
        Some(crate::tr::pick(
            "имя архива не разрешается".to_string(),
            "the archive name does not resolve".to_string(),
        ))
    } else {
        None
    };
    // Код берём из хвоста «… (os error 10061)»: цифры сразу после этой пометки.
    let code = err.rfind("os error ").map(|i| {
        err[i + "os error ".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
    });
    let code = code.filter(|c| !c.is_empty());
    match (phrase, code) {
        (Some(phrase), Some(code)) => format!("{phrase} ({code})"),
        (Some(phrase), None) => phrase.to_string(),
        (None, _) => err.to_string(),
    }
}

// ---------------------------------------------------------------- helpers
pub(super) fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Похоже ли содержимое на страницу: есть начало разметки в первых килобайтах.
pub(super) fn looks_like_markup(body: &[u8]) -> bool {
    let head = &body[..body.len().min(2048)];
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    text.contains("<html")
        || text.contains("<!doctype")
        || text.contains("<head")
        || text.contains("<body")
        || text.contains("<title")
}

pub(super) fn is_error_page(body: &[u8]) -> bool {
    let head = &body[..body.len().min(2000)];
    ERROR_MARKERS
        .iter()
        .any(|marker| head.windows(marker.len()).any(|w| w == *marker))
}
