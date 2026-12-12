//! What an `adl_act` call carries beside its action, and what it reports beside its result:
//!
//! * `include_diff`: the observation diff against the revision the action was issued at, bounded.
//! * `expected_target`: the role and name the element was observed with; a mismatch refuses the
//!   action before anything is sent.
//! * `click` on a link a configuration only lets the agent follow: the same safety checks as
//!   `follow_link`, instead of a refusal.
//! * `target_replaced`: the page re-rendered the control right after the action took effect on it.
//! * `save`: what to do next after an input action or an approval.
//! * the identity of the document a revision was observed on, so a reload, a redirect or an address
//!   change after the observation makes `navigate` and `back` fail closed.

use std::{collections::BTreeMap, sync::atomic::AtomicBool};

use adl_chromium_driver::warnings as driver;
use serde_json::{Value, json};

use super::{
    Action, Backend, Engine, Failure, INVALID, Session,
    approval_tombstone::Tombstones,
    failure_detail::{self, TARGET_MISMATCH},
    observation_document_id,
};

/// Bytes of the diff an action may return; the rest of a larger one is read with the cursor.
const DIFF_BYTES: u64 = 6000;
const MAX_TARGETS: usize = 4096;

/// The role and name an element was observed with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ExpectedTarget {
    role: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct Extras {
    pub include_diff: bool,
    pub expected_target: Option<ExpectedTarget>,
}

/// The facts of one published element that the extras need.
struct Fact {
    role: String,
    name: String,
    follow_link: bool,
    click: bool,
}

/// Per session: what the last observation published, and the document it was made on.
#[derive(Default)]
pub(super) struct State {
    pub tombstones: Tombstones,
    anchor: Option<(u64, [u8; 32])>,
    facts_revision: u64,
    facts: BTreeMap<String, Fact>,
}

impl State {
    /// Remembers the elements of an observation made at `revision`. A typed locator publishes one
    /// element and leaves the others as they were.
    pub(super) fn remember(&mut self, revision: u64, rows: &[Value], locator: bool) {
        if !locator || self.facts_revision != revision {
            self.facts.clear();
        }
        self.facts_revision = revision;
        for row in rows {
            let Some(id) = row["id"].as_str() else { continue };
            if self.facts.len() >= MAX_TARGETS {
                break;
            }
            let has = |action: &str| {
                row["actions"]
                    .as_array()
                    .is_some_and(|actions| actions.iter().any(|candidate| candidate == action))
            };
            self.facts.insert(
                id.to_owned(),
                Fact {
                    role: row["role"].as_str().unwrap_or_default().to_owned(),
                    name: row["name"].as_str().unwrap_or_default().to_owned(),
                    follow_link: has("follow_link"),
                    click: has("click"),
                },
            );
        }
    }

    pub(super) fn anchor(&mut self, revision: u64, document: Option<[u8; 32]>) {
        self.anchor = document.map(|document| (revision, document));
    }

    /// The session moved to another origin: what was remembered of the old document is dropped.
    /// A human's denials stay (see `cross_origin`).
    pub(super) fn forget_document(&mut self) {
        self.anchor = None;
        self.facts_revision = 0;
        self.facts.clear();
    }
}

/// The roles an older client may have read an element as, per role of the observation.
fn legacy_roles(role: &str) -> &'static [&'static str] {
    match role {
        "input" => &["textbox", "checkbox", "radio", "searchbox", "spinbutton", "slider", "switch"],
        "textarea" => &["textbox"],
        "select" => &["combobox", "listbox"],
        // Range and number inputs were published as `input` before they got their own roles.
        "slider" => &["input"],
        "spinbutton" => &["input", "textbox"],
        "region" => &["main", "article"],
        _ => &[],
    }
}

impl ExpectedTarget {
    fn parse(value: Value) -> Result<Self, Failure> {
        let Value::Object(map) = value else {
            return Err(failure_detail::with_argument(INVALID, "expected_target"));
        };
        let field = |name: &str, limit: usize| match map.get(name) {
            None => Ok(None),
            Some(Value::String(text)) if !text.is_empty() && text.len() <= limit => Ok(Some(text.clone())),
            Some(_) => Err(failure_detail::with_argument(INVALID, "expected_target")),
        };
        let (role, name) = (field("role", 100)?, field("name", 512)?);
        if map.keys().any(|key| key != "role" && key != "name") || (role.is_none() && name.is_none()) {
            return Err(failure_detail::with_argument(INVALID, "expected_target"));
        }
        Ok(Self { role, name })
    }

    fn matches(&self, fact: &Fact) -> bool {
        self.role
            .as_deref()
            .is_none_or(|role| role == fact.role || legacy_roles(&fact.role).contains(&role))
            && self.name.as_deref().is_none_or(|name| {
                // The observation printed the name under either personal-data policy.
                name == fact.name || [false, true].iter().any(|personal| super::approval_text(name, *personal) == fact.name)
            })
    }
}

/// Takes the extras out of an `adl_act` call (or an `adl_execute` step), leaving what `Action`
/// decodes.
pub(super) fn split(args: Value) -> Result<(Value, Extras), Failure> {
    let Value::Object(mut map) = args else {
        return Ok((args, Extras::default()));
    };
    let mut extras = Extras::default();
    if let Some(value) = map.remove("include_diff") {
        extras.include_diff = value
            .as_bool()
            .ok_or_else(|| failure_detail::with_argument(INVALID, "include_diff"))?;
    }
    if let Some(value) = map.remove("expected_target") {
        extras.expected_target = Some(ExpectedTarget::parse(value)?);
    }
    Ok((Value::Object(map), extras))
}

/// The element an action is about, when it is about one.
fn element_of(action: &Action) -> Option<&str> {
    match action {
        Action::FollowLink { element_id, .. }
        | Action::Click { element_id, .. }
        | Action::Fill { element_id, .. }
        | Action::Check { element_id, .. }
        | Action::Select { element_id, .. }
        | Action::Hover { element_id, .. }
        | Action::Press { element_id, .. } => Some(element_id),
        Action::Scroll { element_id, .. } => element_id.as_deref(),
        Action::Drag { source_element_id, .. } => Some(source_element_id),
        _ => None,
    }
}

/// Input actions of a browser session are save-like: what they sent is not known to be kept.
fn saves(action: &Action) -> bool {
    matches!(
        action,
        Action::Click { .. } | Action::Fill { .. } | Action::Check { .. } | Action::Select { .. } | Action::Press { .. }
    )
}

impl Engine {
    /// A `click` on a link that the configuration lets the agent follow but not click is a
    /// `follow_link`: the same element checks, destination checks and policy as following it.
    pub(super) fn normalize_click(&self, action: Action) -> Action {
        let Action::Click { session_id, expected_revision, element_id } = action else {
            return action;
        };
        let Ok(reference) = self.session(&session_id) else {
            return Action::Click { session_id, expected_revision, element_id };
        };
        let follow = !self.config.browser_dom_actions
            && reference.try_lock().is_ok_and(|session| {
                matches!(session.backend, Backend::Browser { .. })
                    && session.act.facts_revision == session.revision
                    && session
                        .act
                        .facts
                        .get(&element_id)
                        .is_some_and(|fact| fact.follow_link && !fact.click)
            });
        if follow {
            Action::FollowLink { session_id, expected_revision, element_id }
        } else {
            Action::Click { session_id, expected_revision, element_id }
        }
    }

    /// Refuses the action unless the element it is about still is the one the caller named.
    fn check_expected_target(
        &self,
        action: &Action,
        expected: &ExpectedTarget,
        cancelled: &AtomicBool,
    ) -> Result<(), Failure> {
        let element = element_of(action)
            .ok_or_else(|| failure_detail::with_argument(INVALID, "expected_target"))?;
        let reference = self.session(action.session_id())?;
        let session = self.lock(&reference, cancelled)?;
        if session.act.facts_revision != session.revision {
            return Err(failure_detail::stale_at(session.revision));
        }
        match session.act.facts.get(element) {
            Some(fact) if expected.matches(fact) => Ok(()),
            _ => Err(TARGET_MISMATCH),
        }
    }

    /// `adl_act` with its extras: checks before the action, notices and recovery state after it, and
    /// the observation diff the caller asked for.
    pub(super) fn act_extended(
        &self,
        action: Action,
        extras: Extras,
        cancelled: &AtomicBool,
        watch: Option<&mut Option<super::ConfirmationWatch>>,
    ) -> super::Reply {
        let id = action.session_id().to_owned();
        let issued = action_revision(&action);
        let browser_save = saves(&action) && self.is_browser(&id);
        if let Some(expected) = &extras.expected_target {
            self.check_expected_target(&action, expected, cancelled)?;
        }
        driver::clear_target_replaced();
        let mut reply = self.act_delivering(action, cancelled, watch)?;
        if driver::take_target_replaced() {
            prepend_warning(&mut reply, target_replaced());
        }
        if browser_save && reply["status"] == "applied" {
            // A write refused beside a held write is unsaved until that approval is settled.
            let beside_hold = reply["warnings"].as_array().is_some_and(|list| {
                list.iter().any(|warning| warning["code"] == super::held_write::PENDING_OTHER)
            });
            reply["save"] = if beside_hold {
                failure_detail::save_beside_pending()
            } else {
                failure_detail::save_after_action(reply["write_blocked"] == true)
            };
        }
        if extras.include_diff {
            self.attach_diff(&id, issued, &mut reply, cancelled);
        }
        Ok(reply)
    }

    fn is_browser(&self, id: &str) -> bool {
        self.session(id).ok().is_some_and(|reference| {
            reference
                .try_lock()
                .is_ok_and(|session| matches!(session.backend, Backend::Browser { .. }))
        })
    }

    /// The observation diff against `issued`, the revision the action was issued at. A diff that
    /// cannot be made leaves the completed action as it is and says why.
    fn attach_diff(&self, id: &str, issued: u64, reply: &mut Value, cancelled: &AtomicBool) {
        let request = |since: Option<u64>| {
            let mut input = json!({"session_id":id,"byte_budget":DIFF_BYTES});
            if let Some(since) = since {
                input["since_revision"] = json!(since);
            }
            super::decode::<super::Observe>(input)
        };
        let observed = request(Some(issued)).and_then(|input| self.observe(input, cancelled));
        // The revision the action was issued at may not have been observed: the whole view then.
        let observed = match observed {
            Err(error) if error.0 == super::STALE.0 || error.0 == INVALID.0 => {
                request(None).and_then(|input| self.observe(input, cancelled))
            }
            other => other,
        };
        match observed {
            Ok(observation) => {
                if let Some(revision) = observation["revision"].as_u64() {
                    reply["revision"] = json!(revision);
                }
                reply["observation"] = observation;
            }
            Err(error) => {
                reply["observation_error"] = json!({"code":error.0,"safe_message":error.1});
            }
        }
    }
}

fn action_revision(action: &Action) -> u64 {
    match action {
        Action::Navigate { expected_revision, .. }
        | Action::Back { expected_revision, .. }
        | Action::FollowLink { expected_revision, .. }
        | Action::Click { expected_revision, .. }
        | Action::Fill { expected_revision, .. }
        | Action::Check { expected_revision, .. }
        | Action::Select { expected_revision, .. }
        | Action::Hover { expected_revision, .. }
        | Action::Press { expected_revision, .. }
        | Action::Scroll { expected_revision, .. }
        | Action::Drag { expected_revision, .. }
        | Action::ReadState { expected_revision, .. }
        | Action::WaitFor { expected_revision, .. }
        | Action::Commit { expected_revision, .. } => *expected_revision,
    }
}

fn target_replaced() -> Value {
    json!({"code":driver::TARGET_REPLACED,"count":1,
        "message":"The target was re-rendered right after the action took effect. Observe again; element ids may have changed."})
}

/// Adapter notices lead the list of warnings.
fn prepend_warning(reply: &mut Value, warning: Value) {
    let Some(object) = reply.as_object_mut() else { return };
    match object.get_mut("warnings").and_then(Value::as_array_mut) {
        Some(list) => list.insert(0, warning),
        None => {
            object.insert("warnings".into(), json!([warning]));
        }
    }
}

/// Records the document the session's current revision stands on, after an action.
pub(super) fn anchor_live(session: &mut Session, cancelled: &AtomicBool) {
    let revision = session.revision;
    let Backend::Browser { driver, .. } = &mut session.backend else { return };
    session.act.anchor = driver
        .live_document_with_cancel(cancelled)
        .ok()
        .map(|(url, loader)| (revision, observation_document_id(&url, &loader)));
}

/// `navigate` and `back` act on the document that was observed: a page that reloaded, was
/// redirected or changed its address since then fails closed. A revision that was not observed on a
/// known document (a fresh session, an action that was not followed by a probe) cannot be checked.
pub(super) fn verify_document(session: &mut Session, cancelled: &AtomicBool) -> Result<(), Failure> {
    let revision = session.revision;
    let Some((anchored, digest)) = session.act.anchor else { return Ok(()) };
    if anchored != revision {
        return Ok(());
    }
    let Backend::Browser { driver, .. } = &mut session.backend else { return Ok(()) };
    match driver.live_document_with_cancel(cancelled) {
        Ok((url, loader)) if observation_document_id(&url, &loader) == digest => Ok(()),
        Err(adl_chromium_driver::DriverError::Cancelled) => Err(super::CANCELLED),
        _ => Err(failure_detail::changed_at(revision)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, role: &str, name: &str, actions: &[&str]) -> Value {
        json!({"id":id,"role":role,"name":name,"actions":actions})
    }

    #[test]
    fn extras_are_taken_out_of_the_call_and_validated() {
        let (rest, extras) = split(json!({
            "session_id":"s","action":"click","element_id":"e","include_diff":true,
            "expected_target":{"role":"link","name":"Next page"}
        }))
        .unwrap();
        assert!(rest.get("include_diff").is_none() && rest.get("expected_target").is_none());
        assert!(extras.include_diff);
        assert_eq!(extras.expected_target.unwrap().role.as_deref(), Some("link"));
        let (_, plain) = split(json!({"session_id":"s"})).unwrap();
        assert_eq!(plain, Extras::default());
        for bad in [
            json!({"include_diff":"yes"}),
            json!({"expected_target":{}}),
            json!({"expected_target":{"role":""}}),
            json!({"expected_target":{"role":"link","extra":1}}),
            json!({"expected_target":"link"}),
            json!({"expected_target":{"name":7}}),
        ] {
            assert_eq!(split(bad).unwrap_err().0, INVALID.0);
        }
        // a non-object stays for the decoder to refuse
        assert!(split(json!(5)).is_ok());
    }

    #[test]
    fn an_expected_target_compares_the_observed_role_and_name() {
        let mut state = State::default();
        state.remember(
            3,
            &[
                row("a", "link", "Next page", &["follow_link"]),
                row("b", "input", "Name", &["fill"]),
                row("c", "select", "Size", &["select"]),
            ],
            false,
        );
        let expect = |role: Option<&str>, name: Option<&str>| ExpectedTarget {
            role: role.map(str::to_owned),
            name: name.map(str::to_owned),
        };
        assert!(expect(Some("link"), Some("Next page")).matches(&state.facts["a"]));
        assert!(expect(None, Some("Next page")).matches(&state.facts["a"]));
        assert!(!expect(Some("button"), None).matches(&state.facts["a"]));
        assert!(!expect(None, Some("Other")).matches(&state.facts["a"]));
        // roles an older client reads the same element as
        assert!(expect(Some("textbox"), Some("Name")).matches(&state.facts["b"]));
        assert!(expect(Some("combobox"), None).matches(&state.facts["c"]));
        assert!(!expect(Some("textbox"), None).matches(&state.facts["c"]));
        assert_eq!(state.facts_revision, 3);
    }

    #[test]
    fn facts_are_replaced_by_an_observation_and_extended_by_a_locator() {
        let mut state = State::default();
        state.remember(1, &[row("a", "link", "A", &["follow_link"])], false);
        state.remember(1, &[row("b", "button", "B", &["click"])], true);
        assert!(state.facts.contains_key("a") && state.facts.contains_key("b"));
        state.remember(2, &[row("c", "button", "C", &[])], true);
        assert!(!state.facts.contains_key("a") && state.facts.contains_key("c"));
        state.remember(2, &[row("d", "button", "D", &[])], false);
        assert_eq!(state.facts.len(), 1);
        assert!(!state.facts["d"].follow_link && !state.facts["d"].click);
    }

    #[test]
    fn target_replaced_leads_the_warnings() {
        let mut reply = json!({"ok":true,"warnings":[{"code":"subresources","count":1}]});
        prepend_warning(&mut reply, target_replaced());
        assert_eq!(reply["warnings"][0]["code"], "target_replaced");
        assert_eq!(reply["warnings"][1]["code"], "subresources");
        let mut bare = json!({"ok":true});
        prepend_warning(&mut bare, target_replaced());
        assert_eq!(bare["warnings"].as_array().unwrap().len(), 1);
    }
}
