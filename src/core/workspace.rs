use super::*;

/// Called under output.lock, before changing the inventory or mirror.
pub(super) fn claim(engine: &Engine) -> Result<(), String> {
    let owner = engine.data_dir.join("project-host");
    let conflict = || {
        crate::tr::t(
            "Папка принадлежит другому сайту или домен не подтверждён. Выберите новую папку.",
            "Different or unknown site in the output folder. Choose a new folder.",
        )
        .to_owned()
    };
    match fs::read_to_string(long_path(&owner)) {
        Ok(value) if value.trim() == engine.host => return Ok(()),
        Ok(_) => return Err(conflict()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(explain_io_error(&err)),
    }
    // Older versions included the host in the build header. Never infer
    // ownership from a coincidentally matching local filename.
    let journal = engine.data_dir.join("build.jsonl");
    let inventory = engine.data_dir.join("inventory.jsonl");
    let exists = |p: &Path| long_path(p).try_exists().map_err(|e| explain_io_error(&e));
    if exists(&journal)? {
        let file = fs::File::open(long_path(&journal)).map_err(|e| explain_io_error(&e))?;
        let mut header = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(file), &mut header)
            .map_err(|e| explain_io_error(&e))?;
        if !header.starts_with("#journal ")
            || header.split_whitespace().nth(3) != Some(engine.host.as_str())
        {
            return Err(conflict());
        }
    } else if exists(&inventory)? || exists(&engine.site_dir)? || exists(&engine.mirror)? {
        return Err(conflict());
    }
    if exists(&inventory)? {
        let items = read_inventory(&inventory);
        if items.iter().any(|i| {
            let host = paths::parse(&i.url).host;
            host != engine.host
                && !host.ends_with(&format!(".{}", engine.host))
                && !engine.is_included_url(&i.url)
        }) {
            return Err(conflict());
        }
    }
    let tmp = owner.with_extension("part");
    fs::write(long_path(&tmp), &engine.host)
        .and_then(|_| fs::rename(long_path(&tmp), long_path(&owner)))
        .map_err(|e| explain_io_error(&e))
}
