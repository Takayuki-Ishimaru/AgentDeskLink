use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use super::{Failure, INVALID, TARGET, UNSUPPORTED};

#[derive(Default)]
pub(super) struct Scope(Vec<Term>);

enum Term {
    Field(&'static str, String),
    Within(String),
    Text {
        value: String,
        include_identity: bool,
    },
}

impl Scope {
    pub(super) fn parse(input: Option<&str>) -> Result<Self, Failure> {
        let mut rest = input.unwrap_or_default();
        if rest.encode_utf16().count() > 512 || rest.contains('\0') {
            return Err(INVALID);
        }
        let mut terms = Vec::new();
        while !rest.is_empty() {
            rest = rest.trim_start_matches(|ch: char| ch.is_whitespace() || ch == ',');
            if rest.is_empty() {
                break;
            }
            let (kind, start) = prefix(rest).unwrap_or(("", rest));
            let (value, tail) = read_value(start)?;
            rest = tail.strip_prefix(',').unwrap_or(tail);
            let value = value.to_lowercase();
            let term = match kind {
                "id" | "element_id" => Term::Field("id", value),
                "role" => Term::Field("role", value),
                "name" => Term::Field("name", value),
                "within" if value.is_empty() => return Err(INVALID),
                "within" => Term::Within(value),
                _ => Term::Text {
                    value,
                    include_identity: kind != "text",
                },
            };
            terms.push(term);
            if terms.len() > 8 {
                return Err(INVALID);
            }
        }
        Ok(Self(terms))
    }

    pub(super) fn select<'a>(
        &self,
        rows: &'a [Value],
        depth: Option<u64>,
        strict: bool,
    ) -> Result<Vec<&'a Value>, Failure> {
        let mut descendants = Vec::new();
        for term in &self.0 {
            if let Term::Within(root) = term {
                let Some(root) = rows.iter().find_map(|row| {
                    let id = row["id"].as_str()?;
                    (id.to_lowercase() == *root).then_some(id)
                }) else {
                    if strict {
                        return Err(TARGET);
                    }
                    return Ok(Vec::new());
                };
                if strict && !rows.iter().any(|row| row.get("depth").is_some()) {
                    return Err(UNSUPPORTED);
                }
                descendants.push(descendants_of(rows, root));
            }
        }
        Ok(rows
            .iter()
            .filter(|row| {
                depth.is_none_or(|limit| row["depth"].as_u64().is_none_or(|d| d <= limit))
                    && descendants
                        .iter()
                        .all(|set| row["id"].as_str().is_some_and(|id| set.contains(id)))
                    && self.0.iter().all(|term| term.matches(row))
            })
            .collect())
    }
}

fn prefix(input: &str) -> Option<(&'static str, &str)> {
    let end = input.find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))?;
    let key = match input[..end].to_ascii_lowercase().as_str() {
        "id" => "id",
        "element_id" => "element_id",
        "role" => "role",
        "name" => "name",
        "text" => "text",
        "within" => "within",
        _ => return None,
    };
    let tail = input[end..].trim_start();
    Some((key, tail.strip_prefix([':', '='])?.trim_start()))
}

fn read_value(input: &str) -> Result<(String, &str), Failure> {
    let Some(quoted) = input.strip_prefix('"') else {
        let split = input.find(',').unwrap_or(input.len());
        return Ok((input[..split].trim().to_owned(), &input[split..]));
    };
    let mut value = String::new();
    let mut chars = quoted.char_indices().peekable();
    while let Some((offset, ch)) = chars.next() {
        match ch {
            '"' => {
                let tail = quoted[offset + 1..].trim_start();
                if !tail.is_empty() && !tail.starts_with(',') {
                    return Err(INVALID);
                }
                return Ok((value, tail));
            }
            '\\' if chars
                .peek()
                .is_some_and(|(_, next)| matches!(next, '"' | '\\')) =>
            {
                value.push(chars.next().unwrap().1);
            }
            _ => value.push(ch),
        }
    }
    Err(INVALID)
}

impl Term {
    fn matches(&self, row: &Value) -> bool {
        match self {
            Self::Field(field, value) => row[*field]
                .as_str()
                .is_some_and(|raw| raw.to_lowercase() == *value),
            Self::Within(_) => true,
            Self::Text {
                value,
                include_identity,
            } => {
                let contains = |input: &Value| {
                    input
                        .as_str()
                        .is_some_and(|text| text.to_lowercase().contains(value))
                };
                value.is_empty()
                    || ["name", "value", "href"]
                        .iter()
                        .any(|key| contains(&row[*key]))
                    || (*include_identity && ["id", "role"].iter().any(|key| contains(&row[*key])))
                    || row["options"].as_array().is_some_and(|options| {
                        options.iter().any(|option| {
                            contains(&option["name"])
                                || contains(&option["label"])
                                || contains(&option["value"])
                        })
                    })
            }
        }
    }
}

fn descendants_of<'a>(rows: &'a [Value], root: &str) -> BTreeSet<&'a str> {
    let parents: BTreeMap<_, _> = rows
        .iter()
        .filter_map(|row| Some((row["id"].as_str()?, row["parent_id"].as_str()?)))
        .collect();
    parents
        .keys()
        .copied()
        .filter(|id| {
            let mut here = *id;
            for _ in 0..64 {
                let Some(parent) = parents.get(here) else {
                    return false;
                };
                if *parent == root {
                    return *id != root;
                }
                here = parent;
            }
            false
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scopes_match_quoted_all_terms_and_redacted_text_only() {
        let rows = [
            json!({"id":"r","role":"region","name":"検索","depth":1}),
            json!({"id":"b","role":"button","name":"V1.0: fixed, rc2","depth":2,"parent_id":"r"}),
            json!({"id":"i","role":"textbox","value":"[redacted]","depth":3,"parent_id":"b"}),
            json!({"id":"other","role":"button","name":"V1.0: fixed, rc2","depth":2}),
        ];
        let scope =
            Scope::parse(Some(r#"role = BUTTON, text:"v1.0: fixed, rc2", within:R"#)).unwrap();
        assert_eq!(scope.select(&rows, Some(2), true).unwrap(), [&rows[1]]);
        let secret = Scope::parse(Some("text:original@example.test")).unwrap();
        assert!(secret.select(&rows, None, true).unwrap().is_empty());
        assert!(matches!(scope.select(&rows[1..], None, true), Err(error) if error.0 == TARGET.0));
        assert!(scope.select(&rows[1..], None, false).unwrap().is_empty());
        for input in [
            r#"text:"unfinished"#,
            r#"name:"a" junk"#,
            "within:",
            "a,b,c,d,e,f,g,h,i",
        ] {
            assert!(Scope::parse(Some(input)).is_err(), "{input}");
        }
    }
}
