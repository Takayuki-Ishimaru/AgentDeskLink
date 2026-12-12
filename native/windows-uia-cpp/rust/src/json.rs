//! Minimal JSON value, parser and serializer with the observable behavior the
//! helper's wire contract depends on: strict RFC 8259 input, last duplicate key
//! wins, signed/unsigned/floating number classes, objects ordered by key bytes
//! and compact output that keeps UTF-8 text unescaped.

use std::collections::BTreeMap;
use std::fmt::Write as _;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

const MAX_DEPTH: usize = 1024;

impl Json {
    pub fn object() -> Self {
        Json::Object(BTreeMap::new())
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Json::Object(_))
    }

    /// Signed or unsigned integral number (not a floating number).
    pub fn is_integer(&self) -> bool {
        matches!(self, Json::Int(_) | Json::UInt(_))
    }

    pub fn is_number(&self) -> bool {
        matches!(self, Json::Int(_) | Json::UInt(_) | Json::Float(_))
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Integer conversion with two's-complement wrapping for values above
    /// i64::MAX, as a C++ static_cast of an unsigned JSON integer does.
    pub fn as_i64_wrapping(&self) -> Option<i64> {
        match self {
            Json::Int(value) => Some(*value),
            Json::UInt(value) => Some(*value as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Int(value) => Some(*value as f64),
            Json::UInt(value) => Some(*value as f64),
            Json::Float(value) => Some(*value),
            _ => None,
        }
    }

    /// Number of members of an object or elements of an array, else zero or one
    /// like a scalar JSON value.
    pub fn len(&self) -> usize {
        match self {
            Json::Object(map) => map.len(),
            Json::Array(items) => items.len(),
            Json::Null => 0,
            _ => 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(map) => map.get(key),
            _ => None,
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn set(&mut self, key: &str, value: impl Into<Json>) {
        if let Json::Object(map) = self {
            map.insert(key.to_owned(), value.into());
        }
    }

    #[cfg(test)]
    pub fn remove(&mut self, key: &str) -> Option<Json> {
        match self {
            Json::Object(map) => map.remove(key),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn push(&mut self, value: impl Into<Json>) {
        if let Json::Array(items) = self {
            items.push(value.into());
        }
    }

    pub fn array_get(&self, index: usize) -> Option<&Json> {
        match self {
            Json::Array(items) => items.get(index),
            _ => None,
        }
    }

    pub fn parse(text: &str) -> Result<Json, ()> {
        // A leading UTF-8 byte order mark is skipped, as the established parser does.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut parser = Parser {
            bytes: text.as_bytes(),
            at: 0,
        };
        parser.skip_space();
        let value = parser.value(0)?;
        parser.skip_space();
        if parser.at == parser.bytes.len() {
            Ok(value)
        } else {
            Err(())
        }
    }

    /// Parses UTF-8 bytes; invalid UTF-8 anywhere is a parse error.
    pub fn parse_bytes(bytes: &[u8]) -> Result<Json, ()> {
        Json::parse(std::str::from_utf8(bytes).map_err(|_| ())?)
    }

    pub fn dump(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(true) => out.push_str("true"),
            Json::Bool(false) => out.push_str("false"),
            Json::Int(value) => {
                let _ = write!(out, "{value}");
            }
            Json::UInt(value) => {
                let _ = write!(out, "{value}");
            }
            Json::Float(value) => {
                if value.is_finite() {
                    let _ = write!(out, "{value:?}");
                } else {
                    out.push_str("null");
                }
            }
            Json::Str(text) => write_string(text, out),
            Json::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Object(map) => {
                out.push('{');
                for (index, (key, item)) in map.iter().enumerate() {
                    if index != 0 {
                        out.push(',');
                    }
                    write_string(key, out);
                    out.push(':');
                    item.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Json::Bool(value)
    }
}
impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Json::Str(value.to_owned())
    }
}
impl From<String> for Json {
    fn from(value: String) -> Self {
        Json::Str(value)
    }
}
impl From<&String> for Json {
    fn from(value: &String) -> Self {
        Json::Str(value.clone())
    }
}
impl From<i32> for Json {
    fn from(value: i32) -> Self {
        Json::Int(i64::from(value))
    }
}
impl From<i64> for Json {
    fn from(value: i64) -> Self {
        Json::Int(value)
    }
}
impl From<u32> for Json {
    fn from(value: u32) -> Self {
        Json::Int(i64::from(value))
    }
}
impl From<u64> for Json {
    fn from(value: u64) -> Self {
        Json::UInt(value)
    }
}
impl From<usize> for Json {
    fn from(value: usize) -> Self {
        Json::UInt(value as u64)
    }
}
impl From<Vec<Json>> for Json {
    fn from(value: Vec<Json>) -> Self {
        Json::Array(value)
    }
}
impl From<Vec<String>> for Json {
    fn from(value: Vec<String>) -> Self {
        Json::Array(value.into_iter().map(Json::Str).collect())
    }
}

/// Builds an object from key/value pairs.
pub fn object<const N: usize>(members: [(&str, Json); N]) -> Json {
    let mut map = BTreeMap::new();
    for (key, value) in members {
        map.insert(key.to_owned(), value);
    }
    Json::Object(map)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.at) == Some(&byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn literal(&mut self, word: &[u8], value: Json) -> Result<Json, ()> {
        if self.bytes[self.at..].starts_with(word) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(())
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, ()> {
        if depth > MAX_DEPTH {
            return Err(());
        }
        match self.bytes.get(self.at).copied().ok_or(())? {
            b'{' => {
                self.at += 1;
                let mut map = BTreeMap::new();
                self.skip_space();
                if self.eat(b'}') {
                    return Ok(Json::Object(map));
                }
                loop {
                    self.skip_space();
                    if self.bytes.get(self.at) != Some(&b'"') {
                        return Err(());
                    }
                    let key = self.string()?;
                    self.skip_space();
                    if !self.eat(b':') {
                        return Err(());
                    }
                    self.skip_space();
                    let value = self.value(depth + 1)?;
                    map.insert(key, value);
                    self.skip_space();
                    if self.eat(b',') {
                        continue;
                    }
                    if self.eat(b'}') {
                        return Ok(Json::Object(map));
                    }
                    return Err(());
                }
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.skip_space();
                if self.eat(b']') {
                    return Ok(Json::Array(items));
                }
                loop {
                    self.skip_space();
                    items.push(self.value(depth + 1)?);
                    self.skip_space();
                    if self.eat(b',') {
                        continue;
                    }
                    if self.eat(b']') {
                        return Ok(Json::Array(items));
                    }
                    return Err(());
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.literal(b"true", Json::Bool(true)),
            b'f' => self.literal(b"false", Json::Bool(false)),
            b'n' => self.literal(b"null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err(()),
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.at;
        while matches!(self.bytes.get(self.at), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.at - start
    }

    fn number(&mut self) -> Result<Json, ()> {
        let start = self.at;
        let negative = self.eat(b'-');
        match self.bytes.get(self.at) {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err(()),
        }
        let mut integral = true;
        if self.eat(b'.') {
            integral = false;
            if self.digits() == 0 {
                return Err(());
            }
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            integral = false;
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if self.digits() == 0 {
                return Err(());
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).map_err(|_| ())?;
        if integral {
            if negative {
                if let Ok(value) = text.parse::<i64>() {
                    return Ok(Json::Int(value));
                }
            } else if let Ok(value) = text.parse::<i64>() {
                return Ok(Json::Int(value));
            } else if let Ok(value) = text.parse::<u64>() {
                return Ok(Json::UInt(value));
            }
        }
        text.parse::<f64>().map(Json::Float).map_err(|_| ())
    }

    fn hex4(&mut self) -> Result<u32, ()> {
        let digits = self.bytes.get(self.at..self.at + 4).ok_or(())?;
        let mut value = 0;
        for &digit in digits {
            value = value * 16 + (digit as char).to_digit(16).ok_or(())?;
        }
        self.at += 4;
        Ok(value)
    }

    fn string(&mut self) -> Result<String, ()> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let run_start = self.at;
            while let Some(&byte) = self.bytes.get(self.at) {
                if byte == b'"' || byte == b'\\' || byte < 0x20 {
                    break;
                }
                self.at += 1;
            }
            out.push_str(std::str::from_utf8(&self.bytes[run_start..self.at]).map_err(|_| ())?);
            match self.bytes.get(self.at).copied().ok_or(())? {
                b'"' => {
                    self.at += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.at += 1;
                    let escape = self.bytes.get(self.at).copied().ok_or(())?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&first) {
                                if !self.bytes[self.at..].starts_with(b"\\u") {
                                    return Err(());
                                }
                                self.at += 2;
                                let second = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&second) {
                                    return Err(());
                                }
                                0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                            } else if (0xdc00..0xe000).contains(&first) {
                                return Err(());
                            } else {
                                first
                            };
                            out.push(char::from_u32(code).ok_or(())?);
                        }
                        _ => return Err(()),
                    }
                }
                _ => return Err(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_are_ordered_by_key_bytes_and_text_stays_unescaped() {
        let value = Json::parse(r#"{"b":1,"a":"日本\u0001\n","a":"x"}"#).unwrap();
        assert_eq!(value.dump(), r#"{"a":"x","b":1}"#);
        assert_eq!(Json::from("日本\u{1}\n\"\\").dump(), "\"日本\\u0001\\n\\\"\\\\\"");
    }

    #[test]
    fn number_classes_follow_the_established_conversions() {
        assert_eq!(Json::parse("42").unwrap(), Json::Int(42));
        assert_eq!(Json::parse("18446744073709551615").unwrap(), Json::UInt(u64::MAX));
        assert!(matches!(Json::parse("1.0").unwrap(), Json::Float(_)));
        assert!(matches!(Json::parse("1e2").unwrap(), Json::Float(_)));
        assert!(matches!(Json::parse("18446744073709551616").unwrap(), Json::Float(_)));
        assert_eq!(Json::parse("18446744073709551615").unwrap().as_i64_wrapping(), Some(-1));
    }

    #[test]
    fn malformed_text_is_rejected() {
        for text in ["", "{", "[]x", "{\"a\":}", "\"\u{1}\"", "01", "1.", "\"\\ud800\"", "nul", "{'a':1}"] {
            assert!(Json::parse(text).is_err(), "{text:?}");
        }
        assert_eq!(Json::parse(" [1, 2] \n").unwrap().len(), 2);
        assert!(Json::parse_bytes(b"\"\xff\"").is_err());
        assert_eq!(Json::parse(r#""\u0000""#).unwrap().as_str(), Some("\0"));
    }
}
