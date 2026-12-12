use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::{Value, json};

use crate::control_choices::{SelectOptions, SemanticOption, valid_choice_text};
use crate::request_hold::PageWritePreview;
use crate::semantics::ReferencedName;
use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

const ACTION: &str = include_str!("dom_interaction.js");
const FACTS: &str = include_str!("control_facts.js");
const REVEAL: &str = include_str!("dom_reveal.js");
const LEGACY_CONTROL_PATTERN: &str = r"\b(?:delete|remove(?!\s+filter\b)|upload|send|submit|purchase|checkout|pay|payment|login|log\s*in|sign\s*in|sign\s*up|register|withdraw|transfer)\b";
const LEGACY_LABEL_PATTERN: &str = r"\b(?:delete|remove(?!\s+filters?\b)|upload|send|submit|purchase|checkout|pay|payment|login|log\s*in|sign\s*in|sign\s*up|register|withdraw|transfer)\b|削除|購入|注文|決済|支払|送信|申込|申し込|登録|解約|振込|送金|確定|ログイン";

fn legacy_label_policy() -> Value {
    json!({"identifier":LEGACY_CONTROL_PATTERN,"name":LEGACY_LABEL_PATTERN})
}
const MAX_TEXT: usize = 4_096;
pub(crate) const OBJECT_GROUP: &str = "adl-dom-action";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Kind {
    Click,
    Fill,
    Check,
    Select,
    Hover,
    Press,
    /// A forward Tab, which may start from or arrive at a control inside an
    /// open shadow tree or a same-origin nested document.
    Tab,
    Link,
    /// Scrolling the nearest scrollable region of any observed row.
    Scroll,
}

pub(crate) struct Proof {
    pub url: String,
    pub loader: String,
    /// The loader of the nested document that owns the control, read when the control was proved.
    pub(crate) frame_loader: Option<String>,
    pub node: u32,
    pub label: String,
    pub field_name: Option<String>,
    pub label_node: Option<u32>,
    pub uses_aria_label: bool,
    pub aria_name: Option<ReferencedName>,
    pub checked: Option<bool>,
    pub input_type: Option<String>,
    pub select: Option<SelectOptions>,
    pub(crate) target_url: Option<url::Url>,
    /// The nested document that owns the control, when it is not the main one.
    pub(crate) frame: Option<crate::semantics::FrameRef>,
    pub hints: Vec<String>,
    pub dialog: Option<String>,
    pub search_form: bool,
}

impl Proof {
    /// The URL of the document whose isolated world checks this control.
    pub(crate) fn script_url(&self) -> &str {
        self.frame.as_ref().map_or(&self.url, |frame| &frame.url)
    }

    pub(crate) fn access<'a>(&'a self, option: Option<&'a SemanticOption>) -> ControlAccess<'a> {
        ControlAccess {
            label: &self.label,
            field_name: self.field_name.as_deref(),
            option,
            hints: &self.hints,
            dialog: self.dialog.as_deref(),
            search_form: self.search_form,
        }
    }
}

pub struct ControlAccess<'a> {
    pub label: &'a str,
    pub field_name: Option<&'a str>,
    pub option: Option<&'a SemanticOption>,
    /// Attribute and label texts that can name the control, for the secret-label check.
    pub hints: &'a [String],
    /// Accessible name of the enclosing dialog, from the same proof as the label.
    pub dialog: Option<&'a str>,
    /// Whether the control belongs to a search form.
    pub search_form: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectorAction {
    Click,
    Fill,
    Check,
    Select,
    Hover,
    Press,
}

#[derive(Clone)]
pub struct SelectorRule {
    pub selector: String,
    pub actions: Vec<SelectorAction>,
}

type ControlPolicy<'a> = dyn Fn(ControlAccess<'_>) -> bool + 'a;

enum Interaction<'a> {
    Click(&'a ControlPolicy<'a>, bool),
    Fill(&'a str, &'a ControlPolicy<'a>),
    Check(bool, &'a ControlPolicy<'a>),
    Select(&'a str, &'a ControlPolicy<'a>),
}

impl Interaction<'_> {
    fn kind(&self) -> Kind {
        match self {
            Self::Click(..) => Kind::Click,
            Self::Fill(..) => Kind::Fill,
            Self::Check(..) => Kind::Check,
            Self::Select(..) => Kind::Select,
        }
    }

    fn selector_action(&self) -> SelectorAction {
        match self {
            Self::Click(..) => SelectorAction::Click,
            Self::Fill(..) => SelectorAction::Fill,
            Self::Check(..) => SelectorAction::Check,
            Self::Select(..) => SelectorAction::Select,
        }
    }
}

pub(crate) struct BoundProof {
    object: String,
    label: Value,
    reference_id: Value,
    reference_node: Value,
}

impl BoundProof {
    pub(crate) fn arguments(&self, proof: &Proof, action: &str, text: &str) -> Value {
        self.command(proof, action, json!(text), json!({"value":null}))
    }

    pub(crate) fn guarded_arguments(
        &self,
        proof: &Proof,
        action: &str,
        text: &str,
        selectors: Option<Vec<&str>>,
        verify: bool,
    ) -> Result<Value> {
        self.guarded_related_arguments(proof, action, text, selectors, verify, Value::Null)
    }

    pub(crate) fn guarded_related_arguments(
        &self,
        proof: &Proof,
        action: &str,
        text: &str,
        selectors: Option<Vec<&str>>,
        verify: bool,
        related: Value,
    ) -> Result<Value> {
        let mut arguments = self.command(proof, action, json!(text), json!({"value":related}));
        if selectors.is_some() || verify {
            let policy = if selectors.is_some() {
                legacy_label_policy()
            } else {
                Value::Null
            };
            arguments["arguments"]
                .as_array_mut()
                .ok_or(Error::Browser)?
                .extend([
                    json!({"value":selectors}),
                    json!({"value":policy}),
                    json!({"value":verify}),
                ]);
        }
        Ok(arguments)
    }

    fn command(&self, proof: &Proof, action: &str, value: Value, related: Value) -> Value {
        json!({
            "functionDeclaration": ACTION,
            "objectId": self.object,
            "arguments":[
                {"value":action},
                {"value":proof.script_url()},
                {"value":proof.label},
                {"value":proof.field_name},
                {"value":proof.uses_aria_label},
                self.label,
                {"value":value},
                {"value":self.reference_id},
                self.reference_node,
                related
            ],
            "silent":true,
            "returnByValue":true
        })
    }
}

impl Chromium {
    /// Bind a legacy allowlist once, before publishing any actionable elements.
    /// An empty list is a denial of all element mutations.
    pub fn restrict_selector_controls(&mut self, rules: Vec<SelectorRule>) -> Result<()> {
        if self.selector_controls.is_some()
            || self.semantic_refs.is_published()
            || self
                .active
                .as_ref()
                .is_none_or(|active| active.trusted_click || active.trusted_drag)
            || rules.len() > 64
            || rules.iter().any(|rule| {
                rule.selector.is_empty()
                    || rule.selector.encode_utf16().count() > 512
                    || rule.selector.contains('\0')
                    || !(1..=11).contains(&rule.actions.len())
            })
        {
            return Err(Error::InvalidInput);
        }
        self.selector_controls = Some(rules);
        Ok(())
    }

    pub(crate) fn selector_guard(&self, action: SelectorAction) -> Option<Vec<&str>> {
        self.selector_controls.as_ref().map(|rules| {
            rules
                .iter()
                .filter(|rule| rule.actions.contains(&action))
                .map(|rule| rule.selector.as_str())
                .collect()
        })
    }

    pub(crate) fn verify_pointer_selector(
        &mut self,
        parameters: Value,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let result = self.command("Runtime.callFunctionOn", parameters, until, cancel)?;
        match interaction_status(&result) {
            Ok("applied") => Ok(()),
            Ok("denied") => Err(Error::SelectorDenied),
            _ => Err(Error::Stale),
        }
    }

    pub(crate) fn check_restricted_link(
        &mut self,
        url: &str,
        node: u32,
        target: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let Some(selectors) = self.selector_guard(SelectorAction::Click) else {
            return Ok(());
        };
        let parameters = json!({
            "functionDeclaration":ACTION,
            "arguments":[
                {"value":"restricted_link"},{"value":url},{"value":""},{"value":null},{"value":false},
                {"value":null},{"value":target},{"value":null},{"value":null},{"value":null},
                {"value":selectors},{"value":legacy_label_policy()}
            ],
            "silent":true,"returnByValue":true
        });
        let world = self.command(
            "Page.createIsolatedWorld",
            json!({"frameId":self.frame,"worldName":"adl-dom-link-policy"}),
            until,
            cancel,
        )?;
        let context = world["executionContextId"].as_i64().ok_or(Error::Stale)?;
        let object = self.resolve_interaction_node(node, context, until, cancel)?;
        let mut parameters = parameters;
        parameters["objectId"] = json!(object);
        let result = self.command("Runtime.callFunctionOn", parameters, until, cancel);
        let _ = self.command(
            "Runtime.releaseObjectGroup",
            json!({"objectGroup":OBJECT_GROUP}),
            until,
            cancel,
        );
        match interaction_status(&result?)? {
            "applied" => Ok(()),
            "denied" => Err(Error::SelectorDenied),
            _ => Err(Error::Stale),
        }
    }

    pub fn click_observed_with_guard(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        self.click_observed_with_policy_guard(reference, cancel, &|_| true, can_apply)
    }

    pub fn click_observed_with_policy_guard(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.trusted_click)
        {
            return self.trusted_click(reference, cancel, allow, can_apply);
        }
        let result = self.interact(
            reference,
            Interaction::Click(allow, false),
            cancel,
            can_apply,
        );
        // A click on the submit button of a plain GET form opened a capture window (see
        // `action_hold::plan_action`): it ends here, and the submission it proved waits for the
        // caller in `take_form_navigation`.
        if self.active.as_ref().is_some_and(|active| {
            active.hold.form_gets_only() && active.write.is_some()
        }) {
            if result.is_err() {
                self.cancel_page_write();
                self.forget_form();
                return result;
            }
            return self.finish_page_write_capture(cancel).map(|_| ()).map_err(|_| {
                self.close();
                Error::InteractionUncertain
            });
        }
        result
    }

    /// Observe a same-origin write during a proved DOM click's dispatch.
    pub fn click_observed_for_page_write(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<Option<PageWritePreview>> {
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.trusted_click)
        {
            return Err(Error::Unsupported);
        }
        if let Err(error) = self.interact(
            reference,
            Interaction::Click(allow, true),
            cancel,
            can_apply,
        ) {
            self.cancel_page_write();
            self.forget_form();
            return Err(error);
        }
        self.finish_page_write_capture(cancel).map_err(|_| {
            self.close();
            Error::InteractionUncertain
        })
    }

    pub fn fill_observed_with_guard(
        &mut self,
        reference: &str,
        text: &str,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        self.fill_observed_with_policy_guard(reference, text, cancel, &|_| true, can_apply)
    }

    /// Fill after the caller's policy accepts the observed facts of the control.
    pub fn fill_observed_with_policy_guard(
        &mut self,
        reference: &str,
        text: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        if !valid_fill_text(text) {
            return Err(Error::InvalidInput);
        }
        self.interact(reference, Interaction::Fill(text, allow), cancel, can_apply)
    }

    pub fn check_observed_with_guard(
        &mut self,
        reference: &str,
        checked: bool,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        self.interact(
            reference,
            Interaction::Check(checked, allow),
            cancel,
            can_apply,
        )
    }

    pub fn select_observed_with_guard(
        &mut self,
        reference: &str,
        value: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        if !valid_select_text(value) {
            return Err(Error::InvalidInput);
        }
        self.interact(
            reference,
            Interaction::Select(value, allow),
            cancel,
            can_apply,
        )
    }

    fn interact(
        &mut self,
        reference: &str,
        interaction: Interaction<'_>,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if !self.active.as_ref().is_some_and(|active| active.javascript) {
            return Err(Error::Unsupported);
        }
        let proof = self.published_interaction(reference, interaction.kind(), until, cancel)?;
        // A control in a nested document is proved and acted on in that document's own world.
        let context =
            self.proof_world(&proof, &format!("adl-dom-{}", proof.loader), until, cancel)?;
        let result =
            self.dispatch_interaction(&proof, context, interaction, until, cancel, can_apply);
        if result == Err(Error::InteractionUncertain) {
            self.close();
        } else {
            let _ = self.command(
                "Runtime.releaseObjectGroup",
                json!({"objectGroup":OBJECT_GROUP}),
                until,
                cancel,
            );
        }
        result
    }

    fn dispatch_interaction(
        &mut self,
        proof: &Proof,
        context: i64,
        interaction: Interaction<'_>,
        until: Instant,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let bound = self.bind_dom_proof(proof, context, interaction.kind(), until, cancel)?;
        let selectors = self
            .selector_guard(interaction.selector_action())
            .map(|selectors| json!(selectors));
        let denied = if selectors.is_some() {
            Error::SelectorDenied
        } else {
            Error::Denied
        };
        let access = |option| proof.access(option);
        let contained = self
            .active
            .as_mut()
            .is_some_and(|active| active.hold.begin_action());
        let mut hold_page_write = false;
        let mut args = match interaction {
            Interaction::Click(allow, hold) => {
                if !allow(access(None)) {
                    return Err(denied);
                }
                hold_page_write = hold;
                bound.arguments(proof, "click", "")
            }
            Interaction::Fill(text, allow) => {
                if !allow(access(None)) {
                    return Err(denied);
                }
                bound.arguments(proof, "fill", text)
            }
            Interaction::Check(checked, allow) => {
                if !allow(access(None)) {
                    return Err(denied);
                }
                let input = proof.input_type.as_deref().ok_or(Error::Stale)?;
                let previous = proof.checked.ok_or(Error::Stale)?;
                bound.command(
                    proof,
                    "check",
                    json!({"checked":checked,"previous":previous,"type":input}),
                    json!({"value":null}),
                )
            }
            Interaction::Select(text, allow) => {
                let options = proof.select.as_ref().ok_or(Error::Stale)?;
                let option = options.exact(text).ok_or(Error::InvalidInput)?;
                if !allow(access(Some(&option.item))) {
                    return Err(denied);
                }
                let related = self.resolve_interaction_node(option.node, context, until, cancel)?;
                bound.command(
                    proof,
                    "select",
                    json!({"request":text,"item":option.item,"count":options.count,
                    "index":option.index,"previous":options.selected}),
                    json!({"objectId":related}),
                )
            }
        };
        if let Some(selectors) = selectors {
            let arguments = args["arguments"].as_array_mut().ok_or(Error::Unsupported)?;
            arguments.extend([
                json!({"value":selectors}),
                json!({"value":legacy_label_policy()}),
                json!({"value":true}),
            ]);
            let preview = self.command("Runtime.callFunctionOn", args.clone(), until, cancel)?;
            match interaction_status(&preview)? {
                "stale" => return Err(Error::Stale),
                "denied" => return Err(Error::SelectorDenied),
                "applied" => (),
                _ => return Err(Error::Unsupported),
            }
            *args["arguments"]
                .as_array_mut()
                .and_then(|args| args.last_mut())
                .ok_or(Error::Unsupported)? = json!({"value":false});
        }
        self.check_dom_loader(proof, until, cancel)?;
        check(until, cancel)?;
        if !can_apply() {
            return Err(Error::Cancelled);
        }
        // A page listener can turn typed text into a resource URL even long after dispatch.
        // Keep this renderer's resource network closed for the remainder of the session.
        self.active
            .as_mut()
            .ok_or(Error::Unsupported)?
            .block_resource_reads();
        self.reveal_control(&bound, proof, until, cancel)?;
        let click = interaction.kind() == Kind::Click;
        let hold_page_write =
            self.plan_action(proof, context, click, hold_page_write, contained, until, cancel)?;
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.hold.submit_click_permitted())
        {
            crate::action_hold::permit_submit_click(
                args["arguments"].as_array_mut().ok_or(Error::Unsupported)?,
            );
        }
        if hold_page_write {
            self.cancel_page_write();
            let setup = self
                .command("Runtime.enable", json!({}), until, cancel)
                .and_then(|_| self.bind_page_write_script(&mut args, context, until, cancel))
                .and_then(|script_id| {
                    self.start_page_write_capture(
                        &proof.url,
                        &proof.loader,
                        script_id,
                        until,
                        cancel,
                    )
                });
            if let Err(error) = setup {
                self.close();
                return Err(error);
            }
            self.check_dom_loader(proof, until, cancel)?;
            if !can_apply() {
                return Err(Error::Cancelled);
            }
            self.active
                .as_mut()
                .and_then(|active| active.write.as_mut())
                .ok_or(Error::Stale)?
                .arm();
        }
        self.begin_dispatch_announcements();
        let dispatched = self.command("Runtime.callFunctionOn", args, until, cancel);
        self.end_dispatch_announcements(&bound.object, until, cancel);
        let result = dispatched.map_err(|_| Error::InteractionUncertain)?;
        if hold_page_write
            && let Some(window) = self
                .active
                .as_mut()
                .and_then(|active| active.write.as_mut())
        {
            window.stop_recording();
        }
        let status = match interaction_status(&result)? {
            "stale" => return Err(Error::Stale),
            "invalid" => return Err(Error::InvalidInput),
            "unsupported" => return Err(Error::Unsupported),
            "denied" => return Err(denied),
            "applied" => Ok(()),
            "replaced" => {
                crate::warnings::note_target_replaced();
                Ok(())
            }
            "interrupted" => Err(Error::InteractionInterrupted),
            _ => return Err(Error::InteractionUncertain),
        };
        self.semantic_refs.invalidate();
        self.pending_form = None;
        self.check_dom_loader(proof, until, cancel)
            .map_err(|_| Error::InteractionUncertain)?;
        status
    }

    /// Scroll a control that is outside the viewport into view, without any page function. The
    /// action that follows proves the control again; an off-screen control is no longer stale.
    pub(crate) fn reveal_control(
        &mut self,
        bound: &BoundProof,
        proof: &Proof,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let result = self.command(
            "Runtime.callFunctionOn",
            json!({"functionDeclaration":REVEAL,"objectId":bound.object,
                "arguments":[{"value":proof.script_url()}],"silent":true,"returnByValue":true}),
            until,
            cancel,
        )?;
        match interaction_status(&result) {
            Ok("visible") => Ok(()),
            Ok("revealed") => self.check_dom_loader(proof, until, cancel),
            Ok("stale") => Err(Error::Stale),
            // A page whose own handlers threw or navigated while scrolling is not trusted further.
            _ => Err(Error::InteractionUncertain),
        }
    }

    fn bind_page_write_script(
        &mut self,
        args: &mut Value,
        context: i64,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<String> {
        // Chromium includes this script's CDP-assigned ID in the synchronous
        // initiator stack when a page listener sends a request during click().
        let compiled = self.command(
            "Runtime.compileScript",
            json!({"expression": format!("({ACTION})"), "sourceURL": "adl-dom-action.js",
                "persistScript": true, "executionContextId": context}),
            until,
            cancel,
        )?;
        let script_id = compiled["scriptId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .ok_or(Error::Unsupported)?;
        let function = self.command(
            "Runtime.runScript",
            json!({"scriptId": script_id, "executionContextId": context,
                "objectGroup": OBJECT_GROUP, "silent": true}),
            until,
            cancel,
        )?;
        let object_id = function["result"]["objectId"]
            .as_str()
            .filter(|_| {
                function.get("exceptionDetails").is_none()
                    && function["result"]["type"] == "function"
            })
            .ok_or(Error::Unsupported)?;
        args["arguments"]
            .as_array_mut()
            .ok_or(Error::Unsupported)?
            .insert(0, json!({"objectId": object_id}));
        args["functionDeclaration"] =
            json!("function(action, ...args) { return Reflect.apply(action, this, args); }");
        Ok(script_id.to_owned())
    }

    pub(crate) fn bind_dom_proof(
        &mut self,
        proof: &Proof,
        context: i64,
        kind: Kind,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<BoundProof> {
        let object = self.resolve_interaction_node(proof.node, context, until, cancel)?;
        // The dialog context was part of the observed facts; a changed live name fails closed.
        let facts = self.command(
            "Runtime.callFunctionOn",
            json!({"functionDeclaration":FACTS,"objectId":object,"arguments":[{"value":proof.dialog}],
                "silent":true,"returnByValue":true}),
            until,
            cancel,
        )?;
        if interaction_status(&facts) != Ok("applied") {
            return Err(Error::Stale);
        }
        let label_argument = if let Some(label) = proof.label_node.filter(|_| kind != Kind::Click) {
            let label = self.resolve_interaction_node(label, context, until, cancel)?;
            json!({"objectId":label})
        } else {
            json!({"value":null})
        };
        let (reference_id, reference_node) = if let Some(reference) = &proof.aria_name {
            let object = self.resolve_interaction_node(reference.node, context, until, cancel)?;
            (json!(reference.id), json!({"objectId":object}))
        } else {
            (Value::Null, json!({"value":null}))
        };
        Ok(BoundProof {
            object,
            label: label_argument,
            reference_id,
            reference_node,
        })
    }

    pub(crate) fn check_dom_loader(
        &mut self,
        proof: &Proof,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if self
            .live_dom_loader(&proof.url, until, cancel)
            .map_err(|error| {
                if error == Error::Denied {
                    Error::Stale
                } else {
                    error
                }
            })?
            != proof.loader
        {
            return Err(Error::Stale);
        }
        self.check_frame_loader(proof, until, cancel)
    }

    pub(crate) fn resolve_interaction_node(
        &mut self,
        node: u32,
        context: i64,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<String> {
        let result = self.command(
            "DOM.resolveNode",
            json!({"backendNodeId":node,"executionContextId":context,"objectGroup":OBJECT_GROUP}),
            until,
            cancel,
        )?;
        result["object"]["objectId"]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error::Stale)
    }

    pub(crate) fn confirm_select_options(
        &mut self,
        context: i64,
        node: u32,
        url: &str,
        options: &mut SelectOptions,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let object = self.resolve_interaction_node(node, context, until, cancel)?;
        let choices: Vec<_> = options
            .choices
            .iter()
            .map(|choice| json!({"index":choice.index,"item":choice.item}))
            .collect();
        let result = self.command("Runtime.callFunctionOn",json!({
            "functionDeclaration":ACTION,"objectId":object,"returnByValue":true,"silent":true,
            "arguments":[{"value":"choices"},{"value":url},{"value":null},{"value":null},
                {"value":false},{"value":null},{"value":{"count":options.count,"choices":choices}}]
        }),until,cancel)?;
        let visible = result["result"]["value"]
            .as_array()
            .filter(|values| values.len() == choices.len());
        let mut slot = 0;
        options.choices.retain(|_| {
            let admitted = visible.is_some_and(|values| values[slot].as_bool() == Some(true));
            slot += 1;
            admitted
        });
        Ok(())
    }
}

pub(crate) fn interaction_status(result: &Value) -> Result<&str> {
    if result.get("exceptionDetails").is_some() {
        return Err(Error::InteractionUncertain);
    }
    result["result"]["value"]
        .as_str()
        .ok_or(Error::InteractionUncertain)
}

pub fn valid_fill_text(text: &str) -> bool {
    text.len() <= MAX_TEXT
        && text
            .chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
}

pub fn valid_select_text(value: &str) -> bool {
    valid_choice_text(value)
}
