use crate::jsonc_edit;
use crate::jsonc_syntax::{Cursor, Kind, Property, Span};
use crate::jsonc_utf16::{parser_source, string_units};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(PartialEq, Eq)]
enum Status {
    Absent,
    Foreign,
    Enabled,
    Disabled,
}

struct Document {
    container: Span,
    properties: Vec<Property>,
    has_map: bool,
    managed: Option<usize>,
}

const INVALID_JSON: &str = "refusing: config has invalid JSON syntax";

fn document(source: &str, scratch: &str, map: &str, name: &str) -> Result<Document, String> {
    let root = Cursor::document(scratch).ok_or_else(|| INVALID_JSON.to_owned())?;
    if root.kind != Kind::Object {
        return Err("refusing: config root is not an object".to_owned());
    }
    let props = Cursor::properties(scratch, &root).ok_or_else(|| INVALID_JSON.to_owned())?;
    let mut sections = props.iter().filter(|p| name_is(source, p, map));
    let Some(section) = sections.next() else {
        return Ok(Document {
            container: root,
            properties: props,
            has_map: false,
            managed: None,
        });
    };
    let duplicate = || format!("refusing: config has more than one \"{map}\" section");
    if sections.next().is_some() {
        return Err(duplicate());
    }
    let properties = Cursor::properties(scratch, &section.value)
        .ok_or_else(|| format!("refusing: \"{map}\" is not an object"))?;
    let mut names = HashSet::new();
    let mut managed = None;
    for (index, p) in properties.iter().enumerate() {
        let units = string_units(&source[p.name.clone()]).ok_or_else(|| INVALID_JSON.to_owned())?;
        if units.iter().copied().eq(name.encode_utf16()) {
            managed = Some(index);
        }
        if !names.insert(units) {
            return Err(duplicate());
        }
    }
    Ok(Document {
        container: Span {
            kind: section.value.kind,
            bytes: section.value.bytes.clone(),
        },
        properties,
        has_map: true,
        managed,
    })
}

fn name_is(source: &str, property: &Property, name: &str) -> bool {
    let token = &source[property.name.clone()];
    if token.as_bytes().contains(&b'\\') {
        return string_units(token).is_some_and(|units| units.into_iter().eq(name.encode_utf16()));
    }
    token[1..token.len() - 1] == *name
}

fn field<'a>(source: &str, fields: &'a [Property], name: &str) -> Option<&'a Span> {
    // Like JSON.parse, a later duplicate field inside a registration wins.
    fields
        .iter()
        .rev()
        .find(|p| name_is(source, p, name))
        .map(|p| &p.value)
}

fn same_string(source: &str, actual: &Span, expected: &str, wanted: &Span) -> bool {
    actual.kind == Kind::String
        && wanted.kind == Kind::String
        && string_units(&source[actual.bytes.clone()])
            .is_some_and(|units| string_units(&expected[wanted.bytes.clone()]) == Some(units))
}

fn owns_registration(
    source: &str,
    scratch: &str,
    fields: &[Property],
    expected: &str,
) -> Option<bool> {
    let expected_scratch = parser_source(expected);
    let root = Cursor::document(&expected_scratch)?;
    let props = Cursor::properties(&expected_scratch, &root)?;
    let command = field(source, fields, "command")?;
    let wanted_command = field(expected, &props, "command")?;
    if !same_string(source, command, expected, wanted_command) {
        return Some(false);
    }
    let args = Cursor::elements(scratch, field(source, fields, "args")?)?;
    let wanted_args = Cursor::elements(&expected_scratch, field(expected, &props, "args")?)?;
    Some(
        args.len() == wanted_args.len()
            && args
                .iter()
                .zip(&wanted_args)
                .all(|(a, e)| same_string(source, a, expected, e)),
    )
}

fn flags<'a>(source: &str, fields: &'a [Property]) -> (Option<&'a Span>, Option<&'a Span>) {
    (
        field(source, fields, "disabled").filter(|flag| flag.kind == Kind::Boolean(true)),
        field(source, fields, "enabled").filter(|flag| flag.kind == Kind::Boolean(false)),
    )
}

fn status(source: &str, scratch: &str, fields: Option<&[Property]>, expected: &str) -> Status {
    let Some(fields) = fields else {
        return Status::Foreign;
    };
    if owns_registration(source, scratch, fields, expected) != Some(true) {
        return Status::Foreign;
    }
    let (disabled, enabled) = flags(source, fields);
    if disabled.is_some() || enabled.is_some() {
        Status::Disabled
    } else {
        Status::Enabled
    }
}

pub fn inspect(source: &str, request: &Value) -> Option<Vec<u8>> {
    let scratch = parser_source(source);
    let map = request["map"].as_str()?;
    let name = request["name"].as_str()?;
    let expected = request["registration"].as_str()?;
    let result = match document(source, &scratch, map, name) {
        Ok(doc) => {
            let status = doc.managed.map_or(Status::Absent, |index| {
                let fields = Cursor::properties(&scratch, &doc.properties[index].value);
                status(source, &scratch, fields.as_deref(), expected)
            });
            json!({ "status": match status {
                Status::Absent => "absent",
                Status::Foreign => "conflict",
                Status::Enabled => "enabled",
                Status::Disabled => "disabled",
            } })
        }
        Err(error) => json!({ "error": error }),
    };
    serde_json::to_vec(&result).ok()
}

pub fn edit(source: &str, request: &Value) -> Option<String> {
    let source = if source.is_empty() { "{}\n" } else { source };
    let scratch = parser_source(source);
    let map = request["map"].as_str()?;
    let name = request["name"].as_str()?;
    let expected = request["registration"].as_str()?;
    let doc = document(source, &scratch, map, name).ok()?;
    let close = doc.container.bytes.end - 1;
    match (request["action"].as_str()?, doc.managed) {
        ("insert", None) => jsonc_edit::insert(
            source,
            doc.container.bytes.start..close,
            doc.properties.last().map(|p| p.value.bytes.end),
            (!doc.has_map).then_some(map),
            name,
            expected,
        ),
        (action @ ("enable" | "remove" | "replace"), Some(index)) => {
            let entry = &doc.properties[index];
            let fields = Cursor::properties(&scratch, &entry.value)?;
            if status(source, &scratch, Some(&fields), expected) == Status::Foreign {
                return None;
            }
            if action == "enable" {
                let (disabled, enabled) = flags(source, &fields);
                return jsonc_edit::enable(
                    source,
                    disabled.map(|flag| flag.bytes.clone()),
                    enabled.map(|flag| flag.bytes.clone()),
                );
            }
            if action == "replace" {
                return replace_registration(source, &fields, request["replacement"].as_str()?);
            }
            let previous = index
                .checked_sub(1)
                .map(|i| doc.properties[i].value.bytes.end);
            let next = doc.properties.get(index + 1).map(|p| p.name.start);
            jsonc_edit::remove(
                source,
                entry.name.start..entry.value.bytes.end,
                previous,
                next,
                close,
            )
        }
        _ => None,
    }
}

fn replace_registration(source: &str, fields: &[Property], replacement: &str) -> Option<String> {
    let scratch = parser_source(replacement);
    let root = Cursor::document(&scratch)?;
    let next = Cursor::properties(&scratch, &root)?;
    let command =
        field(replacement, &next, "command").filter(|value| value.kind == Kind::String)?;
    let args = field(replacement, &next, "args")?;
    if Cursor::elements(&scratch, args)?
        .iter()
        .any(|item| item.kind != Kind::String)
    {
        return None;
    }
    let mut edits = vec![
        (
            field(source, fields, "command")?.bytes.clone(),
            &replacement[command.bytes.clone()],
        ),
        (
            field(source, fields, "args")?.bytes.clone(),
            &replacement[args.bytes.clone()],
        ),
    ];
    let (disabled, enabled) = flags(source, fields);
    if let Some(disabled) = disabled {
        edits.push((disabled.bytes.clone(), "false"));
    }
    if let Some(enabled) = enabled {
        edits.push((enabled.bytes.clone(), "true"));
    }
    crate::apply_splices(source, edits)
}
