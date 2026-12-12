use serde_json::{Value, json};
use toml_edit::Document;

pub fn read(source: &str, request: &Value) -> Option<Vec<u8>> {
    let map = request["map"].as_str()?;
    let name = request["name"].as_str()?;
    let parsed = match Document::parse(source) {
        Ok(doc) => inspect(&doc, map, name),
        Err(_) => json!({ "error": "refusing: config has invalid TOML syntax" }),
    };
    serde_json::to_vec(&parsed).ok()
}

fn inspect(document: &Document<&str>, map: &str, name: &str) -> Value {
    let Some(parent) = document.get(map) else {
        return json!({});
    };
    let Some(parent) = parent.as_table_like() else {
        return json!({ "error": format!("refusing: \"{map}\" is not a table") });
    };
    let Some(managed) = parent.get(name) else {
        return json!({});
    };
    let Some(table) = managed.as_table_like() else {
        return json!({ "entry": null });
    };
    let args = table.get("args").and_then(|args| {
        Some(
            args.as_array()?
                .iter()
                .map(|arg| arg.as_str())
                .collect::<Vec<_>>(),
        )
    });
    json!({
        "entry": {
            "command": table.get("command").and_then(|value| value.as_str()),
            "args": args,
            "enabled": table.get("enabled").and_then(|value| value.as_bool()),
            "disabled": table.get("disabled").and_then(|value| value.as_bool()),
        }
    })
}
