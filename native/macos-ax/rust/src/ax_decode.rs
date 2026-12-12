//! Platform-independent decoding of Accessibility attribute results. The
//! macOS layer converts CoreFoundation values into `AttrValue`; the safety
//! rules about which statuses may mean "absent" live here.
use crate::failure::{fail, Failure, Outcome};
use crate::util::utf16_len;

/// `AXError` raw values from AXError.h. Unknown values must not take the
/// special generic-failure path for buttons, so they map to `IllegalArgument`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AxStatus {
    Success,
    Failure,
    IllegalArgument,
    InvalidUIElement,
    InvalidUIElementObserver,
    CannotComplete,
    AttributeUnsupported,
    ActionUnsupported,
    NotificationUnsupported,
    NotImplemented,
    NotificationAlreadyRegistered,
    NotificationNotRegistered,
    ApiDisabled,
    NoValue,
    ParameterizedAttributeUnsupported,
    NotEnoughPrecision,
}

impl AxStatus {
    pub fn from_raw(value: i32) -> Self {
        match value {
            0 => Self::Success,
            -25200 => Self::Failure,
            -25201 => Self::IllegalArgument,
            -25202 => Self::InvalidUIElement,
            -25203 => Self::InvalidUIElementObserver,
            -25204 => Self::CannotComplete,
            -25205 => Self::AttributeUnsupported,
            -25206 => Self::ActionUnsupported,
            -25207 => Self::NotificationUnsupported,
            -25208 => Self::NotImplemented,
            -25209 => Self::NotificationAlreadyRegistered,
            -25210 => Self::NotificationNotRegistered,
            -25211 => Self::ApiDisabled,
            -25212 => Self::NoValue,
            -25213 => Self::ParameterizedAttributeUnsupported,
            -25214 => Self::NotEnoughPrecision,
            _ => Self::IllegalArgument,
        }
    }

    pub fn is_success(self) -> bool {
        self == Self::Success
    }
}

/// A number as `NSNumber` reports it. Booleans are distinct from integers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Num {
    Bool(bool),
    Int(i64),
    Float(f64),
    Float32(f32),
}

impl Num {
    pub fn as_bool(self) -> bool {
        match self {
            Self::Bool(value) => value,
            Self::Int(value) => value != 0,
            Self::Float(value) => value != 0.0,
            Self::Float32(value) => value != 0.0,
        }
    }

    pub fn as_f64(self) -> f64 {
        match self {
            Self::Float(value) => value,
            Self::Float32(value) => f64::from(value),
            other => other.as_i64() as f64,
        }
    }

    pub fn is_bool(self) -> bool {
        matches!(self, Self::Bool(_))
    }

    pub fn as_i64(self) -> i64 {
        match self {
            Self::Bool(value) => i64::from(value),
            Self::Int(value) => value,
            Self::Float(value) => value as i64,
            Self::Float32(value) => value as i64,
        }
    }

    /// `NSNumber.stringValue`.
    pub fn string_value(self) -> String {
        match self {
            Self::Bool(value) => u8::from(value).to_string(),
            Self::Int(value) => value.to_string(),
            Self::Float(value) => crate::text_format::float64_string(value),
            Self::Float32(value) => crate::text_format::float32_string(value),
        }
    }
}

/// A decoded attribute value. `E` is the platform's element reference type.
#[derive(Clone, Debug, PartialEq)]
pub enum AttrValue<E> {
    Text(String),
    Number(Num),
    Element(E),
    Point { x: f64, y: f64 },
    Size { width: f64, height: f64 },
    Range { location: i64, length: i64 },
    Other,
}

impl<E> AttrValue<E> {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            _ => None,
        }
    }

    pub fn number(&self) -> Option<Num> {
        match self {
            Self::Number(value) => Some(*value),
            _ => None,
        }
    }

    pub fn into_element(self) -> Option<E> {
        match self {
            Self::Element(value) => Some(value),
            _ => None,
        }
    }
}

/// Optional means an explicit unsupported/noValue result, never a
/// transport/permission error.
pub fn decode_attribute<T>(status: AxStatus, value: Option<T>, optional: bool) -> Outcome<Option<T>> {
    if status == AxStatus::Success {
        return match value {
            Some(value) => Ok(Some(value)),
            None => Err(fail("E_TARGET_NOT_FOUND")),
        };
    }
    if optional && matches!(status, AxStatus::AttributeUnsupported | AxStatus::NoValue) {
        return Ok(None);
    }
    Err(fail("E_TARGET_NOT_FOUND"))
}

pub fn bounded_string<E>(value: Option<&AttrValue<E>>, cap: usize) -> Outcome<String> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    let Some(text) = value.text() else {
        return Err(fail("E_TARGET_NOT_FOUND"));
    };
    if text.len() > cap || utf16_len(text) > cap {
        return Err(fail("E_RESOURCE_LIMIT"));
    }
    Ok(text.to_owned())
}

/// Some SwiftUI toolbar buttons return a generic failure for their absent
/// subrole. Keep those controls observable but inert; never reinterpret
/// permission, transport, stale-element or secure-text failures as an empty
/// safety attribute.
pub fn observed_subrole<E>(
    status: AxStatus,
    value: Option<AttrValue<E>>,
    role: &str,
) -> Outcome<(String, bool)> {
    if status == AxStatus::Failure && role == "AXButton" && value.is_none() {
        return Ok((String::new(), false));
    }
    let decoded = decode_attribute(status, value, true)?;
    Ok((bounded_string(decoded.as_ref(), 100)?, true))
}

pub struct LayoutProbe<'a> {
    pub role: &'a str,
    pub subrole: &'a str,
    pub identifier: &'a str,
    pub name: &'a str,
    pub value: &'a str,
    pub enabled: bool,
    pub has_selected: bool,
}

/// AppKit recreates anonymous disabled layout chrome. It cannot authorize an action.
pub fn inert_layout_group(probe: &LayoutProbe<'_>) -> bool {
    probe.role == "AXGroup"
        && probe.subrole.is_empty()
        && probe.identifier.is_empty()
        && probe.name.is_empty()
        && probe.value.is_empty()
        && !probe.enabled
        && !probe.has_selected
}

pub fn denied(result: Result<impl Sized, Failure>) -> bool {
    result.is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Value = AttrValue<()>;

    fn text(value: &str) -> Value {
        Value::Text(value.into())
    }

    // tests/main.swift: "failed optional safety attribute status N denied"
    #[test]
    fn failed_optional_safety_attribute_statuses_are_denied() {
        for status in [
            AxStatus::CannotComplete,
            AxStatus::ApiDisabled,
            AxStatus::InvalidUIElement,
        ] {
            assert!(decode_attribute(status, Some(text("")), true).is_err());
        }
    }

    // tests/main.swift: "explicit optional unsupported or noValue accepted"
    #[test]
    fn explicit_optional_unsupported_or_no_value_is_accepted() {
        for status in [AxStatus::AttributeUnsupported, AxStatus::NoValue] {
            assert_eq!(decode_attribute::<Value>(status, None, true), Ok(None));
        }
    }

    // tests/main.swift: "required read failure cannot masquerade as empty fill readback"
    #[test]
    fn required_read_failure_cannot_masquerade_as_empty_readback() {
        let first = decode_attribute::<Value>(AxStatus::CannotComplete, None, false);
        assert!(first.is_err());
        assert!(decode_attribute::<Value>(AxStatus::NoValue, None, false).is_err());
    }

    // tests/main.swift: "successful empty string is a real empty readback"
    #[test]
    fn successful_empty_string_is_a_real_empty_readback() {
        let value = decode_attribute(AxStatus::Success, Some(text("")), false).unwrap();
        assert_eq!(bounded_string(value.as_ref(), 4096).unwrap(), "");
    }

    // tests/main.swift: "successful missing or wrong-type attribute denied"
    #[test]
    fn successful_missing_or_wrong_type_attribute_is_denied() {
        assert!(decode_attribute::<Value>(AxStatus::Success, None, true).is_err());
        let number = Value::Number(Num::Int(1));
        assert!(bounded_string(Some(&number), 100).is_err());
    }

    // tests/main.swift: "raw identity and Unicode safety data bounded before processing"
    #[test]
    fn raw_identity_and_unicode_safety_data_are_bounded_before_processing() {
        let long = text(&"a".repeat(513));
        assert_eq!(
            bounded_string(Some(&long), 512).unwrap_err().code,
            "E_RESOURCE_LIMIT"
        );
        let wide = text(&"界".repeat(200));
        assert_eq!(
            bounded_string(Some(&wide), 512).unwrap_err().code,
            "E_RESOURCE_LIMIT"
        );
        assert_eq!(
            bounded_string(Some(&text("AXTextField")), 100).unwrap(),
            "AXTextField"
        );
        assert_eq!(bounded_string::<()>(None, 100).unwrap(), "");
    }

    fn probe<'a>(role: &'a str) -> LayoutProbe<'a> {
        LayoutProbe {
            role,
            subrole: "",
            identifier: "",
            name: "",
            value: "",
            enabled: false,
            has_selected: false,
        }
    }

    // tests/main.swift: "only empty disabled unselected AXGroup chrome is omitted"
    #[test]
    fn only_empty_disabled_unselected_group_chrome_is_omitted() {
        assert!(inert_layout_group(&probe("AXGroup")));
        for role in ["AXButton", "AXUnknown"] {
            assert!(!inert_layout_group(&probe(role)));
        }
        for variant in 0..6 {
            let mut group = probe("AXGroup");
            match variant {
                0 => group.subrole = "Meaningful",
                1 => group.identifier = "control",
                2 => group.name = "Label",
                3 => group.value = "State",
                4 => group.enabled = true,
                _ => group.has_selected = true,
            }
            assert!(!inert_layout_group(&group), "variant {variant}");
        }
    }

    // tests/main.swift: "SwiftUI buttons with failed optional subrole stay
    // observable but cannot act"
    #[test]
    fn swiftui_buttons_with_failed_optional_subrole_stay_observable_but_cannot_act() {
        let (subrole, known) =
            observed_subrole::<()>(AxStatus::Failure, None, "AXButton").unwrap();
        assert!(subrole.is_empty() && !known);
        let (_, supported) =
            observed_subrole::<()>(AxStatus::AttributeUnsupported, None, "AXButton").unwrap();
        assert!(supported);
    }

    // tests/main.swift: "subrole permission and stale failures remain fatal for every role"
    #[test]
    fn subrole_permission_and_stale_failures_remain_fatal_for_every_role() {
        for role in ["AXButton", "AXTextField", "AXTextArea"] {
            for status in [
                AxStatus::CannotComplete,
                AxStatus::ApiDisabled,
                AxStatus::InvalidUIElement,
            ] {
                assert!(observed_subrole::<()>(status, None, role).is_err());
            }
        }
        for role in ["AXTextField", "AXTextArea"] {
            assert!(observed_subrole::<()>(AxStatus::Failure, None, role).is_err());
        }
        assert!(observed_subrole(
            AxStatus::Success,
            Some(Value::Number(Num::Int(1))),
            "AXButton"
        )
        .is_err());
    }

    #[test]
    fn unknown_ax_errors_never_take_the_generic_failure_path() {
        assert_eq!(AxStatus::from_raw(-25200), AxStatus::Failure);
        assert_eq!(AxStatus::from_raw(-1), AxStatus::IllegalArgument);
        assert_eq!(AxStatus::from_raw(0), AxStatus::Success);
        assert_eq!(AxStatus::from_raw(-25212), AxStatus::NoValue);
    }

    #[test]
    fn numbers_keep_booleans_distinct() {
        assert!(Num::Bool(true).is_bool() && !Num::Int(1).is_bool());
        assert!(Num::Int(2).as_bool() && !Num::Float(0.0).as_bool());
        assert_eq!(Num::Int(7).string_value(), "7");
    }
}
