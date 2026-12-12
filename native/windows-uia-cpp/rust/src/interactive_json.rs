//! Borrowed typed views of parsed request JSON for the interactive-input policy
//! evaluator. Integer and floating conversions follow the parser's number
//! classes: unsigned values above i64::MAX wrap, as the original C++ cast did.

use crate::interactive::{JsonKind, JsonValue};
use crate::json::Json;
use std::ffi::c_void;

/// Borrows `value` for the policy evaluator; keep it alive and unmoved while
/// the returned view is used.
pub(crate) fn wire(value: &Json) -> JsonValue {
    let mut out = JsonValue {
        node: std::ptr::from_ref(value).cast::<c_void>(),
        text: std::ptr::null(),
        len: 0,
        integer: 0,
        number: 0.0,
        kind: JsonKind::Null,
    };
    match value {
        Json::Object(_) | Json::Array(_) => {
            out.kind = if value.is_object() { JsonKind::Object } else { JsonKind::Array };
            out.len = value.len();
        }
        Json::Str(text) => {
            out.kind = JsonKind::String;
            out.text = text.as_ptr();
            out.len = text.len();
        }
        Json::Bool(flag) => {
            out.kind = JsonKind::Boolean;
            out.integer = i64::from(*flag);
        }
        Json::Int(_) | Json::UInt(_) => {
            out.kind = JsonKind::Integer;
            out.integer = value.as_i64_wrapping().unwrap_or(0);
            out.number = value.as_f64().unwrap_or(0.0);
        }
        Json::Float(number) => {
            out.kind = JsonKind::Number;
            out.number = *number;
        }
        Json::Null => {}
    }
    out
}

fn missing() -> JsonValue {
    JsonValue {
        node: std::ptr::null(),
        text: std::ptr::null(),
        len: 0,
        integer: 0,
        number: 0.0,
        kind: JsonKind::Missing,
    }
}

/// Reads an object member by byte key, or an array element when `key` is null.
///
/// # Safety
/// `node` is null or a `Json` borrowed through `wire`; a non-null `key` points
/// to `length` readable bytes.
pub(crate) unsafe extern "C" fn read(
    node: *const c_void,
    key: *const u8,
    length: usize,
    index: usize,
) -> JsonValue {
    if node.is_null() {
        return missing();
    }
    let value = unsafe { &*node.cast::<Json>() };
    if !key.is_null() {
        let name = unsafe { std::slice::from_raw_parts(key, length) };
        return std::str::from_utf8(name)
            .ok()
            .and_then(|name| value.get(name))
            .map_or_else(missing, wire);
    }
    value.array_get(index).map_or_else(missing, wire)
}
