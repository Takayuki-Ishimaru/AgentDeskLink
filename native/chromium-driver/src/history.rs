use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{Active, Navigation, Target};
use crate::cdp::{self, Cdp};
use crate::{Chromium, DriverError as Error, Result, SCOPED_OPERATION, check, http, scope, string};

const MAX_HISTORY: usize = 128;
const MAX_LOADERS: usize = 16;

#[derive(Default)]
pub(crate) struct Ledger {
    known: BTreeMap<i64, Recorded>,
    current: Option<i64>,
}

impl Ledger {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    fn endpoints(&self, history: &History, current_url: &str) -> Result<(Recorded, Recorded)> {
        let current = history.current();
        if self.current != Some(current.id) {
            return Err(Error::Stale);
        }
        let source = self
            .known
            .get(&current.id)
            .filter(|record| current.url == current_url && record.url.as_str() == current_url)
            .ok_or(Error::Stale)?;
        let previous = history.previous().ok_or(Error::Unsupported)?;
        let destination = self
            .known
            .get(&previous.id)
            .filter(|record| record.url.as_str() == previous.url)
            .ok_or(Error::Unsupported)?;
        // Whether the previous entry may be returned to is the caller's decision: the scope's
        // navigation rule for a mediated session, the same origin for a strict one.
        Ok((source.clone(), destination.clone()))
    }
}

#[derive(Clone)]
struct Recorded {
    id: i64,
    url: Url,
    status: u16,
    loader: String,
}

#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: i64,
    url: String,
    transition_type: String,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct History {
    current_index: usize,
    entries: Vec<Entry>,
}

impl History {
    fn parse(reply: Value) -> Result<Self> {
        let history: Self = serde_json::from_value(reply).map_err(|_| Error::Browser)?;
        if history.entries.len() > MAX_HISTORY {
            return Err(Error::Limit);
        }
        let mut ids = BTreeSet::new();
        if history.current_index >= history.entries.len()
            || history.entries.iter().any(|entry| {
                entry.id <= 0
                    || !ids.insert(entry.id)
                    || entry.url.len() > 4096
                    || entry.transition_type.len() > 32
            })
        {
            return Err(Error::Browser);
        }
        Ok(history)
    }

    fn current(&self) -> &Entry {
        &self.entries[self.current_index]
    }

    fn previous(&self) -> Option<&Entry> {
        self.current_index
            .checked_sub(1)
            .map(|index| &self.entries[index])
    }

    fn appended_after(&self, before: &Self, transition: &str) -> bool {
        let retained = &self.entries[..self.current_index];
        // Chromium may evict older entries when keeping the newly committed entry.
        !retained.is_empty()
            && self.entries.len() == self.current_index + 1
            && before.entries[..=before.current_index].ends_with(retained)
            && self.current().transition_type == transition
            && before
                .entries
                .iter()
                .all(|entry| entry.id != self.current().id)
    }
}

impl Chromium {
    pub(crate) fn read_history(&mut self, until: Instant, cancel: &AtomicBool) -> Result<History> {
        History::parse(self.command("Page.getNavigationHistory", json!({}), until, cancel)?)
    }

    pub(crate) fn remember_navigation(
        &mut self,
        before: Option<History>,
        loader: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) {
        self.remember_navigation_transition(before, loader, "typed", until, cancel);
    }

    pub(crate) fn remember_navigation_transition(
        &mut self,
        before: Option<History>,
        loader: &str,
        transition: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) {
        self.history.current = None;
        let Some((before, (url, status))) = before.zip(self.current.clone()) else {
            return;
        };
        let Ok(after) = self.read_history(until, cancel) else {
            return;
        };
        if !after.appended_after(&before, transition)
            || after.current().url != url
            || self.live_dom_loader(&url, until, cancel).as_deref() != Ok(loader)
        {
            return;
        }
        let Ok(url) = scope::parse(&url) else {
            return;
        };
        self.history
            .known
            .retain(|id, _| after.entries.iter().any(|entry| &entry.id == id));
        let id = after.current().id;
        self.history.known.insert(
            id,
            Recorded {
                id,
                url,
                status,
                loader: loader.to_owned(),
            },
        );
        self.history.current = Some(id);
    }

    /// Return to the previous admitted main-frame GET entry as one Chromium history traversal.
    pub fn back_with_guard(
        &mut self,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let until = Instant::now() + SCOPED_OPERATION;
        check(until, cancel)?;
        let (url, _) = self.current.clone().ok_or(Error::Browser)?;
        let before = self.read_history(until, cancel)?;
        let (source, destination) = self.history.endpoints(&before, &url)?;
        let strict = if let Some(active) = self.active.as_ref() {
            let route = active.scope.route_navigation(destination.url.as_str())?;
            // Another origin is returned to only through the navigation reach (see
            // `cross_origin`): origins that are merely bound side by side stay apart.
            if source.url.origin() != route.origin() && !active.scope.in_reach(&route) {
                return Err(Error::Denied);
            }
            active.scope.resolve(&route, until, cancel)?;
            None
        } else {
            let route = http::Route::parse(destination.url.as_str())?;
            if !self
                .origin
                .as_ref()
                .is_some_and(|origin| origin.same_origin(&route))
            {
                return Err(Error::Denied);
            }
            Some(route)
        };
        if self.live_dom_loader(&url, until, cancel).as_deref() != Ok(source.loader.as_str())
            || self.read_history(until, cancel)? != before
        {
            check(until, cancel)?;
            return Err(Error::Stale);
        }
        check(until, cancel)?;
        if !can_apply() {
            return Err(Error::Cancelled);
        }
        let mut proof = Traversal {
            source: &source,
            destination: &destination,
            dispatched: false,
        };
        match self.apply_back(&mut proof, strict, until, cancel) {
            Err(_) if proof.dispatched => {
                self.close();
                Err(Error::InteractionUncertain)
            }
            result => result,
        }
    }

    fn apply_back(
        &mut self,
        proof: &mut Traversal<'_>,
        strict: Option<http::Route>,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let cdp = self.cdp.as_mut().ok_or(Error::Browser)?;
        let target = Target {
            session: &self.session,
            frame: &self.frame,
        };
        let relay = match (self.active.as_mut(), strict) {
            (Some(active), None) => Relay::Scoped(active),
            (None, Some(route)) => Relay::Strict(route),
            _ => return Err(Error::Browser),
        };
        let (loader, status) = traverse(cdp, target, relay, proof, until, cancel)?;
        let destination = proof.destination;
        let url = destination.url.as_str();
        let current = self.read_history(until, cancel)?;
        if current.current().id != destination.id
            || current.current().url != url
            || self.live_dom_loader(url, until, cancel)? != loader
        {
            return Err(Error::Stale);
        }
        self.pending_form = None;
        self.semantic_refs.clear();
        self.current = Some((url.to_owned(), status));
        self.settle_origin()?;
        self.history.known.insert(
            destination.id,
            Recorded {
                loader,
                status,
                ..destination.clone()
            },
        );
        self.history.current = Some(destination.id);
        Ok(())
    }
}

struct Traversal<'a> {
    source: &'a Recorded,
    destination: &'a Recorded,
    dispatched: bool,
}

enum Relay<'a> {
    Scoped(&'a mut Active),
    Strict(http::Route),
}

impl Relay<'_> {
    fn fetch(
        &mut self,
        cdp: &mut Cdp,
        target: Target<'_>,
        event: &Value,
        navigation: &mut Navigation,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if let Self::Scoped(active) = self {
            return active.serve(cdp, target, event, Some(navigation), until, cancel);
        }
        let Self::Strict(route) = self else {
            return Err(Error::Browser);
        };
        let parameters = &event["params"];
        if navigation.expected.is_none()
            || event["sessionId"] != target.session
            || parameters["frameId"] != target.frame
            || parameters["resourceType"] != "Document"
            || parameters["request"]["url"] != route.url.as_str()
            || parameters["request"]["method"] != "GET"
        {
            return cdp.deny(event);
        }
        let document = http::fetch(route, until, cancel)?;
        let request = string(parameters, "requestId")?;
        let call = fulfill_strict(cdp, target.session, request, &document)?;
        navigation.acknowledgements.insert(call);
        navigation.served = Some((route.url.clone(), document.status));
        navigation.expected = None;
        Ok(())
    }
}

fn traverse(
    cdp: &mut Cdp,
    target: Target<'_>,
    mut relay: Relay<'_>,
    proof: &mut Traversal<'_>,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<(String, u16)> {
    let Traversal {
        source,
        destination,
        dispatched,
    } = proof;
    check(until, cancel)?;
    let call = cdp.send(
        "Page.navigateToHistoryEntry",
        json!({"entryId":destination.id}),
        Some(target.session),
    )?;
    *dispatched = true;
    if let Relay::Scoped(active) = &mut relay {
        active.requests = 0;
        active.bytes = 0;
    }
    let mut navigation = Navigation {
        expected: Some(destination.url.clone()),
        redirect_origin: None,
        redirects: 0,
        served: None,
        acknowledgements: BTreeSet::new(),
        exact: true,
        before_send: None,
        keeps_document: false,
        no_content: false,
    };
    let mut acknowledged = false;
    let mut committed = None;
    let mut loaded = BTreeSet::new();
    loop {
        let message = cdp.receive(until, cancel)?;
        let response = message["id"].as_u64();
        if response == Some(call) {
            cdp::result(message)?;
            acknowledged = true;
        } else if response.is_some_and(|id| navigation.acknowledgements.remove(&id)) {
            cdp::result(message)?;
        } else if message["method"] == "Fetch.requestPaused" {
            relay.fetch(cdp, target, &message, &mut navigation, until, cancel)?;
        } else if message["sessionId"] == target.session {
            let params = &message["params"];
            match message["method"].as_str() {
                Some("Page.frameNavigated") if params["frame"]["id"] == target.frame => {
                    let frame = &params["frame"];
                    if committed.is_some()
                        || frame["url"] != destination.url.as_str()
                        || frame
                            .get("unreachableUrl")
                            .is_some_and(|url| !url.is_null() && url != "")
                    {
                        return Err(Error::Stale);
                    }
                    let loader = string(frame, "loaderId")?.to_owned();
                    let restored = match params["type"].as_str() {
                        Some("Navigation") if loader != source.loader => false,
                        Some("BackForwardCacheRestore") if loader == destination.loader => true,
                        _ => return Err(Error::Stale),
                    };
                    committed = Some((loader, restored));
                }
                Some("Page.navigatedWithinDocument") if params["frameId"] == target.frame => {
                    return Err(Error::Stale);
                }
                Some("Page.lifecycleEvent")
                    if params["frameId"] == target.frame && params["name"] == "load" =>
                {
                    loaded.insert(string(params, "loaderId")?.to_owned());
                    if loaded.len() > MAX_LOADERS {
                        return Err(Error::Limit);
                    }
                }
                _ => {}
            }
        }
        if acknowledged
            && navigation.acknowledgements.is_empty()
            && let Some((loader, restored)) = &committed
        {
            if *restored && navigation.served.is_none() {
                return Ok((loader.clone(), destination.status));
            }
            if !*restored
                && loaded.contains(loader)
                && let Some((url, status)) = &navigation.served
                && url == &destination.url
            {
                return Ok((loader.clone(), *status));
            }
        }
    }
}

pub(crate) fn fulfill_strict(
    cdp: &mut Cdp,
    session: &str,
    request: &str,
    document: &http::Document,
) -> Result<u64> {
    let body = base64::engine::general_purpose::STANDARD.encode(&document.body);
    cdp.send("Fetch.fulfillRequest", json!({
        "requestId":request,"responseCode":document.status,
        "responseHeaders":[
            {"name":"Content-Type","value":document.content_type},
            {"name":"Cache-Control","value":"no-store"},
            {"name":"X-Content-Type-Options","value":"nosniff"},
            {"name":"Content-Security-Policy","value":"sandbox; default-src 'none'; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'"}
        ],
        "body":body,
    }),Some(session))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_same_url_document_cannot_replace_the_authorized_current_entry() {
        let url = scope::parse("http://127.0.0.1/same").unwrap();
        let known = (1..=3)
            .map(|id| {
                (
                    id,
                    Recorded {
                        id,
                        url: url.clone(),
                        status: 200,
                        loader: format!("loader-{id}"),
                    },
                )
            })
            .collect();
        let ledger = Ledger {
            known,
            current: Some(3),
        };
        let history = |current_index| {
            History::parse(json!({
            "currentIndex":current_index,
                "entries":(1..=3).map(|id| json!({"id":id,"url":url.as_str(),"transitionType":"typed"})).collect::<Vec<_>>()
        })).unwrap()
        };
        assert!(matches!(
            ledger.endpoints(&history(1), url.as_str()),
            Err(Error::Stale)
        ));
        let (source, destination) = ledger.endpoints(&history(2), url.as_str()).unwrap();
        assert_eq!((source.id, destination.id), (3, 2));
    }

    #[test]
    fn a_pruned_prefix_must_preserve_the_exact_suffix_and_current_predecessor() {
        let history = |ids: &[u32], current_index| {
            History::parse(json!({
                "currentIndex":current_index,
                "entries":ids.iter().map(|id| json!({
                    "id":id,"url":format!("http://127.0.0.1/{id}"),"transitionType":"typed"
                })).collect::<Vec<_>>()
            }))
            .unwrap()
        };
        let old = history(&[1, 2, 3, 4], 2);
        assert!(history(&[2, 3, 5], 2).appended_after(&old, "typed"));
        assert!(!history(&[2, 9, 5], 2).appended_after(&old, "typed"));
        assert!(!history(&[2, 3, 4], 2).appended_after(&old, "typed"));
        assert!(!history(&[5], 0).appended_after(&old, "typed"));
    }
}
