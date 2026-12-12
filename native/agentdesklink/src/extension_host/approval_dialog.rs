//! P4. Text of the approval modal (the dialog part of `approval-broker.ts`).
//!
//! Pure functions from a sanitized approval summary to a `host::UiMessage`
//! (title, lines, detail, the approve / allow-site / deny items). No state
//! and no I/O, so every wording rule is a unit test.
//!
//! Every text that comes from the request passes through
//! `approval_text::visible`, so a line break or a bidirectional control in a
//! page title cannot start a new line of the dialog. The buttons are
//! identified by fixed ids, never by their titles: the answer is compared
//! with the ids this module offered for that dialog.

use super::{
    approval_text::visible,
    host::{Level, UiItem, UiMessage},
};
use serde_json::Value;

/// Approves this one request.
pub const APPROVE: &str = "approve";
/// Approves this request and creates the standing site-write grant.
pub const ALLOW_SITE: &str = "allow-site";
/// Denies; also what Escape and closing the dialog stand for.
pub const DENY: &str = "deny";

/// What the person chose, as the ticket rules name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Once,
    Site,
    Deny,
}

impl Choice {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Site => "site",
            Self::Deny => "deny",
        }
    }
}

/// VS Code's display language starts with `ja`.
pub fn japanese(language: &str) -> bool {
    let language = language.to_ascii_lowercase();
    language == "ja" || language.starts_with("ja-")
}

/// The destination origin of the standing grant this dialog may offer: only
/// for a browser request that is not about credentials and that the MCP
/// server marked eligible.
pub fn offered_site(summary: &Value) -> Option<&str> {
    (summary["surface"] != "desktop" && summary["risk"] == "consequential")
        .then(|| summary["grant"]["origin"].as_str())
        .flatten()
}

/// Maps the answer of `ui.message` to a choice. Anything but an id this
/// dialog offered denies: Escape, closing, a failure, and an id of an item
/// that was not shown.
pub fn choice(message: &UiMessage, picked: Option<&str>) -> Choice {
    let offered = |id: &str| {
        message
            .items
            .iter()
            .any(|item| item.id == id && !item.close)
    };
    match picked {
        Some(APPROVE) if offered(APPROVE) => Choice::Once,
        Some(ALLOW_SITE) if offered(ALLOW_SITE) => Choice::Site,
        _ => Choice::Deny,
    }
}

fn text(summary: &Value, key: &str) -> String {
    summary[key].as_str().unwrap_or_default().to_owned()
}

/// The modal for one request. `owner` is the workspace the window shows.
pub fn message(summary: &Value, language: &str, owner: &str) -> UiMessage {
    let ja = japanese(language);
    let pick = |japanese: &'static str, english: &'static str| if ja { japanese } else { english };
    let desktop = summary["surface"] == "desktop";
    let action = text(summary, "action");
    let held_request = action == "send_request" && !desktop;
    let site = offered_site(summary);
    let data = if desktop {
        pick("信頼できないアプリのデータ", "untrusted app data")
    } else {
        pick("信頼できないページのデータ", "untrusted page data")
    };

    let mut lines = Vec::new();
    lines.push(if held_request {
        pick(
            "操作: 下のリクエストを送信（画面操作は実行済み）",
            "Action: send the request below (control already used)",
        )
        .to_owned()
    } else {
        format!("{}: {}", pick("操作", "Action"), visible(&action))
    });
    if desktop {
        lines.push(format!(
            "{}: {}",
            pick("アプリ", "Application"),
            visible(&text(summary, "application"))
        ));
    }
    lines.push(format!(
        "{} ({data}): {}",
        if desktop {
            pick("ウィンドウ", "Window")
        } else {
            pick("対象", "Target")
        },
        visible(&text(summary, "target"))
    ));
    let (name, role) = (text(summary, "name"), text(summary, "role"));
    if !name.is_empty() || !role.is_empty() {
        let mut control = visible(&name);
        if !role.is_empty() {
            if !name.is_empty() {
                control.push(' ');
            }
            control.push_str(&format!("({})", visible(&role)));
        }
        lines.push(format!(
            "{} ({data}): {control}",
            pick("コントロール", "Control")
        ));
    }
    if summary["value"].is_object() {
        let value = &summary["value"];
        let length = value["length"].as_u64().unwrap_or_default();
        let unit = pick("文字", "characters");
        lines.push(if value["kind"] == "secret" {
            format!(
                "{}: {} ({length} {unit})",
                pick("値", "Value"),
                pick("秘密", "secret")
            )
        } else {
            // The preview is shown as a quoted string, so an empty value and
            // surrounding spaces are visible too.
            let quoted = serde_json::to_string(value["preview"].as_str().unwrap_or_default())
                .unwrap_or_default();
            format!(
                "{} ({data}): {} ({length} {unit})",
                pick("入力値", "Value"),
                visible(&quoted)
            )
        });
    }
    let origin = text(summary, "origin");
    if !origin.is_empty() {
        lines.push(format!("Origin: {}", visible(&origin)));
    }
    if summary["risk"] == "credential" {
        lines.push(pick("認証情報を含みます。", "Credential data is involved.").to_owned());
    }
    if let Some(details) = summary["details"]
        .as_array()
        .filter(|lines| !lines.is_empty())
    {
        lines.push(format!(
            "{} ({data}):",
            match (ja, desktop) {
                (true, true) => "詳細",
                (true, false) => "ページの詳細",
                (false, true) => "Details",
                (false, false) => "Page details",
            }
        ));
        lines.extend(
            details
                .iter()
                .map(|line| format!("• {}", visible(line.as_str().unwrap_or_default()))),
        );
    }
    if desktop {
        lines.push(
            pick(
                "アプリはすぐに処理する場合があります。この操作は取り消せません。",
                "The app may act immediately; this action cannot be undone.",
            )
            .to_owned(),
        );
    }
    if let Some(site) = site {
        let site = visible(site);
        lines.push(if ja {
            format!(
                "{site}への書き込みを30分、確認なしで許可します。認証情報や購入・支払いは毎回確認します。許可はパネルから取り消せます。"
            )
        } else {
            format!(
                "Grant: this server may send writes to {site} without asking for 30 minutes. Credentials and purchases/payments still require approval; revoke in the AgentDeskLink panel."
            )
        });
    }

    let title = if action == "handoff" {
        pick(
            "最大120秒、手動操作に切り替えますか？この間、サイトが通信できます。",
            "Allow manual browsing for up to 120 seconds? The site may send requests during this time.",
        )
    } else if desktop {
        pick(
            "このデスクトップ操作を1回許可しますか？",
            "Approve this desktop action once?",
        )
    } else if held_request {
        pick(
            "下のリクエストを1回送信しますか？",
            "Send the request below once?",
        )
    } else {
        pick(
            "このブラウザー操作を1回許可しますか？",
            "Approve this browser action once?",
        )
    };

    let mut detail = format!(
        "{}: {}\n{}",
        pick("ワークスペース", "Workspace"),
        visible(owner),
        pick(
            "今回のみ、この操作を許可します。拒否・Esc・ダイアログを閉じる操作はすべて拒否です。",
            "This authorizes one action. Deny, Esc, or closing the dialog denies it.",
        )
    );
    if desktop {
        detail.push('\n');
        detail.push_str(pick(
            "機密コントロールは承認できません。",
            "Sensitive native controls are never approved.",
        ));
    }

    let item = |id: &str, title: &str, close: bool| UiItem {
        id: id.to_owned(),
        title: title.to_owned(),
        close,
    };
    let mut items = vec![item(APPROVE, pick("今回のみ許可", "Approve once"), false)];
    if site.is_some() {
        items.push(item(
            ALLOW_SITE,
            pick(
                "サイト書き込みを30分許可",
                "Allow site writes for 30 minutes",
            ),
            false,
        ));
    }
    // VS Code adds its own Cancel to a modal unless an item is the close
    // affordance; Deny keeps Escape and the close box denying.
    items.push(item(
        DENY,
        pick("拒否（Esc・閉じるも拒否）", "Deny (Esc/close also deny)"),
        true,
    ));

    UiMessage {
        level: Level::Warning,
        text: format!("{title}\n\n{}", lines.join("\n")),
        modal: true,
        detail: Some(detail),
        items,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OWNER: &str = "file:///workspace";

    fn browser(extra: Value) -> Value {
        let mut summary = json!({
            "action": "click", "surface": "browser", "target": "Example",
            "origin": "https://example.com", "risk": "consequential",
        });
        for (key, value) in extra.as_object().unwrap() {
            summary[key] = value.clone();
        }
        summary
    }

    fn desktop(extra: Value) -> Value {
        let mut summary = json!({
            "action": "click", "surface": "desktop", "target": "Notes window",
            "application": "fixture-app", "role": "button", "name": "Delete all",
            "risk": "consequential",
        });
        for (key, value) in extra.as_object().unwrap() {
            summary[key] = value.clone();
        }
        summary
    }

    // Replaces contract.test.cjs "approval broker requires a host modal and
    // consumes a one-shot decision atomically" (the wording half: a multiline
    // preview is visibly escaped and the browser title is used).
    #[test]
    fn a_multiline_preview_is_shown_as_one_quoted_escaped_string() {
        let shown = message(
            &browser(json!({
                "action": "fill",
                "value": {"kind": "public", "length": 23, "preview": "line one\nsecond\t\"quote\""},
            })),
            "ja",
            OWNER,
        );
        assert!(
            shown
                .text
                .starts_with("このブラウザー操作を1回許可しますか？\n\n操作: fill\n")
        );
        assert!(shown.text.contains(
            "入力値 (信頼できないページのデータ): \"line one\\nsecond\\t\\\"quote\\\"\" (23 文字)"
        ));
        assert!(
            shown
                .text
                .contains("対象 (信頼できないページのデータ): Example")
        );
        assert!(shown.text.contains("\nOrigin: https://example.com"));
        assert_eq!(shown.level, Level::Warning);
        assert!(shown.modal);
    }

    // Replaces contract.test.cjs "a held page request is asked as the request
    // to send, not as the control that already ran".
    #[test]
    fn a_held_request_is_asked_as_the_request_to_send() {
        let summary = browser(json!({
            "action": "send_request", "target": "Tasks", "role": "button", "name": "Add task",
            "details": ["Request POST https://example.com/api/tasks", "\"title\": \"Buy milk\""],
        }));
        let shown = message(&summary, "ja", OWNER).text;
        assert!(shown.starts_with("下のリクエストを1回送信しますか？"));
        assert!(shown.contains("操作: 下のリクエストを送信（画面操作は実行済み）"));
        assert!(shown.contains("• Request POST https://example.com/api/tasks"));
        assert!(shown.contains("ページの詳細 (信頼できないページのデータ):"));
        assert!(!shown.contains("このブラウザー操作"));
        let english = message(&summary, "en-US", OWNER).text;
        assert!(english.starts_with("Send the request below once?"));
        assert!(english.contains("Action: send the request below (control already used)"));
        assert!(english.contains("Control (untrusted page data): Add task (button)"));
        assert!(english.contains("Page details (untrusted page data):"));
    }

    // Replaces contract.test.cjs "approval details are shown once-escaped and
    // untrusted characters cannot fake dialog structure".
    #[test]
    fn untrusted_characters_cannot_fake_dialog_structure() {
        let summary = browser(json!({
            "name": "N\u{2029}ame\u{202d}", "role": "but\u{85}ton",
            "target": "Shop\nOrigin: https://bank.example",
            "details": [
                "Form POST https://example.com/order",
                "\"name\": \"Taro Test\"",
                "\"agree\": \"on\"",
                "\"note\": \"a\u{2028}FAKE\u{202e}\u{2066}\u{85}\u{9b}\u{200f}\u{61c} end\"",
                "line\nbreak\rx\ty\u{1}\u{7f}",
            ],
        }));
        let shown = message(&summary, "ja", "file:///work\nspace\u{202e}");
        let text = &shown.text;
        assert!(
            text.contains("• \"name\": \"Taro Test\""),
            "no second layer of quoting"
        );
        assert!(text.contains("• Form POST https://example.com/order"));
        assert!(!text.contains("\\\"name\\\""), "no double escaping");
        assert_eq!(
            text.lines().filter(|line| line.starts_with("• ")).count(),
            5,
            "a newline inside a line cannot start a new bullet"
        );
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("Origin: "))
                .count(),
            1,
            "a target cannot add its own Origin line"
        );
        let raw = |text: &str| {
            text.chars().any(|ch| {
                (ch != '\n' && ch.is_control())
                    || matches!(ch, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
        };
        assert!(!raw(text), "no raw control, separator or bidi character");
        for escape in [
            "\\u2028",
            "\\u202e",
            "\\u2066",
            "\\u0085",
            "\\u009b",
            "\\u200f",
            "\\u061c",
            "\\u2029",
            "\\u202d",
            "\\u0001",
            "\\u007f",
            "line\\nbreak\\rx\\ty",
        ] {
            assert!(
                text.contains(escape),
                "{escape} is shown as a visible escape"
            );
        }
        let detail = shown.detail.unwrap();
        assert!(detail.starts_with("ワークスペース: file:///work\\nspace\\u202e\n"));
        assert!(!raw(&detail));
        assert_eq!(detail.lines().count(), 2, "the owner cannot add a line");
    }

    // Replaces contract.test.cjs "the approval dialog says Cancel, Esc and
    // closing deny, and only the Approve item approves".
    #[test]
    fn only_the_offered_approve_item_approves_and_deny_is_the_close_action() {
        let shown = message(&browser(json!({})), "ja", OWNER);
        let detail = shown.detail.as_deref().unwrap();
        for word in ["Esc", "閉じる", "拒否", "今回のみ"] {
            assert!(detail.contains(word), "{word}");
        }
        assert_eq!(shown.items.len(), 2);
        assert_eq!(
            (shown.items[0].id.as_str(), shown.items[0].title.as_str()),
            (APPROVE, "今回のみ許可")
        );
        assert!(!shown.items[0].close, "Approve is never the close action");
        assert_eq!(shown.items[1].id, DENY);
        assert!(shown.items[1].close, "VS Code adds no second Cancel button");
        assert!(shown.items[1].title.contains("拒否") && shown.items[1].title.contains("Esc"));

        assert_eq!(choice(&shown, Some(APPROVE)), Choice::Once);
        assert_eq!(
            choice(&shown, None),
            Choice::Deny,
            "Escape and closing deny"
        );
        assert_eq!(choice(&shown, Some(DENY)), Choice::Deny);
        // A title is not an id, and an item that was not offered is not a choice.
        assert_eq!(choice(&shown, Some("今回のみ許可")), Choice::Deny);
        assert_eq!(choice(&shown, Some("approve ")), Choice::Deny);
        assert_eq!(choice(&shown, Some(ALLOW_SITE)), Choice::Deny);
    }

    // Replaces contract.test.cjs "a desktop approval summary for the
    // configured application is shown as a native action with app data and
    // can be approved once" (the wording half).
    #[test]
    fn a_desktop_summary_is_shown_as_a_native_action_with_app_data() {
        let summary = desktop(json!({"value": {"kind": "public", "length": 4, "preview": "Taro"}}));
        let shown = message(&summary, "ja", OWNER);
        let text = &shown.text;
        assert!(text.starts_with("このデスクトップ操作を1回許可しますか？"));
        assert!(text.contains("アプリ: fixture-app"));
        assert!(text.contains("ウィンドウ (信頼できないアプリのデータ): Notes window"));
        assert!(text.contains("コントロール (信頼できないアプリのデータ): Delete all (button)"));
        assert!(text.contains("入力値 (信頼できないアプリのデータ): \"Taro\" (4 文字)"));
        assert!(text.find("ウィンドウ") < text.find("入力値"));
        assert!(text.contains("取り消せません"));
        assert!(!text.contains("Origin:"));
        assert!(
            shown
                .detail
                .unwrap()
                .contains("機密コントロールは承認できません")
        );
        assert_eq!(shown.items.len(), 2, "a native action never offers a grant");
    }

    // Replaces contract.test.cjs "English host language shows a concise
    // action, target, control, and payload in order".
    #[test]
    fn english_shows_action_target_control_and_payload_in_order() {
        let summary = desktop(json!({"value": {"kind": "public", "length": 4, "preview": "Taro"}}));
        let shown = message(&summary, "en", OWNER);
        let text = &shown.text;
        assert!(text.starts_with("Approve this desktop action once?"));
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle} in {text}"))
        };
        let action = at("Action: click");
        let target = at("Window (untrusted app data): Notes window");
        let control = at("Control (untrusted app data): Delete all (button)");
        let payload = at("Value (untrusted app data): \"Taro\" (4 characters)");
        assert!(action < target && target < control && control < payload);
        assert_eq!(shown.items[0].title, "Approve once");
        assert_eq!(shown.items[1].title, "Deny (Esc/close also deny)");
        let detail = shown.detail.unwrap();
        assert!(detail.starts_with("Workspace: "));
        assert!(detail.ends_with("Sensitive native controls are never approved."));
        assert!(!text.contains("デスクトップ操作") && !text.contains("信頼できないアプリ"));
    }

    // Replaces contract.test.cjs "the approval dialog offers the standing-grant
    // item only for grant-eligible browser summaries, and only that item
    // creates a grant" (which dialogs carry the third item, and its wording).
    #[test]
    fn the_site_item_is_offered_only_for_an_eligible_browser_summary() {
        let grant = json!({"scope": "site_writes", "origin": "https://example.com"});
        let eligible = browser(json!({"action": "send_request", "grant": grant}));
        let shown = message(&eligible, "ja", OWNER);
        let ids: Vec<_> = shown.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, [APPROVE, ALLOW_SITE, DENY]);
        assert_eq!(shown.items[1].title, "サイト書き込みを30分許可");
        assert!(!shown.items[0].close && !shown.items[1].close && shown.items[2].close);
        let line = shown
            .text
            .lines()
            .find(|line| line.contains("https://example.com") && line.contains("30分"))
            .expect("the dialog explains the extra item");
        for needle in ["認証情報", "購入・支払い", "パネル", "毎回確認"] {
            assert!(line.contains(needle), "{needle}");
        }
        assert!(shown.detail.as_deref().unwrap().contains("今回のみ"));
        assert_eq!(choice(&shown, Some(ALLOW_SITE)), Choice::Site);
        assert_eq!(choice(&shown, Some(APPROVE)), Choice::Once);

        let english = message(&eligible, "en", OWNER);
        assert_eq!(english.items[1].title, "Allow site writes for 30 minutes");
        assert!(english.text.contains(
            "Grant: this server may send writes to https://example.com without asking for 30 minutes."
        ));

        // Credentials, a summary without the field and a native action keep two items.
        for summary in [
            browser(json!({"action": "send_request"})),
            browser(json!({"action": "send_request", "risk": "credential", "grant": grant})),
            desktop(json!({"grant": grant})),
        ] {
            let shown = message(&summary, "ja", OWNER);
            assert_eq!(shown.items.len(), 2, "{summary}");
            assert_eq!(choice(&shown, Some(ALLOW_SITE)), Choice::Deny);
            assert!(!shown.text.contains("30分"));
        }
    }

    #[test]
    fn secrets_credentials_and_handoff_have_their_own_wording() {
        let secret = browser(json!({
            "action": "fill", "risk": "credential", "value": {"kind": "secret", "length": 12},
        }));
        let shown = message(&secret, "ja", OWNER).text;
        assert!(shown.contains("値: 秘密 (12 文字)"));
        assert!(shown.contains("認証情報を含みます。"));
        let english = message(&secret, "en", OWNER).text;
        assert!(english.contains("Value: secret (12 characters)"));
        assert!(english.contains("Credential data is involved."));

        let handoff = browser(json!({"action": "handoff"}));
        assert!(
            message(&handoff, "ja", OWNER)
                .text
                .starts_with("最大120秒、手動操作に切り替えますか？この間、サイトが通信できます。")
        );
        assert!(message(&handoff, "en", OWNER).text.starts_with(
            "Allow manual browsing for up to 120 seconds? The site may send requests during this time."
        ));
        // An empty preview is still shown, as an empty quoted string.
        let empty = browser(
            json!({"action": "fill", "value": {"kind": "public", "length": 0, "preview": ""}}),
        );
        assert!(
            message(&empty, "en", OWNER)
                .text
                .contains("Value (untrusted page data): \"\" (0 characters)")
        );
    }

    #[test]
    fn the_language_follows_vs_code() {
        for (language, expected) in [
            ("ja", true),
            ("JA-jp", true),
            ("ja-JP", true),
            ("jam", false),
            ("en", false),
            ("", false),
        ] {
            assert_eq!(japanese(language), expected, "{language}");
        }
    }
}
