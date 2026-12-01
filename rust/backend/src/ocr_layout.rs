//! Convert TurboOCR page events into the reader HTML produced by `cps/ocr_layout.py`.
//!
//! This module deliberately keeps the layout decisions and the small Unicode helpers close to the Python original.
//! In particular, the whitespace and character-property helpers model Python's string and regular-expression
//! semantics rather than Rust's ASCII-oriented defaults.

use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

const SKIPPED_CLASSES: &[&str] = &[
    "header",
    "footer",
    "number",
    "header_image",
    "footer_image",
    "aside_text",
];
const HEADER_ZONE: f64 = 0.14;
const FOOTER_ZONE: f64 = 0.88;
const MAX_HEADING: usize = 110;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    H1,
    H2,
    P,
    Caption,
    Note,
    Html,
}

struct Item {
    kind: ItemKind,
    text: String,
    page: i64,
}

fn one_char_regex(regex: &LazyLock<Regex>, c: char) -> bool {
    let mut bytes = [0u8; 4];
    regex.is_match(c.encode_utf8(&mut bytes))
}

/// Python's `str.isalnum()` is Unicode letters plus decimal/numeric characters. The regex crate's Unicode
/// `Letter|Number` classes have the same code-point set as CPython's `str.isalnum()` (unlike `char::is_alphanumeric`,
/// which also treats combining marks as alphanumeric on this toolchain).
fn py_is_alnum_char(c: char) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A(?:\p{Letter}|\p{Number})\z").expect("fixed Unicode property regex")
    });
    one_char_regex(&RE, c)
}

fn py_is_word_char(c: char) -> bool {
    c == '_' || py_is_alnum_char(c)
}

fn py_is_decimal_char(c: char) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A\p{Decimal_Number}\z").expect("fixed Unicode property regex")
    });
    one_char_regex(&RE, c)
}

fn py_is_lower_char(c: char) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A\p{Lowercase}\z").expect("fixed Unicode property regex"));
    one_char_regex(&RE, c)
}

fn py_is_upper_char(c: char) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A\p{Uppercase}\z").expect("fixed Unicode property regex"));
    one_char_regex(&RE, c)
}

/// Python's `str.isspace()` has four extra C0 controls compared with Unicode White_Space, and Python's regular
/// expression `\s` uses the same set.
fn py_is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

fn py_trim(text: &str) -> &str {
    text.trim_matches(py_is_space)
}

fn py_split(text: &str) -> impl Iterator<Item = &str> {
    text.split(py_is_space)
}

fn py_lower(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value
            .as_f64()
            .is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn number_string(value: &serde_json::Number) -> String {
    if let Some(value) = value.as_i64() {
        return value.to_string();
    }
    if let Some(value) = value.as_u64() {
        return value.to_string();
    }
    let value = value.as_f64().unwrap_or(0.0);
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    let mut text = value.to_string();
    // `str(float)` retains the .0 on an integral finite float.  serde_json preserves this for ordinary JSON input,
    // but adding it here also covers a Number built by hand.
    if value.fract() == 0.0 && !text.contains(['.', 'e', 'E']) {
        text.push_str(".0");
    }
    if let Some(index) = text.find('e').or_else(|| text.find('E')) {
        let (mantissa, exponent) = text.split_at(index);
        let exponent = &exponent[1..];
        let (sign, digits) = exponent
            .strip_prefix('+')
            .map_or(("", exponent), |digits| ("+", digits));
        let digits = digits.strip_prefix('-').map_or(digits, |digits| digits);
        let negative = exponent.starts_with('-');
        let digits = digits.trim_start_matches('0');
        let digits = if digits.is_empty() { "0" } else { digits };
        text = format!("{mantissa}e{}{}", if negative { "-" } else { sign }, digits);
    }
    text
}

fn py_string(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(value) => {
            if *value {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        Value::Number(value) => number_string(value),
        Value::String(value) => value.clone(),
        Value::Array(values) => {
            let mut out = String::from("[");
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&py_repr(value));
            }
            if values.len() == 1 {
                out.push(',');
            }
            out.push(']');
            out
        }
        Value::Object(values) => {
            let mut out = String::from("{");
            for (index, (key, value)) in values.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&py_repr(&Value::String(key.clone())));
                out.push_str(": ");
                out.push_str(&py_repr(value));
            }
            out.push('}');
            out
        }
    }
}

fn py_repr(value: &Value) -> String {
    if let Value::String(value) = value {
        let single = value.chars().filter(|&c| c == '\'').count();
        let double = value.chars().filter(|&c| c == '"').count();
        let quote = if single == 0 || (single <= double && double > 0) {
            '\''
        } else {
            '"'
        };
        let mut out = String::with_capacity(value.len() + 2);
        out.push(quote);
        for c in value.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                '\u{0b}' => out.push_str("\\v"),
                c if c == quote => {
                    out.push('\\');
                    out.push(c);
                }
                c if c.is_control() => {
                    use std::fmt::Write;
                    let _ = write!(out, "\\x{:02x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push(quote);
        return out;
    }
    py_string(value)
}

fn py_string_or_empty(value: Option<&Value>) -> String {
    value
        .filter(|value| json_truthy(value))
        .map_or_else(String::new, py_string)
}

fn field<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    object.get(name)
}

fn field_string(object: &Map<String, Value>, name: &str, default: &str) -> String {
    field(object, name).map_or_else(|| default.to_owned(), py_string)
}

fn float_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(value) => value.as_f64(),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        Value::String(value) => value.trim().parse().ok(),
        _ => None,
    }
}

fn float_or_zero(value: Option<&Value>) -> f64 {
    value
        .filter(|value| json_truthy(value))
        .and_then(float_value)
        .unwrap_or(0.0)
}

fn int_value(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(value) => Some(i64::from(*value)),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                Some(value)
            } else if let Some(value) = value.as_u64() {
                i64::try_from(value).ok()
            } else {
                let value = value.as_f64()?;
                if value.is_finite() && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
                    Some(value.trunc() as i64)
                } else {
                    None
                }
            }
        }
        Value::String(value) => {
            let value = py_trim(value);
            let (negative, value) = if let Some(value) = value.strip_prefix('+') {
                (false, value)
            } else if let Some(value) = value.strip_prefix('-') {
                (true, value)
            } else {
                (false, value)
            };
            if value.is_empty() {
                return None;
            }
            let mut result = 0i64;
            for c in value.chars() {
                let digit = c.to_digit(10)? as i64;
                result = result.checked_mul(10)?.checked_add(digit)?;
            }
            if negative {
                result.checked_neg()
            } else {
                Some(result)
            }
        }
        _ => None,
    }
}

fn box_of(object: &Map<String, Value>) -> Option<(f64, f64, f64, f64)> {
    let points = field(object, "bounding_box")?.as_array()?;
    if points.is_empty() {
        return None;
    }
    let mut xs = Vec::with_capacity(points.len());
    let mut ys = Vec::with_capacity(points.len());
    for point in points {
        let point = point.as_array()?;
        let x = float_value(point.first()?)?;
        let y = float_value(point.get(1)?)?;
        xs.push(x);
        ys.push(y);
    }
    // Python's min/max keep a NaN if it is the first element, whereas f64::min/max have different NaN behavior.
    fn py_min(values: &[f64]) -> f64 {
        let mut result = values[0];
        for &value in &values[1..] {
            if value < result {
                result = value;
            }
        }
        result
    }
    fn py_max(values: &[f64]) -> f64 {
        let mut result = values[0];
        for &value in &values[1..] {
            if value > result {
                result = value;
            }
        }
        result
    }
    Some((py_min(&xs), py_min(&ys), py_max(&xs), py_max(&ys)))
}

fn alnum(text: &str) -> String {
    py_lower(text)
        .chars()
        .filter(|&c| py_is_word_char(c) && c != '_')
        .collect()
}

fn key(text: &str) -> String {
    let lowered = py_lower(text);
    let mut result = String::new();
    let mut in_removed = false;
    for c in lowered.chars() {
        if py_is_word_char(c) && c != '_' && !py_is_decimal_char(c) {
            result.push(c);
            in_removed = false;
        } else if !in_removed {
            result.push(' ');
            in_removed = true;
        }
    }
    py_trim(&result).to_owned()
}

fn roman_fullmatch(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\AM{0,3}(?:CM|CD|D?C{0,3})(?:XC|XL|L?X{0,3})(?:IX|IV|V?I{0,3})\z")
            .expect("fixed Roman numeral regex")
    });
    RE.is_match(text)
}

fn number_token_fullmatch(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A(?:\p{Decimal_Number}{1,4}[.)]?|[–—\-•·.]+)\z")
            .expect("fixed number token regex")
    });
    RE.is_match(text)
}

fn is_upper(text: &str) -> bool {
    let mut has_upper = false;
    for c in text.chars() {
        if py_is_upper_char(c) {
            has_upper = true;
        } else if py_is_lower_char(c) {
            return false;
        }
    }
    has_upper
}

fn is_number_only(text: &str) -> bool {
    let replaced = text.replace('|', " ");
    let tokens: Vec<&str> = py_split(&replaced)
        .filter(|token| !token.is_empty())
        .collect();
    !tokens.is_empty()
        && tokens.iter().all(|token| {
            number_token_fullmatch(token) || (is_upper(token) && roman_fullmatch(token))
        })
}

fn in_zone(object: &Map<String, Value>, height: f64) -> bool {
    let Some((_, y0, _, y1)) = box_of(object) else {
        return false;
    };
    if height <= 0.0 {
        return false;
    }
    let centre = (y0 + y1) / 2.0 / height;
    centre <= HEADER_ZONE || centre >= FOOTER_ZONE
}

fn text_of(object: &Map<String, Value>) -> String {
    let text = py_string_or_empty(field(object, "content")).replace('\u{00ad}', "");
    let text = py_split(&text)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    hyphen_break(&text)
}

fn blocks_of(page: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    field(page, "blocks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .collect()
}

fn running_keys(pages: &BTreeMap<i64, Value>) -> BTreeSet<String> {
    let mut seen: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    for (&index, page) in pages {
        let Some(page) = page.as_object() else {
            continue;
        };
        let height = float_or_zero(field(page, "height"));
        for block in blocks_of(page) {
            let block_key = key(&text_of(block));
            if (6..=100).contains(&block_key.chars().count()) && in_zone(block, height) {
                seen.entry(block_key).or_default().insert(index);
            }
        }
    }
    let needed = 5usize.max(pages.len() / 20);
    seen.into_iter()
        .filter_map(|(key, pages)| (pages.len() >= needed).then_some(key))
        .collect()
}

fn table_html(table: &Map<String, Value>) -> String {
    let mut html = py_string_or_empty(field(table, "html"));
    if let Some(value) = html.strip_prefix("<html>") {
        html = value.to_owned();
    }
    if let Some(value) = html.strip_prefix("<body>") {
        html = value.to_owned();
    }
    if let Some(value) = html.strip_suffix("</html>") {
        html = value.to_owned();
    }
    if let Some(value) = html.strip_suffix("</body>") {
        html = value.to_owned();
    }
    html
}

fn block_item(
    block: &Map<String, Value>,
    height: f64,
    running: &BTreeSet<String>,
    page: i64,
) -> Option<Item> {
    let kind = field_string(block, "class", "text");
    let text = text_of(block);
    if SKIPPED_CLASSES.contains(&kind.as_str()) || alnum(&text).is_empty() {
        return None;
    }
    if running.contains(&key(&text)) && in_zone(block, height) {
        return None;
    }
    if kind == "doc_title" || kind == "paragraph_title" {
        let heading = if is_number_only(&text) {
            true
        } else {
            let starts_lower = text.chars().next().is_some_and(py_is_lower_char);
            !starts_lower || text.chars().count() > MAX_HEADING
        };
        if heading {
            return Some(Item {
                kind: if kind == "doc_title" {
                    ItemKind::H1
                } else {
                    ItemKind::H2
                },
                text,
                page,
            });
        }
    } else if is_number_only(&text) {
        return None;
    }
    if kind == "footnote" {
        return Some(Item {
            kind: ItemKind::Note,
            text,
            page,
        });
    }
    if kind == "figure_title" || kind == "vision_footnote" {
        return Some(Item {
            kind: ItemKind::Caption,
            text,
            page,
        });
    }
    if kind == "image" && text.chars().count() <= 40 {
        return None;
    }
    Some(Item {
        kind: ItemKind::P,
        text,
        page,
    })
}

fn equal_or_null(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (None, None) => true,
        (None, Some(Value::Null)) | (Some(Value::Null), None) => true,
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn drop_repeats(items: Vec<Item>) -> Vec<Item> {
    let norms: Vec<String> = items.iter().map(|item| alnum(&item.text)).collect();
    let mut kept = Vec::with_capacity(items.len());
    for (n, item) in items.into_iter().enumerate() {
        let repeated = item.kind == ItemKind::P
            && norms[n].chars().count() >= 40
            && norms.iter().enumerate().any(|(m, other)| {
                m != n
                    && other.contains(&norms[n])
                    && (other.chars().count() > norms[n].chars().count() || m < n)
            });
        if !repeated {
            kept.push(item);
        }
    }
    kept
}

struct Table<'a> {
    layout_id: Option<&'a Value>,
    html: String,
    box_: Option<(f64, f64, f64, f64)>,
}

fn page_items(page: &Value, index: i64, running: &BTreeSet<String>) -> Vec<Item> {
    let Some(page) = page.as_object() else {
        return Vec::new();
    };
    let blocks = blocks_of(page);
    if blocks.is_empty() {
        let lines: Vec<String> = field(page, "results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .map(|result| {
                py_trim(&field(result, "text").map_or_else(String::new, py_string)).to_owned()
            })
            .filter(|line| !line.is_empty())
            .collect();
        let text = lines.join(" ");
        return if !text.is_empty() && !alnum(&text).is_empty() {
            vec![Item {
                kind: ItemKind::P,
                text,
                page: index,
            }]
        } else {
            Vec::new()
        };
    }

    let height = float_or_zero(field(page, "height"));
    let mut ordered = blocks;
    ordered.sort_by_key(|block| {
        int_value(field(block, "order_index").unwrap_or(&Value::Null)).unwrap_or(0)
    });

    let tables: Vec<Table<'_>> = field(page, "tables")
        .filter(|value| json_truthy(value))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|table| {
            let table = table.as_object()?;
            let html = table_html(table);
            (!html.is_empty()).then_some(Table {
                layout_id: field(table, "layout_id"),
                html,
                box_: box_of(table),
            })
        })
        .collect();
    let table_boxes: Vec<(f64, f64, f64, f64)> =
        tables.iter().filter_map(|table| table.box_).collect();

    let inside_table = |block: &Map<String, Value>| {
        if !matches!(field(block, "class"), Some(Value::String(class)) if class == "text") {
            return false;
        }
        let Some((x0, y0, x1, y1)) = box_of(block) else {
            return false;
        };
        let cx = (x0 + x1) / 2.0;
        let cy = (y0 + y1) / 2.0;
        table_boxes
            .iter()
            .any(|&(tx0, ty0, tx1, ty1)| tx0 <= cx && cx <= tx1 && ty0 <= cy && cy <= ty1)
    };

    let mut entries: Vec<(f64, Item)> = Vec::new();
    let mut placed: Vec<Option<&Value>> = Vec::new();
    for block in ordered {
        if inside_table(block) {
            continue;
        }
        let top = box_of(block).map_or(0.0, |box_| box_.1);
        let block_class = field(block, "class");
        let table = if matches!(block_class, Some(Value::String(class)) if class == "table") {
            tables
                .iter()
                .find(|table| equal_or_null(field(block, "layout_id"), table.layout_id))
        } else {
            None
        };
        if let Some(table) = table {
            placed.push(table.layout_id);
            entries.push((
                top,
                Item {
                    kind: ItemKind::Html,
                    text: table.html.clone(),
                    page: index,
                },
            ));
        } else if let Some(item) = block_item(block, height, running, index) {
            entries.push((top, item));
        }
    }
    for table in &tables {
        if placed.iter().any(|id| equal_or_null(*id, table.layout_id)) {
            continue;
        }
        let top = table.box_.map_or(0.0, |box_| box_.1);
        let position = entries
            .iter()
            .position(|(block_top, _)| *block_top > top)
            .unwrap_or(entries.len());
        entries.insert(
            position,
            (
                top,
                Item {
                    kind: ItemKind::Html,
                    text: table.html.clone(),
                    page: index,
                },
            ),
        );
    }
    drop_repeats(entries.into_iter().map(|(_, item)| item).collect())
}

fn terminal_search(text: &str) -> bool {
    fn terminal(c: char) -> bool {
        matches!(
            c,
            '.' | '!' | '?' | ':' | ';' | '…' | '”' | '"' | '\'' | ')' | ']'
        )
    }
    let chars: Vec<char> = text.chars().collect();
    chars.last().is_some_and(|&c| terminal(c))
        || (chars.last() == Some(&'\n')
            && chars
                .get(chars.len().wrapping_sub(2))
                .is_some_and(|&c| terminal(c)))
}

fn continues(previous: &Item, item: &Item) -> bool {
    previous.kind == ItemKind::P
        && item.kind == ItemKind::P
        && previous.page < item.page
        && !terminal_search(&previous.text)
        && item.text.chars().next().is_some_and(py_is_lower_char)
}

fn hyphen_break(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut result = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        result.push(chars[index]);
        if chars[index].is_ascii_lowercase()
            && chars.get(index + 1) == Some(&'-')
            && chars.get(index + 2) == Some(&' ')
            && chars.get(index + 3).is_some_and(char::is_ascii_lowercase)
        {
            index += 3;
        } else {
            index += 1;
        }
    }
    result
}

fn note_break(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut cuts = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if !matches!(chars[index], '.' | '!' | '?' | '”' | '"') {
            index += 1;
            continue;
        }
        let whitespace_start = index + 1;
        let mut cursor = whitespace_start;
        while cursor < chars.len() && py_is_space(chars[cursor]) {
            cursor += 1;
        }
        if cursor == whitespace_start {
            index += 1;
            continue;
        }
        let digits_start = cursor;
        let mut digits = 0;
        while cursor < chars.len() && digits < 3 && py_is_decimal_char(chars[cursor]) {
            cursor += 1;
            digits += 1;
        }
        if digits == 0 || (cursor < chars.len() && py_is_decimal_char(chars[cursor])) {
            index += 1;
            continue;
        }
        let mut note_whitespace = cursor;
        while note_whitespace < chars.len() && py_is_space(chars[note_whitespace]) {
            note_whitespace += 1;
        }
        if note_whitespace == cursor || note_whitespace == chars.len() {
            index += 1;
            continue;
        }
        // `digits_start` is intentionally retained for readability: the first whitespace run is the split match.
        let _ = digits_start;
        cuts.push((whitespace_start, digits_start));
        index = note_whitespace;
    }
    if cuts.is_empty() {
        return vec![text.to_owned()];
    }
    let mut parts = Vec::with_capacity(cuts.len() + 1);
    let mut last = 0;
    for (start, end) in cuts {
        parts.push(chars[last..start].iter().collect());
        last = end;
    }
    parts.push(chars[last..].iter().collect());
    parts
}

fn html_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            c => escaped.push(c),
        }
    }
    escaped
}

fn render(items: &[Item]) -> String {
    let mut parts = String::new();
    let mut n = 0;
    while n < items.len() {
        let item = &items[n];
        if item.kind == ItemKind::Note {
            let mut end = n;
            while end < items.len() && items[end].kind == ItemKind::Note {
                end += 1;
            }
            parts.push_str("<div class=\"ocr-footnotes\">");
            for note in &items[n..end] {
                for part in note_break(&note.text) {
                    parts.push_str("<p>");
                    parts.push_str(&html_escape(&part));
                    parts.push_str("</p>");
                }
            }
            parts.push_str("</div>");
            n = end;
            continue;
        }
        n += 1;
        match item.kind {
            ItemKind::Html => parts.push_str(&item.text),
            ItemKind::Caption => {
                parts.push_str("<p class=\"ocr-caption\"><em>");
                parts.push_str(&html_escape(&item.text));
                parts.push_str("</em></p>");
            }
            ItemKind::H1 => {
                parts.push_str("<h1>");
                parts.push_str(&html_escape(&item.text));
                parts.push_str("</h1>");
            }
            ItemKind::H2 => {
                parts.push_str("<h2>");
                parts.push_str(&html_escape(&item.text));
                parts.push_str("</h2>");
            }
            ItemKind::P => {
                parts.push_str("<p>");
                parts.push_str(&html_escape(&item.text));
                parts.push_str("</p>");
            }
            ItemKind::Note => unreachable!("notes are rendered as a run above"),
        }
    }
    parts
}

/// Build the exact reader HTML corresponding to the Python layout pipeline.
pub fn build_document_html(pages: &BTreeMap<i64, Value>) -> String {
    let running = running_keys(pages);
    let mut output = Vec::new();
    let mut notes = Vec::new();
    for (&index, page) in pages {
        for item in page_items(page, index, &running) {
            if item.kind == ItemKind::Note {
                notes.push(item);
                continue;
            }
            if matches!(item.kind, ItemKind::H1 | ItemKind::H2) && !notes.is_empty() {
                output.append(&mut notes);
            }
            if output
                .last()
                .is_some_and(|previous| continues(previous, &item))
            {
                let previous = output.last_mut().expect("last item checked");
                let joined = if previous.text.ends_with('-') {
                    previous.text.pop();
                    previous.text.clone()
                } else {
                    format!("{} ", previous.text)
                };
                *previous = Item {
                    kind: ItemKind::P,
                    text: joined + &item.text,
                    page: item.page,
                };
            } else {
                output.push(item);
            }
        }
    }
    output.append(&mut notes);
    render(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_character_sets_match_python_examples() {
        assert!(py_is_alnum_char('é'));
        assert!(py_is_alnum_char('٤'));
        assert!(!py_is_alnum_char('\u{0301}'));
        assert!(py_is_space('\u{1c}'));
        assert!(py_is_lower_char('ʕ'));
        assert!(py_is_upper_char('A'));
        assert!(py_is_decimal_char('９'));
        assert!(!py_is_decimal_char('²'));
    }

    #[test]
    fn special_breaks() {
        assert_eq!(hyphen_break("pem- berontakan"), "pemberontakan");
        assert_eq!(
            note_break("Selesai. 12 Catatan."),
            vec!["Selesai.", "12 Catatan."]
        );
        assert_eq!(html_escape("<&\"'"), "&lt;&amp;&quot;&#x27;");
    }
}
