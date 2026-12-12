//! Text redaction, ported from the Node implementation (`src/privacy.ts` TEXT_REDACTION_RULES and
//! PERSONAL_DATA_REDACTION_RULES, `redactText`, and the reason bookkeeping of `redactElement`).
//!
//! Credentials are always masked. Personal data (names, addresses, phones, postal codes, e-mail
//! addresses, member identifiers) is masked unless the caller passes `allow_personal = true`; the
//! default entry points (`redact`, `contains_private_text`) always mask it.
//!
//! The Node rules use look-around, which the `regex` crate lacks. Each such rule is split into a
//! core pattern plus a guard that inspects the text around the match; a rejected candidate resumes
//! at the next character, exactly like a regex engine retrying at the following index.
mod link;
pub use link::{mask_opaque_path, redact_link};
use regex::{Captures, Regex};
use std::sync::LazyLock;

type Guard = fn(&str, &Captures<'_>) -> bool;

struct Rule {
    pattern: Regex,
    replacement: &'static str,
    guard: Option<Guard>,
}

impl Rule {
    fn new(pattern: &str, replacement: &'static str) -> Self {
        Self::build(&format!("(?i){pattern}"), replacement, None)
    }

    fn guarded(pattern: &str, replacement: &'static str, guard: Guard) -> Self {
        Self::build(&format!("(?i){pattern}"), replacement, Some(guard))
    }

    /// Case-sensitive: for ASCII-only shapes where Unicode case folding must not widen a class.
    fn exact(pattern: &str, replacement: &'static str, guard: Guard) -> Self {
        Self::build(pattern, replacement, Some(guard))
    }

    fn build(pattern: &str, replacement: &'static str, guard: Option<Guard>) -> Self {
        Self {
            pattern: Regex::new(pattern).expect("static redaction rule"),
            replacement,
            guard,
        }
    }

    /// The next accepted match at or after `from`, as captures.
    fn find<'t>(&self, text: &'t str, from: usize) -> Option<Captures<'t>> {
        let mut at = from;
        while at <= text.len() {
            let caps = self.pattern.captures_at(text, at)?;
            let found = caps.get(0).expect("whole match");
            if self.guard.is_none_or(|guard| guard(text, &caps)) {
                return Some(caps);
            }
            at = found.start() + text[found.start()..].chars().next().map_or(1, char::len_utf8);
        }
        None
    }

    fn is_match(&self, text: &str) -> bool {
        self.find(text, 0).is_some()
    }

    fn replace_all(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let (mut last, mut at) = (0, 0);
        while let Some(caps) = self.find(text, at) {
            let found = caps.get(0).expect("whole match");
            out.push_str(&text[last..found.start()]);
            caps.expand(self.replacement, &mut out);
            last = found.end();
            at = if found.is_empty() {
                found.end() + text[found.end()..].chars().next().map_or(1, char::len_utf8)
            } else {
                found.end()
            };
        }
        out.push_str(&text[last..]);
        out
    }
}

fn before(text: &str, index: usize) -> Option<char> {
    text[..index].chars().next_back()
}

fn after(text: &str, index: usize) -> Option<char> {
    text[index..].chars().next()
}

fn is_decimal(c: char) -> bool {
    c.is_ascii_digit() || ('０'..='９').contains(&c)
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '+')
}

const DASH: &str = "-－‐‑‒–—―−ー";

// ---- credentials -------------------------------------------------------------------------------

static TEXT_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    vec![
        // Schemes first, so the generic assignment cannot replace the scheme alone. The value
        // stops only at whitespace or a delimiter: stricter than the Node rule (4+ token chars).
        Rule::new(
            r"(?-u:\b)((?:proxy-)?authorization\s*[:=]\s*(?:bearer|basic|digest|token)\s+)[^\s,;&]+",
            "$1[redacted]",
        ),
        Rule::new(r"(?-u:\b)(bearer|basic|digest)\s+([a-z0-9._~+/=-]{4,})", "$1 [redacted]"),
        Rule::new(
            r#"([?&](?:[a-z0-9]+[_.-])*(?:(?:access|refresh|api|private|client|session)[_-]?)?(?:token|key|secret|password|passwd|pwd|signature|sig|code|auth|session|cookie))=[^&\s"'<>]*"#,
            "$1=[redacted]",
        ),
        Rule::new(
            r"(?-u:\b)((?:[a-z0-9]+[_.-])*(?:(?:access|refresh|api|private|client|session)[_.-]?)?(?:password|passwd|pwd|passcode|secret|token|key|credentials?|authorization|auth|bearer|session|cookie|otp|cvv|pin)(?:[_.-]?(?:id|value))?)(\s*[=:]\s*)([^\s,;&]{2,})",
            "$1$2[redacted]",
        ),
        Rule::new(r"(?:パスワード|暗証番号|認証コード|秘密鍵|アクセストークン)(\s*[:：=]\s*)[^\s,;&]+", "[redacted]"),
        Rule::new(r"(?-u:\b)(?:sk|pk|rk|ak|ghp|gho|ghu|ghs|xox[baps])[-_][a-z0-9_-]{12,}(?-u:\b)", "[redacted]"),
        // A JWT has a recognizable structure; length alone also matches URLs and prose.
        Rule::new(r"(?-u:\b)eyJ[a-z0-9_-]+\.eyJ[a-z0-9_-]+\.[a-z0-9_-]+(?-u:\b)", "[redacted]"),
        // AWS access key ids have fixed prefixes.
        Rule::new(
            r"(?-u:\b)(?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA|AGPA|AIDA|AIPA|ANPA|ANVA|AROA|APKA|ASCA)[A-Z0-9]{16}(?-u:\b)",
            "[redacted]",
        ),
        // AWS secret access key next to its label: exactly 40 base64 characters.
        Rule::guarded(
            r"(?-u:\b)((?:aws[_ -]?)?secret[_ -]?(?:access[_ -]?)?key(?-u:\b)[^a-z0-9/+\[]{1,4})[a-z0-9/+]{40}",
            "$1[redacted]",
            |text, caps| {
                !after(text, caps.get(0).expect("match").end()).is_some_and(|c| is_key_char(c) || c == '=')
            },
        ),
        // A bare 40-character secret key (a table cell holds it without its label). A digit plus
        // a non-hex letter keeps 40-hex hashes and plain long words readable.
        Rule::exact(r"[A-Za-z0-9/+]{40}", "[redacted]", |text, caps| {
            let found = caps.get(0).expect("match");
            let token = found.as_str();
            !before(text, found.start()).is_some_and(|c| is_key_char(c) || c == '=')
                && !after(text, found.end()).is_some_and(|c| is_key_char(c) || c == '=')
                && token.bytes().any(|b| b.is_ascii_digit())
                && token.bytes().any(|b| matches!(b.to_ascii_lowercase(), b'g'..=b'z'))
        }),
    ]
});

// ---- personal data -----------------------------------------------------------------------------

const PRODUCT_LABELS: [&str; 6] = ["製品番号", "製品コード", "商品番号", "商品コード", "型番", "品番"];

/// `(?<!PRODUCT_CODE_PREFIX)`: the text before `index` ends with a product label, a delimiter and
/// optional blanks.
fn after_product_label(text: &str, index: usize) -> bool {
    let head = text[..index].trim_end_matches([' ', '\t']);
    let Some(rest) = head.strip_suffix([':', '：', '=', '|']) else {
        return false;
    };
    let rest = rest.trim_end_matches([' ', '\t']);
    if PRODUCT_LABELS.iter().any(|label| rest.ends_with(label)) {
        return true;
    }
    rest.len() >= 3
        && rest.is_char_boundary(rest.len() - 3)
        && rest[rest.len() - 3..].eq_ignore_ascii_case("sku")
        && !rest[..rest.len() - 3].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn phone_pattern() -> String {
    let separator = format!(r"(?:[ \t]{{0,4}}[{DASH}][ \t]{{0,4}}|[ \t]{{1,4}})");
    format!(
        r"(?:[+＋][0-9０-９]{{1,3}}{separator}?)?(?:[（(][0-9０-９]{{2,4}}[）)]|[0-9０-９]{{2,4}}){separator}[0-9０-９]{{2,4}}{separator}[0-9０-９]{{3,4}}"
    )
}

static POSTAL_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(?:[ \t]{{0,4}}[{DASH}][ \t]{{0,4}}|[ \t]{{1,4}})[0-9０-９]")).expect("static rule")
});
static NAME_INSTRUCTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ \t]*(?:必須|任意|未入力|入力|漢字で|ひらがなで|カタカナで|全角で|半角で|記入|選択|例[:：])")
        .expect("static rule")
});
static ADDRESS_INSTRUCTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*(?:必須|任意|未入力|入力|記入|選択|例[:：])").expect("static rule"));

/// Stable explanations, in rule order; never include the original value.
const PERSONAL_REASONS: [&str; 12] = [
    "personal_name",
    "personal_address",
    "personal_name",
    "personal_address",
    "postal_code",
    "phone",
    "phone",
    "phone",
    "postal_code",
    "personal_address",
    "email",
    "personal_identifier",
];

static PERSONAL_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let phone = phone_pattern();
    let label = r"(?:電話(?:番号)?|携帯(?:電話)?(?:番号)?|(?-u:\b)TEL\.?|(?-u:\b)phone(?:[ _-]?number)?)[ \t]*[:：=|][ \t]*";
    vec![
        // Keep the label and delimiter; instructions that follow a label stay readable.
        Rule::guarded(
            r"((?:氏名|お名前|姓名)[ \t]*[:：=|][ \t]*)[^\n\r,，;；<>|。]{1,80}",
            "$1[redacted]",
            |text, caps| !NAME_INSTRUCTION.is_match(&text[caps.get(1).expect("label").end()..]),
        ),
        Rule::guarded(
            r"((?:住所|所在地)[ \t]*[:：=|][ \t]*)[^\n\r,，;；<>|。]{1,160}",
            "$1[redacted]",
            |text, caps| !ADDRESS_INSTRUCTION.is_match(&text[caps.get(1).expect("label").end()..]),
        ),
        // English personal labels: stricter than the old Node rules, kept from the earlier Rust
        // runtime (the user chose to keep Rust's stricter privacy behaviour).
        Rule::new(r"((?-u:\b)full[ _-]?name[ \t]*[:：=|][ \t]*)[^\n\r,，;；<>|。]{1,160}", "$1[redacted]"),
        Rule::new(r"((?-u:\b)address[ \t]*[:：=|][ \t]*)[^\n\r,，;；<>|。]{1,160}", "$1[redacted]"),
        Rule::new(r"((?-u:\b)postal[ _-]?code[ \t]*[:：=|][ \t]*)[^\n\r,，;；<>|。]{1,160}", "$1[redacted]"),
        Rule::new(r"((?-u:\b)phone[ \t]*[:：=|][ \t]*)[^\n\r,，;；<>|。]{1,160}", "$1[redacted]"),
        // A phone label gives context to an unseparated number.
        Rule::guarded(&format!(r"({label})(?:{phone}|[+＋]?[0-9０-９]{{10,15}})"), "$1[redacted]", |text, caps| {
            !after(text, caps.get(0).expect("match").end()).is_some_and(is_decimal)
        }),
        Rule::guarded(&phone, "[redacted]", |text, caps| {
            let found = caps.get(0).expect("match");
            !after_product_label(text, found.start())
                && !before(text, found.start())
                    .is_some_and(|c| c.is_ascii_alphanumeric() || is_decimal(c) || matches!(c, '+' | '＋' | '(' | '（'))
                && !after(text, found.end()).is_some_and(is_decimal)
        }),
        // A standalone postal code, not the first two groups of a longer phone number.
        Rule::guarded(r"〒?[0-9０-９]{3}[-－][0-9０-９]{4}", "[redacted]", |text, caps| {
            let found = caps.get(0).expect("match");
            !after_product_label(text, found.start())
                && !before(text, found.start()).is_some_and(is_decimal)
                && !after(text, found.end()).is_some_and(is_decimal)
                && !POSTAL_TAIL.is_match(&text[found.end()..])
        }),
        // A prefecture alone in prose stays readable: require a numbered street or block.
        Rule::new(
            r"(?:東京都|北海道|(?:京都|大阪)府|[一-龯]{2,3}県)[^\s,，;；<>|0-9０-９]{1,30}?(?:市|区|町|村|郡)[^\s,，;；<>|0-9０-９]{0,30}[0-9０-９]+(?:丁目|番地?|号|[-－])[0-9０-９一-龯ァ-ヶーA-Za-z－-]{0,40}",
            "[redacted]",
        ),
        Rule::new(r"[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}", "[redacted]"),
        Rule::new(r"(?-u:\b)(?:employee|emp|staff|user|member)[ _-]?(?:id|no|number)\s*[:=]\s*[^\s,;&]+", "[redacted]"),
    ]
});

// ---- public API --------------------------------------------------------------------------------

/// Masks credentials and personal data (the default policy).
#[cfg(test)]
pub fn redact(text: &str) -> String {
    redact_text(text, false)
}

/// Masks credentials always, and personal data unless `allow_personal` (the trusted opt-in,
/// `allowPersonalData`). Credentials are never revealed by the opt-in.
pub fn redact_text(text: &str, allow_personal: bool) -> String {
    let mut text = text.to_owned();
    for rule in TEXT_RULES.iter() {
        text = rule.replace_all(&text);
    }
    if !allow_personal {
        for rule in PERSONAL_RULES.iter() {
            text = rule.replace_all(&text);
        }
    }
    text
}

/// True when the default policy would mask part of `text` (a value that must not be typed).
pub(crate) fn contains_private_text(text: &str) -> bool {
    contains_private_text_with(text, false)
}

pub(crate) fn contains_private_text_with(text: &str, allow_personal: bool) -> bool {
    TEXT_RULES.iter().any(|rule| rule.is_match(text))
        || (!allow_personal && PERSONAL_RULES.iter().any(|rule| rule.is_match(text)))
}

/// Why values would be masked: `credential` and the personal reasons, never the value itself.
/// Personal rules are diagnosed on the text each earlier rule leaves, so a phone number reports
/// `phone` and not also `postal_code`. Reasons keep first-seen order and are unique.
pub fn redaction_reasons(values: &[&str], allow_personal: bool) -> Vec<&'static str> {
    let mut reasons: Vec<&'static str> = Vec::new();
    let mut add = |reason: &'static str| {
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    };
    for value in values {
        if TEXT_RULES.iter().any(|rule| rule.is_match(value)) {
            add("credential");
        }
        if !allow_personal {
            let mut rest = (*value).to_owned();
            for (rule, reason) in PERSONAL_RULES.iter().zip(PERSONAL_REASONS) {
                if rule.is_match(&rest) {
                    add(reason);
                    rest = rule.replace_all(&rest);
                }
            }
        }
    }
    reasons
}

static PERSONAL_FIELD_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)氏名|お名前|姓名|住所|郵便番号|(?:^|[^a-z])(?:full[ _-]?name|given[ _-]?name|family[ _-]?name|postal[ _-]?code|zip[ _-]?code|street[ _-]?address|address[ _-]?line[ _-]?[12])(?:$|[^a-z])|^(?:姓|名)$",
    )
    .expect("static label pattern")
});

/// A control whose own label names a person's data (Node `PERSONAL_LABEL_PATTERN` on the
/// width-folded label): its value and choices are personal even when no rule matches the text.
pub(crate) fn is_personal_field_label(label: &str) -> bool {
    let folded: String = label
        .chars()
        .map(|ch| match ch {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
            '\u{3000}' => ' ',
            _ => ch,
        })
        .collect();
    PERSONAL_FIELD_LABEL.is_match(&folded)
}

pub fn clip(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod tests;
