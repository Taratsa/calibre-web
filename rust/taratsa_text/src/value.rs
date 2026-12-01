//! An ordered JSON-like value that serializes the way Python's `json.dumps(value, ensure_ascii=False,
//! separators=(",", ":"))` does, so the Rust corpus rebuild writes the files the Python store wrote, byte for byte.
//!
//! The statistics builders return this instead of Python objects: the PyO3 module converts it to dicts and lists, the
//! backend writes it to disk. Keys keep insertion order (a Python `dict`); integer keys are written as their decimal
//! text, which is what `json.dumps` does with them.

use std::fmt::Write;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Value>),
    Map(Map),
}

/// Insertion-ordered string-keyed map.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Map(pub Vec<(String, Value)>);

impl Map {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Append `key`; every key of the builders is unique, so no replace is needed.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.0.push((key.into(), value.into()));
    }
}

impl From<Map> for Value {
    fn from(map: Map) -> Self {
        Value::Map(map)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Bool(value)
    }
}

macro_rules! from_int {
    ($($type:ty),*) => {$(
        impl From<$type> for Value {
            fn from(value: $type) -> Self {
                Value::Int(value as i64)
            }
        }
    )*};
}
from_int!(i64, u64, u32, usize);

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Value::Float(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::Str(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::Str(value)
    }
}

impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Value::List(value)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Value::Null, Into::into)
    }
}

/// `[a, b, ...]`.
pub fn list<const N: usize>(items: [Value; N]) -> Value {
    Value::List(items.into())
}

impl Value {
    /// `json.dumps(self, ensure_ascii=False, separators=(",", ":"))`.
    pub fn dumps(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            Value::Int(number) => {
                let _ = write!(out, "{number}");
            }
            Value::Float(number) => out.push_str(&float(*number)),
            Value::Str(text) => string(out, text),
            Value::List(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Value::Map(map) => {
                out.push('{');
                for (index, (key, item)) in map.0.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    string(out, key);
                    out.push(':');
                    item.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// Python's `ESCAPE` regex for `ensure_ascii=False`: `"`, `\` and the C0 controls only.
fn string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// `repr(float)`: shortest round-trip digits, fixed notation for a decimal exponent in -4..16, `<mantissa>e±NN`
/// outside it, and a `.0` on an integral value.
pub fn float(number: f64) -> String {
    if !number.is_finite() {
        return if number.is_nan() {
            "NaN".to_owned()
        } else if number > 0.0 {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if number == 0.0 {
        return if number.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned();
    }
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("{:e} writes an exponent");
    let exponent: i32 = exponent.parse().expect("{:e} writes an integer exponent");
    if (-4..16).contains(&exponent) {
        let fixed = format!("{number}");
        return if fixed.contains('.') {
            fixed
        } else {
            format!("{fixed}.0")
        };
    }
    format!(
        "{mantissa}e{}{:02}",
        if exponent < 0 { '-' } else { '+' },
        exponent.unsigned_abs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values are CPython's `json.dumps(..., ensure_ascii=False, separators=(",", ":"))`.
    #[test]
    fn dumps_matches_python() {
        let mut map = Map::new();
        map.set("a", 1u64);
        map.set("é\u{7f}\"\\\n\u{1}", "x–y");
        map.set(
            "f",
            list([0.5.into(), 1.0.into(), 1e-5.into(), 1e16.into()]),
        );
        map.set("n", Value::Null);
        assert_eq!(
            Value::Map(map).dumps(),
            "{\"a\":1,\"é\u{7f}\\\"\\\\\\n\\u0001\":\"x–y\",\"f\":[0.5,1.0,1e-05,1e+16],\"n\":null}"
        );
    }
}
