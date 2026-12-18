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
    assert!(result.is_err_and(|e| e == "cancelled") && n == 50);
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
    assert!(engine.run().is_err_and(|e| e.contains("inventory.jsonl")));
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
