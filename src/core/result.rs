//! Итог прогона для CLI и GUI. Отмена имеет отдельный вариант.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BuildSummary {
    pub planned: usize,
    pub written: usize,
    pub reused: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunError {
    Cancelled,
    Workspace(String),
    Inventory(String),
    Download(String),
    Build(String),
    Report(String),
    Publication(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (ru, en, msg) = match self {
            Self::Cancelled => return f.write_str(crate::tr::t("остановлено", "cancelled")),
            Self::Workspace(s) => ("Папка проекта", "Workspace", s),
            Self::Inventory(s) => ("Инвентаризация", "Inventory", s),
            Self::Download(s) => ("Загрузка", "Download", s),
            Self::Build(s) => ("Сборка", "Build", s),
            Self::Report(s) => ("Отчёт", "Report", s),
            Self::Publication(s) => ("Публикация копии", "Copy publication", s),
        };
        write!(f, "{}: {msg}", crate::tr::t(ru, en))
    }
}

/// Переводим старые строковые результаты только на границе этапа.
pub(super) trait StageResult<T> {
    fn stage(self, failure: fn(String) -> RunError) -> Result<T, RunError>;
}

impl<T> StageResult<T> for Result<T, String> {
    fn stage(self, failure: fn(String) -> RunError) -> Result<T, RunError> {
        self.map_err(|message| {
            if message == "cancelled" {
                RunError::Cancelled
            } else {
                failure(message)
            }
        })
    }
}

impl Outcome {
    #[cfg(any(feature = "gui", test))]
    pub fn summary(&self, english: bool) -> String {
        let (ok, total, pages, broken, files) = (
            self.ok,
            self.total,
            self.stats.pages,
            self.stats.broken,
            self.site_files,
        );
        let report = show_path(&self.report);
        let (old, new) = (&self.oldest, &self.newest);
        if english {
            format!(
                "Processed {ok} of {total}, {files} files, {pages} pages, {broken} broken links. Snapshots {old} — {new}. Report: {report}"
            )
        } else {
            format!(
                "Обработано {ok} из {total}, файлов {files}, страниц {pages}, битых ссылок {broken}. Снимки {old} — {new}. Отчёт: {report}"
            )
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub pages: usize,
    pub refs: usize,
    pub broken: usize,
    /// Файлы под именем страницы, содержимое которых страницей не является
    /// (картинка, PDF): в число страниц они не входят (ОШ-5).
    pub foreign: usize,
}

pub struct Outcome {
    pub build: BuildSummary,
    pub ok: usize,
    pub total: usize,
    pub report: PathBuf,
    pub site: PathBuf,
    pub stats: Stats,
    /// Пары «скачано, всего» по типам: HTML, CSS/JS, IMG, прочее.
    pub types: [usize; 8],
    /// Файлов в готовой копии (не адресов: разные адреса могут вести на один файл).
    pub site_files: usize,
    /// Файлов в зеркале: всё скачанное, включая то, на что не ссылаются страницы.
    pub mirror_files: usize,
    /// Уникальных путей в инвентаре: столько файлов максимум может быть в зеркале.
    pub unique_paths: usize,
    /// Сколько файлов получено добором к более старым снимкам (ФТ-127).
    pub fallbacks: usize,
    /// Сколько адресов отброшено из-за совпадения путей копии (ФТ-131).
    pub collisions: usize,
    /// Сколько целей добрано по ссылкам (ФТ-128).
    pub rescued: usize,
    /// Файлов получено ссылкой на уже скачанный (ФТ-146).
    pub shared: usize,
    /// Абсолютных адресов своего домена, оставленных как есть (ФТ-147).
    pub left: usize,
    /// Адресов в индексе до пользовательского --limit (ФТ-155).
    pub index_total: usize,
    /// Сколько страниц индекса обойдено (ФТ-155).
    pub index_pages: usize,
    /// Индекс остановлен по пределу или размеру выборки (ФТ-155).
    pub index_truncated: bool,
    /// Индекс не получен: отказы архива после повторов (ФТ-150, ФТ-155).
    pub index_failed: bool,
    /// Адресов добрано на ходу при загрузке (ФТ-152, ФТ-155).
    pub added_live: usize,
    /// Адресов добрано по ссылкам при сборке (ФТ-153, ФТ-155).
    pub added_build: usize,
    /// Самый старый и самый новый снимок в копии: `ГГГГ-ММ-ДД` (ФТ-129).
    pub oldest: String,
    pub newest: String,
    /// Сколько каталогов копии и зеркала не удалось прочитать (Д-107).
    pub unreadable: usize,
    /// Схема доступа к архиву, с которой прогон закончил: `https` или `http` (Д-97).
    pub archive: String,
    /// Сколько запросов к архиву сделано за прогон (Д-97).
    pub archive_requests: usize,
}
