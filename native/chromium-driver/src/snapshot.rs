use serde::Deserialize;
use serde_json::Value;

use crate::{DriverError as Error, Result, Snapshot};

const DOCUMENT_TEXT_BYTES: usize = 32_000;

#[derive(Deserialize)]
pub(crate) struct Tree {
    documents: Vec<Document>,
    pub strings: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Document {
    #[serde(rename = "documentURL")]
    url: i64,
    #[serde(rename = "baseURL")]
    pub base_url: Option<i64>,
    pub frame_id: Option<i64>,
    pub nodes: Nodes,
    pub layout: Layout,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Nodes {
    pub parent_index: Vec<i64>,
    pub node_type: Vec<u8>,
    pub node_name: Vec<i64>,
    pub node_value: Vec<i64>,
    pub attributes: Vec<Vec<i64>>,
    #[serde(default)]
    pub backend_node_id: Vec<u32>,
    #[serde(default)]
    pub shadow_root_type: RareStringData,
    #[serde(default)]
    pub input_checked: RareIndices,
    #[serde(default)]
    pub option_selected: RareIndices,
    #[serde(default)]
    pub content_document_index: RareIntegerData,
    #[serde(default)]
    pub input_value: RareStringData,
}

#[derive(Default, Deserialize)]
pub(crate) struct RareIntegerData {
    pub index: Vec<usize>,
    pub value: Vec<i64>,
}

#[derive(Default, Deserialize)]
pub(crate) struct RareStringData {
    pub index: Vec<usize>,
    pub value: Vec<i64>,
}

#[derive(Default, Deserialize)]
pub(crate) struct RareIndices {
    pub index: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Layout {
    pub node_index: Vec<usize>,
    pub text: Vec<i64>,
    pub styles: Vec<Vec<i64>>,
    pub bounds: Vec<[f64; 4]>,
}

pub(crate) fn string(strings: &[String], index: i64) -> Option<&str> {
    strings
        .get(usize::try_from(index).ok()?)
        .map(String::as_str)
}

#[derive(Clone, Copy)]
pub(crate) struct Attributes<'source> {
    pairs: &'source [[i64; 2]],
    strings: &'source [String],
}

impl<'source> Attributes<'source> {
    pub(crate) fn new(encoded: &'source [i64], strings: &'source [String]) -> Result<Self> {
        let (pairs, remainder) = encoded.as_chunks::<2>();
        if !remainder.is_empty()
            || pairs.iter().any(|[key, value]| {
                string(strings, *key).is_none()
                    || (*value != -1 && string(strings, *value).is_none())
            })
        {
            return Err(Error::Browser);
        }
        Ok(Self { pairs, strings })
    }

    fn iter(self) -> impl Iterator<Item = (&'source str, &'source str)> {
        self.pairs.iter().map(move |[key, value]| {
            let key = string(self.strings, *key).unwrap_or_default();
            // Chromium also uses -1 for empty/valueless attributes.
            (key, string(self.strings, *value).unwrap_or_default())
        })
    }

    pub(crate) fn get(self, name: &str) -> Option<&'source str> {
        self.iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value))
    }

    pub(crate) fn protected(self) -> bool {
        self.iter().any(|(name, value)| {
            ["data-adl-sensitive", "hidden", "inert", "contenteditable"]
                .iter()
                .any(|attr| name.eq_ignore_ascii_case(attr))
                || (name.eq_ignore_ascii_case("data-adl-classification")
                    && ["secret", "unknown"]
                        .iter()
                        .any(|class| value.trim().eq_ignore_ascii_case(class)))
                || (name.eq_ignore_ascii_case("aria-hidden")
                    && value.trim().eq_ignore_ascii_case("true"))
        })
    }
}

pub(crate) fn unobserved_tag(name: &str) -> bool {
    [
        "script", "style", "template", "noscript", "iframe", "frame", "object", "embed",
    ]
    .iter()
    .any(|tag| name.eq_ignore_ascii_case(tag))
}

pub(crate) fn plain(text: &str, max: usize) -> String {
    text.trim()
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n' || *ch == '\t')
        .take(max)
        .collect()
}

impl Tree {
    pub(crate) fn parse(value: Value) -> Result<Self> {
        serde_json::from_value(value).map_err(|_| Error::Browser)
    }

    pub(crate) fn document(&self, url: &str) -> Result<&Document> {
        let doc = self.documents.first().ok_or(Error::Browser)?;
        if string(&self.strings, doc.url) != Some(url) {
            return Err(Error::Denied);
        }
        doc.validate()?;
        Ok(doc)
    }

    /// A nested document of the same renderer, with its frame and URL.
    pub(crate) fn nested_document(&self, index: usize) -> Option<(&Document, &str, &str)> {
        let doc = self.documents.get(index).filter(|_| index > 0)?;
        doc.validate().ok()?;
        let frame = doc.frame_id.and_then(|id| string(&self.strings, id))?;
        Some((doc, frame, string(&self.strings, doc.url)?))
    }

    /// The backend ids from a node up to the root of its document, the document being the one the
    /// frame renders. `None` when the frame or the node is not in the capture.
    pub(crate) fn ancestry(&self, frame: &str, backend: u32) -> Option<Vec<u32>> {
        let doc = self
            .documents
            .iter()
            .find(|doc| doc.frame_id.and_then(|id| string(&self.strings, id)) == Some(frame))?;
        let nodes = &doc.nodes;
        if nodes.backend_node_id.len() != nodes.parent_index.len() {
            return None;
        }
        let mut index = nodes.backend_node_id.iter().position(|id| *id == backend)?;
        let mut chain = vec![backend];
        while let Ok(Some(parent)) = nodes.parent(index) {
            chain.push(nodes.backend_node_id[parent]);
            index = parent;
            if chain.len() > 4096 {
                return None;
            }
        }
        Some(chain)
    }

    pub(crate) fn only_document(&self, url: &str) -> Result<&Document> {
        if self.documents.len() != 1 {
            return Err(Error::Denied);
        }
        self.document(url)
    }
}

impl Document {
    fn validate(&self) -> Result<()> {
        let nodes = &self.nodes;
        let count = nodes.node_type.len();
        if count == 0 || count > 50000 {
            return Err(Error::Limit);
        }
        if [
            nodes.parent_index.len(),
            nodes.node_name.len(),
            nodes.node_value.len(),
            nodes.attributes.len(),
        ]
        .into_iter()
        .any(|length| length != count)
        {
            return Err(Error::Browser);
        }
        let layout = &self.layout;
        let rows = layout.node_index.len();
        if [layout.text.len(), layout.styles.len(), layout.bounds.len()]
            .into_iter()
            .any(|length| length != rows)
            || layout.node_index.iter().any(|node| *node >= count)
        {
            return Err(Error::Browser);
        }
        Ok(())
    }
}

impl Nodes {
    pub(crate) fn parent(&self, index: usize) -> Result<Option<usize>> {
        let parent = self.parent_index[index];
        if index == 0 && parent == -1 {
            return Ok(None);
        }
        usize::try_from(parent)
            .ok()
            .filter(|parent| *parent < index)
            .map(Some)
            .ok_or(Error::Browser)
    }
}

pub(crate) fn style_hidden(styles: &[i64], strings: &[String]) -> Result<bool> {
    if styles.is_empty() {
        return Ok(false);
    }
    let [display, visibility, opacity, content, ..] = styles else {
        return Err(Error::Browser);
    };
    Ok(string(strings, *display) == Some("none")
        || matches!(string(strings, *visibility), Some("hidden" | "collapse"))
        || string(strings, *opacity)
            .and_then(|text| text.parse::<f64>().ok())
            .is_some_and(|value| value <= 0.0)
        || string(strings, *content) == Some("hidden"))
}

pub(crate) fn read(value: Value, url: &str, status: u16) -> Result<Snapshot> {
    let tree = Tree::parse(value)?;
    let doc = tree.document(url)?;
    let strings = &tree.strings;
    let nodes = &doc.nodes;
    let count = nodes.node_type.len();
    let layout = &doc.layout;
    let mut skipped = vec![false; count];
    for (&node, styles) in layout.node_index.iter().zip(&layout.styles) {
        skipped[node] |= style_hidden(styles, strings)?;
    }
    let mut title = String::new();
    let mut title_truncated = false;
    let mut title_node = None;
    for index in 0..count {
        let name = string(strings, nodes.node_name[index]).ok_or(Error::Browser)?;
        let parent = nodes.parent(index)?;
        skipped[index] |= parent.is_some_and(|parent| skipped[parent])
            || unobserved_tag(name)
            || [
                "input", "textarea", "select", "option", "optgroup", "button",
            ]
            .iter()
            .any(|tag| name.eq_ignore_ascii_case(tag))
            || Attributes::new(&nodes.attributes[index], strings)?.protected();
        if title_node.is_none()
            && name.eq_ignore_ascii_case("title")
            && parent
                .and_then(|parent| string(strings, nodes.node_name[parent]))
                .is_some_and(|name| name.eq_ignore_ascii_case("head"))
        {
            title_node = Some(index);
        }
        if !skipped[index]
            && nodes.node_type[index] == 3
            && title.is_empty()
            && title_node.is_some()
            && parent == title_node
        {
            let source = string(strings, nodes.node_value[index]).unwrap_or("");
            if let Some(complete) = complete_text(source, DOCUMENT_TEXT_BYTES) {
                title = complete;
            } else {
                title_truncated = true;
            }
        }
    }
    let mut text = String::new();
    let mut text_truncated = false;
    let mut emitted = vec![false; count];
    for ((&node, &value), bounds) in layout
        .node_index
        .iter()
        .zip(&layout.text)
        .zip(&layout.bounds)
    {
        if skipped[node]
            || emitted[node]
            || nodes.node_type[node] != 3
            || bounds[2] <= 0.0
            || bounds[3] <= 0.0
        {
            continue;
        }
        let separator = usize::from(!text.is_empty());
        let remaining = DOCUMENT_TEXT_BYTES.saturating_sub(text.len() + separator);
        let Some(line) = complete_text(string(strings, value).unwrap_or(""), remaining) else {
            text_truncated = true;
            break;
        };
        if line.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
        emitted[node] = true;
    }
    Ok(Snapshot {
        document_id: String::new(),
        url: url.to_owned(),
        title,
        title_truncated,
        text,
        text_truncated,
        status,
    })
}

fn complete_text(value: &str, limit: usize) -> Option<String> {
    let trimmed = value.trim();
    // Engine redaction needs complete source strings. Splitting a run here
    // could leave behind part of a sensitive token that the masker cannot match.
    (trimmed.len() <= limit).then(|| plain(trimmed, limit))
}

#[cfg(test)]
mod text_tests {
    use super::*;

    #[test]
    fn text_source_accepts_long_complete_runs_and_never_copies_a_partial_run() {
        let text = "本文🧪 sample@example.test ".repeat(90);
        assert!(text.len() > 2048);
        assert_eq!(complete_text(&text, DOCUMENT_TEXT_BYTES).as_deref(), Some(text.trim()));
        assert!(complete_text(&text, text.trim().len() - 1).is_none());
    }
}
