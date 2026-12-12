//! Label vocabularies shared with the Linux and Windows helpers: secret
//! detection, the consequential-control vocabulary, redaction and role names.
use regex::Regex;
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

fn compile(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("fixed label pattern"))
}

// The boundaries are consumed (the original used lookahead). Only existence of
// a match is observed, so the two forms accept the same strings.
const SECRET_PATTERN: &str = r"(?i)(?:^|[^a-z0-9])(?:password|passwd|pwd|passcode|secret|token|api[ _-]*key|access[ _-]*(?:key|token)|refresh[ _-]*token|private[ _-]*key|key|credentials?|authorization|auth|bearer|otp|cvv|cvc|session(?:[ _-]*id)?|cookie|pin|ssn|one[ _-]*time(?:[ _-]*(?:password|code))?|credit[ _-]*card|card[ _-]*number|cc[ _-]*(?:number|csc))(?:$|[^a-z0-9])|パスワード|暗証番号|認証(?:コード|情報|トークン|キー)|ワンタイム(?:パスワード|コード)|秘密鍵|秘密キー|シークレット|アクセストークン|APIキー";

// `remove` is excluded here: it is only consequential unless followed by
// "filter(s)", which needs lookahead, so it is checked separately.
const CONSEQUENTIAL_PATTERN: &str = r"(?i)\b(?:delete|upload|send|submit|purchase|checkout|pay|payment|login|log\s*in|sign\s*in|sign\s*up|register|withdraw|transfer|confirm|cancel|order|close|quit|exit|discard|do(?:n't| not)\s+save)\b|削除|購入|注文|支払|決済|送信|登録|取消|取り消|キャンセル|振込|送金|転送|申込|申し込|解約|確定|ログイン|閉じる|終了|破棄|保存しない";

fn replace_all(text: &str, pattern: &Regex, replacement: &str) -> String {
    pattern.replace_all(text, replacement).into_owned()
}

/// NFKC plus the camelCase / letter-digit splitting shared by both vocabularies.
fn split_words(label: &str) -> String {
    static A: OnceLock<Regex> = OnceLock::new();
    static B: OnceLock<Regex> = OnceLock::new();
    static C: OnceLock<Regex> = OnceLock::new();
    static D: OnceLock<Regex> = OnceLock::new();
    let normalized: String = label.nfkc().collect();
    let step = replace_all(&normalized, compile(&A, r"([A-Z])([A-Z][a-z])"), "$1 $2");
    let step = replace_all(&step, compile(&B, r"([a-z0-9])([A-Z])"), "$1 $2");
    let step = replace_all(&step, compile(&C, r"([A-Za-z])([0-9])"), "$1 $2");
    replace_all(&step, compile(&D, r"([0-9])([A-Za-z])"), "$1 $2")
}

pub fn secret_label(label: &str) -> bool {
    static SECRET: OnceLock<Regex> = OnceLock::new();
    compile(&SECRET, SECRET_PATTERN).is_match(&split_words(label))
}

pub fn consequential_label(label: &str) -> bool {
    static SEPARATORS: OnceLock<Regex> = OnceLock::new();
    static CONSEQUENTIAL: OnceLock<Regex> = OnceLock::new();
    static REMOVE: OnceLock<Regex> = OnceLock::new();
    static FILTERS: OnceLock<Regex> = OnceLock::new();
    let text = replace_all(&split_words(label), compile(&SEPARATORS, r"[_-]+"), " ");
    if compile(&CONSEQUENTIAL, CONSEQUENTIAL_PATTERN).is_match(&text) {
        return true;
    }
    let filters = compile(&FILTERS, r"(?i)^\s+filters?\b");
    compile(&REMOVE, r"(?i)\bremove\b")
        .find_iter(&text)
        .any(|found| !filters.is_match(&text[found.end()..]))
}

/// The broader substring vocabulary used to redact observed text.
pub fn unsafe_label(text: &str) -> bool {
    static BLOCKED: OnceLock<Regex> = OnceLock::new();
    secret_label(text)
        || compile(
            &BLOCKED,
            r"(?i)delete|remove|upload|send|submit|purchase|checkout|pay(?:ment)?|log.?in|sign.?in|transfer",
        )
        .is_match(text)
}

fn token_shape(text: &str) -> bool {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    compile(&TOKEN, r"(?:sk-|Bearer |EMP[-_]?\d)").is_match(text)
}

/// Mask unsafe text, otherwise keep at most 512 UTF-8 bytes of whole characters.
pub fn redact(text: &str) -> String {
    if unsafe_label(text) || text.contains('@') || token_shape(text) {
        return "[redacted]".into();
    }
    let mut result = String::new();
    for cluster in text.graphemes(true) {
        if result.len() + cluster.len() > 512 {
            break;
        }
        result.push_str(cluster);
    }
    result
}

/// Normalized public role for a raw AX role.
pub fn role(raw: &str) -> &'static str {
    match raw {
        "AXWindow" => "window",
        "AXTextField" | "AXTextArea" => "textbox",
        "AXButton" => "button",
        "AXCheckBox" => "checkbox",
        "AXRadioButton" => "radio",
        "AXStaticText" => "text",
        "AXGroup" => "group",
        "AXScrollArea" => "region",
        "AXScrollBar" => "scrollbar",
        "AXRow" | "AXCell" => "option",
        "AXPopUpButton" => "combobox",
        "AXList" => "list",
        "AXTabGroup" => "tablist",
        _ => "group",
    }
}

/// The narrower role mapping used while resolving a physical input target.
pub fn input_role(raw: &str) -> &str {
    match raw {
        "AXButton" => "button",
        "AXTextField" | "AXTextArea" => "textbox",
        other => other,
    }
}

/// Unsafe-content check used by the interactive input surface.
pub fn input_unsafe(text: &str) -> bool {
    static BLOCKED: OnceLock<Regex> = OnceLock::new();
    compile(
        &BLOCKED,
        r"(?i)password|secret|credential|token|api.?key|delete|remove|upload|send|submit|purchase|checkout|pay(?:ment)?|log.?in|sign.?in|transfer",
    )
    .is_match(text)
        || text.contains('@')
        || token_shape(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    // tests/main.swift: "secret labels preserve ordinary fields and protect
    // Japanese and identifier forms"
    #[test]
    fn secret_labels_preserve_ordinary_fields_and_protect_japanese_and_identifier_forms() {
        for label in ["Shipping address", "Author", "spinbutton", "Quantity", "monkey"] {
            assert!(!secret_label(label), "{label}");
        }
        for label in [
            "PIN",
            "auth",
            "api_key",
            "access-token",
            "accessToken",
            "newPassword",
            "APIKeyInput",
            "apiKey1",
            "password1",
            "accessToken2",
            "暗証番号",
            "パスワード",
            "認証コード",
            "ＡＰＩキー",
        ] {
            assert!(secret_label(label), "{label}");
        }
    }

    // tests/main.swift: "consequential labels follow the shared browser/Linux
    // vocabulary after identifier splitting"
    #[test]
    fn consequential_labels_follow_the_shared_vocabulary_after_identifier_splitting() {
        for label in [
            "",
            "Find",
            "Fixture button",
            "Remove filters",
            "Shipping address",
            "Recorder",
            "Payload",
            "Sender",
            "Registered users",
            "Confirmation",
            "FixtureText",
            "Orders list",
        ] {
            assert!(!consequential_label(label), "{label}");
        }
        for label in [
            "Delete record",
            "btnDelete",
            "delete_all",
            "delete-row",
            "Submit Form",
            "Log in",
            "login",
            "LogIn",
            "Sign up",
            "sign-in",
            "Remove item",
            "sendMail",
            "Pay now",
            "Checkout",
            "Transfer funds",
            "Cancel order",
            "Order",
            "Close",
            "Quit",
            "Exit",
            "Discard",
            "Don't save",
            "Do not save",
            "閉じる",
            "終了",
            "破棄",
            "保存しない",
            "削除",
            "注文を確定",
            "キャンセル",
            "ログイン",
            "振込",
            "Ｄｅｌｅｔｅ",
            "送信",
        ] {
            assert!(consequential_label(label), "{label}");
        }
    }

    #[test]
    fn remove_followed_by_filters_is_only_exempt_for_the_whole_word() {
        assert!(!consequential_label("Remove filter"));
        assert!(consequential_label("Remove filtered rows"));
        assert!(consequential_label("Remove filters and delete"));
        assert!(consequential_label("Remove"));
    }

    #[test]
    fn redaction_masks_unsafe_text_and_bounds_whole_characters() {
        assert_eq!(redact("Delete record"), "[redacted]");
        assert_eq!(redact("name@example.com"), "[redacted]");
        assert_eq!(redact("Bearer abc"), "[redacted]");
        assert_eq!(redact("EMP-12"), "[redacted]");
        assert_eq!(redact("Fixture button"), "Fixture button");
        let long = "界".repeat(400);
        let kept = redact(&long);
        assert!(kept.len() <= 512 && kept.chars().all(|c| c == '界'));
        assert_eq!(kept.len(), 510);
    }

    #[test]
    fn roles_use_the_shared_vocabulary() {
        assert_eq!(role("AXTextArea"), "textbox");
        assert_eq!(role("AXCell"), "option");
        assert_eq!(role("AXUnknown"), "group");
        assert_eq!(input_role("AXButton"), "button");
        assert_eq!(input_role("AXSlider"), "AXSlider");
    }

    #[test]
    fn input_vocabulary_is_a_separate_list() {
        assert!(input_unsafe("Password"));
        assert!(input_unsafe("a@b"));
        assert!(!input_unsafe("Canvas"));
        assert!(!unsafe_label("Canvas"));
    }
}
