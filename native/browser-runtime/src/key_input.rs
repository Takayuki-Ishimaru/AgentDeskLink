use serde::Serialize;
use serde_json::json;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Plan {
    // The text never crosses this boundary: the host calls Input.insertText with
    // the original UTF-16 string, preserving IME composition and lone surrogates.
    InsertText,
    Delete { down: KeyDown, up: KeyUp },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyDown {
    #[serde(rename = "type")]
    event: &'static str,
    modifiers: u8,
    windows_virtual_key_code: u8,
    code: &'static str,
    commands: &'static [&'static str],
    key: &'static str,
    text: &'static str,
    unmodified_text: &'static str,
    auto_repeat: bool,
    location: u8,
    is_keypad: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyUp {
    #[serde(rename = "type")]
    event: &'static str,
    modifiers: u8,
    key: &'static str,
    windows_virtual_key_code: u8,
    code: &'static str,
    location: u8,
    is_keypad: bool,
}

pub fn plan(empty: bool, is_mac: bool) -> Plan {
    if !empty {
        return Plan::InsertText;
    }
    Plan::Delete {
        down: KeyDown {
            event: "rawKeyDown",
            modifiers: 0,
            windows_virtual_key_code: 46,
            code: "Delete",
            commands: if is_mac { &["deleteForward"] } else { &[] },
            key: "Delete",
            text: "",
            unmodified_text: "",
            auto_repeat: false,
            location: 0,
            is_keypad: false,
        },
        up: KeyUp {
            event: "keyUp",
            modifiers: 0,
            key: "Delete",
            windows_virtual_key_code: 46,
            code: "Delete",
            location: 0,
            is_keypad: false,
        },
    }
}

/// Canonical browser keys and their CDP input packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressKey {
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Home,
    End,
    PageUp,
    PageDown,
    Escape,
    Enter,
    Tab,
    Space,
}

impl PressKey {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "ArrowLeft" => Some(Self::ArrowLeft),
            "ArrowRight" => Some(Self::ArrowRight),
            "ArrowUp" => Some(Self::ArrowUp),
            "ArrowDown" => Some(Self::ArrowDown),
            "Home" => Some(Self::Home),
            "End" => Some(Self::End),
            "PageUp" => Some(Self::PageUp),
            "PageDown" => Some(Self::PageDown),
            "Escape" => Some(Self::Escape),
            "Enter" => Some(Self::Enter),
            "Tab" => Some(Self::Tab),
            "Space" => Some(Self::Space),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::ArrowLeft => "ArrowLeft",
            Self::ArrowRight => "ArrowRight",
            Self::ArrowUp => "ArrowUp",
            Self::ArrowDown => "ArrowDown",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::Escape => "Escape",
            Self::Enter => "Enter",
            Self::Tab => "Tab",
            Self::Space => "Space",
        }
    }

    pub fn packet(self, key_down: bool) -> serde_json::Value {
        let name = self.name();
        let windows_virtual_key_code = match self {
            Self::ArrowLeft => 37,
            Self::ArrowRight => 39,
            Self::ArrowUp => 38,
            Self::ArrowDown => 40,
            Self::Home => 36,
            Self::End => 35,
            Self::PageUp => 33,
            Self::PageDown => 34,
            Self::Escape => 27,
            Self::Enter => 13,
            Self::Tab => 9,
            Self::Space => 32,
        };
        // Enter and Space produce text on keydown, so they use keyDown rather
        // than rawKeyDown; Tab stays a raw key with no text.
        let text = match (self, key_down) {
            (Self::Enter, true) => Some("\r"),
            (Self::Space, true) => Some(" "),
            _ => None,
        };
        let event_key = match self {
            Self::Space => " ",
            _ => name,
        };
        let mut packet = json!({
            "type": match (text, key_down) {
                (Some(_), true) => "keyDown",
                _ if key_down => "rawKeyDown",
                _ => "keyUp",
            },
            "key": event_key,
            "code": name,
            "windowsVirtualKeyCode": windows_virtual_key_code,
            "modifiers": 0,
            "autoRepeat": false,
            "isKeypad": false,
            "location": 0,
        });
        if let Some(text) = text {
            packet["text"] = json!(text);
            packet["unmodifiedText"] = json!(text);
        }
        packet
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn linux_delete_uses_empty_commands() {
        assert_eq!(
            json!(plan(true, false)),
            json!({
                "kind": "delete",
                "down": {
                    "type": "rawKeyDown", "modifiers": 0, "windowsVirtualKeyCode": 46,
                    "code": "Delete", "commands": [], "key": "Delete", "text": "",
                    "unmodifiedText": "", "autoRepeat": false, "location": 0, "isKeypad": false
                },
                "up": {
                    "type": "keyUp", "modifiers": 0, "key": "Delete",
                    "windowsVirtualKeyCode": 46, "code": "Delete", "location": 0, "isKeypad": false
                }
            })
        );
    }

    #[test]
    fn mac_delete_forwards_the_editing_command() {
        assert_eq!(
            json!(plan(true, true)),
            json!({
                "kind": "delete",
                "down": {
                    "type": "rawKeyDown", "modifiers": 0, "windowsVirtualKeyCode": 46,
                    "code": "Delete", "commands": ["deleteForward"], "key": "Delete", "text": "",
                    "unmodifiedText": "", "autoRepeat": false, "location": 0, "isKeypad": false
                },
                "up": {
                    "type": "keyUp", "modifiers": 0, "key": "Delete",
                    "windowsVirtualKeyCode": 46, "code": "Delete", "location": 0, "isKeypad": false
                }
            })
        );
    }

    #[test]
    fn nonempty_inserts_without_touching_the_text_on_both_platforms() {
        for is_mac in [false, true] {
            assert_eq!(json!(plan(false, is_mac)), json!({"kind": "insert_text"}));
        }
    }

    #[test]
    fn navigation_keys_have_exact_nonactivating_packets() {
        for (key, name, virtual_code) in [
            (PressKey::ArrowLeft, "ArrowLeft", 37),
            (PressKey::ArrowRight, "ArrowRight", 39),
            (PressKey::ArrowUp, "ArrowUp", 38),
            (PressKey::ArrowDown, "ArrowDown", 40),
            (PressKey::Home, "Home", 36),
            (PressKey::End, "End", 35),
            (PressKey::PageUp, "PageUp", 33),
            (PressKey::PageDown, "PageDown", 34),
            (PressKey::Escape, "Escape", 27),
        ] {
            assert_eq!(PressKey::parse(name), Some(key));
            assert_eq!(key.name(), name);
            for (down, event) in [(true, "rawKeyDown"), (false, "keyUp")] {
                assert_eq!(
                    key.packet(down),
                    json!({
                        "type":event, "key":name, "code":name,
                        "windowsVirtualKeyCode":virtual_code, "modifiers":0,
                        "autoRepeat":false, "isKeypad":false, "location":0
                    })
                );
            }
        }
    }

    #[test]
    fn activation_keys_have_exact_down_and_up_packets() {
        for (name, key) in [
            ("Enter", PressKey::Enter),
            ("Tab", PressKey::Tab),
            ("Space", PressKey::Space),
        ] {
            assert_eq!(PressKey::parse(name), Some(key));
            assert_eq!(key.name(), name);
        }
        assert_eq!(
            PressKey::Enter.packet(true),
            json!({
                "type": "keyDown", "key": "Enter", "code": "Enter",
                "windowsVirtualKeyCode": 13, "modifiers": 0,
                "autoRepeat": false, "isKeypad": false, "location": 0,
                "text": "\r", "unmodifiedText": "\r"
            })
        );
        assert_eq!(
            PressKey::Enter.packet(false),
            json!({
                "type": "keyUp", "key": "Enter", "code": "Enter",
                "windowsVirtualKeyCode": 13, "modifiers": 0,
                "autoRepeat": false, "isKeypad": false, "location": 0
            })
        );
        assert_eq!(
            PressKey::Tab.packet(true),
            json!({
                "type": "rawKeyDown", "key": "Tab", "code": "Tab",
                "windowsVirtualKeyCode": 9, "modifiers": 0,
                "autoRepeat": false, "isKeypad": false, "location": 0
            })
        );
        assert_eq!(
            PressKey::Tab.packet(false),
            json!({
                "type": "keyUp", "key": "Tab", "code": "Tab",
                "windowsVirtualKeyCode": 9, "modifiers": 0,
                "autoRepeat": false, "isKeypad": false, "location": 0
            })
        );
        assert_eq!(
            PressKey::Space.packet(true),
            json!({
                "type": "keyDown", "key": " ", "code": "Space",
                "windowsVirtualKeyCode": 32, "modifiers": 0,
                "autoRepeat": false, "isKeypad": false, "location": 0,
                "text": " ", "unmodifiedText": " "
            })
        );
        assert_eq!(
            PressKey::Space.packet(false),
            json!({
                "type": "keyUp", "key": " ", "code": "Space",
                "windowsVirtualKeyCode": 32, "modifiers": 0,
                "autoRepeat": false, "isKeypad": false, "location": 0
            })
        );
    }

    #[test]
    fn press_keys_deny_aliases_and_modified_tokens() {
        for name in [
            " ",
            "Backspace",
            "Delete",
            "arrowleft",
            "ARROWLEFT",
            "ArrowLeft ",
            " ArrowLeft",
            "ArrowLeft\n",
            "ArrowLeft:",
            "Shift+ArrowLeft",
            "ArrowLeft\0",
            "Home ",
            "Ｈｏｍｅ",
            "Homekey",
            "End:",
            "Ends",
            "ArrowRightX",
            "",
            "Shift+Tab",
            "Ctrl+Enter",
            "Return",
            "enter",
            "ENTER",
            "tab",
            "TAB",
            "space",
            "SPACE",
            "Enter ",
            " Tab",
            "Space\n",
            "Enter:",
            "Tabs",
            "Spaced",
            "EnterX",
        ] {
            assert_eq!(PressKey::parse(name), None, "{name:?}");
        }
    }
}
