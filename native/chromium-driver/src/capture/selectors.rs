use std::{collections::BTreeSet, sync::atomic::AtomicBool, time::Instant};

use serde_json::{Value, json};

use super::MAX_MASKS;
use crate::{Chromium, DriverError as Error, Result};

#[derive(PartialEq, Eq)]
pub(super) enum SelectedMasks {
    Exact(BTreeSet<u32>),
    Viewport,
}

// Chromium validates the full CSS grammar. Exclude pseudo-states whose matches
// can change without a DOM mutation during a frozen capture.
pub fn valid_mask_selector(selector: &str) -> bool {
    if selector.trim().is_empty()
        || selector.encode_utf16().count() > 512
        || selector.chars().any(char::is_control)
    {
        return false;
    }
    let mut chars = selector.chars().peekable();
    let mut attribute = false;
    let mut quote = None;
    while let Some(character) = chars.next() {
        if character == '\\' {
            if chars.next().is_none() {
                return false;
            }
            continue;
        }
        if let Some(delimiter) = quote {
            if character == delimiter {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            '/' if chars.peek() == Some(&'*') => return false,
            '[' if attribute => return false,
            '[' => attribute = true,
            ']' if !attribute => return false,
            ']' => attribute = false,
            ':' if !attribute => {
                let name: String = std::iter::from_fn(|| {
                    chars.next_if(|character| character.is_ascii_alphabetic() || *character == '-')
                })
                .collect();
                if !matches!(
                    name.to_ascii_lowercase().as_str(),
                    "root"
                        | "scope"
                        | "empty"
                        | "first-child"
                        | "last-child"
                        | "only-child"
                        | "nth-child"
                        | "nth-last-child"
                        | "first-of-type"
                        | "last-of-type"
                        | "only-of-type"
                        | "nth-of-type"
                        | "nth-last-of-type"
                        | "is"
                        | "where"
                        | "not"
                        | "has"
                ) || chars.peek().is_some_and(|character| {
                    character.is_ascii_digit() || *character == '_' || *character == '\\'
                }) {
                    return false;
                }
            }
            _ => {}
        }
    }
    !attribute && quote.is_none()
}

impl Chromium {
    pub(super) fn selected_masks(
        &mut self,
        selectors: &[String],
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<SelectedMasks> {
        if selectors.is_empty() {
            return Ok(SelectedMasks::Exact(BTreeSet::new()));
        }
        let root = self.command(
            "DOM.getDocument",
            json!({"depth":0, "pierce":false}),
            until,
            cancel,
        )?;
        let root = node_id(&root["root"]["nodeId"])?;
        let mut frontend = BTreeSet::new();
        for selector in selectors {
            let result = self
                .command(
                    "DOM.querySelectorAll",
                    json!({"nodeId":root,"selector":selector}),
                    until,
                    cancel,
                )
                .map_err(|error| {
                    if error == Error::Unsupported {
                        Error::Denied
                    } else {
                        error
                    }
                })?;
            let ids = result["nodeIds"].as_array().ok_or(Error::Denied)?;
            if ids.len() > MAX_MASKS {
                return Ok(SelectedMasks::Viewport);
            }
            for value in ids {
                frontend.insert(node_id(value)?);
            }
            if frontend.len() > MAX_MASKS {
                return Ok(SelectedMasks::Viewport);
            }
        }
        let mut backend = BTreeSet::new();
        for id in frontend {
            let result = self.command(
                "DOM.describeNode",
                json!({"nodeId":id,"depth":0,"pierce":false}),
                until,
                cancel,
            )?;
            let node = &result["node"];
            if node["nodeType"].as_u64() != Some(1)
                || !backend.insert(node_id(&node["backendNodeId"])?)
            {
                return Err(Error::Denied);
            }
        }
        Ok(SelectedMasks::Exact(backend))
    }
}

fn node_id(value: &Value) -> Result<u32> {
    value
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .filter(|id| *id != 0)
        .ok_or(Error::Denied)
}

#[cfg(test)]
mod tests {
    use super::valid_mask_selector;

    #[test]
    fn selector_validation_allows_static_structure_and_excludes_dynamic_states() {
        for selector in [
            "#card .private",
            "[href^='https:']",
            "main:has(> :is(.secret,[data:key]))",
            "#escaped\\:id",
            "article:nth-child(2n of .private)",
            "#café",
        ] {
            assert!(valid_mask_selector(selector), "{selector}");
        }
        for selector in [
            "",
            " #bad\\",
            "[broken='value'",
            "a:hover",
            "::before",
            ":visited",
            ":has(:focus)",
            ":root\\31",
            "a\n .private",
            ":state(example)",
            "/*[*/ :hover /*]*/",
        ] {
            assert!(!valid_mask_selector(selector), "{selector}");
        }
    }
}
