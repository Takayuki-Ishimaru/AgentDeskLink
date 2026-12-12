use adl_extension_core::edit_config;
use serde_json::{Value, json};

fn request(action: &str) -> Value {
    json!({
        "action": action,
        "map": "mcpServers",
        "name": "agentdesklink",
        "registration": r#"{"command":"owned\uD800","args":["😀","\uDFFF"]}"#
    })
}

fn inspect(source: &str) -> Value {
    let response = edit_config(3, source.as_bytes(), request("").to_string().as_bytes()).unwrap();
    serde_json::from_slice(&response).unwrap()
}

#[test]
fn syntax_accepts_json_comments_and_trailing_commas_alone() {
    for text in [
        r#"/* configuration */ {"mcpServers":{},"note": [1,2,],"n":-1.2e+9,}"#,
        "// keep \u{a0} in comment\r{\"key\":\"\u{a0} inside strings\"}",
    ] {
        assert_eq!(inspect(text), json!({"status":"absent"}), "{text:?}");
    }
    for text in [
        r#"{"x": {"y":1 "z":2}}"#,
        r#"{"x":[1 2]}"#,
        r#"{"x":}'"#,
        r#"{"x":{,"k":1}}"#,
        r#"{"x":[1,,2]}"#,
        r#"{"x":0x0}"#,
        r#"{"x":01}"#,
        r#"{"x":NaN}"#,
        r#"{"x":+1}"#,
        r#"{"x":.1}"#,
        r#"{"x":"\x41"}"#,
        "{'x':1}",
        "{x:1}",
        "{\"x\":1.}",
        "{\"x\":\u{a0}1}",
        "{\"x\":\u{b}1}",
        "{\"x\":\"raw\ncontrol\"}",
        "{\"x\":1} /* unterminated",
        "{} {}",
        "",
    ] {
        assert_eq!(
            inspect(text),
            json!({"error":"refusing: config has invalid JSON syntax"}),
            "{text:?}"
        );
    }
}

#[test]
fn byte_ranges_and_exact_utf16_survive_nested_comments_and_escaped_key_names() {
    let source = r#"{
  "mcp\u0053ervers": { /* outer , */ "other\ud800": 0, "other\uFFFD": 1,
    "agentdesk\u006cink": {
      "command":"ignored","command":"owned\ud800",
      "args":["\uD83D\uDE00","\udFFF"],"disabled":false,"disabled":true,
      "unmanaged":"\uD800"
    },
  },
}"#;
    assert_eq!(inspect(source), json!({"status":"disabled"}));
    let changed = edit_config(
        0,
        source.as_bytes(),
        request("enable").to_string().as_bytes(),
    )
    .unwrap();
    let changed = String::from_utf8(changed).unwrap();
    assert_eq!(
        changed,
        source.replace("\"disabled\":true", "\"disabled\":false")
    );
    assert_eq!(inspect(&changed), json!({"status":"enabled"}));
    let foreign = source.replace("owned\\ud800", "owned\\uFFFD");
    assert_eq!(inspect(&foreign), json!({"status":"conflict"}));
    assert!(
        edit_config(
            0,
            foreign.as_bytes(),
            request("remove").to_string().as_bytes()
        )
        .is_none()
    );
}

#[test]
fn duplicate_server_keys_and_bad_map_types_are_refused_without_rewriting() {
    for input in [
        r#"{"mcpServers":{},"mcp\u0053ervers":{}}"#,
        r#"{"mcpServers":{"😀":0,"\uD83D\uDE00":1}}"#,
        r#"{"mcpServers":{"\ud800":0,"\uD800":1}}"#,
        r#"{"mcpServers":{"agentdesklink":{},"agentdesk\u006cink":{}}}"#,
    ] {
        assert_eq!(
            inspect(input),
            json!({"error": "refusing: config has more than one \"mcpServers\" section"})
        );
        assert!(
            edit_config(
                0,
                input.as_bytes(),
                request("insert").to_string().as_bytes()
            )
            .is_none()
        );
    }
    assert_eq!(
        inspect("[]"),
        json!({"error":"refusing: config root is not an object"})
    );
    assert_eq!(
        inspect("{\"mcpServers\":null}"),
        json!({"error":"refusing: \"mcpServers\" is not an object"})
    );
}

#[test]
fn unrelated_nested_jsonc_remains_byte_exact_without_recursing_the_call_stack() {
    let source = format!("{{\"nested\":{}0{}}}", "[".repeat(1600), "]".repeat(1600));
    assert_eq!(inspect(&source), json!({"status":"absent"}));
    let edited = edit_config(
        0,
        source.as_bytes(),
        request("insert").to_string().as_bytes(),
    )
    .unwrap();
    let edited = String::from_utf8(edited).unwrap();
    assert!(edited.starts_with(&source[..source.len() - 1]));
    assert_eq!(inspect(&edited), json!({"status":"enabled"}));
}
