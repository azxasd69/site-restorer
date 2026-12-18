use super::*;

impl Engine {
    /// Адрес для добора хранится с исходным регистром и параметрами.
    /// Локальный ключ вычисляется отдельно, когда проверяется наличие файла.
    pub(super) fn ref_key(&self, raw: &str, src_dir: &str) -> Option<String> {
        let raw = raw.trim().split('#').next()?;
        if raw.is_empty()
            || raw
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "(){},;'\"*`".contains(c))
        {
            return None;
        }
        let absolute;
        let raw =
            if raw.starts_with("//") || raw.starts_with("https://") || raw.starts_with("http://") {
                let parts = paths::parse(raw);
                if parts.host.trim_start_matches("www.") != self.host || parts.port.is_some() {
                    return None;
                }
                absolute = format!(
                    "/{}{}",
                    parts.path.trim_start_matches('/'),
                    raw.find('?').map_or("", |i| &raw[i..])
                );
                &absolute
            } else {
                raw
            };
        let (path, query) = raw.split_at(raw.find('?').unwrap_or(raw.len()));
        if path.is_empty() || path.contains([':', '\\']) {
            return None;
        }
        let mut parts: Vec<&str> = if path.starts_with('/') {
            Vec::new()
        } else {
            src_dir.split('/').filter(|s| !s.is_empty()).collect()
        };
        for segment in path.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                _ => {
                    let decoded = crate::sanitize::pct_decode(segment);
                    if matches!(decoded.as_ref(), "." | "..") || decoded.contains(['/', '\\', ':'])
                    {
                        return None;
                    }
                    parts.push(segment);
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        let mut key = parts.join("/");
        if path.ends_with('/') {
            key.push('/');
        }
        key.push_str(query);
        Some(key)
    }

    pub(super) fn local_key(key: &str) -> String {
        let path = key.split('?').next().unwrap_or(key).trim_end_matches('/');
        crate::sanitize::pct_decode(path).to_lowercase()
    }

    #[allow(dead_code)]
    pub(super) fn rewrite_ref(
        &self,
        value: &str,
        src_dir: &str,
        index: &Index,
        site_rx: &Regex,
    ) -> String {
        self.rewrite_ref_inner(value, src_dir, index, site_rx, None, true)
    }

    pub(super) fn is_included_url(&self, raw: &str) -> bool {
        if self.include_hosts.is_empty() {
            return false;
        }
        let parts = paths::parse(raw);
        let h = parts.host.trim_start_matches("www.");
        self.include_hosts
            .iter()
            .any(|inc| inc == &parts.host || inc == h)
    }

    /// Попробовать восстановить ссылку через минификатор `/min/?f=a.css,b.css` (Д-143, П-9).
    pub(super) fn resolve_minifier(
        &self,
        url: &str,
        index: &Index,
        cache: Option<&Mutex<HashMap<String, Option<String>>>>,
    ) -> Option<String> {
        let items = minifier_param_paths(url);
        if items.is_empty() {
            return None;
        }
        if items.len() == 1 {
            return index.resolve(&items[0]);
        }
        let cache = cache?;
        let mut cache = cache.lock().unwrap();
        if let Some(hit) = cache.get(url) {
            return hit.clone();
        }
        let ext = items
            .iter()
            .find_map(|p| {
                let low = p.to_ascii_lowercase();
                if low.ends_with(".css") {
                    Some("css")
                } else if low.ends_with(".js") {
                    Some("js")
                } else {
                    None
                }
            })
            .unwrap_or("css");
        let mut combined = Vec::new();
        let mut found_any = 0usize;
        for item in &items {
            if let Some(target) = index.resolve(item)
                && let Ok(bytes) = fs::read(long_path(&self.mirror.join(&target)))
            {
                let mut part = bytes;
                if part.starts_with(&[0x1F, 0x8B])
                    && let Some(plain) = gunzip_bytes_limited(&part, 16 * 1024 * 1024)
                {
                    part = plain;
                }
                combined.extend_from_slice(&part);
                combined.push(b'\n');
                found_any += 1;
            }
        }
        let res = if found_any > 0 {
            let bundle_rel = format!("_min/{}.{ext}", paths::fnv_hex(url));
            let bundle_dst = self
                .site_dir
                .join(bundle_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Some(parent) = bundle_dst.parent() {
                let _ = fs::create_dir_all(long_path(parent));
            }
            match fs::write(long_path(&bundle_dst), &combined) {
                Ok(()) => {
                    self.minifier_built.fetch_add(1, Ordering::Relaxed);
                    Some(bundle_rel)
                }
                Err(e) => {
                    self.log_write_error(&bundle_rel, &e);
                    None
                }
            }
        } else {
            None
        };
        cache.insert(url.to_string(), res.clone());
        res
    }

    pub(super) fn rewrite_ref_inner(
        &self,
        value: &str,
        src_dir: &str,
        index: &Index,
        site_rx: &Regex,
        minifier_cache: Option<&Mutex<HashMap<String, Option<String>>>>,
        promote_root_miss: bool,
    ) -> String {
        let raw = value.trim();
        if raw.is_empty()
            || raw.starts_with('#')
            || raw.starts_with("mailto:")
            || raw.starts_with("tel:")
            || raw.starts_with("javascript:")
            || raw.starts_with("data:")
        {
            return value.to_string();
        }
        let from_root = raw.starts_with('/') && !raw.starts_with("//");
        let absolute = if from_root {
            Some(paths::normalize_url(
                &format!("https://{}{raw}", self.host),
                &self.host,
            ))
        } else if site_rx.is_match(raw) || self.is_included_url(raw) {
            Some(paths::normalize_url(raw, &self.host))
        } else {
            None
        };
        let Some(url) = absolute else {
            if (index.has_variants || raw.contains('?'))
                && !raw.starts_with('/')
                && !raw.contains(':')
            {
                let anchor = raw.split_once('#').map_or("", |(_, tail)| tail);
                let Some(key) = self.ref_key(raw, src_dir) else {
                    return value.to_string();
                };
                let rel = paths::url_to_local_path(&format!("https://local/{key}"));
                if let Some(target) = index.variant(&rel).or_else(|| {
                    if key.contains('?') {
                        index.paths.get(&rel.to_lowercase()).cloned()
                    } else {
                        None
                    }
                }) {
                    let mut out = rel_from(src_dir, &target);
                    if !anchor.is_empty() {
                        out.push('#');
                        out.push_str(anchor);
                    }
                    return out;
                }
            }
            return value.to_string();
        };
        // Якорь — часть ссылки: без него переход ведёт на начало страницы
        // (оглавления и сноски в копии переставали работать).
        let anchor = raw.split_once('#').map(|(_, tail)| tail).unwrap_or("");
        let rel = paths::url_to_local_path_in(&url, &self.host);
        let resolved = index
            .resolve(&rel)
            .or_else(|| self.resolve_minifier(&url, index, minifier_cache));
        match resolved {
            Some(target) => {
                let mut out = rel_from(src_dir, &target);
                if !anchor.is_empty() {
                    out.push('#');
                    out.push_str(anchor);
                }
                out
            }
            None => {
                // Цель не найдена в копии: адрес остаётся в интернет-форме и
                // учитывается (ФТ-147, П-3 / Д-139). Для корневого `/...` вместо
                // тупикового пути от корня диска возвращаем `https://<host><path>`.
                self.shared.counters.left.fetch_add(1, Ordering::Relaxed);
                if from_root && promote_root_miss {
                    if anchor.is_empty() {
                        url
                    } else {
                        format!("{url}#{anchor}")
                    }
                } else {
                    value.to_string()
                }
            }
        }
    }
}

// ---------------------------------------------------------------- index
/// Индекс файлов копии: точные пути и эвристики для кэша CMS.
pub(super) struct Index {
    has_variants: bool,
    paths: HashMap<String, String>,
    by_name: HashMap<String, String>,
    by_kind: HashMap<(String, String), String>,
    /// Миниатюры Bitrix: (папка iblock, имя файла) -> путь в копии.
    resized: HashMap<(String, String), String>,
    /// Скомпилированы один раз: resolve() вызывается на каждую ссылку.
    cache_rx: Regex,
    resize_rx: Regex,
    /// Результаты разрешения: ключ в нижнем регистре -> найденный путь.
    /// На типичной странице половина ссылок повторяется (меню, шапка, подвал).
    resolved: Mutex<HashMap<String, Option<String>>>,
}

impl Index {
    pub(super) fn of(files: &[PathBuf], root: &Path) -> Self {
        let cache_rx =
            Regex::new(r"(?i)^bitrix/cache/(css|js)/s1/[^/]+/[^/]+/([a-z_]+)_[0-9a-f]+_v1")
                .unwrap();
        let resize_rx =
            Regex::new(r"(?i)^upload/resize_cache/iblock/([0-9a-z]+)/[^/]+/(.+)$").unwrap();
        let mut index = Self {
            has_variants: false,
            paths: HashMap::with_capacity(files.len()),
            by_name: HashMap::with_capacity(files.len()),
            by_kind: HashMap::new(),
            resized: HashMap::new(),
            cache_rx: cache_rx.clone(),
            resize_rx,
            resolved: Mutex::new(HashMap::new()),
        };
        for path in files {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            index.has_variants |= rel
                .rsplit('/')
                .next()
                .is_some_and(|s| s.starts_with("__sr_case_"));
            index.paths.insert(rel.to_lowercase(), rel.clone());
            let base = rel.rsplit('/').next().unwrap_or(&rel).to_lowercase();
            index.by_name.entry(base).or_insert_with(|| rel.clone());
            if let Some(caps) = cache_rx.captures(&rel) {
                index.by_kind.insert(
                    (caps[1].to_lowercase(), caps[2].to_lowercase()),
                    rel.clone(),
                );
            }
            let lower_rel = rel.to_lowercase();
            if let Some(caps) = index.resize_rx.captures(&lower_rel) {
                let name = lower_rel.rsplit('/').next().unwrap_or("").to_string();
                index
                    .resized
                    .entry((caps[1].to_lowercase(), name))
                    .or_insert_with(|| rel.clone());
            }
        }
        index
    }

    fn variant(&self, rel: &str) -> Option<String> {
        self.paths
            .get(&paths::case_variant(rel).to_lowercase())
            .cloned()
    }

    pub(super) fn resolve(&self, rel: &str) -> Option<String> {
        let trimmed = rel.trim_start_matches('/');
        if self.has_variants
            && let Some(path) = self.variant(trimmed)
        {
            return Some(path);
        }
        // Точное совпадение — без аллокации на нижний регистр.
        if let Some(found) = self.paths.get(trimmed) {
            return Some(found.clone());
        }
        let key = trimmed.to_lowercase();
        if let Some(hit) = self.resolved.lock().unwrap().get(&key) {
            return hit.clone();
        }
        let found = self.resolve_slow(&key);
        self.resolved.lock().unwrap().insert(key, found.clone());
        found
    }

    /// Разрешение с эвристиками — вызывается только при промахе кеша.
    fn resolve_slow(&self, key: &str) -> Option<String> {
        if let Some(found) = self.paths.get(key) {
            return Some(found.clone());
        }
        if let Some(caps) = self.cache_rx.captures(key) {
            let slot = (caps[1].to_lowercase(), caps[2].to_lowercase());
            if let Some(found) = self.by_kind.get(&slot) {
                return Some(found.clone());
            }
        }
        if let Some(caps) = self.resize_rx.captures(key) {
            let orig = format!("upload/iblock/{}/{}", &caps[1], &caps[2]).to_lowercase();
            if let Some(found) = self.paths.get(&orig) {
                return Some(found.clone());
            }
        }
        // Обратная эвристика: страница ссылается на оригинал, а в архиве сохранена
        // только уменьшенная копия (типичная ситуация у Bitrix-каталогов).
        if let Some(rest) = key.strip_prefix("upload/iblock/")
            && let Some((folder, name)) = rest.split_once('/')
            && let Some(found) = self.resized.get(&(folder.to_string(), name.to_string()))
        {
            return Some(found.clone());
        }
        let base = key.rsplit('/').next().unwrap_or(key).to_string();
        if let Some(found) = self.by_name.get(&base) {
            let depth_src = key.matches('/').count();
            if found.matches('/').count() == depth_src {
                return Some(found.clone());
            }
        }
        None
    }
}

/// Извлечь пути файлов из query-параметра минификатора `?f=a.css,b.css` (П-9, Д-143).
pub(super) fn minifier_param_paths(raw: &str) -> Vec<String> {
    let Some((_, query)) = raw.split_once('?') else {
        return Vec::new();
    };
    let query = query.split('#').next().unwrap_or(query);
    let mut out = Vec::new();
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == "f" || k == "files" {
            let dec = crate::sanitize::pct_decode(v);
            for part in dec.split(',') {
                let clean = part.trim().trim_start_matches('/');
                if !clean.is_empty() && !clean.contains("..") {
                    out.push(clean.to_string());
                }
            }
        }
    }
    out
}

/// Разобрать кандидатов srcset, сохранив запятые внутри URL и дескрипторов.
pub(super) fn srcset_candidates(mut rest: &str) -> impl Iterator<Item = (&str, &str)> {
    let space = |ch| matches!(ch, ' ' | '\t' | '\r' | '\n' | '\x0c');
    std::iter::from_fn(move || {
        rest = rest.trim_start_matches(|ch| ch == ',' || space(ch));
        if rest.is_empty() {
            return None;
        }
        let end_url = rest.find(space).unwrap_or(rest.len());
        let (token, tail) = rest.split_at(end_url);
        let url = token.trim_end_matches(',');
        if url.len() != token.len() {
            rest = tail;
            return Some((url, ""));
        }
        let mut depth = 0usize;
        let mut end = tail.len();
        for (index, ch) in tail.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    end = index;
                    break;
                }
                _ => {}
            }
        }
        let (description, tail) = tail.split_at(end);
        rest = tail;
        Some((url, description.trim_matches(space)))
    })
}

pub(super) fn rel_from(src_dir: &str, target: &str) -> String {
    let src: Vec<&str> = src_dir.split('/').filter(|s| !s.is_empty()).collect();
    let dst: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
    let mut common = 0;
    while common < src.len() && common < dst.len() && src[common] == dst[common] {
        common += 1;
    }
    let mut parts: Vec<String> = (common..src.len()).map(|_| "..".to_string()).collect();
    parts.extend(dst[common..].iter().map(|s| s.to_string()));
    let joined = parts.join("/");
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}
