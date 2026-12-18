use super::*;

/// Строка ответа CDX: границы полей внутри тела, без копий (Д-64).
///
/// Раньше тело разворачивалось в `Vec<char>` (четыре байта на символ) и в
/// `Vec<String>` с копией каждого поля: на странице в 20 000 строк это 8 МБ
/// символов и 120 000 аллокаций, хотя значения нужны на несколько микросекунд.
/// Здесь хранятся только смещения, а значения берутся из тела по требованию.
pub(crate) struct Row {
    spans: [Span; MAX_FIELDS],
    count: u8,
}

/// Границы одного поля: содержимое между кавычками.
#[derive(Clone, Copy, Default)]
struct Span {
    start: u32,
    end: u32,
}

/// Сколько полей запроса помещается в одну строку.
pub(super) const MAX_FIELDS: usize = 6;

impl Row {
    /// Поле по номеру: срез тела, если экранирования нет, иначе собранная строка.
    pub(crate) fn field<'a>(&self, body: &'a [u8], idx: usize) -> Option<Cow<'a, str>> {
        if idx >= usize::from(self.count).min(MAX_FIELDS) {
            return None;
        }
        let span = self.spans[idx];
        let raw = body.get(span.start as usize..span.end as usize)?;
        Some(decode_field(raw))
    }

    /// Сколько полей пришло в строке (может быть больше, чем хранится).
    pub(crate) fn len(&self) -> usize {
        usize::from(self.count)
    }
}

/// Разбор ответа CDX (массив массивов строк) без внешних библиотек.
pub(crate) fn parse_rows(body: &[u8]) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut from = 0usize;
    while from < body.len() {
        let Some(open) = body[from..].iter().position(|&b| b == b'[') else {
            break;
        };
        let mut j = from + open + 1;
        while j < body.len() && body[j].is_ascii_whitespace() {
            j += 1;
        }
        // Внешний массив — контейнер; строка данных начинается сразу с кавычки.
        if body.get(j) != Some(&b'"') {
            from += open + 1;
            continue;
        }
        let (row, next) = read_row(body, j);
        from = next.max(from + open + 1);
        // Одно поле — это законная строка запроса `fl=timestamp`: по ней
        // собираются даты снимков для добора. Шапка отличается не числом полей,
        // а первым полем "timestamp".
        if let Some(row) = row
            && row.len() >= 1
            && row.field(body, 0).is_none_or(|ts| ts != "timestamp")
        {
            rows.push(row);
        }
    }
    rows
}

/// Прочитать одну строку данных, начиная с открывающей кавычки первого поля.
pub(super) fn read_row(body: &[u8], mut j: usize) -> (Option<Row>, usize) {
    let mut spans = [Span::default(); MAX_FIELDS];
    let mut count: u8 = 0;
    loop {
        while j < body.len() && (body[j].is_ascii_whitespace() || body[j] == b',') {
            j += 1;
        }
        match body.get(j) {
            // Тело кончилось до закрывающей скобки: ответ пришёл обрезанным.
            // Строку не принимаем — иначе обрывок адреса станет адресом.
            None => return (None, j),
            Some(b']') => return (build_row(spans, count), j + 1),
            Some(b'"') => {
                let start = j + 1;
                let end = closing_quote(body, start);
                let (Ok(start32), Ok(end32)) = (u32::try_from(start), u32::try_from(end)) else {
                    // Тело больше 4 ГБ в ответе индекса не встречается; если
                    // встретится — строку пропускаем, а не портим смещения.
                    return (None, end.saturating_add(1));
                };
                if usize::from(count) < MAX_FIELDS {
                    spans[usize::from(count)] = Span {
                        start: start32,
                        end: end32,
                    };
                }
                count = count.saturating_add(1);
                j = end.saturating_add(1);
            }
            Some(_) => j += 1,
        }
    }
}

fn build_row(spans: [Span; MAX_FIELDS], count: u8) -> Option<Row> {
    (count > 0).then_some(Row { spans, count })
}

/// Позиция закрывающей кавычки поля; экранированные кавычки пропускаются.
pub(super) fn closing_quote(body: &[u8], from: usize) -> usize {
    let mut k = from;
    while k < body.len() {
        let Some(pos) = body[k..].iter().position(|&b| b == b'"') else {
            return body.len();
        };
        k += pos;
        // Кавычка экранирована, если перед ней нечётное число обратных косых.
        let mut backslashes = 0usize;
        let mut q = k;
        while q > from && body[q - 1] == b'\\' {
            backslashes += 1;
            q -= 1;
        }
        if backslashes.is_multiple_of(2) {
            return k;
        }
        k += 1;
    }
    body.len()
}

pub(super) fn decode_field(raw: &[u8]) -> Cow<'_, str> {
    if raw.contains(&b'\\') {
        return Cow::Owned(unescape(raw));
    }
    match std::str::from_utf8(raw) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => Cow::Owned(String::from_utf8_lossy(raw).into_owned()),
    }
}

/// Снять экранирование JSON. Встречается редко (кавычка или обратная косая в
/// адресе), поэтому идёт отдельным путём и не влияет на обычный разбор.
pub(super) fn unescape(raw: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] != b'\\' || i + 1 >= raw.len() {
            out.push(raw[i]);
            i += 1;
            continue;
        }
        i += 1;
        match raw[i] {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'u' => {
                if let Some((ch, used)) = hex_escape(&raw[i + 1..]) {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    i += used;
                } else {
                    out.push(b'u');
                }
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Экранированный символ `\uXXXX` (в том числе пара суррогатов).
///
/// Возвращает символ и число байтов после `u`, которые он занял: четыре для
/// обычного символа, десять для пары вида `\uD83D\uDE00` — иначе эмодзи в
/// адресе распадалось бы на два нечитаемых куска.
pub(super) fn hex_escape(tail: &[u8]) -> Option<(char, usize)> {
    let code = u32::from(hex4(tail.get(..4)?)?);
    if (0xD800..=0xDBFF).contains(&code) {
        // Старший суррогат: сразу за ним должен идти `\u` и младший суррогат.
        let rest = tail.get(4..)?;
        let low = rest
            .strip_prefix(b"\\u")
            .and_then(|tail| hex4(tail.get(..4)?));
        if let Some(low) = low {
            let low = u32::from(low);
            if (0xDC00..=0xDFFF).contains(&low) {
                let combined = 0x1_0000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                return char::from_u32(combined).map(|ch| (ch, 10));
            }
        }
        return None;
    }
    char::from_u32(code).map(|ch| (ch, 4))
}

/// Четыре шестнадцатеричные цифры в единицу UTF-16.
pub(super) fn hex4(digits: &[u8]) -> Option<u16> {
    if digits.len() < 4 {
        return None;
    }
    let mut code = 0u16;
    for &b in &digits[..4] {
        let digit = match b {
            b'0'..=b'9' => u16::from(b - b'0'),
            b'a'..=b'f' => u16::from(b - b'a') + 10,
            b'A'..=b'F' => u16::from(b - b'A') + 10,
            _ => return None,
        };
        code = code * 16 + digit;
    }
    Some(code)
}

/// Сколько страниц в CDX: значение рядом с "numpages" (форматы ответа различаются).
pub(super) fn parse_pages(text: &str) -> Option<usize> {
    let hay = if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.to_string()
    };
    let mut from = 0usize;
    while let Some(pos) = hay[from..].find("numpages") {
        let tail = &text[from + pos + "numpages".len()..];
        let digits: String = tail
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(n) = digits.parse::<usize>()
            && n > 0
        {
            return Some(n);
        }
        from += pos + "numpages".len();
    }
    // Объектный формат: {"pages": 3}. Кавычки в образце важны: без них
    // образец совпал бы с «numpages» из предыдущего формата.
    if let Some(pos) = hay.find("\"pages\"") {
        let tail = &text[pos + "\"pages\"".len()..];
        if let Some(colon) = tail.find(':') {
            let digits: String = tail[colon + 1..]
                .chars()
                .skip_while(|c| c.is_whitespace())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<usize>()
                && n > 0
            {
                return Some(n);
            }
        }
    }
    let trimmed = text.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        return trimmed.parse::<usize>().ok().filter(|n| *n > 0);
    }
    None
}
