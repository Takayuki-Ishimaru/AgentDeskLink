//! Secret-looking labels. Port of `isSensitiveLabel` in `src/privacy.ts`: the same vocabulary and
//! the same normalization (NFKC, then camelCase, acronym and letter/digit boundaries).

use regress::Regex;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

/// Same source as `SECRET_LABEL_PATTERN` in `src/privacy.ts`; keep the two in step.
pub const SECRET_LABEL_PATTERN: &str = "(?:^|[^a-z0-9])(?:password|passwd|pwd|passcode|secret|token|api[ _-]*key|access[ _-]*(?:key|token)|refresh[ _-]*token|private[ _-]*key|credentials?|authorization|auth|bearer|otp|cvv|cvc|session[ _-]*(?:id|token|key|cookie)|ssn|one[ _-]*time(?:[ _-]*(?:password|code))?|credit[ _-]*card|card[ _-]*number|cc[ _-]*(?:number|csc))(?=$|[^a-z0-9])|^(?:key|cookie|session|pin)(?:[ _-]*(?:id|value))?$|パスワード|暗証番号|認証(?:コード|情報|トークン|キー)|ワンタイム(?:パスワード|コード)|秘密鍵|秘密キー|シークレット|アクセストークン|APIキー";

fn regex(source: &str) -> Regex {
    Regex::with_flags(source, "u").expect("static privacy expression")
}

static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::with_flags(SECRET_LABEL_PATTERN, "iu").expect("static privacy expression")
});
static ACRONYM: LazyLock<Regex> = LazyLock::new(|| regex(r"([A-Z])([A-Z][a-z])"));
static CAMEL_CASE: LazyLock<Regex> = LazyLock::new(|| regex(r"([a-z0-9])([A-Z])"));
static AFTER_LETTER: LazyLock<Regex> = LazyLock::new(|| regex(r"([A-Za-z])([0-9])"));
static AFTER_DIGIT: LazyLock<Regex> = LazyLock::new(|| regex(r"([0-9])([A-Za-z])"));

/// True when one label reads as a credential or secret.
pub fn is_sensitive_text(label: &str) -> bool {
    let compatibility: String = label.nfkc().collect();
    let split = [&*ACRONYM, &*CAMEL_CASE, &*AFTER_LETTER, &*AFTER_DIGIT]
        .into_iter()
        .fold(compatibility, |text, rule| rule.replace_all(&text, "$1 $2"));
    SECRET.find(&split).is_some()
}

/// True when any of the labels reads as a credential or secret.
pub fn is_sensitive_label<'a>(labels: impl IntoIterator<Item = &'a str>) -> bool {
    labels.into_iter().any(is_sensitive_text)
}
