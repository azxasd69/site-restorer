use super::*;

fn audit_cdx(engine: &mut Engine) -> std::thread::JoinHandle<()> {
    review_archive(
        engine,
        vec![
            ("200 OK", "", r#"[["numpages"],["1"]]"#),
            (
                "200 OK",
                "",
                r#"[["timestamp","original","mimetype","statuscode","length","digest"],["20260101000000","https://example.org/","text/html","200","123","B"]]"#,
            ),
        ],
    )
}

#[test]
fn rejects_other_domain_before_inventory() {
    let root = workdir("owner");
    put(&root, "index.html", b"<html>OLD</html>");
    let first = build(&root);
    let mut second = Engine::new("example.org", &root, 1, 0).unwrap();
    assert!(second.run().is_err());
    assert_eq!(second.shared.archive_requests(), 0);
    assert_eq!(read(&root, "index.html"), "<html>OLD</html>");
    assert!(!first.data_dir.join("inventory.jsonl").exists());
    workspace::claim(&first).unwrap();
    assert!(workspace::claim(&second).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn build_does_not_ignore_failed_files() {
    let root = workdir("failed-write");
    put(&root, "index.html", b"<html>ok</html>");
    let first = build(&root);
    let journal = fs::read(first.journal_path()).unwrap();
    fs::remove_file(root.join("site/index.html")).unwrap();
    fs::create_dir(root.join("site/index.html")).unwrap();
    assert!(first.build().is_err());
    assert_eq!(fs::read(first.journal_path()).unwrap(), journal);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn publishes_site_report_and_journal_together() {
    let root = workdir("publish");
    put(&root, "index.html", b"<html>one</html>");
    let first = Engine::new("example.org", &root, 1, 0).unwrap();
    first.build().unwrap();
    for body in ["<html>two</html>", "<html>three</html>"] {
        put(&root, "index.html", body.as_bytes());
        let mut engine = Engine::new("example.org", &root, 1, 0).unwrap();
        let server = audit_cdx(&mut engine);
        let outcome = engine.run().unwrap();
        server.join().unwrap();
        assert_eq!(read(&root, "index.html"), body);
        assert!(outcome.report.is_file());
        assert_eq!(
            outcome.build,
            BuildSummary {
                planned: 1,
                written: 1,
                reused: 0
            }
        );
        assert!(outcome.summary(true).contains("Report"));
        assert!(outcome.summary(false).contains("Отчёт"));
        assert_eq!(
            outcome.site.canonicalize().unwrap(),
            root.join("site").canonicalize().unwrap()
        );
        assert_eq!(engine.load_journal().len(), 1);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cancel_during_run_keeps_all_published_files() {
    let root = workdir("audit-midcancel");
    put(&root, "index.html", b"<html>OLD</html>");
    for n in 0..49 {
        put(&root, &format!("page{n}.html"), b"<html>page</html>");
    }
    let first = Engine::new("example.org", &root, 1, 0).unwrap();
    first.build().unwrap();
    assert_eq!(fs::read_dir(root.join("site")).unwrap().count(), 50);
    workspace::claim(&first).unwrap();
    fs::remove_file(first.journal_path()).unwrap();
    let mut second = Engine::new("example.org", &root, 1, 0).unwrap();
    let server = audit_cdx(&mut second);
    second.set_build_threads(1);
    let cancel = second.cancel_token();
    second.set_progress_handler(move |p| {
        if p.stage == "build" {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    let result = second.run();
    server.join().unwrap();
    let n = fs::read_dir(root.join("site")).unwrap().count();
    assert!(result.is_err_and(|e| e == RunError::Cancelled) && n == 50);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn inventory_failure_aborts_run() {
    let root = workdir("inventory-failure");
    put(&root, "index.html", b"<html>saved</html>");
    let mut engine = Engine::new("example.org", &root, 1, 0).unwrap();
    engine.build().unwrap();
    fs::create_dir_all(root.join("data/inventory.jsonl")).unwrap();
    let server = audit_cdx(&mut engine);
    assert!(engine.run().is_err_and(
        |e| matches!(e,RunError::Inventory(ref message) if message.contains("inventory.jsonl"))
    ));
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn interrupted_publication_restores_previous_copy() {
    let root = workdir("rollback");
    put(&root, "index.html", b"<html>good</html>");
    let engine = build(&root);
    let publication = publication::Publication::new(&engine);
    publication.prepare(&engine).unwrap();
    let dir = engine.data_dir.join("publication-v1");
    fs::write(publication.next(1), "new journal").unwrap();
    fs::write(publication.next(2), "report").unwrap();
    fs::write(publication.next(0).join("index.html"), "new").unwrap();
    fs::write(dir.join("pending"), "").unwrap();
    fs::rename(&engine.site_dir, dir.join("old-0")).unwrap();
    fs::rename(publication.next(0), &engine.site_dir).unwrap();
    fs::rename(engine.journal_path(), dir.join("old-1")).unwrap();
    publication.recover().unwrap();
    publication.recover().unwrap();
    assert_eq!(read(&root, "index.html"), "<html>good</html>");
    assert_eq!(engine.load_journal().len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn regression_text_limit() {
    let root = workdir("audit-limit");
    put(
        &root,
        "index.html",
        br#"<html><a href="/news.html">news</a></html>"#,
    );
    put(&root, "news.html", b"<html>news</html>");
    let mut first = Engine::new("example.com", &root, 1, 0).unwrap();
    first.set_text_limit(10);
    first.build().unwrap();
    let second = build(&root);
    let stale = read(&root, "index.html");
    fs::remove_file(second.journal_path()).unwrap();
    build(&root);
    let clean = read(&root, "index.html");
    assert_eq!(stale, clean);
    assert!(clean.contains("href=\"news.html\""));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn regression_minifier() {
    let root = workdir("audit-min");
    put(
        &root,
        "index.html",
        br#"<html><link href="/bld/min/?f=css/a.css,css/b.css"></html>"#,
    );
    put(&root, "css/a.css", b"a{color:red}");
    put(&root, "css/b.css", b"b{}");
    build(&root);
    let path = fs::read_dir(root.join("site/_min"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    put(&root, "css/a.css", b"a{color:tan}");
    build(&root);
    let cached = fs::read_to_string(&path).unwrap();
    assert!(cached.contains("tan"));
    assert!(read(&root, "css/a.css").contains("tan"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn regression_anchor() {
    let root = workdir("audit-anchor");
    put(
        &root,
        "index.html",
        br##"<html><a href="missing.html#part">missing</a></html>"##,
    );
    let engine = build(&root);
    let stats = engine.verify();
    assert_eq!((stats.refs, stats.broken), (1, 1));
    assert_eq!(engine.broken_keys(), vec!["missing.html"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn restores_truncated_or_modified_outputs() {
    let root = workdir("truncated");
    put(&root, "index.html", b"<html>good</html>");
    build(&root);
    for corrupt in ["", "<html>evil</html>"] {
        fs::write(root.join("site/index.html"), corrupt).unwrap();
        build(&root);
        assert_eq!(read(&root, "index.html"), "<html>good</html>");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_rescue_address_survives_journal_and_rewrite() {
    let root = workdir("identity");
    put(
        &root,
        "index.html",
        br##"<html><img src="Images/Logo.PNG?v=2#p"><a href="#section">jump</a></html>"##,
    );
    build(&root);
    let mut engine = build(&root);
    assert_eq!(engine.verify().refs, 1);
    let keys = engine.broken_keys();
    assert_eq!(keys, vec!["Images/Logo.PNG?v=2"]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    Arc::get_mut(&mut engine.shared).unwrap().agent_archive =
        format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0; 4096];
        let n = socket.read(&mut buf).unwrap();
        let line = String::from_utf8_lossy(&buf[..n])
            .lines()
            .next()
            .unwrap()
            .to_string();
        let body = "x".repeat(512);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: 512\r\nConnection: close\r\n\r\n{body}"
        )
        .unwrap();
        line
    });
    let count = engine.rescue(&keys);
    let line = server.join().unwrap();
    assert!(line.contains("Images/Logo.PNG?v=2 "), "{line}");
    assert_eq!(count, 1);
    engine.build().unwrap();
    assert_eq!(engine.verify().broken, 0);
    let html = read(&root, "index.html");
    assert!(
        html.contains("Logo__q_") && html.contains(".PNG#p"),
        "{html}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_host_reuses_verified_output_and_reports_counts() {
    let root = workdir("reuse-summary");
    put(&root, "index.html", b"<html>same</html>");
    let mut engine = Engine::new("example.org", &root, 1, 0).unwrap();
    engine.build().unwrap();
    let server = audit_cdx(&mut engine);
    let result = engine.run().unwrap();
    server.join().unwrap();
    assert_eq!(
        result.build,
        BuildSummary {
            planned: 1,
            written: 0,
            reused: 1
        }
    );
    assert_eq!(result.site_files, 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn typed_stage_errors_preserve_cancellation() {
    assert_eq!(
        Err::<(), _>("cancelled".into()).stage(RunError::Inventory),
        Err(RunError::Cancelled)
    );
    assert_eq!(
        Err::<(), _>("disk".into()).stage(RunError::Build),
        Err(RunError::Build("disk".into()))
    );
}

#[test]
#[ignore = "локальная нагрузочная проверка без сети"]
fn bench_local_pipeline() {
    let count = std::env::var("SR_BENCH_FILES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1000);
    assert!((1..=100_000).contains(&count));
    let root = workdir("bench-local");
    for i in 0..count {
        let rel = format!("p{}/{}.html", i / 1000, i);
        put(
            &root,
            &rel,
            format!(r#"<html><a href="/{rel}">page {i}</a></html>"#).as_bytes(),
        );
    }
    let start = Instant::now();
    let engine = build(&root);
    let cold = start.elapsed();
    let start = Instant::now();
    let stats = engine.verify();
    let verify = start.elapsed();
    assert_eq!((stats.pages, stats.refs, stats.broken), (count, count, 0));
    drop(engine);
    let mut engine = Engine::new("example.com", &root, 1, 0).unwrap();
    let publication = publication::Publication::new(&engine);
    let start = Instant::now();
    publication.prepare(&engine).unwrap();
    let prepare = start.elapsed();
    engine.site_dir = publication.next(0);
    let start = Instant::now();
    let summary = engine.build().unwrap();
    let warm = start.elapsed();
    assert_eq!(summary.reused, count);
    assert_eq!(engine.verify().broken, 0);
    println!(
        "files={count} cold_ms={} verify_ms={} prepare_ms={} warm_ms={} reused={}",
        cold.as_millis(),
        verify.as_millis(),
        prepare.as_millis(),
        warm.as_millis(),
        summary.reused
    );
    fs::remove_dir_all(root).unwrap();
}
