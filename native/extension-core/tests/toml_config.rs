use serde_json::Value;
use serde_json::json;

fn edit(source: &str, request: &Value) -> Option<String> {
    let updated =
        adl_extension_core::edit_config(1, source.as_bytes(), request.to_string().as_bytes())?;
    String::from_utf8(updated).ok()
}

#[test]
fn enabling_toggles_only_the_managed_boolean_bytes() {
    let source = concat!(
        "note = \"\"\"keep\r\n[mcp_servers.agentdesklink]\r\nmultiline\"\"\"\r\n",
        "[mcp_servers.\"agentdesklink\"]\r\n",
        "command = \"/old\" # keep\r\nargs = [\"old\"]\r\ndisabled = true # keep this\r\nenabled = false\r\n",
        "more = { flag = false, dt = 1979-05-27T07:32:00Z }\r\n",
        "[other]\r\n# untouched\r\nvalue=3\r\n",
    );
    let updated = edit(
        source,
        &json!({"action":"enable","map":"mcp_servers","name":"agentdesklink"}),
    )
    .unwrap();
    assert_eq!(
        updated,
        source
            .replace("disabled = true #", "disabled = false #")
            .replace("enabled = false\r\n", "enabled = true\r\n")
    );
}

#[test]
fn removal_preserves_interleaved_tables_comments_and_multiline_arrays() {
    let source = concat!(
        "# global\r\n",
        "[mcp_servers.\"agentdesklink\"]\r\ncommand = \"/old\"\r\nargs = [\r\n  [1,2],\r\n  [3,4]\r\n]\r\n",
        "# foreign heading\r\n[other]\r\n# keep\r\nvalue=3\r\n",
        "[mcp_servers.agentdesklink.nested]\r\nunrelated_to_other=true\r\n",
        "rules.first = 'one'\r\nrules.second = 'two'\r\n",
        "# another heading\r\n[[models]]\r\nid=\"other\"\r\n",
        "[[mcp_servers.agentdesklink.rules]]\r\nrule=\"one\"\r\n",
        "[[mcp_servers.agentdesklink.rules]]\r\nrule=\"two\"\r\n",
    );
    let updated = edit(
        source,
        &json!({"action":"remove","map":"mcp_servers","name":"agentdesklink"}),
    )
    .unwrap();
    assert!(!updated.contains("agentdesklink") && !updated.contains("unrelated_to_other"));
    assert!(!updated.contains("rules.first") && !updated.contains("rules.second"));
    assert!(updated.contains("# foreign heading\r\n[other]\r\n# keep\r\nvalue=3\r\n"));
    assert!(updated.contains("# another heading\r\n[[models]]\r\nid=\"other\"\r\n"));
    assert!(updated.starts_with("# global\r\n"));
}

#[test]
fn insertion_keeps_original_prefix_and_serializes_strings_losslessly() {
    let original = "# literal\r\n[mcp_servers.other]\r\ncommand=\"keep\"";
    let command = "C:\\Program Files\\工具\"\\quoted";
    let args = ["", "à\nβ", "\t\u{1}", "\r\n\u{7f}"];
    let result = edit(original, &json!({"action":"insert","map":"mcp_servers","name":"agentdesklink","command":command,"args":args})).unwrap();
    assert!(result.starts_with(original));
    assert!(!result.replace("\r\n", "").contains('\n'));
    let parsed = toml_edit::Document::parse(result).unwrap();
    let managed = &parsed["mcp_servers"]["agentdesklink"];
    assert_eq!(managed["command"].as_str(), Some(command));
    assert_eq!(
        managed["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect::<Vec<_>>(),
        args
    );
}

#[test]
fn inline_and_dotted_managed_entries_are_not_destructively_edited() {
    let request = json!({"action":"remove","map":"mcp_servers","name":"agentdesklink"});
    assert!(
        edit(
            "mcp_servers.agentdesklink = { command = \"owned\", args = [] }\n",
            &request
        )
        .is_none()
    );
    assert!(
        edit(
            "mcp_servers.agentdesklink.command = \"owned\"\nmcp_servers.agentdesklink.args = []\n",
            &request
        )
        .is_none()
    );
    assert!(edit("[invalid.toml", &request).is_none());
}
