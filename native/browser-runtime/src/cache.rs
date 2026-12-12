//! Session-only static asset cache ported from src/browser-cache.ts.
//! Policy checks live in `request_eligible`/`expiry`; `ResourceCache` stores opaque IDs.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

const MAX_ENTRIES: usize = 64;
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// GET + asset kind + no unsafe request headers (JS key() gate).
pub fn request_eligible(method: &str, kind: &str, header_names: &[String]) -> bool {
    method == "GET"
        && matches!(kind, "script" | "stylesheet" | "image" | "font")
        && !header_names.iter().any(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "cookie" | "authorization" | "proxy-authorization" | "cache-control" | "pragma"
            )
        })
}

fn trim_directive(s: &str) -> &str {
    // Match ECMAScript whitespace, as used by the prior Cache-Control parser.
    s.trim_matches(|c| {
        matches!(c, '\t'..='\r' | ' ' | '\u{00a0}' | '\u{1680}'
        | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}'
        | '\u{205f}' | '\u{3000}' | '\u{feff}')
    })
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// JS /\b(?:no-store|no-cache|private)\b/i on the raw field, even malformed ones.
fn has_banned_directive(control: &str) -> bool {
    let b = control.as_bytes();
    [
        b"no-store".as_slice(),
        b"no-cache".as_slice(),
        b"private".as_slice(),
    ]
    .into_iter()
    .any(|token| {
        b.windows(token.len()).enumerate().any(|(start, word)| {
            let end = start + token.len();
            word.eq_ignore_ascii_case(token)
                && (start == 0 || !is_word_byte(b[start - 1]))
                && (end == b.len() || !is_word_byte(b[end]))
        })
    })
}

fn max_age(control: &str) -> Option<f64> {
    let mut ages = control.split(',').filter_map(|field| {
        let (name, value) = field.split_once('=')?;
        let value = trim_directive(value);
        (trim_directive(name).eq_ignore_ascii_case("max-age")
            && !value.is_empty()
            && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(value)
    });
    let first = ages.next()?;
    if ages.next().is_some() {
        return None;
    }
    first.parse().ok()
}

pub struct Freshness<'a> {
    pub status: u16,
    pub set_cookie: bool,
    pub vary: bool,
    pub control: &'a str,
    pub age: f64,
    pub date: f64,
    pub now: f64,
    pub body_len: usize,
}

/// Remaining freshness in ms, or None when the response must not be cached
/// (`Age` is seconds and `date`/`now` are epoch milliseconds).
pub fn expiry(
    Freshness {
        status,
        set_cookie,
        vary,
        control,
        age,
        date,
        now,
        body_len,
    }: Freshness<'_>,
) -> Option<f64> {
    if status != 200 || set_cookie || vary {
        return None;
    }
    if !control
        .split(',')
        .any(|field| trim_directive(field).eq_ignore_ascii_case("public"))
        || has_banned_directive(control)
    {
        return None;
    }
    let max_age = max_age(control)?;
    if !age.is_finite() || age < 0.0 || !date.is_finite() || !now.is_finite() {
        return None;
    }
    let remaining = max_age.min(300.0) - age.max(((now - date) / 1000.0).max(0.0));
    if remaining <= 0.0 || body_len > MAX_BYTES {
        return None;
    }
    Some(remaining * 1000.0)
}

struct Entry {
    id: u64,
    expires: f64,
    body_len: usize,
}

/// LRU store of opaque resource IDs keyed by URL string (JS BrowserResourceCache).
#[derive(Default)]
pub struct ResourceCache {
    order: VecDeque<Rc<str>>,
    entries: HashMap<Rc<str>, Entry>,
    bytes: usize,
}

impl ResourceCache {
    /// Returns (hit ID, expired ID): a fresh hit is promoted to most-recent,
    /// an expired entry is dropped and reported so the caller can free its body.
    pub fn get(&mut self, key: &str, now: f64) -> (Option<u64>, Option<u64>) {
        let Some((stored_key, entry)) = self.entries.get_key_value(key) else {
            return (None, None);
        };
        let stored_key = Rc::clone(stored_key);
        self.order
            .retain(|existing| !Rc::ptr_eq(existing, &stored_key));
        if entry.expires <= now {
            let entry = self.entries.remove(key).unwrap();
            self.bytes -= entry.body_len;
            return (None, Some(entry.id));
        }
        let id = entry.id;
        self.order.push_back(stored_key);
        (Some(id), None)
    }

    /// Stores the entry; returns IDs replaced by this key or evicted by the
    /// 64-entry / 32 MiB bounds (the new entry itself if it alone busts them).
    pub fn put(&mut self, key: String, id: u64, expires: f64, body_len: usize) -> Vec<u64> {
        let mut removed: Vec<u64> = Vec::new();
        if let Some((old_key, old)) = self.entries.remove_entry(key.as_str()) {
            self.order
                .retain(|existing| !Rc::ptr_eq(existing, &old_key));
            self.bytes -= old.body_len;
            removed.push(old.id);
        }
        self.bytes += body_len;
        let key: Rc<str> = Rc::from(key);
        self.order.push_back(Rc::clone(&key));
        self.entries.insert(
            key,
            Entry {
                id,
                expires,
                body_len,
            },
        );
        while self.order.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            let victim = self.order.pop_front().unwrap();
            let entry = self.entries.remove(&victim).unwrap();
            self.bytes -= entry.body_len;
            removed.push(entry.id);
        }
        removed
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn response(control: &str) -> Freshness<'_> {
        Freshness {
            status: 200,
            set_cookie: false,
            vary: false,
            control,
            age: 0.0,
            date: 1000.0,
            now: 1000.0,
            body_len: 4,
        }
    }

    fn expiry_of(control: &str) -> Option<f64> {
        expiry(response(control))
    }

    #[test]
    fn eligibility() {
        assert!(request_eligible("GET", "script", &h(&[])));
        for kind in ["script", "stylesheet", "image", "font"] {
            assert!(request_eligible("GET", kind, &h(&["Accept"])));
        }
        assert!(!request_eligible("get", "script", &h(&[])));
        assert!(!request_eligible("POST", "script", &h(&[])));
        assert!(!request_eligible("HEAD", "script", &h(&[])));
        assert!(!request_eligible("GET", "document", &h(&[])));
        for name in [
            "Cookie",
            "authorization",
            "Proxy-Authorization",
            "Cache-Control",
            "pragma",
        ] {
            assert!(
                !request_eligible("GET", "script", &h(&["accept", name])),
                "{name}"
            );
        }
        assert!(request_eligible(
            "GET",
            "script",
            &h(&["x-cookie", "cookies", "authorized"])
        ));
    }

    #[test]
    fn expiry_policy() {
        assert_eq!(expiry_of("public, max-age=60"), Some(60_000.0));
        assert_eq!(expiry_of("PUBLIC,MAX-AGE=600"), Some(300_000.0)); // 300s cap
        assert_eq!(expiry_of("public, max-age=0"), None);
        assert_eq!(expiry_of("max-age=60"), None); // no public consent
        assert_eq!(expiry_of("publics, max-age=60"), None);
        assert_eq!(expiry_of("public, no-store, max-age=60"), None);
        assert_eq!(expiry_of("public, NO-CACHE=1, max-age=60"), None);
        assert_eq!(expiry_of("public, private, max-age=60"), None);
        assert_eq!(expiry_of("public, max-age=60, no-storex"), Some(60_000.0)); // word boundary
        assert_eq!(expiry_of("public, max-age=60, xprivate=1"), Some(60_000.0));
        assert_eq!(expiry_of("public, max-age=60, foo=private"), None); // \b matches anywhere
        assert_eq!(expiry_of("public, max-age=60, max-age=90"), None); // duplicate
        assert_eq!(expiry_of("public, max-age=60, max-age=60"), None);
        assert_eq!(expiry_of("public, max-age= 60"), Some(60_000.0)); // \s* allowed around '='
        assert_eq!(expiry_of("public, max-age =60"), Some(60_000.0));
        assert_eq!(expiry_of("public, max-age=6 0"), None);
        assert_eq!(expiry_of("public, max-age=60.5"), None); // one decimal form only
        assert_eq!(expiry_of("public, max-age=-60"), None);
        assert_eq!(expiry_of("public, max-age=60x"), None);
        assert_eq!(
            expiry_of("public, max-age=999999999999999999999999"),
            Some(300_000.0)
        ); // JS Number() caps at 300s
        assert_eq!(expiry_of("public, max-age=60, s-maxage=90"), Some(60_000.0));
        assert_eq!(
            expiry(Freshness {
                set_cookie: true,
                ..response("public, max-age=60")
            }),
            None
        );
        assert_eq!(
            expiry(Freshness {
                vary: true,
                ..response("public, max-age=60")
            }),
            None
        );
        assert_eq!(
            expiry(Freshness {
                status: 304,
                ..response("public, max-age=60")
            }),
            None
        );
        assert_eq!(
            expiry_of("public, max-age=60"),
            expiry_of(" public , max-age=60 ")
        );
        assert_eq!(
            expiry_of("\u{a0}public\u{feff}, max-age\u{202f}=\u{a0}60\u{a0}"),
            Some(60_000.0)
        );
        assert_eq!(
            expiry(Freshness {
                body_len: MAX_BYTES + 1,
                ..response("public, max-age=60")
            }),
            None
        );
    }

    #[test]
    fn freshness_date_and_age() {
        for (age, date, now, expected) in [
            (30.0, 1000.0, 1000.0, Some(30_000.0)),
            (61.0, 1000.0, 1000.0, None),
            (0.0, 40_000.0, 10_000.0, Some(60_000.0)),
            (0.0, 1000.0, 10_000.0, Some(51_000.0)),
            (0.0, -1.0, 1000.0, Some(58_999.0)),
            (0.0, f64::NAN, 1000.0, None),
            (f64::NAN, 1000.0, 1000.0, None),
            (-1.0, 1000.0, 1000.0, None),
            (0.0, f64::INFINITY, 1000.0, None),
        ] {
            let data = Freshness {
                age,
                date,
                now,
                ..response("public, max-age=60")
            };
            assert_eq!(expiry(data), expected);
        }
    }

    #[test]
    fn cache_hit_expiry_replacement_and_clear() {
        let mut cache = ResourceCache::default();
        let gone = cache.put("a".into(), 1, 61_000.0, 4);
        assert!(gone.is_empty());
        assert_eq!(cache.get("a", 59_999.0), (Some(1), None));
        assert_eq!(cache.get("missing", 1.0), (None, None));
        assert_eq!(cache.get("a", 61_000.0), (None, Some(1))); // expires <= now evicts
        assert_eq!(cache.get("a", 61_000.0), (None, None));
        cache.put("a".into(), 2, 61_000.0, 4);
        assert_eq!(cache.put("a".into(), 3, 61_000.0, 8), vec![2]); // replaced ID
        assert_eq!(cache.get("a", 1.0), (Some(3), None));
        cache.clear();
        assert_eq!(cache.get("a", 1.0), (None, None));
    }

    #[test]
    fn lru_promotion_and_bounds() {
        let mut cache = ResourceCache::default();
        for i in 0..64u64 {
            cache.put(i.to_string(), i, 1e12, 1);
        }
        assert_eq!(cache.get("0", 1.0), (Some(0), None)); // promote oldest
        assert_eq!(cache.put("64".into(), 64, 1e12, 1), vec![1]); // evicts LRU '1'
        assert_eq!(cache.get("0", 1.0), (Some(0), None));
        // 40 x 1 MiB entries bust the 32 MiB byte bound (JS memory test)
        cache.clear();
        let mut evicted = Vec::new();
        for i in 0..40u64 {
            evicted.extend(cache.put(i.to_string(), i, 1e12, 1 << 20));
        }
        assert_eq!(evicted, (0..8).collect::<Vec<u64>>());
        assert_eq!(cache.get("0", 1.0), (None, None));
        assert_eq!(cache.get("39", 1.0), (Some(39), None));
        // an oversized entry evicts everything including itself
        assert_eq!(cache.put("big".into(), 99, 1e12, MAX_BYTES + 1).len(), 33);
        assert_eq!(cache.get("big", 1.0), (None, None));
    }
}
