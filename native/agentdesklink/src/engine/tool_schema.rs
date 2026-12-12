//! Tool definitions are sent to the model with every session, so the JSON Schema a tool advertises
//! leaves out what the server enforces anyway and what a caller never decides on: string-length and
//! array-size bounds, `additionalProperties: false`, `minimum: 0` and maxima of 1000 or more (pixel,
//! byte and millisecond limits). Enums, required lists, structure and every other bound stay.
//! Validation is unchanged: the engine still decodes every call and refuses an unknown key, an
//! over-long string or an out-of-range number exactly as before.

use serde_json::{Value, json};

/// The fields `include` accepts on `adl_observe`: the decoder's own list.
pub(super) const INCLUDE_FIELDS: [&str; 24] = super::observation_output::FIELDS;

/// Bytes the definitions of every tool may take together.
#[cfg(test)]
const SIZE_LIMIT: usize = 14_000;
/// The same for the default (read-only browser) configuration; the old server kept 9200.
#[cfg(test)]
const SIZE_LIMIT_DEFAULT: usize = 9_200;

fn tidy(node: &mut Value, in_properties: bool) {
    match node {
        Value::Array(items) => items.iter_mut().for_each(|item| tidy(item, false)),
        Value::Object(map) => {
            if !in_properties {
                map.retain(|key, value| {
                    !(matches!(key.as_str(), "minLength" | "maxLength" | "minItems" | "maxItems")
                        || (key == "additionalProperties" && *value == json!(false))
                        || (key == "minimum" && value.as_u64() == Some(0))
                        || (matches!(key.as_str(), "maximum" | "exclusiveMaximum")
                            && value.as_u64().is_some_and(|number| number >= 1000)))
                });
            }
            for (key, value) in map.iter_mut() {
                // Property names are data, not keywords.
                tidy(value, !in_properties && key == "properties");
            }
        }
        _ => {}
    }
}

fn property<'a>(tool: &'a mut Value, name: &str) -> Option<&'a mut Value> {
    tool.get_mut("inputSchema")?.get_mut("properties")?.get_mut(name)
}

/// Applies the size policy and the constraints the lean schema keeps to the tool list.
pub(super) fn polish(tools: &mut [Value]) {
    for tool in tools.iter_mut() {
        let name = tool["name"].as_str().unwrap_or_default().to_owned();
        tidy(tool, false);
        match name.as_str() {
            "adl_open" => {
                if let Some(url) = property(tool, "url") {
                    *url = json!({"type":"string","minLength":1,"maxLength":2048});
                }
                if let Some(mode) = property(tool, "mode") {
                    mode["default"] = json!("strict_isolated");
                }
            }
            "adl_observe" => {
                if let Some(include) = property(tool, "include") {
                    *include = json!({"type":"array","items":{"enum":INCLUDE_FIELDS}});
                }
                if let Some(since) = property(tool, "since_revision") {
                    since["minimum"] = json!(1);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tidy_drops_what_the_engine_enforces_and_keeps_structure() {
        let mut tool = json!({"inputSchema":{"type":"object","additionalProperties":false,"required":["a"],
            "properties":{"maxLength":{"type":"string","maxLength":9,"minLength":1},
                "n":{"type":"integer","minimum":0,"maximum":32000},"m":{"type":"integer","minimum":1,"maximum":64},
                "list":{"type":"array","maxItems":3,"items":{"type":"object","additionalProperties":false,"properties":{}}},
                "e":{"enum":["x","y"]}}}});
        tidy(&mut tool, false);
        let schema = &tool["inputSchema"];
        assert!(schema.get("additionalProperties").is_none());
        assert_eq!(schema["required"], json!(["a"]));
        // a property that is named like a keyword stays
        assert_eq!(schema["properties"]["maxLength"], json!({"type":"string"}));
        assert_eq!(schema["properties"]["n"], json!({"type":"integer"}));
        assert_eq!(schema["properties"]["m"], json!({"type":"integer","minimum":1,"maximum":64}));
        assert_eq!(schema["properties"]["list"]["items"], json!({"type":"object","properties":{}}));
        assert_eq!(schema["properties"]["e"], json!({"enum":["x","y"]}));
    }

    fn bytes(tools: &[Value]) -> usize {
        serde_json::to_string(tools).unwrap().len()
    }

    #[test]
    fn the_largest_tool_list_fits_the_size_guard_and_keeps_its_constraints() {
        let mut small = super::super::tools(false, false, false, false, false, false, false, false, false);
        polish(&mut small);
        eprintln!("default tools/list bytes: {} ({} tools)", bytes(&small), small.len());
        assert!(bytes(&small) <= SIZE_LIMIT_DEFAULT, "{}", bytes(&small));
        let mut full = super::super::tools(true, true, true, true, true, true, true, true, true);
        let before = bytes(&full);
        polish(&mut full);
        let after = bytes(&full);
        eprintln!("tools/list bytes: before {before}, after {after}");
        assert!(after <= SIZE_LIMIT, "tool definitions take {after} bytes (limit {SIZE_LIMIT})");
        assert!(after < before);
        let find = |name: &str| full.iter().find(|tool| tool["name"] == name).unwrap().clone();
        let open = &find("adl_open")["inputSchema"]["properties"];
        assert_eq!(open["mode"]["default"], "strict_isolated");
        assert_eq!(open["url"]["maxLength"], 2048);
        let observe = &find("adl_observe")["inputSchema"]["properties"];
        assert_eq!(observe["since_revision"]["minimum"], 1);
        assert_eq!(observe["include"]["items"]["enum"].as_array().unwrap().len(), INCLUDE_FIELDS.len());
        let act = &find("adl_act");
        assert!(act["inputSchema"]["properties"]["include_diff"].is_object());
        assert!(act["inputSchema"]["properties"]["expected_target"]["properties"]["role"].is_object());
        let text = act["description"].as_str().unwrap();
        for word in ["warnings", "reason", "save", "include_diff", "expected_target"] {
            assert!(text.contains(word), "{word}");
        }
        for tool in &full {
            assert!(tool["inputSchema"].get("additionalProperties").is_none(), "{}", tool["name"]);
        }
    }

    #[test]
    fn every_advertised_include_field_is_accepted_by_the_decoder() {
        for field in INCLUDE_FIELDS {
            let parsed = serde_json::from_value::<super::super::observation_output::Include>(json!([field]));
            assert!(parsed.is_ok(), "{field}");
        }
    }
}
