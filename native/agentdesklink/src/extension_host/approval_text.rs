//! P4. Visible text and redaction for approvals (replaces
//! `approval-summary.ts` and `privacy-rules.ts`).
//!
//! Everything an approval request says about itself comes from the MCP server
//! and, through it, from a page or an application. Two rules make that text
//! safe to show to the person who decides:
//!
//! * [`redact`] masks credentials with the runtime's own table
//!   (`crate::privacy`, the rules the MCP server applies before it sends a
//!   summary), so the broker does not depend on the sender having done it.
//!   Consent text is never shortened: a text over its limit is refused.
//! * [`visible`] turns line breaks, control characters and bidirectional
//!   formatting into visible escapes, so untrusted text cannot fake a line of
//!   the dialog.
//!
//! [`sanitize`] applies the first rule to a whole parsed summary. The second
//! is applied by `approval_dialog` at the moment text is placed in a dialog.

use adl_extension_core::approval_visible_text;
use serde_json::{Value, json};

/// The whole summary, as compact JSON, must fit in this many bytes.
pub const MAX_SUMMARY_BYTES: usize = 8_192;

/// A text does not fit its limit; the request is refused, not shortened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLong;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Masks credentials in `text`. `max_chars` counts UTF-16 units, like the
/// limits of the wire format, and applies before and after masking.
pub fn redact(text: &str, max_chars: usize) -> Result<String, TooLong> {
    if !(1..=8_192).contains(&max_chars) || utf16_len(text) > max_chars || text.contains('\0') {
        return Err(TooLong);
    }
    // Credentials only: a name or an address is what the person must see to
    // decide, so the personal-data rules do not apply to consent text.
    let masked = crate::privacy::redact_text(text, true);
    if utf16_len(&masked) > max_chars {
        return Err(TooLong);
    }
    Ok(masked)
}

/// Untrusted text with visible escapes for line breaks, controls and
/// bidirectional formatting (`adl_extension_core`'s rule, operation 11).
pub fn visible(text: &str) -> String {
    match approval_visible_text(&json!({ "text": text })) {
        Ok(Value::String(escaped)) => escaped,
        // The rule accepts every string; keep a fail-safe that shows nothing raw.
        _ => text.escape_default().to_string(),
    }
}

fn redact_field(summary: &mut Value, key: &str, max_chars: usize) -> Result<(), TooLong> {
    if let Some(text) = summary.get(key).and_then(Value::as_str) {
        summary[key] = json!(redact(text, max_chars)?);
    }
    Ok(())
}

/// Masks every text of a summary that `adl_extension_core` has already
/// validated (operation 10) and checks the size of the result. `None` refuses
/// the request.
pub fn sanitize(parsed: &Value) -> Option<Value> {
    let mut summary = parsed.clone();
    let masked = (|| {
        redact_field(&mut summary, "action", 4_096)?;
        redact_field(&mut summary, "target", 4_096)?;
        redact_field(&mut summary, "origin", 256)?;
        redact_field(&mut summary, "application", 128)?;
        redact_field(&mut summary, "role", 100)?;
        redact_field(&mut summary, "name", 128)?;
        if let Some(preview) = summary["value"].get("preview").and_then(Value::as_str) {
            summary["value"]["preview"] = json!(redact(preview, 4_096)?);
        }
        if let Some(details) = summary.get_mut("details").and_then(Value::as_array_mut) {
            for line in details {
                *line = json!(redact(line.as_str().unwrap_or_default(), 8_192)?);
            }
        }
        Ok::<(), TooLong>(())
    })();
    masked.ok()?;
    let size = serde_json::to_vec(&summary).ok()?.len();
    (size <= MAX_SUMMARY_BYTES).then_some(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Replaces approval-summary.ts `redactApprovalText` as the broker used it
    // (contract.test.cjs "approval broker requires a host modal and consumes a
    // one-shot decision atomically": the preview reaches the dialog complete).
    #[test]
    fn consent_text_is_masked_but_never_shortened() {
        assert_eq!(redact("Buy milk", 4_096).as_deref(), Ok("Buy milk"));
        assert_eq!(
            redact("sent with Bearer abcdef123456", 4_096).as_deref(),
            Ok("sent with Bearer [redacted]")
        );
        assert_eq!(
            redact("https://example.com/cb?token=abc123&page=2", 4_096).as_deref(),
            Ok("https://example.com/cb?token=[redacted]&page=2")
        );
        // Personal data is what the person must see to decide.
        assert_eq!(
            redact("Taro Test <taro@example.com>", 4_096).as_deref(),
            Ok("Taro Test <taro@example.com>")
        );
        assert_eq!(
            redact(&"a".repeat(128), 128).map(|text| text.len()),
            Ok(128)
        );
        assert_eq!(redact(&"a".repeat(129), 128), Err(TooLong));
        // The limit counts UTF-16 units, as the sender does.
        assert_eq!(
            redact(&"😀".repeat(64), 128).map(|text| text.len()),
            Ok(256)
        );
        assert_eq!(redact(&"😀".repeat(65), 128), Err(TooLong));
        assert_eq!(redact("a\0b", 128), Err(TooLong));
        assert_eq!(redact("a", 0), Err(TooLong));
        assert_eq!(redact("a", 8_193), Err(TooLong));
    }

    // Replaces contract.test.cjs "approval details are shown once-escaped and
    // untrusted characters cannot fake dialog structure" (the escaping rule).
    #[test]
    fn line_breaks_controls_and_bidi_formatting_become_visible() {
        assert_eq!(
            visible("line\nbreak\rx\ty\u{1}\u{7f}"),
            "line\\nbreak\\rx\\ty\\u0001\\u007f"
        );
        let hostile =
            "a\u{2028}FAKE\u{202e}\u{2066}\u{85}\u{9b}\u{200f}\u{61c}\u{2029}\u{202d} end";
        let shown = visible(hostile);
        assert_eq!(
            shown,
            "a\\u2028FAKE\\u202e\\u2066\\u0085\\u009b\\u200f\\u061c\\u2029\\u202d end"
        );
        assert!(shown.chars().all(|ch| !ch.is_control()));
        // Ordinary text, quotes and other scripts are left alone.
        assert_eq!(
            visible("\"name\": \"山田 太郎\""),
            "\"name\": \"山田 太郎\""
        );
    }

    #[test]
    fn a_summary_is_masked_field_by_field_and_bounded_as_a_whole() {
        let summary = json!({
            "action": "fill", "surface": "browser", "target": "Sign in",
            "origin": "https://example.com", "risk": "consequential",
            "name": "token=abcdef", "role": "textbox",
            "value": {"kind": "public", "length": 20, "preview": "password: hunter2222"},
            "details": ["Form POST https://example.com/login?api_key=abcdef", "\"note\": \"hello\""],
            "grant": {"scope": "site_writes", "origin": "https://example.com"},
        });
        let masked = sanitize(&summary).unwrap();
        assert_eq!(masked["name"], "token=[redacted]");
        assert_eq!(masked["value"]["preview"], "password: [redacted]");
        assert_eq!(masked["value"]["length"], 20);
        assert_eq!(
            masked["details"],
            json!([
                "Form POST https://example.com/login?api_key=[redacted]",
                "\"note\": \"hello\""
            ])
        );
        assert_eq!(masked["grant"], summary["grant"]);
        assert_eq!(masked["origin"], "https://example.com");

        // 25 lines that each pass their own limit but together exceed 8 KiB.
        let mut large = summary.clone();
        large["details"] = json!(vec!["x".repeat(400); 25]);
        assert!(sanitize(&large).is_none());
        let mut long_role = summary;
        long_role["role"] = json!("r".repeat(101));
        assert!(sanitize(&long_role).is_none());
    }
}
