//! JSONL request framing: one request frame in, one response document out,
//! plus the reader-thread filter that consumes `cancel_input` messages.
use crate::failure::{fail, Failure, Outcome};
use crate::request::{
    request_has_allowed_fields, request_id, request_operation, InputCancellation, Request,
};
use crate::request_contract::RequestOp;
use serde_json::{json, Value};

/// The broker behind the protocol.
pub trait RequestHandler {
    fn request(&mut self, request: &Request, op: RequestOp) -> Outcome<Value>;
}

/// An encoded response, its request ID (empty before one was parsed) and
/// whether it carries image data (a larger size bound applies).
pub struct Response {
    pub bytes: Vec<u8>,
    pub request_id: String,
    pub capture: bool,
}

pub fn respond(handler: &mut impl RequestHandler, data: &[u8], too_long: bool) -> Response {
    let mut request_id_text = String::new();
    let mut capture = false;
    let outcome = (|| -> Result<Value, Failure> {
        if too_long {
            return Err(fail("E_INVALID_ARGUMENT"));
        }
        let Ok(Value::Object(request)) = serde_json::from_slice::<Value>(data) else {
            return Err(fail("E_INVALID_ARGUMENT"));
        };
        let Some(id) = request_id(request.get("request_id")) else {
            return Err(fail("E_INVALID_ARGUMENT"));
        };
        let op = request_operation(request.get("op"));
        request_id_text = id.clone();
        capture = op == RequestOp::Capture;
        let result = handler.request(&request, op)?;
        Ok(json!({"ok": true, "request_id": id, "result": result}))
    })();
    let response = outcome.unwrap_or_else(|error| {
        json!({
            "ok": false,
            "request_id": request_id_text,
            "error": {"code": error.code},
            "may_have_executed": error.uncertain,
        })
    });
    Response {
        bytes: serde_json::to_vec(&response).unwrap_or_default(),
        request_id: request_id_text,
        capture,
    }
}

/// Reader-thread filter: a well-formed or malformed `cancel_input` message is
/// consumed (never queued); only an exact two-field message cancels a request.
pub fn filter_cancel(data: &[u8], cancellation: &InputCancellation) -> bool {
    let Ok(Value::Object(cancel)) = serde_json::from_slice::<Value>(data) else {
        return false;
    };
    if request_operation(cancel.get("op")) != RequestOp::CancelInput {
        return false;
    }
    if cancel.len() == 2 && request_has_allowed_fields(&cancel, RequestOp::CancelInput) {
        if let Some(id) = request_id(cancel.get("request_id")) {
            cancellation.cancel(&id);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        result: Outcome<Value>,
        seen: Vec<(RequestOp, Option<String>)>,
    }

    impl Fake {
        fn ok(value: Value) -> Self {
            Self {
                result: Ok(value),
                seen: Vec::new(),
            }
        }
    }

    impl RequestHandler for Fake {
        fn request(&mut self, request: &Request, op: RequestOp) -> Outcome<Value> {
            self.seen.push((
                op,
                request.get("target_id").and_then(Value::as_str).map(str::to_owned),
            ));
            self.result.clone()
        }
    }

    fn parsed(response: &Response) -> Value {
        serde_json::from_slice(&response.bytes).unwrap()
    }

    #[test]
    fn a_successful_request_echoes_its_id_and_wraps_the_result() {
        let mut handler = Fake::ok(json!({"targets": []}));
        let response = respond(
            &mut handler,
            br#"{"op":"discover","request_id":"r1"}"#,
            false,
        );
        assert_eq!(
            parsed(&response),
            json!({"ok": true, "request_id": "r1", "result": {"targets": []}})
        );
        assert!(!response.capture);
        assert_eq!(handler.seen, vec![(RequestOp::Discover, None)]);
    }

    #[test]
    fn a_capture_request_is_flagged_for_the_larger_response_bound() {
        let mut handler = Fake::ok(json!({}));
        let response = respond(
            &mut handler,
            br#"{"op":"capture","request_id":"r2","target_id":"t","session_id":"s"}"#,
            false,
        );
        assert!(response.capture);
        assert_eq!(response.request_id, "r2");
    }

    #[test]
    fn a_failure_reports_its_code_and_whether_the_action_may_have_executed() {
        let mut handler = Fake {
            result: Err(crate::failure::fail_uncertain("E_PARTIAL_EXECUTION", true)),
            seen: Vec::new(),
        };
        let response = respond(&mut handler, br#"{"op":"act","request_id":"r3"}"#, false);
        assert_eq!(
            parsed(&response),
            json!({
                "ok": false,
                "request_id": "r3",
                "error": {"code": "E_PARTIAL_EXECUTION"},
                "may_have_executed": true
            })
        );
    }

    #[test]
    fn malformed_oversized_or_id_less_frames_never_reach_the_broker() {
        for (data, too_long) in [
            (&br#"{"op":"discover","request_id":"r"}"#[..], true),
            (&b"not json"[..], false),
            (&b"[1]"[..], false),
            (&br#"{"op":"discover"}"#[..], false),
            (&br#"{"op":"discover","request_id":5}"#[..], false),
            (&br#"{"op":"discover","request_id":""}"#[..], false),
        ] {
            let mut handler = Fake::ok(json!({}));
            let response = respond(&mut handler, data, too_long);
            assert_eq!(
                parsed(&response),
                json!({
                    "ok": false,
                    "request_id": "",
                    "error": {"code": "E_INVALID_ARGUMENT"},
                    "may_have_executed": false
                })
            );
            assert!(handler.seen.is_empty());
        }
    }

    #[test]
    fn an_unknown_operation_is_passed_on_as_invalid_for_the_broker_to_reject() {
        let mut handler = Fake::ok(json!({}));
        respond(&mut handler, br#"{"op":"nope","request_id":"r"}"#, false);
        assert_eq!(handler.seen[0].0, RequestOp::Invalid);
    }

    #[test]
    fn the_cancel_filter_consumes_every_cancel_message_and_cancels_only_exact_ones() {
        let state = InputCancellation::new();
        assert!(!filter_cancel(br#"{"op":"discover","request_id":"r"}"#, &state));
        assert!(!filter_cancel(b"garbage", &state));
        assert!(filter_cancel(br#"{"op":"cancel_input","request_id":"r_a"}"#, &state));
        assert!(state.begin("r_a").is_err());
        // Extra fields: consumed, but nothing is cancelled.
        assert!(filter_cancel(
            br#"{"op":"cancel_input","request_id":"r_b","extra":1}"#,
            &state
        ));
        state.begin("r_b").unwrap();
        state.end();
        // An invalid request ID is consumed without effect.
        assert!(filter_cancel(br#"{"op":"cancel_input","request_id":""}"#, &state));
    }
}
