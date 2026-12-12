use percent_encoding::percent_decode_str;
use regress::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;
use url::Url;

const BUY: &str = r"buy(?=$|\s+(?:now|it|again|this|these|all|tickets?)\b)";
const ORDER: &str = r"\b(?:place|complete|submit|finish|finali[sz]e|confirm)\s+(?:(?:your|my|the|an?|this)\s+)?order\b|\border\s+now\b|^order$|\bre-?order\b|\b(?:make|submit|confirm|complete)\s+(?:a\s+|the\s+)?payment\b";
const EN_BEFORE_BUY: &str =
    r"\b(?:delete|remove(?!\s+(?:filters?|sorting|selection)\b)|upload|send|purchase|";
const EN_AFTER_BUY: &str = r"|checkout|pay|subscribe|unsubscribe|opt\s*out|register|sign\s*up|login|log\s*in|sign\s*in|logout|log\s*out|sign\s*out|withdraw|transfer|archive|unarchive|publish|unpublish|approve|revoke|deactivate|reset(?!\s+(?:filters?|search|selection|sort|form|view|zoom|layout)\b)|clear(?!\s+(?:all\s+)?(?:filters?|search|selection|sort|form|fields?|input)\b)|cancel)\b|";
const JA: &str = r"削除|購入|買う|決済(?!方法|情報|履歴)|支払(?!方法|い方法|情報|履歴|明細)|送信|振込|送金|転送|申込|申し込|解約|退会|配信停止|(?:登録|配信|購読|契約|会員)を?解除|(?<!に)登録(?!済|情報|内容|日|番号)|注文(?!履歴|詳細|一覧|番号|状況|情報|日|メモ|方法|内容)|ログイン|ログアウト|アーカイブ|公開(?!設定|範囲)|承認|購読(?!解除)|アップロード|(?<!(?:フィルター|フィルタ|検索|選択|条件|入力|表示)を)(?:リセット|クリア)|キャンセル|取消|取り消";
const MONEY_JA: &str = r"購入|買う|決済(?!方法|情報|履歴)|支払(?!方法|い方法|情報|履歴|明細)|振込|送金|申込|申し込|契約(?!内容|情報|書)|入金|出金|寄付|課金|チャージ|請求|注文(?!履歴|詳細|一覧|番号|状況|情報|日|メモ|方法|内容)";
const LINK_VERB_START: &str = r"^(?:log\s*out|sign\s*out|logout|signout|unsubscribe|opt\s*out|delete|remove|revoke|deactivate|archive|unlink|disconnect)(?![a-z])(?!\s+(?:polic(?:y|ies)|terms|guide|help|faq|info(?:rmation)?|instructions|docs?|documentation|filters?|sorting|selection)\b)|^(?:ログアウト|配信停止|退会|解約|削除)";

const DISMISS: &[&str] = &["cancel", "キャンセル", "取消", "取消し", "取り消し"];
const AFFIRMATIVE: &[&str] = &[
    "ok",
    "yes",
    "confirm",
    "continue",
    "proceed",
    "確定",
    "確認",
    "はい",
    "続行",
    "続ける",
    "実行",
];
const URL_ACTION_WORDS: &[&str] = &[
    "logout",
    "log-out",
    "signout",
    "sign-out",
    "unsubscribe",
    "opt-out",
    "optout",
    "delete",
    "destroy",
    "remove",
    "revoke",
    "cancel",
    "accept",
    "decline",
    "reject",
    "approve",
    "confirm",
    "verify",
    "activate",
    "deactivate",
    "disable",
    "archive",
    "unarchive",
    "restore",
    "reset",
    "clear",
    "disconnect",
    "unlink",
    "withdraw",
    "transfer",
    "purchase",
    "buy",
    "checkout",
    "send",
    "submit",
    "publish",
    "unpublish",
    "merge",
];
const TEXT_ENTRY_TYPES: &[&str] = &[
    "",
    "text",
    "search",
    "email",
    "url",
    "tel",
    "password",
    "number",
    "date",
    "datetime-local",
    "month",
    "week",
    "time",
];
const MONEY_URL_WORDS: &[&str] = &[
    "purchase",
    "purchases",
    "buy",
    "checkout",
    "pay",
    "payment",
    "payments",
    "order",
    "orders",
    "subscribe",
    "subscription",
    "subscriptions",
    "transfer",
    "transfers",
    "withdraw",
    "withdrawal",
    "withdrawals",
    "deposit",
    "deposits",
    "donate",
    "donation",
    "donations",
    "billing",
    "invoice",
    "invoices",
    "charge",
    "charges",
    "refund",
    "refunds",
];
const URL_ACTION_KEYS: &[&str] = &[
    "action", "act", "cmd", "op", "do", "_method", "method", "task",
];

fn regex(source: &str, flags: &str) -> Regex {
    Regex::with_flags(source, flags).expect("static action classifier expression")
}

static ENGLISH: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!("{EN_BEFORE_BUY}{BUY}{EN_AFTER_BUY}{ORDER}"), "iu"));
static JAPANESE: LazyLock<Regex> = LazyLock::new(|| regex(JA, "iu"));
static MONEY_ENGLISH: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        &format!(
            r"\b(?:purchase|{BUY}|checkout|check\s*out|pay|payment|payments|subscribe|transfer|withdraw|deposit|donate|donation|billing|invoice)\b|{ORDER}"
        ),
        "iu",
    )
});
static MONEY_JAPANESE: LazyLock<Regex> = LazyLock::new(|| regex(MONEY_JA, "iu"));
static SUBMIT: LazyLock<Regex> = LazyLock::new(|| regex(r"\bsubmit\b", "iu"));
static LINK_VERB: LazyLock<Regex> = LazyLock::new(|| regex(LINK_VERB_START, "iu"));
static CONTAINABLE: LazyLock<Regex> = LazyLock::new(|| regex(r"\b(?:delete|remove)\b|削除", "iu"));
static ACRONYM: LazyLock<Regex> = LazyLock::new(|| regex(r"([A-Z])([A-Z][a-z])", "u"));
static CAMEL_CASE: LazyLock<Regex> = LazyLock::new(|| regex(r"([a-z0-9])([A-Z])", "u"));
static AFTER_LETTER: LazyLock<Regex> = LazyLock::new(|| regex(r"([A-Za-z])([0-9])", "u"));
static AFTER_DIGIT: LazyLock<Regex> = LazyLock::new(|| regex(r"([0-9])([A-Za-z])", "u"));
static SPACE: LazyLock<Regex> = LazyLock::new(|| regex(r"\s+", "u"));
static LEADING_PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| regex(r"^[^\p{L}\p{N}]+", "u"));
static TRAILING_PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| regex(r"[^\p{L}\p{N}]+$", "u"));
static JAPANESE_ENDING: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?:しますか|します|する)$", "u"));

#[derive(Deserialize)]
pub struct LabelLists {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionFacts {
    pub tag: String,
    #[serde(rename = "type")]
    pub input_type: String,
    pub name: String,
    pub submitter_name: String,
    pub search_form: bool,
    pub link: Option<LinkFacts>,
    pub dialog: Option<DialogFacts>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkFacts {
    pub protocol: String,
    pub same_origin: bool,
    pub download: bool,
    pub segments: Vec<String>,
    pub action_values: Vec<String>,
}

#[derive(Deserialize)]
pub struct DialogFacts {
    pub name: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Click,
    Select,
    Check,
    ActivatePress,
    Other,
}

impl ActionKind {
    pub fn from_action(action: &str, value: Option<&str>) -> Self {
        match (action, value) {
            ("click", _) => Self::Click,
            ("select", _) => Self::Select,
            ("check", _) => Self::Check,
            ("press", Some("Enter" | "Space")) => Self::ActivatePress,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    DenyList,
    AllowList,
    Label,
    LinkVerb,
    LinkUrl,
    Download,
    Dialog,
    Dismiss,
}

#[derive(Deserialize, Serialize)]
pub struct Verdict {
    pub consequential: bool,
    pub reason: Option<Reason>,
}

impl Verdict {
    fn critical(reason: Reason) -> Self {
        Self {
            consequential: true,
            reason: Some(reason),
        }
    }

    fn ordinary(reason: Option<Reason>) -> Self {
        Self {
            consequential: false,
            reason,
        }
    }
}

pub fn normalize_label(label: &str) -> String {
    let compatibility: String = label.nfkc().collect();
    let split = [&*ACRONYM, &*CAMEL_CASE, &*AFTER_LETTER, &*AFTER_DIGIT]
        .into_iter()
        .fold(compatibility, |label, rule| {
            rule.replace_all(&label, "$1 $2")
        });
    let whitespace = SPACE.replace_all(&split.to_lowercase(), " ");
    let leading = LEADING_PUNCTUATION.replace(&whitespace, "");
    let trailing = TRAILING_PUNCTUATION.replace(&leading, "");
    JAPANESE_ENDING.replace(&trailing, "")
}

pub fn label_matches_list(label: &str, list: &[String]) -> bool {
    let label = normalize_label(label);
    !label.is_empty()
        && list.iter().any(|entry| {
            let entry = normalize_label(entry);
            if entry.is_empty() {
                return false;
            }
            if !entry.is_ascii() {
                return label.contains(&entry);
            }
            std::iter::once(0)
                .chain(label.match_indices(' ').map(|(index, _)| index + 1))
                .any(|start| {
                    label[start..]
                        .strip_prefix(&entry)
                        .is_some_and(|tail| tail.is_empty() || tail.starts_with(' '))
                })
        })
}

fn words_only(allowed: &[&str], value: &str) -> bool {
    !value.is_empty() && value.split(' ').all(|word| allowed.contains(&word))
}

fn vocabulary(label: &str) -> bool {
    ENGLISH.find(label).is_some() || JAPANESE.find(label).is_some()
}

fn activated_labels(facts: &ActionFacts, action: ActionKind) -> impl Iterator<Item = &str> {
    let submits = action == ActionKind::ActivatePress
        && (matches!(facts.tag.as_str(), "textarea" | "select")
            || (facts.tag == "input"
                && TEXT_ENTRY_TYPES.contains(&facts.input_type.to_lowercase().as_str())));
    [
        if submits { "" } else { &facts.name },
        &facts.submitter_name,
    ]
    .into_iter()
    .filter(|value| !value.is_empty())
}

fn label_hit(label: &str, search_form: bool) -> bool {
    !words_only(DISMISS, label)
        && ((!search_form && SUBMIT.find(label).is_some()) || vocabulary(label))
}

pub fn classify(facts: &ActionFacts, action: ActionKind, lists: &LabelLists) -> Verdict {
    if action == ActionKind::Other {
        return Verdict::ordinary(None);
    }
    let labels = || activated_labels(facts, action);
    if labels().any(|label| label_matches_list(label, &lists.deny)) {
        return Verdict::critical(Reason::DenyList);
    }
    if facts.link.as_ref().is_some_and(|link| link.download) {
        return Verdict::critical(Reason::Download);
    }
    if !lists.allow.is_empty()
        && labels().next().is_some()
        && labels().all(|label| label_matches_list(label, &lists.allow))
    {
        return Verdict::ordinary(Some(Reason::AllowList));
    }
    if let Some(link) = facts
        .link
        .as_ref()
        .filter(|link| link.same_origin && matches!(link.protocol.as_str(), "http:" | "https:"))
    {
        if labels().any(|label| LINK_VERB.find(&normalize_label(label)).is_some()) {
            return Verdict::critical(Reason::LinkVerb);
        }
        if link
            .segments
            .iter()
            .chain(&link.action_values)
            .any(|part| URL_ACTION_WORDS.contains(&part.to_lowercase().as_str()))
        {
            return Verdict::critical(Reason::LinkUrl);
        }
        return Verdict::ordinary(None);
    }
    if labels().any(|label| label_hit(&normalize_label(label), facts.search_form)) {
        return Verdict::critical(Reason::Label);
    }
    if facts.dialog.as_ref().is_some_and(|dialog| {
        labels().any(|label| words_only(AFFIRMATIVE, &normalize_label(label)))
            && vocabulary(&normalize_label(&dialog.name))
    }) {
        return Verdict::critical(Reason::Dialog);
    }
    Verdict::ordinary(None)
}

fn only_containable_verbs(label: &str) -> bool {
    let remainder = CONTAINABLE.replace_all(label, " ");
    let remainder = SPACE.replace_all(&remainder, " ");
    let remainder = remainder.trim_matches(' ');
    remainder != label && !vocabulary(remainder) && SUBMIT.find(remainder).is_none()
}

pub fn is_containable(facts: &ActionFacts, action: ActionKind, verdict: &Verdict) -> bool {
    if !matches!(action, ActionKind::Click | ActionKind::ActivatePress) {
        return false;
    }
    match verdict.reason {
        Some(Reason::Dialog) => facts
            .dialog
            .as_ref()
            .is_some_and(|dialog| only_containable_verbs(&normalize_label(&dialog.name))),
        Some(Reason::Label) => {
            let mut hits = activated_labels(facts, action)
                .map(normalize_label)
                .filter(|label| label_hit(label, facts.search_form))
                .peekable();
            hits.peek().is_some() && hits.all(|label| only_containable_verbs(&label))
        }
        _ => false,
    }
}

pub fn is_money_like(label: &str) -> bool {
    let label = normalize_label(label);
    MONEY_ENGLISH.find(&label).is_some() || MONEY_JAPANESE.find(&label).is_some()
}

fn money_url_part(part: &str) -> bool {
    let mut percent_offsets = part.match_indices('%');
    let complete = percent_offsets.all(|(offset, _)| {
        part.as_bytes()
            .get(offset + 1..offset + 3)
            .is_some_and(|sequence| sequence.iter().all(u8::is_ascii_hexdigit))
    });
    let decoded = complete
        .then(|| percent_decode_str(part).decode_utf8().ok())
        .flatten();
    let part = decoded.as_deref().unwrap_or(part);
    let separated = CAMEL_CASE.replace_all(part, "$1 $2").to_lowercase();
    separated
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|word| MONEY_URL_WORDS.contains(&word))
}

pub fn is_money_like_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return true;
    };
    url.path().split('/').any(money_url_part)
        || url.query_pairs().any(|(key, value)| {
            URL_ACTION_KEYS
                .iter()
                .any(|allowed| key.eq_ignore_ascii_case(allowed))
                && money_url_part(&value)
        })
}
