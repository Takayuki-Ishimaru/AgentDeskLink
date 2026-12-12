use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    CreateWorld {
        frame_id: String,
        group: String,
    },
    InstallGuard {
        context: u32,
        group: String,
        code: String,
        key: String,
        secret: String,
    },
    CreateStore {
        context: u32,
        group: String,
        code: String,
        key: String,
    },
    InspectStore {
        object: String,
        group: String,
        code: String,
    },
    InspectElement {
        object: String,
        group: String,
        code: String,
    },
    ResolveNode {
        context: u32,
        group: String,
        backend_node_id: u32,
    },
    InspectNode {
        object: String,
        group: String,
        code: String,
    },
    ReleaseGroup {
        group: String,
    },
    ReleaseNode {
        object: String,
    },
}

pub fn params(command: Command) -> Value {
    match command {
        Command::CreateWorld { frame_id, group } => {
            json!({ "frameId": frame_id, "worldName": group })
        }
        Command::InstallGuard {
            context,
            group,
            code,
            key,
            secret,
        } => {
            let options = json!({"key": key, "registrationSecret": secret});
            json!({"contextId": context, "objectGroup": group, "returnByValue": true,
                "expression": format!("void ({code})({options})")})
        }
        Command::CreateStore {
            context,
            group,
            code,
            key,
        } => {
            let key = json!(key);
            json!({"contextId": context, "objectGroup": group, "expression": format!("({code})({key})")})
        }
        Command::InspectStore {
            object,
            group,
            code,
        } => call(
            object,
            group,
            format!(
                "function(arg){{if(!this.integrity.check())throw new Error('ADL_UNTRUSTED_DOM');return ({code})(this,arg);}}"
            ),
        ),
        Command::InspectElement {
            object,
            group,
            code,
        } => call(
            object,
            group,
            format!(
                "function(id,arg){{if(!this.integrity.check())throw new Error('ADL_UNTRUSTED_DOM');const node=this.nodes.get(id);if(!node||!Reflect.get(Object.getPrototypeOf(node),'isConnected',node))throw new Error('ADL_MISSING');return ({code})(node,arg);}}"
            ),
        ),
        Command::ResolveNode {
            context,
            group,
            backend_node_id,
        } => json!({
            "backendNodeId": backend_node_id, "executionContextId": context, "objectGroup": group,
        }),
        Command::InspectNode {
            object,
            group,
            code,
        } => call(
            object,
            group,
            format!("function(arg){{return ({code})(this,arg);}}"),
        ),
        Command::ReleaseGroup { group } => json!({"objectGroup": group}),
        Command::ReleaseNode { object } => json!({"objectId": object}),
    }
}

fn call(object: String, group: String, function: String) -> Value {
    json!({
        "objectId": object, "objectGroup": group, "functionDeclaration": function,
        "returnByValue": true, "awaitPromise": true,
    })
}

pub fn exception_code(description: &str) -> &'static str {
    match description.split('\n').next() {
        Some("Error: ADL_MISSING") => "E_TARGET_NOT_FOUND",
        Some("Error: Snapshot field limit") => "E_RESOURCE_LIMIT",
        _ => "E_PRIVACY_BLOCKED",
    }
}

pub fn document_identity(frame_id: String, loader_id: String) -> Option<String> {
    if frame_id.is_empty() || loader_id.is_empty() {
        return None;
    }
    Some(json!([frame_id, loader_id]).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_selectors_and_arguments_remain_values_in_cdp() {
        let value = params(Command::InspectElement {
            object: "object".into(),
            group: "group".into(),
            code: "el => el.textContent".into(),
        });
        assert_eq!(value["objectId"], "object");
        assert_eq!(value["objectGroup"], "group");
        assert_eq!(value["returnByValue"], true);
        assert_eq!(value["awaitPromise"], true);
        let expression = value["functionDeclaration"].as_str().unwrap();
        assert!(expression.starts_with("function(id,arg){if(!this.integrity.check())"));
        assert!(expression.contains("this.nodes.get(id)"));
        assert!(expression.ends_with("(el => el.textContent)(node,arg);}"));
        assert!(value.get("arguments").is_none());
    }

    #[test]
    fn exception_codes_are_bounded_and_document_identity_keeps_both_ids() {
        assert_eq!(
            exception_code("Error: ADL_MISSING\nframe details"),
            "E_TARGET_NOT_FOUND"
        );
        assert_eq!(
            exception_code("Error: Snapshot field limit"),
            "E_RESOURCE_LIMIT"
        );
        assert_eq!(
            exception_code("Error: Snapshot field limitX"),
            "E_PRIVACY_BLOCKED"
        );
        assert_eq!(
            document_identity("f".into(), "l".into()).unwrap(),
            "[\"f\",\"l\"]"
        );
        assert!(document_identity("f".into(), "".into()).is_none());
    }
}
