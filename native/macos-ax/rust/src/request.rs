//! Safe views of the protocol contract: request operation and field
//! validation, launch arguments, response framing and the shared request
//! cancellation state.
use crate::cancellation::{
    adl_mac_cancellation_begin, adl_mac_cancellation_cancel, adl_mac_cancellation_check,
    adl_mac_cancellation_close, adl_mac_cancellation_end, adl_mac_cancellation_free,
    adl_mac_cancellation_new, Cancellation, InputStatus,
};
use crate::failure::{fail, Outcome};
use crate::request_contract::{
    adl_mac_parse_cli, adl_mac_request_field_allowed, adl_mac_request_id_valid,
    adl_mac_request_op, CliArguments, RequestOp,
};
use crate::response::adl_mac_write_jsonl_response;
use serde_json::{Map, Value};
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

pub const FLAG_VISUAL_ENABLED: u32 = 1 << 0;
pub const FLAG_LIFECYCLE_ENABLED: u32 = 1 << 1;
pub const FLAG_ALLOW_ALL: u32 = 1 << 2;
pub const FLAG_RESTRICT_TARGETS: u32 = 1 << 3;
pub const FLAG_ALL_APPS: u32 = 1 << 4;

pub type Request = Map<String, Value>;

pub fn request_operation(value: Option<&Value>) -> RequestOp {
    let Some(text) = value.and_then(Value::as_str) else {
        return RequestOp::Invalid;
    };
    unsafe { adl_mac_request_op(text.as_ptr().cast(), text.len()) }
}

pub fn request_has_allowed_fields(request: &Request, op: RequestOp) -> bool {
    request.keys().all(|key| unsafe {
        adl_mac_request_field_allowed(op as u32, key.as_ptr().cast(), key.len())
    })
}

pub fn request_id(value: Option<&Value>) -> Option<String> {
    let id = value?.as_str()?;
    adl_mac_request_id_valid(id.len()).then(|| id.to_owned())
}

pub fn cli_arguments(args: &[String]) -> CliArguments {
    let mut bytes = Vec::new();
    for arg in args {
        bytes.extend_from_slice(arg.as_bytes());
        bytes.push(0);
    }
    unsafe { adl_mac_parse_cli(bytes.as_ptr().cast(), bytes.len()) }
}

/// Write and flush one JSONL response. A failed or partial write cannot be
/// retried on this stream.
pub fn write_response(data: &[u8], request_id: &str, capture: bool) -> bool {
    unsafe {
        adl_mac_write_jsonl_response(
            data.as_ptr(),
            data.len(),
            request_id.as_ptr().cast(),
            request_id.len(),
            capture,
        )
    }
}

/// The state is shared by the stdin reader and the main-thread broker.
/// Request IDs compare by canonical Unicode equivalence.
pub struct InputCancellation {
    handle: *mut Cancellation,
}

// The Rust state is a mutex; the handle is freed only on drop.
unsafe impl Send for InputCancellation {}
unsafe impl Sync for InputCancellation {}

impl Default for InputCancellation {
    fn default() -> Self {
        Self::new()
    }
}

fn canonical(id: &str) -> Vec<u8> {
    id.nfc().collect::<String>().into_bytes()
}

impl InputCancellation {
    pub fn new() -> Self {
        Self {
            handle: adl_mac_cancellation_new(),
        }
    }

    pub fn shared() -> &'static Self {
        static SHARED: OnceLock<InputCancellation> = OnceLock::new();
        SHARED.get_or_init(Self::new)
    }

    pub fn begin(&self, id: &str) -> Outcome<()> {
        let bytes = canonical(id);
        let status =
            unsafe { adl_mac_cancellation_begin(self.handle, bytes.as_ptr().cast(), bytes.len()) };
        if status == InputStatus::Ready {
            Ok(())
        } else {
            Err(fail("E_CANCELLED"))
        }
    }

    pub fn cancel(&self, id: &str) {
        let bytes = canonical(id);
        unsafe { adl_mac_cancellation_cancel(self.handle, bytes.as_ptr().cast(), bytes.len()) };
    }

    pub fn check(&self) -> Outcome<()> {
        match unsafe { adl_mac_cancellation_check(self.handle) } {
            InputStatus::Ready => Ok(()),
            InputStatus::TimedOut => Err(fail("E_TIMEOUT")),
            InputStatus::Cancelled => Err(fail("E_CANCELLED")),
        }
    }

    pub fn end(&self) {
        unsafe { adl_mac_cancellation_end(self.handle) };
    }

    pub fn close(&self) {
        unsafe { adl_mac_cancellation_close(self.handle) };
    }
}

impl Drop for InputCancellation {
    fn drop(&mut self) {
        unsafe { adl_mac_cancellation_free(self.handle) };
    }
}

/// Scoped admission of one request: `begin` now, `end` on drop.
pub struct ActiveRequest<'a>(&'a InputCancellation);

impl<'a> ActiveRequest<'a> {
    pub fn begin(state: &'a InputCancellation, id: &str) -> Outcome<Self> {
        state.begin(id)?;
        Ok(Self(state))
    }
}

impl Drop for ActiveRequest<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request_contract::CliMode;
    use serde_json::json;

    fn object(value: Value) -> Request {
        match value {
            Value::Object(map) => map,
            _ => panic!("object expected"),
        }
    }

    // tests/main.swift: "native request validation preserves Foundation values
    // and UTF-8 request ID limits"
    #[test]
    fn request_validation_preserves_json_values_and_utf8_request_id_limits() {
        let decoded: Value =
            serde_json::from_str(r#"{"op":"gesture","request_id":"界","points":null}"#).unwrap();
        let request = object(decoded);
        let op = request_operation(request.get("op"));
        assert_eq!(op, RequestOp::Gesture);
        assert!(request_has_allowed_fields(&request, op));
        assert_eq!(request_id(request.get("request_id")).as_deref(), Some("界"));
        let extra = object(json!({"op": "gesture", "point": null}));
        assert!(!request_has_allowed_fields(&extra, op));
        assert_eq!(request_operation(Some(&json!(1))), RequestOp::Invalid);
        assert_eq!(request_operation(None), RequestOp::Invalid);
        assert!(request_id(Some(&json!("界".repeat(42)))).is_some());
        assert!(request_id(Some(&json!("界".repeat(43)))).is_none());
        assert!(request_id(Some(&json!(""))).is_none());
        assert!(request_id(Some(&json!(5))).is_none());
    }

    // tests/main.swift: "native launch bindings preserve original argument indices"
    #[test]
    fn launch_bindings_preserve_original_argument_indices() {
        let args: Vec<String> = ["--app-id", "--visual-enabled", "local.fixture", "--app-path", "/前面/Fixture"]
            .map(String::from)
            .into();
        let cli = cli_arguments(&args);
        assert_eq!(cli.mode, CliMode::Start);
        assert_ne!(cli.flags & FLAG_VISUAL_ENABLED, 0);
        assert!(cli.app_id == 2 && cli.app_path == 4);
        assert!(cli.controls_file >= args.len());
        assert_eq!(
            cli_arguments(&["--release-input".to_owned()]).mode,
            CliMode::EmergencyRelease
        );
        assert_eq!(
            cli_arguments(&["--release-input".to_owned(), "--visual-enabled".to_owned()]).mode,
            CliMode::Invalid
        );
    }

    // tests/interactive/main.swift: "pre-abort remains effective before active
    // dispatch and never consumes another request"
    #[test]
    fn pre_abort_remains_effective_before_active_dispatch_and_never_consumes_another_request() {
        let c = InputCancellation::new();
        c.cancel("r_pre");
        assert!(c.begin("r_pre").is_err());
        c.begin("r_other").unwrap();
        c.check().unwrap();
        c.cancel("r_other");
        assert_eq!(c.check().unwrap_err().code, "E_CANCELLED");
        c.end();
    }

    // "cancellation IDs preserve canonical Unicode comparison and embedded NULs"
    #[test]
    fn cancellation_ids_preserve_canonical_unicode_comparison_and_embedded_nuls() {
        let c = InputCancellation::new();
        c.cancel("r_\u{00E9}");
        assert!(c.begin("r_e\u{0301}").is_err());
        c.cancel("r_prefix\0suffix");
        c.begin("r_prefix").unwrap();
        c.check().unwrap();
        c.end();
        assert!(c.begin("r_prefix\0suffix").is_err());
    }

    // "delivered pre-cancellations do not exhaust pending cancellation history"
    #[test]
    fn delivered_pre_cancellations_do_not_exhaust_pending_cancellation_history() {
        let c = InputCancellation::new();
        for index in 0..128 {
            let id = format!("r_{index}");
            c.cancel(&id);
            assert!(c.begin(&id).is_err());
        }
        c.begin("r_future").unwrap();
        c.check().unwrap();
        c.end();
    }

    // "cancellation history overflow fails closed instead of dropping a pre-abort"
    #[test]
    fn cancellation_history_overflow_fails_closed_instead_of_dropping_a_pre_abort() {
        let c = InputCancellation::new();
        for n in 0..65 {
            c.cancel(&format!("r_{n}"));
        }
        assert!(c.begin("r_64").is_err());
        assert!(c.begin("r_future").is_err());
    }

    // "EOF cancels active input even without a cancel message"
    #[test]
    fn eof_cancels_active_input_even_without_a_cancel_message() {
        let c = InputCancellation::new();
        c.begin("r_eof").unwrap();
        c.close();
        assert_eq!(c.check().unwrap_err().code, "E_CANCELLED");
        c.end();
    }

    // tests/lifecycle/main.swift: "pre-cancellation blocks dispatch" is covered
    // in lifecycle_core against the same shared state.
    #[test]
    fn active_request_scope_ends_the_request() {
        let c = InputCancellation::new();
        {
            let _active = ActiveRequest::begin(&c, "scoped").unwrap();
            c.cancel("scoped");
            assert!(c.check().is_err());
        }
        c.begin("next").unwrap();
        c.check().unwrap();
        c.end();
    }
}
