use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::Serialize;

use crate::snapshot::{Attributes, Document, string};
use crate::{DriverError as Error, Result};

const MAX_OPTION_BYTES: usize = 256;
const MAX_OPTION_TEXT: usize = 1024;
/// Actionable choices kept per select. A choice beyond them cannot be selected (fails closed).
const MAX_CHOICES: usize = 512;
/// Options listed per select for paging and search.
pub(crate) const MAX_LISTED: usize = 10_000;
/// Options listed per document; a later select keeps its total but no listing.
const MAX_LISTED_DOCUMENT: usize = 40_000;
/// Options an observation row carries inline.
pub const INLINE_OPTIONS: usize = 100;
const REDACTED: &str = "[redacted]";

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub struct SemanticOption {
    pub value: String,
    pub label: String,
    #[serde(skip)]
    pub selected: bool,
}

/// One listed option of a select; protected options are already masked.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListedOption {
    pub label: String,
    pub value: String,
    pub disabled: bool,
    pub selected: bool,
}

/// All options of one select as of a single capture, in document order.
#[derive(Clone, Debug)]
pub struct OptionList {
    pub label: String,
    pub total: usize,
    pub source_limited: bool,
    pub items: Arc<Vec<ListedOption>>,
}

/// The listing is detail for paging; it never decides whether two captures show the same control.
#[derive(Clone, Default)]
pub(crate) struct Listed(pub Arc<Vec<ListedOption>>);

impl PartialEq for Listed {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Listed {}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ExactOption {
    pub item: SemanticOption,
    pub node: u32,
    pub index: usize,
}

#[derive(Default, Clone, Eq, PartialEq)]
pub(crate) struct SelectOptions {
    pub count: usize,
    pub selected: Option<usize>,
    pub multiple: bool,
    pub choices: Vec<ExactOption>,
    pub listed: Listed,
}

impl SelectOptions {
    pub fn usable(&self) -> bool {
        self.count <= MAX_LISTED && !self.multiple && !self.choices.is_empty()
    }

    pub fn exact(&self, text: &str) -> Option<&ExactOption> {
        let mut matches = self
            .choices
            .iter()
            .filter(|choice| choice.item.value == text || choice.item.label == text);
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }
}

#[derive(Default)]
pub(crate) struct Controls {
    pub checked: BTreeSet<usize>,
    pub shadow: BTreeSet<usize>,
    pub selects: BTreeMap<usize, SelectOptions>,
}

struct Draft<'source> {
    select: usize,
    index: usize,
    attrs: Attributes<'source>,
    text: String,
    lost: bool,
    masked: bool,
    disabled: bool,
    selected: bool,
    actionable: bool,
}

impl Draft<'_> {
    fn append(&mut self, kind: u8, text: &str) {
        if kind == 8 {
            return;
        }
        if kind == 3 && self.text.len() + text.len() <= MAX_OPTION_TEXT {
            self.text.push_str(text);
        } else {
            self.lost = true;
        }
    }

    fn texts(&self) -> (String, String) {
        let text = option_text(&self.text);
        let value = self.attrs.get("value").unwrap_or(&text).to_owned();
        let label = self
            .attrs
            .get("label")
            .filter(|label| !label.is_empty())
            .unwrap_or(&text)
            .to_owned();
        (value, label)
    }

    fn listed(&self) -> ListedOption {
        let (value, label) = self.texts();
        let shown = |text: String| {
            if self.masked {
                return REDACTED.to_owned();
            }
            let mut text: String = text.chars().filter(|ch| !ch.is_control()).collect();
            let mut end = text.len().min(MAX_OPTION_BYTES);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text
        };
        ListedOption {
            label: shown(label),
            value: shown(value),
            disabled: self.disabled,
            selected: self.selected,
        }
    }

    fn finish(self, node: u32) -> Option<ExactOption> {
        if self.lost || !self.actionable {
            return None;
        }
        let (value, label) = self.texts();
        (node != 0 && valid_choice_text(&value) && valid_choice_text(&label)).then(|| ExactOption {
            item: SemanticOption {
                value,
                label,
                selected: false,
            },
            node,
            index: self.index,
        })
    }
}

fn option_text(input: &str) -> String {
    input
        .split([' ', '\t', '\r', '\n', '\u{000c}'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn valid_choice_text(value: &str) -> bool {
    value.len() <= MAX_OPTION_BYTES && !value.chars().any(char::is_control)
}

pub(crate) fn inspect(doc: &Document, strings: &[String]) -> Result<Controls> {
    let nodes = &doc.nodes;
    let count = nodes.node_type.len();
    let selected: BTreeSet<_> = nodes.option_selected.index.iter().copied().collect();
    let mut controls = Controls {
        checked: nodes.input_checked.index.iter().copied().collect(),
        shadow: nodes.shadow_root_type.index.iter().copied().collect(),
        selects: BTreeMap::new(),
    };
    if controls.checked.last().is_some_and(|index| *index >= count)
        || controls.shadow.last().is_some_and(|index| *index >= count)
        || selected.last().is_some_and(|index| *index >= count)
    {
        return Err(Error::Browser);
    }
    let mut drafts = BTreeMap::<usize, Draft<'_>>::new();
    let mut listed_in_document = 0usize;
    let tag = |index: usize| string(strings, nodes.node_name[index]).ok_or(Error::Browser);
    let attrs = |index: usize| Attributes::new(&nodes.attributes[index], strings);
    for (index, kind) in nodes.node_type.iter().copied().enumerate() {
        let Some(parent) = nodes.parent(index)? else {
            continue;
        };
        if let Some(draft) = drafts.get_mut(&parent) {
            draft.append(
                kind,
                string(strings, nodes.node_value[index]).unwrap_or_default(),
            );
        }
        if kind != 1 || tag(index)? != "OPTION" {
            continue;
        }
        let (select, group_masked, group_disabled) = match tag(parent)? {
            "SELECT" => (parent, false, false),
            "OPTGROUP" => {
                let Some(select) = nodes.parent(parent)? else {
                    continue;
                };
                if tag(select)? != "SELECT" {
                    continue;
                }
                let group = attrs(parent)?;
                (select, group.protected(), disabled(group))
            }
            _ => continue,
        };
        if controls.shadow.contains(&select) {
            continue;
        }
        let multiple = attrs(select)?.get("multiple").is_some();
        let options = controls.selects.entry(select).or_default();
        options.multiple = multiple;
        let index_in_select = options.count;
        options.count += 1;
        let is_selected = selected.contains(&index);
        if is_selected && !multiple && options.selected.replace(index_in_select).is_some() {
            return Err(Error::Browser);
        }
        if index_in_select >= MAX_LISTED || listed_in_document >= MAX_LISTED_DOCUMENT {
            continue;
        }
        listed_in_document += 1;
        let attrs = attrs(index)?;
        let masked = group_masked || attrs.protected();
        let disabled = group_disabled || disabled(attrs);
        drafts.insert(
            index,
            Draft {
                select,
                index: index_in_select,
                attrs,
                text: String::new(),
                lost: false,
                masked,
                disabled,
                selected: is_selected,
                actionable: !multiple
                    && index_in_select < MAX_CHOICES
                    && !masked
                    && !disabled
                    && !controls.shadow.contains(&index),
            },
        );
    }
    let mut listings = BTreeMap::<usize, Vec<ListedOption>>::new();
    for (index, draft) in drafts {
        let select = draft.select;
        listings.entry(select).or_default().push(draft.listed());
        if let Some(choice) = draft.finish(nodes.backend_node_id[index]) {
            controls
                .selects
                .get_mut(&select)
                .ok_or(Error::Browser)?
                .choices
                .push(choice);
        }
    }
    for (select, items) in listings {
        controls
            .selects
            .get_mut(&select)
            .ok_or(Error::Browser)?
            .listed = Listed(Arc::new(items));
    }
    Ok(controls)
}

fn disabled(attrs: Attributes<'_>) -> bool {
    attrs.get("disabled").is_some()
        || attrs
            .get("aria-disabled")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}
