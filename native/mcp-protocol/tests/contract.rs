use adl_mcp_protocol::{MAX_PENDING, MAX_REQUEST_BYTES, Protocol};
use serde_json::{Value, json};

const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER: &str = "io.modelcontextprotocol/serverInfo";

fn protocol() -> Protocol {
    Protocol::new(
        json!({"name":"AgentDeskLink", "version":"0.1.12"}),
        "Observe before acting.".to_owned(),
        vec![json!({"name":"observe", "description":"Observe", "inputSchema":{"type":"object"}})],
    )
}

fn frame(message: Value) -> Vec<u8> {
    let mut frame = serde_json::to_vec(&message).unwrap();
    frame.push(b'\n');
    frame
}

fn request(id: Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
}

fn send(protocol: &mut Protocol, message: Value) -> Value {
    let actions = protocol.push(&frame(message));
    assert_eq!(actions.len(), 1, "{actions:?}");
    actions.into_iter().next().unwrap()
}

fn legacy(protocol: &mut Protocol, version: &str) -> Value {
    send(
        protocol,
        request(
            1.into(),
            "initialize",
            json!({
                "protocolVersion":version, "capabilities":{}, "clientInfo":{"name":"client", "version":"1"}
            }),
        ),
    )
}

fn meta() -> Value {
    json!({(VERSION):"2026-07-28", (CAPABILITIES):{}})
}

fn tool(protocol: &mut Protocol, id: Value) -> Value {
    send(
        protocol,
        request(
            id,
            "tools/call",
            json!({"name":"observe", "arguments":{"note":"画面"}}),
        ),
    )
}

fn cancel(id: Value) -> Value {
    json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":id}})
}

#[test]
fn legacy_catalog_dispatch_and_wire_shape() {
    let mut protocol = protocol();
    let initialized = legacy(&mut protocol, "2024-11-05");
    assert_eq!(
        initialized["write"]["result"]["protocolVersion"],
        "2024-11-05"
    );
    assert_eq!(
        initialized["write"]["result"]["serverInfo"]["name"],
        "AgentDeskLink"
    );
    assert_eq!(
        initialized["write"]["result"]["instructions"],
        "Observe before acting."
    );
    let catalog = send(&mut protocol, request(2.into(), "tools/list", json!({})));
    assert_eq!(catalog["write"]["result"]["tools"][0]["name"], "observe");
    assert!(catalog["write"]["result"].get("resultType").is_none());
    let call = tool(&mut protocol, "request".into());
    assert_eq!(call["call"]["name"], "observe");
    assert_eq!(call["call"]["arguments"], json!({"note":"画面"}));
    let token = call["call"]["token"].as_u64().unwrap() as u32;
    let data = json!({"content":[{"type":"image","data":"AA==","mimeType":"image/png"}]});
    assert_eq!(
        protocol.complete(token, data.clone()).unwrap(),
        json!({"jsonrpc":"2.0","id":"request","result":data})
    );
    assert!(protocol.complete(token, data).is_none());
    let ping = send(&mut protocol, request(3.into(), "ping", json!({})));
    assert_eq!(ping["write"]["result"], json!({}));
}

#[test]
fn modern_discovery_does_not_pin_legacy_out() {
    let mut protocol = protocol();
    let discovery = send(
        &mut protocol,
        request(5.into(), "server/discover", json!({"_meta":meta()})),
    );
    assert_eq!(
        discovery["write"]["result"]["supportedVersions"],
        json!(["2026-07-28"])
    );
    assert_eq!(discovery["write"]["result"]["resultType"], "complete");
    assert_eq!(discovery["write"]["result"]["ttlMs"], 0);
    assert_eq!(discovery["write"]["result"]["cacheScope"], "private");
    assert_eq!(
        discovery["write"]["result"]["_meta"][SERVER]["name"],
        "AgentDeskLink"
    );
    assert_eq!(
        legacy(&mut protocol, "unknown")["write"]["result"]["protocolVersion"],
        "2025-11-25"
    );
}

#[test]
fn modern_envelope_and_tool_results() {
    let mut protocol = protocol();
    let list = send(
        &mut protocol,
        request(1.into(), "tools/list", json!({"_meta":meta()})),
    );
    assert_eq!(list["write"]["result"]["resultType"], "complete");
    assert_eq!(list["write"]["result"]["ttlMs"], 0);
    let missing = send(&mut protocol, request(2.into(), "tools/list", json!({})));
    assert!(missing["write"]["error"]["code"].is_number());
    let unknown_version = send(
        &mut protocol,
        request(
            3.into(),
            "tools/list",
            json!({"_meta":{(VERSION):"2099-01-01", (CAPABILITIES):{}}}),
        ),
    );
    assert_eq!(unknown_version["write"]["error"]["code"], -32022);
    let call = send(
        &mut protocol,
        request(
            4.into(),
            "tools/call",
            json!({"_meta":meta(), "name":"observe"}),
        ),
    );
    assert_eq!(call["call"]["arguments"], json!({}));
    let token = call["call"]["token"].as_u64().unwrap() as u32;
    let outcome = protocol
        .complete(token, json!({"isError":true,"content":[]}))
        .unwrap();
    assert_eq!(outcome["result"]["resultType"], "complete");
    assert_eq!(outcome["result"]["_meta"][SERVER]["version"], "0.1.12");
    assert!(outcome["result"].get("ttlMs").is_none());
}

#[test]
fn modern_subscriptions_announce_honored_filters_and_teardown() {
    let mut protocol = protocol();
    let missing = send(
        &mut protocol,
        request(
            1.into(),
            "tools/list",
            json!({"_meta":{(VERSION):"2026-07-28"}}),
        ),
    );
    assert_eq!(missing["write"]["error"]["code"], -32602);
    let subscription = json!({"_meta":meta(), "notifications":{"toolsListChanged":true,"promptsListChanged":true}});
    let ack = send(
        &mut protocol,
        request(2.into(), "subscriptions/listen", subscription.clone()),
    );
    assert_eq!(
        ack["write"]["method"],
        "notifications/subscriptions/acknowledged"
    );
    assert_eq!(
        ack["write"]["params"]["notifications"],
        json!({"toolsListChanged":true})
    );
    assert_eq!(
        ack["write"]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        2
    );
    send(
        &mut protocol,
        request(3.into(), "subscriptions/listen", subscription),
    );
    assert!(protocol.push(&frame(cancel(2.into()))).is_empty());
    let actions = protocol.shutdown();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["write"]["id"], 3);
    assert_eq!(
        actions[0]["write"]["result"]["_meta"][SERVER]["name"],
        "AgentDeskLink"
    );
}

#[test]
fn malformed_frames_and_bounds_recover_without_dispatch() {
    let mut protocol = protocol();
    legacy(&mut protocol, "2025-11-25");
    let call = frame(request(
        json!(2),
        "tools/call",
        json!({"name":"observe","arguments":{"note":"画面"}}),
    ));
    let cut = call.iter().position(|&b| b == 0xe7).unwrap() + 1;
    assert!(protocol.push(&call[..cut]).is_empty());
    let actions = protocol.push(&call[cut..]);
    assert_eq!(actions[0]["call"]["arguments"]["note"], "画面");
    let oversized = vec![b'x'; MAX_REQUEST_BYTES + 1];
    let discarded = protocol.push(&oversized);
    assert!(discarded.iter().all(|action| action.get("call").is_none()));
    let mut recovered = b"padding\r\n{broken}\n".to_vec();
    recovered.extend(frame(request(json!(3), "ping", json!({}))));
    let actions = protocol.push(&recovered);
    assert_eq!(actions.last().unwrap()["write"]["result"], json!({}));
    assert!(actions.iter().all(|action| action.get("call").is_none()));
    let unknown = send(
        &mut protocol,
        request(json!(4), "tools/call", json!({"name":"missing"})),
    );
    assert_eq!(unknown["write"]["error"]["code"], -32602);
    assert!(
        unknown["write"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not found")
    );
}

#[test]
fn duplicate_cancellation_out_of_order_completion_and_backpressure() {
    let mut protocol = protocol();
    legacy(&mut protocol, "2025-11-25");
    let first = tool(&mut protocol, 10.into())["call"]["token"]
        .as_u64()
        .unwrap() as u32;
    let second = tool(&mut protocol, "10".into())["call"]["token"]
        .as_u64()
        .unwrap() as u32;
    assert_ne!(first, second);
    assert_eq!(
        tool(&mut protocol, 10.into())["write"]["error"]["code"],
        -32600
    );
    assert_eq!(
        send(&mut protocol, cancel(10.into())),
        json!({"cancel":first})
    );
    let replacement = tool(&mut protocol, 10.into())["call"]["token"]
        .as_u64()
        .unwrap() as u32;
    assert_ne!(first, replacement);
    assert!(protocol.complete(first, json!({})).is_none());
    assert_eq!(protocol.complete(second, json!({})).unwrap()["id"], "10");
    assert_eq!(protocol.complete(replacement, json!({})).unwrap()["id"], 10);
    for i in 0..MAX_PENDING {
        assert!(tool(&mut protocol, json!(i)).get("call").is_some());
    }
    let busy = tool(&mut protocol, json!(MAX_PENDING));
    assert!(busy["write"]["error"]["code"].is_number());
}
