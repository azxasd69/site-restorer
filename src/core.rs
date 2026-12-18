//! Ядро: инвентаризация архива, параллельная загрузка с AIMD, сборка оффлайн-копии,
//! проверка ссылок и отчёт.

mod builder;
mod cdx;
mod downloader;
mod inventory;
mod publication;
mod report;
mod result;
mod rewrite;
mod scheduler;
mod storage;
mod time;
mod transport;
mod verify;
mod workspace;

pub(crate) use self::time::stamp_now;
use cdx::*;
use inventory::*;
use result::StageResult;
pub use result::{BuildSummary, Outcome, RunError, Stats};
use rewrite::*;
use scheduler::*;
use storage::*;
use time::*;
use transport::*;
use workspace::*;

use crate::paths;
use crate::sanitize::sanitize_site;

use rayon::prelude::*;
use regex::Regex;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Идентификация клиента в архиве (Д-98): версия берётся из `Cargo.toml`, а не
/// пишется руками — иначе она отстаёт от изделия, и по журналам архива нельзя
/// понять, какой сборкой сделан запрос. Согласована с `--version` (`APP_VERSION`).
pub const UA: &str = concat!(
    "SiteRestorer/",
    env!("CARGO_PKG_VERSION"),
    " (offline mirror tool; respectful crawler; contact: local user)"
);
const MIN_THREADS: usize = 2;
const MAX_THREADS: usize = 24;
const PAGE_LIMIT: usize = 20_000;
/// Основной адрес архива: сначала шифрованный канал, открытый — запасной.
/// Часть сетей блокирует порт 80, часть — только 443 (ОШ-2 в docs/DEFECTS.md).
const ARCHIVE_PRIMARY: &str = "https://web.archive.org";
const ARCHIVE_FALLBACK: &str = "http://web.archive.org";
/// Сколько попыток даётся на обращение к индексу архива.
const ARCHIVE_TRIES: u32 = 5;
/// Сколько неудач на запасной схеме архива терпим, прежде чем вернуться на https
/// (уточнено 14.11.2026: две неудачи подряд не должны закрывать прогон).
const ARCHIVE_ALT_TRIES: usize = 3;
/// Предел паузы по `Retry-After`: сервер может прислать `inf` или огромное число,
/// и неограниченная пауза вешала прогон (а `inf` ронял его паникой).
const MAX_RETRY_WAIT: f64 = 300.0;
/// Сколько потоков загрузки берётся, если пользователь не задал своё число.
pub const DEFAULT_WORKERS: usize = 16;
/// Пределы ожидания (ПР-5, Д-18): файл, запрос индекса; третий предел — общий 180 с.
const TIMEOUT_FILE: u64 = 60;
const TIMEOUT_INDEX: u64 = 120;
/// Общий предел запроса (ПР-5): внешняя страховка поверх двух предыдущих.
const TIMEOUT_TOTAL: u64 = 180;
// Проверка согласованности: индекс ждёт заголовки TIMEOUT_FILE и тело TIMEOUT_INDEX,
// вместе это ровно TIMEOUT_TOTAL.
const _: () = assert!(TIMEOUT_FILE + TIMEOUT_INDEX == TIMEOUT_TOTAL);
/// Размер выборки быстрого запроса индекса (ФТ-149).
/// Архив отдаёт примерно столько строк, сколько попросили, но шапка JSON и
/// неразобранные строки съедают несколько: на nginx.org при реальном усечении
/// разбор дал 49 990 строк вместо 50 000. Поэтому усечение определяется не
/// точным равенством, а попаданием в полосу допуска (проверено 12.11.2026).
const QUICK_LIMIT: usize = 50_000;
/// Сколько первых байт тела проверяется как «голова» файла (Д-50).
/// Все проверки пригодности (пустая страница, страница ошибки, двоичность)
/// смотрят только в начало, поэтому при потоковой записи тело в память
/// целиком не читается. 4096 выбрано по замеру: самая длинная проверяемая
/// сигнатура укладывается в 2000 байт, прежний буфер 256 давал ложные отказы.
const HEAD_BYTES: usize = 4096;
/// Потолок тела ответа индекса (Р3-1): защищает от неограниченного раздутия Vec/gzip.
const MAX_INDEX_BYTES: usize = 512 * 1024 * 1024;
/// Порог размера текстового файла для переписывания ссылок по умолчанию (ФТ-142).
const DEFAULT_TEXT_LIMIT: usize = 4 * 1024 * 1024;
/// Порог свободного места для аварийной остановки во время загрузки (Д-101).
const MIN_FREE_DURING_RUN: u64 = 16 * 1024 * 1024;

/// Допуск на шапку JSON и потери разбора при проверке усечения.
const QUICK_SLACK: usize = 32;
/// Предел страниц обхода по умолчанию (ФТ-149), задаётся `--index-max-pages`.
const DEFAULT_INDEX_MAX_PAGES: usize = 200;
/// Сколько более старых снимков пробовать, если свежий непригоден (ФТ-127).
const DEFAULT_FALLBACK_DEPTH: usize = 5;
/// Верхний предел глубины добора: больше — это уже обход архива, а не добор.
const MAX_FALLBACK_DEPTH: usize = 20;
/// Через сколько дней снимок считается устаревшим для повторного прогона (ФТ-130).
const DEFAULT_REFRESH_DAYS: u32 = 30;
/// Предел добора по ссылкам: сколько отсутствующих целей догружать за прогон (ФТ-128).
const DEFAULT_RESCUE_LIMIT: usize = 500;
/// Порог «пустой страницы»: короче — считаем заглушкой и берём более старый снимок (ФТ-127).
const DEFAULT_STUB_BYTES: usize = 256;
/// Бюджет времени на добор по ссылкам: без него прогон висит на тысячах запросов.
const DEFAULT_RESCUE_BUDGET: u64 = 30;
/// Через сколько дней повторять адрес, у которого не было пригодного снимка.
const DEFAULT_RETRY_MISSING_DAYS: u32 = 7;
const ERROR_MARKERS: [&[u8]; 3] = [
    b"This page is not available",
    b"doesn't have that page archived",
    b"Wayback Machine has not archived",
];

/// Один адрес из индекса архива.
#[derive(Clone, Debug)]
pub struct Item {
    pub url: String,
    pub ts: String,
    /// Исходный адрес из индекса: нужен, чтобы повторить запрос конкретного снимка.
    pub orig: String,
    /// Тип содержимого из индекса.
    pub mime: String,
    pub path: String,
    pub kind: &'static str,
    /// Длина записи в архиве (сжатые байты): по ней оценивается потребность в месте.
    pub len: u64,
    /// Отпечаток содержимого из индекса (ФТ-145). Пустая строка — архив не отдал.
    pub digest: String,
    /// Путь канонического файла, если этот получен ссылкой (ФТ-146).
    pub same_as: String,
}

/// Как сопоставлять адрес с индексом (ФТ-149).
///
/// `Domain` — домен и поддомены (по умолчанию). На крупных доменах CDX отвечает 504,
/// поэтому при отказе переключаемся на `Prefix` и повторяем запрос.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchType {
    Domain,
    Prefix,
}

/// Режим выбора снимка (ФТ-126).
///
/// `Newest` — цель «сейчас»: архив отдаёт самый свежий снимок адреса.
/// `Oldest` — отпечаток из индекса, то есть самый ранний снимок: поведение 3.4.0,
/// нужно для воспроизводимости прежних копий.
/// `At` — снимок, ближайший к указанной дате.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotMode {
    Newest,
    Oldest,
    At(String),
}

/// Разбор даты снимка/окна с проверкой формата и календарных границ (Р3-6).
pub(crate) fn parse_stamp_input(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '-' | '/' | ':' | ' ' | 'T' | 't' | 'Z' | 'z'))
    {
        return None;
    }
    let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 || digits.len() > 14 || !digits.len().is_multiple_of(2) {
        return None;
    }
    if digits.len() >= 6 {
        let month: u32 = digits[4..6].parse().ok()?;
        if !(1..=12).contains(&month) {
            return None;
        }
    }
    if digits.len() >= 8 {
        let day: u32 = digits[6..8].parse().ok()?;
        if !(1..=31).contains(&day) {
            return None;
        }
    }
    if digits.len() >= 10 {
        let hour: u32 = digits[8..10].parse().ok()?;
        if hour > 23 {
            return None;
        }
    }
    if digits.len() >= 12 {
        let minute: u32 = digits[10..12].parse().ok()?;
        if minute > 59 {
            return None;
        }
    }
    if digits.len() == 14 {
        let sec: u32 = digits[12..14].parse().ok()?;
        if sec > 60 {
            return None;
        }
    }
    let mut stamp = digits;
    while stamp.len() < 14 {
        stamp.push('0');
    }
    Some(stamp)
}

impl SnapshotMode {
    /// Разбор значения командной строки. Дата принимается как 4, 6, 8, 10, 12 или 14 цифр.
    pub fn parse(text: &str) -> Option<Self> {
        let value = text.trim().to_ascii_lowercase();
        match value.as_str() {
            "newest" | "latest" | "fresh" => return Some(Self::Newest),
            "oldest" | "first" => return Some(Self::Oldest),
            _ => {}
        }
        parse_stamp_input(text).map(Self::At)
    }

    /// Метка для журнала сборки.
    fn tag(&self) -> String {
        match self {
            Self::Newest => "newest".to_string(),
            Self::Oldest => "oldest".to_string(),
            Self::At(stamp) => format!("at:{stamp}"),
        }
    }

    /// Целевая дата воспроизведения для адреса с отпечатком `ts`.
    fn target(&self, ts: &str) -> String {
        match self {
            Self::Newest => stamp_now(),
            Self::Oldest => ts.to_string(),
            Self::At(stamp) => stamp.clone(),
        }
    }
}

/// Снимок прогресса для UI и CLI.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub stage: &'static str,
    pub overall: f32,
    pub text: String,
    pub done: usize,
    pub total: usize,
    pub ok: usize,
    pub missing: usize,
    pub errors: usize,
    pub bytes: u64,
    pub bps: f64,
    pub files_per_sec: f32,
    /// Остаток общей паузы в секундах (0 — паузы нет).
    pub pause: u64,
    pub threads: usize,
    pub eta: u64,
    pub types: [(&'static str, usize, usize); 4],
}

/// Чем закончилась попытка получить снимок по одному отпечатку.
enum Attempt {
    /// Снимок пригоден и записан.
    Saved {
        /// Фактическое время снимка из ответа (`Memento-Datetime`).
        memento: Option<String>,
    },
    /// Снимка по этому отпечатку нет (архив ответил 404).
    Absent,
    /// Снимок есть, но содержимое непригодно: пусто, заглушка, чужой адрес.
    Unusable,
    /// Сбой сети или отказ архива после повторов.
    Failed,
}

/// Ответ архива.
/// Заголовки ответа без тела: общая часть всех видов запроса.
#[derive(Clone, Debug, Default)]
pub struct Head {
    pub status: u16,
    pub retry_after: Option<f64>,
    pub content_type: Option<String>,
    /// Фактическое время отданного снимка (`Memento-Datetime`, ФТ-129).
    pub memento: Option<String>,
    /// Ответ пришёл со `Content-Encoding: gzip` — распаковывать его или нет,
    /// решает вызывающий (Д-121): индекс разжимаем, файлы копии — никогда.
    pub gzip: bool,
}

/// Результат потоковой загрузки (Д-50): файл уже на диске в `.part`,
/// в памяти остались только первые байты для проверок.
struct Saved {
    head: Head,
    /// Сколько байт записано всего.
    len: u64,
    /// Первые `HEAD_BYTES` байт тела.
    head_bytes: Vec<u8>,
    /// Временный файл, который станет целевым после проверок.
    tmp: PathBuf,
}

#[derive(Debug)]
enum SaveErr {
    Cancelled,
    Stream(String),
    Io(String),
}

struct Fetched {
    status: u16,
    body: Vec<u8>,
    retry_after: Option<f64>,
}

pub type Cb = Arc<dyn Fn(&Progress) + Send + Sync>;

// ---------------------------------------------------------------- counters
#[derive(Default)]
struct Counters {
    done: AtomicUsize,
    /// Сколько файлов уже было на диске к началу загрузки: скорость считается от них,
    /// иначе при докачке «файлов/с» показывал бы тысячи.
    baseline: AtomicUsize,
    ok: AtomicUsize,
    missing: AtomicUsize,
    errors: AtomicUsize,
    /// Адреса без пригодного снимка (ФТ-127).
    no_snapshot: AtomicUsize,
    /// Сколько файлов получено добором к более старым снимкам (ФТ-127).
    fallbacks: AtomicUsize,
    /// Сколько адресов отброшено как совпавшие по пути копии (ФТ-131).
    collisions: AtomicUsize,
    /// Сколько адресов добрано на ходу во время загрузки (ФТ-152).
    added_live: AtomicUsize,
    /// Сколько файлов получено ссылкой на уже скачанный (ФТ-146).
    shared: AtomicUsize,
    /// Сколько абсолютных адресов своего домена оставлено как есть: цели нет
    /// в копии либо это не файл (ФТ-147).
    left: AtomicUsize,
    /// Сколько из них оставлено внутри скриптов (.js и <script>) (ФТ-147).
    script_left: AtomicUsize,
    /// Сколько каталогов не удалось прочитать при обходе дерева (Д-107).
    unreadable: AtomicUsize,
    /// Сколько сжатых gzip-файлов распаковано при сохранении (Д-138).
    gunzipped: AtomicUsize,
    /// Сколько gzip-файлов не удалось распаковать (битое тело).
    gunzip_failed: AtomicUsize,
    /// Ресурсов с HTML внутри вместо ожидаемого стиля/скрипта/картинки (Д-140).
    mismatched: AtomicUsize,
    bytes: AtomicU64,
    win_bytes: AtomicU64,
    win_files: AtomicUsize,
    win_429: AtomicUsize,
    /// Перегрузки сервера без 429: 5xx, таймауты, отказы соединения (10061) в загрузке.
    win_overload: AtomicUsize,
    /// Суммарная длительность (мс) и число ответов в текущем окне для оценки задержки.
    win_req_ms: AtomicU64,
    win_req_cnt: AtomicUsize,
    bps: Mutex<f64>,
}

#[derive(Default, Clone, Copy)]
struct TypeCounts {
    html: [usize; 2],
    code: [usize; 2],
    img: [usize; 2],
    other: [usize; 2],
}

impl TypeCounts {
    fn slot(&mut self, kind: &str) -> &mut [usize; 2] {
        match kind {
            "html" => &mut self.html,
            "code" => &mut self.code,
            "img" => &mut self.img,
            _ => &mut self.other,
        }
    }

    fn as_array(&self) -> [(&'static str, usize, usize); 4] {
        [
            ("html", self.html[0], self.html[1]),
            ("code", self.code[0], self.code[1]),
            ("img", self.img[0], self.img[1]),
            ("other", self.other[0], self.other[1]),
        ]
    }
}

#[derive(Clone)]
struct Capture {
    url: String,
    stamp: String,
    mode: String,
    file_id: String,
}

#[derive(Clone)]
struct DedupSource {
    path: String,
    stamp: String,
}

/// Состояние, разделяемое воркерами.
struct Shared {
    agent: ureq::Agent,
    /// Отдельный агент для индекса: предел ожидания 120 с вместо 60 (Д-18).
    agent_index: ureq::Agent,
    /// Текущий режим сопоставления адреса с индексом (ФТ-149).
    match_type: Mutex<MatchType>,
    agent_archive: String,
    /// Запасной адрес архива; переключение после сетевой ошибки (ОШ-2).
    archive_alt: String,
    archive_switched: AtomicBool,
    archive_switch_logged: AtomicBool,
    /// Неудачи на запасной схеме подряд: после `ARCHIVE_ALT_TRIES` возвращаемся на https.
    alt_failures: AtomicUsize,
    /// Возврат на https уже был (второй раз не возвращаемся, чтобы не ходить по кругу).
    archive_back: AtomicBool,
    /// Сколько запросов к архиву сделано за прогон (Д-97): видно в RESULT и отчёте.
    archive_requests: AtomicUsize,
    mirror: PathBuf,
    staging: PathBuf,
    gate: Gate,
    cancel: Arc<AtomicBool>,
    counters: Counters,
    types: Mutex<TypeCounts>,
    /// Обработчик прогресса ставится один раз и дальше не меняется.
    /// Раньше здесь был Option, а установка пересоздавала весь Shared и вручную
    /// переносила два десятка полей — новое поле легко было забыть и получить
    /// молчаливый ноль (2.3 архитектурного разбора).
    cb: std::sync::OnceLock<Cb>,
    /// Глобальная пауза после серии 429: её соблюдают все воркеры, а не только контроллер.
    pause_until: Mutex<Instant>,
    /// Пользователь поставил прогон на паузу (Д-20): новые запросы ждут.
    paused: Arc<AtomicBool>,
    /// Карта «отпечаток содержимого → путь канонического файла» (ФТ-145).
    /// Живёт в пределах прогона: по ней адрес с уже скачанным содержимым
    /// получает жёсткую ссылку вместо второго запроса.
    dedup: Mutex<HashMap<(String, &'static str), DedupSource>>,
    /// Обратная сторона: путь копии → канонический путь (поле `same_as`).
    shared_paths: Mutex<HashMap<String, String>>,
    /// Режим выбора снимка (ФТ-126): нужен воркерам.
    snapshot: Mutex<SnapshotMode>,
    /// Порог «пустой страницы» (ФТ-127).
    stub_bytes: AtomicUsize,
    /// Глубина добора к более старым снимкам (ФТ-127).
    fallback_depth: AtomicUsize,
    /// Файлы, которые надо скачать заново, несмотря на наличие на диске (ФТ-130).
    refresh: Mutex<HashSet<String>>,
    /// Адреса без пригодного снимка: url -> когда проверяли (ФТ-135).
    no_snapshot: Mutex<HashMap<String, u64>>,
    /// Дата снимка каждого файла зеркала: путь относительно зеркала -> отпечаток.
    snapshots: Mutex<HashMap<String, Capture>>,
    checked_captures: Mutex<HashSet<String>>,
    /// Минимальный интервал между запросами (наносекунды), 0 — без ограничения.
    rate_nanos: AtomicU64,
    rate_next: Mutex<Instant>,
    /// Кодировка из заголовка ответа: путь в копии -> Content-Type.
    content_types: Mutex<HashMap<String, String>>,
    /// Сколько файлов пришло не тем типом, чем обещал индекс (ОШ-5).
    foreign: AtomicUsize,
    /// Сколько примеров такого несовпадения уже попало в журнал.
    foreign_logged: AtomicUsize,
    /// Причина остановки из-за нехватки места во время загрузки (Д-101).
    disk_full_error: Mutex<Option<String>>,
}

// ---------------------------------------------------------------- engine
pub struct Engine {
    pub host: String,
    pub out: PathBuf,
    pub mirror: PathBuf,
    pub site_dir: PathBuf,
    pub data_dir: PathBuf,
    pub limit: usize,
    pub workers: usize,
    /// Сколько потоков отдаётся сборке и проверке (0 — по числу ядер).
    pub build_threads: usize,
    /// Режим выбора снимка (ФТ-126).
    pub snapshot: SnapshotMode,
    /// Сколько более старых снимков пробовать при непригодном свежем (ФТ-127).
    pub fallback_depth: usize,
    /// Через сколько дней снимок считается устаревшим для повторного прогона (ФТ-130).
    pub refresh_days: u32,
    /// Проверить свежесть всех файлов, не глядя на журнал (ФТ-130).
    pub refresh: bool,
    /// Окно адресов для страниц: запрос `from=` в индексе (ФТ-128).
    pub since: Option<String>,
    /// Время старта инвентаризации (unix-секунды): верхняя граница окна индекса (ФТ-151).
    watermark: u64,
    /// Предел страниц обхода индекса (ФТ-149): 0 — без предела.
    index_max_pages: usize,
    /// Индекс пришлось остановить по пределу страниц или по размеру выборки (ФТ-149).
    index_truncated: bool,
    /// Сколько адресов отдал индекс до применения пользовательского --limit.
    index_total: usize,
    /// Сколько страниц индекса ожидалось по оценке `showNumPages` (Д-136).
    index_expected_pages: usize,
    /// Сколько страниц индекса реально обойдено (ФТ-149).
    index_pages: usize,
    /// Дополнительные хосты/поддомены, включаемые в копию (Д-142).
    include_hosts: Vec<String>,
    /// Сколько адресов отброшено пользовательским --limit (для сверки ФТ-154).
    limit_skipped: usize,
    /// Предел добора по ссылкам (ФТ-128); 0 — выключено.
    pub rescue_limit: usize,
    /// Бюджет времени на добор по ссылкам, секунд (0 — без бюджета).
    pub rescue_budget: u64,
    /// Через сколько дней повторять адрес, у которого не было пригодного снимка;
    /// 0 — повторять всегда (ФТ-135).
    pub retry_missing_days: u32,
    /// Порог «пустой страницы» в байтах (ФТ-127).
    pub stub_bytes: usize,
    /// Порог текстового файла для переписывания ссылок (ФТ-142, 0 — без предела).
    pub text_limit: usize,
    /// Сколько текстовых файлов скопировано без переписывания из-за предела (ФТ-143).
    text_skipped: AtomicUsize,
    /// Логировано примеров превышения --text-limit.
    text_skipped_logged: AtomicUsize,
    /// Сколько примеров оставленных абсолютных адресов в скриптах залогировано (ФТ-147).
    script_left_logged: AtomicUsize,
    /// Накопленный счётчик оставленных в скриптах абсолютных адресов (ФТ-147).
    script_left_total: usize,
    /// Адреса, добранные по ссылкам в этом прогоне.
    pub rescued: AtomicUsize,
    shared: Arc<Shared>,
    started: Instant,
    items: Vec<Item>,
    inv_failed: bool,
    /// Сколько адресов добрано на этапе сборки (ФТ-153); в 3.6.0 — только
    /// задел: пересборка затронутых страниц появится вместе с build(dirty).
    added_build: usize,
    /// Сколько файлов пришлось перекодировать: кодировка -> число.
    enc_stats: std::sync::Mutex<HashMap<&'static str, usize>>,
    /// Накопленные за все сборки прогона счётчики: после добора сборка идёт
    /// второй раз, и без накопления отчёт показывал двойной счёт.
    enc_total: std::sync::Mutex<HashMap<&'static str, usize>>,
    foreign_total: usize,
    left_total: usize,
    enc_logged: std::sync::atomic::AtomicUsize,
    /// Список файлов зеркала: дерево обходится один раз за прогон (было восемь обходов).
    mirror_cache: Mutex<Option<Arc<Vec<PathBuf>>>>,
    /// Деревья, по которым непрочитанные каталоги уже учтены (Д-107).
    unreadable_seen: Mutex<HashSet<PathBuf>>,
    /// Первые пути непрочитанных каталогов с причиной (П-Д4).
    unreadable_paths: Mutex<Vec<String>>,
    /// Список файлов готовой копии — так же кешируется.
    site_cache: Mutex<Option<Arc<Vec<PathBuf>>>>,
    /// Число страниц (html, не бинарных), посчитанное при сборке.
    pages: AtomicUsize,
    /// Файлы, пришедшие под именем страницы, но страницей не являющиеся.
    foreign_built: AtomicUsize,
    /// Число файлов копии и зеркала без повторного обхода дерева в отчёте.
    site_files: AtomicUsize,
    mirror_files: AtomicUsize,
    /// Цели ссылок, собранные при переписывании: по списку на страницу.
    /// Проверка идёт по ним, без второго чтения и повторного разбора страниц.
    /// Списки разделяются с журналом через `Arc`: копировать их не нужно.
    ref_targets: Mutex<Vec<Arc<Vec<String>>>>,
    /// Что уже собрано: повторный прогон не переписывает неизменённые файлы.
    journal: Mutex<HashMap<String, JournalEntry>>,
    /// Сколько файлов не удалось записать (для журнала работы и разбора жалоб).
    write_errors: AtomicUsize,
    /// Сжатые файлы зеркала, распакованные на этапе сборки (Д-138).
    build_gunzipped: AtomicUsize,
    /// Битые сжатые файлы, встреченные при сборке.
    build_gunzip_failed: AtomicUsize,
    /// Подмены ресурсов (HTML в .css/.js/.ico/.svg) на этапе сборки (Д-140).
    build_mismatched: AtomicUsize,
    /// Склеенные минификатором файлы (Д-143).
    minifier_built: AtomicUsize,
}

/// Запись журнала сборки: что уже переписано и какие цели ссылок получились.
/// Повторный прогон пропускает файл, если размер и время изменения в зеркале совпали.
#[derive(Clone, Default)]
struct JournalEntry {
    /// Отпечаток готового файла. Пустое значение требует пересборки.
    output_digest: String,
    depends_on_bundle: bool,
    size: u64,
    mtime: u64,
    /// Ключи целей ссылок страницы — для проверки без повторного чтения.
    /// `Arc`: один список живёт и в журнале, и в проверке, копий нет.
    targets: Arc<Vec<String>>,
    /// Файл считается страницей (html и не бинарный).
    page: bool,
    /// Под именем страницы лежит не страница (картинка, PDF): повторный прогон
    /// должен давать тот же счётчик, иначе «не страница» обнуляется.
    foreign: bool,
    /// Фактическая дата снимка (ФТ-129): показывается в отчёте.
    snapshot: String,
    /// Отпечаток содержимого из индекса (ФТ-145): по нему вместе с размером
    /// решается, нужно ли пересобирать файл, — время изменения для этого
    /// ненадёжно (ФТ-146).
    digest: String,
    /// Когда файл получен или проверен (секунды Unix): по этому времени
    /// решается, перекачивать ли его при повторном прогоне (ФТ-130).
    checked: u64,
}

impl Engine {
    pub fn new(site: &str, out: &Path, workers: usize, limit: usize) -> Option<Self> {
        let (host, _note) = sanitize_site(site)?;
        // Каталог вывода всегда абсолютный: файловые операции Windows не умеют
        // длинный префикс \?\ на относительном пути, а очистка копии через него.
        let out = absolute_dir(out);
        // Д-18: раздельные пределы ожидания (ПР-5).
        //
        // Важное уточнение по ureq 3.5.1 (проверено по исходникам крейта 12.11.2026):
        // `timeout_global` покрывает ВСЮ операцию вместе с чтением тела, поэтому
        // прежние 60 с означали «файл должен успеть целиком за минуту» — крупные
        // файлы обрывались. Для файлов теперь:
        //   * connect 15 с — установка соединения;
        //   * recv_response TIMEOUT_FILE (60 с) — ожидание заголовков;
        //   * per_read 30 с — перезапускается на каждом чтении, то есть ловит
        //     зависшее соединение, но не ограничивает общую длительность;
        //   * тело без общего предела — размер файла заранее неизвестен.
        // Для индекса ответ ограничен по размеру, поэтому там общий предел:
        // заголовки 60 с + тело TIMEOUT_INDEX (120 с) = TIMEOUT_TOTAL (180 с).
        let cap = workers.clamp(1, MAX_THREADS);
        let file_config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(3)
            .max_idle_connections(64)
            .max_idle_connections_per_host(MAX_THREADS + 8)
            .max_idle_age(Duration::from_secs(60))
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(TIMEOUT_FILE)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .build();
        let index_config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(3)
            .max_idle_connections(8)
            .max_idle_connections_per_host(4)
            .max_idle_age(Duration::from_secs(60))
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(TIMEOUT_FILE)))
            .timeout_recv_body(Some(Duration::from_secs(TIMEOUT_INDEX)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .build();
        Some(Self {
            host,
            out: out.clone(),
            mirror: out.join("mirror"),
            site_dir: out.join("site"),
            data_dir: out.join("data"),
            limit,
            workers: workers.clamp(1, 64),
            build_threads: 0,
            snapshot: SnapshotMode::Newest,
            fallback_depth: DEFAULT_FALLBACK_DEPTH,
            refresh_days: DEFAULT_REFRESH_DAYS,
            refresh: false,
            since: None,
            watermark: 0,
            index_max_pages: DEFAULT_INDEX_MAX_PAGES,
            index_truncated: false,
            index_expected_pages: 0,
            index_total: 0,
            index_pages: 0,
            include_hosts: Vec::new(),
            limit_skipped: 0,
            rescue_limit: DEFAULT_RESCUE_LIMIT,
            rescue_budget: DEFAULT_RESCUE_BUDGET,
            retry_missing_days: DEFAULT_RETRY_MISSING_DAYS,
            stub_bytes: DEFAULT_STUB_BYTES,
            text_limit: DEFAULT_TEXT_LIMIT,
            text_skipped: AtomicUsize::new(0),
            text_skipped_logged: AtomicUsize::new(0),
            script_left_logged: AtomicUsize::new(0),
            script_left_total: 0,
            rescued: AtomicUsize::new(0),
            shared: Arc::new(Shared {
                agent: ureq::Agent::new_with_config(file_config),
                agent_index: ureq::Agent::new_with_config(index_config),
                match_type: Mutex::new(MatchType::Domain),
                agent_archive: ARCHIVE_PRIMARY.to_string(),
                archive_alt: ARCHIVE_FALLBACK.to_string(),
                archive_switched: AtomicBool::new(false),
                archive_switch_logged: AtomicBool::new(false),
                alt_failures: AtomicUsize::new(0),
                archive_back: AtomicBool::new(false),
                archive_requests: AtomicUsize::new(0),
                mirror: out.join("mirror"),
                staging: out.join("data").join("staging"),
                gate: Gate::new_capped(MIN_THREADS.min(cap), cap),
                cancel: Arc::new(AtomicBool::new(false)),
                counters: Counters::default(),
                paused: Arc::new(AtomicBool::new(false)),
                snapshot: Mutex::new(SnapshotMode::Newest),
                stub_bytes: AtomicUsize::new(DEFAULT_STUB_BYTES),
                fallback_depth: AtomicUsize::new(DEFAULT_FALLBACK_DEPTH),
                refresh: Mutex::new(HashSet::new()),
                no_snapshot: Mutex::new(HashMap::new()),
                snapshots: Mutex::new(HashMap::new()),
                checked_captures: Mutex::new(HashSet::new()),
                types: Mutex::new(TypeCounts::default()),
                cb: std::sync::OnceLock::new(),
                dedup: Mutex::new(HashMap::new()),
                shared_paths: Mutex::new(HashMap::new()),
                pause_until: Mutex::new(Instant::now()),
                rate_nanos: AtomicU64::new(0),
                rate_next: Mutex::new(Instant::now()),
                content_types: Mutex::new(HashMap::new()),
                foreign: AtomicUsize::new(0),
                foreign_logged: AtomicUsize::new(0),
                disk_full_error: Mutex::new(None),
            }),
            started: Instant::now(),
            items: Vec::new(),
            inv_failed: false,
            added_build: 0,
            enc_stats: std::sync::Mutex::new(HashMap::new()),
            enc_total: std::sync::Mutex::new(HashMap::new()),
            foreign_total: 0,
            left_total: 0,
            enc_logged: std::sync::atomic::AtomicUsize::new(0),
            mirror_cache: Mutex::new(None),
            unreadable_seen: Mutex::new(HashSet::new()),
            unreadable_paths: Mutex::new(Vec::new()),
            site_cache: Mutex::new(None),
            pages: AtomicUsize::new(0),
            foreign_built: AtomicUsize::new(0),
            site_files: AtomicUsize::new(0),
            mirror_files: AtomicUsize::new(0),
            ref_targets: Mutex::new(Vec::new()),
            journal: Mutex::new(HashMap::new()),
            write_errors: AtomicUsize::new(0),
            build_gunzipped: AtomicUsize::new(0),
            build_gunzip_failed: AtomicUsize::new(0),
            build_mismatched: AtomicUsize::new(0),
            minifier_built: AtomicUsize::new(0),
        })
    }

    /// Сколько потоков отдаётся сборке и проверке.
    fn thread_count(&self) -> usize {
        if self.build_threads > 0 {
            return self.build_threads.clamp(1, 64);
        }
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 32)
    }

    /// Выполняет работу в пуле потоков заданного размера.
    fn in_pool<R: Send>(&self, work: impl FnOnce() -> R + Send) -> R {
        match rayon::ThreadPoolBuilder::new()
            .num_threads(self.thread_count())
            .build()
        {
            Ok(pool) => pool.install(work),
            Err(_) => work(),
        }
    }

    /// Сколько потоков отдавать сборке и проверке: 0 — по числу ядер.
    pub fn set_build_threads(&mut self, threads: usize) {
        self.build_threads = threads;
    }

    pub fn set_progress_handler(&mut self, cb: impl Fn(&Progress) + Send + Sync + 'static) {
        // Обработчик ставится один раз: Shared создаётся с OnceLock, поэтому
        // пересоздавать его и переносить поля вручную больше не нужно
        // (2.3 архитектурного разбора).
        let _ = self.shared.cb.set(Arc::new(cb));
    }

    /// Ограничение скорости: запросов в секунду (0 — без ограничения).
    pub fn set_rate(&mut self, rate: f64) {
        let nanos = if rate > 0.0 {
            (1_000_000_000.0 / rate) as u64
        } else {
            0
        };
        self.shared.rate_nanos.store(nanos, Ordering::Relaxed);
    }

    #[allow(dead_code)] // публичный API для внешних обвязок
    /// Режим выбора снимка (ФТ-126).
    pub fn set_snapshot(&mut self, mode: SnapshotMode) {
        self.snapshot = mode.clone();
        if let Ok(mut shared) = self.shared.snapshot.lock() {
            *shared = mode;
        }
    }

    /// Глубина добора к более старым снимкам (ФТ-127); 0 — выключить добор.
    pub fn set_fallback_depth(&mut self, depth: usize) {
        self.fallback_depth = depth.min(MAX_FALLBACK_DEPTH);
        self.shared
            .fallback_depth
            .store(self.fallback_depth, Ordering::Relaxed);
    }

    /// Срок свежести снимка для повторного прогона, в днях (ФТ-130).
    pub fn set_refresh_days(&mut self, days: u32) {
        self.refresh_days = days;
    }

    /// Проверить свежесть всех файлов заново (ФТ-130).
    pub fn set_refresh(&mut self, refresh: bool) {
        self.refresh = refresh;
    }

    /// Окно адресов для страниц (ФТ-128).
    pub fn set_since(&mut self, since: Option<String>) {
        self.since = since;
    }

    /// Предел добора по ссылкам (ФТ-128).
    /// Предел страниц обхода индекса (ФТ-149): 0 — без предела.
    pub fn set_index_max_pages(&mut self, pages: usize) {
        self.index_max_pages = pages;
    }

    pub fn set_rescue_limit(&mut self, limit: usize) {
        self.rescue_limit = limit;
    }

    /// Бюджет времени на добор по ссылкам, секунд (0 — без бюджета).
    pub fn set_rescue_budget(&mut self, seconds: u64) {
        self.rescue_budget = seconds;
    }

    /// Через сколько дней повторять адреса без пригодного снимка (0 — всегда).
    pub fn set_retry_missing_days(&mut self, days: u32) {
        self.retry_missing_days = days;
    }

    /// Порог «пустой страницы» (ФТ-127).
    pub fn set_stub_bytes(&mut self, bytes: usize) {
        self.stub_bytes = bytes;
        self.shared.stub_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Порог размера текстового файла для переписывания ссылок (ФТ-142, 0 — без предела).
    pub fn set_text_limit(&mut self, bytes: usize) {
        self.text_limit = bytes;
    }

    /// Добавить дополнительный хост/поддомен в копию (`--include-host`, Д-142).
    pub fn set_include_hosts(&mut self, hosts: Vec<String>) {
        self.include_hosts = hosts
            .into_iter()
            .filter_map(|h| sanitize_site(&h).map(|(host, _)| host))
            .collect();
    }

    /// Признак паузы: общий для ядра и интерфейса. В консольной сборке паузы нет.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn pause_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.paused)
    }

    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.cancel)
    }

    #[allow(dead_code)] // публичный API: используется тестами и внешними вызовами
    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }

    fn emit(&self, stage: &'static str, overall: f32, text: &str, _force: bool) {
        let Some(cb) = self.shared.cb.get() else {
            return;
        };
        let counters = &self.shared.counters;
        let done = counters.done.load(Ordering::Relaxed);
        let total = self.items.len();
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);
        let bps = *counters.bps.lock().unwrap();
        let eta = if done > 0 && total > done {
            ((total - done) as f64 / (done as f64 / elapsed)) as u64
        } else {
            0
        };
        let types = self.shared.types.lock().unwrap().as_array();
        cb(&Progress {
            stage,
            overall,
            text: text.to_string(),
            done,
            total,
            ok: counters.ok.load(Ordering::Relaxed),
            missing: counters.missing.load(Ordering::Relaxed),
            errors: counters.errors.load(Ordering::Relaxed),
            bytes: counters.bytes.load(Ordering::Relaxed),
            bps,
            files_per_sec: (done.saturating_sub(counters.baseline.load(Ordering::Relaxed)) as f64
                / elapsed) as f32,
            pause: self.shared.pause_left(),
            threads: self.shared.gate.limit(),
            eta,
            types,
        });
    }

    // ------------------------------------------------------------ run
    /// Остановка пользователем — не ошибка: она возвращается отдельным значением,
    /// чтобы интерфейс и командная строка показали «остановлено», а не сбой.
    fn ensure_not_cancelled(&self) -> Result<(), String> {
        if self.shared.cancel.load(Ordering::Relaxed) {
            Err("cancelled".to_string())
        } else {
            Ok(())
        }
    }

    fn open_workspace(&self) -> Result<fs::File, String> {
        // Д-106: длина проверяется до обращения к сети, иначе пользователь узнает
        // о ней системным текстом в середине работы. Считается полный путь файла:
        // имя внутри копии добавляет до 160 символов.
        let probe = self
            .mirror
            .join("index.html")
            .to_string_lossy()
            .into_owned();
        let length = if cfg!(windows) {
            probe.chars().count()
        } else {
            probe.len()
        };
        let budget = path_budget();
        if length > budget {
            return Err(crate::tr::pick(
                format!(
                    "путь вывода слишком длинный: {length} при пределе {budget}; сократите --out"
                ),
                format!(
                    "output path is too long: {length} with a limit of {budget}; shorten --out"
                ),
            ));
        }
        fs::create_dir_all(long_path(&self.out)).map_err(|e| explain_io_error(&e))?;
        // Временные файлы прошлых прогонов: при прерывании они остаются (Д-16).
        let output_lock = lock_output(&self.out).map_err(|err| {
            crate::tr::pick(
                format!("не удалось занять папку вывода: {err}"),
                format!("could not lock the output folder: {err}"),
            )
        })?;
        workspace::claim(self)?;
        Ok(output_lock)
    }

    pub fn run(&mut self) -> Result<Outcome, RunError> {
        let _lock = self.open_workspace().stage(RunError::Workspace)?;
        let publication = publication::Publication::new(self);
        publication
            .recover()
            .map_err(|e| RunError::Publication(explain_io_error(&e)))?;
        let removed = self.cleanup_temp();
        if removed > 0 {
            self.shared.log(crate::tr::pick(
                format!("уборка: удалено временных файлов {removed}"),
                format!("cleanup: removed {removed} temporary files"),
            ));
        }
        self.load_content_types();
        self.load_snapshots();
        self.inventory().stage(RunError::Inventory)?;
        self.ensure_not_cancelled().stage(RunError::Build)?;
        self.check_space().stage(RunError::Workspace)?;
        self.download().stage(RunError::Download)?;
        // Инвентарь переписывается после загрузки: только теперь известно, какие
        // адреса получили файл ссылкой (ФТ-146).
        self.write_inventory(&self.items)
            .stage(RunError::Inventory)?;
        self.ensure_not_cancelled().stage(RunError::Build)?;
        publication.prepare(self).stage(RunError::Publication)?;
        let live = std::mem::replace(&mut self.site_dir, publication.next(0));
        let result = self.build_candidate();
        self.site_dir = live;
        *self.site_cache.lock().unwrap() = None;
        let (stats, build) = result?;
        self.ensure_not_cancelled().stage(RunError::Build)?;
        publication
            .commit()
            .map_err(|e| RunError::Publication(explain_io_error(&e)))?;
        let report = self.out.join("report.html");
        Ok(self.finish(stats, build, report))
    }

    fn build_candidate(&mut self) -> Result<(Stats, BuildSummary), RunError> {
        let mut build = self.build().stage(RunError::Build)?;
        self.flush_build_counters();
        self.save_snapshots();
        self.ensure_not_cancelled().stage(RunError::Build)?;
        let mut stats = self.verify();
        self.ensure_not_cancelled().stage(RunError::Build)?;
        // Добор по ссылкам: цели, которых нет в копии, догружаются из архива (ФТ-128).
        let broken = self.broken_keys();
        // Если в этом прогоне ничего нового не получено, добор повторил бы тот же
        // неудачный набор запросов: пропускаем и говорим об этом.
        let fresh = self
            .shared
            .counters
            .ok
            .load(Ordering::Relaxed)
            .saturating_sub(self.shared.counters.baseline.load(Ordering::Relaxed));
        let rescued = if fresh == 0 && !broken.is_empty() {
            self.shared.log(crate::tr::pick(
                format!("rescue:skip — копия не менялась, битых {}", broken.len()),
                format!("rescue:skip — nothing new, broken {}", broken.len()),
            ));
            0
        } else {
            self.rescue(&broken)
        };
        if rescued > 0 {
            self.rescued.store(rescued, Ordering::Relaxed);
            // В отчёте и в итоге — адреса, добранные на этапе сборки (ФТ-155).
            self.added_build = rescued;
            self.shared.log(crate::tr::pick(
                format!("rescue:ok:{rescued} — добрано по ссылкам, пересобираю"),
                format!("rescue:ok:{rescued} — rescued by links, rebuilding"),
            ));
            *self.mirror_cache.lock().unwrap() = None;
            self.mirror_files.store(0, Ordering::Relaxed);
            // Пересобираем только страницы, которые ссылались на добранное:
            // полная сборка на большой копии стоила бы минуты без пользы.
            let keys: HashSet<String> = broken.iter().cloned().collect();
            let pages = self.pages_for(&keys);
            if pages.is_empty() {
                build = self.build().stage(RunError::Build)?;
            } else {
                self.shared.log(crate::tr::pick(
                    format!("пересборка затронутых страниц: {}", pages.len()),
                    format!("rebuilding affected pages: {}", pages.len()),
                ));
                build = self.build_dirty(Some(&pages)).stage(RunError::Build)?;
            }
            self.flush_build_counters();
            self.save_snapshots();
            self.ensure_not_cancelled().stage(RunError::Build)?;
            stats = self.verify();
            self.ensure_not_cancelled().stage(RunError::Build)?;
        }
        self.report(stats).stage(RunError::Report)?;
        Ok((stats, build))
    }

    fn finish(&self, stats: Stats, build: BuildSummary, report: PathBuf) -> Outcome {
        self.emit("report", 100.0, crate::tr::t("готово", "done"), true);
        let mut types = [0usize; 8];
        for (i, (_, ok, total)) in self
            .shared
            .types
            .lock()
            .unwrap()
            .as_array()
            .iter()
            .enumerate()
        {
            types[i * 2] = *ok;
            types[i * 2 + 1] = *total;
        }
        Outcome {
            build,
            ok: self.shared.counters.ok.load(Ordering::Relaxed),
            total: self.items.len(),
            report,
            site: self.site_dir.clone(),
            stats,
            types,
            site_files: self.site_files.load(Ordering::Relaxed),
            mirror_files: self.mirror_files.load(Ordering::Relaxed),
            unique_paths: self
                .items
                .iter()
                .map(|i| i.path.as_str())
                .collect::<HashSet<&str>>()
                .len(),
            fallbacks: self.shared.counters.fallbacks.load(Ordering::Relaxed),
            collisions: self.shared.counters.collisions.load(Ordering::Relaxed),
            rescued: self.rescued.load(Ordering::Relaxed),
            shared: self.shared.counters.shared.load(Ordering::Relaxed),
            left: self.left_total + self.shared.counters.left.load(Ordering::Relaxed),
            index_total: self.index_total,
            index_pages: self.index_pages,
            index_truncated: self.index_truncated,
            index_failed: self.inv_failed,
            added_live: self.shared.counters.added_live.load(Ordering::Relaxed),
            added_build: self.added_build,
            oldest: self.snapshot_range().0,
            newest: self.snapshot_range().1,
            unreadable: self.shared.counters.unreadable.load(Ordering::Relaxed),
            archive: self.shared.archive_scheme().to_string(),
            archive_requests: self.shared.archive_requests(),
        }
    }
}

/// Подробные сообщения о кодировках — только в CLI (в GUI журнал короткий).
fn console_verbose() -> bool {
    std::env::var("SR_QUIET").is_err()
}

/// Экранирование для JSON-строк инвентаря и CLI-итога.
pub(crate) fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Размер в человекочитаемом виде для сообщений о ходе индексации.
fn size_text(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 {
        crate::tr::pick(format!("{kb:.0} КБ"), format!("{kb:.0} KB"))
    } else {
        crate::tr::pick(
            format!("{:.1} МБ", kb / 1024.0),
            format!("{:.1} MB", kb / 1024.0),
        )
    }
}

/// Формат журнала сборки. Меняется, когда меняется смысл записей.
const JOURNAL_FORMAT: u32 = 2;

/// Префикс длинного пути Windows.
pub(crate) fn long_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if cfg!(windows) && path.is_absolute() && !text.starts_with(r"\\?\") {
        let win = text.replace('/', r"\");
        // Сетевой путь требует своей формы: \\?\UNC\server\share, иначе из сетевого пути получалось \\?\\\server и операции с файлами молча не работали.
        if let Some(rest) = win.strip_prefix(r"\\") {
            return PathBuf::from(format!(r"\\?\UNC\{rest}"));
        }
        PathBuf::from(format!(r"\\?\{win}"))
    } else {
        path.to_path_buf()
    }
}

/// Путь для показа человеку: без служебного префикса длинных путей.
///
/// `long_path` добавляет `\\?\`, и без этой очистки префикс попадал бы в
/// консоль, отчёт и журнал.
pub fn show_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod build_tests;
