# Сборки: что, где и сколько весит

Реализация одна — **Rust** (`src/`, нативное окно egui + CLI в одном исходнике).
Python (`legacy/python`) и Go (`ports/go`) переведены в архив: не развиваются,
не собираются в CI и не попадают в релизы.

Все файлы прикладываются к каждому релизу тегом `v*` и доступны по адресу
`https://github.com/azxasd69/site-restorer/releases/latest/download/<имя файла>`.
В каждом релизе есть `SHA256SUMS.txt` — контрольные суммы всех артефактов.

## Что скачивать

| Файл | Платформа | Размер | Что внутри |
|---|---|---|---|
| `SiteRestorer-windows-x64.exe` | Windows 10/11 x64 | 9,0 МБ | **основной вариант**: окно egui, RU/EN, статический CRT |
| `SiteRestorer-windows-x64-cli.exe` | Windows x64 | 4,1 МБ | только командная строка |
| `SiteRestorer-linux-x64-gui` | Linux x64 | 27,9 МБ | окно egui (нужны системные X11/GL) |
| `SiteRestorer-linux-x64-cli` | Linux x64 | 13,0 МБ | статический ELF (`ldd` → not a dynamic executable) |
| `SiteRestorer-linux-x64.tar.gz` | Linux x64 | 12,8 МБ | оба бинарника + `.desktop`, иконка, `install.sh` |

Размеры сняты с релиза **v3.7.0** (18.12.2026) — все пять ассетов. Имя не содержит версию — ссылки
`releases/latest/download/<имя>` постоянны; версию печатает `--version`
и первая строка журнала окна.

## Что было раньше

| | Rust + egui (единственная) | Python + Tk (архив) | Go (архив) |
|---|---|---|---|
| Интерфейс | нативное окно, RU/EN | нативное окно на Tk | CLI |
| Статус | развивается, публикуется | заморожен, не публикуется | заморожен, не публикуется |
| Тесты | 150 GUI / 147 CLI (`cargo nextest`) | 17 (не запускаются в CI) | 24 (не запускаются в CI) |

Каталоги `legacy/python` и `ports/go` оставлены как история: код читается,
но сборки из них больше не выпускаются.

## Как собрать самому

### Rust (основная реализация)

```bash
cargo build --release                                    # GUI + CLI
cargo build --release --no-default-features              # только CLI
cargo build --release --no-default-features --target x86_64-unknown-linux-musl   # статика
rustup target add x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc    # Windows x64
```

Linux GUI требует системных пакетов: `libxkbcommon-dev libgl1-mesa-dev
libegl1-mesa-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev
libwayland-dev libfontconfig1-dev`.

Профиль релиза: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `debug = "line-tables-only"`, `panic = "abort"`, `strip = "none"` (отладочные символы `.pdb` уходят отдельным артефактом CI).
Версия тулчейна закреплена в `rust-toolchain.toml` (1.99.1) и используется в CI.
Проверка минимальной версии Rust 1.88 в CI относится к CLI (`cargo check --no-default-features`). Для GUI зависимости eframe и egui из Cargo.lock требуют как минимум Rust 1.95.

Если Cargo запускает тест, которого уже нет в исходниках, повторите проверку с отдельным каталогом сборки. В PowerShell команда ниже действует только на один запуск и сохраняет старый кэш.

```powershell
cargo test --locked --no-default-features --target-dir (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
```

### Иконки

Иконки — знак с сайта продукта (lastcopy.ru), — но хранятся готовыми в `packaging/icons/`:
SVG-мастер, PNG 16…512, ICO и сырой RGBA для окна. Пересобрать — одной командой:

```bash
pip install pillow
python scripts/make-icons.py
```

Скрипт перезаписывает `packaging/icons/`; после этого `install -m644` для Linux — вручную
(строка в `packaging/linux/install.sh` уже есть). На Windows `build.rs` сам берёт
`packaging/icons/site-restorer.ico` и `packaging/windows/site-restorer.rc.in` и вызывает `rc.exe`
из Windows SDK: если SDK нет, сборка идёт без иконки и с предупреждением. Компилятор ресурсов
не понимает кириллицу в пути, поэтому `build.rs` передаёт ему короткие (8.3) пути.

### Python и Go

Не собираются. Каталоги `legacy/python` и `ports/go` — архив исходников;
в CI нет ни одной джобы, которая их трогает.

## Командная строка

```
site-restorer --cli --site <адрес> --out <папка> [--limit N] [--workers N] [--threads N]
                [--include-host <домен>] [--snapshot newest|oldest|<дата>] [--as-of ГГГГ[-ММ[-ДД]]]
                [--since ГГГГ[-ММ]] [--refresh-days N] [--refresh] [--fallback-depth N]
                [--rescue-limit N] [--rescue-budget N]
site-restorer --serve <папка> [--port N]
site-restorer --version
```

- `--site` — любой ввод: URL, домен, ссылка из архива или поиска, адрес в русской
  раскладке, кириллический домен;
- `--out` — папка результата (`site/`, `mirror/`, `data/`, `report.html`);
- `--limit` — ограничить число адресов (быстрая проба);
- `--workers` — потолок параллельных загрузок (внутри работает AIMD);
- `--threads` — потоков сборки копии и проверки ссылок (0 — по числу ядер, не больше 32);
- `--rate` — максимум запросов в секунду (общий для всех воркеров);
- `--snapshot` / `--as-of` — выбор снимка: самый свежий (по умолчанию), самый ранний или на дату;
- `--fallback-depth` — глубина добора к более старым снимкам (5);
- `--refresh-days` / `--refresh` — срок свежести файла и принудительная проверка;
- `--since` — окно адресов для страниц; `--rescue-limit` и `--rescue-budget` — добор по ссылкам и его бюджет времени;
- `--retry-missing` — срок повтора адресов, у которых не было снимка;
- `--include-host` — включить дополнительный домен/поддомен в копию;
- `--serve` / `--port` — встроенный локальный HTTP-сервер копии;
- `--lang` — язык окна (`ru`/`en`); сообщения CLI и ядра переключаются.

У архивного Go-варианта были свои `--stage` и `--sanitize`; в актуальной
реализации их нет.

## Платформы и базовая ISA

Правила и обоснования — `docs/PLATFORMS.md` (требования ТЗ ПЛ-1…ПЛ-14).

- Обязательные релизные таргеты: `x86_64-pc-windows-msvc`,
  `x86_64-unknown-linux-gnu`, macOS universal2 (`x86_64-apple-darwin` +
  `aarch64-apple-darwin`). 32-битные сборки прекращены 12.11.2026 (Д-57):
  последняя версия для 32-битных Windows — 3.6.0, её файлы остаются в релизе
  по тегу `v3.6.0`.
- Базовая ISA — x86-64 (SSE2): `-C target-cpu=x86-64`. Значение задано в
  `.cargo/config.toml` и только там: конвейер `RUSTFLAGS` не передаёт (ПР-15).
  Помните: если задать `RUSTFLAGS` вручную, она **перекрывает** файл целиком, а
  не дополняет его. `python3 scripts/check-flags.py` находит и запрещённые
  значения, и такое расхождение.
- Запрещено: `target-cpu=native`, `x86-64-v2/v3/v4`, глобальные
  `+avx,+avx2,+fma,+sse4.*`. Ускорения — только через runtime dispatch со
  скалярным путём.
- Windows: статический CRT (`+crt-static`) и манифест (asInvoker, PerMonitorV2,
  longPathAware, supportedOS 10/11) встраиваются сборкой. Проверить, что
  манифест на месте, можно так:

```
mt.exe -nologo -inputresource:target\release\site-restorer.exe`;#1 -out:m.xml
```

- Linux: собранное под glibc должно требовать не выше 2.28. Проверка:

```
objdump -T target/x86_64-unknown-linux-gnu/release/site-restorer \
  | grep -oE 'GLIBC_2\.[0-9]+' | sort -Vu | tail -1
```

  Сборка на `ubuntu-latest` даёт 2.39 — задача Д-58 (zigbuild или manylinux).
- Профиль релиза: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`,
  `debug = "line-tables-only"`. Замер: 8,7 МБ против 7,2 МБ у прежнего
  size-профиля при норме 45 МБ. Отладочные символы в поставку не входят.

## Что проверяется автоматически

На каждый push и pull request:

- `cargo fmt --all --check`;
- `cargo clippy --all-targets --release --no-default-features -- -D warnings`;
- `cargo nextest run --release --no-default-features` — 50 тестов;
- `cargo audit` (RUSTSEC), `cargo deny check` (лицензии и источники, политика
  в `deny.toml`), `cargo machete` (неиспользуемые зависимости), `typos`.

На тег `v*` дополнительно:

- гейт «тег = версия в `Cargo.toml`» (иначе сборка падает);
- сборка шести бинарников, у каждого — `--version` и лимит размера;
- проверка наличия манифеста в Windows-сборках и пола glibc в linux-gnu;
- `SBOM-site-restorer.cdx.json` (перечень состава сборки, ПЛ-11);
- `SiteRestorer-linux-x64.tar.gz`, `SHA256SUMS.txt`, релиз-ноты из `CHANGELOG.md`.

Те же команды локально — в разделе выше.

## Ограничения, общие для всех реализаций

- Восстанавливается только то, что архив сохранил: файлы, которые краулер не
  забирал, отсутствуют навсегда.
- Динамика CMS (корзина, вход, поиск, AJAX) в статической копии не работает.
- Internet Archive ограничивает скорость с одного IP: большие сайты качаются
  часами, ответы 429/503 — нормальная часть работы.
- Кэпы: 50 000 адресов и 200 страниц CDX на один прогон.
- 32-битные сборки (Windows x86 и Linux i586) не выпускаются: см. политику
  платформ. `ring` (TLS) под `i686-unknown-linux-musl` требовал multilib-тулчейна,
  а 32-битная Windows-сборка удваивала матрицу и нормы размера.

### GUI и консоль

`SiteRestorer-windows-x64.exe` (GUI) собирается как
приложение подсистемы windows — окно консоли при запуске не появляется.
Для командной строки есть `SiteRestorer-windows-x64-cli.exe` (сборка
с `--no-default-features`); если запустить GUI-файл с `--cli`, он подключится
к консоли терминала, а при перенаправлении вывода в файл — будет писать в файл.

### Локальная нагрузочная проверка без сети

В PowerShell выберите количество страниц от 1 до 100 000. Сценарий создаёт временное зеркало, собирает копию, проверяет ссылки и повторяет сборку с журналом. Сравнивайте сумму prepare_ms и warm_ms, поскольку подготовка каталога тоже требует дисковых операций.

```powershell
$env:SR_BENCH_FILES = '1000'
cargo test --locked --release --no-default-features bench_local_pipeline -- --ignored --nocapture --test-threads=1
```
