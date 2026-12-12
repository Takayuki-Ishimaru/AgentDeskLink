//! Link destinations for observations, approvals and audit text, ported from the Node
//! `redactUrl` / `redactLink` (`src/policy.ts`): opaque path tokens (reset, invite and magic
//! links) are masked like secret query values, ordinary slugs, file names and hashes stay
//! readable, query values survive only for known public keys, and the fragment survives only
//! as a plain identifier. Credentials and personal data in the remaining text follow
//! `redact_text`.
use super::redact_text;
use percent_encoding::percent_decode_str;
use url::Url;

const MAX_TEXT: usize = 512;
const MAX_LINK: usize = 256;
const HIDDEN: &str = "[redacted]";
const PUBLIC_KEYS: [&str; 11] =
    ["q", "query", "search", "page", "limit", "offset", "sort", "order", "category", "filter", "lang"];

fn redact_string(text: &str, allow_personal: bool) -> String {
    // Redact before clipping: a credential crossing the clip boundary must not leak a prefix.
    redact_text(text, allow_personal).chars().take(MAX_TEXT).collect()
}

fn is_public_key(key: &str) -> bool {
    PUBLIC_KEYS.iter().any(|public| key.eq_ignore_ascii_case(public)) || key.eq_ignore_ascii_case("locale")
}

/// Known public navigation parameters stay readable; every other query value is withheld, and
/// the fragment never survives.
pub(super) fn redact_url(value: &str, allow_personal: bool) -> String {
    let Ok(mut url) = Url::parse(value) else {
        return redact_string(value, allow_personal);
    };
    url.set_fragment(None);
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, entry)| {
            let shown = if is_public_key(&key) { redact_text(&entry, allow_personal) } else { HIDDEN.to_owned() };
            (key.into_owned(), shown)
        })
        .collect();
    if !pairs.is_empty() {
        let query = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(&pairs).finish();
        url.set_query(Some(&query));
    }
    redact_string(url.as_str(), allow_personal)
}

/// 3+ parts split on `-` or `_`, each only letters or only digits: a readable name
/// (`annual_report_2025_final`), not a token with mixed parts.
fn words_and_numbers(raw: &str) -> bool {
    let parts: Vec<_> = raw.split(['-', '_']).collect();
    parts.len() >= 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && (part.bytes().all(|b| b.is_ascii_alphabetic()) || part.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn is_opaque_segment(raw: &str) -> bool {
    raw.chars().count() >= 24
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'~' | b'-'))
        && raw.bytes().any(|b| b.is_ascii_digit())
        && raw.bytes().any(|b| matches!(b, b'g'..=b'z' | b'G'..=b'Z'))
        && raw.bytes().filter(|&b| b == b'-').count() < 3
        && !words_and_numbers(raw)
}

/// Masks opaque path tokens (24+ characters of letters and digits that are neither a slug of
/// three or more hyphens, a readable name, nor a file name). Returns the path and whether
/// anything was masked.
pub fn mask_opaque_path(path: &str) -> (String, bool) {
    let mut masked = false;
    let segments: Vec<String> = path
        .split('/')
        .map(|segment| {
            let raw = percent_decode_str(segment)
                .decode_utf8()
                .map_or_else(|_| segment.to_owned(), |text| text.into_owned());
            if is_opaque_segment(&raw) {
                masked = true;
                HIDDEN.to_owned()
            } else {
                segment.to_owned()
            }
        })
        .collect();
    (segments.join("/"), masked)
}

/// Same-origin links as path and query, other origins as origin, path and query, other schemes
/// as the scheme alone. Bounded to 256 characters.
pub fn redact_link(value: &str, page_url: Option<&str>, allow_personal: bool) -> String {
    let Ok(mut url) = Url::parse(value) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https") {
        let scheme = format!("{}:", url.scheme());
        return if matches!(url.scheme(), "mailto" | "tel") {
            redact_string(&format!("{scheme}{}", url.path()), allow_personal).chars().take(MAX_LINK).collect()
        } else {
            scheme
        };
    }
    let page = page_url.and_then(|page| Url::parse(page).ok());
    let fragment = url
        .fragment()
        .filter(|f| {
            (1..=64).contains(&f.len())
                && f.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
        })
        .map(|f| redact_text(&format!("#{f}"), allow_personal))
        .unwrap_or_default();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let (path, _) = mask_opaque_path(url.path());
    url.set_path(&path);
    let origin = url.origin().ascii_serialization();
    let same_origin = page.as_ref().is_some_and(|page| page.origin().ascii_serialization() == origin);
    let mut out = redact_url(url.as_str(), allow_personal);
    if same_origin && out.starts_with(&origin) {
        out = out[origin.len()..].to_owned();
        if out.is_empty() {
            out.push('/');
        }
        // A same-document anchor keeps its fragment as the whole destination.
        if !fragment.is_empty()
            && page.as_ref().is_some_and(|page| page.path() == url.path() && page.query() == url.query())
        {
            return fragment;
        }
    }
    let out = (out + &fragment).replace("%5Bredacted%5D", HIDDEN);
    if out.chars().count() > MAX_LINK {
        out.chars().take(MAX_LINK - 3).chain("...".chars()).collect()
    } else {
        out
    }
}
