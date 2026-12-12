use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageError {
    Invalid,
    RowTooLarge,
}

/// Render a page of already-redacted rows within an exact UTF-8 JSON budget.
/// The returned offset points to the first row omitted from the page.
pub fn page(
    meta: &Map<String, Value>,
    rows: &[Value],
    start: usize,
    budget: usize,
    next_token: &str,
) -> Result<(Value, usize), PageError> {
    let pending = rows.get(start..).ok_or(PageError::Invalid)?;
    if meta.contains_key("elements")
        || meta.contains_key("next_cursor")
        || meta
            .get("truncated")
            .is_some_and(|value| !value.is_boolean())
    {
        return Err(PageError::Invalid);
    }
    let mut body = Value::Object(meta.clone());
    body["elements"] = Value::Array(Vec::new());
    let empty_size = body.to_string().len();
    if empty_size > budget {
        return Err(PageError::Invalid);
    }
    // Check the complete page first. Fitting every row can cost less than
    // returning almost every row together with a continuation token.
    let mut sizes = Vec::new();
    let mut left = budget - empty_size;
    for (index, row) in pending.iter().enumerate() {
        let size = row.to_string().len() + usize::from(index > 0);
        let Some(remaining) = left.checked_sub(size) else {
            break;
        };
        left = remaining;
        sizes.push(size);
    }
    let count = if sizes.len() == pending.len() {
        pending.len()
    } else {
        if next_token.is_empty() {
            return Err(PageError::Invalid);
        }
        body["truncated"] = Value::Bool(true);
        body["next_cursor"] = Value::String(next_token.to_owned());
        // The larger continuation envelope can only reduce the fitting prefix.
        let mut left = budget
            .checked_sub(body.to_string().len())
            .ok_or(PageError::RowTooLarge)?;
        let mut count = 0;
        for size in sizes {
            let Some(remaining) = left.checked_sub(size) else {
                break;
            };
            left = remaining;
            count += 1;
        }
        if count == 0 {
            return Err(PageError::RowTooLarge);
        }
        count
    };
    body["elements"] = Value::Array(pending[..count].to_vec());
    Ok((body, start + count))
}
