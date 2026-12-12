//! Facts about the context of an observed control that the action classifier needs: the accessible
//! name of the enclosing dialog and whether the control belongs to a search form. They are read from
//! the DOMSnapshot (never from page-controlled getters) and are part of the observed candidate, so a
//! page that changes them between observation and action fails the fresh re-proof.

use std::collections::BTreeMap;

use crate::Result;
use crate::snapshot::{Attributes, Nodes, string};

const MAX_DIALOG_NAME: usize = 512;
const MAX_LABELLEDBY: usize = 16;
const MAX_TEXT_NODES: usize = 4096;

pub(crate) struct ControlContext<'a> {
    nodes: &'a Nodes,
    strings: &'a [String],
    protected: &'a [bool],
    children: Vec<Vec<usize>>,
    first_id: BTreeMap<&'a str, usize>,
    dialogs: BTreeMap<usize, Option<String>>,
}

impl<'a> ControlContext<'a> {
    pub(crate) fn new(nodes: &'a Nodes, strings: &'a [String], protected: &'a [bool]) -> Result<Self> {
        let count = nodes.node_type.len();
        let mut children = vec![Vec::new(); count];
        let mut first_id = BTreeMap::new();
        for index in 0..count {
            if let Some(parent) = nodes.parent(index)? {
                children[parent].push(index);
            }
            if nodes.node_type[index] == 1
                && let Some(id) = Attributes::new(&nodes.attributes[index], strings)?
                    .get("id")
                    .filter(|id| !id.is_empty())
            {
                first_id.entry(id).or_insert(index);
            }
        }
        Ok(Self { nodes, strings, protected, children, first_id, dialogs: BTreeMap::new() })
    }

    fn attrs(&self, index: usize) -> Result<Attributes<'a>> {
        Attributes::new(&self.nodes.attributes[index], self.strings)
    }

    fn tag(&self, index: usize) -> &'a str {
        string(self.strings, self.nodes.node_name[index]).unwrap_or_default()
    }

    /// The accessible name of a dialog: aria-label, else the aria-labelledby targets, else the first
    /// heading. `None` means the name cannot be established safely (too many references or a protected
    /// source), so the caller leaves the control unobserved.
    pub(crate) fn dialog_name(&mut self, dialog: usize) -> Result<Option<String>> {
        if let Some(known) = self.dialogs.get(&dialog) {
            return Ok(known.clone());
        }
        let name = self.compute_dialog_name(dialog)?;
        self.dialogs.insert(dialog, name.clone());
        Ok(name)
    }

    fn compute_dialog_name(&self, dialog: usize) -> Result<Option<String>> {
        let attrs = self.attrs(dialog)?;
        let ids: Vec<_> = attrs.get("aria-labelledby").unwrap_or_default()
            .split_ascii_whitespace().collect();
        if ids.len() > MAX_LABELLEDBY {
            return Ok(None);
        }
        let named: Vec<usize> = ids.iter().filter_map(|id| self.first_id.get(id).copied()).collect();
        let heading = self.heading(dialog)?;
        if named.iter().chain(&heading).any(|&source| self.protected[source]) {
            return Ok(None);
        }
        let text_of = |source: usize| {
            let mut text = String::new();
            let mut budget = MAX_TEXT_NODES;
            self.text_of(source, &mut text, &mut budget);
            collapse(&text)
        };
        let label = attrs.get("aria-label").map(str::trim).filter(|label| !label.is_empty());
        let text = match label {
            Some(label) => label.to_owned(),
            None => {
                let referenced: Vec<_> = named.iter().map(|&source| text_of(source))
                    .filter(|text| !text.is_empty()).collect();
                if referenced.is_empty() {
                    heading.map(text_of).unwrap_or_default()
                } else {
                    referenced.join(" ")
                }
            }
        };
        Ok(Some(clip(&collapse(&text))))
    }

    /// The first heading in document order below the dialog.
    fn heading(&self, dialog: usize) -> Result<Option<usize>> {
        let mut stack: Vec<usize> = self.children[dialog].iter().rev().copied().collect();
        while let Some(index) = stack.pop() {
            if self.nodes.node_type[index] != 1 {
                continue;
            }
            let tag = self.tag(index);
            let level = tag.len() == 2
                && tag.as_bytes()[0].eq_ignore_ascii_case(&b'h')
                && (b'1'..=b'6').contains(&tag.as_bytes()[1]);
            if level
                || self.attrs(index)?.get("role").is_some_and(|role| role.eq_ignore_ascii_case("heading"))
            {
                return Ok(Some(index));
            }
            stack.extend(self.children[index].iter().rev());
        }
        Ok(None)
    }

    fn text_of(&self, index: usize, out: &mut String, budget: &mut usize) {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        match self.nodes.node_type[index] {
            3 => {
                if let Some(text) = string(self.strings, self.nodes.node_value[index]) {
                    out.push(' ');
                    out.push_str(text);
                }
            }
            1 => {
                let tag = self.tag(index);
                if ["OPTION", "OPTGROUP", "DATALIST", "SCRIPT", "STYLE", "TEMPLATE", "NOSCRIPT"]
                    .iter()
                    .any(|skipped| tag.eq_ignore_ascii_case(skipped))
                {
                    return;
                }
                for &child in &self.children[index] {
                    self.text_of(child, out, budget);
                }
            }
            _ => {}
        }
    }

    /// The old search-form rule: the control's form is a role=search form, the control is a search
    /// input, its name says search, or the form holds a search input.
    pub(crate) fn search_form(
        &self,
        form: Option<usize>,
        input_type: Option<&str>,
        label: &str,
    ) -> Result<bool> {
        let Some(form) = form else {
            return Ok(false);
        };
        if self.attrs(form)?.get("role") == Some("search")
            || input_type == Some("search")
            || mentions_search(label)
        {
            return Ok(true);
        }
        let mut stack: Vec<usize> = self.children[form].iter().rev().copied().collect();
        while let Some(index) = stack.pop() {
            if self.nodes.node_type[index] != 1 {
                continue;
            }
            if self.tag(index).eq_ignore_ascii_case("input") {
                let attrs = self.attrs(index)?;
                if attrs.get("type").is_some_and(|kind| kind.trim().eq_ignore_ascii_case("search"))
                    || attrs.get("name").is_some_and(|name| {
                        ["q", "query", "search"].iter().any(|word| name.eq_ignore_ascii_case(word))
                    })
                {
                    return Ok(true);
                }
            }
            stack.extend(self.children[index].iter().rev());
        }
        Ok(false)
    }
}

/// Whether the element is a dialog by tag or role (the old `dialog,[role=dialog i],[role=alertdialog i]`).
pub(crate) fn dialog_element(tag: &str, attrs: Attributes<'_>) -> bool {
    tag.eq_ignore_ascii_case("dialog")
        || attrs.get("role").is_some_and(|role| {
            role.eq_ignore_ascii_case("dialog") || role.eq_ignore_ascii_case("alertdialog")
        })
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_DIALOG_NAME).collect()
}

/// `/\bsearch\b|検索/iu` over a label split at camelCase and digit boundaries.
fn mentions_search(label: &str) -> bool {
    let split = split_boundaries(label).to_lowercase();
    if split.contains("検索") {
        return true;
    }
    let word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    split.match_indices("search").any(|(start, found)| {
        !split[..start].chars().next_back().is_some_and(word)
            && !split[start + found.len()..].chars().next().is_some_and(word)
    })
}

fn split_boundaries(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (index, &ch) in chars.iter().enumerate() {
        if let Some(&previous) = index.checked_sub(1).and_then(|before| chars.get(before)) {
            let next = chars.get(index + 1).copied();
            let split = (previous.is_ascii_lowercase() || previous.is_ascii_digit()) && ch.is_ascii_uppercase()
                || previous.is_ascii_uppercase()
                    && ch.is_ascii_uppercase()
                    && next.is_some_and(|next| next.is_ascii_lowercase())
                || previous.is_ascii_alphabetic() && ch.is_ascii_digit()
                || previous.is_ascii_digit() && ch.is_ascii_alphabetic();
            if split {
                out.push(' ');
            }
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_words_follow_the_old_boundary_rule() {
        assert!(mentions_search("Search"));
        assert!(mentions_search("SearchBox"));
        assert!(mentions_search("site search"));
        assert!(mentions_search("商品検索"));
        assert!(!mentions_search("Researcher"));
        assert!(!mentions_search("searching"));
        assert!(!mentions_search("Go"));
    }

    #[test]
    fn whitespace_is_collapsed_and_clipped() {
        assert_eq!(collapse("  Delete \n this\t item "), "Delete this item");
        assert_eq!(clip(&"あ".repeat(600)).chars().count(), MAX_DIALOG_NAME);
    }
}
