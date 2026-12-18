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

/// Временный файл прошлого прогона: `.part` или `.jsonl.part`.
pub(super) fn is_temp_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".part") || n.ends_with(".jsonl.part"))
}

/// Удаляет все `.part` / `.jsonl.part` файлы в каталоге рекурсивно с `long_path`.
pub(super) fn clean_temp_dir(root: &Path) -> usize {
    let mut removed = 0usize;
    let mut stack = vec![root.to_path_buf()];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(long_path(&dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                if seen.insert(path.clone()) {
                    stack.push(path);
                }
            } else if kind.is_file()
                && is_temp_file(&path)
                && fs::remove_file(long_path(&path)).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// Удерживать единственного писателя, пока обновляются зеркало и журнал.
pub(super) fn lock_output(out: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let path = out.join("data");
    fs::create_dir_all(long_path(&path))?;
    let file = options.open(long_path(&path.join("output.lock")))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: дескриптор остаётся открытым, пока существует File.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(file)
}

pub(super) fn tmp_path(full: &Path) -> PathBuf {
    let mut name = full
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    name.push_str(".part");
    full.with_file_name(name)
}

/// Каталог вывода в абсолютном виде: относительный путь нельзя склеивать
/// с префиксом длинного пути, иначе файловые операции Windows его не находят.
///
/// Здесь же убираются `.` и `..`: префикс `\\?\` отключает их разбор на стороне
/// системы (Д-105), поэтому `--out ..\site` иначе превратился бы в нерабочий путь.
pub(super) fn absolute_dir(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for part in joined.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                // Выше корня не поднимаемся, и сам корень не снимаем: без него
                // `C:\..\x` стал бы `C:x` — путём относительно текущего каталога
                // диска, и копия уехала бы в чужое место (найдено на код-ревью).
                let at_root = matches!(
                    parts.last(),
                    Some(last) if last.to_string_lossy().ends_with(':')
                        || last.to_string_lossy() == "\\"
                );
                if parts.len() > 2 && !at_root {
                    parts.pop();
                }
            }
            other => parts.push(other.as_os_str().to_os_string()),
        }
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    let out = if out.as_os_str().is_empty() {
        joined
    } else {
        out
    };
    canonical_dir(&out)
}

/// Полная форма каталога: раскрытые короткие имена 8.3 и уже добавленный префикс
/// длинного пути (`canonicalize` на Windows возвращает `\\?\C:\...`).
///
/// Зачем: префикс `\\?\` отключает на стороне системы и разбор `.`/`..`, и
/// подстановку коротких имён, поэтому `C:\Users\7636~1\Temp` с префиксом
/// становится недоступным путём. Если каталога ещё нет, приводится ближайший
/// существующий предок, а остаток имени дописывается как есть.
pub(super) fn canonical_dir(path: &Path) -> PathBuf {
    if let Ok(full) = fs::canonicalize(path) {
        return full;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        let Some(parent) = cur.parent().map(Path::to_path_buf) else {
            return path.to_path_buf();
        };
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        cur = parent;
        if let Ok(base) = fs::canonicalize(&cur) {
            let mut out = base;
            for name in missing.iter().rev() {
                out.push(name);
            }
            return out;
        }
        if cur.parent().is_none() {
            return path.to_path_buf();
        }
    }
}

/// Предел длины полного пути для текущей платформы (Д-106).
///
/// Windows: манифест объявляет `longPathAware`, поэтому предел — 32 767 знаков,
/// берём с запасом 32 000. Linux: `PATH_MAX` = 4096 байт, оставляем 4000 на служебные
/// имена внутри копии.
pub(super) fn path_budget() -> usize {
    if cfg!(windows) { 32_000 } else { 4_000 }
}

/// Текст ошибки записи с понятной причиной (ФТ-45, Д-106).
///
/// Коды «имя или расширение слишком длинны» (Windows 206, Linux 36) раньше
/// доходили до пользователя системной строкой без подсказки.
pub(super) fn explain_io_error(err: &std::io::Error) -> String {
    // 206 — `ERROR_FILENAME_EXCED_RANGE` (Windows), 36 — `ENAMETOOLONG` в Linux.
    // На macOS код 36 означает совсем другое, поэтому Linux проверяется явно.
    let too_long = match err.raw_os_error() {
        Some(206) => cfg!(windows),
        Some(36) => cfg!(target_os = "linux"),
        _ => false,
    };
    if too_long {
        return crate::tr::pick(
            format!("путь слишком длинный для этой системы ({err}); сократите папку вывода"),
            format!("the path is too long for this system ({err}); shorten the output folder"),
        );
    }
    err.to_string()
}

/// Удаляет дерево каталогов, обходя его сам: `remove_dir_all` останавливается
/// на длинных путях и оставляет часть файлов — в копии появлялся мусор прошлой сборки.
pub(super) fn remove_tree(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    let mut dirs: Vec<PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(long_path(&dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                _ => {
                    let _ = fs::remove_file(long_path(&path));
                }
            }
        }
        dirs.push(dir);
    }
    for dir in dirs.into_iter().rev() {
        let _ = fs::remove_dir(long_path(&dir));
    }
}

/// Убирает из пути «.» и «..»: файловая система их разворачивает, а строковый ключ — нет.
pub(super) fn norm_key(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Обход дерева: список файлов и число каталогов, которые прочитать не удалось.
///
/// Тип записи берётся из самого каталога (`DirEntry::file_type`), без отдельного
/// `stat` на каждый файл — на Windows это снимает два системных вызова с каждой
/// записи и ускоряет обход на порядок.
///
/// Три правила, каждое из доработок 3.6.3:
/// * каталог читается через префикс длинного пути (Д-105) — иначе на системе без
///   опции длинных путей поддеревья молча выпадали;
/// * каталог-ссылка (junction) не обходится (Д-103) — иначе можно зациклиться и
///   выйти за пределы копии;
/// * число непрочитанных каталогов возвращается наружу (Д-107): раньше ошибка
///   терялась в `continue`, и числа отчёта занижались без следа.
pub(super) fn walk_files_detailed(root: &Path) -> (Vec<PathBuf>, Vec<(PathBuf, String)>) {
    let mut out = Vec::new();
    let mut unreadable = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(long_path(&dir)) {
            Ok(entries) => entries,
            Err(err) => {
                unreadable.push((dir, err.to_string()));
                continue;
            }
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if seen.insert(path.clone()) {
                    stack.push(path);
                }
            } else if kind.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    (out, unreadable)
}

#[cfg(test)]
pub(super) fn walk_files(root: &Path) -> (Vec<PathBuf>, usize) {
    let (files, bad) = walk_files_detailed(root);
    (files, bad.len())
}
