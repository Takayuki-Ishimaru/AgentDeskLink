use serde_json::Value;
use std::ops::Range;
use toml_edit::{Document, Key, Table};

pub fn edit(source: &str, request: &Value) -> Option<String> {
    let document = Document::parse(source).ok()?;
    let map = request["map"].as_str()?;
    let name = request["name"].as_str()?;
    let parent = document.get(map).map(|item| item.as_table());
    let parent = match parent {
        Some(Some(table)) => Some(table),
        Some(None) => return None,
        None => None,
    };
    let entry = parent.and_then(|table| table.get(name));

    let edited = match request["action"].as_str()? {
        "insert" if entry.is_none() => insert(source, map, name, request),
        action @ ("enable" | "remove" | "replace") => {
            let table = entry?.as_table()?;
            if table.is_dotted() || table.is_implicit() {
                return None;
            }
            match action {
                "enable" => enable(source, table, None),
                "replace" => enable(source, table, Some(request)),
                _ => remove(source, table),
            }
        }
        _ => None,
    }?;
    Document::parse(edited.as_str()).ok()?;
    Some(edited)
}

fn insert(source: &str, map: &str, name: &str, request: &Value) -> Option<String> {
    let command = basic_string(request["command"].as_str()?)?;
    let args = arguments(request)?;
    let map = Key::new(map).display_repr().into_owned();
    let name = Key::new(name).display_repr().into_owned();
    let eol = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let separator = if source.is_empty() || source.ends_with('\n') {
        ""
    } else {
        eol
    };
    Some(format!(
        "{source}{separator}[{map}.{name}]{eol}command = {command}{eol}args = {args}{eol}"
    ))
}

fn arguments(request: &Value) -> Option<String> {
    let items = request["args"]
        .as_array()?
        .iter()
        .map(|value| basic_string(value.as_str()?))
        .collect::<Option<Vec<_>>>()?
        .join(", ");
    Some(format!("[{items}]"))
}

// JSON's string escapes are also TOML basic string escapes. TOML additionally
// requires escaping DEL. Keep embedded newlines out of physical config lines.
fn basic_string(value: &str) -> Option<String> {
    Some(
        serde_json::to_string(value)
            .ok()?
            .replace('\u{7f}', "\\u007f"),
    )
}

fn enable(source: &str, table: &Table, replacement: Option<&Value>) -> Option<String> {
    let mut edits = Vec::new();
    let command;
    let args;
    if let Some(replacement) = replacement {
        let old_command = table.get("command")?.as_value()?;
        let old_args = table.get("args")?.as_value()?;
        old_command.as_str()?;
        old_args.as_array()?;
        command = basic_string(replacement["command"].as_str()?)?;
        args = arguments(replacement)?;
        edits.push((old_command.span()?, command.as_str()));
        edits.push((old_args.span()?, args.as_str()));
    }
    for (key, previous, replacement) in [("disabled", true, "false"), ("enabled", false, "true")] {
        if let Some(value) = table.get(key).and_then(|item| item.as_value())
            && value.as_bool() == Some(previous)
        {
            edits.push((value.span()?, replacement));
        }
    }
    crate::apply_splices(source, edits)
}

fn remove(source: &str, table: &Table) -> Option<String> {
    let mut edits = Vec::new();
    section_lines(source, table, &mut edits)?;
    crate::apply_splices(source, edits.into_iter().map(|range| (range, "")).collect())
}

fn section_lines(source: &str, table: &Table, edits: &mut Vec<Range<usize>>) -> Option<()> {
    if !table.is_implicit() {
        edits.push(full_lines(source, table.span()?)?);
    }
    for (path, value) in table.get_values() {
        let start = path.last()?.span()?.start;
        let end = value.span()?.end;
        edits.push(full_lines(source, start..end)?);
    }
    for (_, item) in table.iter() {
        if let Some(child) = item.as_table().filter(|child| !child.is_dotted()) {
            section_lines(source, child, edits)?;
        } else if let Some(tables) = item.as_array_of_tables() {
            for child in tables.iter() {
                section_lines(source, child, edits)?;
            }
        }
    }
    Some(())
}

fn full_lines(source: &str, span: Range<usize>) -> Option<Range<usize>> {
    let start = source
        .get(..span.start)?
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let end = source
        .get(span.end..)?
        .find('\n')
        .map_or(source.len(), |index| span.end + index + 1);
    Some(start..end)
}
