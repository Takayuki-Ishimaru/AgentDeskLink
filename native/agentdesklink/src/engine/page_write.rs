use std::collections::BTreeSet;
use std::fmt;

use adl_chromium_driver::WriteMedia;
use percent_encoding::percent_decode_str;
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use serde_json::{Value, json, value::RawValue};
use url::Url;

use super::{
    ApprovalView, DENIED, Failure, LIMIT, approval_text, approval_view, is_invisible_approval_character,
    secret_marker,
};
use crate::privacy::mask_opaque_path;

// Bounds stricter than the Node `describeHeldRequest` (24 fields + header line, 8192 bytes of
// details, JSON depth 16): the Rust summary is one body line, so the byte budget covers it all,
// and anything that does not fit is refused instead of shortened, exactly like the Node version.
const MAX_DETAILS: usize = 25;
const MAX_DETAIL_BYTES: usize = 6_000;
const MAX_DEPTH: usize = 12;
const HIDDEN: &str = "[redacted]";

#[cfg(test)]
fn describe(
    destination: &Url,
    method: &str,
    media: Option<WriteMedia>,
    content_type: Option<&str>,
    body: &[u8],
    origin: &str,
) -> Result<(Value, Value), Failure> {
    describe_with(destination, method, media, content_type, body, origin, false)
}

pub(super) fn describe_with(
    destination: &Url,
    method: &str,
    media: Option<WriteMedia>,
    content_type: Option<&str>,
    body: &[u8],
    origin: &str,
    allow: bool,
) -> Result<(Value, Value), Failure> {
    if destination.origin().ascii_serialization() != origin || approval_text(origin, allow) != origin {
        return Err(DENIED);
    }
    let decoded_path = percent_decode_str(destination.path())
        .decode_utf8()
        .map_err(|_| LIMIT)?;
    // Opaque path tokens (reset, invite and magic links) are masked like secret values.
    let (raw_masked, opaque) = mask_opaque_path(destination.path());
    let (decoded_masked, _) = mask_opaque_path(&decoded_path);
    let visible_path = approval_text(&decoded_masked, allow);
    let changed = visible_path != decoded_masked;
    let mut private = changed || opaque;
    let path = if changed { &visible_path } else { &raw_masked };
    let target = format!("{method} {path}");
    if target.encode_utf16().count() > 256 {
        return Err(LIMIT);
    }

    let mut details = Vec::new();
    for (key, value) in destination.query_pairs() {
        if details.len() >= MAX_DETAILS - 1 {
            return Err(LIMIT);
        }
        details.push(describe_field("Query", &key, &value, &mut private, allow)?);
    }
    match (media, content_type) {
        (Some(WriteMedia::Json), Some(content_type)) => {
            let raw = serde_json::from_slice::<&RawValue>(body).map_err(|_| LIMIT)?;
            let rendered = render(raw, "", 0, &mut private, allow)?;
            details.push(format!("Body ({content_type}): {rendered}"));
        }
        (Some(WriteMedia::Form), Some(content_type)) => {
            if body.is_empty() {
                details.push(format!("Body ({content_type}): (no fields)"));
            } else {
                details.push(format!("Body ({content_type})"));
            }
            if body.iter().enumerate().any(|(index, &byte)| {
                byte == b'%'
                    && !body
                        .get(index + 1..index + 3)
                        .is_some_and(|escape| escape.iter().all(u8::is_ascii_hexdigit))
            }) {
                return Err(LIMIT);
            }
            for (key, value) in url::form_urlencoded::parse(body) {
                if details.len() >= MAX_DETAILS {
                    return Err(LIMIT);
                }
                details.push(describe_field("Field", &key, &value, &mut private, allow)?);
            }
        }
        (Some(WriteMedia::Text), Some(content_type)) => {
            let text = std::str::from_utf8(body).map_err(|_| LIMIT)?;
            let trimmed = text.trim_start_matches(|ch: char| {
                ch.is_whitespace() || is_invisible_approval_character(ch)
            });
            let visible = if trimmed.starts_with(['{', '[']) {
                // The browser may send JSON as plaintext. A key-aware preview
                // is still required before any value can enter the broker.
                let structured = serde_json::from_str::<&RawValue>(trimmed).map_err(|_| LIMIT)?;
                render(structured, "", 0, &mut private, allow)?
            } else {
                let visible = approval_text(text, allow);
                private |= visible != text;
                json!(visible).to_string()
            };
            details.push(format!("Body ({content_type}): {visible}"));
        }
        (None, None) if body.is_empty() => details.push("(no body)".to_owned()),
        _ => return Err(LIMIT),
    }
    if serde_json::to_vec(&details).map_err(|_| LIMIT)?.len() > MAX_DETAIL_BYTES {
        return Err(LIMIT);
    }
    let summary = json!({
        "action":"send_request","surface":"browser","origin":origin,"target":target,
        "risk":if private {"credential"} else {"consequential"},"details":details
    });
    let disclosure = json!({"origin":origin, "target":target, "method":method,
        "content_type":content_type, "body_bytes":body.len()});
    Ok((summary, disclosure))
}

fn describe_field(
    kind: &str,
    key: &str,
    value: &str,
    private: &mut bool,
    allow: bool,
) -> Result<String, Failure> {
    if key.contains('\u{fffd}') || value.contains('\u{fffd}') {
        return Err(LIMIT);
    }
    let label = approval_text(key, allow);
    let view = approval_view(key, value, allow);
    *private |= label != key || view.is_hidden();
    Ok(format!("{kind} {} = {}", json!(label), json!(view.text())))
}

fn render(
    raw: &RawValue,
    name: &str,
    depth: usize,
    private: &mut bool,
    allow: bool,
) -> Result<String, Failure> {
    if depth > MAX_DEPTH {
        return Err(LIMIT);
    }
    let text = raw.get();
    let bounded = |rendered: String| {
        if rendered.len() > MAX_DETAIL_BYTES {
            Err(LIMIT)
        } else {
            Ok(rendered)
        }
    };
    let rendered = match text.as_bytes().first() {
        Some(b'{') => {
            let Fields(fields) = serde_json::from_str(text).map_err(|_| LIMIT)?;
            let mut result = String::from("{");
            let mut labels = BTreeSet::new();
            for (index, (key, value)) in fields.into_iter().enumerate() {
                let label = approval_text(&key, allow);
                if !labels.insert(label.clone()) {
                    return Err(LIMIT);
                }
                let rendered = render(value, &key, depth + 1, private, allow)?;
                *private |= label != key;
                if index != 0 {
                    result.push(',');
                }
                result.push_str(&json!(label).to_string());
                result.push(':');
                result.push_str(&rendered);
                if result.len() > MAX_DETAIL_BYTES {
                    return Err(LIMIT);
                }
            }
            result.push('}');
            result
        }
        Some(b'[') => {
            let members = serde_json::from_str::<Vec<&RawValue>>(text).map_err(|_| LIMIT)?;
            let mut result = String::from("[");
            for (index, member) in members.into_iter().enumerate() {
                if index != 0 {
                    result.push(',');
                }
                result.push_str(&render(member, name, depth + 1, private, allow)?);
                if result.len() > MAX_DETAIL_BYTES {
                    return Err(LIMIT);
                }
            }
            result.push(']');
            result
        }
        Some(b'"') => {
            let string = serde_json::from_str::<String>(text).map_err(|_| LIMIT)?;
            let view = approval_view(name, &string, allow);
            *private |= view.is_hidden();
            return bounded(json!(view.text()).to_string());
        }
        _ => {
            let view = approval_view(name, text, allow);
            if view.is_hidden() {
                *private = true;
                return Ok(json!(view.text()).to_string());
            }
            // Keep the original spelling and precision of number literals.
            return bounded(text.to_owned());
        }
    };
    // A secret- or personal-named key hides its whole container; a credential shows only the
    // length of what was sent (compact JSON, UTF-16 units: `JSON.stringify(value).length`).
    match approval_view(name, "value", allow) {
        ApprovalView::Shown(_) => bounded(rendered),
        ApprovalView::Secret(_) => {
            *private = true;
            let length = serde_json::from_str::<Value>(text).map_or(text.len(), |value| value.to_string().encode_utf16().count());
            Ok(json!(secret_marker(length)).to_string())
        }
        ApprovalView::Personal => {
            *private = true;
            Ok(json!(HIDDEN).to_string())
        }
    }
}

struct Fields<'de>(Vec<(String, &'de RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Fields<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object with distinct keys")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = Vec::new();
                let mut names = BTreeSet::new();
                while let Some((key, value)) = map.next_entry::<String, &RawValue>()? {
                    if !names.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate JSON key"));
                    }
                    fields.push((key, value));
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: &str = "https://example.com";

    fn describe_post(
        destination: &Url,
        body: &[u8],
        origin: &str,
    ) -> Result<(Value, Value), Failure> {
        describe(
            destination,
            "POST",
            Some(WriteMedia::Json),
            Some("application/json"),
            body,
            origin,
        )
    }

    #[test]
    fn describes_query_and_exact_literals_without_exposing_body_to_mcp() {
        let destination = Url::parse("https://example.com/save?category=default").unwrap();
        let body = r#"{"note":"確認","count":9007199254740993,"factor":2.345e-45}"#;
        let (summary, preview) = describe_post(&destination, body.as_bytes(), ORIGIN).unwrap();
        assert_eq!(summary["target"], "POST /save");
        assert_eq!(summary["risk"], "consequential");
        assert_eq!(summary["details"][0], r#"Query "category" = "default""#);
        assert_eq!(
            summary["details"][1],
            format!("Body (application/json): {body}")
        );
        assert_eq!(preview["body_bytes"], body.len());
        assert!(!preview.to_string().contains("確認"));
    }

    #[test]
    fn masks_nested_credentials_and_decodes_the_destination_for_redaction() {
        let destination =
            Url::parse("https://example.com/users/alice%40example.com?password=query-value")
                .unwrap();
        let body = br#"{"account":{"pa\u0073sword":[1234],"name":"normal"},"notes":["hello","me@example.com"]}"#;
        let (summary, preview) = describe_post(&destination, body, ORIGIN).unwrap();
        assert_eq!(summary["risk"], "credential");
        for text in [summary.to_string(), preview.to_string()] {
            for hidden in ["1234", "query-value", "me@example.com", "alice"] {
                assert!(!text.contains(hidden), "{hidden} was not masked");
            }
        }
        assert!(
            summary["details"][1]
                .as_str()
                .unwrap()
                .contains("\"name\":\"normal\"")
        );
    }

    #[test]
    fn ambiguous_or_oversized_preview_is_rejected_before_approval() {
        let destination = Url::parse("https://example.com/save").unwrap();
        let duplicate = br#"{"nested":{"a":1,"\u0061":2}}"#;
        assert!(describe_post(&destination, duplicate, ORIGIN).is_err());
        let long = json!({"message":"a ".repeat(MAX_DETAIL_BYTES)}).to_string();
        assert!(describe_post(&destination, long.as_bytes(), ORIGIN).is_err());
        assert!(describe_post(&destination, b"{}", "https://other.example").is_err());
    }

    #[test]
    fn uses_the_original_value_for_number_redaction_and_preserves_safe_precision() {
        let destination = Url::parse("https://example.com/save").unwrap();
        for field in [
            "1234567890",
            r#""1234567890""#,
            "[1234567890]",
            r#"[[1234567890,"1234567890"]]"#,
            r#"[{"value":1234567890}]"#,
        ] {
            let body = format!(r#"{{"phone":{field},"count":9007199254740993}}"#);
            let (summary, _) = describe_post(&destination, body.as_bytes(), ORIGIN).unwrap();
            assert_eq!(summary["risk"], "credential");
            let detail = summary["details"][0].as_str().unwrap();
            assert!(detail.contains(r#""phone":"[redacted]""#));
            assert!(detail.contains(r#""count":9007199254740993"#));
            assert!(!detail.contains("1234567890"));
        }
    }

    #[test]
    fn form_preview_preserves_repeated_names_and_masks_credentials() {
        let destination = Url::parse("https://example.com/save").unwrap();
        let media = "application/x-www-form-urlencoded;charset=UTF-8";
        let body = b"note=first+choice&password=protected&note=%E7%A2%BA%E8%AA%8D";
        let (summary, preview) = describe(
            &destination,
            "PUT",
            Some(WriteMedia::Form),
            Some(media),
            body,
            ORIGIN,
        )
        .unwrap();
        assert_eq!(summary["target"], "PUT /save");
        assert_eq!(summary["risk"], "credential");
        assert_eq!(
            summary["details"],
            json!([
                format!("Body ({media})"),
                r#"Field "note" = "first choice""#,
                r#"Field "password" = "[secret, 9 characters]""#,
                r#"Field "note" = "確認""#,
            ])
        );
        assert_eq!(preview["content_type"], media);
        for malformed in [b"note=%ZZ".as_slice(), b"note=%FF"] {
            assert!(
                describe(
                    &destination,
                    "PUT",
                    Some(WriteMedia::Form),
                    Some(media),
                    malformed,
                    ORIGIN
                )
                .is_err()
            );
        }
    }

    #[test]
    fn describes_utf8_text_and_a_bodyless_delete() {
        let destination = Url::parse("https://example.com/change").unwrap();
        let media = "text/plain;charset=UTF-8";
        let text = "確認\ncontact: fixture@example.org";
        let (summary, preview) = describe(
            &destination,
            "PATCH",
            Some(WriteMedia::Text),
            Some(media),
            text.as_bytes(),
            ORIGIN,
        )
        .unwrap();
        assert_eq!(summary["target"], "PATCH /change");
        assert_eq!(summary["risk"], "credential");
        assert!(summary["details"][0].as_str().unwrap().contains("確認"));
        assert!(!summary.to_string().contains("fixture@example.org"));
        assert_eq!(preview["body_bytes"], text.len());

        let (summary, preview) = describe(&destination, "DELETE", None, None, b"", ORIGIN).unwrap();
        assert_eq!(summary["target"], "DELETE /change");
        assert_eq!(summary["details"], json!(["(no body)"]));
        assert_eq!(preview["body_bytes"], 0);
        assert!(preview["content_type"].is_null());
    }

    #[test]
    fn plaintext_json_uses_field_aware_masking() {
        let destination = Url::parse("https://example.com/change").unwrap();
        let media = "text/plain;charset=UTF-8";
        for prefix in ["", "\u{feff}", " \t\u{feff}\u{200b}"] {
            let body = format!(r#"{prefix}{{"password":"fixture-secret","note":"kept"}}"#);
            let (summary, preview) = describe(
                &destination, "PATCH", Some(WriteMedia::Text), Some(media),
                body.as_bytes(), ORIGIN,
            ).unwrap();
            assert_eq!(summary["risk"], "credential");
            assert_eq!(summary["details"][0],
                format!(r#"Body ({media}): {{"password":"[secret, 14 characters]","note":"kept"}}"#));
            assert!(!summary.to_string().contains("fixture-secret"));
            assert_eq!(preview["body_bytes"], body.len());
        }
    }

    // tests/approval-summary.test.ts 'held request: a JSON object lists every top-level key and
    // masks secrets by key and by value' and 'nested values are masked by key name before they
    // are shown': a credential shows only its length, a personal value is hidden outright.
    #[test]
    fn credentials_show_only_their_length_and_personal_values_stay_hidden() {
        let destination =
            Url::parse("https://example.com/api/tasks?token=CANARY_URL&q=cats&email=a%40b.example").unwrap();
        let body = r#"{"title":"Buy milk","password":"p4ss😀word","card_number":4111111111111111,"auth":{"a":[1,2]},"nested":{"api_key":"CANARY_NESTED","note":"ok"},"memo":"prefix access_token=CANARY_INLINE","phone":"090-1234-5678"}"#;
        let (summary, preview) = describe_post(&destination, body.as_bytes(), ORIGIN).unwrap();
        assert_eq!(summary["risk"], "credential");
        let details = summary["details"].as_array().unwrap();
        assert_eq!(details[0], r#"Query "token" = "[secret, 10 characters]""#);
        assert_eq!(details[1], r#"Query "q" = "cats""#);
        assert_eq!(details[2], r#"Query "email" = "[redacted]""#);
        let body_line = details[3].as_str().unwrap();
        for expected in [
            r#""title":"Buy milk""#,
            // UTF-16 units, like String.length: the emoji counts as two.
            r#""password":"[secret, 10 characters]""#,
            r#""card_number":"[secret, 16 characters]""#,
            r#""auth":"[secret, 11 characters]""#,
            r#""nested":{"api_key":"[secret, 13 characters]","note":"ok"}"#,
            r#""phone":"[redacted]""#,
        ] {
            assert!(body_line.contains(expected), "{expected} in {body_line}");
        }
        let all = format!("{summary}{preview}");
        for hidden in ["CANARY_URL", "CANARY_NESTED", "CANARY_INLINE", "090-1234", "4111111111111111", "a@b.example"] {
            assert!(!all.contains(hidden), "{hidden} leaked");
        }
    }

    // tests/privacy-cloud-keys.test.ts link cases applied to approval text: an opaque path token
    // never reaches the human or the broker, and the request counts as holding a credential.
    #[test]
    fn opaque_path_tokens_are_masked_in_the_target() {
        let destination =
            Url::parse("https://example.com/reset/Zx81kQp2LmN4vR7tW0yB3cD5eF/confirm").unwrap();
        let (summary, preview) = describe_post(&destination, b"{}", ORIGIN).unwrap();
        assert_eq!(summary["target"], "POST /reset/[redacted]/confirm");
        assert_eq!(summary["risk"], "credential");
        assert!(!format!("{summary}{preview}").contains("Zx81kQp2"));
        let readable = Url::parse("https://example.com/files/annual_report_2025_final_version").unwrap();
        let (summary, _) = describe_post(&readable, b"{}", ORIGIN).unwrap();
        assert_eq!(summary["target"], "POST /files/annual_report_2025_final_version");
        assert_eq!(summary["risk"], "consequential");
    }

    // The Node limits are looser (24 fields + header, 8192 bytes, depth 16); the Rust ones stay.
    #[test]
    fn the_stricter_rust_bounds_still_refuse_instead_of_shortening() {
        let destination = Url::parse("https://example.com/save").unwrap();
        let deep = format!("{}1{}", r#"{"a":"#.repeat(MAX_DEPTH + 1), "}".repeat(MAX_DEPTH + 1));
        assert!(describe_post(&destination, deep.as_bytes(), ORIGIN).is_err());
        let query: String = (0..MAX_DETAILS).map(|index| format!("k{index}=v")).collect::<Vec<_>>().join("&");
        let many = Url::parse(&format!("https://example.com/save?{query}")).unwrap();
        assert!(describe_post(&many, b"{}", ORIGIN).is_err());
    }
}
