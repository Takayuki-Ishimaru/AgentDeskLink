use adl_mcp_protocol::{Protocol, engine};
use serde_json::{Value, json};

#[test]
fn a_validated_call_is_planned_for_its_pending_token_only() {
    let mut protocol = Protocol::new(
        json!({"name": "fixture", "version": "1"}),
        String::new(),
        vec![json!({"name": "adl_open"}), json!({"name": "adl_act"})],
    );
    let call = protocol.push(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"adl_open\"}}\n");
    let token = call[0]["call"]["token"].as_u64().unwrap() as u32;
    let args = |value: Value| value.as_object().unwrap().clone();
    assert_eq!(
        protocol.plan_engine_call(
            token,
            args(json!({"url": "https://example.org", "mode": "strict_isolated"}))
        ),
        Some(
            json!({"method":"openUrl", "parameters":["https://example.org", "strict_isolated"], "abortable":true, "output":"value"})
        ),
    );
    assert_eq!(
        protocol.plan_engine_call(
            token,
            args(json!({"target_id": "x", "url": "https://example.org"}))
        ),
        Some(json!({"invalid": "target_id|url"})),
    );
    assert!(
        protocol
            .plan_engine_call(token + 1, args(json!({})))
            .is_none()
    );
    protocol.push(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n");
    assert!(protocol.plan_engine_call(token, args(json!({}))).is_none());
}

#[test]
fn engine_plans_preserve_nested_arguments_and_optional_positions() {
    let plan = |name, args: Value| engine::plan(name, args.as_object().unwrap().clone()).unwrap();
    assert_eq!(
        plan(
            "adl_act",
            json!({"session_id":"s", "expected_revision":8, "action":"click", "point":{"frame_id":"f", "x":1.25, "y":16}})
        ),
        json!({"method":"act", "parameters":["s", {"action":"click", "point":{"frame_id":"f", "x":1.25, "y":16}}, 8], "abortable":true, "output":"value"}),
    );
    assert_eq!(
        plan("adl_approvals", json!({}))["parameters"],
        json!([null, 0])
    );
    assert_eq!(plan("adl_targets", json!({}))["parameters"], json!([null]));
    assert_eq!(
        plan("adl_record", json!({"session_id":"s", "frame_count":3}))["output"],
        "sequence"
    );
    assert_eq!(
        plan("adl_prepare_input", json!({"session_id":"s"}))["output"],
        "prepared"
    );
    assert_eq!(
        plan("adl_execute", json!({"steps":[], "expected_revisions":{}}))["abortable"],
        false
    );
}

fn pack(header: Value, raw: &[u8]) -> Vec<u8> {
    let header = serde_json::to_vec(&header).unwrap();
    let mut input = (header.len() as u32).to_le_bytes().to_vec();
    input.extend(header);
    input.extend(raw);
    input
}

#[test]
fn response_preserves_engine_text_and_emits_each_png_in_order() {
    let text = r#"{"b":1,"a":"\ud800"}"#;
    let result = engine::render(&pack(
        json!({"text": text, "frames": [3, 2]}),
        &[255, 0, 1, 3, 4],
    ))
    .unwrap();
    assert_eq!(
        result,
        json!({"content": [
            {"type":"text", "text":text},
            {"type":"image", "mimeType":"image/png", "data":"/wAB"},
            {"type":"image", "mimeType":"image/png", "data":"AwQ="},
        ]})
    );
    let error = engine::render(&pack(
        json!({"text":"an error", "frames":[], "isError":true}),
        &[],
    ))
    .unwrap();
    assert_eq!(
        error,
        json!({"content":[{"type":"text", "text":"an error"}], "isError":true})
    );
}

#[test]
fn response_rejects_truncation_and_enforces_frame_and_encoded_limits() {
    assert!(engine::render(&pack(json!({"text":"y", "frames":[2]}), &[0])).is_none());
    assert!(engine::render(&pack(json!({"text":"y", "frames":[]}), &[0])).is_none());
    let many = pack(json!({"text":"y", "frames":vec![1; 17]}), &[0; 17]);
    assert_eq!(engine::render(&many).unwrap()["isError"], true);
    let bytes = vec![0; 6 * 1024 * 1024];
    let large = pack(
        json!({"text":"x".repeat(8 * 1024 * 1024), "frames":[bytes.len()]}),
        &bytes,
    );
    let resource = engine::render(&large).unwrap();
    assert_eq!(resource["isError"], true);
    assert!(
        resource["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("E_RESOURCE_LIMIT")
    );
}
