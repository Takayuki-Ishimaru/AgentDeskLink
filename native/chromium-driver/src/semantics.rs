use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::control_choices::{self, INLINE_OPTIONS, Listed, OptionList, SelectOptions, SemanticOption};
use crate::control_context::{ControlContext, dialog_element};
use crate::dom_interaction::{Kind as InteractionKind, OBJECT_GROUP};
use crate::semantic_url::link_destination;
use crate::snapshot::{Attributes, Document, Tree, plain, string, style_hidden, unobserved_tag};
use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

mod reading;

pub use reading::{RangeFacts, ReadingRole, ReadingRow, Step};

const MAX_ELEMENTS: usize = 128;
const MAX_LABEL: usize = 160;
const MAX_HINT: usize = 512;
const MAX_LOCATOR_ATTRIBUTE_BYTES: usize = 160;
const MAX_ASSOCIATED_LABELS: usize = 4;
const MAX_LABEL_ID_BYTES: usize = 128;
const MAX_REFERENCE_CHILDREN: usize = 128;
const MAX_OBSERVATION_BYTES: usize = 48 * 1024;
const MAX_SELECT_CONTROLS: usize = 16;
const MAX_FRAME_DOCUMENTS: usize = 8;
const MAX_FRAME_DEPTH: usize = 4;
static NEXT_REF: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticKind {
    Link,
    Button,
    Input,
    Textarea,
    Select,
    Region,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocatorRole {
    Button,
    Checkbox,
    Combobox,
    Link,
    Listbox,
    Radio,
    Region,
    Searchbox,
    Slider,
    Spinbutton,
    Switch,
    Textbox,
}

impl LocatorRole {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Button => "button",
            Self::Checkbox => "checkbox",
            Self::Combobox => "combobox",
            Self::Link => "link",
            Self::Listbox => "listbox",
            Self::Radio => "radio",
            Self::Region => "region",
            Self::Searchbox => "searchbox",
            Self::Slider => "slider",
            Self::Spinbutton => "spinbutton",
            Self::Switch => "switch",
            Self::Textbox => "textbox",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SemanticElement {
    pub reference: String,
    #[serde(skip)]
    pub depth: u64,
    #[serde(skip)]
    pub parent_reference: Option<String>,
    pub kind: SemanticKind,
    pub label: String,
    pub target_url: Option<String>,
    pub field_name: Option<String>,
    pub input_type: Option<String>,
    pub enabled: bool,
    pub can_click: bool,
    pub can_fill: bool,
    pub can_check: bool,
    pub can_select: bool,
    pub can_hover: bool,
    pub can_press: bool,
    /// A forward Tab can start from this control. It is the only key that
    /// reaches a control inside an open shadow tree, and the only action at
    /// all inside a same-origin nested document.
    #[serde(skip)]
    pub can_tab: bool,
    pub checked: Option<bool>,
    pub options: Vec<SemanticOption>,
    pub options_total: Option<usize>,
    pub selected_value: Option<String>,
    pub drag_source: bool,
    pub drop_target: bool,
    pub locator_role: Option<LocatorRole>,
    pub locator_name: Option<String>,
    pub locator_labels: Vec<String>,
    #[serde(skip)]
    pub locator_placeholder: Option<String>,
    #[serde(skip)]
    pub locator_test_id: Option<String>,
    /// Every attribute and label text that can name the control (id, name, title, placeholder,
    /// aria-label, autocomplete, associated labels), for the secret-label check.
    #[serde(skip)]
    pub hints: Vec<String>,
    /// Accessible name of the enclosing dialog, read from the DOM snapshot.
    #[serde(skip)]
    pub dialog: Option<String>,
    /// Whether the control belongs to a search form.
    #[serde(skip)]
    pub search_form: bool,
    /// Document position, to merge with reading rows.
    #[serde(skip)]
    pub order: u64,
    /// The nearest enclosing row of either kind: a control inside a table cell is listed below
    /// it in the structured view.
    #[serde(skip)]
    pub structured_parent: Option<String>,
    /// Bounds and value of a range or number input.
    pub range: Option<RangeFacts>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SemanticSnapshot {
    pub url: String,
    #[serde(skip)]
    pub document_id: String,
    pub elements: Vec<SemanticElement>,
    pub truncated: bool,
    /// Read-only structure (only when requested through `observe_structure_with_cancel`).
    pub reading: Vec<ReadingRow>,
    /// Acquisition limits: `element_limit`, `depth_limit`, `frame_unavailable`.
    pub source_limits: Vec<&'static str>,
}

/// Total and listing of a select's options as captured (the listing never affects identity).
#[derive(Clone, Eq, PartialEq)]
struct Listing {
    total: usize,
    items: Listed,
}

#[derive(Clone, Eq, PartialEq)]
struct Candidate {
    node: u32,
    depth: u64,
    parent_node: Option<u32>,
    kind: SemanticKind,
    label: String,
    target_url: Option<Url>,
    field_name: Option<String>,
    input_type: Option<String>,
    enabled: bool,
    interaction: Option<InteractionKind>,
    main_document: bool,
    frame: Option<FrameRef>,
    tab: bool,
    checked: Option<bool>,
    select: Option<SelectOptions>,
    listing: Option<Listing>,
    label_node: Option<u32>,
    uses_aria_label: bool,
    drag_source: bool,
    drop_target: bool,
    locator_role: Option<LocatorRole>,
    locator_name: Option<String>,
    locator_labels: Vec<String>,
    locator_placeholder: Option<String>,
    locator_test_id: Option<String>,
    aria_name: Option<ReferencedName>,
    hints: Vec<String>,
    dialog: Option<String>,
    search_form: bool,
}

/// A same-origin nested document: its frame and the URL its own world sees.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FrameRef {
    pub id: String,
    pub url: String,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ReferencedName {
    pub id: String,
    pub node: u32,
    pub text: String,
}

impl Candidate {
    fn supports(&self, kind: InteractionKind) -> bool {
        match kind {
            InteractionKind::Link => {
                self.main_document && self.enabled && self.target_url.is_some()
            }
            InteractionKind::Hover => {
                self.main_document
                    && !self.label.is_empty()
                    && (self.interaction == Some(InteractionKind::Click)
                        || self.enabled && self.target_url.is_some())
            }
            InteractionKind::Press => {
                self.main_document
                    && !self.label.is_empty()
                    && (matches!(
                        self.interaction,
                        Some(InteractionKind::Fill | InteractionKind::Click | InteractionKind::Select)
                    ) || self.interaction == Some(InteractionKind::Check)
                        && matches!(self.input_type.as_deref(), Some("checkbox" | "radio"))
                        || self.enabled && self.target_url.is_some())
            }
            InteractionKind::Tab => self.tab,
            // Any observed row can anchor a scroll of its nearest scrollable region.
            InteractionKind::Scroll => true,
            kind => self.interaction == Some(kind),
        }
    }

    fn view(&self, reference: String, parent_reference: Option<String>) -> SemanticElement {
        SemanticElement {
            reference,
            depth: self.depth,
            parent_reference,
            kind: self.kind,
            label: self.label.clone(),
            // A link inside a nested document is only a Tab endpoint: it is never followed.
            target_url: self
                .target_url
                .as_ref()
                .filter(|_| self.frame.is_none())
                .map(Url::to_string),
            field_name: self.field_name.clone(),
            input_type: self.input_type.clone(),
            enabled: self.enabled,
            can_click: self.interaction == Some(InteractionKind::Click),
            can_fill: self.interaction == Some(InteractionKind::Fill),
            can_check: self.interaction == Some(InteractionKind::Check),
            can_select: self.interaction == Some(InteractionKind::Select),
            can_hover: self.supports(InteractionKind::Hover),
            can_press: self.supports(InteractionKind::Press),
            can_tab: self.supports(InteractionKind::Tab),
            checked: self.checked,
            options: self
                .select
                .as_ref()
                .map(|select| {
                    select
                        .choices
                        .iter()
                        .take(INLINE_OPTIONS)
                        .map(|choice| SemanticOption {
                            selected: select.selected == Some(choice.index),
                            ..choice.item.clone()
                        })
                        .collect()
                })
                .unwrap_or_default(),
            options_total: self.listing.as_ref().map(|listing| listing.total),
            selected_value: self.listing.as_ref().and_then(|listing| {
                listing
                    .items
                    .0
                    .iter()
                    .find(|item| item.selected)
                    .map(|item| item.value.clone())
            }),
            drag_source: self.drag_source,
            drop_target: self.drop_target,
            locator_role: self.locator_role,
            locator_name: self.locator_name.clone(),
            locator_labels: self.locator_labels.clone(),
            locator_placeholder: self.locator_placeholder.clone(),
            locator_test_id: self.locator_test_id.clone(),
            hints: self.hints.clone(),
            dialog: self.dialog.clone(),
            search_form: self.search_form,
            order: 0,
            structured_parent: None,
            range: None,
        }
    }
}

/// What a control row carries beside its identity: facts that never change a reference.
#[derive(Clone, Default)]
struct Extra {
    order: u64,
    reading_parent: Option<u32>,
    range: Option<RangeFacts>,
}

struct Selection {
    rows: Vec<Candidate>,
    /// One per row.
    extras: Vec<Extra>,
    reading: Vec<ReadingRow>,
    limits: BTreeSet<&'static str>,
    truncated: bool,
}

#[derive(Default)]
pub(crate) struct References {
    document: Option<(String, String)>,
    rows: BTreeMap<String, Candidate>,
    /// Reading rows keep their reference while the document stays, keyed by node and role.
    reading: BTreeMap<(u32, ReadingRole), String>,
    published: bool,
}

impl References {
    pub(crate) fn is_published(&self) -> bool {
        self.published
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn invalidate(&mut self) {
        // Keep unchanged identities available for the next complete reproof.
        // No previous proof is authoritative before that observation.
        self.published = false;
    }

    fn published_document(&self) -> Result<(String, String)> {
        if !self.published {
            return Err(Error::Stale);
        }
        self.document.clone().ok_or(Error::Stale)
    }

    fn update(&mut self, url: String, loader: String, selection: Selection) -> SemanticSnapshot {
        let document = (url, loader);
        if self.document.as_ref() != Some(&document) {
            self.clear();
        }
        let mut rows = BTreeMap::new();
        let mut observed = BTreeMap::<u32, String>::new();
        let mut orders = BTreeMap::<u32, u64>::new();
        // Reading rows first: their references never depend on a control, and a control's
        // structured parent may be one of them.
        let mut reading_refs = BTreeMap::new();
        let mut reading_by_node = BTreeMap::<u32, (String, u64)>::new();
        let mut reading = selection.reading;
        for row in &mut reading {
            let key = (row.node, row.role);
            let reference = self
                .reading
                .get(&key)
                .cloned()
                .unwrap_or_else(|| format!("rd-{:x}", NEXT_REF.fetch_add(1, Ordering::Relaxed)));
            row.reference = reference.clone();
            row.parent_reference = row
                .parent_node
                .and_then(|node| reading_by_node.get(&node))
                .map(|(reference, _)| reference.clone());
            // A row that shares its node with a more specific one never becomes its parent.
            if row.role != ReadingRole::Text {
                reading_by_node.entry(row.node).or_insert((reference.clone(), row.order));
            }
            reading_refs.insert(key, reference);
        }
        let mut elements = Vec::with_capacity(selection.rows.len());
        for (candidate, extra) in selection.rows.into_iter().zip(selection.extras) {
            let reference = self
                .rows
                .iter()
                .find_map(|(reference, old)| (old == &candidate).then(|| reference.clone()))
                .unwrap_or_else(|| format!("sem-{:x}", NEXT_REF.fetch_add(1, Ordering::Relaxed)));
            let parent = candidate.parent_node.and_then(|node| observed.get(&node).cloned());
            let mut element = candidate.view(reference.clone(), parent.clone());
            element.order = extra.order;
            element.range = extra.range;
            // The nearer of the control parent and the reading parent is the structured parent.
            let reading_parent = extra
                .reading_parent
                .and_then(|node| reading_by_node.get(&node).cloned());
            let control_parent = candidate
                .parent_node
                .and_then(|node| orders.get(&node).copied())
                .zip(parent);
            element.structured_parent = match (reading_parent, control_parent) {
                (Some((reading, reading_order)), Some((control_order, control))) => {
                    Some(if reading_order > control_order { reading } else { control })
                }
                (Some((reading, _)), None) => Some(reading),
                (None, Some((_, control))) => Some(control),
                (None, None) => None,
            };
            elements.push(element);
            observed.insert(candidate.node, reference.clone());
            orders.insert(candidate.node, extra.order);
            rows.insert(reference, candidate);
        }
        let (url, document_id) = document.clone();
        self.document = Some(document);
        self.rows = rows;
        self.reading = reading_refs;
        self.published = true;
        let mut source_limits: Vec<&'static str> = selection.limits.into_iter().collect();
        if selection.truncated && !source_limits.contains(&"element_limit") {
            source_limits.insert(0, "element_limit");
        }
        SemanticSnapshot {
            url,
            document_id,
            elements,
            truncated: selection.truncated,
            reading,
            source_limits,
        }
    }

    fn peek(&self, url: String, loader: &str, selection: Selection) -> SemanticSnapshot {
        let same_document = self.published && self
            .document
            .as_ref()
            .is_some_and(|(document, current)| document == &url && current == loader);
        let elements = selection
            .rows
            .iter()
            .map(|candidate| {
                let reference = if same_document {
                    self.rows
                        .iter()
                        .find_map(|(reference, old)| {
                            (old.node == candidate.node && old.kind == candidate.kind)
                                .then_some(reference)
                        })
                        .cloned()
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                candidate.view(reference, None)
            })
            .collect();
        SemanticSnapshot {
            url,
            document_id: loader.to_owned(),
            elements,
            truncated: selection.truncated,
            reading: Vec::new(),
            source_limits: Vec::new(),
        }
    }
}

impl Chromium {
    pub(crate) fn published_drag(
        &mut self,
        source: &str,
        target: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<crate::drag::Proof> {
        let (url, loader) = self.semantic_refs.published_document()?;
        let source = self
            .semantic_refs
            .rows
            .get(source)
            .cloned()
            .ok_or(Error::Stale)?;
        let target = self
            .semantic_refs
            .rows
            .get(target)
            .cloned()
            .ok_or(Error::Stale)?;
        if !source.drag_source || !target.drop_target || source.node == target.node {
            return Err(Error::Unsupported);
        }
        let (current_loader, selection) = self.semantic_selection(&url, true, until, cancel)?;
        if loader != current_loader
            || !selection.rows.contains(&source)
            || !selection.rows.contains(&target)
        {
            return Err(Error::Stale);
        }
        Ok(crate::drag::Proof {
            url,
            loader,
            source_node: source.node,
            source_label: source.label,
            target_node: target.node,
            target_label: target.label,
        })
    }

    pub(crate) fn published_interaction(
        &mut self,
        reference: &str,
        kind: crate::dom_interaction::Kind,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<crate::dom_interaction::Proof> {
        let (url, loader) = self.semantic_refs.published_document()?;
        let candidate = self
            .semantic_refs
            .rows
            .get(reference)
            .cloned()
            .ok_or(Error::Stale)?;
        if !candidate.supports(kind) {
            return Err(Error::Unsupported);
        }
        if self.current.as_ref().map(|(url, _)| url) != Some(&url) {
            return Err(Error::Stale);
        }
        let (fresh_loader, selection) = self
            .semantic_selection(&url, true, until, cancel)
            .map_err(|error| {
                if error == Error::Denied {
                    Error::Stale
                } else {
                    error
                }
            })?;
        if fresh_loader != loader || !selection.rows.contains(&candidate) {
            return Err(Error::Stale);
        }
        let frame_loader = match &candidate.frame {
            Some(frame) => Some(self.nested_frame_loader(frame, until, cancel)?),
            None => None,
        };
        Ok(crate::dom_interaction::Proof {
            url,
            loader,
            frame_loader,
            node: candidate.node,
            label: candidate.label,
            field_name: candidate.field_name,
            label_node: candidate.label_node,
            uses_aria_label: candidate.uses_aria_label,
            aria_name: candidate.aria_name,
            checked: candidate.checked,
            input_type: candidate.input_type,
            select: candidate.select,
            target_url: candidate.target_url,
            frame: candidate.frame,
            hints: candidate.hints,
            dialog: candidate.dialog,
            search_form: candidate.search_form,
        })
    }

    /// Read the whole option list of a published select from a fresh capture of the same document.
    pub fn read_options_with_cancel(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
    ) -> Result<OptionList> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        let (url, loader) = self.semantic_refs.published_document()?;
        let candidate = self
            .semantic_refs
            .rows
            .get(reference)
            .cloned()
            .ok_or(Error::Stale)?;
        if candidate.listing.is_none() {
            return Err(Error::Unsupported);
        }
        if self.current.as_ref().map(|(url, _)| url) != Some(&url) {
            return Err(Error::Stale);
        }
        let (fresh_loader, selection) = self
            .semantic_selection(&url, true, until, cancel)
            .map_err(|error| {
                if error == Error::Denied {
                    Error::Stale
                } else {
                    error
                }
            })?;
        if fresh_loader != loader {
            return Err(Error::Stale);
        }
        let fresh = selection
            .rows
            .iter()
            .find(|row| row.node == candidate.node && row.kind == candidate.kind)
            .ok_or(Error::Stale)?;
        let listing = fresh.listing.as_ref().ok_or(Error::Stale)?;
        Ok(OptionList {
            label: fresh.label.clone(),
            total: listing.total,
            source_limited: listing.total > listing.items.0.len(),
            items: listing.items.0.clone(),
        })
    }

    pub(crate) fn published_reference_for_node(&self, node: u32) -> Option<String> {
        if !self.semantic_refs.is_published() {
            return None;
        }
        self.semantic_refs
            .rows
            .iter()
            .find_map(|(reference, candidate)| (candidate.node == node).then(|| reference.clone()))
    }

    pub fn observe_semantics_with_cancel(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<SemanticSnapshot> {
        self.publish_semantics(false, false, cancel)
    }

    /// The semantic snapshot plus the read-only structure of the page (headings, paragraphs,
    /// tables, lists, images, editors, range widgets). Controls keep exactly the references
    /// `observe_semantics_with_cancel` would publish.
    pub fn observe_structure_with_cancel(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<SemanticSnapshot> {
        self.publish_semantics(false, true, cancel)
    }

    /// Include visible disabled elements so a locator cannot silently skip an ambiguous match.
    pub fn observe_locator_candidates_with_cancel(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<SemanticSnapshot> {
        self.publish_semantics(true, false, cancel)
    }

    fn publish_semantics(
        &mut self,
        include_disabled: bool,
        structure: bool,
        cancel: &AtomicBool,
    ) -> Result<SemanticSnapshot> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        let url = self.current.as_ref().ok_or(Error::Browser)?.0.clone();
        self.structure_request = structure;
        let (loader, selection) = self.semantic_selection(&url, include_disabled, until, cancel)?;
        Ok(self.semantic_refs.update(url, loader, selection))
    }

    /// Read the current semantic state without issuing or replacing any action reference.
    pub fn peek_semantics_until(
        &mut self,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<SemanticSnapshot> {
        check(until, cancel)?;
        let url = self.current.as_ref().ok_or(Error::Browser)?.0.clone();
        let (loader, selection) = self.semantic_selection(&url, true, until, cancel)?;
        Ok(self.semantic_refs.peek(url, &loader, selection))
    }

    /// The loader and backend node of a published control: its identity across observations of one document.
    pub(crate) fn published_node(&self, reference: &str) -> Option<(String, u32)> {
        let (_, loader) = self.semantic_refs.published_document().ok()?;
        let row = self.semantic_refs.rows.get(reference)?;
        Some((loader, row.node))
    }

    /// Whether Enter or Space at this published control activates it (a button, a link, a
    /// checkbox, a select) instead of acting in a text field. A control that is not published
    /// counts as activated, which is the stricter judgement for its caller.
    pub fn press_activates(&self, reference: &str) -> bool {
        self.semantic_refs
            .rows
            .get(reference)
            .is_none_or(|row| row.interaction != Some(InteractionKind::Fill))
    }

    pub fn is_restricted_link(&self, reference: &str) -> bool {
        self.selector_controls.is_some()
            && self
                .semantic_refs
                .rows
                .get(reference)
                .is_some_and(|row| row.target_url.is_some())
    }

    pub fn navigate_target_with_cancel(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.navigate_target_with_guard(reference, cancel, &|| true)
    }

    pub fn navigate_target_with_guard(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        let (url, loader) = self.semantic_refs.published_document()?;
        let candidate = self
            .semantic_refs
            .rows
            .get(reference)
            .cloned()
            .ok_or(Error::Stale)?;
        let target = candidate
            .target_url
            .as_ref()
            .filter(|_| candidate.frame.is_none())
            .ok_or(Error::Unsupported)?;
        if self.current.as_ref().map(|(url, _)| url) != Some(&url) {
            return Err(Error::Stale);
        }
        let (fresh_loader, selection) = self
            .semantic_selection(&url, false, until, cancel)
            .map_err(|error| {
                if error == Error::Denied {
                    Error::Stale
                } else {
                    error
                }
            })?;
        if fresh_loader != loader || !selection.rows.contains(&candidate) {
            return Err(Error::Stale);
        }
        self.check_restricted_link(&url, candidate.node, target.as_str(), until, cancel)?;
        if self.selector_controls.is_some() && self.live_dom_loader(&url, until, cancel)? != loader
        {
            return Err(Error::Stale);
        }
        check(until, cancel)?;
        if !can_apply() {
            return Err(Error::Cancelled);
        }
        self.navigate_document(target.as_str(), true, cancel)
            .map_err(|error| {
                if error == Error::Stale {
                    Error::Browser
                } else {
                    error
                }
            })
    }

    fn semantic_selection(
        &mut self,
        url: &str,
        polling: bool,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<(String, Selection)> {
        self.semantic_selection_at(url, polling, None, until, cancel)
            .map(|(loader, selection, _)| (loader, selection))
    }

    /// A fresh selection. With `hit` (a frame and a backend node), also the ancestry of that node
    /// within the same capture: the proof that ties a point on the screen to an observed control.
    fn semantic_selection_at(
        &mut self,
        url: &str,
        polling: bool,
        hit: Option<(&str, u32)>,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<(String, Selection, Option<Vec<u32>>)> {
        let structure = std::mem::take(&mut self.structure_request);
        let (loader, capture) = self.capture_live_dom(url, !polling, until, cancel)?;
        let ancestry = match hit {
            Some((frame, node)) => Tree::deserialize(&capture)
                .map_err(|_| Error::Browser)?
                .ancestry(frame, node),
            None => None,
        };
        let trusted_drag = self
            .active
            .as_ref()
            .is_some_and(|active| active.trusted_drag);
        let _submit = crate::action_hold::PublishSubmit::scope(
            self.active
                .as_ref()
                .is_some_and(|active| active.hold.form_attempts()),
        );
        let mut selection = collect(
            capture,
            url,
            &self.frame,
            polling,
            trusted_drag,
            self.selector_controls.is_some(),
            structure,
        )?;
        self.prune_unprovable_frames(&mut selection, until, cancel)?;
        self.check_option_visibility(&mut selection, url, &loader, until, cancel)?;
        if self.live_dom_loader(url, until, cancel)? != loader {
            return Err(Error::Stale);
        }
        check(until, cancel)?;
        Ok((loader, selection, ancestry))
    }

    /// The published control that draws the point (viewport CSS pixels of the main frame). The
    /// browser's own hit test names the node under the point, a fresh capture of the same document
    /// ties it to an observed row through its ancestors, and the row must be the very control that
    /// was published. A point on anything else (an overlay, a protected region, a canvas, a frame
    /// that cannot be observed) names nothing.
    pub fn observed_at_point(&mut self, x: f64, y: f64, cancel: &AtomicBool) -> Result<String> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if !x.is_finite() || !y.is_finite() || !(0.0..=16_384.0).contains(&x) || !(0.0..=16_384.0).contains(&y) {
            return Err(Error::InvalidInput);
        }
        let (url, loader) = self.semantic_refs.published_document()?;
        if self.current.as_ref().map(|(url, _)| url) != Some(&url) {
            return Err(Error::Stale);
        }
        // The browser's hit test takes document coordinates; the point is in the viewport.
        let metrics = self.command("Page.getLayoutMetrics", json!({}), until, cancel)?;
        let offset = |key: &str| metrics["cssVisualViewport"][key].as_f64().filter(|value| value.is_finite());
        let (Some(scroll_x), Some(scroll_y)) = (offset("pageX"), offset("pageY")) else {
            return Err(Error::Browser);
        };
        let located = self.command(
            "DOM.getNodeForLocation",
            json!({"x":(x + scroll_x).floor() as i64,"y":(y + scroll_y).floor() as i64,
                "includeUserAgentShadowDOM":false,"ignorePointerEventsNone":false}),
            until,
            cancel,
        )
        // A point outside the page has no node: the browser answers with a protocol error.
        .map_err(|error| if error == Error::Browser { Error::Stale } else { error })?;
        let node = located["backendNodeId"].as_u64().and_then(|id| u32::try_from(id).ok());
        let frame = located["frameId"].as_str().map(str::to_owned);
        let (Some(node), Some(frame)) = (node, frame) else {
            return Err(Error::Stale);
        };
        let (fresh_loader, selection, ancestry) = self
            .semantic_selection_at(&url, true, Some((&frame, node)), until, cancel)
            .map_err(|error| if error == Error::Denied { Error::Stale } else { error })?;
        if fresh_loader != loader {
            return Err(Error::Stale);
        }
        // A frame the capture does not hold is another process or origin: nothing there is observed.
        let ancestry = ancestry.ok_or(Error::Stale)?;
        let row = ancestry
            .iter()
            .find_map(|id| selection.rows.iter().find(|row| row.node == *id))
            .ok_or(Error::Stale)?;
        self.semantic_refs
            .rows
            .iter()
            .find_map(|(reference, published)| (published == row).then(|| reference.clone()))
            .ok_or(Error::Stale)
    }

    /// A control of a nested document stays observed only while the browser's frame tree shows its
    /// frame as a same-origin descendant of the page (a sandboxed or navigated frame is not).
    fn prune_unprovable_frames(
        &mut self,
        selection: &mut Selection,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if selection.rows.iter().all(|row| row.frame.is_none()) {
            return Ok(());
        }
        let tree = self.command("Page.getFrameTree", json!({}), until, cancel)?;
        let main = self.frame.clone();
        let keep: Vec<bool> = selection
            .rows
            .iter()
            .map(|row| {
                row.frame
                    .as_ref()
                    .is_none_or(|frame| crate::frame_proof::nested_loader(&tree, &main, frame).is_ok())
            })
            .collect();
        if keep.iter().all(|keep| *keep) {
            return Ok(());
        }
        let mut next = keep.iter();
        selection.rows.retain(|_| *next.next().unwrap_or(&true));
        let mut next = keep.iter();
        selection.extras.retain(|_| *next.next().unwrap_or(&true));
        selection.limits.insert("frame_unavailable");
        Ok(())
    }

    fn check_option_visibility(
        &mut self,
        selection: &mut Selection,
        url: &str,
        loader: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        // One isolated world per document that holds a select: the main one and each nested one.
        let mut worlds: Vec<(String, i64)> = Vec::new();
        let enabled = self.active.as_ref().is_some_and(|active| active.javascript);
        let result = (|| -> Result<()> {
            for (index, row) in selection
                .rows
                .iter_mut()
                .filter(|row| row.select.is_some())
                .enumerate()
            {
                let mut options = row.select.take().ok_or(Error::Browser)?;
                if enabled && index < MAX_SELECT_CONTROLS {
                    let (frame_id, script_url) = match &row.frame {
                        Some(frame) => (frame.id.clone(), frame.url.clone()),
                        None => (self.frame.clone(), url.to_owned()),
                    };
                    let world = match worlds.iter().find(|(id, _)| *id == frame_id) {
                        Some((_, world)) => *world,
                        None => {
                            let world = self.command(
                                "Page.createIsolatedWorld",
                                json!({
                                    "frameId":frame_id,"worldName":format!("adl-dom-{loader}")
                                }),
                                until,
                                cancel,
                            )?;
                            let world = world["executionContextId"].as_i64().ok_or(Error::Stale)?;
                            worlds.push((frame_id, world));
                            world
                        }
                    };
                    self.confirm_select_options(world, row.node, &script_url, &mut options, until, cancel)?;
                    if options.usable() {
                        row.select = Some(options);
                    }
                }
                if row.select.is_none() {
                    row.interaction = None;
                    row.tab = false;
                }
            }
            Ok(())
        })();
        if !worlds.is_empty() {
            let _ = self.command(
                "Runtime.releaseObjectGroup",
                json!({"objectGroup":OBJECT_GROUP}),
                until,
                cancel,
            );
        }
        result
    }
}

#[derive(Clone, Copy, Default)]
struct Rendered<'source> {
    hidden: bool,
    box_present: bool,
    pointer_disabled: bool,
    text: Option<&'source str>,
    /// Displays as a block (not inline, contents or none).
    block: bool,
    /// White space is kept (pre, pre-wrap, pre-line, break-spaces).
    preserve: bool,
}

fn rendered<'source>(doc: &Document, strings: &'source [String]) -> Result<Vec<Rendered<'source>>> {
    let mut items = vec![Rendered::default(); doc.nodes.node_type.len()];
    let layout = &doc.layout;
    for (((&index, styles), bounds), &text) in layout
        .node_index
        .iter()
        .zip(&layout.styles)
        .zip(&layout.bounds)
        .zip(&layout.text)
    {
        let item = &mut items[index];
        item.hidden |= style_hidden(styles, strings)?;
        item.pointer_disabled |=
            styles.get(4).and_then(|&value| string(strings, value)) == Some("none");
        if let Some(display) = styles.first().and_then(|&value| string(strings, value)) {
            item.block |= !display.is_empty()
                && !display.starts_with("inline")
                && !matches!(display, "contents" | "none" | "ruby" | "ruby-text");
        }
        item.preserve |= matches!(
            styles.get(5).and_then(|&value| string(strings, value)),
            Some("pre" | "pre-wrap" | "pre-line" | "break-spaces")
        );
        if bounds.iter().all(|value| value.is_finite()) && bounds[2] > 0.0 && bounds[3] > 0.0 {
            item.box_present = true;
            if item.text.is_none() {
                item.text = string(strings, text);
            }
        }
    }
    Ok(items)
}

#[derive(Clone, Copy)]
struct Node<'source> {
    name: &'source str,
    attrs: Attributes<'source>,
    masked: bool,
    disabled: bool,
    /// In a shadow tree, and in or below a closed one. The snapshot is the
    /// flat tree: a shadow tree's nodes replace the host's children and name
    /// the type of their own root.
    shadow: bool,
    sealed: bool,
    form: Option<usize>,
    label: Option<usize>,
    dialog: Option<usize>,
}

#[derive(Clone, Copy)]
struct Flags {
    include_disabled: bool,
    trusted_drag: bool,
    restricted_controls: bool,
    structure: bool,
}

#[derive(Default)]
struct Output {
    rows: Vec<Candidate>,
    extras: Vec<Extra>,
    reading: Vec<ReadingRow>,
    limits: BTreeSet<&'static str>,
    used_node_ids: BTreeSet<u32>,
    bytes: usize,
    truncated: bool,
}

#[derive(Default)]
struct LabelText {
    text: String,
    clipped: bool,
}

impl LabelText {
    fn append(&mut self, value: &str) {
        let separator = usize::from(!self.text.is_empty());
        let remaining = MAX_LABEL.saturating_sub(self.text.chars().count() + separator);
        let addition = plain(value, remaining + 1);
        if addition.is_empty() {
            return;
        }
        self.clipped |= addition.chars().count() > remaining;
        if remaining == 0 {
            return;
        }
        if separator != 0 {
            self.text.push(' ');
        }
        self.text.extend(addition.chars().take(remaining));
    }

    fn complete(&self) -> Option<&str> {
        (!self.clipped && !self.text.is_empty()).then_some(self.text.as_str())
    }
}

fn collect(
    capture: Value,
    url: &str,
    frame: &str,
    include_disabled: bool,
    trusted_drag: bool,
    restricted_controls: bool,
    structure: bool,
) -> Result<Selection> {
    let tree = Tree::parse(capture)?;
    let doc = tree.document(url)?;
    if doc.frame_id.and_then(|id| string(&tree.strings, id)) != Some(frame) {
        return Err(Error::Denied);
    }
    let document_url = crate::scope::parse(url)?;
    let flags = Flags {
        include_disabled,
        trusted_drag,
        restricted_controls,
        structure,
    };
    let mut output = Output::default();
    let mut pending: VecDeque<(usize, usize, Option<String>)> =
        collect_document(&tree, doc, &document_url, None, None, flags, &mut output)?
            .into_iter()
            .map(|slot| (slot.document, 1, slot.dialog))
            .collect();
    // Same-origin nested documents (about:srcdoc, about:blank and, in a
    // scripted session, same-origin http(s) documents that the scoped proxy
    // served) contribute their controls with the same proofs as the main
    // document. Every other frame is unavailable and fails closed.
    let mut visited = BTreeSet::new();
    while let Some((index, depth, inherited)) = pending.pop_front() {
        if output.truncated {
            break;
        }
        if visited.len() == MAX_FRAME_DOCUMENTS {
            output.limits.insert("frame_limit");
            break;
        }
        let Some((nested, frame, nested_url)) = tree.nested_document(index) else {
            output.limits.insert("frame_unavailable");
            continue;
        };
        if !visited.insert(index) {
            continue;
        }
        if !frame_document_admitted(nested_url, &document_url) {
            output.limits.insert("frame_unavailable");
            continue;
        }
        let scope = FrameRef {
            id: frame.to_owned(),
            url: nested_url.to_owned(),
        };
        let mark = output.rows.len();
        match collect_document(&tree, nested, &document_url, Some(scope), inherited, flags, &mut output) {
            Ok(inner) if depth < MAX_FRAME_DEPTH => {
                pending.extend(inner.into_iter().map(|slot| (slot.document, depth + 1, slot.dialog)));
            }
            Ok(_) => {}
            Err(_) => {
                output.rows.truncate(mark);
                output.extras.truncate(mark);
            }
        }
    }
    Ok(Selection {
        rows: output.rows,
        extras: output.extras,
        reading: output.reading,
        limits: output.limits,
        truncated: output.truncated,
    })
}

/// A nested document the driver may observe: an inline one, or a document of the page's own origin.
fn frame_document_admitted(url: &str, document: &Url) -> bool {
    if matches!(url, "about:srcdoc" | "about:blank") {
        return true;
    }
    crate::scope::parse(url).is_ok_and(|nested| {
        matches!(nested.scheme(), "http" | "https") && nested.origin() == document.origin()
    })
}

/// A rendered nested document and the accessible name of the dialog that holds its frame element.
struct FrameSlot {
    document: usize,
    dialog: Option<String>,
}

/// Collect one document's rows and return the nested documents of its
/// rendered frames. `inherited` is the dialog of the frame element that holds this document.
fn collect_document(
    tree: &Tree,
    doc: &Document,
    document_url: &Url,
    frame: Option<FrameRef>,
    inherited: Option<String>,
    flags: Flags,
    output: &mut Output,
) -> Result<Vec<FrameSlot>> {
    let Flags {
        include_disabled,
        trusted_drag,
        restricted_controls,
        structure,
    } = flags;
    let base = doc
        .base_url
        .and_then(|index| string(&tree.strings, index))
        .and_then(|base| crate::scope::parse(base).ok())
        .filter(|base| base.origin() == document_url.origin());
    let nodes = &doc.nodes;
    if nodes.backend_node_id.len() != nodes.node_type.len() {
        return Err(Error::Browser);
    }
    let rendered = rendered(doc, &tree.strings)?;
    let mut controls = control_choices::inspect(doc, &tree.strings)?;
    let mut records: Vec<Node<'_>> = Vec::with_capacity(nodes.node_type.len());
    let mut labels = BTreeMap::<usize, LabelText>::new();
    let mut ids = BTreeMap::<&str, Option<usize>>::new();
    let mut implicit_labels = BTreeMap::<usize, usize>::new();
    let mut plain_references = BTreeMap::<usize, (usize, Option<LabelText>)>::new();
    let mut base_target_other = false;
    let shadow_trees: BTreeMap<usize, bool> = nodes
        .shadow_root_type
        .index
        .iter()
        .zip(&nodes.shadow_root_type.value)
        .map(|(index, kind)| (*index, string(&tree.strings, *kind) == Some("open")))
        .collect();
    let nested: BTreeMap<usize, i64> = nodes
        .content_document_index
        .index
        .iter()
        .copied()
        .zip(nodes.content_document_index.value.iter().copied())
        .collect();
    let mut frames: Vec<(usize, Option<usize>)> = Vec::new();
    for (index, display) in rendered.iter().enumerate() {
        let name = string(&tree.strings, nodes.node_name[index]).ok_or(Error::Browser)?;
        let attrs = Attributes::new(&nodes.attributes[index], &tree.strings)?;
        let parent_index = nodes.parent(index)?;
        let parent = parent_index.map(|parent| records[parent]);
        let masked = parent.is_some_and(|node| node.masked)
            || display.hidden
            || attrs.protected()
            || unobserved_tag(name)
            || matches!(name, "OPTION" | "OPTGROUP" | "svg" | "math")
            || nodes.node_type[index] == 11;
        let open_tree = shadow_trees.get(&index).copied();
        let sealed = open_tree == Some(false) || parent.is_some_and(|node| node.sealed);
        if name.eq_ignore_ascii_case("iframe")
            && !sealed
            && !parent.is_some_and(|node| node.masked)
            && !display.hidden
            && !attrs.protected()
            && display.box_present
        {
            // A sandbox that does not keep the origin makes an opaque document: no page script can
            // reach it, so nothing in it is observed.
            let opaque = attrs.get("sandbox").is_some_and(|tokens| {
                !tokens
                    .split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("allow-same-origin"))
            });
            match nested
                .get(&index)
                .and_then(|document| usize::try_from(*document).ok())
                .filter(|_| !opaque)
            {
                Some(document) => frames.push((
                    document,
                    parent_index.and_then(|parent| {
                        if dialog_element(records[parent].name, records[parent].attrs) {
                            Some(parent)
                        } else {
                            records[parent].dialog
                        }
                    }),
                )),
                // Rendered, but another process or origin draws it.
                None => {
                    output.limits.insert("frame_unavailable");
                }
            }
        }
        let disabled = parent.is_some_and(|node| node.disabled)
            || attrs
                .get("aria-disabled")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
            || (matches!(
                name,
                "A" | "BUTTON" | "INPUT" | "SELECT" | "TEXTAREA" | "FIELDSET"
            ) && attrs.get("disabled").is_some());
        let form = if name == "FORM" {
            Some(index)
        } else {
            parent.and_then(|node| node.form)
        };
        if labelable(name, attrs)
            && let Some(owner) = parent.and_then(|node| node.label)
            && records[owner].name == "LABEL"
            && records[owner].attrs.get("for").is_none()
        {
            implicit_labels.entry(owner).or_insert(index);
        }
        let label = if matches!(name, "A" | "BUTTON" | "LABEL")
            || (trusted_drag && drag_markers(name, attrs) != (false, false))
        {
            Some(index)
        } else if matches!(name, "INPUT" | "SELECT" | "TEXTAREA") {
            None
        } else {
            parent.and_then(|node| node.label)
        };
        if let Some(id) = attrs.get("id").filter(|id| !id.is_empty()) {
            ids.entry(id)
                .and_modify(|node| *node = None)
                .or_insert(Some(index));
            if id.len() <= MAX_LABEL_ID_BYTES
                && !masked
                && display.box_present
                && matches!(name, "SPAN" | "DIV" | "LABEL" | "P")
                && attrs.get("aria-label").is_none()
                && attrs.get("aria-labelledby").is_none()
            {
                plain_references.insert(index, (0, Some(LabelText::default())));
            }
        }
        if let Some((count, label)) =
            parent_index.and_then(|parent| plain_references.get_mut(&parent))
        {
            *count += 1;
            match nodes.node_type[index] {
                _ if *count > MAX_REFERENCE_CHILDREN => *label = None,
                3 if !masked => {
                    if let Some(text) = display.text {
                        if let Some(label) = label.as_mut() {
                            label.append(text);
                        }
                    } else if string(&tree.strings, nodes.node_value[index])
                        .is_some_and(|text| !text.trim().is_empty())
                    {
                        *label = None;
                    }
                }
                8 => {}
                _ => *label = None,
            }
        }
        if name == "BASE" {
            base_target_other |= !self_target(attrs.get("target"), false);
        }
        if !masked
            && (include_disabled || !disabled)
            && nodes.node_type[index] == 3
            && let (Some(label), Some(text)) = (label, display.text)
        {
            labels.entry(label).or_default().append(text);
        }
        let dialog = parent_index.and_then(|parent| {
            if dialog_element(records[parent].name, records[parent].attrs) {
                Some(parent)
            } else {
                records[parent].dialog
            }
        });
        records.push(Node {
            name,
            attrs,
            masked,
            disabled,
            shadow: open_tree.is_some(),
            sealed,
            form,
            label,
            dialog,
        });
    }

    let mut field_labels = BTreeMap::<usize, Vec<(usize, Option<&LabelText>)>>::new();
    for (index, node) in records
        .iter()
        .enumerate()
        .filter(|(_, node)| node.name == "LABEL")
    {
        let field = match node.attrs.get("for") {
            Some(id) => ids.get(id).copied().flatten(),
            None => implicit_labels.get(&index).copied(),
        };
        if let Some(field) =
            field.filter(|&field| labelable(records[field].name, records[field].attrs))
        {
            let associated = field_labels.entry(field).or_default();
            if associated.len() <= MAX_ASSOCIATED_LABELS {
                associated.push((index, labels.get(&index)));
            }
        }
    }
    let protected: Vec<bool> = records.iter().map(|node| node.masked).collect();
    let mut context = ControlContext::new(nodes, &tree.strings, &protected)?;
    let found = if structure && frame.is_none() {
        let found = reading::collect(&tree.strings, doc, &rendered, &records)?;
        output.limits.extend(found.limits.iter().copied());
        Some(found)
    } else {
        None
    };
    let input_values: BTreeMap<usize, &str> = nodes
        .input_value
        .index
        .iter()
        .zip(&nodes.input_value.value)
        .filter_map(|(index, value)| Some((*index, string(&tree.strings, *value)?)))
        .collect();
    for (index, (node, display)) in records.iter().zip(&rendered).enumerate() {
        let enabled = !node.disabled && !display.pointer_disabled;
        if node.masked || !display.box_present || (!include_disabled && !enabled) {
            continue;
        }
        let (drag_source, drop_target) = if trusted_drag && enabled && frame.is_none() {
            drag_markers(node.name, node.attrs)
        } else {
            (false, false)
        };
        let kind = match node.name {
            "A" => SemanticKind::Link,
            "BUTTON" => SemanticKind::Button,
            "INPUT" => SemanticKind::Input,
            "TEXTAREA" => SemanticKind::Textarea,
            "SELECT" => SemanticKind::Select,
            "MAIN" | "ARTICLE" => SemanticKind::Region,
            "SECTION" | "DIV"
                if node.attrs.get("aria-label").is_some()
                    || node.attrs.get("aria-labelledby").is_some() => SemanticKind::Region,
            _ if drag_source || drop_target => SemanticKind::Region,
            _ => continue,
        };
        let input_type = (kind == SemanticKind::Input).then(|| input_type(node.attrs));
        if matches!(input_type, Some("file" | "hidden" | "password"))
            || node
                .attrs
                .get("autocomplete")
                .is_some_and(sensitive_autocomplete)
        {
            continue;
        }
        let target_url = if kind == SemanticKind::Link {
            if !self_target(node.attrs.get("target"), base_target_other)
                || node.attrs.get("download").is_some()
            {
                continue;
            }
            let Some(target) = node
                .attrs
                .get("href")
                .and_then(|href| link_destination(base.as_ref()?, href))
            else {
                continue;
            };
            Some(target)
        } else {
            if !permitted_control(*node, &records, &ids, base.as_ref(), base_target_other) {
                continue;
            }
            None
        };
        let backend_id = nodes.backend_node_id[index];
        if backend_id == 0 || !output.used_node_ids.insert(backend_id) {
            return Err(Error::Browser);
        }
        if output.rows.len() == MAX_ELEMENTS {
            output.truncated = true;
            break;
        }
        let field_name = (kind != SemanticKind::Link)
            .then(|| node.attrs.get("name").map(|text| plain(text, MAX_LABEL)))
            .flatten()
            .filter(|text| !text.is_empty());
        let aria_label = node
            .attrs
            .get("aria-label")
            .map(|text| plain(text, MAX_LABEL))
            .filter(|text| !text.is_empty());
        let associations = field_labels
            .get(&index)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let associated = associations
            .iter()
            .find_map(|(owner, label)| label.map(|label| (*owner, label)));
        let aria_name = node.attrs.get("aria-labelledby").and_then(|references| {
            let mut references = references.split_ascii_whitespace();
            let id = references.next()?;
            if references.next().is_some() || id.len() > MAX_LABEL_ID_BYTES {
                return None;
            }
            let label_node = ids.get(id).copied().flatten()?;
            let backend = nodes.backend_node_id[label_node];
            if backend == 0 {
                return None;
            }
            let (_, label) = plain_references.get(&label_node)?;
            let text = label.as_ref()?.complete()?;
            Some(ReferencedName {
                id: id.to_owned(),
                node: backend,
                text: normalize_locator_text(text),
            })
        });
        let names = locator_names(
            node.attrs,
            labels.get(&index),
            associations,
            aria_name.as_ref(),
        );
        let locator_placeholder =
            locator_attribute(node.attrs, "placeholder").map(normalize_locator_text);
        let locator_test_id = locator_attribute(node.attrs, "data-testid")
            .filter(|value| !value.chars().any(char::is_control))
            .map(str::to_owned);
        let uses_aria_label = aria_name.is_none() && aria_label.is_some();
        let label_node = associated
            .filter(|_| !uses_aria_label && aria_name.is_none())
            .map(|(label, _)| nodes.backend_node_id[label]);
        let label = aria_name
            .as_ref()
            .filter(|_| kind != SemanticKind::Region)
            .map(|name| name.text.clone())
            .or(aria_label)
            .or_else(|| labels.get(&index).map(|label| label.text.clone()))
            .or_else(|| associated.map(|(_, label)| label.text.clone()))
            .unwrap_or_default();
        let dialog = match node.dialog {
            Some(dialog) => match context.dialog_name(dialog)? {
                Some(name) => Some(name),
                // The enclosing dialog's name cannot be established: leave the control unobserved.
                None => continue,
            },
            None => inherited.clone(),
        };
        let search_form = context.search_form(node.form, input_type, &label)?;
        let mut hints: Vec<String> = [
            node.attrs.get("id"),
            node.attrs.get("name"),
            node.attrs.get("title"),
            node.attrs.get("placeholder"),
            node.attrs.get("aria-label"),
            node.attrs.get("autocomplete"),
        ]
        .into_iter()
        .flatten()
        .map(|text| plain(text, MAX_HINT))
        .filter(|text| !text.is_empty())
        .collect();
        hints.extend(
            associations
                .iter()
                .filter_map(|(_, text)| text.map(|text| text.text.clone())),
        );
        hints.extend(aria_name.as_ref().map(|name| name.text.clone()));
        let in_document = !node.shadow;
        let checkable = matches!(input_type, Some("checkbox" | "radio"));
        let checked = (in_document && checkable).then(|| controls.checked.contains(&index));
        let all_options = controls.selects.remove(&index);
        let listing = all_options.as_ref().map(|options| Listing {
            total: options.count,
            items: options.listed.clone(),
        });
        let select = all_options.filter(SelectOptions::usable);
        let option_bytes = select.as_ref().map_or(0, |select| {
            select
                .choices
                .iter()
                .take(INLINE_OPTIONS)
                .map(|choice| choice.item.value.len() + choice.item.label.len() + 32)
                .sum()
        });
        let row_bytes = 128
            + label.len()
            + field_name.as_ref().map_or(0, String::len)
            + locator_placeholder.as_ref().map_or(0, String::len)
            + locator_test_id.as_ref().map_or(0, String::len)
            + target_url.as_ref().map_or(0, |url| url.as_str().len())
            + option_bytes;
        if output.bytes + row_bytes > MAX_OBSERVATION_BYTES {
            output.truncated = true;
            break;
        }
        let mut depth = 0;
        let mut parent_node = None;
        let mut ancestor = nodes.parent(index)?;
        while let Some(parent) = ancestor {
            depth += 1;
            let id = nodes.backend_node_id[parent];
            if parent_node.is_none() && output.used_node_ids.contains(&id) {
                parent_node = Some(id);
            }
            if depth > 64 {
                break;
            }
            ancestor = nodes.parent(parent)?;
        }
        let unnamed = node.attrs.get("aria-labelledby").is_some() && aria_name.is_none();
        let interaction = if !enabled || unnamed {
            None
        } else if kind == SemanticKind::Button
            && crate::action_hold::clickable_button(node.attrs.get("type"))
            && (node.attrs.get("type").is_some_and(|value| value.eq_ignore_ascii_case("button"))
                || ["formaction", "formmethod", "formenctype", "formtarget"]
                    .iter()
                    .all(|name| node.attrs.get(name).is_none()))
        {
            Some(InteractionKind::Click)
        } else if (input_type.is_some_and(fillable_input_type)
            || (restricted_controls && input_type == Some("search"))
            || kind == SemanticKind::Textarea)
            && node.attrs.get("readonly").is_none()
            && !node
                .attrs
                .get("aria-readonly")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
        {
            Some(InteractionKind::Fill)
        } else if checked.is_some() {
            Some(InteractionKind::Check)
        } else if select.is_some() {
            Some(InteractionKind::Select)
        } else {
            None
        };
        // A forward Tab takes the controls that accept keys in the document,
        // and the same controls in an open shadow tree or a nested document.
        let tab = !label.is_empty()
            && (frame.is_some() || in_document || !node.sealed)
            && (interaction.is_some()
                || enabled && !unnamed && checkable
                || enabled && target_url.is_some());
        if frame.is_some() && !tab {
            continue;
        }
        let candidate = Candidate {
            node: backend_id,
            depth,
            parent_node,
            kind,
            label,
            target_url,
            field_name,
            input_type: input_type.map(str::to_owned),
            enabled,
            main_document: in_document && frame.is_none(),
            frame: frame.clone(),
            tab,
            label_node,
            uses_aria_label,
            drag_source,
            drop_target,
            locator_role: locator_role(kind, input_type, node.attrs),
            locator_name: names.name,
            locator_labels: names.labels,
            locator_placeholder,
            locator_test_id,
            interaction,
            hints,
            dialog,
            search_form,
            checked,
            select,
            listing,
            aria_name,
        };
        // A link in a nested document is a Tab endpoint only: following it would navigate the
        // page, not the frame that holds it.
        let candidate = if frame.is_some() && kind == SemanticKind::Link {
            Candidate {
                interaction: None,
                locator_role: None,
                locator_name: None,
                locator_labels: Vec::new(),
                locator_placeholder: None,
                locator_test_id: None,
                ..candidate
            }
        } else {
            candidate
        };
        output.bytes += row_bytes;
        let range = (kind == SemanticKind::Input && frame.is_none() && matches!(input_type, Some("range" | "number")))
            .then(|| reading::native_range(node.attrs, input_values.get(&index).copied()))
            .filter(|facts| !facts.empty());
        output.extras.push(Extra {
            order: if frame.is_none() { index as u64 } else { (1 << 32) + output.rows.len() as u64 },
            reading_parent: found.as_ref().and_then(|found| found.above[index]),
            range,
        });
        output.rows.push(candidate);
    }
    if let Some(found) = found {
        output.reading = found.rows;
    }
    let mut slots = Vec::with_capacity(frames.len());
    for (document, dialog) in frames {
        let dialog = match dialog {
            Some(dialog) => match context.dialog_name(dialog)? {
                Some(name) => Some(name),
                // The enclosing dialog's name cannot be established: the frame stays unobserved.
                None => {
                    output.limits.insert("frame_unavailable");
                    continue;
                }
            },
            None => inherited.clone(),
        };
        slots.push(FrameSlot { document, dialog });
    }
    Ok(slots)
}

fn drag_markers(tag: &str, attributes: Attributes<'_>) -> (bool, bool) {
    if !matches!(tag, "DIV" | "SPAN" | "SECTION" | "ARTICLE" | "LI" | "P") {
        return (false, false);
    }
    (
        attributes
            .get("draggable")
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
        attributes.get("data-adl-drop-target").is_some(),
    )
}

#[derive(Default)]
struct LocatorNames {
    name: Option<String>,
    labels: Vec<String>,
}

fn locator_names(
    attributes: Attributes<'_>,
    content: Option<&LabelText>,
    associated: &[(usize, Option<&LabelText>)],
    referenced: Option<&ReferencedName>,
) -> LocatorNames {
    if attributes.get("aria-labelledby").is_some() && referenced.is_none() {
        return LocatorNames::default();
    }
    let aria = attributes
        .get("aria-label")
        .map(|value| {
            let mut label = LabelText::default();
            label.append(value);
            label
        })
        .filter(|label| !label.text.is_empty());
    let aliases = associated
        .iter()
        .filter_map(|(_, label)| label.and_then(LabelText::complete));
    let mut names = LabelText::default();
    for label in aliases.clone() {
        names.append(label);
    }
    let name = if let Some(reference) = referenced {
        Some(reference.text.as_str())
    } else if let Some(aria) = &aria {
        aria.complete()
    } else if associated.is_empty() {
        content.and_then(LabelText::complete)
    } else if aliases.clone().count() == associated.len()
        && associated.len() <= MAX_ASSOCIATED_LABELS
    {
        names.complete()
    } else {
        None
    }
    .map(normalize_locator_text);
    let labels = referenced
        .map(|name| name.text.as_str())
        .into_iter()
        .chain(aria.iter().filter_map(LabelText::complete))
        .chain(aliases)
        .map(normalize_locator_text)
        .collect();
    LocatorNames { name, labels }
}

fn labelable(name: &str, attrs: Attributes<'_>) -> bool {
    matches!(
        name,
        "BUTTON" | "METER" | "OUTPUT" | "PROGRESS" | "SELECT" | "TEXTAREA"
    ) || (name == "INPUT" && input_type(attrs) != "hidden")
}

pub fn normalize_locator_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn locator_attribute<'source>(attributes: Attributes<'source>, name: &str) -> Option<&'source str> {
    attributes.get(name).filter(|value| {
        value.len() <= MAX_LOCATOR_ATTRIBUTE_BYTES
            && !value.trim().is_empty()
            && !value
                .chars()
                .any(|ch| ch.is_control() && !ch.is_whitespace())
    })
}

fn locator_role(
    kind: SemanticKind,
    input: Option<&str>,
    attrs: Attributes<'_>,
) -> Option<LocatorRole> {
    use LocatorRole::*;
    let role = match (kind, input) {
        (SemanticKind::Link, _) => Link,
        (SemanticKind::Button, _) => Button,
        (SemanticKind::Region, _) => Region,
        (SemanticKind::Textarea, _) => Textbox,
        (SemanticKind::Select, _)
            if attrs.get("multiple").is_some()
                || attrs
                    .get("size")
                    .and_then(|size| size.parse::<u32>().ok())
                    .is_some_and(|size| size > 1) =>
        {
            Listbox
        }
        (SemanticKind::Select, _) => Combobox,
        (SemanticKind::Input, Some("button" | "submit" | "reset" | "image")) => Button,
        (SemanticKind::Input, Some("checkbox")) => Checkbox,
        (SemanticKind::Input, Some("radio")) => Radio,
        (SemanticKind::Input, Some("search")) => Searchbox,
        (SemanticKind::Input, Some("number")) => Spinbutton,
        (SemanticKind::Input, Some("range")) => Slider,
        (SemanticKind::Input, Some("text" | "email" | "tel" | "url")) => Textbox,
        _ => return None,
    };
    match attrs
        .get("role")
        .and_then(|role| role.split_ascii_whitespace().next())
    {
        None => Some(role),
        Some(explicit) if explicit == role.name() => Some(role),
        Some("switch") if role == Checkbox => Some(Switch),
        _ => None,
    }
}

fn self_target(target: Option<&str>, base_target_other: bool) -> bool {
    match target {
        None | Some("") => !base_target_other,
        Some(target) => target.eq_ignore_ascii_case("_self"),
    }
}

fn input_type(attrs: Attributes<'_>) -> &'static str {
    const KINDS: &[&str] = &[
        "button",
        "checkbox",
        "color",
        "date",
        "datetime-local",
        "email",
        "file",
        "hidden",
        "image",
        "month",
        "number",
        "password",
        "radio",
        "range",
        "reset",
        "search",
        "submit",
        "tel",
        "text",
        "time",
        "url",
        "week",
    ];
    let value = attrs.get("type").unwrap_or("text");
    KINDS
        .iter()
        .copied()
        .find(|input| value.eq_ignore_ascii_case(input))
        .unwrap_or("text")
}

/// Input types a fill may set through the value setter. The browser sanitizes the value of the
/// typed ones, and the page script reports a value it changed instead of claiming the fill.
fn fillable_input_type(kind: &str) -> bool {
    matches!(
        kind,
        "text" | "email" | "tel" | "url" | "number" | "date" | "time" | "datetime-local"
            | "month" | "week" | "color" | "range"
    )
}

fn sensitive_autocomplete(value: &str) -> bool {
    value.split_ascii_whitespace().any(|word| {
        let word = word.to_ascii_lowercase();
        matches!(
            word.as_str(),
            "current-password" | "new-password" | "one-time-code" | "webauthn"
        ) || word.starts_with("cc-")
    })
}

fn permitted_control(
    node: Node<'_>,
    records: &[Node<'_>],
    ids: &BTreeMap<&str, Option<usize>>,
    base: Option<&Url>,
    base_target_other: bool,
) -> bool {
    let owner = if let Some(owner) = node.attrs.get("form") {
        let Some(owner) = ids.get(owner).copied().flatten() else {
            return false;
        };
        Some(owner)
    } else {
        node.form
    };
    let Some(owner) = owner else {
        return node.attrs.get("formaction").is_none() && node.attrs.get("formtarget").is_none();
    };
    let form = records[owner];
    if form.name != "FORM"
        || form.masked
        || form.disabled
        || !self_target(
            node.attrs
                .get("formtarget")
                .or_else(|| form.attrs.get("target")),
            base_target_other,
        )
    {
        return false;
    }
    let action = node
        .attrs
        .get("formaction")
        .or_else(|| form.attrs.get("action"))
        .unwrap_or("");
    action.is_empty() || base.is_some_and(|base| link_destination(base, action).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DOCUMENT: &str = "http://127.0.0.1/page";
    const FRAME: &str = "main-frame";

    fn capture_links(count: usize, base: &str, href: &str) -> Value {
        json!({
            "strings": [DOCUMENT, FRAME, base, "#document", "A", "href", href,
                        "block", "visible", "1", "auto"],
            "documents": [{
                "documentURL": 0,
                "frameId": 1,
                "baseURL": 2,
                "nodes": {
                    "parentIndex": ([-1].into_iter().chain(std::iter::repeat_n(0, count)).collect::<Vec<_>>()),
                    "nodeType": ([9].into_iter().chain(std::iter::repeat_n(1, count)).collect::<Vec<_>>()),
                    "nodeName": ([3].into_iter().chain(std::iter::repeat_n(4, count)).collect::<Vec<_>>()),
                    "nodeValue": vec![-1; count + 1],
                    "backendNodeId": (1..=count + 1).collect::<Vec<_>>(),
                    "attributes": ([Vec::new()].into_iter().chain(std::iter::repeat_n(vec![5, 6], count)).collect::<Vec<_>>())
                },
                "layout": {
                    "nodeIndex": (1..=count).collect::<Vec<_>>(),
                    "styles": vec![[7, 8, 9, 8, 10]; count],
                    "text": vec![-1; count],
                    "bounds": vec![[0, 0, 10, 10]; count]
                }
            }]
        })
    }

    #[test]
    fn locator_attributes_are_bounded_and_use_only_existing_public_rows() {
        let mut capture = capture_links(8, DOCUMENT, "/read");
        let mut tag = |index: usize, name: &str, attrs: &[(&str, &str)]| {
            let strings = capture["strings"].as_array_mut().unwrap();
            let name_index = strings.len();
            strings.push(json!(name));
            let mut encoded = Vec::new();
            for &(key, value) in attrs {
                encoded.extend([strings.len(), strings.len() + 1]);
                strings.extend([json!(key), json!(value)]);
            }
            let nodes = &mut capture["documents"][0]["nodes"];
            nodes["nodeName"][index] = json!(name_index);
            nodes["attributes"][index] = json!(encoded);
        };
        tag(
            1,
            "INPUT",
            &[
                ("placeholder", "  Search\t rooms  "),
                ("data-testid", "  Case ID  "),
                ("readonly", ""),
            ],
        );
        tag(2, "DIV", &[("data-adl-sensitive", "")]);
        let private = [
            ("placeholder", "Private placeholder"),
            ("data-testid", "Private ID"),
        ];
        tag(3, "INPUT", &private);
        tag(4, "INPUT", &[private[0], private[1], ("type", "password")]);
        let oversized = "鍵".repeat(54);
        tag(
            5,
            "INPUT",
            &[("placeholder", &oversized), ("data-testid", &oversized)],
        );
        tag(
            6,
            "INPUT",
            &[
                ("placeholder", "Search\0rooms"),
                ("data-testid", "Case\nID"),
            ],
        );
        tag(7, "INPUT", &[private[0], private[1], ("hidden", "")]);
        tag(
            8,
            "INPUT",
            &[private[0], private[1], ("autocomplete", "one-time-code")],
        );
        capture["documents"][0]["nodes"]["parentIndex"][3] = json!(2);

        let selection = collect(capture, DOCUMENT, FRAME, false, false, false, false).unwrap();
        let ids: Vec<_> = selection.rows.iter().map(|row| row.node).collect();
        assert_eq!(ids, [2, 6, 7]);
        let visible = selection.rows[0].view("example".into(), None);
        assert_eq!(visible.locator_placeholder.as_deref(), Some("Search rooms"));
        assert_eq!(visible.locator_test_id.as_deref(), Some("  Case ID  "));
        assert!(!visible.can_fill);
        let serialized = serde_json::to_value(&visible).unwrap();
        assert!(serialized.get("locator_placeholder").is_none());
        assert!(serialized.get("locator_test_id").is_none());
        for row in &selection.rows[1..] {
            assert!(row.locator_placeholder.is_none());
            assert!(row.locator_test_id.is_none());
        }
    }

    #[test]
    fn semantic_capture_requires_the_bound_frame_and_admitted_base_origin() {
        let page = || capture_links(1, "http://127.0.0.1/folder/", "relative");
        assert_eq!(
            collect(page(), DOCUMENT, "other-frame", false, false, false, false).err(),
            Some(Error::Denied)
        );
        let normal = collect(page(), DOCUMENT, FRAME, false, false, false, false).unwrap();
        assert_eq!(
            normal.rows[0].target_url.as_ref().unwrap().as_str(),
            "http://127.0.0.1/folder/relative"
        );
        let outside = capture_links(1, "http://127.0.0.1:9000/folder/", "relative");
        assert!(
            collect(outside, DOCUMENT, FRAME, false, false, false, false)
                .unwrap()
                .rows
                .is_empty()
        );
    }

    #[test]
    fn references_stay_stable_and_report_count_or_byte_truncation() {
        let page = || {
            collect(
                capture_links(130, DOCUMENT, "/read"),
                DOCUMENT,
                FRAME,
                false,
                false,
                false,
                false,
            )
            .unwrap()
        };
        let mut refs = References::default();
        let displayed = refs.update(DOCUMENT.into(), "loader-one".into(), page());
        assert!(displayed.truncated);
        assert_eq!(displayed.elements.len(), MAX_ELEMENTS);
        let original = &displayed.elements[0].reference;
        let same = refs.update(DOCUMENT.into(), "loader-one".into(), page());
        assert_eq!(&same.elements[0].reference, original);
        let replacement = refs.update(DOCUMENT.into(), "loader-two".into(), page());
        assert_ne!(&replacement.elements[0].reference, original);
        let long = capture_links(25, DOCUMENT, &format!("/{}", "a".repeat(3400)));
        let bounded = collect(long, DOCUMENT, FRAME, false, false, false, false).unwrap();
        assert!(bounded.truncated);
        assert!(bounded.rows.len() < 25);
    }

    /// One snapshot document. Each node names its parent, tag, shadow tree
    /// type and nested document; every element gets a link's attributes.
    fn scoped_document(
        strings: &mut Vec<String>,
        url: &str,
        frame: &str,
        nodes: &[(i64, &str, Option<&str>, Option<usize>)],
    ) -> Value {
        let mut intern = |text: &str| {
            strings.push(text.to_owned());
            strings.len() - 1
        };
        let (url, frame, base) = (intern(url), intern(frame), intern(DOCUMENT));
        let style: Vec<_> = ["block", "visible", "1", "visible", "auto"]
            .into_iter()
            .map(&mut intern)
            .collect();
        let (href, target, label) = (intern("href"), intern("/read"), intern("aria-label"));
        let root = intern("#document");
        let mut names = vec![root];
        let mut attributes = vec![Vec::new()];
        let (mut trees, mut kinds) = (Vec::new(), Vec::new());
        let (mut owners, mut nested) = (Vec::new(), Vec::new());
        for (index, (_, tag, tree, document)) in nodes.iter().enumerate() {
            names.push(intern(tag));
            attributes.push(vec![href, target, label, intern(&format!("Link {}", index + 1))]);
            if let Some(tree) = tree {
                trees.push(index + 1);
                kinds.push(intern(tree));
            }
            if let Some(document) = document {
                owners.push(index + 1);
                nested.push(*document);
            }
        }
        let count = nodes.len();
        json!({
            "documentURL": url, "frameId": frame, "baseURL": base,
            "nodes": {
                "parentIndex": std::iter::once(-1).chain(nodes.iter().map(|node| node.0)).collect::<Vec<_>>(),
                "nodeType": std::iter::once(9).chain(std::iter::repeat_n(1, count)).collect::<Vec<_>>(),
                "nodeName": names,
                "nodeValue": vec![-1; count + 1],
                "backendNodeId": (0..=count).map(|node| node + 1 + strings.len()).collect::<Vec<_>>(),
                "attributes": attributes,
                "shadowRootType": {"index": trees, "value": kinds},
                "contentDocumentIndex": {"index": owners, "value": nested},
            },
            "layout": {
                "nodeIndex": (1..=count).collect::<Vec<_>>(),
                "styles": vec![style; count],
                "text": vec![-1; count],
                "bounds": vec![[0, 0, 10, 10]; count],
            },
        })
    }

    #[test]
    fn tab_endpoints_cover_open_shadow_trees_and_same_origin_frames_only() {
        let mut strings = Vec::new();
        let main = scoped_document(
            &mut strings,
            DOCUMENT,
            FRAME,
            &[
                (0, "A", None, None),            // 1 in the document
                (0, "DIV", None, None),          // 2 host of an open tree
                (2, "A", Some("open"), None),    // 3
                (2, "DIV", Some("open"), None),  // 4 host of a closed tree
                (4, "A", Some("closed"), None),  // 5
                (4, "SLOT", Some("closed"), None), // 6
                (6, "A", None, None),            // 7 the host's own child, slotted
                (0, "IFRAME", None, Some(1)),    // 8 same-origin nested document
                (0, "IFRAME", None, Some(2)),    // 9 another origin
                (5, "IFRAME", Some("closed"), Some(3)), // 10 below a closed tree
            ],
        );
        let srcdoc = scoped_document(
            &mut strings,
            "about:srcdoc",
            "child-frame",
            &[(0, "A", None, None), (0, "DIV", None, None)],
        );
        let foreign = scoped_document(
            &mut strings,
            "http://127.0.0.1:9000/other",
            "foreign-frame",
            &[(0, "A", None, None)],
        );
        let sealed = scoped_document(
            &mut strings,
            "about:blank",
            "sealed-frame",
            &[(0, "A", None, None)],
        );
        let capture = json!({"strings": strings, "documents": [main, srcdoc, foreign, sealed]});
        let selection = collect(capture, DOCUMENT, FRAME, false, false, false, false).unwrap();
        let rows: Vec<_> = selection
            .rows
            .iter()
            .map(|row| {
                let view = row.view(String::new(), None);
                (
                    row.label.as_str(),
                    row.frame.as_ref().map(|frame| frame.id.as_str()),
                    view.can_press,
                    view.can_tab,
                    view.can_hover,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("Link 1", None, true, true, true),
                ("Link 2", None, false, false, false),
                // Tab is the only key that reaches into an open shadow tree.
                ("Link 3", None, false, true, false),
                ("Link 4", None, false, false, false),
                // Nothing reaches into a closed one.
                ("Link 5", None, false, false, false),
                ("Link 7", None, true, true, true),
                // A nested document offers its Tab endpoints and nothing else.
                ("Link 1", Some("child-frame"), false, true, false),
            ]
        );
        let nested = selection.rows.last().unwrap();
        assert_eq!(nested.frame.as_ref().unwrap().url, "about:srcdoc");
        assert!(nested.locator_role.is_none() && nested.locator_name.is_none());
        assert!(nested.supports(InteractionKind::Tab));
        for kind in [
            InteractionKind::Press,
            InteractionKind::Link,
            InteractionKind::Hover,
            InteractionKind::Click,
        ] {
            assert!(!nested.supports(kind));
        }
    }
}
