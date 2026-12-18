use super::*;

/// Метка времени «сейчас» в формате архива: ГГГГММДДччммсс по UTC.
pub(crate) fn stamp_now() -> String {
    let secs = now_secs();
    stamp_from_secs(secs)
}

/// Метка времени из секунд Unix в формате архива.
pub(super) fn stamp_from_secs(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Гражданская дата по числу дней от 1970-01-01 (алгоритм Говарда Хиннанта).
pub(super) fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Пауза из заголовка `Retry-After` (Д-99, RFC 9110 §10.2.3).
///
/// Допустимы две формы: число секунд и HTTP-дата. Раньше разбиралось только число,
/// и дату сервера программа молча игнорировала — шла дальше вопреки просьбе
/// подождать. Потолок общий для обеих форм: он защищает от `inf`, от 1e300
/// (паника в `Duration::from_secs_f64`) и от даты на годы вперёд.
pub(super) fn retry_after_secs(text: &str) -> Option<f64> {
    let value = text.trim();
    if let Ok(number) = value.parse::<f64>() {
        return number
            .is_finite()
            .then(|| number.clamp(0.0, MAX_RETRY_WAIT));
    }
    let stamp = stamp_from_http_date(value)?;
    let target = stamp_to_secs(&stamp)?;
    let now = now_secs();
    // Дата в прошлом — ждать нечего, но и отрицательной паузы быть не может.
    Some((target as f64 - now as f64).clamp(0.0, MAX_RETRY_WAIT))
}

/// Секунды Unix из метки архива `ГГГГММДДччммсс` (UTC).
pub(super) fn stamp_to_secs(stamp: &str) -> Option<u64> {
    let year: i64 = stamp.get(0..4)?.parse().ok()?;
    let month: u64 = stamp.get(4..6)?.parse().ok()?;
    let day: u64 = stamp.get(6..8)?.parse().ok()?;
    let hour: u64 = stamp.get(8..10)?.parse().ok()?;
    let minute: u64 = stamp.get(10..12)?.parse().ok()?;
    let second: u64 = stamp.get(12..14)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days as u64 * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Разбор `Memento-Datetime` архива: `Tue, 10 Nov 2026 17:07:55 GMT`.
/// Понимает и формат ISO (`2026-11-10T17:07:55Z`) — он встречается у зеркал.
pub(super) fn stamp_from_http_date(text: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let value = text.trim();
    // ISO: 2026-11-10T17:07:55Z
    if value.len() >= 19 && value.as_bytes().get(4) == Some(&b'-') {
        let digits: String = value
            .chars()
            .filter(|c| c.is_ascii_digit())
            .take(14)
            .collect();
        return (digits.len() == 14).then_some(digits);
    }
    let mut parts = value.split_whitespace();
    let _weekday = parts.next()?;
    let day: u32 = parts.next()?.trim_end_matches(',').parse().ok()?;
    let month_name = parts.next()?.to_ascii_lowercase();
    let month = MONTHS.iter().position(|m| *m == month_name)? as u32 + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let mut clock = time.split(':');
    let hour: u32 = clock.next()?.parse().ok()?;
    let minute: u32 = clock.next()?.parse().ok()?;
    let second: u32 = clock.next()?.parse().ok()?;
    Some(format!(
        "{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}"
    ))
}

/// Дата снимка в виде `ГГГГ-ММ-ДД` для отчёта и журнала.
pub(super) fn stamp_readable(ts: &str) -> String {
    // Срез по байтам паниковал, если в дате оказывались многобайтовые символы
    // (повреждённый журнал или чужой ответ). `get` возвращает None на границе
    // символа, и дата просто остаётся как есть.
    let (Some(year), Some(month), Some(day)) = (ts.get(..4), ts.get(4..6), ts.get(6..8)) else {
        return ts.to_string();
    };
    format!("{year}-{month}-{day}")
}

/// Сколько дней прошло с даты снимка до сейчас.
pub(super) fn stamp_age_days(ts: &str) -> Option<u32> {
    let year: i64 = ts.get(..4)?.parse().ok()?;
    let month: i64 = ts.get(4..6)?.parse().ok()?;
    let day: i64 = ts.get(6..8)?.parse().ok()?;
    let stamp_secs = days_from_civil(year, month as u64, day as u64) as u64 * 86_400;
    Some(((now_secs().saturating_sub(stamp_secs)) / 86_400) as u32)
}

/// Дни от 1970-01-01 для гражданской даты (обратный к `civil_from_days`).
pub(super) fn days_from_civil(year: i64, month: u64, day: u64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

pub(super) fn now_secs() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
