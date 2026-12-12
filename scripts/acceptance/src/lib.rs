//! Acceptance harness for the Rust AgentDeskLink server: a scripted MCP client that drives
//! a dummy business app through a real browser and a native macOS fixture. Dummy data only.
//! Nothing here calls a model API; model usage is never measured.

pub mod actor;
pub mod build_macos;
pub mod compare;
pub mod demo;
pub mod mcp;
pub mod model;
pub mod native_fixture;
pub mod run;
pub mod scenarios;
pub mod summarize;
pub mod web_fixture;

use serde_json::{Number, Value};
use sha2::{Digest, Sha256};

/// A JSON number the way JavaScript prints it: integral values stay integers.
pub fn num(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        Value::from(value as i64)
    } else {
        Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

/// Structural equality in which numbers compare by value, like the JavaScript original.
pub fn deep_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| deep_equal(p, q)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| deep_equal(v, w)))
        }
        _ => a == b,
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn write_json(path: &std::path::Path, value: &Value) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    text.push('\n');
    std::fs::write(path, text)
}
