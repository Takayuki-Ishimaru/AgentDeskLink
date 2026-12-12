//! Ported from `tests/evaluation-browser.test.ts` (secret labels) and `src/privacy.ts`.
use adl_engine_core::privacy::{is_sensitive_label, is_sensitive_text};

#[test]
fn ordinary_labels_are_not_secret() {
    for name in [
        "Shipping address", "Author", "monkey", "Quantity", "Keyboard", "spinning", "Search",
        "Email", "Delete item", "OK", "keyboard shortcut", "Authority", "Tokyo",
    ] {
        assert!(!is_sensitive_text(name), "{name}");
    }
}

#[test]
fn secret_labels_use_boundaries_and_identifier_segments() {
    for name in [
        "PIN", "auth", "api_key", "access-token", "accessToken", "newPassword", "APIKeyInput",
        "apiKey1", "password1", "accessToken2", "暗証番号", "パスワード", "認証コード",
        "ＡＰＩキー", "API key", "Password", "Key", "session", "Cookie", "one-time code",
        "Card Number", "CVV", "秘密鍵", "シークレット", "ワンタイムパスワード",
        "アクセストークン", "APIキー",
    ] {
        assert!(is_sensitive_text(name), "{name}");
    }
}

#[test]
fn any_label_is_enough_and_none_is_not() {
    assert!(is_sensitive_label(["Reference", "パスワード"]));
    assert!(!is_sensitive_label(["Reference", "Title"]));
    assert!(!is_sensitive_label(std::iter::empty::<&str>()));
}
