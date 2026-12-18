use super::*;

#[test]
fn parse_cdx_rows_skips_header_and_container() {
    let body = br#"[["timestamp","original","mimetype","statuscode"],
["20020120142510","http://example.com:80/","text/html","200"],
["20030101000000","https://example.com/a","text/html","200"]]"#;
    let rows = parse_rows(body);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].field(body, 0).unwrap(), "20020120142510");
    assert_eq!(rows[0].field(body, 1).unwrap(), "http://example.com:80/");
    assert_eq!(rows[1].field(body, 1).unwrap(), "https://example.com/a");
    // Поле берётся из тела, а не из копии: для обычного адреса копии нет.
    assert!(matches!(
        rows[1].field(body, 1).unwrap(),
        std::borrow::Cow::Borrowed(_)
    ));
}

/// Прежний разбор: `Vec<char>` и строка на каждое поле. Оставлен только в
/// тестах — как эталон для сверки и как база для замера (Д-64, ФТ-158).
fn parse_rows_legacy(body: &[u8]) -> Vec<Vec<String>> {
    let text = String::from_utf8_lossy(body);
    let chars: Vec<char> = text.chars().collect();
    let mut rows = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '[' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        if j >= chars.len() || chars[j] != '"' {
            i += 1;
            continue;
        }
        i = j;
        let mut row: Vec<String> = Vec::new();
        loop {
            while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
                i += 1;
            }
            if i >= chars.len() || chars[i] == ']' {
                i += 1;
                break;
            }
            if chars[i] == '"' {
                i += 1;
                let mut value = String::new();
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                        value.push(match chars[i] {
                            'n' => '\n',
                            't' => '\t',
                            c => c,
                        });
                    } else {
                        value.push(chars[i]);
                    }
                    i += 1;
                }
                i += 1;
                row.push(value);
            } else {
                i += 1;
            }
        }
        if row.len() >= 2 && row[0] != "timestamp" {
            rows.push(row);
        }
    }
    rows
}

/// Тело ответа CDX на `rows` строк — как приходит от архива.
fn cdx_body(rows: usize) -> Vec<u8> {
    let mut text = String::with_capacity(rows * 220 + 8);
    text.push('[');
    for n in 0..rows {
        if n > 0 {
            text.push(',');
        }
        text.push_str(&format!(
                "[\"20240101120000\",\"https://example.com/catalog/product-{n}.html\",\"text/html\",\"200\",\"12345\",\"ABC{n}DEF\"]"
            ));
    }
    text.push(']');
    text.into_bytes()
}

/// Д-64: новый разбор даёт то же, что прежний, на обычном теле,
/// на экранировании и на обрезанном ответе.
#[test]
fn parse_rows_matches_legacy() {
    let cases: Vec<Vec<u8>> = vec![
        cdx_body(200),
        br#"[["timestamp","original","mimetype"],["1","https://e.com/a","text/html"]]"#.to_vec(),
        br#"[["1","https://e.com/a\"b","text/html","200"]]"#.to_vec(),
        // обрыв тела: прежний разбор отдавал обрезанный адрес, новый — нет
        br#"[["1","https://e.co"#.to_vec(),
    ];
    // Тела, на которых оба разбора обязаны дать непустой результат (Д-92:
    // раньше пустой разбор сходился с прежним, и тест проходил на сломанном коде).
    for body in cases.iter().take(3) {
        let legacy = parse_rows_legacy(body);
        let fresh = parse_rows(body);
        assert!(
            !fresh.is_empty(),
            "разбор вернул пусто на теле {}",
            body.len()
        );
        assert_eq!(legacy.len(), fresh.len(), "число строк");
        for (old_row, new_row) in legacy.iter().zip(fresh.iter()) {
            assert_eq!(old_row.len(), new_row.len(), "число полей");
            for (idx, expected) in old_row.iter().enumerate().take(MAX_FIELDS) {
                assert_eq!(
                    Some(expected.as_str()),
                    new_row.field(body, idx).as_deref(),
                    "поле {idx}"
                );
            }
        }
    }
    // Обрыв тела — единственное ожидаемое расхождение: новый разбор-strict
    // отбрасывает недописанную строку, прежний отдавал обрезанный адрес.
    let broken = cases.last().expect("тело с обрывом");
    assert!(
        parse_rows(broken).is_empty(),
        "обрезанный адрес не должен сохраняться"
    );
}

/// ФТ-158: разбор по срезам не медленнее прежнего в пять раз. Замер
/// помечен `#[ignore]`, потому что время зависит от машины; запуск:
/// `cargo test --release -- --ignored bench_parse_rows --nocapture`.
#[test]
#[ignore = "замер производительности, запускается отдельно"]
fn bench_parse_rows() {
    let body = cdx_body(20_000);
    let mib = body.len() as f64 / 1_048_576.0;
    // Прогрев: первый прогон включает страницы памяти.
    let _ = parse_rows(&body);
    let _ = parse_rows_legacy(&body);

    let mut legacy_best = f64::MAX;
    let mut fresh_best = f64::MAX;
    for _ in 0..5 {
        let started = std::time::Instant::now();
        let legacy = parse_rows_legacy(&body);
        legacy_best = legacy_best.min(started.elapsed().as_secs_f64());
        assert_eq!(legacy.len(), 20_000);
        let started = std::time::Instant::now();
        let fresh = parse_rows(&body);
        fresh_best = fresh_best.min(started.elapsed().as_secs_f64());
        assert_eq!(fresh.len(), 20_000);
    }
    println!(
        "parse_rows: тело {mib:.2} МБ, 20 000 строк — прежний {:.1} мс, новый {:.1} мс, ускорение {:.1}x",
        legacy_best * 1000.0,
        fresh_best * 1000.0,
        legacy_best / fresh_best
    );
    // Д-92: при нулевом знаменателе отношение давало бесконечность и тест
    // проходил на любом результате — считаем только по положительным замерам.
    assert!(legacy_best > 0.0 && fresh_best > 0.0, "замер не состоялся");
    assert!(
        legacy_best / fresh_best >= 5.0,
        "разбор по срезам обязан быть не медленнее чем в пять раз: {:.1}x",
        legacy_best / fresh_best
    );
}

/// Дата снимка с многобайтовыми символами не должна ронять прогон: раньше
/// срез по байтам паниковал, а при `panic = "abort"` это конец всего прогона.
#[test]
fn stamp_readable_does_not_panic_on_multibyte() {
    assert_eq!(stamp_readable("20251115030405"), "2025-11-15");
    // Три трёхбайтовых символа: проверка длины проходит, срез по байтам — нет.
    let wide = "\u{4e2d}\u{4e2d}\u{4e2d}";
    assert_eq!(
        stamp_readable(wide),
        wide,
        "не-ASCII дата остаётся как есть"
    );
    assert_eq!(stamp_readable(""), "");
    assert_eq!(stamp_readable("2025"), "2025");
}

/// Конец списка целей ищется с учётом кавычек: `]` внутри пути — часть пути,
/// а не конец списка (прежний поиск первого `]` оставлял пустой список).
#[test]
fn journal_targets_with_bracket_are_not_truncated() {
    let line =
        r#"{"path":"a.html","size":1,"mtime":2,"page":true,"targets":["a[1].html","b.html"]}"#;
    let (path, entry) = parse_journal_line(line).expect("строка разбирается");
    assert_eq!(path, "a.html");
    assert_eq!(
        entry.targets.as_slice(),
        ["a[1].html".to_string(), "b.html".to_string()]
    );

    let list = r#"["a[1].html","b.html"]"#;
    assert_eq!(
        targets_end(list),
        Some(list.len() - 1),
        "конец списка — последняя скобка, а не скобка внутри пути"
    );
}

/// Ключ ссылки не должен указывать за пределы копии: иначе добор писал бы не
/// туда, куда собирается копия. Проверяется сам инвариант, а не форма записи:
/// на Windows выход через «..» даёт путь с буквой диска, на Linux — обычный
/// относительный, и это законно, пока путь остаётся внутри зеркала.
#[test]
fn ref_key_never_leads_outside_copy() {
    let dir = std::env::temp_dir().join(format!(
        "sr-key-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::create_dir_all(&dir);
    let engine = Engine::new("example.com", &dir, 1, 0).unwrap();
    let mirror = dir.join("mirror");
    assert_eq!(engine.ref_key("/a.html", "").as_deref(), Some("a.html"));
    for raw in [
        "../..",
        "../../etc/passwd",
        "C:/Windows/Temp/x.html",
        "//evil/x",
    ] {
        if let Some(key) = engine.ref_key(raw, "") {
            let dest = mirror.join(&key);
            assert!(
                dest.starts_with(&mirror),
                "ключ {raw} → {key} выводит запись за пределы копии"
            );
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Сетевой путь требует формы \\?\UNC\server\share: иначе из него получалось \\?\\\server и операции молча не работали.
#[cfg(windows)]
#[test]
fn long_path_keeps_unc_share() {
    let unc = Path::new(r"\\srv\share\deep\file.html");
    assert_eq!(
        long_path(unc),
        PathBuf::from(r"\\?\UNC\srv\share\deep\file.html")
    );
    let plain = Path::new(r"C:\tmp\file.html");
    assert_eq!(long_path(plain), PathBuf::from(r"\\?\C:\tmp\file.html"));
    // Уже с префиксом — не трогаем.
    let ready = Path::new(r"\\?\C:\tmp\file.html");
    assert_eq!(long_path(ready), ready.to_path_buf());
}

/// `..` выше корня не снимает сам корень (найдено на код-ревью).
///
/// Проверка про букву диска, поэтому только Windows: на Linux `C:\..\x`
/// — обычное относительное имя, и ожидание `C:\x` там бессмысленно.
#[cfg(windows)]
#[test]
fn parent_dir_does_not_remove_root() {
    let root_case = absolute_dir(Path::new(r"C:\..\x"));
    let text = root_case.to_string_lossy().to_lowercase();
    assert!(
        text.ends_with(r"c:\x"),
        "ожидался путь на диске C, получено {text}"
    );
    assert!(!text.contains("c:x"), "путь стал относительным: {text}");
    // Обычный `..` внутри дерева по-прежнему работает.
    let inner = absolute_dir(Path::new(r"C:\dev\a\..\b"))
        .to_string_lossy()
        .to_lowercase();
    assert!(inner.ends_with(r"dev\b"), "получено {inner}");
}

/// Понятная причина сетевой ошибки и код в скобках (визуальный тест 14.11.2026).
#[test]
fn net_errors_get_plain_reason() {
    let refused = explain_net(
        "io: Подключение не установлено, т.к. конечный компьютер отверг запрос на подключение. (os error 10061)",
    );
    assert!(refused.contains("10061"), "код потерян: {refused}");
    assert!(
        !refused.contains("конечный компьютер"),
        "системный текст остался: {refused}"
    );
    let slow = explain_net("timeout: per read");
    assert!(
        slow.to_lowercase().contains("время") || slow.contains("time"),
        "{slow}"
    );
    // Неизвестная ошибка остаётся как есть — врать про причину нельзя.
    assert_eq!(explain_net("http status 404"), "http status 404");
}

/// Путь для показа не содержит служебного префикса (Д-105).
#[test]
fn show_path_strips_long_prefix() {
    assert_eq!(show_path(Path::new(r"\\?\C:\tmp\a.html")), r"C:\tmp\a.html");
    assert_eq!(
        show_path(Path::new(r"\\?\UNC\srv\share\x")),
        r"\\srv\share\x"
    );
    assert_eq!(show_path(Path::new(r"C:\tmp")), r"C:\tmp");
}

/// Закрытие очереди будит ждущего воркера: иначе `join` в конце прогона висит.
#[test]
fn queue_close_wakes_waiter() {
    use std::sync::mpsc;
    let queue = std::sync::Arc::new(Queue::new(Vec::new(), 0));
    let (tx, rx) = mpsc::channel();
    let waiter = {
        let queue = std::sync::Arc::clone(&queue);
        std::thread::spawn(move || {
            let taken = queue.pop();
            let _ = tx.send(taken.is_none());
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    queue.close();
    let woken = rx.recv_timeout(std::time::Duration::from_secs(2));
    assert_eq!(
        woken,
        Ok(true),
        "ждущий воркер обязан проснуться по закрытию"
    );
    waiter.join().unwrap();
}

/// Запрос `fl=timestamp` отдаёт по одному полю в строке: такие строки
/// обязаны разбираться, иначе добор дат снимков молча не работает.
#[test]
fn parse_rows_keeps_single_field_rows() {
    let body = "[[\"timestamp\"],\n[\"20261112010903\"],\n[\"20261112021434\"]]";
    let rows = parse_rows(body.as_bytes());
    assert_eq!(rows.len(), 2, "шапка отброшена, две даты остались");
    assert_eq!(rows[0].field(body.as_bytes(), 0).unwrap(), "20261112010903");
    assert_eq!(rows[1].field(body.as_bytes(), 0).unwrap(), "20261112021434");
}

/// Д-64: экранирование, обрыв тела и лишние поля.
#[test]
fn parse_rows_survives_escapes_and_broken_body() {
    let body = br#"[["1","https://e.com/a\"b","text/html","200"]]"#;
    let rows = parse_rows(body);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].field(body, 1).unwrap(), "https://e.com/a\"b");

    // Тело обрывается на середине поля — строки нет, но и паники нет.
    let broken = br#"[["1","https://e.co"#;
    assert!(parse_rows(broken).is_empty(), "незакрытая строка не адрес");

    // Полей больше шести: первые шесть читаются, счётчик сохраняется.
    let long = "[[\"1\",\"https://e.com/\",\"text/html\",\"200\",\"10\",\"D\",\"лишнее\"]]";
    let rows = parse_rows(long.as_bytes());
    assert_eq!(rows[0].len(), 7, "счётчик полей сохраняется");
    assert_eq!(rows[0].field(long.as_bytes(), 5).unwrap(), "D");
    assert!(
        rows[0].field(long.as_bytes(), 6).is_none(),
        "седьмое поле не хранится"
    );
}

#[test]
fn parse_pages_variants() {
    // формат «пары ключ — значение»
    assert_eq!(parse_pages(r#"[["numpages"],["912"]]"#), Some(912));
    // объектный формат: раньше не распознавался (см. план, Д-07)
    assert_eq!(parse_pages(r#"{"pages": 3}"#), Some(3));
    assert_eq!(parse_pages(r#"{"pages": 41, "other": 1}"#), Some(41));
    // голое число
    assert_eq!(parse_pages("12"), Some(12));
    assert_eq!(parse_pages(""), None);
    assert_eq!(parse_pages(r#"{"pages": 0}"#), None);
}

/// Д-55 часть 2: после добора пересобираются только затронутые страницы.
/// Ссылка, оставленная абсолютной (цели не было), должна стать относительной,
/// а нетронутая страница — сохранить прежнее время изменения.
#[test]
fn dirty_build_rewrites_only_affected_pages() {
    let dir = std::env::temp_dir().join(format!(
        "sr-dirty-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::create_dir_all(dir.join("mirror"));
    let engine = Engine::new("example.com", &dir, 1, 0).unwrap();
    let put = |rel: &str, body: &str| {
        let full = dir.join("mirror").join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, body).unwrap();
    };
    put(
        "index.html",
        "<html><body><a href=\"https://example.com/a.html\">a</a>             <a href=\"https://example.com/missing.html\">m</a></body></html>",
    );
    put("a.html", "<html><body>a</body></html>");
    engine.build().unwrap();
    let page = dir.join("site").join("index.html");
    let first = fs::read_to_string(&page).unwrap();
    assert!(
        first.contains("https://example.com/missing.html"),
        "цели нет — адрес остался абсолютным: {first}"
    );

    // Имитируем добор: файл появился, страница стала «грязной».
    put("missing.html", "<html><body>m</body></html>");
    let mut dirty = HashSet::new();
    dirty.insert("index.html".to_string());
    *engine.mirror_cache.lock().unwrap() = None;
    engine.build_dirty(Some(&dirty)).unwrap();
    let second = fs::read_to_string(&page).unwrap();
    assert!(
        second.contains("href=\"missing.html\""),
        "после пересборки ссылка относительная: {second}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Д-55: очередь не теряет адрес, добавленный во время работы, и не берёт
/// повторный путь. Закрытие освобождает ожидающего воркера.
#[test]
fn queue_takes_live_additions_and_dedupes_paths() {
    let item = |path: &str| Item {
        url: format!("https://example.com/{path}"),
        ts: "20260101000000".to_string(),
        orig: format!("https://example.com/{path}"),
        mime: "text/html".to_string(),
        path: path.to_string(),
        kind: "html",
        len: 1,
        digest: String::new(),
        same_as: String::new(),
    };
    let queue = Arc::new(Queue::new(vec![item("a.html")], 0));
    assert_eq!(queue.planned(), 1);
    assert!(queue.push(item("b.html")), "новый адрес принят");
    assert!(
        !queue.push(item("b.html")),
        "повтор по тому же пути отброшен"
    );
    assert_eq!(queue.planned(), 2, "знаменатель прогресса вырос");

    let taken = queue.pop().map(|i| i.path);
    assert_eq!(taken.as_deref(), Some("a.html"));
    assert_eq!(queue.pop().map(|i| i.path).as_deref(), Some("b.html"));

    // Пустая очередь закрывается: pop возвращает None, а не висит.
    queue.close();
    assert!(queue.pop().is_none());
}

/// Д-51: файл с тем же содержимым берётся ссылкой на канонический.
/// Проверяем содержимое, карту `same_as` и замену уже существующего файла.
#[test]
fn link_shared_creates_second_name_with_same_bytes() {
    let dir = std::env::temp_dir().join(format!(
        "sr-link-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::create_dir_all(dir.join("mirror"));
    let engine = Engine::new("example.com", &dir, 1, 0).unwrap();
    let canon = "css/main.css";
    let full = dir.join("mirror").join(canon);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(&full, b"body{color:#000}").unwrap();

    let item = |path: &str| Item {
        url: format!("https://example.com/{path}"),
        ts: "20260101000000".to_string(),
        orig: format!("https://example.com/{path}"),
        mime: "text/css".to_string(),
        path: path.to_string(),
        kind: "css",
        len: 16,
        digest: "TESTDIGEST".to_string(),
        same_as: String::new(),
    };
    let copy = item("css/main_copy.css");
    let size = engine
        .shared
        .link_shared(&copy, canon)
        .expect("ссылка поставлена");
    assert_eq!(size, 16, "размер взят у готового файла");
    let target = dir.join("mirror").join(&copy.path);
    assert_eq!(
        fs::read(&target).unwrap(),
        b"body{color:#000}",
        "содержимое совпадает с каноническим"
    );
    let mapped = engine
        .shared
        .shared_paths
        .lock()
        .unwrap()
        .get(&copy.path)
        .cloned();
    assert_eq!(mapped.as_deref(), Some(canon), "в инвентаре будет same_as");

    // Имя уже занято посторонним файлом: ссылка заменяет его.
    // Важно: писать в существующую жёсткую ссылку нельзя — изменится и
    // канонический файл, поэтому сначала снимаем имя, потом кладём свой файл.
    fs::remove_file(&target).unwrap();
    fs::write(&target, b"stale").unwrap();
    assert!(engine.shared.link_shared(&copy, canon).is_some());
    assert_eq!(fs::read(&target).unwrap(), b"body{color:#000}");
    assert_eq!(
        fs::read(&full).unwrap(),
        b"body{color:#000}",
        "канонический файл не испорчен"
    );

    // Канонический путь сам себе ссылкой не становится.
    assert!(engine.shared.link_shared(&copy, &copy.path).is_none());
    let _ = fs::remove_dir_all(&dir);
}

/// Д-50: тело пишется в файл потоком, а в памяти остаются только первые
/// `HEAD_BYTES` байт. Проверяется на настоящем HTTP-ответе от локального
/// слушателя: 10 000 байт тела больше головы, значит полное чтение в память
/// не выполнялось, а `.part` существует до проверок пригодности.
#[test]
fn save_to_streams_body_and_keeps_only_head() {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let body: Vec<u8> = (0..10_000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let payload = body.clone();
    let server = std::thread::spawn(move || {
        if let Ok((mut socket, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = socket.write_all(head.as_bytes());
            let _ = socket.write_all(&payload);
        }
    });
    let dir = std::env::temp_dir().join(format!(
        "sr-stream-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::create_dir_all(&dir);
    let engine = Engine::new("example.com", &dir, 1, 0).unwrap();
    let dest = dir.join("big.bin");
    // save_to живёт в Shared: именно он владеет агентами и счётчиками.
    let (head, body) = engine
        .shared
        .open(false, &format!("http://{addr}/big"))
        .unwrap();
    let saved = engine.shared.save_body(head, body, &dest).unwrap();
    server.join().unwrap();
    assert_eq!(saved.len, 10_000, "тело должно быть на диске целиком");
    assert_eq!(
        saved.head_bytes.len(),
        HEAD_BYTES,
        "в памяти держится только голова, а не всё тело"
    );
    assert!(saved.tmp.exists(), "до проверок файл лежит в .part");
    assert_eq!(fs::metadata(&saved.tmp).unwrap().len(), 10_000);
    let _ = fs::remove_dir_all(&dir);
}

/// 2.4: свёртка строки в карту сохраняет самый поздний снимок и не даёт
/// добору из полной истории перебить страницу, взятую из окна по дате.
#[test]
fn fold_row_keeps_newest_and_spares_window_pages() {
    let mut best: HashMap<String, (String, String, String, u64, String)> = HashMap::new();
    // Строки собираются тем же разбором, что и в работе: тест проверяет
    // реальный путь «тело → строка → карта», а не отдельную подделку.
    let fold = |best: &mut HashMap<String, (String, String, String, u64, String)>,
                ts: &str,
                url: &str,
                mime: &str,
                from_window: bool| {
        let body = format!("[[\"{ts}\",\"{url}\",\"{mime}\",\"200\",\"10\"]]");
        let rows = parse_rows(body.as_bytes());
        assert_eq!(rows.len(), 1);
        fold_row(best, "example.com", &rows[0], body.as_bytes(), from_window);
    };
    // Старый снимок, затем новый того же адреса.
    fold(
        &mut best,
        "20200101000000",
        "https://example.com/a",
        "text/html",
        true,
    );
    fold(
        &mut best,
        "20240101000000",
        "https://example.com/a",
        "text/html",
        true,
    );
    assert_eq!(best.len(), 1, "один адрес — одна запись");
    assert_eq!(best["https://example.com/a"].0, "20240101000000");
    // Более старый снимок не должен перебить уже найденный свежий.
    fold(
        &mut best,
        "20190101000000",
        "https://example.com/a",
        "text/html",
        true,
    );
    assert_eq!(best["https://example.com/a"].0, "20240101000000");
    // Добор из полной истории не трогает страницу, взятую из окна.
    fold(
        &mut best,
        "20250101000000",
        "https://example.com/a",
        "text/html",
        false,
    );
    assert_eq!(
        best["https://example.com/a"].0, "20240101000000",
        "страница из окна не заменяется добором"
    );
    // А ресурс — заменяется: для картинок окно не действует.
    fold(
        &mut best,
        "20200101000000",
        "https://example.com/i.png",
        "image/png",
        true,
    );
    fold(
        &mut best,
        "20250101000000",
        "https://example.com/i.png",
        "image/png",
        false,
    );
    assert_eq!(best["https://example.com/i.png"].0, "20250101000000");
    // Короткая строка игнорируется, а не паникует.
    let body = br#"[["short"]]"#;
    let short = parse_rows(body);
    fold_row(&mut best, "example.com", &short[0], body, true);
    assert_eq!(best.len(), 2);
}

/// Добор по ссылкам: ключ считается известным и как файл, и как каталог.
/// Буфер переиспользуется — в этом и смысл правки (без `format!` в цикле).
#[test]
fn known_key_matches_file_and_directory_index() {
    let mut known: HashSet<String> = HashSet::new();
    known.insert("index.html".to_string());
    known.insert("a/index.html".to_string());
    let mut probe = String::new();
    assert!(
        Engine::known_key(&known, "index.html", &mut probe),
        "файл в корне"
    );
    assert!(
        Engine::known_key(&known, "a", &mut probe),
        "каталог с index.html"
    );
    assert!(
        !Engine::known_key(&known, "b", &mut probe),
        "неизвестный ключ"
    );
    assert_eq!(probe, "b/index.html", "буфер содержит последний запрос");
}

/// ФТ-149: смена режима сопоставления меняет сам запрос к CDX.
/// Проверяется отдельно, потому что до правки запрос собирался один раз
/// до цикла повторов и переключение на prefix на повтор не влияло.
#[test]
fn match_type_changes_query() {
    let dir = std::env::temp_dir().join(format!(
        "sr-matchtype-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::create_dir_all(&dir);
    let engine = Engine::new("example.com", &dir, 1, 0).unwrap();
    assert!(
        engine.quick_query(None).contains("matchType=domain"),
        "по умолчанию режим domain"
    );
    engine.switch_match_type("тест");
    let after = engine.quick_query(None);
    assert!(
        after.contains("matchType=prefix"),
        "после 504 запрос должен идти в режиме prefix: {after}"
    );
    assert_eq!(engine.match_type_now(), MatchType::Prefix);
    let _ = fs::remove_dir_all(&dir);
}

/// ФТ-151: заголовочная строка инвентаря с водяным знаком не мешает чтению
/// адресов — `read_inventory` пропускает записи без поля `url`.
#[test]
fn inventory_header_is_skipped_by_reader() {
    let dir = std::env::temp_dir().join(format!(
        "sr-invhead-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("inventory.jsonl");
    let text = concat!(
        "{\"index\":{\"watermark\":1762900000,\"pages\":3,\"total\":1638,",
        "\"truncated\":true,\"failed\":false,\"skipped\":0}}\n",
        "{\"url\":\"https://example.com/\",\"ts\":\"20260101000000\",",
        "\"orig\":\"https://example.com/\",\"mime\":\"text/html\",",
        "\"path\":\"index.html\",\"type\":\"page\",\"len\":10}\n"
    );
    fs::write(&file, text).unwrap();
    let items = read_inventory(&file);
    assert_eq!(items.len(), 1, "заголовок не должен попадать в адреса");
    assert_eq!(items[0].url, "https://example.com/");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn inventory_reads_old_and_new_format() {
    let dir = std::env::temp_dir().join(format!("sr-inventory-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("inventory.jsonl");
    let text = concat!(
        r#"{"url":"https://example.com/a","path":"a/index.html","type":"html"}"#,
        "\n",
        r#"{"url":"https://example.com/b.png","ts":"20200101000000","orig":"http://example.com/b.png","mime":"image/png","path":"b.png","type":"img"}"#,
        "\n",
        "не json",
        "\n"
    );
    std::fs::write(&file, text).unwrap();
    let items = read_inventory(&file);
    assert_eq!(items.len(), 2, "две корректные строки, мусор отброшен");
    let first = items.iter().find(|i| i.url.ends_with("/a")).unwrap();
    assert_eq!(first.kind, "html");
    assert_eq!(first.path, "a/index.html");
    assert!(first.ts.is_empty(), "в прежнем формате метки снимка нет");
    let second = items.iter().find(|i| i.url.ends_with("/b.png")).unwrap();
    assert_eq!(second.ts, "20200101000000");
    assert_eq!(second.mime, "image/png");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_rows_handles_escapes() {
    let body = br#"[["2001","https://e.com/a\"b","text/html","200"]]"#;
    let rows = parse_rows(body);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].field(body, 1).unwrap(), "https://e.com/a\"b");
    // \u0410 — буква «А»: escape этого вида тоже разбирается.
    let uni = br#"[["2001","https://e.com/\u0410","text/html","200"]]"#;
    let rows = parse_rows(uni);
    assert_eq!(rows[0].field(uni, 1).unwrap(), "https://e.com/А");
    // Пара суррогатов собирается в один символ: эмодзи в адресе не рвётся.
    let pair = br#"[["2001","https://e.com/\uD83D\uDE00","text/html","200"]]"#;
    let rows = parse_rows(pair);
    assert_eq!(rows[0].field(pair, 1).unwrap(), "https://e.com/\u{1F600}");
}
