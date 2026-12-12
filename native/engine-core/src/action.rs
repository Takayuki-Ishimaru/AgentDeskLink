use serde::Deserialize;

#[derive(Deserialize)]
pub struct Facts {
    action: Option<String>,
    browser: bool,
    include_diff_valid: bool,
    press_key: Option<String>,
    url_valid: bool,
    value_is_string: bool,
    direction: Option<String>,
    direction_present: bool,
    direction_truthy: bool,
    checked_valid: bool,
    point_present: bool,
    point_valid: bool,
    element_defined: bool,
    element_truthy: bool,
    expected_target_present: bool,
    expected_target_valid: bool,
    timeout_valid: bool,
    condition_present: bool,
}

pub fn invalid_field(f: &Facts) -> Option<&'static str> {
    if !f.include_diff_valid {
        return Some("include_diff");
    }
    let action = match f.action.as_deref() {
        Some(
            action @ ("click" | "fill" | "select" | "check" | "scroll" | "navigate" | "read_state"
            | "wait_for" | "press" | "back" | "hover"),
        ) => action,
        _ => return Some("action"),
    };
    if matches!(action, "press" | "back" | "hover") && !f.browser {
        return Some("unsupported_action");
    }
    if action == "press"
        && !matches!(
            f.press_key.as_deref(),
            Some(
                "Enter"
                    | "Escape"
                    | "Tab"
                    | "ArrowUp"
                    | "ArrowDown"
                    | "ArrowLeft"
                    | "ArrowRight"
                    | "Home"
                    | "End"
                    | "PageUp"
                    | "PageDown"
                    | "Space"
            )
        )
    {
        return Some("value");
    }
    if action == "navigate" && !f.url_valid {
        return Some("url");
    }
    if (action == "fill" || (action == "select" && f.browser)) && !f.value_is_string {
        return Some("value");
    }
    if action == "scroll" && !f.browser && !f.direction_truthy {
        return Some("direction");
    }
    if action == "check" && !f.checked_valid {
        return Some("checked");
    }
    if f.point_present && (action != "click" || !f.browser || !f.point_valid || f.element_truthy) {
        return Some("point");
    }
    let page_scroll = action == "scroll" && f.browser && !f.element_defined && !f.point_present;
    if matches!(
        action,
        "click" | "fill" | "select" | "check" | "scroll" | "press" | "hover"
    ) && !f.element_truthy
        && !f.point_present
        && !page_scroll
    {
        return Some("element_id");
    }
    if page_scroll && !f.direction_present {
        return Some("direction");
    }
    if page_scroll && f.expected_target_present {
        return Some("expected_target");
    }
    if f.direction_present && !matches!(f.direction.as_deref(), Some("up" | "down")) {
        return Some("direction");
    }
    if !f.timeout_valid {
        return Some("timeout_ms");
    }
    if action == "wait_for" && !f.condition_present {
        return Some("condition");
    }
    (!f.expected_target_valid).then_some("expected_target")
}
