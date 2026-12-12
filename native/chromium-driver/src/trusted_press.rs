use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use adl_browser_runtime::{FocusNode, PressKey, next_focus_stop};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::dom_interaction::{
    BoundProof, ControlAccess, Kind, OBJECT_GROUP, Proof, SelectorAction,
};
use crate::request_hold::PageWritePreview;
use crate::drag::{CLEANUP, WORLD, authorized, guard_value};
use crate::semantics::FrameRef;
use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

/// Closed shadow hosts are marked one by one; a page built from them is not
/// worth planning.
const MAX_CLOSED_HOSTS: usize = 64;

struct Attempt {
    context: i64,
    /// The destination document's guard, when a Tab leaves the source's document.
    endpoint_context: Option<i64>,
    key: PressKey,
    arm_attempted: bool,
    link_armed: bool,
    link_binding: Option<String>,
    down_attempted: bool,
    up_acknowledged: bool,
    /// Enter may submit the form of its field: the submission is captured like a click's.
    capture: bool,
    /// The capture window is open.
    window: bool,
}

static NEXT_LINK_BINDING: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct PressRelated<'a> {
    schedule: Option<&'a Value>,
    binding: Option<&'a str>,
    /// The default button of the form of a field that Enter submits (a remote object).
    button: Option<&'a str>,
}

/// The page's focus scope tree: owner, kind, tabindex, radio group, checked.
#[derive(Deserialize)]
struct TabSchedule {
    nodes: Vec<(i64, u8, i32, Option<usize>, bool)>,
    source: usize,
}

impl Chromium {
    /// Dispatch a permitted key to the exact observed, already focused control.
    pub fn press_observed_with_guard(
        &mut self,
        reference: &str,
        key: PressKey,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        self.press_observed_with_policy_guard(
            reference,
            key,
            cancel,
            &|proof, destination| destination.is_none() && allow(proof),
            can_apply,
        )
    }

    /// Apply key input after authorizing the exact control and any anchor destination.
    pub fn press_observed_with_policy_guard(
        &mut self,
        reference: &str,
        key: PressKey,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        self.press_observed_inner(reference, key, cancel, allow, can_apply, false)
            .map(|_| ())
    }

    /// Dispatch a permitted key like `press_observed_with_policy_guard`; Enter in a text field of a
    /// form of a holding session is an implicit submission, which is captured like a click on the
    /// form's default button: the one same-origin write it makes is paused and returned (see
    /// `action_hold`). The default button is judged by `allow` like a click on it. A form with no
    /// usable default button, and a form that is not a plain one, are refused before any key is
    /// sent. Any other key, and Enter in a field outside a form, are ordinary key presses.
    pub fn press_observed_for_page_write(
        &mut self,
        reference: &str,
        key: PressKey,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<Option<PageWritePreview>> {
        self.press_observed_inner(reference, key, cancel, allow, can_apply, true)
    }

    fn press_observed_inner(
        &mut self,
        reference: &str,
        key: PressKey,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        can_apply: &impl Fn() -> bool,
        capture: bool,
    ) -> Result<Option<PageWritePreview>> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if !self.dispatches_guarded_input() {
            return Err(Error::Unsupported);
        }
        // Only a forward Tab may start inside an open shadow tree or a nested document.
        let kind = if key == PressKey::Tab {
            Kind::Tab
        } else {
            Kind::Press
        };
        let proof = self.published_interaction(reference, kind, until, cancel)?;
        if !allow(access(&proof), proof.target_url.as_ref()) {
            return Err(Error::Denied);
        }
        let context = self.guard_world(proof.frame.as_ref(), until, cancel)?;
        let mut attempt = Attempt {
            context,
            endpoint_context: None,
            key,
            arm_attempted: false,
            link_armed: false,
            link_binding: None,
            down_attempted: false,
            up_acknowledged: false,
            capture: capture && key == PressKey::Enter && self.holds_forms_for_press(),
            window: false,
        };
        let result = self.press_path(&proof, until, cancel, allow, can_apply, &mut attempt);
        if attempt.link_armed {
            let finished = if let Ok(Some(expect_default)) = result {
                self.finish_link_navigation(
                    &proof,
                    Ok(expect_default),
                    until,
                    cancel,
                    can_apply,
                    &|browser| {
                        if expect_default {
                            // Chromium parks the old renderer until the held navigation is resolved.
                            return Ok(());
                        }
                        let live = browser.press_guard_value(context, "receipt", until, cancel)?;
                        if link_receipt(&live)? == expect_default {
                            Ok(())
                        } else {
                            Err(Error::Stale)
                        }
                    },
                )
                .and_then(|()| {
                    if expect_default {
                        self.remove_link_binding(
                            &attempt,
                            Instant::now() + Duration::from_millis(750),
                        )
                    } else {
                        self.finish_press(&attempt)
                    }
                })
            } else {
                let _ = self.finish_press(&attempt);
                Err(Error::InteractionUncertain)
            };
            if finished.is_err() {
                self.close();
                return Err(Error::InteractionUncertain);
            }
            return Ok(None);
        }
        if self.finish_press(&attempt).is_err() {
            self.close();
            return Err(if attempt.down_attempted {
                Error::InteractionUncertain
            } else {
                Error::Browser
            });
        }
        let preview = self.end_press_capture(&attempt, result.is_ok(), cancel)?;
        if attempt.down_attempted {
            self.semantic_refs.clear();
            self.pending_form = None;
            return result
                .map(|_| preview)
                .map_err(|_| Error::InteractionInterrupted);
        }
        result.map(|_| preview)
    }

    /// Ends the capture window of a key press: a press that completed hands over what its
    /// submission held, anything else leaves nothing held.
    fn end_press_capture(
        &mut self,
        attempt: &Attempt,
        completed: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<PageWritePreview>> {
        if !attempt.window {
            return Ok(None);
        }
        if !completed {
            self.cancel_page_write();
            self.forget_form();
            return Ok(None);
        }
        self.finish_page_write_capture(cancel).map_err(|_| {
            self.close();
            Error::InteractionUncertain
        })
    }

    fn press_path(
        &mut self,
        proof: &Proof,
        until: Instant,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        can_apply: &impl Fn() -> bool,
        attempt: &mut Attempt,
    ) -> Result<Option<bool>> {
        // Looking the default button up publishes again, which releases the page's objects: it comes
        // before the control is bound.
        let submit = if attempt.capture {
            self.implicit_submission(proof, attempt.context, allow, until, cancel)?
        } else {
            None
        };
        let bound = self.bind_dom_proof(proof, attempt.context, Kind::Press, until, cancel)?;
        let button = submit.as_ref().map(|plan| plan.button.as_str());
        let selectors = self.selector_guard(SelectorAction::Press);
        if selectors.is_some() || attempt.key == PressKey::Enter {
            let verification = press_arguments(
                &bound,
                proof,
                "measure_press",
                attempt.key,
                selectors,
                true,
                PressRelated { button, ..PressRelated::default() },
            )?;
            self.verify_pointer_selector(verification, until, cancel)?;
        }
        self.check_dom_loader(proof, until, cancel)?;
        attempt.arm_attempted = true;
        let (bound, schedule) = if attempt.key == PressKey::Tab {
            let schedule = self.pin_tab_endpoint(&bound, proof, until, cancel, allow, attempt)?;
            // Refreshing the successor can release the remote objects used for
            // option visibility checks. Resolve the source again before arming.
            let source = self.bind_dom_proof(proof, attempt.context, Kind::Press, until, cancel)?;
            (source, schedule)
        } else {
            (bound, Value::Null)
        };
        if proof.target_url.is_some() && attempt.key == PressKey::Enter {
            self.cancel_page_write();
            let binding = attempt.link_binding.insert(format!(
                "adlKeyLink{}",
                NEXT_LINK_BINDING.fetch_add(1, Ordering::Relaxed)
            ));
            self.command(
                "Runtime.addBinding",
                json!({"name":binding,"executionContextId":attempt.context}),
                until,
                cancel,
            )?;
        }
        let args = press_arguments(
            &bound,
            proof,
            "arm_press",
            attempt.key,
            self.selector_guard(SelectorAction::Press),
            false,
            PressRelated {
                schedule: Some(&schedule),
                binding: attempt.link_binding.as_deref(),
                button,
            },
        )?;
        let armed = guard_value(self.command("Runtime.callFunctionOn", args, until, cancel)?)?;
        require_receipt(armed)?;

        self.press_guard(attempt.context, "down", until, cancel)?;
        self.check_dom_loader(proof, until, cancel)?;
        authorized(until, cancel, can_apply)?;
        // A session that holds no writes captures only a GET form's submission (a navigation); the
        // submission of any other form is made and refused at the mediator, like a click's.
        let gets_only = self.active.as_ref().is_some_and(|active| active.hold.form_gets_only());
        if let Some(plan) = submit.as_ref().filter(|plan| plan.form.get || !gets_only) {
            self.begin_press_capture(proof, plan.form.clone(), until, cancel)?;
            attempt.window = true;
            self.active
                .as_mut()
                .and_then(|active| active.write.as_mut())
                .ok_or(Error::Stale)?
                .arm();
        }
        if let Some(target) = proof
            .target_url
            .as_ref()
            .filter(|_| attempt.key == PressKey::Enter)
        {
            let binding = attempt.link_binding.as_deref().ok_or(Error::Stale)?;
            self.begin_link_navigation(
                proof,
                target,
                until,
                cancel,
                can_apply,
                Some((attempt.context, binding)),
            )?;
            attempt.link_armed = true;
        } else {
            self.active
                .as_mut()
                .ok_or(Error::Browser)?
                .block_resource_reads();
        }
        attempt.down_attempted = true;
        self.command(
            "Input.dispatchKeyEvent",
            attempt.key.packet(true),
            until,
            cancel,
        )?;

        if attempt.link_armed && self.keyboard_link_is_parked(until, cancel)? {
            // A trusted default link is already parked. Do not send the release
            // into a different document, or wait on the suspended renderer.
            return Ok(Some(true));
        }

        self.press_guard(attempt.context, "up", until, cancel)?;
        self.check_dom_loader(proof, until, cancel)?;
        authorized(until, cancel, can_apply)?;
        self.command(
            "Input.dispatchKeyEvent",
            attempt.key.packet(false),
            until,
            cancel,
        )?;
        attempt.up_acknowledged = true;
        if let Some(window) = self
            .active
            .as_mut()
            .and_then(|active| active.write.as_mut())
            .filter(|_| attempt.window)
        {
            window.stop_recording();
        }
        let receipt = self.press_guard_value(attempt.context, "receipt", until, cancel)?;
        self.check_dom_loader(proof, until, cancel)?;
        if attempt.link_armed {
            return link_receipt(&receipt).map(Some);
        }
        require_receipt(receipt)?;
        Ok(None)
    }

    fn pin_tab_endpoint(
        &mut self,
        source: &BoundProof,
        proof: &Proof,
        until: Instant,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        attempt: &mut Attempt,
    ) -> Result<Value> {
        let (loader, snapshot) = self.capture_live_dom(&proof.url, false, until, cancel)?;
        if loader != proof.loader {
            return Err(Error::Stale);
        }
        // The page-side reader cannot see a closed shadow root. Name each host
        // from the browser's own snapshot so that the reader reports its tree
        // as a scope it could not inspect.
        let closed = closed_shadow_hosts(&snapshot).ok_or(Error::Stale)?;
        self.mark_closed_hosts(&closed, until, cancel)?;
        let args = press_arguments(
            source,
            proof,
            "tab_schedule",
            PressKey::Tab,
            self.selector_guard(SelectorAction::Press),
            false,
            PressRelated::default(),
        )?;
        let read = guard_value(self.command("Runtime.callFunctionOn", args, until, cancel)?)?;
        let schedule: TabSchedule =
            serde_json::from_value(read.clone()).map_err(|_| Error::Stale)?;
        let nodes = schedule
            .nodes
            .iter()
            .map(|&(parent, kind, tabindex, group, checked)| {
                FocusNode::from_wire(parent, kind, tabindex, group, checked)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(Error::Stale)?;
        let next_index = next_focus_stop(&nodes, schedule.source).ok_or(Error::Stale)?;
        let plan = json!({"nodes":read["nodes"], "source":schedule.source, "next":next_index});
        let mut args = press_arguments(
            source,
            proof,
            "tab_target",
            PressKey::Tab,
            self.selector_guard(SelectorAction::Press),
            false,
            PressRelated {
                schedule: Some(&plan),
                binding: None,
                button: None,
            },
        )?;
        args["returnByValue"] = json!(false);
        args["objectGroup"] = json!(OBJECT_GROUP);
        let target = self.command("Runtime.callFunctionOn", args, until, cancel)?;
        let object = target["result"]["objectId"].as_str().ok_or(Error::Stale)?;
        let described = self.command(
            "DOM.describeNode",
            json!({"objectId":object}),
            until,
            cancel,
        )?;
        let node = described["node"]["backendNodeId"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .ok_or(Error::Stale)?;
        let reference = self
            .published_reference_for_node(node)
            .ok_or(Error::Stale)?;
        let next = self.published_interaction(&reference, Kind::Tab, until, cancel)?;
        if next.loader != proof.loader
            || next.url != proof.url
            || !allow(access(&next), next.target_url.as_ref())
        {
            return Err(Error::Denied);
        }
        // The destination is pinned by the guard of the document that owns it.
        let context = if next.frame == proof.frame {
            attempt.context
        } else {
            let context = self.guard_world(next.frame.as_ref(), until, cancel)?;
            attempt.endpoint_context = Some(context);
            context
        };
        let bound = self.bind_dom_proof(&next, context, Kind::Press, until, cancel)?;
        let args = press_arguments(
            &bound,
            &next,
            "pin_tab_endpoint",
            PressKey::Tab,
            self.selector_guard(SelectorAction::Press),
            false,
            PressRelated::default(),
        )?;
        require_receipt(guard_value(self.command(
            "Runtime.callFunctionOn",
            args,
            until,
            cancel,
        )?)?)?;
        Ok(plan)
    }

    fn finish_press(&mut self, attempt: &Attempt) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(750);
        if attempt.down_attempted && !attempt.up_acknowledged {
            self.press_guard(attempt.context, "cleanup", until, &CLEANUP)?;
            self.command(
                "Input.dispatchKeyEvent",
                attempt.key.packet(false),
                until,
                &CLEANUP,
            )?;
        }
        if attempt.arm_attempted {
            self.press_guard(attempt.context, "finish", until, &CLEANUP)?;
        }
        if let Some(context) = attempt.endpoint_context {
            self.press_guard(context, "finish", until, &CLEANUP)?;
        }
        self.remove_link_binding(attempt, until)?;
        self.command(
            "Runtime.releaseObjectGroup",
            json!({"objectGroup":OBJECT_GROUP}),
            until,
            &CLEANUP,
        )?;
        Ok(())
    }

    /// The guard world of the main document or of a same-origin nested one.
    fn guard_world(
        &mut self,
        frame: Option<&FrameRef>,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<i64> {
        let id = frame.map_or(self.frame.as_str(), |frame| frame.id.as_str());
        let world = self
            .command(
                "Page.createIsolatedWorld",
                json!({"frameId":id, "worldName":WORLD}),
                until,
                cancel,
            )
            .map_err(|error| match error {
                // A nested document that is gone is a changed page.
                Error::Browser if frame.is_some() => Error::Stale,
                error => error,
            })?;
        world["executionContextId"].as_i64().ok_or(Error::Stale)
    }

    fn mark_closed_hosts(
        &mut self,
        hosts: &[(String, u32)],
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let mut worlds: Vec<(&str, i64)> = Vec::new();
        for (frame, node) in hosts {
            let known = worlds.iter().find(|(id, _)| id == frame).map(|world| world.1);
            let context = match known {
                Some(context) => context,
                None => {
                    let world = self
                        .command(
                            "Page.createIsolatedWorld",
                            json!({"frameId":frame, "worldName":WORLD}),
                            until,
                            cancel,
                        )
                        .map_err(|_| Error::Stale)?;
                    let context = world["executionContextId"].as_i64().ok_or(Error::Stale)?;
                    worlds.push((frame, context));
                    context
                }
            };
            let object = self
                .resolve_interaction_node(*node, context, until, cancel)
                .map_err(|_| Error::Stale)?;
            let marked = self.command(
                "Runtime.callFunctionOn",
                json!({
                    "objectId":object,
                    "functionDeclaration":"function () { WeakSet.prototype.add.call(globalThis.adlClosedHosts, this); return true; }",
                    "returnByValue":true,"silent":true,
                }),
                until,
                cancel,
            )?;
            require_receipt(guard_value(marked)?)?;
        }
        Ok(())
    }

    fn remove_link_binding(&mut self, attempt: &Attempt, until: Instant) -> Result<()> {
        if let Some(binding) = attempt.link_binding.as_deref() {
            self.command(
                "Runtime.removeBinding",
                json!({"name":binding}),
                until,
                &CLEANUP,
            )?;
        }
        Ok(())
    }

    fn press_guard(
        &mut self,
        context: i64,
        step: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        require_receipt(self.press_guard_value(context, step, until, cancel)?)
    }

    fn press_guard_value(
        &mut self,
        context: i64,
        step: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let reply = self.command(
            "Runtime.callFunctionOn",
            json!({
                "executionContextId":context,
                "functionDeclaration":"function (step) { return globalThis.adlTrustedKeys(step); }",
                "arguments":[{"value":step}],"returnByValue":true,"silent":true,
            }),
            until,
            cancel,
        )?;
        guard_value(reply)
    }
}

fn access(proof: &Proof) -> ControlAccess<'_> {
    proof.access(None)
}

fn press_arguments(
    bound: &BoundProof,
    proof: &Proof,
    action: &str,
    key: PressKey,
    selectors: Option<Vec<&str>>,
    verify: bool,
    related: PressRelated<'_>,
) -> Result<Value> {
    let mut arguments = bound.guarded_related_arguments(
        proof,
        action,
        key.name(),
        selectors,
        verify,
        json!({"href":proof.target_url.as_ref().map(Url::as_str), "schedule":related.schedule, "binding":related.binding}),
    )?;
    if let Some(button) = related.button {
        crate::action_hold::pass_submit_button(
            arguments["arguments"].as_array_mut().ok_or(Error::Browser)?,
            button,
        );
    }
    Ok(arguments)
}

fn link_receipt(receipt: &Value) -> Result<bool> {
    match receipt.as_str() {
        Some("link_default") => Ok(true),
        Some("link_prevented") => Ok(false),
        _ => Err(Error::InteractionUncertain),
    }
}

/// The hosts of closed shadow trees in every document of the snapshot, as
/// (frame, backend node). The snapshot is the flat tree: the nodes of a shadow
/// tree replace their host's children and carry the type of their own root,
/// so a closed tree begins where a node of one hangs below a node outside it.
/// User-agent trees belong to native controls and open trees are read by the
/// page-side reader. Anything else is unproven.
fn closed_shadow_hosts(snapshot: &Value) -> Option<Vec<(String, u32)>> {
    let strings = snapshot["strings"].as_array()?;
    let text = |value: &Value| {
        value
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| strings.get(index))
            .and_then(Value::as_str)
    };
    let mut hosts = Vec::new();
    for document in snapshot["documents"].as_array()? {
        let nodes = document["nodes"].as_object()?;
        let Some(trees) = nodes.get("shadowRootType") else {
            continue;
        };
        let (indices, kinds) = match (trees["index"].as_array(), trees["value"].as_array()) {
            (Some(indices), Some(kinds)) if indices.len() == kinds.len() => (indices, kinds),
            (None, None) if trees.as_object().is_some_and(serde_json::Map::is_empty) => continue,
            _ => return None,
        };
        let mut closed = BTreeSet::new();
        for (index, kind) in indices.iter().zip(kinds) {
            match text(kind)? {
                "user-agent" | "open" => {}
                "closed" => {
                    closed.insert(usize::try_from(index.as_u64()?).ok()?);
                }
                _ => return None,
            }
        }
        let mut found = BTreeSet::new();
        for &node in &closed {
            let host = usize::try_from(nodes.get("parentIndex")?.get(node)?.as_u64()?).ok()?;
            if closed.contains(&host) || !found.insert(host) {
                continue;
            }
            let backend = nodes.get("backendNodeId")?.get(host)?.as_u64()?;
            let backend = u32::try_from(backend).ok().filter(|node| *node != 0)?;
            if hosts.len() == MAX_CLOSED_HOSTS {
                return None;
            }
            hosts.push((text(&document["frameId"])?.to_owned(), backend));
        }
    }
    Some(hosts)
}

fn require_receipt(receipt: Value) -> Result<()> {
    if receipt.as_bool() == Some(true) {
        Ok(())
    } else {
        Err(Error::Stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One document: node 0 is the document and every later node names its
    /// parent and the type of the shadow tree that contains it.
    fn snapshot(nodes: &[(i64, Option<&str>)]) -> Value {
        let mut strings = vec!["frame-a".to_owned()];
        let (mut index, mut value) = (Vec::new(), Vec::new());
        for (node, (_, kind)) in nodes.iter().enumerate() {
            if let Some(kind) = kind {
                index.push(node + 1);
                value.push(strings.len());
                strings.push((*kind).to_owned());
            }
        }
        json!({
            "strings": strings,
            "documents": [{
                "frameId": 0,
                "nodes": {
                    "parentIndex": std::iter::once(-1)
                        .chain(nodes.iter().map(|(parent, _)| *parent))
                        .collect::<Vec<i64>>(),
                    "backendNodeId": (0..=nodes.len()).map(|node| node + 10).collect::<Vec<_>>(),
                    "shadowRootType": {"index": index, "value": value},
                },
            }, {"frameId": 0, "nodes": {}}, {"frameId": 0, "nodes": {"shadowRootType": {}}}],
        })
    }

    #[test]
    fn closed_shadow_hosts_come_from_the_browser_snapshot() {
        assert_eq!(closed_shadow_hosts(&snapshot(&[])), Some(Vec::new()));
        // host(1)[open child(2)[user-agent part(3)]]
        let open = [(0, None), (1, Some("open")), (2, Some("user-agent"))];
        assert_eq!(closed_shadow_hosts(&snapshot(&open)), Some(Vec::new()));
        // host(1)[closed a(2)[closed b(3)], closed c(4)], open host(5)[open d(6)[closed e(7)]]
        let nested = [
            (0, None),
            (1, Some("closed")),
            (2, Some("closed")),
            (1, Some("closed")),
            (0, None),
            (5, Some("open")),
            (6, Some("closed")),
        ];
        assert_eq!(
            closed_shadow_hosts(&snapshot(&nested)),
            Some(vec![("frame-a".to_owned(), 11), ("frame-a".to_owned(), 16)])
        );
    }

    #[test]
    fn unreadable_shadow_snapshots_are_unproven() {
        let closed = [(0, None), (1, Some("closed"))];
        assert_eq!(
            closed_shadow_hosts(&snapshot(&closed)),
            Some(vec![("frame-a".to_owned(), 11)])
        );
        assert_eq!(
            closed_shadow_hosts(&snapshot(&[(0, None), (1, Some("declarative"))])),
            None
        );
        assert_eq!(closed_shadow_hosts(&json!({"strings":[]})), None);
        let mut uneven = snapshot(&closed);
        uneven["documents"][0]["nodes"]["shadowRootType"]["value"] = json!([]);
        assert_eq!(closed_shadow_hosts(&uneven), None);
        let mut orphan = snapshot(&closed);
        orphan["documents"][0]["nodes"]["parentIndex"] = json!([-1, 0, -1]);
        assert_eq!(closed_shadow_hosts(&orphan), None);
        let mut unnamed = snapshot(&closed);
        unnamed["documents"][0]["nodes"]["backendNodeId"] = json!([10, 0, 12]);
        assert_eq!(closed_shadow_hosts(&unnamed), None);
        let many = |hosts: usize| {
            let mut nodes = Vec::new();
            for host in 0..hosts {
                nodes.push((0, None));
                nodes.push((i64::try_from(host * 2 + 1).unwrap(), Some("closed")));
            }
            closed_shadow_hosts(&snapshot(&nodes)).map(|hosts| hosts.len())
        };
        assert_eq!(many(MAX_CLOSED_HOSTS), Some(MAX_CLOSED_HOSTS));
        assert_eq!(many(MAX_CLOSED_HOSTS + 1), None);
    }
}
