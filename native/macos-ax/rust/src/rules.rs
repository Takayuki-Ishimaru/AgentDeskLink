//! Trusted per-control allowlist (`--controls-file`).
use crate::failure::{fail, Outcome};
use crate::text_format::nfc;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

pub const MAX_CONTROLS_BYTES: usize = 65_536;
const MAX_RULES: usize = 64;
const ACTIONS: [&str; 5] = ["fill", "click", "check", "select", "scroll"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub role: String,
    pub subrole: Option<String>,
    pub allowed: BTreeSet<String>,
}

/// Parse the allowlist JSON: `{ identifier: { role, subrole?, allowed: [...] } }`.
pub fn parse_controls(data: &[u8]) -> Outcome<HashMap<String, Rule>> {
    let invalid = || fail("E_INVALID_ARGUMENT");
    if data.len() > MAX_CONTROLS_BYTES {
        return Err(invalid());
    }
    let Ok(Value::Object(entries)) = serde_json::from_slice::<Value>(data) else {
        return Err(invalid());
    };
    if entries.len() > MAX_RULES {
        return Err(invalid());
    }
    let mut parsed = HashMap::new();
    for (id, definition) in &entries {
        let Value::Object(fields) = definition else {
            return Err(invalid());
        };
        if id.is_empty()
            || id.len() > 512
            || !fields.keys().all(|key| matches!(key.as_str(), "role" | "subrole" | "allowed"))
        {
            return Err(invalid());
        }
        let Some(role) = fields.get("role").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(actions) = fields.get("allowed").and_then(Value::as_array) else {
            return Err(invalid());
        };
        let actions: Option<Vec<&str>> = actions.iter().map(Value::as_str).collect();
        let Some(actions) = actions else {
            return Err(invalid());
        };
        if actions.is_empty() || !actions.iter().all(|action| ACTIONS.contains(action)) {
            return Err(invalid());
        }
        parsed.insert(
            nfc(id),
            Rule {
                role: role.to_owned(),
                // A non-string subrole is ignored, like the original `as? String`.
                subrole: fields.get("subrole").and_then(Value::as_str).map(str::to_owned),
                allowed: actions.iter().map(|action| (*action).to_owned()).collect(),
            },
        );
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_checked_in_example_shape() {
        let rules = parse_controls(
            br#"{"submitButton":{"role":"AXButton","allowed":["click"]},"name":{"role":"AXTextField","subrole":"AXSecureTextField","allowed":["fill","scroll"]}}"#,
        )
        .unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules["name"].subrole.as_deref(), Some("AXSecureTextField"));
        assert!(rules["submitButton"].allowed.contains("click"));
    }

    #[test]
    fn rejects_unknown_fields_actions_empty_lists_and_oversized_input() {
        for text in [
            r#"{"a":{"role":"AXButton","allowed":["click"],"extra":1}}"#,
            r#"{"a":{"role":"AXButton","allowed":["press"]}}"#,
            r#"{"a":{"role":"AXButton","allowed":[]}}"#,
            r#"{"a":{"allowed":["click"]}}"#,
            r#"{"a":{"role":"AXButton","allowed":"click"}}"#,
            r#"{"":{"role":"AXButton","allowed":["click"]}}"#,
            r#"[1]"#,
            r#"{"a":1}"#,
        ] {
            assert_eq!(
                parse_controls(text.as_bytes()).unwrap_err().code,
                "E_INVALID_ARGUMENT",
                "{text}"
            );
        }
        let long = format!(r#"{{"{}":{{"role":"AXButton","allowed":["click"]}}}}"#, "a".repeat(513));
        assert!(parse_controls(long.as_bytes()).is_err());
        assert!(parse_controls(&vec![b' '; MAX_CONTROLS_BYTES + 1]).is_err());
        let mut many = String::from("{");
        for index in 0..65 {
            if index > 0 {
                many.push(',');
            }
            many.push_str(&format!(r#""c{index}":{{"role":"AXButton","allowed":["click"]}}"#));
        }
        many.push('}');
        assert!(parse_controls(many.as_bytes()).is_err());
    }

    #[test]
    fn a_non_string_subrole_is_ignored() {
        let rules =
            parse_controls(br#"{"a":{"role":"AXButton","subrole":3,"allowed":["click"]}}"#).unwrap();
        assert_eq!(rules["a"].subrole, None);
    }

    #[test]
    fn identifiers_are_keyed_by_canonical_equivalence() {
        let rules = parse_controls(
            r#"{"ど":{"role":"AXButton","allowed":["click"]}}"#.as_bytes(),
        )
        .unwrap();
        assert!(rules.contains_key("\u{3069}"));
        assert!(rules.contains_key(&nfc("\u{3068}\u{3099}")));
    }

    #[test]
    fn the_example_controls_file_parses() {
        let text = include_str!("../../controls.example.json");
        parse_controls(text.as_bytes()).unwrap();
    }
}
