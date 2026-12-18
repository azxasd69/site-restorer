# Как опубликовать этот репозиторий на GitHub

Репозиторий уже инициализирован локально (`git init`, ветка `main`, первый коммит).
Осталось создать его на GitHub и отправить.

Аккаунт: **https://github.com/azxasd69**

---

## Почему репозиторий создаётся «пустым»

Галочки «Add a README / .gitignore / license» — это генератор стартовых файлов
для **пустого** репозитория. У нас они уже написаны и закоммичены. Если отметить
галочки, GitHub создаст свой первый коммит, истории окажутся несвязанными и
`git push` будет отклонён (`fetch first`). Придётся делать
`git pull --allow-unrelated-histories` и вручную разрешать конфликты в трёх файлах.

Правильный порядок для существующего проекта: **создать пустой репозиторий →
push готовой истории**. Именно так публикуют большинство open-source проектов.

## Шаг 1. Создать репозиторий

1. Откройте https://github.com/new
2. **Repository name:** `site-restorer`
3. **Description:** `Portable Windows tool that rebuilds a website from the Wayback Machine`
4. **Public**
5. **Не** ставьте галочки «Add a README», «Add .gitignore», «Choose a license» —
   они уже есть в этом репозитории.
6. **Create repository**

---

## Шаг 2. Настроить доступ (выберите один вариант)

### Вариант A — SSH-ключ (рекомендую, если пользуетесь этим ПК постоянно)

Ваш публичный ключ (скопируйте целиком):

```
ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEUlNNlPDUrmwQ2l6nsq5bxcw1YA3I7pvKh+q27UTrKL
```

1. https://github.com/settings/keys → **New SSH key**
2. Title: `Komp`, Key type: `Authentication key`, вставьте ключ → **Add SSH key**
3. Проверка:
   ```powershell
   ssh -T git@github.com
   ```
   Должно ответить `Hi azxasd69! You've successfully authenticated...`

### Вариант B — HTTPS + токен (если SSH не подходит)

1. https://github.com/settings/tokens → **Generate new token (classic)**
2. Scopes: `repo` (или fine-grained: Contents = Read and write)
3. Скопируйте токен — он показывается один раз.
4. При первом `git push` введите:
   - username: `azxasd69`
   - password: **токен** (не пароль от аккаунта)

---

## Шаг 3. Отправить код

Из папки репозитория:

```powershell
git remote add origin git@github.com:azxasd69/site-restorer.git   # вариант A
# или
git remote add origin https://github.com/azxasd69/site-restorer.git  # вариант B

git push -u origin main
```

Или одной командой:

```powershell
.\publish.ps1              # SSH
.\publish.ps1 -Https       # HTTPS
```

---

## Шаг 4. Выпустить релиз для Windows и Linux

Сверьте версию в Cargo.toml и Cargo.lock, добавьте раздел в CHANGELOG.md и выполните проверки из [регламента выпуска](docs/RELEASE.md). После коммита создайте аннотированный тег из версии пакета. Пример для PowerShell из корня проекта

```powershell
$version = (cargo metadata --no-deps --format-version 1 | ConvertFrom-Json).packages[0].version
git tag -a "v$version" -m "Site Restorer $version"
if ($LASTEXITCODE -eq 0) { git push --atomic origin main "v$version" }
```

После успешного завершения сборки тега проверьте семь файлов на странице **Releases**:
`SiteRestorer-windows-x64.exe` и `SiteRestorer-windows-x64-cli.exe`, сборки для Linux,
`.tar.gz`, `SHA256SUMS.txt` и SBOM — их и будут скачивать. 32-битных файлов нет
с 3.6.1 (решение владельца, 12.11.2026): последние лежат в релизе `v3.6.0`.

Сверьте текст релиза с CHANGELOG.md, размеры файлов с лимитами и контрольные суммы с SHA256SUMS.txt.

---

## Что уже готово в репозитории

| Файл | Назначение |
|---|---|
| `README.md` | описание, скриншоты, установка, CLI, ограничения |
| `LICENSE` | MIT |
| `CHANGELOG.md` | история версий |
| `ARCHITECTURE.md` | разбор алгоритмов |
| `src/` | исходники на Rust: ядро (`core.rs`), окно (`app.rs`), настройки, часы, отчёт |
| `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` | версия изделия и закреплённый тулчейн |
| `.github/workflows/build.yml` | CI: сборка и релиз по тегу |
| `BUILD.md`, `docs/RELEASE.md` | локальная сборка и порядок выпуска |
| `docs/screenshots/` | снимки окна для README и лендинга |
| `docs/prokupol-case.md` | кейс восстановления prokupol.ru |
| `tests/` | тесты (`cargo nextest`), их гоняет CI |
| `CONTRIBUTING.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md` | правила участия |
| `.github/ISSUE_TEMPLATE/`, `pull_request_template.md` | шаблоны обращений |

---

## Мелочи, которые стоит сделать после публикации

- **Topics** (шестерёнка рядом с About): `wayback-machine`, `web-archive`,
  `site-mirror`, `windows`, `python`, `tkinter`, `pyinstaller`, `website-downloader`.
- **About → Website**: ссылка на Releases.
- **Releases**: отметить `v2.4` как latest.
- Если планируете принимать чужие правки — добавьте `CONTRIBUTING.md` и шаблон issue.

## Чего делать не нужно

- Не коммитьте `dist/`, `.venv/`, `mirror/` — они в `.gitignore`.
- Не загружайте exe в сам репозиторий (ограничение 100 МБ на файл и раздувание
  истории): для бинарников есть Releases.
- Не публикуйте восстановленные копии чужих сайтов — репозиторий про инструмент,
  а не про контент.
