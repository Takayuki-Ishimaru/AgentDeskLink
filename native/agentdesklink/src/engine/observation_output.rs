use serde::{Deserialize, Deserializer, de};
use serde_json::{Map, Value};
use std::fmt::Write as _;

pub(super) const FIELDS: [&str; 24] = [
    "id",
    "role",
    "name",
    "value",
    "enabled",
    "checked",
    "selected",
    "expanded",
    "options",
    "options_total",
    "options_truncation",
    "redaction_reasons",
    "parent_id",
    "name_truncated",
    "text_length",
    "href",
    "value_truncated",
    "min",
    "max",
    "step",
    "level",
    "column",
    "header",
    "editable",
];

fn legacy_space(c: char) -> bool {
    matches!(c, '\u{0009}'..='\u{000d}' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Include(Vec<&'static str>);

impl<'de> Deserialize<'de> for Include {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let requested = Vec::<String>::deserialize(de)?;
        let mut fields = Vec::new();
        for raw in requested {
            let raw = raw.trim_matches(legacy_space).to_lowercase();
            let field = FIELDS
                .iter()
                .copied()
                .find(|field| *field == raw)
                .ok_or_else(|| de::Error::custom("unknown observation include field"))?;
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        Ok(Self(fields))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Format {
    #[default]
    Json,
    Compact,
    Lines,
}

impl Format {
    fn lines(self) -> bool {
        self == Self::Lines
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Output {
    pub include: Option<Include>,
    pub format: Option<Format>,
}

pub(super) struct RenderedRows {
    pub values: Vec<Value>,
    pub ids: Vec<Option<String>>,
    /// The row's name or value is clipped (whatever the projection keeps).
    pub clipped: Vec<bool>,
}

impl Output {
    pub(super) fn native_default(&self) -> bool {
        self.include.is_none() && self.format.is_none()
    }

    pub(super) fn lines(&self) -> bool {
        self.format.unwrap_or_default().lines()
    }

    pub(super) fn key(&self, changes: bool) -> &'static str {
        if self.lines() {
            "lines"
        } else if changes {
            "changes"
        } else {
            "elements"
        }
    }

    pub(super) fn hides_full_ids(&self) -> bool {
        !self.lines()
            && self
                .include
                .as_ref()
                .is_some_and(|field| !field.0.contains(&"id"))
    }

    pub(super) fn accepts(&self, requested: &Self) -> bool {
        requested
            .include
            .as_ref()
            .is_none_or(|include| self.include.as_ref() == Some(include))
            && requested.format.is_none_or(|format| {
                !self.native_default() && self.format.unwrap_or_default() == format
            })
    }

    pub(super) fn complete_size(
        &self,
        meta: &Map<String, Value>,
        rows: &[Value],
        changes: bool,
    ) -> usize {
        let mut body = meta.clone();
        body.insert(
            "representation".into(),
            Value::String(if changes { "delta" } else { "full" }.into()),
        );
        if !changes {
            body.insert("reset".into(), Value::Bool(true));
        }
        body.insert(
            self.key(changes).into(),
            Value::Array(self.render_rows(rows, changes).values),
        );
        Value::Object(body).to_string().len()
    }

    fn project(&self, input: &Map<String, Value>) -> Map<String, Value> {
        let Some(include) = &self.include else {
            return input.clone();
        };
        let mut result: Map<_, _> = include
            .0
            .iter()
            .filter_map(|&field| {
                input
                    .get(field)
                    .filter(|value| !value.is_null())
                    .map(|value| (field.to_owned(), value.clone()))
            })
            .collect();
        if include.0.contains(&"options") {
            for field in ["options_truncated", "options_total", "options_truncation"] {
                if let Some(value) = input.get(field).filter(|value| !value.is_null()) {
                    result.insert(field.into(), value.clone());
                }
            }
        }
        for field in ["hidden_text", "sensitive"] {
            if input.get(field) == Some(&Value::Bool(true)) {
                result.insert(field.into(), Value::Bool(true));
            }
        }
        result
    }

    pub(super) fn render_rows(&self, rows: &[Value], changes: bool) -> RenderedRows {
        let mut values = Vec::with_capacity(rows.len());
        let mut ids = Vec::with_capacity(rows.len());
        let mut clipped = Vec::with_capacity(rows.len());
        for row in rows {
            let identity = row["id"].as_str();
            let element = if changes {
                row.get("element")
            } else {
                Some(row)
            };
            clipped.push(element.and_then(Value::as_object).is_some_and(|item| {
                ["name_truncated", "value_truncated"].iter().any(|key| item.get(*key) == Some(&Value::Bool(true)))
            }));
            let rendered = element.and_then(Value::as_object).map(|item| {
                let mut item = self.project(item);
                if !self.native_default() {
                    lean(&mut item);
                }
                Value::Object(item)
            });
            let delivered =
                rendered.is_some() && (changes || self.lines() || !self.hides_full_ids());
            ids.push(identity.filter(|_| delivered).map(str::to_owned));

            let value = if self.lines() {
                Value::String(self.line(
                    identity.unwrap_or(""),
                    rendered.as_ref(),
                    changes.then(|| row["op"].as_str()).flatten(),
                ))
            } else if changes {
                let mut change = row.clone();
                if let Some(rendered) = rendered {
                    change["element"] = rendered;
                }
                change
            } else {
                rendered.unwrap_or_else(|| row.clone())
            };
            values.push(value);
        }
        RenderedRows { values, ids, clipped }
    }

    fn line(&self, id: &str, element: Option<&Value>, change: Option<&str>) -> String {
        let mut line = match change {
            Some("added") => "+ ".to_owned(),
            Some("removed") => "- ".to_owned(),
            Some("changed") => "~ ".to_owned(),
            _ => String::new(),
        };
        let Some(element) = element.and_then(Value::as_object) else {
            line.push_str(&token(id, bare_id));
            return line;
        };
        let text = |key| element.get(key).and_then(Value::as_str);
        line.push_str(&token(text("id").unwrap_or(id), bare_id));
        line.push(' ');
        line.push_str(&token(text("role").unwrap_or(""), |value| {
            !value.is_empty() && value.bytes().all(|ch| ch.is_ascii_lowercase())
        }));
        line.push(' ');
        line.push_str(&Value::String(text("name").unwrap_or("").into()).to_string());
        let mut add = |key: &str, value: &Value| {
            if matches!(key, "id" | "role" | "name") {
                return;
            }
            let field = if key == "parent_id" {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), |value| token(value, bare_id))
            } else {
                value.to_string()
            };
            let _ = write!(line, " {key}={field}");
        };
        if let Some(include) = &self.include {
            for field in &include.0 {
                if let Some(value) = element.get(*field) {
                    add(field, value);
                }
            }
            for (key, value) in element {
                if !include.0.contains(&key.as_str()) {
                    add(key, value);
                }
            }
        } else {
            for (key, value) in element {
                add(key, value);
            }
        }
        line
    }
}

fn token(value: &str, bare: impl FnOnce(&str) -> bool) -> String {
    if bare(value) {
        value.into()
    } else {
        Value::String(value.into()).to_string()
    }
}

fn bare_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
}

fn lean(item: &mut Map<String, Value>) {
    item.retain(|_, value| !value.is_null());
    if item.get("enabled") == Some(&Value::Bool(true)) {
        item.remove("enabled");
    }
    let role = item.get("role").and_then(Value::as_str);
    let remove_value = item
        .get("value")
        .and_then(Value::as_str)
        .is_some_and(|value| {
            value.is_empty() || (value == "on" && matches!(role, Some("checkbox" | "radio")))
        });
    let remove_selected =
        role == Some("option") && item.get("selected") == Some(&Value::Bool(false));
    if remove_value {
        item.remove("value");
    }
    if remove_selected {
        item.remove("selected");
    }
    if item.get("name_truncated") != Some(&Value::Bool(true))
        && let Some(length) = item.get("text_length").and_then(Value::as_u64)
        && let Some(name) = item.get("name").and_then(Value::as_str)
        && length <= name.encode_utf16().count() as u64
    {
        item.remove("text_length");
    }
    if let Some(options) = item.get_mut("options").and_then(Value::as_array_mut) {
        for option in options.iter_mut().filter_map(Value::as_object_mut) {
            option.retain(|key, value| match key.as_str() {
                "label" | "value" => !value.is_null(),
                "disabled" | "selected" => *value == Value::Bool(true),
                _ => false,
            });
            if option.get("value") == option.get("label") {
                option.remove("value");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn output(include: Value, format: Format) -> Output {
        Output {
            include: Some(serde_json::from_value(include).unwrap()),
            format: Some(format),
        }
    }

    #[test]
    fn include_validates_legacy_whitespace_case_deduplication_and_unknown_fields() {
        let include: Include =
            serde_json::from_value(json!(["\u{feff} Name \t", "name", " ID "])).unwrap();
        assert_eq!(include, Include(vec!["name", "id"]));
        assert_eq!(
            serde_json::from_value::<Include>(json!([])).unwrap(),
            Include(vec![])
        );
        for invalid in [
            json!(null),
            json!("name"),
            json!([false]),
            json!(["depth"]),
            json!(["options_truncated"]),
            json!(["\u{0085}name"]),
        ] {
            assert!(serde_json::from_value::<Include>(invalid).is_err());
        }
        assert!(
            serde_json::from_value::<super::super::Observe>(
                json!({"session_id":"s", "include":null})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::super::Observe>(
                json!({"session_id":"s", "format":"yaml"})
            )
            .is_err()
        );
    }

    #[test]
    fn cursor_output_inherits_omissions_and_rejects_explicit_alias_or_projection_changes() {
        let baseline = output(json!(["id", "name"]), Format::Compact);
        assert!(baseline.accepts(&Output::default()));
        assert!(baseline.accepts(&output(json!([" ID ", "name", "Name"]), Format::Compact)));
        assert!(!baseline.accepts(&output(json!(["id", "name"]), Format::Json)));
        assert!(!baseline.accepts(&output(json!(["name", "id"]), Format::Compact)));
        assert!(!baseline.accepts(&output(json!(["id", "name"]), Format::Lines)));
        assert!(!baseline.accepts(&output(json!([]), Format::Compact)));
        assert!(!Output::default().accepts(&Output {
            include: None,
            format: Some(Format::Json)
        }));
    }

    #[test]
    fn explicit_json_and_compact_keep_the_same_lean_defaults() {
        let rows = [
            json!({"id":"e1","role":"textbox","name":"Public","enabled":true,"value":"","selected":null}),
        ];
        let expected = [json!({"id":"e1","role":"textbox","name":"Public"})];
        for format in [Format::Json, Format::Compact] {
            assert_eq!(
                Output {
                    include: None,
                    format: Some(format)
                }
                .render_rows(&rows, false)
                .values,
                expected
            );
        }
        assert_eq!(Output::default().render_rows(&rows, false).values, rows);
    }

    #[test]
    fn all_formats_keep_protected_flags_and_only_publish_exposed_ids() {
        let source = json!({"id":"e_under","role":"textbox","name":"名","value":"","enabled":true,"selected":null,
            "hidden_text":true,"sensitive":true,"options_truncated":true,"options_total":2,
            "options_truncation":["source_limit"],"options":[{"label":"A","value":"A","disabled":false},{"label":"B","value":"b","selected":true}]});
        let include = json!(["name", "enabled", "selected", "value", "options"]);
        let json = output(include.clone(), Format::Json).render_rows(&[source.clone()], false);
        let compact =
            output(include.clone(), Format::Compact).render_rows(&[source.clone()], false);
        assert_eq!(json.values, compact.values);
        assert_eq!(json.ids, [None]);
        assert_eq!(
            json.values,
            [
                json!({"name":"名","hidden_text":true,"sensitive":true,"options_truncated":true,"options_total":2,
            "options_truncation":["source_limit"],"options":[{"label":"A"},{"label":"B","value":"b","selected":true}]})
            ]
        );
        let lines = output(include, Format::Lines).render_rows(&[source], false);
        assert_eq!(lines.ids, [Some("e_under".into())]);
        assert!(
            lines.values[0]
                .as_str()
                .unwrap()
                .starts_with("e_under \"\" \"名\" options=")
        );
    }

    #[test]
    fn lines_quote_structure_and_removed_delta_keeps_its_marker_but_never_publishes() {
        let include = json!(["role", "name", "parent_id", "value"]);
        let rows = [
            json!({"op":"added","id":"e_1","element":{"id":"e_1","role":"text area","name":"a\nβ=\"","parent_id":"p=x","value":"one\tline"}}),
            json!({"op":"changed","id":"e_2","element":{"id":"e_2","role":"button","name":"B","parent_id":"p-1"}}),
            json!({"op":"removed","id":"e_2\n+ e_3"}),
        ];
        let lines = output(include.clone(), Format::Lines).render_rows(&rows, true);
        assert_eq!(
            lines.values,
            [
                json!("+ e_1 \"text area\" \"a\\nβ=\\\"\" parent_id=\"p=x\" value=\"one\\tline\""),
                json!("~ e_2 button \"B\" parent_id=p-1"),
                json!("- \"e_2\\n+ e_3\""),
            ]
        );
        assert_eq!(lines.ids, [Some("e_1".into()), Some("e_2".into()), None]);
        let json = output(include, Format::Json).render_rows(&rows, true);
        assert_eq!(json.ids, lines.ids);
        assert_eq!(json.values[0]["id"], "e_1");
        assert_eq!(json.values[0]["element"]["id"], Value::Null);
    }
}
