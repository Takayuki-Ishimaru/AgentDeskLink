//! A bounded, privacy-safe record of what the request mediator refused for one browser session.
//!
//! Only bounded vocabularies are stored: a refusal code, the origin (scheme, host and port, never a path,
//! query or credentials) of the refused request, its resource type and its method. Counts merge equal
//! entries. Entries are delivered once: an action drains the entries of its own window, an observation
//! drains what the document collected between actions, and what was delivered is forgotten.

use std::cell::Cell;

use url::Url;

pub const METHOD_REQUIRES_APPROVAL: &str = "method_requires_approval";
pub const REQUEST_NOT_APPROVABLE: &str = "request_not_approvable";
pub const BACKGROUND_WRITE_BLOCKED: &str = "background_write_blocked";
pub const CONTAINED_REQUEST_BLOCKED: &str = "contained_request_blocked";
pub const ORIGIN_NOT_ALLOWED: &str = "origin_not_allowed";
pub const REDIRECT_ORIGIN_NOT_ALLOWED: &str = "redirect_origin_not_allowed";
pub const REQUEST_DENIED: &str = "request_denied";
pub const RESPONSE_BLOCKED: &str = "response_blocked";
pub const NETWORK_ERROR: &str = "network_error";
pub const TLS_HANDSHAKE_FAILED: &str = "tls_handshake_failed";
pub const TRANSPORT_FAILURE: &str = "transport_failure";
pub const PROXY_UNREACHABLE: &str = "proxy_unreachable";
pub const PROXY_CONNECT_REFUSED: &str = "proxy_connect_refused";
pub const NO_CONTENT: &str = "no_content";
/// The notice of an action whose navigation was answered without content (the page stays).
pub const NO_CONTENT_NOTICE: &str =
    "The navigation was answered with no content (HTTP 204/205): the current page stays.";
pub const NOT_SCROLLABLE: &str = "not_scrollable";
pub const TARGET_REPLACED: &str = "target_replaced";

/// Distinct entries one sink keeps per class (action-attributable or unrelated subresource).
const MAX_PER_CLASS: usize = 8;
const MAX_COUNT: u64 = 999_999;
const MAX_ORIGIN: usize = 256;
const RESOURCE_TYPES: [&str; 12] = [
    "document",
    "stylesheet",
    "image",
    "media",
    "font",
    "script",
    "texttrack",
    "xhr",
    "fetch",
    "eventsource",
    "websocket",
    "manifest",
];
const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
/// Blocks of these request kinds belong to what an action itself set in motion (navigation, data fetches).
const ACTION_RESOURCE_TYPES: [&str; 5] = ["document", "xhr", "fetch", "eventsource", "websocket"];

/// One entry of the record as the agent sees it. `message` is set only for notices the engine adds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Warning {
    pub code: &'static str,
    pub count: u64,
    pub origin: Option<String>,
    pub resource_type: Option<&'static str>,
    pub method: Option<&'static str>,
    pub message: Option<&'static str>,
}

impl Warning {
    /// True when the request is attributable to an action's own work: a navigation, a fetch, a socket
    /// or any write. Unclassified warnings stay conservative.
    pub fn is_action_block(&self) -> bool {
        if self.resource_type.is_none() && self.method.is_none() {
            return true;
        }
        self.resource_type
            .is_some_and(|kind| ACTION_RESOURCE_TYPES.contains(&kind))
            || self.is_write_block()
    }

    /// True when a refused request is a write (any method except GET and HEAD): nothing was saved.
    pub fn is_write_block(&self) -> bool {
        self.method
            .is_some_and(|method| method != "GET" && method != "HEAD")
    }
}

/// CDP resource type (`Document`, `XHR`, ...) to the bounded vocabulary; unknown kinds are `other`.
pub(crate) fn resource_type(cdp: &str) -> &'static str {
    let lower = cdp.to_ascii_lowercase();
    RESOURCE_TYPES
        .iter()
        .copied()
        .find(|known| *known == lower)
        .unwrap_or("other")
}

pub(crate) fn method(raw: &str) -> &'static str {
    let upper = raw.to_ascii_uppercase();
    METHODS
        .iter()
        .copied()
        .find(|known| *known == upper)
        .unwrap_or("other")
}

/// The origin of a URL, never more: credentials, path, query and fragment are dropped. Non-network
/// schemes and anything unusually long have no origin.
pub(crate) fn origin_of(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    (origin.len() <= MAX_ORIGIN).then_some(origin)
}

#[derive(Clone, Debug)]
struct Entry {
    warning: Warning,
}

impl Entry {
    fn key(&self) -> (&str, Option<&str>, Option<&str>, Option<&str>, Option<&str>) {
        (
            self.warning.code,
            self.warning.origin.as_deref(),
            self.warning.resource_type,
            self.warning.method,
            self.warning.message,
        )
    }
}

#[derive(Debug, Default)]
struct Sink {
    entries: Vec<Entry>,
}

impl Sink {
    /// The same block merges into its entry. Each class keeps up to `MAX_PER_CLASS` distinct entries;
    /// further ones only raise the count of the last peer, so attribution never loses a block.
    fn add(&mut self, warning: Warning) {
        let entry = Entry { warning };
        if let Some(old) = self.entries.iter_mut().find(|old| old.key() == entry.key()) {
            old.warning.count = (old.warning.count + entry.warning.count).min(MAX_COUNT);
            return;
        }
        let action = entry.warning.is_action_block();
        let last = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, old)| old.warning.is_action_block() == action)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if last.len() < MAX_PER_CLASS {
            self.entries.push(entry);
        } else if let Some(&index) = last.last() {
            let old = &mut self.entries[index].warning;
            old.count = (old.count + entry.warning.count).min(MAX_COUNT);
        }
    }

    fn merge(&mut self, other: Sink) {
        for entry in other.entries {
            self.add(entry.warning);
        }
    }
}

/// The refusals of one session: what the open action window collected and what the document
/// collected outside any window and no observation has reported yet.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    document: Sink,
    window: Option<Sink>,
}

impl Ledger {
    pub(crate) fn window_open(&self) -> bool {
        self.window.is_some()
    }

    /// Records a refused request. `origin` is whatever the caller has; only its origin is kept.
    pub(crate) fn record(
        &mut self,
        code: &'static str,
        url: Option<&str>,
        resource_type: &'static str,
        method: &'static str,
    ) {
        self.add(Warning {
            code,
            count: 1,
            origin: url.and_then(origin_of),
            resource_type: Some(resource_type),
            method: Some(method),
            message: None,
        });
    }

    fn add(&mut self, warning: Warning) {
        match self.window.as_mut() {
            Some(window) => window.add(warning),
            None => self.document.add(warning),
        }
    }

    pub(crate) fn begin_window(&mut self) {
        // A window that was never closed (an action that failed early) must not swallow the next one.
        if let Some(stale) = self.window.take() {
            self.document.merge(stale);
        }
        self.window = Some(Sink::default());
    }

    /// Closes the window. `adopt` hands its entries to the document (an action that ended with an
    /// error reports nothing itself: what it caused shows once in the next observation). Otherwise
    /// they are returned, what the action set in motion first.
    pub(crate) fn end_window(&mut self, adopt: bool) -> Vec<Warning> {
        let Some(window) = self.window.take() else {
            return Vec::new();
        };
        if adopt {
            self.document.merge(window);
            return Vec::new();
        }
        let mut entries: Vec<Warning> = window.entries.into_iter().map(|e| e.warning).collect();
        entries.sort_by_key(|warning| !warning.is_action_block());
        entries
    }

    /// Drains the document's unreported entries, oldest first, up to `max_entries` and `max_bytes`
    /// of their JSON-ish size. What does not fit stays for the next delivery.
    pub(crate) fn take(&mut self, max_entries: usize, max_bytes: usize) -> Vec<Warning> {
        let mut used = 0;
        let mut taken = 0;
        for entry in &self.document.entries {
            let size = size_of(&entry.warning);
            if taken >= max_entries || (taken > 0 && used + size > max_bytes) {
                break;
            }
            used += size;
            taken += 1;
        }
        self.document
            .entries
            .drain(..taken)
            .map(|entry| entry.warning)
            .collect()
    }

    /// A navigation replaces the document: what it left unreported goes with it, unless the
    /// navigation is answered without content (HTTP 204/205) and keeps the document: then this
    /// returns what the old document had not reported, and `restore_document` puts it back in
    /// front of what was collected meanwhile.
    pub(crate) fn suspend_document(&mut self) -> Vec<Warning> {
        std::mem::take(&mut self.document)
            .entries
            .into_iter()
            .map(|entry| entry.warning)
            .collect()
    }

    pub(crate) fn restore_document(&mut self, kept: Vec<Warning>) {
        let later = std::mem::take(&mut self.document);
        for warning in kept {
            self.document.add(warning);
        }
        self.document.merge(later);
    }

    /// A notice the driver itself adds to the result of the open action (a fixed `message`, no
    /// refused request behind it). Without an open window it waits for the next observation.
    pub(crate) fn notice(&mut self, code: &'static str, message: &'static str) {
        self.add(Warning {
            code,
            count: 1,
            origin: None,
            resource_type: None,
            method: None,
            message: Some(message),
        });
    }

    #[cfg(test)]
    pub(crate) fn unreported(&self) -> usize {
        self.document.entries.len()
    }
}

/// An upper bound of the serialized size of one entry.
pub(crate) fn size_of(warning: &Warning) -> usize {
    64 + warning.code.len()
        + warning.origin.as_ref().map_or(0, String::len)
        + warning.message.map_or(0, str::len)
}

thread_local! {
    static NOTE: Cell<Option<&'static str>> = const { Cell::new(None) };
    static REASON: Cell<Option<&'static str>> = const { Cell::new(None) };
    static REPLACED: Cell<bool> = const { Cell::new(false) };
    static UNRECORDED_NO_CONTENT: Cell<bool> = const { Cell::new(false) };
}

/// The page re-rendered the control right after the action took effect on it.
pub(crate) fn note_target_replaced() {
    REPLACED.with(|slot| slot.set(true));
}

/// Whether an action on this thread found its target re-rendered after it took effect, taken once.
pub fn take_target_replaced() -> bool {
    REPLACED.with(Cell::take)
}

/// Forgets a replacement noted by an earlier action. The caller clears before it starts an action.
pub fn clear_target_replaced() {
    REPLACED.with(|slot| slot.set(false));
}

/// The network layer remembers why its last request failed (first cause wins). The mediator turns
/// it into a refusal code and, for a navigation, into the failure reason.
pub(crate) fn note_cause(cause: &'static str) {
    NOTE.with(|note| {
        if note.get().is_none() {
            note.set(Some(cause));
        }
    });
}

pub(crate) fn clear_cause() {
    NOTE.with(|note| note.set(None));
}

/// The network layer's cause of the last failed request on this thread, taken once. A caller that
/// failed on a request the mediator did not serve (a form submission) reads it here.
pub fn take_cause() -> Option<&'static str> {
    NOTE.with(Cell::take)
}

/// Remembers why the operation that is failing on this thread failed, for the caller to report.
pub fn set_reason(reason: &'static str) {
    REASON.with(|slot| slot.set(Some(reason)));
}

/// A navigation of a session that records no refusals (no scoped mediator) was answered without
/// content and kept its document: the engine adds the notice to the action's result.
pub(crate) fn note_no_content() {
    UNRECORDED_NO_CONTENT.with(|slot| slot.set(true));
}

/// Whether the operation on this thread ended with a kept document that nobody recorded, taken once.
pub fn take_unrecorded_no_content() -> bool {
    UNRECORDED_NO_CONTENT.with(Cell::take)
}

/// Forgets the reason of an earlier failure. The caller clears before it starts an operation.
pub fn clear_failure_reason() {
    REASON.with(|slot| slot.set(None));
    UNRECORDED_NO_CONTENT.with(|slot| slot.set(false));
    clear_cause();
}

/// The reason the last failed operation on this thread recorded, taken once: `tls_handshake_failed`,
/// `transport_failure`, `proxy_unreachable`, `proxy_connect_refused`, `no_content`, `not_scrollable`.
pub fn take_failure_reason() -> Option<&'static str> {
    REASON.with(Cell::take)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(ledger: &mut Ledger, url: &str) {
        ledger.record(METHOD_REQUIRES_APPROVAL, Some(url), "fetch", "POST");
    }

    #[test]
    fn only_the_origin_is_kept() {
        let mut ledger = Ledger::default();
        ledger.record(
            ORIGIN_NOT_ALLOWED,
            Some("https://user:pass@site.example:8443/private/path?token=secret#frag"),
            "image",
            "GET",
        );
        ledger.record(REQUEST_DENIED, Some("data:text/plain,secret"), "other", "GET");
        let taken = ledger.take(8, 4096);
        assert_eq!(taken[0].origin.as_deref(), Some("https://site.example:8443"));
        assert_eq!(taken[1].origin, None);
        assert!(!format!("{taken:?}").contains("secret"));
        assert_eq!(origin_of(&format!("https://x.example/{}", "a".repeat(400))).unwrap(), "https://x.example");
        assert_eq!(origin_of(&format!("https://{}.example/", "a".repeat(300))), None);
    }

    #[test]
    fn equal_entries_merge_into_one_with_a_count() {
        let mut ledger = Ledger::default();
        for path in ["/a", "/b?x=1", "/c"] {
            write(&mut ledger, &format!("https://site.example{path}"));
        }
        ledger.record(METHOD_REQUIRES_APPROVAL, Some("https://site.example/z"), "fetch", "PUT");
        let taken = ledger.take(8, 4096);
        assert_eq!(taken.len(), 2);
        assert_eq!((taken[0].count, taken[0].method), (3, Some("POST")));
        assert_eq!((taken[1].count, taken[1].method), (1, Some("PUT")));
    }

    #[test]
    fn each_class_is_bounded_and_extra_blocks_only_raise_a_count() {
        let mut ledger = Ledger::default();
        for index in 0..20 {
            ledger.record(
                ORIGIN_NOT_ALLOWED,
                Some(&format!("https://h{index}.example/")),
                "image",
                "GET",
            );
            ledger.record(
                REQUEST_DENIED,
                Some(&format!("https://h{index}.example/")),
                "fetch",
                "POST",
            );
        }
        let taken = ledger.take(64, 1 << 20);
        let subresources: Vec<_> = taken.iter().filter(|w| !w.is_action_block()).collect();
        let actions: Vec<_> = taken.iter().filter(|w| w.is_action_block()).collect();
        assert_eq!((subresources.len(), actions.len()), (MAX_PER_CLASS, MAX_PER_CLASS));
        assert_eq!(subresources.iter().map(|w| w.count).sum::<u64>(), 20);
        assert_eq!(actions.iter().map(|w| w.count).sum::<u64>(), 20);
        let mut ledger = Ledger::default();
        for _ in 0..3 {
            ledger.add(Warning {
                code: NETWORK_ERROR,
                count: 600_000,
                origin: None,
                resource_type: Some("fetch"),
                method: Some("GET"),
                message: None,
            });
        }
        assert_eq!(ledger.take(8, 4096)[0].count, MAX_COUNT);
    }

    #[test]
    fn delivery_is_once_and_bounded_by_entries_and_bytes() {
        let mut ledger = Ledger::default();
        for index in 0..6 {
            ledger.record(
                ORIGIN_NOT_ALLOWED,
                Some(&format!("https://h{index}.example/")),
                "image",
                "GET",
            );
        }
        let first = ledger.take(4, 4096);
        assert_eq!(first.len(), 4);
        assert_eq!(ledger.unreported(), 2);
        let second = ledger.take(4, 4096);
        assert_eq!(second.len(), 2);
        assert_eq!(first[0].origin.as_deref(), Some("https://h0.example"));
        assert_eq!(second[0].origin.as_deref(), Some("https://h4.example"));
        assert!(ledger.take(4, 4096).is_empty());
        for index in 0..4 {
            ledger.record(ORIGIN_NOT_ALLOWED, Some(&format!("https://h{index}.example/")), "image", "GET");
        }
        // The byte budget always lets one entry through, so a delivery never stalls.
        assert_eq!(ledger.take(8, 1).len(), 1);
        assert_eq!(ledger.take(8, 2 * size_of(&ledger.document.entries[0].warning)).len(), 2);
        assert_eq!(ledger.unreported(), 1);
    }

    #[test]
    fn a_window_collects_its_own_blocks_and_the_document_keeps_the_rest() {
        let mut ledger = Ledger::default();
        ledger.record(BACKGROUND_WRITE_BLOCKED, Some("https://a.example/"), "fetch", "POST");
        ledger.begin_window();
        assert!(ledger.window_open());
        ledger.record(ORIGIN_NOT_ALLOWED, Some("https://b.example/x"), "image", "GET");
        write(&mut ledger, "https://a.example/save");
        ledger.record(ORIGIN_NOT_ALLOWED, Some("https://c.example/"), "document", "GET");
        let window = ledger.end_window(false);
        assert!(!ledger.window_open());
        // What the action set in motion comes first; unrelated subresources last.
        assert_eq!(
            window.iter().map(|w| w.code).collect::<Vec<_>>(),
            [METHOD_REQUIRES_APPROVAL, ORIGIN_NOT_ALLOWED, ORIGIN_NOT_ALLOWED]
        );
        assert_eq!(window[2].resource_type, Some("image"));
        let rest = ledger.take(8, 4096);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].code, BACKGROUND_WRITE_BLOCKED);
    }

    #[test]
    fn an_action_that_failed_hands_its_blocks_to_the_next_observation() {
        let mut ledger = Ledger::default();
        ledger.begin_window();
        write(&mut ledger, "https://a.example/save");
        assert!(ledger.end_window(true).is_empty());
        assert_eq!(ledger.take(8, 4096).len(), 1);
        ledger.begin_window();
        write(&mut ledger, "https://a.example/save");
        ledger.begin_window();
        assert_eq!(ledger.take(8, 4096).len(), 1);
    }

    #[test]
    fn a_new_document_takes_unreported_blocks_with_it() {
        let mut ledger = Ledger::default();
        write(&mut ledger, "https://a.example/save");
        drop(ledger.suspend_document());
        assert!(ledger.take(8, 4096).is_empty());
        ledger.begin_window();
        write(&mut ledger, "https://a.example/save");
        drop(ledger.suspend_document());
        assert_eq!(ledger.end_window(false).len(), 1);
    }

    #[test]
    fn a_navigation_without_content_keeps_what_the_document_had_not_reported() {
        let mut ledger = Ledger::default();
        write(&mut ledger, "https://a.example/save");
        let kept = ledger.suspend_document();
        assert_eq!(kept.len(), 1);
        assert_eq!(ledger.unreported(), 0);
        ledger.begin_window();
        ledger.notice(NO_CONTENT, NO_CONTENT_NOTICE);
        write(&mut ledger, "https://a.example/other");
        ledger.restore_document(kept);
        // The notice is the window's, once; what the document had collected is back in order.
        let window = ledger.end_window(false);
        assert_eq!(window.len(), 2);
        let notice = window.iter().find(|warning| warning.code == NO_CONTENT).unwrap();
        assert_eq!((notice.count, notice.message), (1, Some(NO_CONTENT_NOTICE)));
        assert_eq!(ledger.take(8, 4096).len(), 1);
    }

    #[test]
    fn classification_is_bounded_and_conservative() {
        assert_eq!(resource_type("XHR"), "xhr");
        assert_eq!(resource_type("Ping"), "other");
        assert_eq!(resource_type("Document"), "document");
        assert_eq!(method("post"), "POST");
        assert_eq!(method("PROPFIND"), "other");
        let warning = |kind, verb| Warning {
            code: NETWORK_ERROR,
            count: 1,
            origin: None,
            resource_type: kind,
            method: verb,
            message: None,
        };
        assert!(warning(None, None).is_action_block());
        assert!(warning(Some("fetch"), Some("GET")).is_action_block());
        assert!(warning(Some("image"), Some("POST")).is_action_block());
        assert!(!warning(Some("image"), Some("GET")).is_action_block());
        assert!(!warning(Some("script"), Some("HEAD")).is_action_block());
        // A document in a child frame is background traffic, not the page's own navigation.
        assert!(!warning(Some("subframe"), Some("GET")).is_action_block());
        assert!(warning(Some("document"), Some("GET")).is_action_block());
        assert!(warning(Some("image"), Some("other")).is_write_block());
        assert!(!warning(Some("image"), Some("HEAD")).is_write_block());
        assert!(!warning(Some("fetch"), None).is_write_block());
    }

    #[test]
    fn causes_and_reasons_are_taken_once_and_the_first_cause_wins() {
        clear_failure_reason();
        note_cause(TRANSPORT_FAILURE);
        note_cause(TLS_HANDSHAKE_FAILED);
        set_reason(NO_CONTENT);
        assert_eq!(take_cause(), Some(TRANSPORT_FAILURE));
        assert_eq!(take_cause(), None);
        assert_eq!(take_failure_reason(), Some(NO_CONTENT));
        assert_eq!(take_failure_reason(), None);
        set_reason(NOT_SCROLLABLE);
        clear_failure_reason();
        assert_eq!(take_failure_reason(), None);
    }
}
