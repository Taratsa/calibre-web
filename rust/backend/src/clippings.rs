//! Clippings ("kliping") storage: one Markdown file per clipping, YAML frontmatter plus body.
//!
//! A port of `cps/clippings_store.py`; `tests/data/clippings.json` holds the Flask reference vectors this module is
//! checked against case by case. The files are the only source of truth (no table): `$CLIPPINGS_DIR`, else
//! `<app.db dir>/clippings`. Delete moves the file to `.trash/`, never unlinks it.
//!
//! Two details decide the file format: `serde_yaml_ng` parses YAML (serde does the type mapping) and the writer below
//! reproduces PyYAML's `safe_dump` output for the values a clipping holds, because `seed-clippings.mjs` and the Flask
//! admin read the same files. The Markdown PREVIEW is rendered by `clippings_admin` (pulldown-cmark plus ammonia);
//! a second renderer here would drift from it, and the file format above is what Rust owns.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
pub const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;
pub const MAX_LIST_ITEMS: usize = 50;
pub const STATUSES: [&str; 2] = ["draft", "published"];
pub const TRASH_DIR: &str = ".trash";

/// Known frontmatter keys, in the order they are written.
pub const KNOWN_KEYS: [&str; 11] = [
    "number",
    "title",
    "publication",
    "date",
    "issue",
    "page",
    "authors",
    "tags",
    "language",
    "source_url",
    "status",
];

const TEXT_LIMITS: [(&str, usize); 6] = [
    ("title", 300),
    ("publication", 200),
    ("issue", 100),
    ("page", 50),
    ("language", 35),
    ("source_url", 2000),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Invalid content: bad frontmatter, failed validation.
    Invalid(String),
    /// No clipping with that id.
    NotFound,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::NotFound => f.write_str("clipping not found"),
        }
    }
}

impl std::error::Error for Error {}

fn invalid<T>(message: impl Into<String>) -> Result<T, Error> {
    Err(Error::Invalid(message.into()))
}

/// The validated metadata. Every known key is present; empty means "not set".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    pub number: u32,
    pub title: String,
    pub publication: String,
    pub date: String,
    pub issue: String,
    pub page: String,
    pub authors: Vec<String>,
    pub tags: Vec<String>,
    pub language: String,
    pub source_url: String,
    pub status: String,
}

impl Meta {
    /// The frontmatter value under a known key, as the editor form shows it.
    pub fn field(&self, key: &str) -> String {
        match key {
            "title" => self.title.clone(),
            "publication" => self.publication.clone(),
            "date" => self.date.clone(),
            "issue" => self.issue.clone(),
            "page" => self.page.clone(),
            "language" => self.language.clone(),
            "source_url" => self.source_url.clone(),
            "status" => self.status.clone(),
            "authors" => self.authors.join(", "),
            "tags" => self.tags.join(", "),
            _ => String::new(),
        }
    }

    /// Unknown frontmatter keys, untouched on save.
    pub fn extra_pairs<'a>(&'a self, extra: &'a [(String, Value)]) -> &'a [(String, Value)] {
        extra
    }
}

/// One clipping as read from disk.
#[derive(Debug, Clone)]
pub struct Clipping {
    pub id: String,
    pub meta: Meta,
    pub body: String,
    /// Unknown frontmatter keys, kept in file order.
    pub extra: Vec<(String, Value)>,
    pub mtime: f64,
}

/// A row of the list page.
#[derive(Debug, Clone)]
pub struct Summary {
    pub id: String,
    pub meta: Meta,
    pub mtime: f64,
    /// Lower-cased title, publication, issue, authors, tags and body, for the search box.
    pub haystack: String,
}

// --------------------------------------------------------------------------- parsing

/// Split a document into `(frontmatter, body)`. No frontmatter block yields an empty map.
pub fn parse_document(text: &str) -> Result<(Map<String, Value>, String), Error> {
    let text = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let Some(rest) = text.strip_prefix("---\n") else {
        return Ok((Map::new(), text));
    };
    let Some((raw, after)) = split_closing_fence(rest) else {
        return invalid("Frontmatter block is not closed with a '---' line");
    };
    if raw.len() > MAX_FRONTMATTER_BYTES {
        return invalid(format!(
            "Frontmatter is larger than {} KiB",
            MAX_FRONTMATTER_BYTES / 1024
        ));
    }
    let data = if raw.trim().is_empty() {
        Map::new()
    } else {
        let parsed: serde_yaml_ng::Value = serde_yaml_ng::from_str(raw)
            .map_err(|error| Error::Invalid(format!("Frontmatter is not valid YAML: {error}")))?;
        yaml_to_json(parsed)?
    };
    let body = after.strip_prefix('\n').unwrap_or(after).to_owned();
    Ok((data, body))
}

/// The first line that is exactly `---` or `...` (trailing blanks allowed), and what follows it.
fn split_closing_fence(rest: &str) -> Option<(&str, &str)> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let trimmed = content.trim_end_matches([' ', '\t']);
        if trimmed == "---" || trimmed == "..." {
            // `rest[closing.end():]` in Python: the fence line is consumed, not the newline after it.
            return Some((&rest[..offset], &rest[offset + content.len()..]));
        }
        offset += line.len();
    }
    // A closing fence on the last line without a final newline.
    let trimmed = rest.trim_end_matches([' ', '\t']);
    if trimmed.ends_with("---") || trimmed.ends_with("...") {
        let start = trimmed.len() - 3;
        if start == 0 || trimmed.as_bytes()[start - 1] == b'\n' {
            return Some((&rest[..start], ""));
        }
    }
    None
}

/// YAML values as `serde_json` values, so unknown keys survive a round trip. A YAML date arrives as a string, which
/// is what the Python code stores for it anyway (`datetime.date.isoformat()`).
fn yaml_to_json(value: serde_yaml_ng::Value) -> Result<Map<String, Value>, Error> {
    let converted = convert(value)?;
    match converted {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        _ => invalid("Frontmatter must be a YAML mapping (key: value)"),
    }
}

fn convert(value: serde_yaml_ng::Value) -> Result<Value, Error> {
    Ok(match value {
        serde_yaml_ng::Value::Null => Value::Null,
        serde_yaml_ng::Value::Bool(flag) => Value::Bool(flag),
        serde_yaml_ng::Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Value::Number(int.into())
            } else if let Some(float) = number.as_f64() {
                serde_json::Number::from_f64(float)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        serde_yaml_ng::Value::String(text) => Value::String(text),
        serde_yaml_ng::Value::Sequence(items) => Value::Array(
            items
                .into_iter()
                .map(convert)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        serde_yaml_ng::Value::Mapping(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                let key = match key {
                    serde_yaml_ng::Value::String(text) => text,
                    other => scalar_text(&other),
                };
                out.insert(key, convert(item)?);
            }
            Value::Object(out)
        }
        serde_yaml_ng::Value::Tagged(tagged) => convert(tagged.value)?,
    })
}

fn scalar_text(value: &serde_yaml_ng::Value) -> String {
    match value {
        serde_yaml_ng::Value::Bool(flag) => flag.to_string(),
        serde_yaml_ng::Value::Number(number) => number.to_string(),
        serde_yaml_ng::Value::String(text) => text.clone(),
        _ => String::new(),
    }
}

// --------------------------------------------------------------------------- validation

fn text(value: Option<&Value>, field: &str) -> Result<String, Error> {
    let text = match value {
        None | Some(Value::Null) => return Ok(String::new()),
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        // Booleans, lists and mappings are refused, as `_text` does.
        Some(_) => return invalid(format!("'{field}' must be plain text")),
    };
    if let Some((_, limit)) = TEXT_LIMITS.iter().find(|(name, _)| *name == field)
        && text.chars().count() > *limit
    {
        return invalid(format!("'{field}' is longer than {limit} characters"));
    }
    Ok(text)
}

fn list(value: Option<&Value>, field: &str) -> Result<Vec<String>, Error> {
    let items: Vec<Value> = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(text)) => text
            .split([',', '\n'])
            .map(|part| Value::String(part.to_owned()))
            .collect(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return invalid(format!("'{field}' must be a list")),
    };
    let mut result: Vec<String> = Vec::new();
    for item in &items {
        let entry = text(Some(item), field)?;
        if entry.chars().count() > 200 {
            return invalid(format!(
                "An entry of '{field}' is longer than 200 characters"
            ));
        }
        if !entry.is_empty() && !result.contains(&entry) {
            result.push(entry);
        }
    }
    if result.len() > MAX_LIST_ITEMS {
        return invalid(format!("'{field}' has more than {MAX_LIST_ITEMS} entries"));
    }
    Ok(result)
}

fn date(value: Option<&Value>) -> Result<String, Error> {
    let text = text(value, "date")?;
    if text.is_empty() {
        return Ok(text);
    }
    let Some(groups) = date_match(&text) else {
        return invalid("'date' must be YYYY, YYYY-MM or YYYY-MM-DD");
    };
    let year: i32 = groups.0.parse().unwrap_or(0);
    let month = groups.1.unwrap_or(1);
    let day = groups.2.unwrap_or(1);
    if !valid_date(year, month, day) {
        return invalid("'date' is not a valid calendar date");
    }
    Ok(text)
}

/// `(year, month, day)` of `YYYY[-MM[-DD]]`, no other characters.
fn date_match(text: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let bytes = text.as_bytes();
    if bytes.len() != 4 && bytes.len() != 7 && bytes.len() != 10 {
        return None;
    }
    let digits = |from: usize, to: usize| {
        text.get(from..to)
            .filter(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
            .map(str::to_owned)
    };
    let year = digits(0, 4)?;
    let (mut month, mut day) = (None, None);
    if bytes.len() >= 7 {
        if bytes[4] != b'-' {
            return None;
        }
        month = Some(digits(5, 7)?.parse().ok()?);
    }
    if bytes.len() == 10 {
        if bytes[7] != b'-' {
            return None;
        }
        day = Some(digits(8, 10)?.parse().ok()?);
    }
    Some((year, month, day))
}

fn valid_date(year: i32, month: u32, day: u32) -> bool {
    if !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if leap {
                29
            } else {
                28
            }
        }
    };
    day <= days
}

fn number(value: Option<&Value>) -> Result<u32, Error> {
    match value {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if value >= 1 && value <= u64::from(u32::MAX) => Ok(value as u32),
            _ => invalid("'number' must be a positive whole number"),
        },
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(0);
            }
            if !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return invalid("'number' must be a positive whole number");
            }
            match text.parse::<u64>() {
                Ok(value) if value >= 1 && value <= u64::from(u32::MAX) => Ok(value as u32),
                _ => invalid("'number' must be a positive whole number"),
            }
        }
        Some(_) => invalid("'number' must be a positive whole number"),
    }
}

fn valid_language(text: &str) -> bool {
    // `[A-Za-z]{2,3}(?:-[A-Za-z0-9]{1,8})*`
    let mut parts = text.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&first.len()) || !first.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    parts.all(|part| {
        (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn valid_url(text: &str) -> bool {
    // `https?://\S+$`
    ["http://", "https://"].iter().any(|prefix| {
        text.strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty() && !rest.chars().any(char::is_whitespace))
    })
}

/// Validate raw frontmatter: every known key present and checked, unknown keys kept in order.
pub fn normalize_meta(raw: &Map<String, Value>) -> Result<(Meta, Vec<(String, Value)>), Error> {
    let get = |key: &str| raw.get(key);
    let mut meta = Meta {
        number: number(get("number"))?,
        title: text(get("title"), "title")?,
        publication: text(get("publication"), "publication")?,
        date: date(get("date"))?,
        issue: text(get("issue"), "issue")?,
        page: text(get("page"), "page")?,
        authors: list(get("authors"), "authors")?,
        tags: list(get("tags"), "tags")?,
        language: text(get("language"), "language")?,
        source_url: text(get("source_url"), "source_url")?,
        status: text(get("status"), "status")?.to_lowercase(),
    };
    if meta.title.is_empty() {
        return invalid("'title' is required");
    }
    if meta.status.is_empty() {
        meta.status = "draft".to_owned();
    }
    if !STATUSES.contains(&meta.status.as_str()) {
        return invalid(format!("'status' must be one of: {}", STATUSES.join(", ")));
    }
    if !meta.language.is_empty() && !valid_language(&meta.language) {
        return invalid("'language' must be a language code such as 'id' or 'nl'");
    }
    if !meta.source_url.is_empty() && !valid_url(&meta.source_url) {
        return invalid("'source_url' must be an http(s) URL");
    }
    let extra = raw
        .iter()
        .filter(|(key, _)| !KNOWN_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Ok((meta, extra))
}

// --------------------------------------------------------------------------- serialisation

fn yaml_scalar(text: &str) -> String {
    if text.is_empty() {
        return "''".to_owned();
    }
    if text
        .chars()
        .any(|ch| !ch.is_ascii() && !YAML_UNICODE_OK.contains(&ch))
    {
        return yaml_escaped(text);
    }
    if needs_quotes(text) {
        format!("'{}'", text.replace('\'', "''"))
    } else {
        text.to_owned()
    }
}

/// PyYAML's rule: a character outside its non-ASCII set is escaped unless the emitter allows unicode (`allow_unicode`).
const YAML_UNICODE_OK: [char; 3] = ['\u{85}', '\u{a0}', '\u{2028}'];

fn yaml_escaped(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            ch if ch.is_ascii_control() || ch == '\u{feff}' => {
                out.push_str(&format!("\\x{:02X}", ch as u32))
            }
            ch if !ch.is_ascii() && !YAML_UNICODE_OK.contains(&ch) => {
                out.push_str(&format!("\\u{:04X}", ch as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Whether PyYAML's `safe_dump` would quote this string rather than emit it plain.
fn needs_quotes(text: &str) -> bool {
    if text != text.trim() || text.contains('\n') || text.chars().any(char::is_control) {
        return true;
    }
    // A plain scalar resolves to a bool, null, number or timestamp: it must be quoted to stay a string.
    let lower = text.to_lowercase();
    if matches!(
        lower.as_str(),
        "y" | "yes" | "n" | "no" | "true" | "false" | "on" | "off" | "null" | "~"
    ) {
        return true;
    }
    if is_number_like(text) {
        return true;
    }
    // Structure: indicators, ": ", " #", trailing ":", flow characters, document markers.
    let first = text.chars().next().unwrap_or(' ');
    if matches!(
        first,
        '-' | '?'
            | ':'
            | ','
            | '['
            | ']'
            | '{'
            | '}'
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        return true;
    }
    if text.contains(": ") || text.ends_with(':') || text.contains(" #") {
        return true;
    }
    if text.contains(['[', ']', '{', '}']) {
        return true;
    }
    if text == "---" || text == "..." {
        return true;
    }
    false
}

/// An integer or float as YAML reads it (`1`, `-2`, `3.5`, `1e5`, `0x10`, `1_000`).
fn is_number_like(text: &str) -> bool {
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    if unsigned.is_empty() {
        return false;
    }
    if unsigned.starts_with("0x") || unsigned.starts_with("0o") {
        return unsigned[2..].bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if let Some(rest) = unsigned.strip_prefix('.') {
        return !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit());
    }
    let cleaned: String = unsigned.chars().filter(|ch| *ch != '_').collect();
    let (mantissa, exponent) = match cleaned.split_once(['e', 'E']) {
        Some((left, right)) => (left, Some(right)),
        None => (cleaned.as_str(), None),
    };
    let mantissa_ok = {
        let mut parts = mantissa.splitn(2, '.');
        let whole = parts.next().unwrap_or("");
        let fraction = parts.next().unwrap_or("");
        !whole.is_empty()
            && whole.bytes().all(|byte| byte.is_ascii_digit())
            && fraction.bytes().all(|byte| byte.is_ascii_digit())
            && (parts.next().is_none())
    };
    let exponent_ok = exponent.is_none_or(|exp| {
        let digits = exp.strip_prefix(['-', '+']).unwrap_or(exp);
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    });
    mantissa_ok && exponent_ok
}

fn yaml_value(value: &Value, indent: usize) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => yaml_scalar(text),
        Value::Array(items) => {
            if items.is_empty() {
                return "[]".to_owned();
            }
            let mut out = String::new();
            for item in items {
                out.push('\n');
                out.push_str("- ");
                out.push_str(&yaml_value(item, indent + 2));
            }
            out
        }
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".to_owned();
            }
            let mut sorted: Vec<(&String, &Value)> = map.iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(b.0));
            let mut out = String::new();
            for (key, item) in sorted {
                out.push('\n');
                out.push_str(&" ".repeat(indent));
                out.push_str(&yaml_scalar(key));
                out.push(':');
                match item {
                    // A nested mapping indents its keys by two; a list keeps the parent's column.
                    Value::Object(_) => out.push_str(&yaml_value(item, indent + 2)),
                    Value::Array(items) if !items.is_empty() => {
                        out.push_str(&yaml_value(item, indent))
                    }
                    other => {
                        out.push(' ');
                        out.push_str(&yaml_value(other, indent));
                    }
                }
            }
            out
        }
    }
}

/// Serialise to `---\nfrontmatter\n---\nbody`. Empty known fields are omitted (except the title); unknown keys follow.
pub fn dump_document(meta: &Meta, body: &str, extra: &[(String, Value)]) -> String {
    let mut out = String::from("---\n");
    for key in KNOWN_KEYS {
        match key {
            "number" => {
                if meta.number > 0 {
                    out.push_str(&format!("number: {}\n", meta.number));
                }
            }
            "title" => out.push_str(&format!("title: {}\n", yaml_scalar(&meta.title))),
            "authors" => push_list(&mut out, "authors", &meta.authors),
            "tags" => push_list(&mut out, "tags", &meta.tags),
            other => {
                let value = meta.field(other);
                if !value.is_empty() {
                    out.push_str(&format!("{other}: {}\n", yaml_scalar(&value)));
                }
            }
        }
    }
    for (key, value) in extra {
        if KNOWN_KEYS.contains(&key.as_str()) {
            continue;
        }
        out.push_str(&yaml_scalar(key));
        out.push(':');
        match value {
            // A block value starts on the next line at column 0 (PyYAML's `zeta:\n- 1`), a scalar follows a space.
            Value::Object(_) => out.push_str(&yaml_value(value, 2)),
            Value::Array(items) if !items.is_empty() => out.push_str(&yaml_value(value, 0)),
            other => {
                out.push(' ');
                out.push_str(&yaml_value(other, 0));
            }
        }
        out.push('\n');
    }
    out.push_str("---\n");
    out.push_str(body.trim_matches('\n'));
    out.push('\n');
    out
}

fn push_list(out: &mut String, key: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    out.push_str(key);
    out.push_str(":\n");
    for item in items {
        out.push_str("- ");
        out.push_str(&yaml_scalar(item));
        out.push('\n');
    }
}

/// `<date>-<ascii title>`: the file name a new clipping gets.
pub fn slugify(title: &str, date: &str) -> String {
    let transliterated = deunicode::deunicode(title).to_lowercase();
    let mut ascii: String = transliterated
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    while ascii.contains("--") {
        ascii = ascii.replace("--", "-");
    }
    let ascii = ascii.trim_matches('-');
    let ascii: String = ascii.chars().take(80).collect();
    let ascii = ascii.trim_matches('-');
    let slug = [date, ascii]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "clipping".to_owned()
    } else {
        slug
    }
}

/// A file name the store accepts: `[a-z0-9][a-z0-9-]{0,119}`.
pub fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes.len() <= 120
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

// --------------------------------------------------------------------------- storage

pub struct Store {
    root: PathBuf,
    cache: BTreeMap<String, (i64, u64, Summary)>,
}

fn stat_key(path: &Path) -> Option<(i64, u64, f64)> {
    let stat = std::fs::metadata(path).ok()?;
    let mtime = stat.modified().ok()?;
    let mtime_ns = mtime
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| i64::try_from(value.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let seconds = mtime
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs_f64())
        .unwrap_or(0.0);
    Some((mtime_ns, stat.len(), seconds))
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            cache: BTreeMap::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, clipping_id: &str) -> Result<PathBuf, Error> {
        if !valid_id(clipping_id) {
            return Err(Error::NotFound);
        }
        Ok(self.root.join(format!("{clipping_id}.md")))
    }

    fn read(&self, path: &Path) -> Result<Clipping, Error> {
        let Some((_, size, mtime)) = stat_key(path) else {
            return Err(Error::NotFound);
        };
        if size > MAX_DOCUMENT_BYTES as u64 {
            return invalid(format!(
                "File is larger than {} MiB",
                MAX_DOCUMENT_BYTES / 1024 / 1024
            ));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|error| Error::Invalid(format!("file is not UTF-8 text: {error}")))?;
        let (raw, body) = parse_document(&text)?;
        let (meta, extra) = normalize_meta(&raw)?;
        let id = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Clipping {
            id,
            meta,
            body,
            extra,
            mtime,
        })
    }

    /// Every parseable clipping, newest `date` first (undated last, ties by title); unparseable files are reported.
    pub fn summaries(&mut self) -> (Vec<Summary>, Vec<(String, String)>) {
        let mut found = BTreeMap::new();
        let mut broken = Vec::new();
        let entries = std::fs::read_dir(&self.root);
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(entries) = entries {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(id) = name.strip_suffix(".md") else {
                    continue;
                };
                if !valid_id(id) || !entry.path().is_file() {
                    continue;
                }
                files.push((id.to_owned(), entry.path()));
            }
        }
        files.sort();
        for (id, path) in files {
            let Some((mtime_ns, size, _)) = stat_key(&path) else {
                continue;
            };
            if let Some((cached_ns, cached_size, summary)) = self.cache.get(&id)
                && *cached_ns == mtime_ns
                && *cached_size == size
            {
                found.insert(id.clone(), (mtime_ns, size, summary.clone()));
                continue;
            }
            match self.read(&path) {
                Ok(clipping) => {
                    let meta = clipping.meta.clone();
                    let mut parts = vec![
                        meta.title.clone(),
                        meta.publication.clone(),
                        meta.issue.clone(),
                    ];
                    parts.extend(meta.authors.iter().cloned());
                    parts.extend(meta.tags.iter().cloned());
                    parts.push(clipping.body.clone());
                    let haystack = parts.join("\n").to_lowercase();
                    let summary = Summary {
                        id: id.clone(),
                        meta,
                        mtime: clipping.mtime,
                        haystack,
                    };
                    found.insert(id, (mtime_ns, size, summary));
                }
                Err(error) => broken.push((id, error.to_string())),
            }
        }
        self.cache = found.clone();
        let mut ordered: Vec<Summary> = found.into_values().map(|entry| entry.2).collect();
        ordered.sort_by_key(|summary| summary.meta.title.to_lowercase());
        // Newest date first; the sort is stable, so undated rows keep the title order at the end.
        ordered.sort_by(|a, b| b.meta.date.cmp(&a.meta.date));
        (ordered, broken)
    }

    pub fn get(&self, clipping_id: &str) -> Result<Clipping, Error> {
        let path = self.path(clipping_id)?;
        self.read(&path)
    }

    pub fn read_raw(&self, clipping_id: &str) -> Result<String, Error> {
        let path = self.path(clipping_id)?;
        std::fs::read_to_string(&path).map_err(|_| Error::NotFound)
    }

    fn next_number(&mut self) -> u32 {
        let (summaries, _) = self.summaries();
        let mut highest = summaries.iter().map(|summary| summary.meta.number).max();
        if let Ok(entries) = std::fs::read_dir(self.root.join(TRASH_DIR)) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".md") {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(entry.path())
                    && let Ok((raw, _)) = parse_document(&text)
                    && let Ok(value) = number(raw.get("number"))
                {
                    highest = highest.max(Some(value));
                }
            }
        }
        highest.unwrap_or(0) + 1
    }

    pub fn create(
        &mut self,
        meta: &Meta,
        body: &str,
        extra: &[(String, Value)],
    ) -> Result<Clipping, Error> {
        let mut meta = meta.clone();
        meta.number = self.next_number();
        let text = dump_document(&meta, body, extra);
        if text.len() > MAX_DOCUMENT_BYTES {
            return invalid(format!(
                "Document is larger than {} MiB",
                MAX_DOCUMENT_BYTES / 1024 / 1024
            ));
        }
        std::fs::create_dir_all(&self.root).map_err(|error| Error::Invalid(error.to_string()))?;
        let base = slugify(&meta.title, &meta.date);
        for counter in 1..1000 {
            let mut candidate = if counter == 1 {
                base.clone()
            } else {
                format!("{base}-{counter}")
            };
            if !valid_id(&candidate) {
                candidate = format!(
                    "{}-{counter}",
                    candidate
                        .chars()
                        .take(110)
                        .collect::<String>()
                        .trim_end_matches('-')
                );
            }
            let path = self.root.join(format!("{candidate}.md"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    file.write_all(text.as_bytes())
                        .map_err(|error| Error::Invalid(error.to_string()))?;
                    return self.get(&candidate);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(Error::Invalid(error.to_string())),
            }
        }
        invalid("Could not find a free file name for this clipping")
    }

    pub fn update(
        &mut self,
        clipping_id: &str,
        meta: &Meta,
        body: &str,
        extra: &[(String, Value)],
    ) -> Result<Clipping, Error> {
        let path = self.path(clipping_id)?;
        if !path.is_file() {
            return Err(Error::NotFound);
        }
        let mut meta = meta.clone();
        let stored = self.get(clipping_id)?.meta.number;
        meta.number = if stored > 0 {
            stored
        } else {
            self.next_number()
        };
        let text = dump_document(&meta, body, extra);
        if text.len() > MAX_DOCUMENT_BYTES {
            return invalid(format!(
                "Document is larger than {} MiB",
                MAX_DOCUMENT_BYTES / 1024 / 1024
            ));
        }
        let tmp = path.with_file_name(format!(".{clipping_id}.tmp"));
        std::fs::write(&tmp, text).map_err(|error| Error::Invalid(error.to_string()))?;
        std::fs::rename(&tmp, &path).map_err(|error| Error::Invalid(error.to_string()))?;
        self.get(clipping_id)
    }

    /// Move the file to `.trash/` (never unlink).
    pub fn delete(&self, clipping_id: &str) -> Result<(), Error> {
        let path = self.path(clipping_id)?;
        if !path.is_file() {
            return Err(Error::NotFound);
        }
        let trash = self.root.join(TRASH_DIR);
        std::fs::create_dir_all(&trash).map_err(|error| Error::Invalid(error.to_string()))?;
        let stamp = stamp_now();
        std::fs::rename(&path, trash.join(format!("{stamp}_{clipping_id}.md")))
            .map_err(|error| Error::Invalid(error.to_string()))
    }
}

/// `YYYYMMDD_HHMMSS`, as the trash names use.
fn stamp_now() -> String {
    let now = chrono::Local::now();
    now.format("%Y%m%d_%H%M%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta_of(raw: &str) -> Meta {
        let (map, _) = parse_document(raw).expect("parses");
        normalize_meta(&map).expect("valid").0
    }

    #[test]
    fn ids_are_what_the_store_accepts() {
        for good in ["a", "0", "a-b", "1998-05-05-x", &"a".repeat(120)] {
            assert!(valid_id(good), "{good}");
        }
        for bad in ["", "A", "-a", "a_b", "a b", "../etc", &"a".repeat(121)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn dates_are_real_calendar_dates() {
        assert!(date_match("1998").is_some());
        assert!(date_match("1998-02").is_some());
        assert!(!valid_date(1998, 2, 29), "1998 is not a leap year");
        assert!(valid_date(2000, 2, 29));
        assert_eq!(
            date_match("1998-02-29"),
            Some(("1998".into(), Some(2), Some(29)))
        );
        assert!(!valid_date(1998, 13, 1));
    }

    #[test]
    fn numbers_are_quoted_so_they_stay_strings() {
        assert_eq!(yaml_scalar("1998"), "'1998'");
        assert_eq!(yaml_scalar("1998-05"), "1998-05");
        assert_eq!(yaml_scalar("yes"), "'yes'");
        assert_eq!(yaml_scalar("a: b"), "'a: b'");
        assert_eq!(yaml_scalar("plain title"), "plain title");
        assert_eq!(
            yaml_scalar("Pers dan \"Negara\" (1965)"),
            "Pers dan \"Negara\" (1965)"
        );
    }

    /// The Flask reference vectors (`tests/data/clippings.json`, generated on the live app's own code).
    #[test]
    fn flask_reference_vectors_match() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/clippings.json");
        let text = std::fs::read_to_string(&path).expect("reference vectors");
        let cases: Vec<serde_json::Value> = serde_json::from_str(&text).expect("json");
        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0;
        // One store for the whole run: create/update/delete build on each other exactly as the Flask script did.
        let mut store_case = StoreCase::new();
        for case in &cases {
            let name = case["case"].as_str().unwrap();
            let produced: Result<serde_json::Value, Error> = match name {
                "parse_no_frontmatter" => parse_document("Just text\n\nmore").map(pair),
                "parse_bom_crlf" => {
                    parse_document("\u{feff}---\r\ntitle: A\r\ntags: [x]\r\n---\r\nBody\r\n")
                        .map(pair)
                }
                "parse_open_fence" => parse_document("---\ntitle: A\nBody").map(pair),
                "parse_empty_frontmatter" => parse_document("---\n---\nbody\n").map(pair),
                "parse_body_keeps_blank_lines" => {
                    parse_document("---\ntitle: A\n---\n\n\nbody\n\n").map(pair)
                }
                "parse_not_mapping" => parse_document("---\n- a\n---\nbody").map(pair),
                "parse_bad_yaml" => parse_document("---\ntitle: [a\n---\nbody").map(pair),
                "parse_dots_fence" => parse_document("---\ntitle: A\n...\nbody").map(pair),
                "parse_unknown_keys" => {
                    parse_document("---\ntitle: A\nsource: x\nextra: 2\n---\nbody").map(pair)
                }
                n if n.starts_with("norm_")
                    || n.starts_with("err_")
                    || n == "date_yaml_date"
                    || n == "text_int"
                    || n == "text_float"
                    || n == "number_str_leading" =>
                {
                    normalize_case(name)
                }
                n if n.starts_with("dump_") => dump_case(name),
                n if n.starts_with("slug_") => slug_case(name),
                // The Markdown preview is rendered by pulldown-cmark, not markdown2, so those vectors are not compared (the
                // output differs cosmetically; see `clippings_admin::render_markdown`).
                n if n.starts_with("md_") => continue,
                n if n.starts_with("store_") => store_case.run(name),
                other => {
                    failures.push(format!("{other}: no Rust case"));
                    continue;
                }
            };
            checked += 1;
            let reference = if let Some(ok) = case.get("ok") {
                Ok(match ok {
                    serde_json::Value::Object(map) if map.len() == 1 && map.contains_key("Ok") => {
                        map["Ok"].clone()
                    }
                    other => other.clone(),
                })
            } else {
                Err(case["error"].as_str().unwrap_or("").to_owned())
            };
            let same = match (&reference, &produced) {
                (Ok(expected), Ok(actual)) => expected == actual,
                (Err(_), Err(_)) => true,
                _ => false,
            };
            if !same {
                failures.push(format!(
                    "{name}\n  flask: {}\n  rust:  {}",
                    serde_json::to_string(&reference).unwrap_or_default(),
                    match &produced {
                        Ok(value) => serde_json::to_string(value).unwrap_or_default(),
                        Err(error) => format!("{error:?}"),
                    }
                ));
            }
        }
        // 67 vectors, minus the 12 markdown2 preview cases.
        assert!(checked == 55, "only {checked} cases ran");
        assert!(
            failures.is_empty(),
            "{} case(s) differ:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    fn pair((raw, body): (Map<String, Value>, String)) -> serde_json::Value {
        serde_json::json!([raw, body])
    }

    fn raw_of(name: &str) -> Map<String, Value> {
        let text = match name {
            "norm_full" => {
                serde_json::json!({"number": 7, "title": "  T  ", "publication": "P", "date": "1998-05",
                "issue": "12", "page": "3", "authors": "A, B\nA", "tags": ["x", " x ", "y"], "language": "id",
                "source_url": "https://e.x/a?b=1", "status": "Published"})
            }
            "norm_minimal" => serde_json::json!({"title": "Only"}),
            "norm_extra" => {
                serde_json::json!({"title": "T", "custom": {"a": [1, 2]}, "number": "5"})
            }
            "err_no_title" => serde_json::json!({"title": "   "}),
            "err_title_bool" => serde_json::json!({"title": true}),
            "err_title_long" => serde_json::json!({"title": "x".repeat(301)}),
            "err_status" => serde_json::json!({"title": "T", "status": "live"}),
            "err_date" => serde_json::json!({"title": "T", "date": "1998-13"}),
            "err_date_shape" => serde_json::json!({"title": "T", "date": "05/1998"}),
            "err_language" => serde_json::json!({"title": "T", "language": "indonesian"}),
            "err_url" => serde_json::json!({"title": "T", "source_url": "ftp://x"}),
            "err_number" => serde_json::json!({"title": "T", "number": "0"}),
            "err_number_bool" => serde_json::json!({"title": "T", "number": true}),
            "err_authors_type" => serde_json::json!({"title": "T", "authors": 5}),
            "err_tag_long" => serde_json::json!({"title": "T", "tags": "x".repeat(201)}),
            "err_list_51" => {
                serde_json::json!({"title": "T", "tags": (0..51).map(|i| i.to_string()).collect::<Vec<_>>()})
            }
            "date_yaml_date" => serde_json::json!({"title": "T", "date": "1998-05-05"}),
            "text_int" => serde_json::json!({"title": "T", "issue": 42}),
            "text_float" => serde_json::json!({"title": "T", "page": 3.5}),
            "err_text_dict" => serde_json::json!({"title": "T", "publication": {"a": 1}}),
            "number_str_leading" => serde_json::json!({"title": "T", "number": "007"}),
            other => unreachable!("{other}"),
        };
        text.as_object().cloned().expect("object")
    }

    fn normalize_case(name: &str) -> Result<serde_json::Value, Error> {
        let raw = raw_of(name);
        let (meta, extra) = normalize_meta(&raw)?;
        Ok(match name {
            "norm_full" => serde_json::json!([meta_json(&meta), extra_json(&extra)]),
            "norm_extra" => serde_json::json!(extra_json(&extra)),
            "norm_minimal" => serde_json::json!(meta_json(&meta)),
            "number_str_leading" => serde_json::json!(meta.number),
            "date_yaml_date" => serde_json::json!(meta.date),
            "text_int" => serde_json::json!(meta.issue),
            "text_float" => serde_json::json!(meta.page),
            _ => serde_json::json!(null),
        })
    }

    fn meta_json(meta: &Meta) -> serde_json::Value {
        let mut map = Map::new();
        map.insert("number".into(), meta.number.into());
        map.insert("title".into(), meta.title.clone().into());
        map.insert("publication".into(), meta.publication.clone().into());
        map.insert("date".into(), meta.date.clone().into());
        map.insert("issue".into(), meta.issue.clone().into());
        map.insert("page".into(), meta.page.clone().into());
        map.insert("authors".into(), meta.authors.clone().into());
        map.insert("tags".into(), meta.tags.clone().into());
        map.insert("language".into(), meta.language.clone().into());
        map.insert("source_url".into(), meta.source_url.clone().into());
        map.insert("status".into(), meta.status.clone().into());
        serde_json::Value::Object(map)
    }

    fn extra_json(extra: &[(String, Value)]) -> serde_json::Value {
        let mut map = Map::new();
        for (key, value) in extra {
            map.insert(key.clone(), value.clone());
        }
        serde_json::Value::Object(map)
    }

    struct StoreCase {
        dir: std::path::PathBuf,
        store: Store,
    }

    impl StoreCase {
        /// The same fixture the Flask script built: four readable files, one unparseable, one invalid name, one
        /// non-Markdown file and one trash entry numbered 9.
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("clippings-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join(".trash")).unwrap();
            let doc = |title: &str, date: &str, status: Option<&str>| {
                let mut front = format!("---\ntitle: {title}\n");
                if !date.is_empty() {
                    front.push_str(&format!("date: {date}\n"));
                }
                if let Some(status) = status {
                    front.push_str(&format!("status: {status}\n"));
                }
                front.push_str("---\nbody of ");
                front.push_str(title);
                front.push('\n');
                front
            };
            std::fs::write(
                dir.join("b-second.md"),
                doc("Second", "1998-01-01", Some("draft")),
            )
            .unwrap();
            std::fs::write(
                dir.join("a-first.md"),
                doc("First", "1998-05-05", Some("published")),
            )
            .unwrap();
            std::fs::write(dir.join("c-undated.md"), doc("Aardvark", "", None)).unwrap();
            std::fs::write(dir.join("d-broken.md"), "---\ntitle: [x\n---\nbody").unwrap();
            std::fs::write(dir.join("e-badname.md"), doc("Bad Name", "", None)).unwrap();
            std::fs::write(dir.join("notmd.txt"), "ignored").unwrap();
            std::fs::write(
                dir.join(".trash").join("20260101_000000_old.md"),
                "---\nnumber: 9\ntitle: Old\n---\nbody",
            )
            .unwrap();
            let store = Store::new(dir.clone());
            Self { dir, store }
        }

        fn run(&mut self, name: &str) -> Result<serde_json::Value, Error> {
            let value = match name {
                "store_summaries_order" => serde_json::json!(self.grid()),
                "store_summaries_broken" => {
                    let (_, broken) = self.store.summaries();
                    let mut ids: Vec<String> = broken.into_iter().map(|entry| entry.0).collect();
                    ids.sort();
                    serde_json::json!(ids)
                }
                "store_next_number" => serde_json::json!(self.store.next_number()),
                "store_create" => {
                    let meta = meta_of(
                        "---\ntitle: ABRI Ditempatkan di Sekeliling Kampus\ndate: 1998-05-05\n---\n",
                    );
                    serde_json::json!(self.store.create(&meta, "new body", &[])?.id)
                }
                "store_create_collision" => {
                    let meta = meta_of("---\ntitle: First\ndate: 1998-05-05\n---\n");
                    serde_json::json!(self.store.create(&meta, "dup body", &[])?.id)
                }
                "store_update_number" => {
                    let meta = meta_of("---\ntitle: Aardvark\ndate: \n---\n");
                    serde_json::json!(
                        self.store
                            .update("c-undated", &meta, "new body", &[])?
                            .meta
                            .number
                    )
                }
                "store_delete_moves" => {
                    self.store.delete("b-second")?;
                    // The reference listed the trash straight after a single delete; show the entry that delete made.
                    let mut names: Vec<String> = std::fs::read_dir(self.dir.join(".trash"))
                        .unwrap()
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| name.ends_with("_b-second.md"))
                        .collect();
                    names.sort();
                    serde_json::json!(
                        names
                            .last()
                            .map(|name| name.chars().skip(15).collect::<String>())
                            .unwrap_or_default()
                    )
                }
                "store_read_raw" => serde_json::json!(
                    self.store
                        .read_raw("c-undated")?
                        .chars()
                        .take(20)
                        .collect::<String>()
                ),
                "store_get_missing" => return Err(self.store.get("nope").unwrap_err()),
                "store_get_bad_id" => return Err(self.store.get("../etc").unwrap_err()),
                "store_file_text" => {
                    serde_json::json!(std::fs::read_to_string(self.dir.join("a-first.md")).unwrap())
                }
                other => unreachable!("{other}"),
            };
            Ok(value)
        }

        fn grid(&mut self) -> Vec<String> {
            self.store
                .summaries()
                .0
                .into_iter()
                .map(|summary| summary.id)
                .collect()
        }
    }

    fn dump_meta() -> Meta {
        Meta {
            number: 3,
            title: "T".into(),
            publication: "P".into(),
            date: "1998-05-05".into(),
            issue: "1".into(),
            page: "2".into(),
            authors: vec!["B, A".into(), "C".into()],
            tags: vec!["t1".into()],
            language: "id".into(),
            source_url: "https://e.x/a".into(),
            status: "draft".into(),
        }
    }

    fn dump_case(name: &str) -> Result<serde_json::Value, Error> {
        let meta = dump_meta();
        let document = match name {
            "dump_full" => dump_document(&meta, "\n\nBody one\n\nBody two\n\n", &[]),
            "dump_extra" => dump_document(
                &Meta {
                    title: "T2".into(),
                    ..meta.clone()
                },
                "b",
                &[
                    ("zeta".into(), serde_json::json!([1, 2])),
                    ("alpha".into(), serde_json::json!("x")),
                ],
            ),
            "dump_date_ym" => dump_document(
                &Meta {
                    date: "1998-05".into(),
                    ..meta.clone()
                },
                "b",
                &[],
            ),
            "dump_date_y" => dump_document(
                &Meta {
                    date: "1998".into(),
                    ..meta.clone()
                },
                "b",
                &[],
            ),
            "dump_no_date" => dump_document(
                &Meta {
                    date: String::new(),
                    ..meta.clone()
                },
                "b",
                &[],
            ),
            "dump_title_only" => dump_document(
                &Meta {
                    title: "Only".into(),
                    ..Meta::default()
                },
                "body\n",
                &[],
            ),
            "dump_unicode" => dump_document(
                &Meta {
                    title: "Pers dan \"Negara\" (1965)".to_owned(),
                    ..meta.clone()
                },
                "b",
                &[],
            ),
            "dump_empty_body" => dump_document(&meta, "", &[]),
            "dump_colon_title" => dump_document(
                &Meta {
                    title: "a: b # c".into(),
                    ..meta.clone()
                },
                "b",
                &[],
            ),
            other => unreachable!("{other}"),
        };
        Ok(serde_json::json!(document))
    }

    fn slug_case(name: &str) -> Result<serde_json::Value, Error> {
        Ok(serde_json::json!(match name {
            "slug_basic" => slugify("ABRI Ditempatkan di Sekeliling Kampus", "1998-05-05"),
            "slug_accents" => slugify("Perään — naïve café", "1998"),
            "slug_punct" => slugify("!!! ???", ""),
            "slug_long" => slugify(&"x".repeat(120), "1998"),
            "slug_nonlatin" => slugify("日本語 テキスト", ""),
            other => unreachable!("{other}"),
        }))
    }
}
