mod json;
#[cfg(windows)]
mod app;
#[cfg(windows)]
mod input_host;
#[cfg(windows)]
mod interactive_json;
#[cfg(windows)]
mod protocol;
#[cfg(all(windows, test))]
mod platform_tests;
#[cfg(all(windows, test))]
mod protocol_tests;
#[cfg(windows)]
mod uia_backend;
#[cfg(windows)]
mod uia_interactive;
#[cfg(windows)]
mod value_text;
#[cfg(windows)]
mod window_capture;

#[cfg(windows)]
pub use app::run_helper;

#[cfg(windows)]
mod application_lifecycle;
mod capture;
mod input_ownership;
#[cfg(windows)]
mod native_input_monitor;
#[cfg(windows)]
mod input_dispatch;
mod interactive;
#[cfg(any(windows, test))]
mod lifecycle_desktop;
#[cfg(any(windows, test))]
mod native_identity;
mod request_contract;
#[cfg(windows)]
mod retained_targets;
mod snapshot_policy;
#[cfg(windows)]
mod uia_connection;
#[cfg(windows)]
mod uia_focus;
#[cfg(windows)]
mod uia_patterns;
#[cfg(windows)]
mod uia_read;
#[cfg(windows)]
mod uia_tree;
#[cfg(any(windows, test))]
mod transport;
#[cfg(any(windows, test))]
mod window_monitor;
#[cfg(windows)]
mod window_observation;
#[cfg(windows)]
mod windows_com;

const SENSITIVE_LABELS: &[&str] = &[
    "パスワード",
    "暗証番号",
    "認証コード",
    "認証情報",
    "認証トークン",
    "認証キー",
    "ワンタイム",
    "秘密鍵",
    "秘密キー",
    "シークレット",
    "アクセストークン",
    "apiキー",
];
const CONSEQUENTIAL_LABELS: &[&str] = &[
    "削除",
    "購入",
    "注文",
    "支払",
    "決済",
    "送信",
    "登録",
    "取消",
    "取り消",
    "キャンセル",
    "振込",
    "送金",
    "転送",
    "申込",
    "申し込",
    "解約",
    "確定",
    "ログイン",
    "閉じる",
    "終了",
    "破棄",
    "保存しない",
];
const BLOCKED_WORDS: &[&[u8]] = &[
    b"delete",
    b"remove",
    b"destroy",
    b"submit",
    b"send",
    b"pay",
    b"purchase",
    b"buy",
    b"order",
    b"install",
    b"uninstall",
    b"run",
    b"execute",
    b"admin",
    b"elevate",
    b"elevation",
    b"shutdown",
    b"restart",
    b"reboot",
    b"format",
    b"wipe",
    b"close",
    b"exit",
    b"quit",
    b"file",
    b"browse",
    b"security",
    b"secure",
    b"uac",
    b"permission",
    b"grant",
    b"allow",
    b"trust",
    b"yes",
    b"no",
    b"ok",
    b"save",
    b"overwrite",
    b"replace",
    b"continue",
    b"protect",
    b"unlock",
    b"sign",
    b"payment",
    b"wallet",
    b"cryptographic",
];
const SENSITIVE_WORDS: &[&[u8]] = &[
    b"password",
    b"passwd",
    b"pwd",
    b"pin",
    b"otp",
    b"secret",
    b"token",
    b"credential",
    b"credentials",
    b"ssn",
    b"cvv",
    b"cardnumber",
    b"creditcard",
    b"apikey",
    b"privatekey",
    b"authcode",
    b"passcode",
    b"key",
    b"auth",
    b"authorization",
    b"bearer",
    b"session",
    b"cookie",
    b"cvc",
    b"accesskey",
    b"accesstoken",
    b"refreshtoken",
];
const SENSITIVE_PAIRS: &[&[u8]] = &[
    b"apikey",
    b"accesskey",
    b"accesstoken",
    b"refreshtoken",
    b"privatekey",
    b"authcode",
    b"cardnumber",
    b"creditcard",
    b"onetime",
    b"ccnumber",
    b"cccsc",
];
const CONSEQUENTIAL_WORDS: &[&[u8]] = &[
    b"delete",
    b"upload",
    b"send",
    b"submit",
    b"purchase",
    b"checkout",
    b"pay",
    b"payment",
    b"login",
    b"register",
    b"withdraw",
    b"transfer",
    b"confirm",
    b"cancel",
    b"order",
    b"close",
    b"quit",
    b"exit",
    b"discard",
];

fn contains_bytes(text: &[u8], needle: &[u8]) -> bool {
    text.windows(needle.len()).any(|window| window == needle)
}

// Process raw bytes to keep the established contract for embedded NUL and non-UTF-8 input.
fn normalize_width(mut text: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(text.len());
    while let Some((&first, tail)) = text.split_first() {
        if let [0xef, second, third, rest @ ..] = text {
            let code = (u16::from(*second & 0x3f) << 6) | u16::from(*third & 0x3f) | 0xf000;
            if (*second & 0xc0) == 0x80
                && (*third & 0xc0) == 0x80
                && (0xff01..=0xff5e).contains(&code)
            {
                normalized.push((code - 0xfee0) as u8);
                text = rest;
                continue;
            }
        }
        normalized.push(first);
        text = tail;
    }
    normalized
}

fn split_camel(text: &[u8]) -> Vec<u8> {
    let mut split = Vec::with_capacity(text.len());
    let mut previous: u8 = 0;
    for (index, &current) in text.iter().enumerate() {
        let next_is_lowercase = text.get(index + 1).is_some_and(u8::is_ascii_lowercase);
        let letter_digit_boundary = (previous.is_ascii_alphabetic() && current.is_ascii_digit())
            || (previous.is_ascii_digit() && current.is_ascii_alphabetic());
        let word_boundary = current.is_ascii_uppercase()
            && (previous.is_ascii_lowercase()
                || (previous.is_ascii_uppercase() && next_is_lowercase));
        if letter_digit_boundary || word_boundary {
            split.push(b' ');
        }
        split.push(current.to_ascii_lowercase());
        previous = current;
    }
    split
}

fn tokens(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|byte| !byte.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
}

pub(crate) fn is_sensitive_text(text: &[u8]) -> bool {
    let normalized = normalize_width(text);
    if normalized.contains(&b'@') {
        return true;
    }
    let lower = normalized.to_ascii_lowercase();
    if SENSITIVE_LABELS
        .iter()
        .any(|label| contains_bytes(&lower, label.as_bytes()))
    {
        return true;
    }
    let split = split_camel(&normalized);
    let mut previous: &[u8] = &[];
    for token in tokens(&split) {
        if SENSITIVE_WORDS.contains(&token)
            || (!previous.is_empty()
                && SENSITIVE_PAIRS
                    .iter()
                    .any(|word| word.strip_prefix(previous) == Some(token)))
        {
            return true;
        }
        previous = token;
    }
    false
}

pub(crate) fn is_consequential_text(text: &[u8]) -> bool {
    let normalized = normalize_width(text);
    if CONSEQUENTIAL_LABELS
        .iter()
        .any(|label| contains_bytes(&normalized, label.as_bytes()))
    {
        return true;
    }
    let split = split_camel(&normalized);
    let words: Vec<_> = tokens(&split).collect();
    for (index, token) in words.iter().enumerate() {
        if CONSEQUENTIAL_WORDS.contains(token) {
            return true;
        }
        match &words[index..] {
            [b"remove", b"filter" | b"filters", ..] => {}
            [b"remove", ..]
            | [b"log", b"in", ..]
            | [b"sign", b"in" | b"up", ..]
            | [b"do", b"not", b"save", ..]
            | [b"dont", b"save", ..]
            | [b"don", b"t", b"save", ..] => return true,
            _ => {}
        }
    }
    false
}

pub(crate) fn is_blocked_control(text: &[u8]) -> bool {
    // The trusted-control blocklist also matches substrings across separators.
    let compact: Vec<_> = text
        .iter()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .map(u8::to_ascii_lowercase)
        .collect();
    BLOCKED_WORDS
        .iter()
        .any(|word| contains_bytes(&compact, word))
}

// A zero-length slice does not require a readable data pointer.
pub(crate) unsafe fn ffi_slice<'a, T>(data: *const T, length: usize) -> &'a [T] {
    if length == 0 {
        return &[];
    }
    // SAFETY: The caller borrows exactly this many contiguous elements for this call.
    unsafe { std::slice::from_raw_parts(data, length) }
}
