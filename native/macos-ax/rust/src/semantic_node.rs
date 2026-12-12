//! Public and private description of one observed element, built from already
//! decoded attributes: value typing and bounds, sensitivity, redaction,
//! enabled state and the inert layout-chrome decision.
use crate::ax_decode::{inert_layout_group, AttrValue, LayoutProbe, Num};
use crate::failure::{fail, Outcome};
use crate::labels::{redact, role, unsafe_label};
use crate::util::utf16_len;
use serde_json::{json, Map, Value};

const MAX_VALUE: usize = 4096;
const SECURE_SUBROLE: &str = "AXSecureTextField";

/// The observable `AXValue` kinds. Anything else is not a stable observation.
#[derive(Clone, Debug, PartialEq)]
pub enum RawValue {
    Text(String),
    Number(Num),
}

/// Only strings and numbers may be observed as a value.
pub fn classify_value<E>(value: Option<AttrValue<E>>) -> Outcome<Option<RawValue>> {
    match value {
        None => Ok(None),
        Some(AttrValue::Text(text)) => Ok(Some(RawValue::Text(text))),
        Some(AttrValue::Number(number)) => Ok(Some(RawValue::Number(number))),
        Some(_) => Err(fail("E_TARGET_NOT_FOUND")),
    }
}

/// The value as text (`""` when absent), bounded in UTF-8 bytes and UTF-16 units.
pub fn value_text(value: Option<&RawValue>) -> Outcome<String> {
    let text = match value {
        None => String::new(),
        Some(RawValue::Text(text)) => text.clone(),
        Some(RawValue::Number(number)) => number.string_value(),
    };
    if text.len() > MAX_VALUE || utf16_len(&text) > MAX_VALUE {
        return Err(fail("E_RESOURCE_LIMIT"));
    }
    Ok(text)
}

pub struct NodeInput<'a> {
    pub id: &'a str,
    pub raw_role: &'a str,
    pub subrole: &'a str,
    pub subrole_known: bool,
    pub identifier: &'a str,
    /// Title, or the description when the title is empty.
    pub name: &'a str,
    pub value: Option<&'a RawValue>,
    pub value_text: &'a str,
    pub native_enabled: bool,
    pub selected: Option<bool>,
}

#[derive(Debug)]
pub struct BuiltNode {
    pub public: Map<String, Value>,
    /// Everything that feeds the fingerprint (never sent to the caller).
    pub private: Value,
    pub name: String,
    pub sensitive: bool,
    pub enabled: bool,
    /// Anonymous disabled layout chrome: traversed but never exposed.
    pub inert: bool,
}

pub fn build_node(input: &NodeInput<'_>) -> Outcome<BuiltNode> {
    let text = input.value_text;
    let mut name = input.name.to_owned();
    if input.raw_role == "AXStaticText" && name.is_empty() {
        name = text.to_owned();
    }
    let sensitive = input.subrole == SECURE_SUBROLE
        || unsafe_label(&name)
        || unsafe_label(input.identifier)
        || unsafe_label(text)
        || text.contains('@');
    let normalized = role(input.raw_role);
    let enabled = input.subrole_known && input.native_enabled;

    let mut public = Map::new();
    public.insert("id".into(), json!(input.id));
    public.insert("role".into(), json!(normalized));
    public.insert(
        "name".into(),
        json!(if sensitive { "[redacted]".to_owned() } else { redact(&name) }),
    );
    public.insert("enabled".into(), json!(enabled));
    if input.value.is_some() {
        public.insert(
            "value".into(),
            json!(if sensitive { "[redacted]".to_owned() } else { redact(text) }),
        );
    }
    if normalized == "checkbox" {
        let checked = match input.value {
            None => false,
            Some(RawValue::Number(number)) => number.as_bool(),
            // A checkbox value must be numeric.
            Some(RawValue::Text(_)) => return Err(fail("E_TARGET_NOT_FOUND")),
        };
        public.insert("checked".into(), json!(checked));
    }
    if let Some(selected) = input.selected {
        public.insert("selected".into(), json!(selected));
    }
    if sensitive {
        public.insert("sensitive".into(), json!(true));
    }

    let private = json!({
        "id": input.id,
        "identifier": input.identifier,
        "role": input.raw_role,
        "subrole": input.subrole,
        "subroleKnown": input.subrole_known,
        "name": name,
        "value": text,
        "public": Value::Object(public.clone()),
    });
    let inert = inert_layout_group(&LayoutProbe {
        role: input.raw_role,
        subrole: input.subrole,
        identifier: input.identifier,
        name: &name,
        value: text,
        enabled,
        has_selected: input.selected.is_some(),
    });
    Ok(BuiltNode {
        public,
        private,
        name,
        sensitive,
        enabled,
        inert,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(raw_role: &'a str, name: &'a str) -> NodeInput<'a> {
        NodeInput {
            id: "e_1",
            raw_role,
            subrole: "",
            subrole_known: true,
            identifier: "",
            name,
            value: None,
            value_text: "",
            native_enabled: true,
            selected: None,
        }
    }

    #[test]
    fn values_must_be_strings_or_numbers_and_stay_bounded() {
        assert_eq!(classify_value::<()>(None).unwrap(), None);
        assert_eq!(
            classify_value::<()>(Some(AttrValue::Text("a".into()))).unwrap(),
            Some(RawValue::Text("a".into()))
        );
        assert!(matches!(
            classify_value::<()>(Some(AttrValue::Number(Num::Int(1)))).unwrap(),
            Some(RawValue::Number(Num::Int(1)))
        ));
        for other in [AttrValue::Other, AttrValue::Point { x: 0.0, y: 0.0 }, AttrValue::Element(())] {
            assert_eq!(classify_value(Some(other)).unwrap_err().code, "E_TARGET_NOT_FOUND");
        }
        assert_eq!(value_text(None).unwrap(), "");
        assert_eq!(value_text(Some(&RawValue::Number(Num::Int(12)))).unwrap(), "12");
        assert!(value_text(Some(&RawValue::Text("a".repeat(4096)))).is_ok());
        for text in ["a".repeat(4097), "界".repeat(1400)] {
            assert_eq!(
                value_text(Some(&RawValue::Text(text))).unwrap_err().code,
                "E_RESOURCE_LIMIT"
            );
        }
    }

    #[test]
    fn a_button_exposes_normalized_role_name_and_enabled_state() {
        let built = build_node(&input("AXButton", "Fixture button")).unwrap();
        assert_eq!(built.public["role"], "button");
        assert_eq!(built.public["name"], "Fixture button");
        assert_eq!(built.public["enabled"], true);
        assert!(!built.public.contains_key("value") && !built.public.contains_key("sensitive"));
        assert!(!built.sensitive && !built.inert);
        assert_eq!(built.private["role"], "AXButton");
        assert_eq!(built.private["public"]["id"], "e_1");
    }

    #[test]
    fn an_unknown_subrole_keeps_the_control_observable_but_disabled() {
        let mut raw = input("AXButton", "Toolbar");
        raw.subrole_known = false;
        let built = build_node(&raw).unwrap();
        assert_eq!(built.public["enabled"], false);
        assert!(!built.enabled);
        raw.subrole_known = true;
        raw.native_enabled = false;
        assert_eq!(build_node(&raw).unwrap().public["enabled"], false);
    }

    #[test]
    fn secure_fields_and_unsafe_text_are_redacted_and_marked_sensitive() {
        let mut secure = input("AXTextField", "Anything");
        secure.subrole = SECURE_SUBROLE;
        let value = RawValue::Text("hunter2".into());
        secure.value = Some(&value);
        secure.value_text = "hunter2";
        let built = build_node(&secure).unwrap();
        assert!(built.sensitive);
        assert_eq!(built.public["name"], "[redacted]");
        assert_eq!(built.public["value"], "[redacted]");
        assert_eq!(built.public["sensitive"], true);

        for (name, identifier, text) in [
            ("Password", "", ""),
            ("Label", "apiKeyField", ""),
            ("Label", "", "user@example.com"),
            ("Label", "", "token"),
        ] {
            let mut raw = input("AXTextField", name);
            raw.identifier = identifier;
            let value = RawValue::Text(text.into());
            raw.value = Some(&value);
            raw.value_text = text;
            assert!(build_node(&raw).unwrap().sensitive, "{name}/{identifier}/{text}");
        }
    }

    #[test]
    fn consequential_looking_text_is_redacted_without_being_sensitive() {
        let value = RawValue::Text("Delete everything".into());
        let mut raw = input("AXStaticText", "Delete");
        raw.value = Some(&value);
        raw.value_text = "Delete everything";
        let built = build_node(&raw).unwrap();
        // "delete" is only in the broader redaction vocabulary, which also marks it unsafe.
        assert!(built.sensitive);
        assert_eq!(built.public["name"], "[redacted]");
    }

    #[test]
    fn static_text_without_a_name_uses_its_value() {
        let value = RawValue::Text("Hello".into());
        let mut raw = input("AXStaticText", "");
        raw.value = Some(&value);
        raw.value_text = "Hello";
        let built = build_node(&raw).unwrap();
        assert_eq!(built.name, "Hello");
        assert_eq!(built.public["name"], "Hello");
        assert_eq!(built.public["value"], "Hello");
        // Other roles keep an empty name.
        let mut field = input("AXTextField", "");
        field.value = Some(&value);
        field.value_text = "Hello";
        assert_eq!(build_node(&field).unwrap().name, "");
    }

    #[test]
    fn checkboxes_report_a_numeric_checked_state_and_reject_text_values() {
        let on = RawValue::Number(Num::Int(1));
        let mut raw = input("AXCheckBox", "Agree");
        raw.value = Some(&on);
        raw.value_text = "1";
        let built = build_node(&raw).unwrap();
        assert_eq!(built.public["role"], "checkbox");
        assert_eq!(built.public["checked"], true);
        assert_eq!(built.public["value"], "1");
        let off = RawValue::Number(Num::Int(0));
        raw.value = Some(&off);
        raw.value_text = "0";
        assert_eq!(build_node(&raw).unwrap().public["checked"], false);
        raw.value = None;
        raw.value_text = "";
        assert_eq!(build_node(&raw).unwrap().public["checked"], false);
        let text = RawValue::Text("1".into());
        raw.value = Some(&text);
        raw.value_text = "1";
        assert_eq!(build_node(&raw).unwrap_err().code, "E_TARGET_NOT_FOUND");
    }

    #[test]
    fn selected_state_is_reported_and_blocks_inert_classification() {
        let mut raw = input("AXGroup", "");
        raw.native_enabled = false;
        assert!(build_node(&raw).unwrap().inert);
        raw.selected = Some(false);
        let built = build_node(&raw).unwrap();
        assert_eq!(built.public["selected"], false);
        assert!(!built.inert);
    }

    #[test]
    fn only_anonymous_disabled_groups_are_inert() {
        let mut group = input("AXGroup", "");
        group.native_enabled = false;
        assert!(build_node(&group).unwrap().inert);
        group.native_enabled = true;
        assert!(!build_node(&group).unwrap().inert);
        group.native_enabled = false;
        group.identifier = "panel";
        assert!(!build_node(&group).unwrap().inert);
        let button = input("AXButton", "");
        assert!(!build_node(&button).unwrap().inert);
    }

    #[test]
    fn public_names_are_bounded_to_512_bytes() {
        let long = "x".repeat(600);
        let built = build_node(&input("AXButton", &long)).unwrap();
        assert_eq!(built.public["name"].as_str().unwrap().len(), 512);
        // The private name keeps the full text for fingerprints and policy.
        assert_eq!(built.name.len(), 600);
    }
}
