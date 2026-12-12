use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueryError {
    Invalid,
}

fn by_id(rows: &[Value]) -> Result<BTreeMap<&str, &Value>, QueryError> {
    let mut indexed = BTreeMap::new();
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(QueryError::Invalid)?;
        if indexed.insert(id, row).is_some() {
            return Err(QueryError::Invalid);
        }
    }
    Ok(indexed)
}

/// Compare snapshots whose rows have already passed the caller's redaction.
pub fn delta(before: &[Value], after: &[Value]) -> Result<Vec<Value>, QueryError> {
    let before = by_id(before)?;
    let after = by_id(after)?;
    let mut added = Vec::new();
    let mut changed = Vec::new();
    for (id, row) in &after {
        match before.get(id) {
            None => added.push(json!({"op":"added","id":id,"element":row})),
            Some(previous) if previous != row => {
                changed.push(json!({"op":"changed","id":id,"element":row}))
            }
            _ => {}
        }
    }
    added.extend(changed);
    added.extend(
        before
            .keys()
            .filter(|id| !after.contains_key(*id))
            .map(|id| json!({"op":"removed","id":id})),
    );
    Ok(added)
}

pub struct TextSlice<'a> {
    pub content: &'a str,
    pub total_length: usize,
    pub next_offset: Option<usize>,
}

/// Select a whole-character page using the UTF-16 offsets of the MCP contract.
pub fn text_slice(text: &str, offset: usize, length: usize) -> Result<TextSlice<'_>, QueryError> {
    if !(1..=16_384).contains(&length) {
        return Err(QueryError::Invalid);
    }
    let mut units = 0;
    let mut start = None;
    let mut end = None;
    for (byte, width) in text
        .char_indices()
        .map(|(byte, ch)| (byte, ch.len_utf16()))
        .chain(std::iter::once((text.len(), 0)))
    {
        if units == offset {
            start = Some(byte);
        }
        if units >= offset && units - offset <= length {
            end = Some((byte, units));
        }
        units += width;
    }
    let (start, (end, next)) = start.zip(end).ok_or(QueryError::Invalid)?;
    if start == end && next < units {
        return Err(QueryError::Invalid);
    }
    Ok(TextSlice {
        content: &text[start..end],
        total_length: units,
        next_offset: (next < units).then_some(next),
    })
}
