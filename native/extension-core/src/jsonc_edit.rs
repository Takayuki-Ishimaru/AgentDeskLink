use std::ops::Range;

// Scan the trivia between two validated spans. Comments may also contain commas.
fn separator(text: &str, range: Range<usize>) -> Option<usize> {
    let mut rest = text.get(range.clone())?;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
        if let Some(comment) = rest.strip_prefix("//") {
            rest = comment
                .find(['\n', '\r'])
                .map_or("", |line_end| &comment[line_end..]);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/")?.1;
        } else {
            return rest.starts_with(',').then_some(range.end - rest.len());
        }
    }
}

pub fn remove(
    text: &str,
    property: Range<usize>,
    previous: Option<usize>,
    next: Option<usize>,
    close: usize,
) -> Option<String> {
    let sep_after = separator(text, property.end..next.unwrap_or(close));
    let sep = sep_after.or_else(|| separator(text, previous?..property.start));
    if sep.is_none() && (previous.is_some() || next.is_some()) {
        return None;
    }
    let mut changes = vec![(property, "")];
    if let Some(sep) = sep {
        changes.push((sep..sep + 1, ""));
    }
    crate::apply_splices(text, changes)
}

pub fn insert(
    text: &str,
    object: Range<usize>,
    last: Option<usize>,
    new_map: Option<&str>,
    name: &str,
    registration: &str,
) -> Option<String> {
    let key = serde_json::to_string(name).ok()?;
    let value = if let Some(server_map) = new_map {
        let map = serde_json::to_string(server_map).ok()?;
        format!("{map}: {{{key}: {registration}}}")
    } else {
        format!("{key}: {registration}")
    };
    let object_open = object.start;
    let close = object.end;
    if text.as_bytes().get(object_open) != Some(&b'{') || text.as_bytes().get(close) != Some(&b'}')
    {
        return None;
    }
    if object_open >= close {
        return None;
    }
    let mut changes = Vec::with_capacity(2);
    if let Some(last) = last {
        if last <= object_open || last > close {
            return None;
        }
        if separator(text, last..close).is_none() {
            changes.push((last..last, ","));
        }
    }
    let close_line = text[..close]
        .rfind(['\r', '\n'])
        .map_or(0, |index| index + 1);
    let indentation = &text[close_line..close];
    let line_ends_object =
        close_line > object_open && indentation.bytes().all(|ch| ch == b' ' || ch == b'\t');
    let insertion;
    if line_ends_object {
        let eol = if text.contains("\r\n") {
            "\r\n"
        } else if !text.contains('\n') && text.contains('\r') {
            "\r"
        } else {
            "\n"
        };
        insertion = format!("{indentation}  {value}{eol}");
        changes.push((close_line..close_line, &insertion));
    } else {
        changes.push((close..close, &value));
    }
    crate::apply_splices(text, changes)
}

pub fn enable(
    text: &str,
    disabled: Option<Range<usize>>,
    enabled: Option<Range<usize>>,
) -> Option<String> {
    let mut changes = Vec::with_capacity(2);
    if let Some(disabled) = disabled {
        (text.get(disabled.clone())? == "true").then_some(())?;
        changes.push((disabled, "false"));
    }
    if let Some(enabled) = enabled {
        (text.get(enabled.clone())? == "false").then_some(())?;
        changes.push((enabled, "true"));
    }
    crate::apply_splices(text, changes)
}
