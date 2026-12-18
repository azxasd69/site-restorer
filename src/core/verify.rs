use super::*;

impl Engine {
    fn known_files(&self) -> HashSet<String> {
        let files = self.site_list();
        let root = norm_key(&self.site_dir.to_string_lossy().replace('\\', "/")).to_lowercase();
        files
            .iter()
            .map(|p| {
                let full = norm_key(&p.to_string_lossy().replace('\\', "/")).to_lowercase();
                full.strip_prefix(&root)
                    .map(|rest| rest.trim_start_matches('/').to_string())
                    .unwrap_or(full)
            })
            .collect()
    }
    // ------------------------------------------------------------ verify
    /// Проверяет ссылки по множеству путей копии и целям, собранным при переписывании.
    /// Ни `stat` на каждую ссылку, ни повторного чтения страниц здесь нет.
    pub(super) fn verify(&self) -> Stats {
        let known = self.known_files();
        // Ссылка «parts/b» ведёт на файл «parts/b/index.html»: каталоги собираем
        // заранее одним множеством, иначе на каждую из миллионов ссылок пришлось бы
        // строить строку с «/index.html».
        let dirs: HashSet<&str> = known
            .iter()
            .filter_map(|key| key.strip_suffix("/index.html"))
            .collect();
        // Цели не копируем: на большой копии это десятки мегабайт строк.
        let targets = self.ref_targets.lock().unwrap();
        let refs = AtomicUsize::new(0);
        let broken = AtomicUsize::new(0);
        self.in_pool(|| {
            targets.par_iter().for_each(|keys| {
                for key in keys.iter() {
                    refs.fetch_add(1, Ordering::Relaxed);
                    let local = Self::local_key(key);
                    if !known.contains(&local) && !dirs.contains(local.as_str()) {
                        broken.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        });
        Stats {
            pages: self.pages.load(Ordering::Relaxed),
            refs: refs.load(Ordering::Relaxed),
            broken: broken.load(Ordering::Relaxed),
            foreign: self.foreign_total + self.foreign_built.load(Ordering::Relaxed),
        }
    }

    /// Ключи целей ссылок, которых нет в копии (для добора по ссылкам).
    pub(super) fn broken_keys(&self) -> Vec<String> {
        let known = self.known_files();
        let targets = self.ref_targets.lock().unwrap();
        let mut out: Vec<String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        // Буфер один на весь обход: раньше `format!` стоял внутри двойного цикла
        // и создавал строку на каждую ссылку каждой страницы.
        let mut probe = String::with_capacity(64);
        for keys in targets.iter() {
            for key in keys.iter() {
                if Self::known_key(&known, &Self::local_key(key), &mut probe) {
                    continue;
                }
                // Ключи с хэшем запроса и чужие хосты не восстанавливаются по адресу.
                if key.contains("__q_")
                    || key.contains('/') && key.split('/').next() == Some(&self.host)
                {
                    continue;
                }
                if seen.insert(key.as_str()) {
                    out.push(key.clone());
                }
            }
        }
        // П-5: сначала стили/скрипты/шрифты (`code`), затем картинки (`img`),
        // затем прочие ресурсы (`other`), и только потом страницы (`html`).
        out.sort_by_key(|k| {
            let rank = match paths::file_type(&format!("https://{}/{}", self.host, k)) {
                "code" => 0u8,
                "img" => 1,
                "other" => 2,
                _ => 3,
            };
            (rank, k.clone())
        });
        out
    }

    /// Есть ли ключ в наборе файлов копии — как есть или как каталог с `index.html`.
    ///
    /// `probe` — переиспользуемый буфер: проверка идёт во внутреннем цикле по всем
    /// ссылкам всех страниц, и строка на каждый вызов там недопустима.
    pub(super) fn known_key(known: &HashSet<String>, key: &str, probe: &mut String) -> bool {
        if known.contains(key) {
            return true;
        }
        probe.clear();
        probe.push_str(key);
        probe.push_str("/index.html");
        known.contains(probe.as_str())
    }

    /// Добор по ссылкам (ФТ-128, Д-136): отсутствующие цели догружаются снимком по их адресу.
    /// Пул до 4 потоков в пределах `rescue_limit` адресов и бюджета `rescue_budget`.
    pub(super) fn rescue(&mut self, missing: &[String]) -> usize {
        if self.rescue_limit == 0 || missing.is_empty() {
            return 0;
        }
        let target_total = missing.len().min(self.rescue_limit);
        let n_threads = self.workers.clamp(1, 4).min(target_total);
        let next_idx = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let budget_logged = AtomicBool::new(false);
        let started = Instant::now();
        let cancel = self.cancel_token();
        let mut plan = self.path_plan();
        let targets: Vec<_> = missing[..target_total]
            .iter()
            .map(|key| {
                let url = format!("https://{}/{}", self.host, key.trim_start_matches('/'));
                let rel = plan.reserve(paths::url_to_local_path_in(&url, &self.host));
                (url, rel)
            })
            .collect();
        let mut unique = HashSet::new();
        let targets: Vec<_> = targets
            .into_iter()
            .filter(|(_, path)| unique.insert(path.clone()))
            .collect();
        let target_total = targets.len();
        let slice = targets.as_slice();

        std::thread::scope(|s| {
            for _ in 0..n_threads {
                let next_idx = &next_idx;
                let done = &done;
                let budget_logged = &budget_logged;
                let cancel = &cancel;
                let this = &*self;
                s.spawn(move || {
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        if this.rescue_budget > 0
                            && started.elapsed().as_secs() >= this.rescue_budget
                        {
                            if !budget_logged.swap(true, Ordering::Relaxed) {
                                let rescued_now = done.load(Ordering::Relaxed);
                                this.shared.log(crate::tr::pick(
                                    format!(
                                        "добор по ссылкам остановлен по времени: {} с, добрано {rescued_now} из {target_total}",
                                        this.rescue_budget
                                    ),
                                    format!(
                                        "rescue: budget {} s spent, rescued {rescued_now} of {target_total}",
                                        this.rescue_budget
                                    ),
                                ));
                            }
                            return;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= target_total {
                            return;
                        }
                        let (url, rel) = slice[idx].clone();
                        let item = Item {
                            kind: paths::file_type(&url),
                            ts: String::new(),
                            orig: url.clone(),
                            mime: String::new(),
                            path: rel,
                            url,
                            len: 0,
                            digest: String::new(),
                            same_as: String::new(),
                        };
                        if this.fetch_target(&item) {
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });

        let total_done = done.load(Ordering::Relaxed);
        if !missing.is_empty() && total_done == 0 && console_verbose() {
            // Ни один адрес из добора не получен: это не машинная метка, а факт,
            // который надо объяснить словами (визуальный тест 15.11.2026).
            self.shared.log(crate::tr::pick(
                format!("добор по ссылкам: из {target_total} адресов не получен ни один"),
                format!("link rescue: none of {target_total} addresses could be fetched"),
            ));
        }
        if total_done > 0 {
            *self.mirror_cache.lock().unwrap() = None;
        }
        total_done
    }

    /// Тихое получение снимка по адресу: без счётчиков прогресса, только в зеркало.
    /// Дата полученного снимка записывается так же, как при обычной загрузке (ФТ-129).
    pub(super) fn fetch_target(&self, item: &Item) -> bool {
        // Добор делает одну попытку по свежему снимку: цепочка из шести запросов
        // на каждую из сотен целей — это тысячи запросов к архиву (ФТ-128).
        let target = self.snapshot.target(&item.ts);
        let target = if target.is_empty() {
            stamp_now()
        } else {
            target
        };
        match self.shared.attempt(item, &target, self.stub_bytes) {
            Attempt::Saved { memento } => {
                self.shared
                    .remember_capture(item, memento.unwrap_or(target), &self.snapshot);
                true
            }
            _ => false,
        }
    }
}
