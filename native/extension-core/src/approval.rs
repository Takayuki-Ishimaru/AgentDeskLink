use super::{Reply, request_string};
use serde_json::{Value, json};

pub(super) fn only_keys(value: &Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.keys().all(|key| keys.contains(&key.as_str())))
}

fn bounded_text(value: &Value, max: usize) -> Option<&str> {
    let text = value.as_str()?;
    (text.encode_utf16().count() <= max
        && !text
            .chars()
            .any(|ch| matches!(ch, '\0'..='\u{1f}' | '\u{7f}')))
    .then_some(text)
}

pub(super) fn uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, value)| match index {
            8 | 13 | 18 | 23 => *value == b'-',
            14 => matches!(value, b'1'..=b'8'),
            19 => matches!(value.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
            _ => value.is_ascii_hexdigit(),
        })
}

fn safe_integer(value: &Value) -> Option<f64> {
    let value = value.as_f64()?;
    (value.is_finite() && value.abs() <= 9_007_199_254_740_991.0 && value.fract() == 0.0)
        .then_some(value)
}

fn value_shape(value: &Value) -> bool {
    if !only_keys(value, &["kind", "length", "preview"])
        || !safe_integer(&value["length"]).is_some_and(|n| (0.0..=1_000_000.0).contains(&n))
    {
        return false;
    }
    match value["kind"].as_str() {
        Some("secret") => value.get("preview").is_none(),
        Some("public") => value["preview"]
            .as_str()
            .is_some_and(|s| s.encode_utf16().count() <= 4096 && !s.contains('\0')),
        _ => false,
    }
}

fn parse_summary(raw: &Value) -> Option<Value> {
    if !only_keys(
        raw,
        &[
            "action",
            "surface",
            "target",
            "origin",
            "application",
            "role",
            "name",
            "risk",
            "value",
            "details",
            "grant",
        ],
    ) || raw.to_string().len() > 8_192
    {
        return None;
    }
    let surface = raw["surface"]
        .as_str()
        .filter(|v| matches!(*v, "browser" | "desktop"))?;
    let risk = raw["risk"]
        .as_str()
        .filter(|v| matches!(*v, "consequential" | "credential"))?;
    let action = bounded_text(&raw["action"], 64).filter(|s| !s.is_empty())?;
    let target = bounded_text(&raw["target"], 256).filter(|s| !s.is_empty())?;
    let role = bounded_text(&raw["role"], 100);
    let name = bounded_text(&raw["name"], 128);
    if ["role", "name"]
        .into_iter()
        .any(|key| raw.get(key).is_some_and(|v| !v.is_string()))
    {
        return None;
    }
    let mut summary =
        json!({ "action": action, "surface": surface, "target": target, "risk": risk });
    if surface == "desktop" {
        if raw.get("origin").is_some()
            || role.is_none()
            || name.is_none()
            || risk != "consequential"
        {
            return None;
        }
        summary["application"] =
            json!(bounded_text(&raw["application"], 128).filter(|s| !s.is_empty())?);
    } else {
        if raw.get("application").is_some() {
            return None;
        }
        summary["origin"] = json!(bounded_text(&raw["origin"], 256).filter(|s| !s.is_empty())?);
    }
    for (key, field) in [("role", role), ("name", name)] {
        if let Some(value) = field.filter(|s| !s.is_empty()) {
            summary[key] = json!(value);
        }
    }
    if let Some(details) = raw.get("details") {
        if !details.as_array().is_some_and(|items| {
            items.len() <= 25
                && items.iter().all(|item| {
                    item.as_str()
                        .is_some_and(|d| d.encode_utf16().count() <= 8192 && !d.contains('\0'))
                })
        }) {
            return None;
        }
        summary["details"] = details.clone();
    }
    if let Some(value) = raw.get("value") {
        if !value_shape(value) {
            return None;
        }
        summary["value"] = value.clone();
    }
    if let Some(grant) = raw.get("grant") {
        site_write_scope(raw)?;
        summary["grant"] = grant.clone();
    }
    Some(summary)
}

pub(super) fn site_write_scope(summary: &Value) -> Option<&str> {
    let grant = summary.get("grant")?;
    if !only_keys(grant, &["scope", "origin"])
        || grant["scope"] != "site_writes"
        || summary["surface"] != "browser"
        || summary["risk"] != "consequential"
        || summary["value"]["kind"] == "secret"
        || !matches!(
            summary["action"].as_str(),
            Some("send_request" | "click" | "press")
        )
    {
        return None;
    }
    grant["origin"]
        .as_str()
        .filter(|origin| origin.encode_utf16().count() <= 256)
}

fn parse_entry(payload: &str, now: f64) -> Option<Value> {
    let raw: Value = serde_json::from_str(payload).ok()?;
    if !only_keys(
        &raw,
        &[
            "v",
            "request_id",
            "server_id",
            "control_epoch",
            "binding",
            "expires_at",
            "summary",
        ],
    ) || raw["v"].as_f64() != Some(1.0)
    {
        return None;
    }
    let id = raw["request_id"].as_str().filter(|value| uuid(value))?;
    let server_id = raw["server_id"].as_str().filter(|value| uuid(value))?;
    let epoch = raw["control_epoch"].as_str().filter(|value| uuid(value))?;
    let binding = raw["binding"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let expires_at = safe_integer(&raw["expires_at"])
        .filter(|expires| *expires > now && *expires <= now + 120_000.0)?;
    let summary = parse_summary(&raw["summary"])?;
    Some(
        json!({ "id": id, "serverId": server_id, "epoch": epoch, "binding": binding, "expiresAt": expires_at, "summary": summary }),
    )
}

pub fn parse(request: &Value) -> Reply {
    let payload = request_string(request, "payload")?;
    let now = safe_integer(&request["now"]).ok_or_else(|| "invalid approval clock".to_owned())?;
    Ok(parse_entry(payload, now).unwrap_or(Value::Null))
}

pub fn visible_text(request: &Value) -> Reply {
    let text = request_string(request, "text")?;
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\0'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{61c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {
                use std::fmt::Write;
                write!(&mut escaped, "\\u{:04x}", u32::from(ch)).unwrap();
            }
            _ => escaped.push(ch),
        }
    }
    Ok(json!(escaped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_payload_checks_expiry_types_and_standing_scope() {
        let uuid = "11111111-1111-4111-8111-111111111111";
        let mut entry = json!({
            "v": 1,
            "request_id": uuid,
            "server_id": uuid,
            "control_epoch": uuid,
            "binding": "a".repeat(64),
            "expires_at": 120_100,
            "summary": {
                "action": "send_request",
                "target": "site",
                "surface": "browser",
                "origin": "https://example.com",
                "risk": "consequential",
                "grant": { "scope": "site_writes", "origin": "https://example.com" }
            }
        });
        assert!(parse_entry(&entry.to_string(), 100.0).is_some());
        assert!(parse_entry(&entry.to_string(), 99.0).is_none());
        assert!(parse_entry(&entry.to_string(), 120_100.0).is_none());
        entry["summary"]["risk"] = json!(["consequential"]);
        assert!(parse_entry(&entry.to_string(), 100.0).is_none());
        entry["summary"]["risk"] = json!("consequential");
        entry["summary"]["value"] = json!({"kind":"secret","length":1});
        assert!(parse_entry(&entry.to_string(), 100.0).is_none());
    }
}
