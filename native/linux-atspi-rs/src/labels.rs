use fancy_regex::Regex;
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

const CONSEQUENTIAL: &str = concat!(
    r"(?i)\b(?:delete|remove(?!\s+filters?\b)|upload|send|submit|purchase|checkout|pay|payment|login|log\s*in|sign\s*in|sign\s*up|register|withdraw|transfer|confirm|cancel|order|close|quit|exit|discard|do(?:n't| not)\s+save)\b",
    r"|削除|購入|注文|支払|決済|送信|登録|取消|取り消|キャンセル|振込|送金|転送|申込|申し込|解約|確定|ログイン|閉じる|終了|破棄|保存しない",
);

const SECRET: &str = concat!(
    r"(?i)(?:^|[^a-z0-9])(?:password|passwd|pwd|passcode|secret|token|api[ _-]*key|access[ _-]*(?:key|token)|refresh[ _-]*token|private[ _-]*key|credentials?|authorization|auth|bearer|otp|cvv|cvc",
    r"|session[ _-]*(?:id|token|key|cookie)|ssn|one[ _-]*time(?:[ _-]*(?:password|code))?|credit[ _-]*card|card[ _-]*number|cc[ _-]*(?:number|csc))(?=$|[^a-z0-9])",
    r"|^(?:key|cookie|session|pin)(?:[ _-]*(?:id|value))?$|パスワード|暗証番号|認証(?:コード|情報|トークン|キー)|ワンタイム(?:パスワード|コード)|秘密鍵|秘密キー|シークレット|アクセストークン|APIキー",
);

fn tokens(label: &str) -> String {
    let normalized: Vec<char> = label.nfkc().collect();
    let mut output = String::with_capacity(label.len());
    for (index, &now) in normalized.iter().enumerate() {
        if let Some(&previous) = index.checked_sub(1).and_then(|index| normalized.get(index)) {
            let acronym_end = previous.is_ascii_uppercase()
                && now.is_ascii_uppercase()
                && normalized
                    .get(index + 1)
                    .is_some_and(char::is_ascii_lowercase);
            if acronym_end
                || ((previous.is_ascii_lowercase() || previous.is_ascii_digit())
                    && now.is_ascii_uppercase())
                || (previous.is_ascii_alphabetic() && now.is_ascii_digit())
                || (previous.is_ascii_digit() && now.is_ascii_alphabetic())
            {
                output.push(' ');
            }
        }
        output.push(now);
    }
    output
}

pub fn consequential(label: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern =
        PATTERN.get_or_init(|| Regex::new(CONSEQUENTIAL).expect("consequential label pattern"));
    let mut clean = String::new();
    let mut previous_separator = false;
    for ch in tokens(label).chars() {
        let separator = matches!(ch, '_' | '-');
        if !separator {
            clean.push(ch);
        } else if !previous_separator {
            clean.push(' ');
        }
        previous_separator = separator;
    }
    pattern.is_match(&clean).unwrap_or(true)
}

pub fn sensitive(label: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(SECRET).expect("secret label pattern"))
        .is_match(&tokens(label))
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consequential_actions_include_unsaved_changes_and_localized_labels() {
        for label in [
            "btnDelete",
            "delete_all",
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
            "Ｐａｙ",
        ] {
            assert!(consequential(label), "{label}");
        }
        for label in [
            "Save",
            "Find",
            "Save dialog",
            "Closeable",
            "Remove Filters",
            "remove_filters",
            "Remove-Filter",
        ] {
            assert!(!consequential(label), "{label}");
        }
    }

    #[test]
    fn secret_labels_handle_ids_and_localized_labels() {
        for label in [
            "apiKey",
            "sessionID",
            "OAuth token",
            "ＣＶＶ",
            "認証キー",
            "認証コード",
            "otp2",
        ] {
            assert!(sensitive(label), "{label}");
        }
        for label in [
            "Authorized",
            "Input value",
            "Button1",
            "Authenticity",
            "monkey",
        ] {
            assert!(!sensitive(label), "{label}");
        }
    }
}
