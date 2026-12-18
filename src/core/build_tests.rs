use super::*;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

/// Язык сообщений — глобальный флаг процесса, поэтому тесты, которые его
/// переключают, идут по очереди: иначе отчёт приходит на чужом языке.
static LANG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn workdir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("sr-{tag}-{stamp}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Отметка проверки двигается только тогда, когда файл в этом прогоне
/// спрашивали у архива: иначе либо срок перепроверки не наступает никогда,
/// либо весь объём зеркала качается заново каждый прогон.
#[test]
fn checked_mark_moves_only_after_recheck() {
    let dir = workdir("checked");
    put(
        &dir,
        "index.html",
        "<html><body>привет</body></html>".as_bytes(),
    );
    let engine = Engine::new("example.com", &dir, 1, 0).unwrap();
    engine.build().unwrap();

    let journal_file = dir.join("data").join("build.jsonl");
    let zero = |text: &str| -> String {
        text.lines()
            .map(|line| match line.find("\"checked\":") {
                Some(at) => {
                    let head = &line[..at + "\"checked\":".len()];
                    let tail = line[at + "\"checked\":".len()..]
                        .split_once(',')
                        .map(|(_, rest)| format!(",{rest}"))
                        .unwrap_or_default();
                    format!("{head}0{tail}")
                }
                None => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // 1. Пропуск без перепроверки: отметка не двигается (срок ещё не наступил).
    let first = fs::read_to_string(&journal_file).unwrap();
    fs::write(&journal_file, format!("{}\n", zero(&first))).unwrap();
    engine.build().unwrap();
    let second = fs::read_to_string(&journal_file).unwrap();
    assert!(
        second.contains("\"checked\":0,"),
        "без перепроверки отметка остаётся прежней: {second}"
    );

    // 2. Файл попал в набор перепроверки: отметка обновляется.
    engine
        .shared
        .checked_captures
        .lock()
        .unwrap()
        .insert("index.html".to_string());
    engine.build().unwrap();
    let third = fs::read_to_string(&journal_file).unwrap();
    assert!(
        !third.contains("\"checked\":0,"),
        "после перепроверки отметка обновлена: {third}"
    );
}

#[path = "regression.rs"]
mod regression;

fn review_item(path: &str) -> Item {
    let url = format!("https://example.com/{path}");
    Item {
        url: url.clone(),
        orig: url,
        ts: "20260101000000".into(),
        mime: "text/html".into(),
        path: path.into(),
        kind: "html",
        len: 100,
        digest: "same-cdx-digest".into(),
        same_as: String::new(),
    }
}

fn review_archive(
    engine: &mut Engine,
    responses: Vec<(&'static str, &'static str, &'static str)>,
) -> std::thread::JoinHandle<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    Arc::get_mut(&mut engine.shared).unwrap().agent_archive = format!("http://{addr}");
    std::thread::spawn(move || {
        for (status, headers, body) in responses {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("archive fixture: {err}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert!(stream.read(&mut [0u8; 2048]).unwrap() > 0);
            write!(stream, "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    })
}

#[test]
fn refresh_failure_preserves_previous_snapshot() {
    let root = workdir("refresh-keeps-capture");
    let body = "<html><body>Previously downloaded page</body></html>";
    put(&root, "page.html", body.as_bytes());
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    let server = review_archive(&mut engine, vec![("404 Not Found", "", "")]);
    engine.set_fallback_depth(0);
    engine
        .shared
        .refresh
        .lock()
        .unwrap()
        .insert("page.html".into());
    engine.shared.fetch_one(&review_item("page.html"));
    server.join().unwrap();
    assert_eq!(
        fs::read_to_string(root.join("mirror/page.html")).unwrap(),
        body
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn different_capture_cannot_be_used_for_deduplication() {
    let root = workdir("dedup-capture");
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    engine.set_snapshot(SnapshotMode::Oldest);
    let first = "<html><body>This came from an older capture</body></html>";
    let second = "<html><body>This came from the requested capture</body></html>";
    let server = review_archive(
        &mut engine,
        vec![
            (
                "200 OK",
                "Memento-Datetime: Mon, 01 Dec 2025 00:00:00 GMT\r\n",
                first,
            ),
            (
                "200 OK",
                "Memento-Datetime: Thu, 01 Jan 2026 00:00:00 GMT\r\n",
                second,
            ),
        ],
    );
    engine.set_stub_bytes(20);
    engine.shared.fetch_one(&review_item("first.html"));
    engine.shared.fetch_one(&review_item("second.html"));
    server.join().unwrap();
    assert_eq!(
        fs::read_to_string(root.join("mirror/second.html")).unwrap(),
        second
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn matching_exact_capture_can_be_deduplicated() {
    let root = workdir("dedup-exact");
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    engine.set_snapshot(SnapshotMode::Oldest);
    engine.set_stub_bytes(20);
    let body = "<html><body>This is the matching capture</body></html>";
    let server = review_archive(
        &mut engine,
        vec![(
            "200 OK",
            "Memento-Datetime: Thu, 01 Jan 2026 00:00:00 GMT\r\n",
            body,
        )],
    );
    engine.shared.fetch_one(&review_item("first.html"));
    server.join().unwrap();
    engine.shared.fetch_one(&review_item("second.html"));
    assert_eq!(engine.shared.archive_requests(), 1);
    assert_eq!(
        fs::read_to_string(root.join("mirror/second.html")).unwrap(),
        body
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn changing_snapshot_mode_refreshes_mirror() {
    let root = workdir("capture-mode");
    put(
        &root,
        "page.html",
        b"<html><body>Newest capture</body></html>",
    );
    build(&root);
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    engine.set_snapshot(SnapshotMode::Oldest);
    engine.set_stub_bytes(20);
    engine.items = vec![review_item("page.html")];
    let body = "<html><body>Oldest capture</body></html>";
    let server = review_archive(&mut engine, vec![("200 OK", "", body)]);
    engine.download().unwrap();
    server.join().unwrap();
    engine.build().unwrap();
    assert_eq!(read(&root, "page.html"), body);
    let mut repeat = Engine::new("example.com", &root, 1, 0).unwrap();
    repeat.set_snapshot(SnapshotMode::Oldest);
    repeat.load_snapshots();
    repeat.items = vec![review_item("page.html")];
    repeat.download().unwrap();
    assert_eq!(repeat.shared.archive_requests(), 0);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn same_length_change_without_cdx_digest_rebuilds() {
    let root = workdir("same-length");
    put(&root, "index.html", b"<html><body>first</body></html>");
    build(&root);
    put(&root, "index.html", b"<html><body>other</body></html>");
    build(&root);
    assert!(read(&root, "index.html").contains("other"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn new_dependency_relinks_unchanged_page() {
    let root = workdir("new-dependency");
    put(
        &root,
        "index.html",
        br#"<html><body><img src="/photo.png"></body></html>"#,
    );
    build(&root);
    assert!(read(&root, "index.html").contains("https://example.com/photo.png"));
    put(&root, "photo.png", b"fixture");
    let engine = build(&root);
    let updated = read(&root, "index.html");
    assert!(!updated.contains("https://example.com/photo.png"));
    assert_eq!(engine.verify().broken, 0);
    let _ = fs::remove_file(root.join("mirror/photo.png"));
    let engine = build(&root);
    assert!(read(&root, "index.html").contains("https://example.com/photo.png"));
    assert_eq!(engine.verify().broken, 1);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn literal_part_suffix_is_an_archived_resource() {
    let root = workdir("literal-part");
    let path = paths::url_to_local_path("https://example.com/package.part");
    put(&root, &path, b"valid completed resource");
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    let staged = engine
        .shared
        .stage_path(&root.join("mirror/file.html"))
        .unwrap();
    fs::write(staged, b"partial download").unwrap();
    assert_eq!(engine.cleanup_temp(), 1);
    engine.build().unwrap();
    assert_eq!(read(&root, &path), "valid completed resource");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn srcset_keeps_data_url_and_reports_missing_candidate() {
    let root = workdir("srcset-candidates");
    let data = "data:image/gif;base64,R0lGODlhAQABAIAAAAUEBA==";
    let html = format!(r#"<html><body><img srcset="{data} 1x, /missing.png 2x"></body></html>"#);
    put(&root, "index.html", html.as_bytes());
    let engine = build(&root);
    assert!(read(&root, "index.html").contains(data));
    assert_eq!(engine.verify().broken, 1);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn output_lock_excludes_a_second_writer() {
    let root = workdir("output-lock");
    let lock = lock_output(&root).unwrap();
    assert!(lock_output(&root).is_err());
    drop(lock);
    assert!(lock_output(&root).is_ok());
    let _ = fs::remove_dir_all(&root);
}

fn put(root: &Path, rel: &str, data: &[u8]) {
    let path = root.join("mirror").join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, data).unwrap();
}

fn build(root: &Path) -> Engine {
    let engine = Engine::new("example.com", root, 1, 0).unwrap();
    engine.build().unwrap();
    engine
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join("site").join(rel)).unwrap()
}

/// ОШ-5: под именем страницы может лежать картинка. Она остаётся в копии,
/// но страницей не считается, и это видно в отчёте.
#[test]
fn binary_content_behind_page_name_is_not_a_page() {
    let root = workdir("foreign");
    put(&root, "index.html", b"<html><body>ok</body></html>");
    let png = [
        0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
    ];
    put(&root, "clamps/index.html", &png);
    let engine = build(&root);
    let stats = engine.verify();
    assert_eq!(stats.pages, 1, "страница должна быть одна: {stats:?}");
    assert_eq!(
        stats.foreign, 1,
        "картинка под index.html не учтена: {stats:?}"
    );
    assert!(
        root.join("site/clamps/index.html").exists(),
        "файл не должен исчезать из копии"
    );
    let _ = fs::remove_dir_all(&root);
}

/// ОШ-6: отчёт показывает число файлов копии и пояснение о зеркале.
#[test]
fn report_shows_copy_file_count() {
    let _lang = LANG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = workdir("counts");
    put(&root, "index.html", b"<html><body>a</body></html>");
    put(&root, "assets/a.css", b"body{color:#000}");
    let engine = build(&root);
    let stats = engine.verify();
    let path = engine.report(stats).unwrap();
    let doc = fs::read_to_string(path).unwrap();
    assert!(doc.contains("Файлов в копии"), "нет карточки числа файлов");
    assert!(doc.contains("Файлов в зеркале"), "нет строки зеркала");
    assert!(
        doc.contains("остаются в папке mirror"),
        "нет пояснения о зеркале"
    );
    assert!(!doc.contains("{{site_files}}"), "не подставлено значение");
    let _ = fs::remove_dir_all(&root);
}

/// 14.11.2026: схему меняем только при отказе соединения, а не при медленном ответе.
#[test]
fn scheme_switch_only_when_unreachable() {
    for slow in [
        "timeout: per read",
        "timeout: connect",
        "timed out waiting for body",
        "body: connection closed while reading",
    ] {
        assert!(!scheme_switch_worthwhile(slow), "медленный ответ: {slow}");
    }
    for dead in [
        "connect: connection refused",
        "connect: network unreachable",
        "dns: no address",
    ] {
        assert!(scheme_switch_worthwhile(dead), "адрес недоступен: {dead}");
    }
    // Д-102: ошибка TLS/сертификата не переводит прогон на открытый http://.
    assert!(!scheme_switch_worthwhile("tls: handshake failure"));
}

/// 14.11.2026: медленный ответ https не уводит прогон на http.
#[test]
fn slow_answer_keeps_https() {
    let root = workdir("scheme-slow");
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    engine
        .shared
        .archive_failed("список недоступен", "timeout: per read");
    assert_eq!(engine.shared.archive_scheme(), "https");
    let _ = fs::remove_dir_all(&root);
}

/// 14.11.2026: если и запасная схема не отвечает, программа возвращается на https.
#[test]
fn fallback_scheme_gives_up_after_three_failures() {
    let root = workdir("scheme-back");
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    engine.shared.archive_failed("сеть", "connect: refused");
    assert_eq!(engine.shared.archive_scheme(), "http");
    for _ in 0..ARCHIVE_ALT_TRIES {
        engine.shared.archive_failed("сеть", "connect: refused");
    }
    assert_eq!(engine.shared.archive_scheme(), "https", "возврат на https");
    let _ = fs::remove_dir_all(&root);
}

/// ОШ-2 + Д-97: схема переключается один раз и держится до конца прогона.
#[test]
fn archive_scheme_sticks_after_first_switch() {
    let root = workdir("scheme");
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    assert_eq!(engine.shared.archive_base(), "https://web.archive.org");
    assert_eq!(engine.shared.archive_scheme(), "https");
    engine.shared.switch_archive("тест");
    assert_eq!(engine.shared.archive_base(), "http://web.archive.org");
    assert_eq!(engine.shared.archive_scheme(), "http");
    // Две неудачи подряд не возвращают https: переключение липкое.
    engine.shared.switch_archive("тест");
    engine.shared.switch_archive("тест");
    assert_eq!(engine.shared.archive_base(), "http://web.archive.org");
    // Новый прогон снова начинает с https — «http» не залипает между запусками.
    let next = Engine::new("example.com", &root, 1, 0).unwrap();
    assert_eq!(next.shared.archive_scheme(), "https");
    let _ = fs::remove_dir_all(&root);
}

/// Д-98: UA содержит версию изделия, а не литерал.
#[test]
fn user_agent_carries_version() {
    assert!(UA.starts_with("SiteRestorer/"), "UA: {UA}");
    assert!(
        UA.contains(crate::APP_VERSION),
        "в UA нет версии {}. UA: {UA}",
        crate::APP_VERSION
    );
    assert!(UA.contains("contact:"), "в UA нет контакта: {UA}");
}

/// Д-99: `Retry-After` числом, HTTP-датой и мусором.
#[test]
fn retry_after_parses_number_and_http_date() {
    assert_eq!(retry_after_secs("120"), Some(120.0));
    assert_eq!(retry_after_secs(" 7 "), Some(7.0));
    // Потолок и защита от бесконечности.
    assert_eq!(retry_after_secs("100000"), Some(MAX_RETRY_WAIT));
    assert_eq!(retry_after_secs("inf"), None);
    // HTTP-дата через минуту: пауза около минуты, а не ноль.
    let stamp = stamp_from_secs(now_secs() + 60);
    let date = format!(
        "Tue, {} {} {} {}:{}:{} GMT",
        &stamp[6..8],
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"
        ][stamp[4..6].parse::<usize>().unwrap() - 1],
        &stamp[0..4],
        &stamp[8..10],
        &stamp[10..12],
        &stamp[12..14]
    );
    let wait = retry_after_secs(&date).expect("дата должна разбираться");
    assert!(
        (55.0..=65.0).contains(&wait),
        "ожидалось около 60 с, получено {wait} по {date}"
    );
    // Прошлое — ждать нечего.
    assert_eq!(retry_after_secs("Tue, 10 Nov 1999 17:07:55 GMT"), Some(0.0));
    // Мусор и пустота.
    assert_eq!(retry_after_secs("не дата"), None);
    assert_eq!(retry_after_secs(""), None);
}

#[test]
fn cp1251_page_is_converted_to_utf8() {
    let root = workdir("charset");
    let page =
        "<html><head><meta charset=\"windows-1251\"></head><body><h1>Привет</h1></body></html>";
    let mut bytes = Vec::new();
    for ch in page.chars() {
        match ch {
            'П' => bytes.push(0xCF),
            'р' => bytes.push(0xF0),
            'и' => bytes.push(0xE8),
            'в' => bytes.push(0xE2),
            'е' => bytes.push(0xE5),
            'т' => bytes.push(0xF2),
            _ => bytes.push(ch as u8),
        }
    }
    put(&root, "index.html", &bytes);
    build(&root);
    let text = read(&root, "index.html");
    assert!(text.contains("Привет"), "текст: {text}");
    assert!(!text.contains("windows-1251"), "мета осталась: {text}");
    assert!(text.contains("utf-8"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn deep_charset_gets_meta_in_head() {
    let mut body = String::from("<html><head><script>var a=1;</script>");
    body.push_str(&"<!-- filler -->".repeat(80));
    body.push_str(
        "<meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1251\">\
             </head><body>Привет</body></html>",
    );
    let out = crate::encoding::normalize_utf8(&body);
    let meta_at = out
        .find("<meta charset=\"utf-8\">")
        .expect("meta добавлена");
    assert!(
        meta_at < 1024,
        "meta должна попасть в первые 1024 байта: {meta_at}"
    );
    assert!(out.contains("charset=utf-8"));

    let early = "<html><head><meta charset=\"utf-8\"></head><body>x</body></html>";
    assert_eq!(
        crate::encoding::normalize_utf8(early),
        early,
        "корректный документ не меняем"
    );
}

#[test]
fn unquoted_attribute_is_rewritten() {
    let root = workdir("unquoted");
    put(
        &root,
        "index.html",
        b"<html><body><img src=/img/a.png><a href=/page2/>x</a></body></html>",
    );
    put(&root, "img/a.png", b"\x89PNG\r\n\x1a\n");
    put(&root, "page2/index.html", b"<html><body>p2</body></html>");
    build(&root);
    let text = read(&root, "index.html");
    assert!(text.contains("src=\"img/a.png\""), "текст: {text}");
    assert!(text.contains("href=\"page2/index.html\""), "текст: {text}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn single_quoted_attribute_keeps_quotes() {
    let root = workdir("single");
    put(
        &root,
        "index.html",
        b"<html><body><a href='/page2/'>x</a></body></html>",
    );
    put(&root, "page2/index.html", b"<html><body>p2</body></html>");
    build(&root);
    let text = read(&root, "index.html");
    assert!(text.contains("href='page2/index.html'"), "текст: {text}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn css_url_and_base_are_rewritten() {
    let root = workdir("css");
    put(
            &root,
            "page/index.html",
            b"<html><head><base href=\"https://example.com/\"><link href='/css/s.css' rel=stylesheet></head><body></body></html>",
        );
    put(&root, "css/s.css", b"body{background:url(/img/a.png)}");
    put(&root, "img/a.png", b"\x89PNG");
    build(&root);
    let html = read(&root, "page/index.html");
    assert!(!html.contains("<base"), "base не удалён: {html}");
    assert!(
        html.contains("href='../css/s.css'") || html.contains("href=\"../css/s.css\""),
        "css-ссылка: {html}"
    );
    let css = read(&root, "css/s.css");
    assert!(css.contains("url(../img/a.png)"), "css: {css}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn original_image_falls_back_to_resized_copy() {
    let root = workdir("resize");
    put(
        &root,
        "catalog/item/index.html",
        b"<html><body><img src=\"/upload/iblock/f00/pic.png\"></body></html>",
    );
    put(
        &root,
        "upload/resize_cache/iblock/f00/138_110_1/pic.png",
        b"\x89PNG\r\n\x1a\n",
    );
    build(&root);
    let text = read(&root, "catalog/item/index.html");
    assert!(
        text.contains("../../upload/resize_cache/iblock/f00/138_110_1/pic.png"),
        "текст: {text}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn report_follows_interface_language() {
    let _lang = LANG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = workdir("report-lang");
    put(
        &root,
        "index.html",
        b"<html><body><a href=\"/nope.html\">x</a></body></html>",
    );
    let engine = build(&root);
    let stats = engine.verify();
    struct RestoreLanguage(bool);
    impl Drop for RestoreLanguage {
        fn drop(&mut self) {
            crate::tr::set_english(self.0);
        }
    }
    let _restore = RestoreLanguage(crate::tr::is_english());
    crate::tr::set_english(true);
    let path = engine.report(stats).unwrap();
    let html = fs::read_to_string(&path).unwrap();
    assert!(html.contains("<html lang=\"en\""), "язык документа: {html}");
    assert!(html.contains("Coverage"), "подписи на английском");
    assert!(html.contains("By file type"));
    assert!(
        !html.contains("Покрытие"),
        "русских подписей быть не должно"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn verify_ignores_javascript_artifacts() {
    let root = workdir("jsnoise");
    put(
            &root,
            "index.html",
            b"<html><body><a href=\"/nope.html\">x</a><script>a.href=(document.location.protocol)</script></body></html>",
        );
    let engine = build(&root);
    let stats = engine.verify();
    assert_eq!(stats.refs, 1, "мусор из script не должен считаться ссылкой");
    assert_eq!(stats.broken, 1);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn second_build_skips_unchanged_files() {
    let root = workdir("incr");
    put(
        &root,
        "index.html",
        b"<html><body><a href=\"/a.html\">a</a></body></html>",
    );
    put(&root, "a.html", b"<html><body>ok</body></html>");
    let first = build(&root);
    let stats_first = first.verify();
    let copy = root.join("site").join("index.html");
    let before = fs::metadata(&copy).unwrap().modified().unwrap();

    // Второй прогон: зеркало не менялось, файл копии не должен переписываться.
    let second = Engine::new("example.com", &root, 1, 0).unwrap();
    second.build().unwrap();
    let after = fs::metadata(&copy).unwrap().modified().unwrap();
    assert_eq!(before, after, "неизменённый файл не переписывается");
    let stats_second = second.verify();
    assert_eq!(stats_first.refs, stats_second.refs, "ссылки те же");
    assert_eq!(stats_first.broken, stats_second.broken, "битые те же");
    assert_eq!(stats_first.pages, stats_second.pages, "страницы те же");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn foreign_counter_survives_incremental_build() {
    let root = workdir("incrforeign");
    put(
        &root,
        "index.html",
        b"<html><body><a href=\"/shot.html\">i</a></body></html>",
    );
    // под именем страницы лежит картинка — страницей она не считается
    put(
        &root,
        "shot.html",
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0",
    );
    let first = build(&root);
    assert_eq!(first.verify().foreign, 1, "картинка под именем страницы");
    let second = Engine::new("example.com", &root, 1, 0).unwrap();
    second.build().unwrap();
    assert_eq!(
        second.verify().foreign,
        1,
        "при повторной сборке счётчик не обнуляется"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn journal_of_another_version_forces_full_build() {
    let root = workdir("jversion");
    put(&root, "index.html", b"<html><body>ok</body></html>");
    build(&root);
    let path = root.join("data").join("build.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("#journal "),
        "журнал помечен форматом и версией"
    );
    // Подменяем метку: журнал чужой версии не должен приниматься.
    let broken = text.replacen("#journal 2", "#journal 1", 1);
    fs::write(&path, broken).unwrap();
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    engine.build().expect("сборка без журнала проходит");
    let after = fs::read_to_string(&path).unwrap();
    assert!(after.starts_with(&format!("#journal 2 {}", env!("CARGO_PKG_VERSION"))));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn journal_survives_round_trip() {
    let line = concat!(
        "{\"path\":\"parts/a/index.html\",\"size\":1997,\"mtime\":1794361782,",
        "\"page\":true,\"targets\":[\"img/x.png\",\"parts/b/index.html\"]}"
    );
    let (path, entry) = parse_journal_line(line).expect("строка журнала должна разбираться");
    assert_eq!(path, "parts/a/index.html");
    assert_eq!(entry.size, 1997);
    assert_eq!(entry.mtime, 1_794_361_782);
    assert!(entry.page);
    assert_eq!(*entry.targets, vec!["img/x.png", "parts/b/index.html"]);
    assert_eq!(entry.snapshot, "", "старая запись без даты снимка читается");
}

/// ФТ-129: дата снимка из журнала переживает запись и чтение.
#[test]
fn journal_keeps_snapshot_date() {
    let line = concat!(
        "{\"path\":\"index.html\",\"size\":42,\"mtime\":1794361782,\"page\":true,",
        "\"foreign\":false,\"snapshot\":\"20251115050209\",\"targets\":[]}"
    );
    let (_path, entry) = parse_journal_line(line).expect("строка с датой снимка");
    assert_eq!(entry.snapshot, "20251115050209");
    assert_eq!(stamp_readable(&entry.snapshot), "2025-11-15");
}

/// ФТ-126: режим снимка разбирается из командной строки и попадает в метку журнала.
#[test]
fn snapshot_mode_parses_and_marks_journal() {
    assert_eq!(SnapshotMode::parse("newest"), Some(SnapshotMode::Newest));
    assert_eq!(SnapshotMode::parse("OLDEST"), Some(SnapshotMode::Oldest));
    assert_eq!(
        SnapshotMode::parse("2023-03-01"),
        Some(SnapshotMode::At("20230301000000".to_string()))
    );
    assert_eq!(
        SnapshotMode::parse("2024"),
        Some(SnapshotMode::At("20240000000000".to_string()))
    );
    assert_eq!(SnapshotMode::parse("позавчера"), None);
    assert_eq!(SnapshotMode::Newest.tag(), "newest");
    assert_eq!(
        SnapshotMode::At("20230301000000".to_string()).tag(),
        "at:20230301000000"
    );
}

/// ФТ-129: `Memento-Datetime` архива разбирается в отпечаток, включая вариант ISO.
#[test]
fn memento_datetime_is_parsed() {
    assert_eq!(
        stamp_from_http_date("Tue, 10 Nov 2026 17:07:55 GMT"),
        Some("20261110170755".to_string())
    );
    assert_eq!(
        stamp_from_http_date("Mon, 09 Nov 2026 13:03:57 GMT"),
        Some("20260911130357".to_string().replace("20260911", "20261109"))
    );
    assert_eq!(
        stamp_from_http_date("2026-11-10T17:07:55Z"),
        Some("20261110170755".to_string())
    );
    assert_eq!(stamp_from_http_date("не дата"), None);
}

/// Календарные преобразования: обратный переход совпадает с прямым.
#[test]
fn civil_dates_round_trip() {
    for (year, month, day) in [(1970, 1, 1), (2015, 11, 1), (2026, 11, 10), (2024, 2, 29)] {
        let days = days_from_civil(year, month, day);
        assert_eq!(civil_from_days(days), (year, month, day));
    }
    // 2026-11-10T17:07:55Z — точное значение, а не только год (Д-92).
    let stamp = stamp_from_secs(1_794_330_475);
    assert_eq!(stamp, "20261110170755", "метка времени целиком");
}

/// ФТ-131: при совпадении пути остаётся свежий снимок, при равенстве — адрес каталога.
#[test]
fn keep_previous_prefers_fresh_snapshot() {
    let item = |url: &str, ts: &str| Item {
        url: url.to_string(),
        ts: ts.to_string(),
        orig: url.to_string(),
        mime: "text/html".to_string(),
        path: "index.html".to_string(),
        kind: "html",
        len: 0,
        digest: String::new(),
        same_as: String::new(),
    };
    let fresh = item("https://example.com/index.html", "20260101000000");
    let old = item("https://example.com/", "20150101000000");
    assert!(!keep_previous(&fresh, &old), "свежий вытесняет старый");
    assert!(keep_previous(&old, &fresh), "старый не вытесняет свежий");

    let dir = item("https://example.com/", "20260101000000");
    let page = item("https://example.com/index.html", "20260101000000");
    assert!(
        !keep_previous(&dir, &page),
        "при равенстве остаётся адрес каталога"
    );
    assert!(keep_previous(&page, &dir));
}

/// ФТ-127: пригодность проверяется по разметке и порогу пустой страницы.
#[test]
fn markup_detection_distinguishes_stub() {
    assert!(looks_like_markup(b"<!DOCTYPE html><html><body>x"));
    assert!(looks_like_markup(b"<html><head><title>x</title>"));
    assert!(!looks_like_markup(b"Not Found"));
    assert!(!looks_like_markup(b""));
}

/// Д-20: пауза задерживает новые запросы, снятие паузы их отпускает.
#[test]
fn pause_blocks_new_requests() {
    let root = workdir("pause");
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    let flag = engine.pause_token();
    flag.store(true, Ordering::Relaxed);
    let shared = Arc::clone(&engine.shared);
    let started = Instant::now();
    // Признак «воркер вошёл в ожидание»: без него на загруженной машине поток
    // мог стартовать уже после снятия паузы, и тест падал ложно (наблюдалось).
    let ready = Arc::new(AtomicBool::new(false));
    let go = Arc::clone(&ready);
    let worker = std::thread::spawn(move || {
        go.store(true, Ordering::Relaxed);
        shared.wait_for_pause();
        started.elapsed()
    });
    let spin = Instant::now();
    while !ready.load(Ordering::Relaxed) && spin.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(120));
    flag.store(false, Ordering::Relaxed);
    let waited = worker.join().unwrap();
    assert!(
        waited >= Duration::from_millis(100),
        "пауза должна задерживать запрос, прошло {waited:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

/// Д-25: ограничитель конкурентности держит лимит и отпускает всех при его смене.
#[test]
fn gate_respects_limit() {
    let gate = Arc::new(Gate::new(1));
    let inflight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let gate = Arc::clone(&gate);
        let inflight = Arc::clone(&inflight);
        let peak = Arc::clone(&peak);
        workers.push(std::thread::spawn(move || {
            gate.acquire();
            let now = inflight.fetch_add(1, Ordering::Relaxed) + 1;
            peak.fetch_max(now, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(20));
            inflight.fetch_sub(1, Ordering::Relaxed);
            gate.release();
        }));
    }
    std::thread::sleep(Duration::from_millis(40));
    gate.set_limit(3);
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(gate.limit(), 3, "лимит меняется на ходу");
    assert!(peak.load(Ordering::Relaxed) <= 3, "лимит не превышается");
}

/// Д-25: счётчики — атомарные и складываются без потерь.
#[test]
fn counters_add_up_under_threads() {
    let counters = Arc::new(Counters::default());
    let mut workers = Vec::new();
    for _ in 0..8 {
        let counters = Arc::clone(&counters);
        workers.push(std::thread::spawn(move || {
            for _ in 0..500 {
                counters.done.fetch_add(1, Ordering::Relaxed);
                counters.ok.fetch_add(1, Ordering::Relaxed);
                counters.bytes.fetch_add(10, Ordering::Relaxed);
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(counters.done.load(Ordering::Relaxed), 4000);
    assert_eq!(counters.ok.load(Ordering::Relaxed), 4000);
    assert_eq!(counters.bytes.load(Ordering::Relaxed), 40_000);
}

/// ФТ-130: файл с устаревшим снимком попадает в перекачку, свежий — нет.
#[test]
fn stale_paths_uses_snapshot_age() {
    let root = workdir("stale");
    put(&root, "old.html", b"<html><body>old</body></html>");
    put(&root, "new.html", b"<html><body>new</body></html>");
    let engine = build(&root);
    // Подменяем время проверки в журнале: один файл проверен давно, другой сегодня.
    let path = root.join("data").join("build.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    let mut out = String::new();
    for line in text.lines() {
        if !line.starts_with('{') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let checked = if line.contains("old.html") {
            0
        } else {
            now_secs()
        };
        let patched = match line.find("\"checked\":") {
            Some(at) => {
                let head = &line[..at + "\"checked\":".len()];
                let tail: String = line[at + "\"checked\":".len()..]
                    .chars()
                    .skip_while(|c| c.is_ascii_digit())
                    .collect();
                format!("{head}{checked}{tail}")
            }
            None => line.to_string(),
        };
        out.push_str(&patched);
        out.push('\n');
    }
    fs::write(&path, out).unwrap();

    let mut second = Engine::new("example.com", &root, 1, 0).unwrap();
    second.set_snapshot(SnapshotMode::Newest);
    second.set_refresh_days(30);
    let stale = second.stale_paths();
    assert!(stale.contains("old.html"), "старый снимок перекачивается");
    assert!(!stale.contains("new.html"), "свежий снимок не трогаем");

    // В режиме oldest журнал ведёт себя как в 3.4.0: перекачки нет.
    second.set_snapshot(SnapshotMode::Oldest);
    assert!(second.stale_paths().is_empty());
    let _ = engine;
    let _ = fs::remove_dir_all(&root);
}

/// Д-26: числа отчёта совпадают с содержимым копии.
#[test]
fn report_numbers_match_copy() {
    // Язык подписей в отчёте — глобальный на процесс: тест про английский
    // отчёт переключает его под замком, поэтому здесь тот же замок. Без него
    // отчёт изредка собирался по-английски и проверка русской подписи падала
    // (плавающий отказ, ловился 1 раз на 10–15 прогонов).
    let _lang = LANG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    crate::tr::set_english(false);
    let root = workdir("reportnb");
    put(
            &root,
            "index.html",
            b"<html><body><a href=\"/a.html\">a</a><img src=\"/i.png\"><a href=\"/gone.html\">g</a></body></html>",
        );
    put(
        &root,
        "a.html",
        b"<html><body><a href=\"/index.html\">home</a></body></html>",
    );
    put(
        &root,
        "i.png",
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0",
    );
    let engine = build(&root);
    let stats = engine.verify();
    engine.report(stats).unwrap();

    // Пересчёт по диску: файлов в копии столько же, сколько лежит в папке site.
    let site_root = fs::canonicalize(root.join("site")).expect("каталог копии");
    let (files, _unreadable) = walk_files(&site_root);
    let doc = fs::read_to_string(root.join("report.html")).unwrap();
    assert_eq!(stats.pages, 2, "две страницы");
    assert_eq!(stats.broken, 1, "одна цель отсутствует");
    assert!(
        doc.contains(&format!("<td class='n'>{}</td>", files.len()))
            || doc.contains(&format!("<div class=\"v\">{}</div>", files.len())),
        "число файлов копии есть в отчёте ({})",
        files.len()
    );
    assert!(
        doc.contains("Свежесть копии"),
        "в отчёте есть раздел свежести"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn verify_counts_single_quoted_broken_links() {
    let root = workdir("verify");
    put(
            &root,
            "index.html",
            b"<html><body><a href='/nope.html'>x</a><a href=\"/nope2.html\">y</a><a href=\"https://other.org/z\">z</a></body></html>",
        );
    let engine = build(&root);
    let stats = engine.verify();
    assert_eq!(stats.pages, 1);
    assert_eq!(stats.refs, 2, "внешние ссылки не считаются");
    assert_eq!(stats.broken, 2);
    let _ = fs::remove_dir_all(&root);
}

/// П-Д2: inline-<script>, <style> и HTML-комментарии не портятся шаблоном атрибутов.
#[test]
fn inline_script_is_not_corrupted_by_link_rewriter() {
    let root = workdir("inlinejs");
    let page = concat!(
        "<html><head><style>body{background:url(/img/bg.png)}</style></head><body>",
        "<!-- <a href=\"/commented.html\">c</a> -->",
        "<a href=\"/ok.html\">ok</a>",
        "<script src=\"https://example.com/js/app.js\">",
        "k.async = 1, k.src = r, a.parentNode.insertBefore(k, a);",
        "el.async = true;el.src = (document.location.protocol == 'https:' ? 'https:' : 'http:') + '//a.ru/b.js';",
        "location.href = match[1];",
        "var s = \"<a href=\\'/bitrix/x\\'>\";",
        "var local = \"https://example.com/js/app.js\";",
        "var api = \"https://example.com/api/v1\";",
        "</script></body></html>"
    );
    put(&root, "index.html", page.as_bytes());
    put(&root, "ok.html", b"<html><body>ok</body></html>");
    put(&root, "img/bg.png", b"\x89PNG\r\n\x1a\n");
    put(&root, "js/app.js", b"console.log(1);");
    let engine = build(&root);
    let stats = engine.verify();
    let html = read(&root, "index.html");
    assert!(html.contains("k.src = r, a"), "JS испорчен: {html}");
    assert!(
        html.contains("el.src = (document.location.protocol"),
        "JS испорчен: {html}"
    );
    assert!(
        html.contains("location.href = match[1]"),
        "location.href испорчен: {html}"
    );
    assert!(
        html.contains("<a href=\\'/bitrix/x\\'>"),
        "строка JS испорчена: {html}"
    );
    assert!(
        html.contains("src=\"js/app.js\""),
        "src скрипта не переписан: {html}"
    );
    assert!(
        html.contains("var local = \"js/app.js\""),
        "локальный URL в <script> не переписан: {html}"
    );
    assert!(
        html.contains("var api = \"https://example.com/api/v1\""),
        "API URL изменён: {html}"
    );
    assert!(
        html.contains("url(img/bg.png)"),
        "style url() не переписан: {html}"
    );
    assert!(
        html.contains("<!-- <a href=\"/commented.html\">c</a> -->"),
        "комментарий тронут: {html}"
    );
    assert_eq!(stats.broken, 0, "комментарий не должен давать битую ссылку");
    let _ = fs::remove_dir_all(&root);
}

/// Р3-2 + ФТ-61 + ФТ-147: .js-файл переписывает цели в копии, а API оставляет абсолютным.
#[test]
fn js_file_rewrites_local_and_keeps_api() {
    let root = workdir("jsrewrite");
    put(
            &root,
            "js/app.js",
            br#"const img = "https://example.com/img/a.png"; const api = "https://example.com/api/v1"; const ext = "https://notexample.com/img/a.png";"#,
        );
    put(&root, "img/a.png", b"\x89PNG\r\n\x1a\n");
    let engine = build(&root);
    let js = read(&root, "js/app.js");
    assert!(
        js.contains("const img = \"../img/a.png\""),
        "JS не переписан: {js}"
    );
    assert!(
        js.contains("const api = \"https://example.com/api/v1\""),
        "API изменён: {js}"
    );
    assert!(
        js.contains("const ext = \"https://notexample.com/img/a.png\""),
        "чужой домен тронут: {js}"
    );
    assert_eq!(
        engine.shared.counters.script_left.load(Ordering::Relaxed),
        1
    );
    let _ = fs::remove_dir_all(&root);
}

/// Р3-1: ответ 429/504 с `Content-Encoding: gzip` и пустым/битым телом возвращает статус, а не Err.
#[test]
fn gzip_error_status_keeps_status_and_retry_after() {
    let root = workdir("gziperr");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut sock, &mut buf);
            let resp = if idx == 0 {
                b"HTTP/1.1 504 Gateway Timeout\r\nContent-Encoding: gzip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()
            } else {
                b"HTTP/1.1 429 Too Many Requests\r\nContent-Encoding: gzip\r\nRetry-After: 3\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot-gzip!".as_slice()
            };
            let _ = std::io::Write::write_all(&mut sock, resp);
        }
    });
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    let f1 = engine
        .shared
        .fetch_stream(&format!("http://{addr}/cdx?1"), &mut |_, _| {})
        .expect("504 не должен падать на gzip");
    assert_eq!(f1.status, 504);
    let f2 = engine
        .shared
        .fetch_stream(&format!("http://{addr}/cdx?2"), &mut |_, _| {})
        .expect("429 не должен падать на битом gzip");
    assert_eq!(f2.status, 429);
    assert_eq!(f2.retry_after, Some(3.0));
    let _ = srv.join();
    let _ = fs::remove_dir_all(&root);
}

/// П-Д1: если showNumPages > 1, inventory обходит все страницы CDX, не веря quick_query.
#[test]
fn inventory_walks_all_pages_when_numpages_gt_one() {
    let root = workdir("invpages");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        for _ in 0..4 {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = std::io::Read::read(&mut sock, &mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.contains("showNumPages=true") {
                "[[\"numpages\"],[\"3\"]]".to_string()
            } else if req.contains("page=0") {
                "[[\"timestamp\",\"original\",\"mimetype\",\"statuscode\",\"length\",\"digest\"],[\"20260101000000\",\"https://example.com/\",\"text/html\",\"200\",\"100\",\"A\"],[\"20260101000000\",\"https://example.com/p1\",\"text/html\",\"200\",\"100\",\"B\"]]".to_string()
            } else if req.contains("page=1") {
                "[[\"timestamp\",\"original\",\"mimetype\",\"statuscode\",\"length\",\"digest\"],[\"20260101000000\",\"https://example.com/p2\",\"text/html\",\"200\",\"100\",\"C\"],[\"20260101000000\",\"https://example.com/p3\",\"text/html\",\"200\",\"100\",\"D\"]]".to_string()
            } else if req.contains("page=2") {
                "[[\"timestamp\",\"original\",\"mimetype\",\"statuscode\",\"length\",\"digest\"],[\"20260101000000\",\"https://example.com/p4\",\"text/html\",\"200\",\"100\",\"E\"]]".to_string()
            } else {
                "[]".to_string()
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = std::io::Write::write_all(&mut sock, head.as_bytes());
            let _ = std::io::Write::write_all(&mut sock, body.as_bytes());
        }
    });
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    Arc::get_mut(&mut engine.shared).unwrap().agent_archive = format!("http://{addr}");
    engine.inventory().expect("inventory");
    assert_eq!(
        engine.items.len(),
        5,
        "должны собраться все 5 адресов с 3 страниц"
    );
    assert_eq!(engine.index_pages, 3);
    assert!(!engine.index_truncated);
    let _ = srv.join();
    let _ = fs::remove_dir_all(&root);
}

/// П-Д1: если showNumPages недоступен (400/503), проверяется page=1 и при наличии строк запускается полный обход.
#[test]
fn inventory_checks_page_one_when_estimate_unavailable() {
    let root = workdir("invnoest");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        for _ in 0..6 {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = std::io::Read::read(&mut sock, &mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = if req.contains("showNumPages=true") {
                ("400 Bad Request", "error".to_string())
            } else if req.contains("page=0") {
                ("200 OK", "[[\"timestamp\",\"original\",\"mimetype\",\"statuscode\",\"length\",\"digest\"],[\"20260101000000\",\"https://example.com/\",\"text/html\",\"200\",\"100\",\"A\"]]".to_string())
            } else if req.contains("page=1") {
                ("200 OK", "[[\"timestamp\",\"original\",\"mimetype\",\"statuscode\",\"length\",\"digest\"],[\"20260101000000\",\"https://example.com/p2\",\"text/html\",\"200\",\"100\",\"B\"]]".to_string())
            } else if req.contains("page=2") {
                ("200 OK", "[[\"timestamp\",\"original\",\"mimetype\",\"statuscode\",\"length\",\"digest\"]]".to_string())
            } else {
                ("200 OK", "[[\"timestamp\",\"original\",\"mimetype\",\"statuscode\",\"length\",\"digest\"],[\"20260101000000\",\"https://example.com/\",\"text/html\",\"200\",\"100\",\"A\"]]".to_string())
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = std::io::Write::write_all(&mut sock, head.as_bytes());
            let _ = std::io::Write::write_all(&mut sock, body.as_bytes());
        }
    });
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    Arc::get_mut(&mut engine.shared).unwrap().agent_archive = format!("http://{addr}");
    engine.inventory().expect("inventory");
    assert_eq!(
        engine.items.len(),
        2,
        "должны собраться адреса и с page=0, и с page=1"
    );
    assert!(!engine.index_truncated);
    let _ = srv.join();
    let _ = fs::remove_dir_all(&root);
}

/// Р3-3: после удаления сирот в инкрементальной сборке site_cache, verify() и report.html согласованы.
#[test]
fn drop_orphans_updates_site_cache_for_verify_and_report() {
    let root = workdir("orphanscache");
    put(
        &root,
        "index.html",
        b"<html><body><a href=\"/a.html\">a</a></body></html>",
    );
    put(&root, "a.html", b"<html><body>a</body></html>");
    let first = build(&root);
    assert_eq!(first.verify().broken, 0);
    assert_eq!(first.site_files.load(Ordering::Relaxed), 2);

    fs::remove_file(root.join("mirror").join("a.html")).unwrap();
    let second = Engine::new("example.com", &root, 1, 0).unwrap();
    second.build().unwrap();
    let stats = second.verify();
    assert_eq!(
        stats.broken, 1,
        "удалённый сирота должен стать битой ссылкой"
    );
    assert_eq!(second.site_files.load(Ordering::Relaxed), 1);
    let report_path = second.report(stats).unwrap();
    let doc = fs::read_to_string(report_path).unwrap();
    assert!(
        doc.contains("<div class=\"v\">1</div>"),
        "в отчёте должен быть 1 файл: {doc}"
    );
    let _ = fs::remove_dir_all(&root);
}

/// Р3-4: Queue::mark_seen не пускает уже лежащие на диске пути обратно в очередь.
#[test]
fn queue_mark_seen_blocks_already_paths() {
    let item = |p: &str| Item {
        url: format!("https://example.com/{p}"),
        ts: "20260101000000".to_string(),
        orig: format!("https://example.com/{p}"),
        mime: "text/html".to_string(),
        path: p.to_string(),
        kind: "html",
        len: 0,
        digest: String::new(),
        same_as: String::new(),
    };
    let queue = Queue::new(vec![item("todo.html")], 1);
    queue.mark_seen(["already.html"]);
    assert!(
        !queue.push(item("already.html")),
        "already не должен добавляться повторно"
    );
    assert!(
        queue.push(item("fresh.html")),
        "новый путь должен добавляться"
    );
}

/// Д-102: ошибка TLS-сертификата не переводит прогон на открытый http://.
#[test]
fn tls_certificate_error_does_not_switch_scheme() {
    let _lang = LANG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    assert!(!scheme_switch_worthwhile(
        "tls handshake failed: invalid certificate"
    ));
    assert!(!scheme_switch_worthwhile("rustls: UnknownIssuer"));
    assert!(scheme_switch_worthwhile(
        "tcp connect error: connection refused (os error 10061)"
    ));
    assert!(explain_net("invalid certificate: UnknownIssuer").contains("сертификат"));
}

#[test]
fn case_variants_survive_build_and_reverse_resume() {
    let root = workdir("case-variants");
    let mut plan = PathPlan::default();
    let upper = plan.reserve("A/index.html".into());
    let lower = plan.reserve("a/index.html".into());
    assert_ne!(upper.to_lowercase(), lower.to_lowercase());
    put(&root, &upper, b"<html>UPPER</html>");
    put(&root, &lower, b"<html>lower</html>");
    put(
        &root,
        "index.html",
        br##"<html><a href="/A">1</a><a href="/a#frag">2</a><a href="a">3</a></html>"##,
    );
    let engine = build(&root);
    assert!(read(&root, &upper).contains("UPPER"));
    assert!(read(&root, &lower).contains("lower"));
    let page = read(&root, "index.html");
    assert!(page.contains(&upper), "{page}");
    let leaf = lower.rsplit('/').next().unwrap();
    assert!(page.contains(&format!("{leaf}#frag")), "{page}");
    assert_eq!(page.matches(leaf).count(), 2, "{page}");
    let mut again = engine.path_plan();
    assert_eq!(again.reserve("a/index.html".into()), lower);
    assert_eq!(again.reserve("A/index.html".into()), upper);
    // При прерванном скачивании вариант может оказаться единственным файлом.
    fs::remove_file(root.join("mirror").join(&upper)).unwrap();
    *engine.mirror_cache.lock().unwrap() = None;
    assert_eq!(engine.path_plan().reserve("a/index.html".into()), lower);
    let _ = fs::remove_dir_all(&root);
}

/// ФТ-142/143: текстовый файл больше text_limit копируется как есть без переписывания.
#[test]
fn text_limit_copies_large_file_as_is() {
    let root = workdir("textlimit");
    let raw = b"<html><body><a href=\"/x.html\">x</a></body></html>";
    put(&root, "index.html", raw);
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    engine.set_text_limit(10);
    engine.build().unwrap();
    let built = fs::read(root.join("site").join("index.html")).unwrap();
    assert_eq!(
        built, raw,
        "большой текстовый файл должен копироваться байт-в-байт"
    );
    assert_eq!(engine.text_skipped.load(Ordering::Relaxed), 1);
    let _ = fs::remove_dir_all(&root);
}

/// П-Д4: пути непрочитанных каталогов сохраняются и попадают в report.html.
#[test]
fn unreadable_dir_paths_appear_in_report() {
    let root = workdir("unreadable_report");
    put(&root, "index.html", b"<html><body>ok</body></html>");
    let engine = build(&root);
    let missing_dir = root.join("missing_sub");
    let (_files, bad) = walk_files_detailed(&missing_dir);
    assert_eq!(bad.len(), 1);
    engine.note_unreadable(&missing_dir, &bad);
    let stats = engine.verify();
    let doc = fs::read_to_string(engine.report(stats).unwrap()).unwrap();
    assert!(
        doc.contains("missing_sub"),
        "путь непрочитанного каталога должен быть в отчёте: {doc}"
    );
    let _ = fs::remove_dir_all(&root);
}

/// Д-135: потолок Gate согласован с числом воркеров, слот освобождается при suspend.
#[test]
fn gate_respects_worker_cap() {
    let gate = Gate::new_capped(2, 1);
    assert_eq!(gate.limit(), 1);
    gate.set_limit(24);
    assert_eq!(gate.limit(), 1, "потолок 1 воркера не должен превышаться");

    let gate2 = Gate::new_capped(2, 6);
    assert_eq!(gate2.limit(), 2);
    gate2.set_limit(12);
    assert_eq!(gate2.limit(), 6);
}

/// Д-135: AIMD не снижает потоки на мелких файлах, сбрасывает 429-серию на чистом окне
/// и реагирует на 5xx-перегрузку и резкий рост задержки.
#[test]
fn aimd_handles_small_files_streak_and_overload() {
    let mut streak = 2;
    let mut base = 700.0;
    // Чистое окно с мелкими файлами и нормальной задержкой: серия 429 сбрасывается,
    // а лимит растёт, а не падает.
    let (next, pause) = aimd_step(6, 16, &mut streak, &mut base, 5, 2000.0, 0, 0, 750.0);
    assert!(!pause);
    assert_eq!(streak, 0, "серия 429 обязана сбрасываться на чистом окне");
    assert_eq!(next, 7);

    // Три окна подряд с 429 вызывают паузу 120 с и сброс к 2.
    for i in 0..2 {
        let (l, p) = aimd_step(8, 16, &mut streak, &mut base, 0, 0.0, 1, 0, 0.0);
        assert!(!p, "итерация {i} ещё без паузы");
        assert_eq!(l, 4);
    }
    let (l, p) = aimd_step(4, 16, &mut streak, &mut base, 0, 0.0, 1, 0, 0.0);
    assert!(p);
    assert_eq!(l, 2);

    // Перегрузка 5xx/таймаутами мягко снижает лимит.
    let (l, p) = aimd_step(8, 16, &mut streak, &mut base, 0, 0.0, 0, 2, 0.0);
    assert!(!p);
    assert_eq!(l, 6);

    // Резкий рост задержки (>2.5x от базовой и >3 с) снижает лимит на 1.
    let (l, p) = aimd_step(8, 16, &mut streak, &mut base, 1, 1000.0, 0, 0, 4500.0);
    assert!(!p);
    assert_eq!(l, 7);
}

/// ОШ-15: cleanup_temp действительно находит и удаляет .part в mirror и data.
#[test]
fn cleanup_temp_removes_part_files() {
    let root = workdir("cleanpart");
    let m_sub = root.join("data").join("staging").join("sub");
    let d_dir = root.join("data");
    fs::create_dir_all(&m_sub).unwrap();
    fs::create_dir_all(&d_dir).unwrap();
    let part1 = m_sub.join("a.css.part");
    let keep = m_sub.join("a.css");
    let part2 = d_dir.join("build.jsonl.part");
    fs::write(&part1, b"123").unwrap();
    fs::write(&keep, b"body{}").unwrap();
    fs::write(&part2, b"{}").unwrap();

    let engine = Engine::new("example.com", &root, 2, 0).unwrap();
    let removed = engine.cleanup_temp();
    assert_eq!(removed, 2, "должны удалиться оба .part-файла");
    assert!(!part1.exists());
    assert!(!part2.exists());
    assert!(keep.exists(), "готовый файл должен сохраниться");
    let _ = fs::remove_dir_all(&root);
}

/// ОШ-16: локализованный код отказа 10061 переключает схему https -> http.
#[test]
fn scheme_switch_handles_localized_10061() {
    assert!(scheme_switch_worthwhile(
        "io: Подключение не установлено, т.к. конечный компьютер отверг запрос на подключение. (os error 10061)"
    ));
    assert!(scheme_switch_worthwhile(
        "network unreachable (os error 10051)"
    ));
}

/// Д-137: обрыв тела внутри save_body повторяется второй попыткой и сохраняет файл.
#[test]
fn attempt_retries_when_save_body_drops_mid_stream() {
    let root = workdir("bodyretry");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        if let Ok((mut s1, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut s1, &mut buf);
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n";
            let _ = std::io::Write::write_all(&mut s1, head.as_bytes());
            let _ = std::io::Write::write_all(&mut s1, b"<html><body>partial");
        }
        if let Ok((mut s2, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut s2, &mut buf);
            let body = format!("<html><body>{}</body></html>", "x".repeat(300));
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = std::io::Write::write_all(&mut s2, head.as_bytes());
            let _ = std::io::Write::write_all(&mut s2, body.as_bytes());
        }
    });
    let mut engine = Engine::new("example.com", &root, 2, 0).unwrap();
    Arc::get_mut(&mut engine.shared).unwrap().agent_archive = format!("http://{addr}");
    let item = Item {
        url: "https://example.com/page.html".to_string(),
        ts: "20260101000000".to_string(),
        orig: "https://example.com/page.html".to_string(),
        mime: "text/html".to_string(),
        path: "page.html".to_string(),
        kind: "html",
        len: 320,
        digest: String::new(),
        same_as: String::new(),
    };
    let res = engine.shared.attempt(&item, "20260101000000", 20);
    assert!(
        matches!(res, Attempt::Saved { .. }),
        "повтор после обрыва тела должен спасти файл"
    );
    assert!(root.join("mirror").join("page.html").exists());
    assert!(!root.join("mirror").join("page.html.part").exists());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&root);
}

/// Д-136: добор по ссылкам сохраняет каталоги как `<dir>/index.html`, не мешая вложенным путям.
#[test]
fn rescue_maps_directory_keys_to_index_html() {
    let root = workdir("rescuedir");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let body = format!("<html><body>{}</body></html>", "a".repeat(300));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = std::io::Write::write_all(&mut s, head.as_bytes());
                let _ = std::io::Write::write_all(&mut s, body.as_bytes());
            }
        }
    });
    let mut engine = Engine::new("example.com", &root, 2, 0).unwrap();
    Arc::get_mut(&mut engine.shared).unwrap().agent_archive = format!("http://{addr}");
    let got = engine.rescue(&[
        "catalog/about".to_string(),
        "catalog/about/history.html".to_string(),
    ]);
    assert_eq!(got, 2);
    assert!(
        root.join("mirror")
            .join("catalog")
            .join("about")
            .join("index.html")
            .is_file()
    );
    assert!(
        root.join("mirror")
            .join("catalog")
            .join("about")
            .join("history.html")
            .is_file()
    );
    let _ = srv.join();
    let _ = fs::remove_dir_all(&root);
}

/// П-1 / Д-138: gzip-сжатый CSS без заголовка Content-Encoding распаковывается при сборке и в commit.
#[test]
fn gzipped_css_is_unpacked_automatically() {
    use std::io::Write as _;
    let root = workdir("gunzipcss");
    let css = b"body { color: #123456; margin: 0; }";
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(css).unwrap();
    let gz = enc.finish().unwrap();
    assert!(gz.starts_with(&[0x1F, 0x8B]));

    put(
        &root,
        "index.html",
        b"<html><head><link rel=\"stylesheet\" href=\"/a.css\"></head></html>",
    );
    put(&root, "a.css", &gz);
    let engine = build(&root);
    let built_css = fs::read(root.join("site").join("a.css")).unwrap();
    assert_eq!(built_css, css, "CSS в копии должен быть распакован");
    assert_eq!(engine.build_gunzipped.load(Ordering::Relaxed), 1);
    let _ = fs::remove_dir_all(&root);
}

/// П-3 / Д-139: корневые ссылки вне копии уходят на живой сайт, а verify/rescue всё ещё видят цель.
#[test]
fn missing_root_links_become_absolute_while_verify_counts_broken() {
    let root = workdir("rootmiss");
    put(
        &root,
        "index.html",
        b"<html><body><a href=\"/absent.html\">x</a></body></html>",
    );
    let engine = build(&root);
    let html = read(&root, "index.html");
    assert!(
        html.contains("href=\"https://example.com/absent.html\""),
        "корневая ссылка без цели должна стать абсолютной: {html}"
    );
    let stats = engine.verify();
    assert_eq!(
        stats.broken, 1,
        "verify обязан учитывать отсутствующую цель"
    );
    assert_eq!(engine.broken_keys(), vec!["absent.html".to_string()]);
    let _ = fs::remove_dir_all(&root);
}

/// П-4 / Д-140: HTML-страница под расширением ресурса (.ico/.css) считается непригодной в commit.
#[test]
fn commit_rejects_html_disguised_as_resource() {
    let root = workdir("htmlres");
    let item = Item {
        url: "https://example.com/favicon.ico".to_string(),
        ts: "20260101000000".to_string(),
        orig: "https://example.com/favicon.ico".to_string(),
        mime: "image/x-icon".to_string(),
        path: "favicon.ico".to_string(),
        kind: "img",
        len: 64,
        digest: String::new(),
        same_as: String::new(),
    };
    let tmp = root.join("mirror").join("favicon.ico.part");
    fs::create_dir_all(tmp.parent().unwrap()).unwrap();
    let body = b"<!DOCTYPE html><html><head><title>404</title></head><body>Not found</body></html>";
    fs::write(&tmp, body).unwrap();
    let engine = Engine::new("example.com", &root, 1, 0).unwrap();
    let saved = Saved {
        head: Head {
            status: 200,
            content_type: Some("text/html".to_string()),
            ..Default::default()
        },
        len: body.len() as u64,
        head_bytes: body.to_vec(),
        tmp: tmp.clone(),
    };
    assert!(engine.shared.commit(&item, &saved, 20).unwrap().is_none());
    assert_eq!(engine.shared.counters.mismatched.load(Ordering::Relaxed), 1);
    assert!(!tmp.exists());
    let _ = fs::remove_dir_all(&root);
}

/// П-7 / Д-141: стратифицированный limit_order не забивает лимит вариантами одной рубрики.
#[test]
fn limit_order_diversifies_sections_and_prioritizes_assets() {
    let mk = |u: &str, p: &str, k: &'static str| Item {
        url: u.to_string(),
        ts: "20260101000000".to_string(),
        orig: u.to_string(),
        mime: String::new(),
        path: p.to_string(),
        kind: k,
        len: 100,
        digest: String::new(),
        same_as: String::new(),
    };
    let mut items = vec![mk("https://e.com/", "index.html", "html")];
    for i in 0..50 {
        items.push(mk(
            &format!("https://e.com/a/p?v={i}"),
            &format!("a/p__q_{i:04}.html"),
            "html",
        ));
    }
    items.push(mk("https://e.com/news/1.html", "news/1.html", "html"));
    items.push(mk("https://e.com/static/app.css", "static/app.css", "code"));

    let ordered = limit_order(items);
    let top10: Vec<&str> = ordered.iter().take(10).map(|i| i.path.as_str()).collect();
    assert_eq!(top10[0], "index.html");
    assert!(
        top10.contains(&"static/app.css"),
        "стили должны попадать в топ: {top10:?}"
    );
    assert!(
        top10.contains(&"news/1.html"),
        "другой раздел должен попадать в топ: {top10:?}"
    );
}

/// П-8 и П-9 / Д-142, Д-143: поддомены ассетов и минификатор `/min/?f=...` связываются локально.
#[test]
fn subdomains_and_minifier_links_resolve_locally() {
    let root = workdir("submin");
    put(
            &root,
            "index.html",
            b"<html><head><link rel=\"stylesheet\" href=\"//cdn.example.com/c/0.css\"><link rel=\"stylesheet\" href=\"/bld/min/?f=css/a.css,css/b.css\"></head></html>",
        );
    put(&root, "cdn.example.com/c/0.css", b"h1{color:red}");
    put(&root, "css/a.css", b".a{margin:0}");
    put(&root, "css/b.css", b".b{padding:0}");

    let engine = build(&root);
    let html = read(&root, "index.html");
    assert!(
        html.contains("href=\"cdn.example.com/c/0.css\""),
        "ссылка на поддомен должна переписаться: {html}"
    );
    assert!(
        html.contains("_min/"),
        "минификатор должен собраться в _min/: {html}"
    );
    assert_eq!(engine.minifier_built.load(Ordering::Relaxed), 1);
    let _ = fs::remove_dir_all(&root);
}
