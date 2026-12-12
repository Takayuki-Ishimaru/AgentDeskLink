use super::*;

const HOST: &str = "127.0.0.1:64999";
const ID: &str = "deadbeef-0000-4000-8000-000000000001";

fn head(method: &str, route: &str, headers: &str) -> Result<Head, Reject> {
    let bytes = format!(
        "{method} {route} HTTP/1.1\r\nHost: {HOST}\r\nAuthorization: Bearer fixture\r\n{headers}\r\n"
    );
    parse_head(bytes.as_bytes(), HOST, |token| {
        (token == b"fixture").then_some(17)
    })
}

#[test]
fn native_request_routes_preserve_exact_ticket_id_and_payload_length() {
    let headers = "Content-Type: application/json\r\nContent-Length: 65536\r\n";
    let create = head("POST", "/v1/requests", headers).unwrap();
    assert_eq!(create.length, 65536);
    assert!(matches!(create.route, Route::Create));

    let id = ID.to_uppercase();
    let route = format!("/V1/Requests/{id}");
    let status = head("GET", &route, "Content-Length: 0\r\n").unwrap();
    assert_eq!(status.generation, 17);
    assert!(matches!(status.route, Route::Item(exact) if exact == id));
    let unsupported = head("PATCH", &route, "").unwrap();
    assert_eq!(unsupported.method, "PATCH");
}

#[test]
fn authority_and_origin_checks_precede_request_dispatch() {
    for (host, auth, extra) in [
        ("localhost:64999", "Bearer fixture", ""),
        (HOST, "bearer fixture", ""),
        (HOST, "Bearer wrong", ""),
        (HOST, "Bearer fixture", "Origin:\r\n"),
    ] {
        let bytes = format!(
            "GET /unknown HTTP/1.1\r\nHost: {host}\r\nAuthorization: {auth}\r\n{extra}\r\n"
        );
        assert_eq!(
            parse_head(bytes.as_bytes(), HOST, |token| (token == b"fixture")
                .then_some(17))
            .unwrap_err(),
            Reject::Forbidden
        );
    }
}

#[test]
fn duplicate_mixed_or_ambiguous_framing_is_rejected() {
    for headers in [
        "Content-Type: application/json\r\n",
        "Content-Type: application/json\r\nContent-Length: 0\r\n",
        "Content-Type: application/json\r\nContent-Length: +1\r\n",
        "Content-Type: application/json\r\nContent-Length: 65537\r\n",
        "Content-Type: application/json\r\nContent-Length: 1\r\nContent-Length: 1\r\n",
        "Content-Type: application/json\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n",
        "Content-Type: application/json; charset=utf-8\r\nContent-Length: 1\r\n",
        "Content-Type: application/json\nContent-Length: 1\r\n",
        "Content-Type: application/json\r\nContent-Length: 1\r\nAuthorization: Bearer fixture\r\n",
    ] {
        assert_eq!(
            head("POST", "/v1/requests", headers).unwrap_err(),
            Reject::BadRequest,
            "{headers:?}"
        );
    }
    assert_eq!(
        head("POST", "/v1/requests", &"X-Extra: value\r\n".repeat(31)).unwrap_err(),
        Reject::HeadersTooLarge
    );
}

#[test]
fn only_canonical_origin_form_routes_without_body_can_poll_or_consume() {
    let route = format!("/v1/requests/{ID}");
    assert_eq!(
        head("GET", &route, "Content-Length: 1\r\n").unwrap_err(),
        Reject::BadRequest
    );
    assert_eq!(
        head("DELETE", &format!("{route}?poll=true"), "").unwrap_err(),
        Reject::BadRequest
    );
    assert_eq!(
        head("GET", &format!("http://{HOST}{route}"), "").unwrap_err(),
        Reject::BadRequest
    );
    assert_eq!(
        head("GET", "/v1/requests/not-a-native-id", "").unwrap_err(),
        Reject::NotFound
    );
    assert_eq!(
        head("GET", &route, "Expect: 100-continue\r\n").unwrap_err(),
        Reject::Expectation
    );
}

#[test]
fn owner_response_limits_keep_the_native_client_framed() {
    assert!(Response::from_owner(200, json!({ "ok": true })).is_ok());
    assert!(Response::from_owner(408, json!({ "error": "request timed out" })).is_ok());
    assert!(matches!(
        Response::from_owner(101, json!({})),
        Err(Reject::Unavailable)
    ));
    assert!(matches!(
        Response::from_owner(200, Value::Null),
        Err(Reject::Unavailable)
    ));
    assert!(matches!(
        Response::from_owner(201, json!({ "oversized": "X".repeat(RESPONSE_BYTES) })),
        Err(Reject::Unavailable)
    ));
}
