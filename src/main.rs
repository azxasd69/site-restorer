//! Site Restorer (Rust): разбор адреса, ядро (CDX + загрузка + сборка), нативный GUI и CLI.
//!
//! GUI-сборка — приложение подсистемы windows: без консольного окна при запуске
//! двойным щелчком. Сборка только-CLI (`--no-default-features`) остаётся
//! консольной, поэтому вывод `--cli` и `--version` работает как обычно.
#![cfg_attr(
    all(windows, not(debug_assertions), feature = "gui"),
    windows_subsystem = "windows"
)]

#[cfg(feature = "gui")]
mod app;
#[cfg(feature = "gui")]
mod clip;
mod clock;
mod core;
mod crash;
mod encoding;
#[cfg(feature = "gui")]
mod i18n;
#[cfg_attr(not(test), allow(dead_code))]
mod isa;
#[cfg(feature = "gui")]
mod links;
mod paths;
#[cfg(feature = "gui")]
mod pick;
mod puny;
mod sanitize;
mod serve;
mod settings;
mod tr;

/// Версия берётся из Cargo.toml.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

use core::{Engine, Progress, SnapshotMode};
use std::path::PathBuf;

/// В GUI-сборке подсистема windows, поэтому консоли у процесса нет. Если
/// пользователь всё же запустил `--cli`/`--version` из терминала, подключаемся
/// к консоли родителя: иначе вывод молча пропадёт.
#[cfg(windows)]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sec: *mut std::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn SetStdHandle(kind: u32, handle: *mut std::ffi::c_void) -> i32;
        fn GetStdHandle(kind: u32) -> *mut std::ffi::c_void;
        fn GetFileType(handle: *mut std::ffi::c_void) -> u32;
    }
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;

    // SAFETY: вызовы WinAPI без предварительных условий; результат проверяется.
    unsafe {
        // Вывод уже перенаправлен в файл или пайп — не трогаем, иначе сломаем
        // скрипты и CI, которые читают stdout.
        let current = GetStdHandle(STD_OUTPUT_HANDLE);
        if !current.is_null() && current as isize != -1 {
            match GetFileType(current) {
                1 | 3 => return, // FILE_TYPE_DISK | FILE_TYPE_PIPE
                _ => {}
            }
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return; // нет родительской консоли — молча работаем дальше
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let handle = CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if handle as isize == -1 {
            return;
        }
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        SetStdHandle(STD_ERROR_HANDLE, handle);
    }
}

/// Консоль Windows по умолчанию использует кодовую страницу OEM (866 в русской
/// системе), а мы пишем UTF-8. Переключаем консоль на UTF-8, иначе в cmd.exe и
/// PowerShell 5.1 пользователь видит кракозябры.
#[cfg(windows)]
fn ensure_console_utf8() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleOutputCP(code_page: u32) -> i32;
        fn SetConsoleCP(code_page: u32) -> i32;
    }
    const CP_UTF8: u32 = 65001;
    // SAFETY: меняем кодовую страницу текущей консоли; при её отсутствии вызов
    // просто возвращает 0.
    unsafe {
        SetConsoleOutputCP(CP_UTF8);
        SetConsoleCP(CP_UTF8);
    }
}

/// Сообщение об ошибке отдельным окном: у GUI-сборки нет консоли, иначе
/// пользователь видит только «ничего не произошло».
#[cfg(all(windows, feature = "gui"))]
fn message_box(text: &str) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            flags: u32,
        ) -> i32;
    }
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let body = wide(text);
    let caption = wide("Site Restorer");
    const MB_ICONERROR: u32 = 0x10;
    // SAFETY: указатели на нуль-терминированные строки живут до конца вызова.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            body.as_ptr(),
            caption.as_ptr(),
            MB_ICONERROR,
        );
    }
}

#[cfg(not(all(windows, feature = "gui")))]
#[allow(dead_code)] // нужна только GUI-сборке
fn message_box(text: &str) {
    eprintln!("{text}");
}

#[cfg(not(windows))]
fn ensure_console_utf8() {}

#[cfg(not(windows))]
fn attach_parent_console() {}

/// Инициализация COM в режиме apartment-threaded (идемпотентна, ошибки не критичны).
#[cfg(all(windows, feature = "gui"))]
unsafe fn init_com() {
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleInitialize(reserved: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: вызов до старта оконного цикла, на главном потоке.
    let _ = unsafe { OleInitialize(std::ptr::null_mut()) };
}

/// Есть ли графический сеанс: нужен для понятного сообщения до открытия окна (Д-13).
/// На Linux без `DISPLAY` и `WAYLAND_DISPLAY` окно не откроется, и об этом лучше сказать сразу.
#[cfg(all(feature = "gui", unix))]
fn graphics_available() -> bool {
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    !display.trim().is_empty() || !wayland.trim().is_empty()
}

#[cfg(all(feature = "gui", not(unix)))]
fn graphics_available() -> bool {
    true
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Д-95: след паники ставится до всего остального. При `panic = "abort"`
    // паника убивает процесс без разбора, и без хука от неё не остаётся ничего.
    crash::install(crash::resolve_install_path(&args));
    let console_mode = args
        .iter()
        .any(|a| a == "--cli" || a == "--serve" || a == "--version" || a == "-V");
    if console_mode || !cfg!(feature = "gui") {
        attach_parent_console();
        ensure_console_utf8();
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("site-restorer {APP_VERSION}");
        // ФТ-156: с --verbose печатаем возможности процессора — по этой строке
        // разбирается обращение «у меня вылетело» на чужой машине.
        if args.iter().any(|a| a == "--verbose" || a == "-v") {
            println!("CPU: {}", isa::describe());
        }
        return;
    }
    if args.iter().any(|a| a == "--serve") {
        std::process::exit(serve_cli(&args));
    }
    if args.iter().any(|a| a == "--cli") {
        std::process::exit(cli(&args));
    }

    #[cfg(feature = "gui")]
    {
        // Д-13: до открытия окна проверяем, есть ли графический сеанс. Без него
        // окно не откроется, а сообщение об этом должно называть пакеты и консоль.
        if !graphics_available() {
            let cli = cli_build_name();
            let text = if std::env::var("SR_LANG").as_deref() == Ok("en") {
                format!(
                    "No graphics session found (DISPLAY and WAYLAND_DISPLAY are empty).\n\nInstall the graphics libraries: libgl1 libegl1 libxkbcommon-x11-0 libwayland-client0 (Debian/Ubuntu) or mesa-libGL libxkbcommon wayland (Fedora).\nOr use the command-line build: {cli} --cli --site <address>"
                )
            } else {
                format!(
                    "Графический сеанс не найден (переменные DISPLAY и WAYLAND_DISPLAY пусты).\n\nУстановите библиотеки графики: libgl1 libegl1 libxkbcommon-x11-0 libwayland-client0 (Debian/Ubuntu) или mesa-libGL libxkbcommon wayland (Fedora).\nЛибо используйте консольную сборку: {cli} --cli --site <адрес>"
                )
            };
            eprintln!("{text}");
            message_box(&text);
            std::process::exit(3);
        }
        // COM нужен до создания окна: без него чтение буфера обмена, которым
        // владеет другой процесс (браузер, блокнот), возвращает пустоту —
        // Ctrl+V «не работает», хотя копирование внутри окна работает.
        #[cfg(windows)]
        unsafe {
            init_com();
        }
        let lang = if std::env::var("SR_LANG").as_deref() == Ok("en") {
            i18n::Lang::En
        } else {
            i18n::Lang::Ru
        };
        let title = links::window_title(lang);
        let options = eframe::NativeOptions {
            renderer: eframe::Renderer::Glow,
            // На Windows вставку и копирование ведём сами (см. src/clip.rs):
            // встроенный путь иногда не видит буфер другого процесса.
            clipboard_shortcuts: !cfg!(windows),
            persist_window: false,
            viewport: eframe::egui::ViewportBuilder::default()
                .with_inner_size([900.0, 660.0])
                .with_min_inner_size([760.0, 560.0])
                .with_icon(window_icon())
                .with_title(title),
            ..Default::default()
        };
        let run = eframe::run_native(
            "site-restorer",
            options,
            Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
        );
        if let Err(err) = run {
            eprintln!("не удалось открыть окно: {err}");
            let cli = cli_build_name();
            let text = if std::env::var("SR_LANG").as_deref() == Ok("en") {
                format!(
                    "Cannot open the window.\n\n{err}\n\nThe graphics driver does not provide OpenGL 2.0+ (typical for virtual machines and remote sessions).\nUse the command-line build: {cli} --cli --site <address>"
                )
            } else {
                format!(
                    "Не удалось открыть окно.\n\n{err}\n\nВидеодрайвер не предоставляет OpenGL 2.0+ (обычное дело в виртуальных машинах и удалённых сеансах).\nПроверьте пакеты графики: libgl1 libegl1 libxkbcommon-x11-0 libwayland-client0.\nВоспользуйтесь консольной сборкой: {cli} --cli --site <адрес>"
                )
            };
            message_box(&text);
            std::process::exit(3);
        }
    }

    #[cfg(not(feature = "gui"))]
    {
        eprintln!("эта сборка собрана без GUI: используйте --cli --site <адрес>");
        std::process::exit(2);
    }
}

/// Разбор закончен: поля заполнены и проверены (Д-96). `Debug` нужен тестам,
/// которые печатают удачный разбор при неожиданной ошибке.
#[derive(Debug)]
struct Args {
    site: String,
    out: PathBuf,
    limit: usize,
    workers: usize,
    /// Сколько потоков отдавать сборке копии; 0 — по числу ядер.
    threads: usize,
    rate: f64,
    lang: String,
    /// Режим выбора снимка: newest (по умолчанию), oldest или дата (ФТ-126).
    snapshot: String,
    /// Дата снимка для режима «на дату» (ФТ-126).
    as_of: String,
    /// Сколько более старых снимков пробовать (ФТ-127).
    fallback_depth: Option<usize>,
    /// Срок свежести снимка в днях (ФТ-130).
    refresh_days: Option<u32>,
    /// Проверить свежесть всех файлов (ФТ-130).
    refresh: bool,
    /// Окно адресов для страниц (ФТ-128).
    since: String,
    /// Предел добора по ссылкам (ФТ-128).
    rescue_limit: Option<usize>,
    index_max_pages: Option<usize>,
    /// Бюджет времени на добор, секунд (ФТ-128).
    rescue_budget: Option<u64>,
    /// Через сколько дней повторять адреса без снимка (ФТ-135).
    retry_missing_days: Option<u32>,
    /// Порог «пустой страницы» (ФТ-127).
    stub_bytes: Option<usize>,
    /// Предел размера текстового файла для переписывания ссылок (ФТ-142).
    text_limit: Option<usize>,
    /// Папка для встроенного сервера копии (Д-49, ФТ-141).
    serve: Option<PathBuf>,
    /// Порт встроенного сервера (`0` — случайный свободный).
    port: u16,
    /// Дополнительные хосты/поддомены (`--include-host`, Д-142).
    include_hosts: Vec<String>,
}

/// Ошибка разбора аргументов: готовый текст для человека (Д-96).
type ArgError = String;

/// Язык сообщений об ошибке известен до разбора: `--lang en` или `SR_LANG`.
fn error_is_english(args: &[String]) -> bool {
    args.windows(2).any(|w| w[0] == "--lang" && w[1] == "en")
        || std::env::var("SR_LANG").as_deref() == Ok("en")
}

/// Значение флага отдельной функцией (Д-96).
///
/// Раньше значение бралось как `args.get(i + 1)` без проверки: `--limit abc`
/// молча превращался в 0 («без лимита») и запускал полный прогон, а флаг без
/// значения давал пустую строку. Ошибка разбора останавливает прогон до сети.
fn arg_text(args: &[String], i: usize, flag: &str, en: bool) -> Result<String, ArgError> {
    match args.get(i + 1) {
        Some(value) if !value.starts_with('-') || value.parse::<f64>().is_ok() => Ok(value.clone()),
        _ => Err(if en {
            format!("{flag}: no value")
        } else {
            format!("{flag}: нет значения")
        }),
    }
}

/// Числовое значение флага: текст вместо числа — ошибка, а не значение по умолчанию.
fn arg_num<T: std::str::FromStr>(
    args: &[String],
    i: usize,
    flag: &str,
    en: bool,
) -> Result<T, ArgError> {
    let raw = arg_text(args, i, flag, en)?;
    raw.parse::<T>().map_err(|_| {
        if en {
            format!("{flag}: a number is expected, got {raw:?}")
        } else {
            format!("{flag}: ожидается число, получено {raw:?}")
        }
    })
}

/// Проверка диапазона: границы известны из требований (Д-96) и проверяются
/// до запуска прогона, чтобы не узнать о них через десять минут работы.
fn arg_range<T: PartialOrd + std::fmt::Display>(
    value: T,
    flag: &str,
    low: T,
    high: T,
    en: bool,
) -> Result<T, ArgError> {
    if value < low || value > high {
        return Err(if en {
            format!("{flag}: {value} is out of range {low}..={high}")
        } else {
            format!("{flag}: {value} вне диапазона {low}..={high}")
        });
    }
    Ok(value)
}

fn parse_args(args: &[String]) -> Result<Args, ArgError> {
    let en = error_is_english(args);
    let mut parsed = Args {
        site: String::new(),
        out: PathBuf::from("SiteRestore/site"),
        limit: 0,
        // Число потоков по умолчанию живёт в ядре: один источник истины.
        workers: crate::core::DEFAULT_WORKERS,
        threads: 0,
        rate: 0.0,
        lang: "ru".to_string(),
        snapshot: "newest".to_string(),
        as_of: String::new(),
        fallback_depth: None,
        refresh_days: None,
        refresh: false,
        since: String::new(),
        rescue_limit: None,
        index_max_pages: None,
        rescue_budget: None,
        retry_missing_days: None,
        stub_bytes: None,
        text_limit: None,
        serve: None,
        port: 0,
        include_hosts: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--site" => {
                parsed.site = arg_text(args, i, "--site", en)?;
                i += 2;
            }
            "--out" => {
                parsed.out = PathBuf::from(arg_text(args, i, "--out", en)?);
                i += 2;
            }
            "--limit" => {
                // 0 — явное «без лимита», любое другое число — предел (ФТ-111).
                parsed.limit = arg_num(args, i, "--limit", en)?;
                i += 2;
            }
            "--workers" => {
                let value: usize = arg_num(args, i, "--workers", en)?;
                parsed.workers = arg_range(value, "--workers", 1, 64, en)?;
                i += 2;
            }
            "--threads" => {
                // 0 — по числу ядер; больше 256 потоков сборки смысла не имеет.
                let value: usize = arg_num(args, i, "--threads", en)?;
                parsed.threads = arg_range(value, "--threads", 0, 256, en)?;
                i += 2;
            }
            "--lang" => {
                parsed.lang = arg_text(args, i, "--lang", en)?;
                i += 2;
            }
            "--rate" => {
                let value: f64 = arg_num(args, i, "--rate", en)?;
                if !value.is_finite() || value < 0.0 {
                    return Err(if en {
                        format!("--rate: {value} is not a pause in seconds")
                    } else {
                        format!("--rate: {value} — это не пауза в секундах")
                    });
                }
                parsed.rate = value;
                i += 2;
            }
            "--snapshot" => {
                parsed.snapshot = arg_text(args, i, "--snapshot", en)?;
                i += 2;
            }
            "--as-of" => {
                parsed.as_of = arg_text(args, i, "--as-of", en)?;
                i += 2;
            }
            "--fallback-depth" => {
                parsed.fallback_depth = Some(arg_num(args, i, "--fallback-depth", en)?);
                i += 2;
            }
            "--refresh-days" => {
                let value: u32 = arg_num(args, i, "--refresh-days", en)?;
                parsed.refresh_days = Some(arg_range(value, "--refresh-days", 0, 3650, en)?);
                i += 2;
            }
            "--refresh" => {
                parsed.refresh = true;
                i += 1;
            }
            "--since" => {
                parsed.since = arg_text(args, i, "--since", en)?;
                i += 2;
            }
            "--index-max-pages" => {
                parsed.index_max_pages = Some(arg_num(args, i, "--index-max-pages", en)?);
                i += 2;
            }
            "--rescue-limit" => {
                parsed.rescue_limit = Some(arg_num(args, i, "--rescue-limit", en)?);
                i += 2;
            }
            "--rescue-budget" => {
                parsed.rescue_budget = Some(arg_num(args, i, "--rescue-budget", en)?);
                i += 2;
            }
            "--retry-missing" => {
                let value: u32 = arg_num(args, i, "--retry-missing", en)?;
                parsed.retry_missing_days = Some(arg_range(value, "--retry-missing", 0, 3650, en)?);
                i += 2;
            }
            "--stub-bytes" => {
                parsed.stub_bytes = Some(arg_num(args, i, "--stub-bytes", en)?);
                i += 2;
            }
            "--text-limit" => {
                parsed.text_limit = Some(arg_num(args, i, "--text-limit", en)?);
                i += 2;
            }
            "--serve" => {
                // Поддерживаются и `--serve <папка>`, и `--serve --out <папка>`.
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                {
                    parsed.serve = Some(PathBuf::from(next));
                    i += 2;
                } else {
                    parsed.serve = Some(PathBuf::new());
                    i += 1;
                }
            }
            "--port" => {
                let value: u32 = arg_num(args, i, "--port", en)?;
                let value = arg_range(value, "--port", 0, 65535, en)?;
                parsed.port = value as u16;
                i += 2;
            }
            "--include-host" => {
                parsed
                    .include_hosts
                    .push(arg_text(args, i, "--include-host", en)?);
                i += 2;
            }
            // Служебные флаги разбираются до запуска, в настройки они не попадают
            // и неизвестными не считаются.
            "--cli" | "--version" | "-V" | "--help" | "-h" | "--verbose" | "-v" => i += 1,
            other => {
                // Опечатка в имени флага или форма `--flag=value` не должны запускать
                // полный прогон с параметрами по умолчанию (Р3-6).
                if other.starts_with('-') {
                    if let Some((flag, _)) = other.split_once('=') {
                        return Err(if en {
                            format!("use a space instead of `=`: {flag} <value>")
                        } else {
                            format!("передайте значение через пробел вместо `=`: {flag} <значение>")
                        });
                    }
                    return Err(if en {
                        format!("unknown argument: {other}")
                    } else {
                        format!("неизвестный аргумент: {other}")
                    });
                }
                i += 1;
            }
        }
    }
    Ok(parsed)
}

fn cli(args: &[String]) -> i32 {
    // Д-96: кривой аргумент — это ошибка запуска (код 2), а не повод молча
    // подставить значение по умолчанию и пойти в архив.
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    // Язык действует и на окно, и на сообщения ядра/CLI.
    let english = parsed.lang == "en" || std::env::var("SR_LANG").as_deref() == Ok("en");
    tr::set_english(english);
    if english {
        // SAFETY: до запуска потоков, окружение больше не меняется.
        unsafe { std::env::set_var("SR_LANG", "en") };
    }
    if parsed.site.is_empty() {
        eprintln!(
            "{}",
            tr::t(
                "использование: site-restorer --cli --site <адрес> [--out <папка>] [--workers N] [--threads N] [--rate N] [--limit N] [--index-max-pages N] [--include-host <домен>]\n  снимки: [--snapshot newest|oldest|<дата>] [--as-of ГГГГ[-ММ[-ДД]]] [--fallback-depth N] [--refresh-days N] [--refresh] [--since ГГГГ[-ММ]] [--rescue-limit N] [--rescue-budget N] [--stub-bytes N] [--text-limit N]\n  сервер: site-restorer --serve <папка> [--port N]",
                "usage: site-restorer --cli --site <address> [--out <folder>] [--workers N] [--threads N] [--rate N] [--limit N] [--index-max-pages N] [--include-host <host>]\n  snapshots: [--snapshot newest|oldest|<date>] [--as-of YYYY[-MM[-DD]]] [--fallback-depth N] [--refresh-days N] [--refresh] [--since YYYY[-MM]] [--rescue-limit N] [--rescue-budget N] [--stub-bytes N] [--text-limit N]\n  server: site-restorer --serve <folder> [--port N]",
            )
        );
        return 2;
    }
    let Some(mut engine) = Engine::new(&parsed.site, &parsed.out, parsed.workers, parsed.limit)
    else {
        eprintln!(
            "{}",
            tr::pick(
                format!("не разобрал адрес: {:?}", parsed.site),
                format!("cannot parse address: {:?}", parsed.site),
            )
        );
        return 2;
    };

    engine.set_rate(parsed.rate);
    engine.set_build_threads(parsed.threads);
    // Режим снимка: по умолчанию самый свежий; oldets и дата — для воспроизводимости (ФТ-126).
    let snapshot_text = if parsed.as_of.trim().is_empty() {
        parsed.snapshot.clone()
    } else {
        parsed.as_of.clone()
    };
    match SnapshotMode::parse(&snapshot_text) {
        Some(mode) => engine.set_snapshot(mode),
        None => {
            eprintln!(
                "{}",
                tr::pick(
                    format!("не разобрал режим снимка: {:?}", snapshot_text),
                    format!("cannot parse snapshot mode: {:?}", snapshot_text),
                )
            );
            return 2;
        }
    }
    if let Some(depth) = parsed.fallback_depth {
        engine.set_fallback_depth(depth);
    }
    if let Some(days) = parsed.refresh_days {
        engine.set_refresh_days(days);
    }
    if parsed.refresh {
        engine.set_refresh(true);
    }
    if !parsed.since.trim().is_empty() {
        let Some(bound) = crate::core::parse_stamp_input(&parsed.since) else {
            eprintln!(
                "{}",
                tr::pick(
                    format!("не разобрал дату окна: {:?}", parsed.since),
                    format!("cannot parse the window date: {:?}", parsed.since),
                )
            );
            return 2;
        };
        engine.set_since(Some(bound));
    }
    if let Some(pages) = parsed.index_max_pages {
        engine.set_index_max_pages(pages);
    }
    if let Some(limit) = parsed.rescue_limit {
        engine.set_rescue_limit(limit);
    }
    if let Some(seconds) = parsed.rescue_budget {
        engine.set_rescue_budget(seconds);
    }
    if let Some(days) = parsed.retry_missing_days {
        engine.set_retry_missing_days(days);
    }
    if let Some(bytes) = parsed.stub_bytes {
        engine.set_stub_bytes(bytes);
    }
    if let Some(bytes) = parsed.text_limit {
        engine.set_text_limit(bytes);
    }
    if !parsed.include_hosts.is_empty() {
        engine.set_include_hosts(parsed.include_hosts.clone());
    }
    engine.set_progress_handler(|p: &Progress| match p.stage {
        "log" => println!("{}", p.text),
        "download" => {
            if p.done.is_multiple_of(5) || p.done == p.total {
                let eta = if p.eta > 0 {
                    format!(" ~{} с", p.eta)
                } else {
                    String::new()
                };
                let pause = if p.pause > 0 {
                    tr::pick(format!(" пауза {} с", p.pause), format!(" pause {}s", p.pause))
                } else {
                    String::new()
                };
                println!(
                    "{}",
                    tr::pick(
                        format!(
                            "[{:5.1}%] {}  {} | {:.0} КБ/с файлов/с={:.1} потоков={} ok={} нет={} ошибок={} {:.1} МБ{}{}",
                            p.overall,
                            p.stage,
                            p.text,
                            p.bps / 1024.0,
                            p.files_per_sec,
                            p.threads,
                            p.ok,
                            p.missing,
                            p.errors,
                            p.bytes as f64 / 1_048_576.0,
                            eta,
                            pause
                        ),
                        format!(
                            "[{:5.1}%] {}  {} | {:.0} KB/s files/s={:.1} threads={} ok={} missing={} errors={} {:.1} MB{}{}",
                            p.overall,
                            p.stage,
                            p.text,
                            p.bps / 1024.0,
                            p.files_per_sec,
                            p.threads,
                            p.ok,
                            p.missing,
                            p.errors,
                            p.bytes as f64 / 1_048_576.0,
                            eta,
                            pause
                        ),
                    )
                );
                if p.done == p.total && p.total > 0 {
                    let names: Vec<String> = p
                        .types
                        .iter()
                        .map(|(name, ok, total)| format!("{name} {ok}/{total}"))
                        .collect();
                    println!("{}", tr::pick(format!("  готово по типам: {}", names.join(", ")), format!("  done by type: {}", names.join(", "))));
                }
            }
        }
        _ => {
            if !p.text.is_empty() {
                println!("[{:5.1}%] {}  {}", p.overall, p.stage, p.text);
                // При перенаправлении вывода в файл строка должна быть видна сразу:
                // без сброса буфера журнал читается рывками или только в конце (ОШ-4).
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
        }
    });

    match engine.run() {
        Ok(outcome) => {
            println!(
                "{}",
                tr::pick(
                    format!(
                        "ИТОГ: скачано {} из {} адресов, файлов в копии {}, страниц {}, ссылок {}, битых {}",
                        outcome.ok,
                        outcome.total,
                        outcome.site_files,
                        outcome.stats.pages,
                        outcome.stats.refs,
                        outcome.stats.broken
                    ),
                    format!(
                        "RESULT: downloaded {} of {} addresses, files in copy {}, pages {}, links {}, broken {}",
                        outcome.ok,
                        outcome.total,
                        outcome.site_files,
                        outcome.stats.pages,
                        outcome.stats.refs,
                        outcome.stats.broken
                    ),
                )
            );
            let (html, code, img, other) = (
                outcome.types[0],
                outcome.types[2],
                outcome.types[4],
                outcome.types[6],
            );
            let totals = (
                outcome.types[1],
                outcome.types[3],
                outcome.types[5],
                outcome.types[7],
            );
            println!(
                "{}",
                tr::pick(
                    format!(
                        "типы: HTML {html}/{}, CSS-JS {code}/{}, IMG {img}/{}, прочее {other}/{}",
                        totals.0, totals.1, totals.2, totals.3
                    ),
                    format!(
                        "types: HTML {html}/{}, CSS-JS {code}/{}, IMG {img}/{}, other {other}/{}",
                        totals.0, totals.1, totals.2, totals.3
                    ),
                )
            );
            println!(
                "{}",
                tr::pick(
                    format!(
                        "снимки: {} — {} (добор {}, без снимка {}, перезаписей {}, по ссылкам {})",
                        outcome.oldest,
                        outcome.newest,
                        outcome.fallbacks,
                        outcome
                            .total
                            .saturating_sub(outcome.ok)
                            .min(outcome.fallbacks),
                        outcome.collisions,
                        outcome.rescued
                    ),
                    format!(
                        "snapshots: {} — {} (fallbacks {}, no snapshot {}, collisions {}, rescued {})",
                        outcome.oldest,
                        outcome.newest,
                        outcome.fallbacks,
                        outcome
                            .total
                            .saturating_sub(outcome.ok)
                            .min(outcome.fallbacks),
                        outcome.collisions,
                        outcome.rescued
                    )
                )
            );
            println!(
                "{}",
                tr::pick(
                    format!("копия:  {}", crate::core::show_path(&outcome.site)),
                    format!("copy:   {}", crate::core::show_path(&outcome.site))
                )
            );
            println!(
                "{}",
                tr::pick(
                    format!("отчёт:  {}", crate::core::show_path(&outcome.report)),
                    format!("report: {}", crate::core::show_path(&outcome.report))
                )
            );
            // Машиночитаемый итог: одна строка, чтобы прогон разбирался скриптом.
            println!(
                "RESULT {{\"ok\":{},\"total\":{},\"files\":{},\"mirror\":{},\"unique\":{},\"pages\":{},\"foreign\":{},\"refs\":{},\"broken\":{},\"fallbacks\":{},\"collisions\":{},\"rescued\":{},\"shared\":{},\"left\":{},\"oldest\":\"{}\",\"newest\":\"{}\",\"site\":\"{}\",\"index_total\":{},\"index_pages\":{},\"index_truncated\":{},\"index_failed\":{},\"added_live\":{},\"added_build\":{},\"report\":\"{}\",\"archive\":\"{}\",\"unreadable\":{},\"archive_requests\":{},\"build_planned\":{},\"build_written\":{},\"build_reused\":{}}}",
                outcome.ok,
                outcome.total,
                outcome.site_files,
                outcome.mirror_files,
                outcome.unique_paths,
                outcome.stats.pages,
                outcome.stats.foreign,
                outcome.stats.refs,
                outcome.stats.broken,
                outcome.fallbacks,
                outcome.collisions,
                outcome.rescued,
                outcome.shared,
                outcome.left,
                outcome.oldest,
                outcome.newest,
                crate::core::json_escape(&crate::core::show_path(&outcome.site)),
                outcome.index_total,
                outcome.index_pages,
                outcome.index_truncated,
                outcome.index_failed,
                outcome.added_live,
                outcome.added_build,
                crate::core::json_escape(&crate::core::show_path(&outcome.report)),
                outcome.archive,
                outcome.unreadable,
                outcome.archive_requests,
                outcome.build.planned,
                outcome.build.written,
                outcome.build.reused,
            );
            0
        }
        Err(crate::core::RunError::Cancelled) => {
            println!(
                "{}",
                tr::t(
                    "остановлено; повторный запуск продолжит с места остановки",
                    "stopped; run again to continue from the same folder",
                )
            );
            130
        }
        Err(err) => {
            eprintln!(
                "{}",
                tr::pick(format!("ошибка: {err}"), format!("error: {err}"))
            );
            1
        }
    }
}

static SERVE_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn install_ctrl_c() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    unsafe extern "system" fn handler(_ctrl_type: u32) -> i32 {
        SERVE_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
        1
    }
    // SAFETY: стандартный обработчик Ctrl+C / закрытия консоли.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(handler), 1);
    }
}

#[cfg(unix)]
fn install_ctrl_c() {
    extern "C" fn handler(_sig: libc::c_int) {
        SERVE_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: обработчик только пишет в AtomicBool.
    unsafe {
        libc::signal(libc::SIGINT, handler as *const () as usize);
        libc::signal(libc::SIGTERM, handler as *const () as usize);
    }
}

#[cfg(not(any(windows, unix)))]
fn install_ctrl_c() {}

/// Режим встроенного сервера `--serve <папка> [--port N]` (Д-49, ФТ-141).
fn serve_cli(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let english = parsed.lang == "en" || std::env::var("SR_LANG").as_deref() == Ok("en");
    tr::set_english(english);
    let Some(mut raw_dir) = parsed.serve else {
        eprintln!(
            "{}",
            tr::t(
                "использование: site-restorer --serve <папка> [--port N]",
                "usage: site-restorer --serve <folder> [--port N]"
            )
        );
        return 2;
    };
    if raw_dir.as_os_str().is_empty() {
        if args.iter().any(|a| a == "--out") {
            raw_dir = parsed.out;
        } else {
            eprintln!("{}", tr::t("--serve: нет значения", "--serve: no value"));
            return 2;
        }
    }
    let Some(site_dir) = serve::resolve_site_dir(&raw_dir) else {
        eprintln!(
            "{}",
            tr::pick(
                format!(
                    "ошибка: папка копии не найдена: {}",
                    crate::core::show_path(&raw_dir)
                ),
                format!(
                    "error: copy folder not found: {}",
                    crate::core::show_path(&raw_dir)
                ),
            )
        );
        return 1;
    };
    if !serve::has_files(&site_dir) {
        eprintln!(
            "{}",
            tr::pick(
                format!(
                    "ошибка: в папке копии нет файлов: {}",
                    crate::core::show_path(&site_dir)
                ),
                format!(
                    "error: copy folder is empty: {}",
                    crate::core::show_path(&site_dir)
                ),
            )
        );
        return 1;
    }
    let mut server = match serve::CopyServer::start(&site_dir, parsed.port) {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "{}",
                tr::pick(format!("ошибка: {err}"), format!("error: {err}"))
            );
            return 1;
        }
    };
    SERVE_STOP.store(false, std::sync::atomic::Ordering::Relaxed);
    install_ctrl_c();
    println!(
        "{}",
        tr::pick(
            format!(
                "сервер копии: {} ({})",
                server.url(),
                crate::core::show_path(&site_dir)
            ),
            format!(
                "copy server: {} ({})",
                server.url(),
                crate::core::show_path(&site_dir)
            ),
        )
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
    while !SERVE_STOP.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    server.stop();
    println!(
        "{}",
        tr::t("сервер копии остановлен", "copy server stopped")
    );
    130
}

/// Иконка окна: знак продукта с сайта lastcopy.ru.
/// Байты готовит `scripts/make-icons.py` (64×64, RGBA); готовый массив — `packaging/icons/site-restorer-64.rgba`.
/// Декодировать PNG в рантайме не нужно, поэтому лишней зависимости нет.
#[cfg(feature = "gui")]
fn window_icon() -> eframe::egui::IconData {
    const RAW: &[u8] = include_bytes!("../packaging/icons/site-restorer-64.rgba");
    eframe::egui::IconData {
        rgba: RAW.to_vec(),
        width: 64,
        height: 64,
    }
}

/// Имя консольной сборки для текущей платформы и архитектуры.
/// Держим в одном месте: подсказка должна называть файл, который есть в релизе (ОШ-1).
/// Нужна только оконной сборке — в консольной её некому вызывать.
#[cfg(feature = "gui")]
fn cli_build_name() -> &'static str {
    if cfg!(all(target_os = "windows", target_arch = "x86")) {
        "SiteRestorer-windows-x86-cli.exe"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "SiteRestorer-windows-x64-cli.exe"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "SiteRestorer-linux-x64-cli"
    } else {
        "SiteRestorer-windows-x64-cli.exe"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    /// Д-96: текст вместо числа — ошибка с понятным текстом, а не «без лимита».
    #[test]
    fn limit_must_be_a_number() {
        let err = parse_args(&args(&["--cli", "--site", "example.com", "--limit", "abc"]))
            .expect_err("текст вместо числа должен отвергаться");
        assert!(err.contains("--limit"), "{err}");
        assert!(err.contains("число"), "{err}");
    }

    /// Д-96: `--limit 0` — это явное «без лимита» и допустимо (ФТ-111).
    #[test]
    fn limit_zero_is_allowed() {
        let parsed = parse_args(&args(&["--cli", "--site", "example.com", "--limit", "0"]))
            .expect("ноль допустим");
        assert_eq!(parsed.limit, 0);
        let parsed = parse_args(&args(&["--cli", "--site", "example.com", "--limit", "25"]))
            .expect("число допустимо");
        assert_eq!(parsed.limit, 25);
    }

    /// Д-96: флаг без значения называет себя.
    #[test]
    fn flag_without_value_is_reported() {
        let err = parse_args(&args(&["--cli", "--site"])).expect_err("нет значения");
        assert!(err.contains("--site"), "{err}");
        assert!(err.contains("нет значения"), "{err}");
    }

    /// Д-96: диапазоны `--workers` и `--refresh-days`.
    #[test]
    fn ranges_are_checked() {
        assert!(parse_args(&args(&["--site", "e.com", "--workers", "1"])).is_ok());
        assert!(parse_args(&args(&["--site", "e.com", "--workers", "64"])).is_ok());
        assert!(parse_args(&args(&["--site", "e.com", "--workers", "0"])).is_err());
        assert!(parse_args(&args(&["--site", "e.com", "--workers", "65"])).is_err());
        assert!(parse_args(&args(&["--site", "e.com", "--refresh-days", "0"])).is_ok());
        assert!(parse_args(&args(&["--site", "e.com", "--refresh-days", "3650"])).is_ok());
        assert!(parse_args(&args(&["--site", "e.com", "--refresh-days", "3651"])).is_err());
    }

    /// Д-96: каждый числовой флаг отвергает текст.
    #[test]
    fn every_numeric_flag_rejects_text() {
        const FLAGS: [&str; 10] = [
            "--limit",
            "--workers",
            "--threads",
            "--rate",
            "--fallback-depth",
            "--refresh-days",
            "--index-max-pages",
            "--rescue-limit",
            "--rescue-budget",
            "--retry-missing",
        ];
        for flag in FLAGS {
            let err = parse_args(&args(&["--site", "e.com", flag, "не число"]))
                .expect_err(&format!("{flag} должен отвергать текст"));
            assert!(err.contains(flag), "{flag}: {err}");
        }
        // --stub-bytes проверяется отдельно: у него нет пары в списке выше.
        assert!(parse_args(&args(&["--site", "e.com", "--stub-bytes", "много"])).is_err());
    }

    /// Д-96: отрицательная и бесконечная пауза — ошибка.
    #[test]
    fn rate_must_be_a_pause() {
        assert!(parse_args(&args(&["--site", "e.com", "--rate", "-1"])).is_err());
        assert!(parse_args(&args(&["--site", "e.com", "--rate", "inf"])).is_err());
        assert!(parse_args(&args(&["--site", "e.com", "--rate", "0.5"])).is_ok());
    }

    /// Д-96: сообщение на английском, если запрошен `--lang en`.
    #[test]
    fn error_language_follows_flag() {
        let err = parse_args(&args(&[
            "--site", "e.com", "--limit", "abc", "--lang", "en",
        ]))
        .expect_err("ошибка");
        assert!(err.contains("a number is expected"), "{err}");
    }

    /// Служебные флаги не считаются ни значениями, ни неизвестными.
    #[test]
    fn service_flags_are_skipped() {
        let parsed = parse_args(&args(&["--cli", "--verbose", "--site", "e.com"]))
            .expect("служебные флаги допустимы");
        assert_eq!(parsed.site, "e.com");
    }

    /// Р3-6: опечатка в имени флага и `--flag=value` возвращают ошибку.
    #[test]
    fn unknown_and_equals_flags_are_rejected() {
        let err = parse_args(&args(&["--cli", "--site", "e.com", "--unknown-flag", "10"]))
            .expect_err("неизвестный флаг должен отвергаться");
        assert!(err.contains("--unknown-flag"), "{err}");

        let eq = parse_args(&args(&["--cli", "--site", "e.com", "--limit=10"]))
            .expect_err("форма с = должна отвергаться");
        assert!(eq.contains("--limit"), "{eq}");
    }

    /// Р3-6: невалидные даты в `--as-of` / `--since` отвергаются.
    #[test]
    fn invalid_dates_are_rejected() {
        assert!(crate::core::parse_stamp_input("2026-99-99").is_none());
        assert!(crate::core::parse_stamp_input("2026abc").is_none());
        assert!(crate::core::parse_stamp_input("2026-02-32").is_none());
        assert_eq!(
            crate::core::parse_stamp_input("2026-11-15").as_deref(),
            Some("20261115000000")
        );
    }

    /// Д-49: разбор --serve и --port.
    #[test]
    fn serve_flags_are_parsed_and_validated() {
        let parsed = parse_args(&args(&["--serve", "D:/copy", "--port", "8080"]))
            .expect("--serve и --port должны разбираться");
        assert_eq!(
            parsed.serve.as_deref(),
            Some(std::path::Path::new("D:/copy"))
        );
        assert_eq!(parsed.port, 8080);

        let parsed_out = parse_args(&args(&["--serve", "--out", "D:/copy"]))
            .expect("--serve --out должен разбираться");
        assert_eq!(parsed_out.out, std::path::PathBuf::from("D:/copy"));
        assert!(parse_args(&args(&["--serve", "D:/copy", "--port", "70000"])).is_err());
        let inc = parse_args(&args(&["--site", "e.com", "--include-host", "r.e.com"]))
            .expect("--include-host");
        assert_eq!(inc.include_hosts, vec!["r.e.com"]);
    }
}
