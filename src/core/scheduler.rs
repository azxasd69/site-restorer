use super::*;

impl Shared {
    /// Сколько секунд осталось до конца общей паузы.
    pub(super) fn pause_left(&self) -> u64 {
        let until = *self.pause_until.lock().unwrap();
        until.saturating_duration_since(Instant::now()).as_secs()
    }

    /// Поставить глобальную паузу: воркеры увидят её перед следующим запросом.
    pub(super) fn pause(&self, seconds: f64) {
        let until = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
        *self.pause_until.lock().unwrap() = until;
    }

    /// Ждёт, пока пользователь не снимет паузу (Д-20). Остановка прерывает ожидание.
    pub(super) fn wait_for_pause(&self) {
        while self.paused.load(Ordering::Relaxed) {
            if self.cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub(super) fn wait_if_paused(&self) {
        loop {
            let until = *self.pause_until.lock().unwrap();
            let now = Instant::now();
            if now >= until {
                return;
            }
            if self.cancel.load(Ordering::Relaxed) {
                return;
            }
            let left = (until - now).min(Duration::from_millis(200));
            std::thread::sleep(left);
        }
    }

    /// Лимит запросов в секунду (общий для всех воркеров).
    pub(super) fn rate_wait(&self) {
        let nanos = self.rate_nanos.load(Ordering::Relaxed);
        if nanos == 0 {
            return;
        }
        let interval = Duration::from_nanos(nanos);
        let slot = {
            let mut next = self.rate_next.lock().unwrap();
            let now = Instant::now();
            let slot = if *next > now { *next } else { now };
            *next = slot + interval;
            slot
        };
        loop {
            let now = Instant::now();
            if now >= slot || self.cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep((slot - now).min(Duration::from_millis(100)));
        }
    }

    pub(super) fn sleep(&self, seconds: f64) {
        if !seconds.is_finite() {
            return;
        }
        let end = Instant::now() + Duration::from_secs_f64(seconds.clamp(0.0, MAX_RETRY_WAIT));
        while Instant::now() < end {
            if self.cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

// ---------------------------------------------------------------- gate
struct GateState {
    limit: usize,
    cap: usize,
    inflight: usize,
}

/// Динамический ограничитель конкурентности: лимит меняется на ходу (AIMD),
/// но не превышает заданный пользователем потолок `cap`.
pub(super) struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

impl Gate {
    #[cfg(test)]
    pub(super) fn new(limit: usize) -> Self {
        Self::new_capped(limit, MAX_THREADS)
    }

    pub(super) fn new_capped(limit: usize, cap: usize) -> Self {
        let cap = cap.clamp(1, MAX_THREADS);
        Self {
            state: Mutex::new(GateState {
                limit: limit.clamp(1, cap),
                cap,
                inflight: 0,
            }),
            cv: Condvar::new(),
        }
    }

    pub(super) fn acquire(&self) {
        let mut st = self.state.lock().unwrap();
        while st.inflight >= st.limit {
            st = self.cv.wait(st).unwrap();
        }
        st.inflight += 1;
    }

    pub(super) fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.inflight = st.inflight.saturating_sub(1);
        self.cv.notify_one();
    }

    pub(super) fn limit(&self) -> usize {
        self.state.lock().unwrap().limit
    }

    pub(super) fn cap(&self) -> usize {
        self.state.lock().unwrap().cap
    }

    pub(super) fn set_limit(&self, n: usize) {
        let mut st = self.state.lock().unwrap();
        st.limit = n.clamp(1, st.cap);
        self.cv.notify_all();
    }
}

/// Защищённый слот шлюза `Gate`: позволяет освобождать конкурентный слот на
/// время паузы ожидания повтора и автоматически возвращает слот при выходе.
pub(super) struct GateSlot<'a> {
    gate: &'a Gate,
    held: bool,
}

impl<'a> GateSlot<'a> {
    pub(super) fn acquire(gate: &'a Gate) -> Self {
        gate.acquire();
        Self { gate, held: true }
    }

    pub(super) fn suspend(&mut self) {
        if self.held {
            self.gate.release();
            self.held = false;
        }
    }

    pub(super) fn resume(&mut self) {
        if !self.held {
            self.gate.acquire();
            self.held = true;
        }
    }
}

impl Drop for GateSlot<'_> {
    fn drop(&mut self) {
        if self.held {
            self.gate.release();
        }
    }
}

// ------------------------------------------------------------------- queue
/// Пополняемая очередь загрузки (Д-55).
///
/// Отличие от прежнего списка с `AtomicUsize`: адрес можно добавить во время
/// работы, а воркеры ждут на условной переменной вместо выхода по «индекс за
/// концом». Без ожидания адрес, пришедший в момент выхода, терялся.
pub(super) struct Queue {
    items: Mutex<VecDeque<Item>>,
    cv: Condvar,
    closed: AtomicBool,
    /// Пути, уже стоявшие в очереди: повторный адрес не добавляется.
    seen: Mutex<HashSet<String>>,
    /// Сколько адресов прошло через очередь: знаменатель прогресса.
    planned: AtomicUsize,
}

/// Имена резервируются до запуска рабочих потоков. При докачке
/// уже занятые пути сохраняют прежний регистр.
#[derive(Default)]
pub(super) struct PathPlan {
    pub(super) owners: HashMap<String, String>,
    pub(super) variants: HashSet<String>,
}

impl PathPlan {
    pub(super) fn reserve(&mut self, rel: String) -> String {
        let key = rel.to_lowercase();
        if !self.variants.is_empty() {
            let variant = paths::case_variant(&rel);
            if self.variants.contains(&variant.to_lowercase()) {
                return variant;
            }
        }
        if self.owners.get(&key).is_some_and(|owner| owner != &rel) {
            return paths::case_variant(&rel);
        }
        self.owners.insert(key, rel.clone());
        rel
    }
}

impl Queue {
    /// `base` — сколько адресов уже было на диске к началу загрузки: они входят
    /// в счётчик `done`, поэтому и в знаменатель прогресса должны входить, иначе
    /// на докачке «done >= planned» истинно сразу и добор не успевает работать.
    pub(super) fn new(items: Vec<Item>, base: usize) -> Self {
        let mut seen = HashSet::with_capacity(items.len());
        for item in &items {
            seen.insert(item.path.clone());
        }
        let planned = AtomicUsize::new(base + items.len());
        Self {
            items: Mutex::new(items.into_iter().collect()),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
            seen: Mutex::new(seen),
            planned,
        }
    }

    /// Пометить пути (например, уже лежащие на диске) как известные очереди (Р3-4).
    pub(super) fn mark_seen<'a>(&self, paths: impl IntoIterator<Item = &'a str>) {
        if let Ok(mut seen) = self.seen.lock() {
            for p in paths {
                seen.insert(p.to_string());
            }
        }
    }

    /// Добавить адрес, если его пути ещё не было. Возвращает true при добавлении.
    pub(super) fn push(&self, item: Item) -> bool {
        {
            let mut seen = self.seen.lock().unwrap();
            if !seen.insert(item.path.clone()) {
                return false;
            }
        }
        self.planned.fetch_add(1, Ordering::Relaxed);
        self.items.lock().unwrap().push_back(item);
        self.cv.notify_one();
        true
    }

    /// Взять адрес; ждать, пока очередь опустеет, но не после закрытия.
    pub(super) fn pop(&self) -> Option<Item> {
        let mut items = self.items.lock().unwrap();
        loop {
            if let Some(item) = items.pop_front() {
                return Some(item);
            }
            if self.closed.load(Ordering::Relaxed) {
                return None;
            }
            items = self.cv.wait(items).unwrap();
        }
    }

    pub(super) fn close(&self) {
        // Флаг ставится под тем же мьютексом, на котором спят воркеры: иначе
        // закрытие попадает в окно между проверкой `closed` и `cv.wait`, сигнал
        // теряется и `join` в конце прогона висит навсегда.
        let _guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }

    pub(super) fn planned(&self) -> usize {
        self.planned.load(Ordering::Relaxed)
    }
}

/// Шаг адаптивного управления конкурентностью (Д-135).
///
/// Возвращает `(новый_лимит, нужна_ли_пауза_120с)`.
/// Отличие от прежней версии:
/// - не снижает лимит из-за падения байт/с на мелких файлах при нормальной задержке;
/// - сбрасывает серию 429 на любом чистом окне;
/// - реагирует на перегрузку `5xx`/таймаутов/`10061` (`×3/4`) и резкий рост задержки.
#[allow(clippy::too_many_arguments)]
pub(super) fn aimd_step(
    limit: usize,
    cap: usize,
    bad_streak: &mut usize,
    baseline_ms: &mut f64,
    files: usize,
    bytes: f64,
    n429: usize,
    n_over: usize,
    avg_ms: f64,
) -> (usize, bool) {
    let cap = cap.clamp(1, MAX_THREADS);
    let min_l = MIN_THREADS.min(cap);
    if n429 > 0 {
        *bad_streak += 1;
        if *bad_streak >= 3 {
            *bad_streak = 0;
            return (min_l, true);
        }
        return ((limit / 2).clamp(1, cap), false);
    }
    *bad_streak = 0;
    if n_over > 0 {
        let next = if limit > 1 {
            (limit * 3 / 4).min(limit - 1).max(1)
        } else {
            1
        };
        return (next.clamp(1, cap), false);
    }
    if avg_ms > 0.0 {
        if *baseline_ms <= 0.0 {
            *baseline_ms = avg_ms.max(500.0);
        } else if avg_ms <= *baseline_ms * 1.5 {
            *baseline_ms = (*baseline_ms * 0.8 + avg_ms * 0.2).max(500.0);
        }
        if avg_ms > *baseline_ms * 2.5 && avg_ms > 3000.0 {
            return (limit.saturating_sub(1).clamp(1, cap), false);
        }
    }
    if files > 0 || bytes > 0.0 {
        return ((limit + 1).clamp(1, cap), false);
    }
    (limit.clamp(1, cap), false)
}
