//! Platform-independent parts of explicit foreground physical input:
//! trusted surface configuration, gesture paths, the owned-input lease, the
//! release monitor state machine and the text/frame arithmetic. Never used by
//! `background_semantic` sessions.
use crate::ax_decode::AxStatus;
use crate::capture_broker::CaptureWindow;
use crate::failure::{fail, fail_uncertain, Outcome};
use crate::input_lease::{
    adl_mac_input_lease_free, adl_mac_input_lease_new, adl_mac_input_lease_owned,
    adl_mac_input_lease_update, InputLease, LeaseResult,
};
use crate::input_plan::{
    adl_mac_input_gesture_kind, adl_mac_input_gesture_plan, adl_mac_input_swipe_backend,
    adl_mac_input_unicode_chunk, adl_mac_interactive_config_valid, GestureBounds, GesturePoint,
    InteractiveSurface, SwipeBackend,
};
use crate::input_safety::{
    adl_mac_input_monitor_arm, adl_mac_input_monitor_event, adl_mac_input_monitor_new,
    adl_mac_input_monitor_publish, adl_mac_input_monitor_ready, adl_mac_input_monitor_receipt,
    adl_mac_input_monitor_release_status, adl_mac_input_monitor_stop, InputMonitorState,
    InputReleaseStatus,
};
use crate::request::InputCancellation;
use crate::semantic_guard::{
    EVENT_KEY_UP, EVENT_LEFT_MOUSE_UP, EVENT_TAP_DISABLED_BY_TIMEOUT,
    EVENT_TAP_DISABLED_BY_USER_INPUT,
};
use crate::util::{uptime, Rect};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::ffi::CString;
use std::sync::Mutex;
use std::time::Duration;
use crate::text_format::canonical_eq;
use unicode_normalization::UnicodeNormalization;

pub const MAX_CONFIG_BYTES: usize = 8192;
pub const MAX_SURFACES: usize = 16;
pub const MAX_GESTURE_POINTS: usize = 64;
pub const MAX_GESTURE_SAMPLES: usize = 375;

pub const OWNED_LEFT: u32 = 1 << 0;
pub const OWNED_KEY_ZERO: u32 = 1 << 1;
pub const OWNED_KEY_DELETE: u32 = 1 << 2;

// ADLMacInputEventKind
pub const INPUT_EVENT_OTHER: u32 = 0;
pub const INPUT_EVENT_TAP_DISABLED: u32 = 1;
pub const INPUT_EVENT_LEFT_UP: u32 = 2;
pub const INPUT_EVENT_KEY_ZERO_UP: u32 = 3;
pub const INPUT_EVENT_KEY_DELETE_UP: u32 = 4;

pub fn sleep(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds.max(0.0)));
}

/// A finite JSON number that is not a boolean.
pub fn input_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64().filter(|number| number.is_finite()),
        _ => None,
    }
}

fn keys_exactly(map: &Map<String, Value>, keys: &[&str]) -> bool {
    map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key))
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputSurface {
    pub id: String,
    pub region: Rect,
    pub kinds: BTreeSet<String>,
    pub backend: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InteractiveConfig {
    pub enabled: bool,
    pub surfaces: Vec<InputSurface>,
}

impl InteractiveConfig {
    /// `None` when no configuration was supplied.
    pub fn parse(text: Option<&str>) -> Outcome<Option<Self>> {
        let Some(text) = text else {
            return Ok(None);
        };
        let invalid = || fail("E_INVALID_ARGUMENT");
        let byte_count = text.len();
        if byte_count > MAX_CONFIG_BYTES {
            return Err(invalid());
        }
        let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) else {
            return Err(invalid());
        };
        if !keys_exactly(&object, &["enabled", "surfaces"]) {
            return Err(invalid());
        }
        let Some(Value::Bool(enabled)) = object.get("enabled") else {
            return Err(invalid());
        };
        let Some(Value::Array(rows)) = object.get("surfaces") else {
            return Err(invalid());
        };
        if rows.len() > MAX_SURFACES {
            return Err(invalid());
        }
        let mut surfaces = Vec::new();
        let mut contracts = Vec::new();
        // Intern by canonical Unicode equality, keeping the original spelling.
        let mut identities: HashMap<String, u32> = HashMap::new();
        for row in rows {
            let Value::Object(row) = row else {
                return Err(invalid());
            };
            if !row
                .keys()
                .all(|key| matches!(key.as_str(), "id" | "region" | "kinds" | "swipe_backend"))
            {
                return Err(invalid());
            }
            let Some(id) = row.get("id").and_then(Value::as_str) else {
                return Err(invalid());
            };
            let Some(Value::Object(region)) = row.get("region") else {
                return Err(invalid());
            };
            if !keys_exactly(region, &["x", "y", "width", "height"]) {
                return Err(invalid());
            }
            let (Some(x), Some(y), Some(w), Some(h)) = (
                input_number(region.get("x")),
                input_number(region.get("y")),
                input_number(region.get("width")),
                input_number(region.get("height")),
            ) else {
                return Err(invalid());
            };
            let Some(Value::Array(kind_values)) = row.get("kinds") else {
                return Err(invalid());
            };
            let kinds: Option<Vec<&str>> = kind_values.iter().map(Value::as_str).collect();
            let Some(kinds) = kinds else {
                return Err(invalid());
            };
            let backend = match row.get("swipe_backend") {
                None => None,
                Some(Value::String(label)) => Some(label.as_str()),
                Some(_) => return Err(invalid()),
            };
            let backend_kind = backend.map_or(SwipeBackend::Absent, |label| unsafe {
                adl_mac_input_swipe_backend(label.as_ptr().cast(), label.len())
            });
            let mask = kinds.iter().fold(0_u32, |mask, label| {
                mask | unsafe { adl_mac_input_gesture_kind(label.as_ptr().cast(), label.len()) }
            });
            let next = identities.len() as u32;
            let identity = *identities
                .entry(id.nfc().collect::<String>())
                .or_insert(next);
            contracts.push(InteractiveSurface {
                canonical_id: identity,
                kind_mask: mask,
                backend: backend_kind as u32,
                id_utf16_units: id.encode_utf16().count(),
                kind_count: kinds.len(),
                x,
                y,
                width: w,
                height: h,
            });
            surfaces.push(InputSurface {
                id: id.to_owned(),
                region: Rect::new(x, y, w, h),
                kinds: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
                backend: backend.map(str::to_owned),
            });
        }
        let valid = unsafe {
            adl_mac_interactive_config_valid(byte_count, contracts.as_ptr(), contracts.len())
        };
        if !valid {
            return Err(invalid());
        }
        Ok(Some(Self {
            enabled: *enabled,
            surfaces,
        }))
    }
}

/// A validated gesture: the first point, the planned samples (excluding the
/// first point) and the number of source points.
#[derive(Clone, Debug)]
pub struct GesturePath {
    pub first: GesturePoint,
    pub samples: Vec<GesturePoint>,
    pub count: usize,
}

pub fn gesture_points(
    rows: Option<&Value>,
    width: i64,
    height: i64,
    region: Rect,
) -> Outcome<GesturePath> {
    let invalid = || fail("E_INVALID_ARGUMENT");
    let Some(Value::Array(rows)) = rows else {
        return Err(invalid());
    };
    if !(2..=MAX_GESTURE_POINTS).contains(&rows.len()) {
        return Err(invalid());
    }
    let mut points = Vec::with_capacity(rows.len());
    for row in rows {
        let Value::Object(row) = row else {
            return Err(invalid());
        };
        if !keys_exactly(row, &["x", "y", "t_ms"]) {
            return Err(invalid());
        }
        let (Some(x), Some(y), Some(time_ms)) = (
            input_number(row.get("x")),
            input_number(row.get("y")),
            input_number(row.get("t_ms")),
        ) else {
            return Err(invalid());
        };
        points.push(GesturePoint { x, y, time_ms });
    }
    let bounds = GestureBounds {
        min_x: region.min_x(),
        min_y: region.min_y(),
        max_x: region.max_x(),
        max_y: region.max_y(),
    };
    let mut samples = vec![GesturePoint::default(); MAX_GESTURE_SAMPLES];
    let count = unsafe {
        adl_mac_input_gesture_plan(
            points.as_ptr(),
            points.len(),
            width,
            height,
            bounds,
            samples.as_mut_ptr(),
            samples.len(),
        )
    };
    if count == 0 || count > samples.len() {
        return Err(invalid());
    }
    samples.truncate(count);
    Ok(GesturePath {
        first: points[0],
        samples,
        count: points.len(),
    })
}

/// The per-user journal of keys and buttons this helper holds down.
pub struct NativeInputLease {
    handle: *mut InputLease,
}

impl NativeInputLease {
    pub const LEFT: u32 = OWNED_LEFT;
    pub const KEY0: u32 = OWNED_KEY_ZERO;
    pub const KEY51: u32 = OWNED_KEY_DELETE;

    pub fn new(path: Option<&str>, recovery: bool) -> Outcome<Self> {
        let denied = || fail("E_INTERFERENCE_RISK");
        let handle = match path {
            Some(path) => {
                let path = CString::new(path).map_err(|_| denied())?;
                unsafe { adl_mac_input_lease_new(path.as_ptr(), recovery) }
            }
            None => unsafe { adl_mac_input_lease_new(std::ptr::null(), recovery) },
        };
        if handle.is_null() {
            return Err(denied());
        }
        Ok(Self { handle })
    }

    pub fn owned(&self) -> u32 {
        unsafe { adl_mac_input_lease_owned(self.handle) }
    }

    fn update(&self, bit: u32, pressed: bool) -> Outcome<()> {
        match unsafe { adl_mac_input_lease_update(self.handle, bit, pressed) } {
            LeaseResult::Ok => Ok(()),
            LeaseResult::Partial => Err(fail_uncertain("E_PARTIAL_EXECUTION", true)),
            LeaseResult::Invalid => Err(fail("E_INTERNAL")),
        }
    }

    pub fn mark(&self, bit: u32) -> Outcome<()> {
        self.update(bit, true)
    }

    pub fn clear(&self, bit: u32) -> Outcome<()> {
        self.update(bit, false)
    }

    pub fn has(&self, bit: u32) -> bool {
        self.owned() & bit != 0
    }
}

impl Drop for NativeInputLease {
    fn drop(&mut self) {
        unsafe { adl_mac_input_lease_free(self.handle) };
    }
}

/// Journal the intent, then verify. A failed verification clears the
/// never-dispatched intent so no input is left recorded as owned.
pub fn arm_native_input(
    lease: &NativeInputLease,
    bit: u32,
    verify: impl FnOnce() -> Outcome<()>,
) -> Outcome<()> {
    if lease.has(bit) {
        return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
    }
    lease.mark(bit)?;
    if let Err(error) = verify() {
        lease.clear(bit)?;
        return Err(error);
    }
    Ok(())
}

/// Every standard and extra mouse button (0..32) and key code (0..128) must be up.
pub fn require_input_idle(
    mut button_down: impl FnMut(u32) -> bool,
    mut key_down: impl FnMut(u16) -> bool,
) -> Outcome<()> {
    for button in 0..32_u32 {
        if button_down(button) {
            return Err(fail("E_INTERFERENCE_RISK"));
        }
    }
    for key in 0..128_u16 {
        if key_down(key) {
            return Err(fail("E_INTERFERENCE_RISK"));
        }
    }
    Ok(())
}

/// AppKit may briefly refuse an AX read while processing an acknowledged input
/// event. Retry only `CannotComplete`, without issuing input; every caller still
/// validates identity and focus.
pub fn input_read_status_with(
    cancellation: &InputCancellation,
    mut read: impl FnMut() -> AxStatus,
) -> Outcome<AxStatus> {
    let until = uptime() + 0.3;
    loop {
        cancellation.check()?;
        // Reserve the provider's 50 ms messaging budget before another call.
        if uptime() + 0.05 >= until {
            return Ok(AxStatus::CannotComplete);
        }
        let status = read();
        if status != AxStatus::CannotComplete {
            return Ok(status);
        }
        sleep(0.005);
    }
}

pub fn input_read_status(read: impl FnMut() -> AxStatus) -> Outcome<AxStatus> {
    input_read_status_with(InputCancellation::shared(), read)
}

/// Wait (bounded) for the OS to report a key or button up.
pub fn wait_released(mut down: impl FnMut() -> bool) -> Outcome<()> {
    let until = uptime() + 0.15;
    while down() {
        if uptime() >= until {
            return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
        }
        sleep(0.005);
    }
    Ok(())
}

/// Unicode text split into key-event payloads that never cut a surrogate pair.
pub fn unicode_chunks(value: &str) -> Vec<Vec<u16>> {
    let units: Vec<u16> = value.encode_utf16().collect();
    let mut result = Vec::new();
    let mut start = 0;
    while start < units.len() {
        let length = unsafe {
            adl_mac_input_unicode_chunk(units[start..].as_ptr(), units.len() - start)
        };
        if length == 0 {
            break;
        }
        result.push(units[start..start + length].to_vec());
        start += length;
    }
    result
}

/// Exact text plus the UTF-16 caret / selection.
pub fn input_text_state_matches(
    actual: &str,
    range: (i64, i64),
    expected: &str,
    start: i64,
    length: i64,
) -> bool {
    canonical_eq(actual, expected) && range.0 == start && range.1 == length
}

/// A typed value is bounded and carries no control characters.
pub fn valid_input_text(text: &str) -> bool {
    text.len() <= 4096
        && !text
            .chars()
            .any(|c| (c as u32) < 32 || c as u32 == 127 || (0x80..=0x9f).contains(&(c as u32)))
}

/// A capture image the helper may translate back to desktop points.
#[derive(Clone)]
pub struct InputFrame {
    pub token: String,
    pub window: CaptureWindow,
    pub width: i64,
    pub height: i64,
    pub expires: f64,
}

impl InputFrame {
    pub fn desktop(&self, x: f64, y: f64) -> (f64, f64) {
        let frame = self.window.frame;
        (
            frame.min_x() + x * frame.width / self.width as f64,
            frame.min_y() + y * frame.height / self.height as f64,
        )
    }
}

/// Which release event a key code or the left button produces.
pub fn release_event_kind(event_type: u32, code: i64) -> u32 {
    match event_type {
        EVENT_TAP_DISABLED_BY_TIMEOUT | EVENT_TAP_DISABLED_BY_USER_INPUT => INPUT_EVENT_TAP_DISABLED,
        EVENT_LEFT_MOUSE_UP if code == 0 => INPUT_EVENT_LEFT_UP,
        EVENT_KEY_UP if code == 0 => INPUT_EVENT_KEY_ZERO_UP,
        EVENT_KEY_UP if code == 51 => INPUT_EVENT_KEY_DELETE_UP,
        _ => INPUT_EVENT_OTHER,
    }
}

/// The tap's shared state. Callbacks, receipts and the stop request all go
/// through this lock.
pub struct MonitorCore {
    state: Mutex<InputMonitorState>,
}

impl MonitorCore {
    pub fn new(tag: i64) -> Self {
        Self {
            state: Mutex::new(adl_mac_input_monitor_new(tag)),
        }
    }

    /// Run `body` under the lock (tap publication must be atomic with the runloop).
    pub fn with<R>(&self, body: impl FnOnce(&mut InputMonitorState) -> R) -> R {
        body(&mut self.state.lock().unwrap())
    }

    pub fn publish(&self, tap_available: bool) -> bool {
        self.with(|state| unsafe { adl_mac_input_monitor_publish(state, tap_available) })
    }

    pub fn stop(&self) {
        self.with(|state| unsafe { adl_mac_input_monitor_stop(state) });
    }

    pub fn arm(&self) {
        self.with(|state| unsafe { adl_mac_input_monitor_arm(state) });
    }

    pub fn ready(&self) -> bool {
        self.with(|state| unsafe { adl_mac_input_monitor_ready(state) })
    }

    pub fn event(&self, kind: u32, observed_tag: i64) {
        self.with(|state| unsafe { adl_mac_input_monitor_event(state, kind, observed_tag) });
    }

    pub fn receipt(&self, kind: u32) -> u64 {
        self.with(|state| unsafe { adl_mac_input_monitor_receipt(state, kind) })
    }

    /// A receipt is only release evidence. Callers confirm OS key/button-up
    /// before clearing the journal.
    pub fn wait_for_up(&self, kind: u32, after: u64) -> Outcome<()> {
        let until = uptime() + 0.3;
        loop {
            let status = self
                .with(|state| unsafe { adl_mac_input_monitor_release_status(state, kind, after) });
            if matches!(
                status,
                InputReleaseStatus::Confirmed | InputReleaseStatus::CleanupOnly
            ) {
                return Ok(());
            }
            if status != InputReleaseStatus::Waiting || uptime() >= until {
                return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
            }
            sleep(0.005);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_safety::adl_mac_input_monitor_release_status as release_status;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::Arc;

    const GOOD: &str = r#"{"enabled":true,"surfaces":[{"id":"canvas","region":{"x":1,"y":2,"width":100,"height":100},"kinds":["drag","swipe"],"swipe_backend":"scroll"}]}"#;

    fn denied<T>(result: Outcome<T>) -> bool {
        result.is_err()
    }

    fn temp_path(label: &str) -> String {
        format!(
            "/tmp/adl-{label}-test-{}-{}",
            std::process::id(),
            crate::util::uuid_string()
        )
    }

    // tests/interactive/main.swift: "idle guard checks every standard and extra mouse button and key"
    #[test]
    fn idle_guard_checks_every_standard_and_extra_mouse_button_and_key() {
        let (mut buttons, mut keys) = (Vec::new(), Vec::new());
        require_input_idle(
            |b| {
                buttons.push(b);
                false
            },
            |k| {
                keys.push(k);
                false
            },
        )
        .unwrap();
        assert_eq!(buttons, (0..32).collect::<Vec<_>>());
        assert_eq!(keys, (0..128).collect::<Vec<_>>());
    }

    // "idle guard rejects a held extra mouse button or modifier before capture or dispatch"
    #[test]
    fn idle_guard_rejects_a_held_extra_mouse_button_or_modifier() {
        assert!(denied(require_input_idle(|b| b == 7, |_| false)));
        assert!(denied(require_input_idle(|_| false, |k| k == 55)));
    }

    // "Rust monitor distinguishes a clean tagged release, interference cleanup, and a failed tap"
    #[test]
    fn monitor_distinguishes_a_clean_tagged_release_interference_cleanup_and_a_failed_tap() {
        let monitor = MonitorCore::new(123);
        assert!(!monitor.publish(true));
        monitor.arm();
        let baseline = monitor.receipt(INPUT_EVENT_LEFT_UP);
        monitor.event(INPUT_EVENT_LEFT_UP, 123);
        let status = |m: &MonitorCore| {
            m.with(|state| unsafe { release_status(state, INPUT_EVENT_LEFT_UP, baseline) })
        };
        assert_eq!(status(&monitor), InputReleaseStatus::Confirmed);
        monitor.event(INPUT_EVENT_OTHER, 456);
        assert!(!monitor.ready());
        assert_eq!(status(&monitor), InputReleaseStatus::CleanupOnly);
        monitor.event(INPUT_EVENT_TAP_DISABLED, 123);
        assert_eq!(status(&monitor), InputReleaseStatus::Unavailable);
    }

    #[test]
    fn wait_for_up_accepts_a_receipt_and_fails_closed_otherwise() {
        let monitor = Arc::new(MonitorCore::new(5));
        monitor.publish(true);
        monitor.arm();
        let baseline = monitor.receipt(INPUT_EVENT_KEY_ZERO_UP);
        let other = Arc::clone(&monitor);
        let handle = std::thread::spawn(move || {
            sleep(0.03);
            other.event(INPUT_EVENT_KEY_ZERO_UP, 5);
        });
        monitor.wait_for_up(INPUT_EVENT_KEY_ZERO_UP, baseline).unwrap();
        handle.join().unwrap();
        // No further receipt: waiting times out as an uncertain partial execution.
        let late = monitor.receipt(INPUT_EVENT_KEY_ZERO_UP);
        let error = monitor.wait_for_up(INPUT_EVENT_KEY_ZERO_UP, late).unwrap_err();
        assert!(error.code == "E_PARTIAL_EXECUTION" && error.uncertain);
        // An unpublished or stopped monitor has no release evidence at all.
        monitor.stop();
        assert!(monitor.wait_for_up(INPUT_EVENT_KEY_ZERO_UP, 0).is_err());
    }

    #[test]
    fn release_events_map_only_the_owned_inputs() {
        assert_eq!(release_event_kind(EVENT_LEFT_MOUSE_UP, 0), INPUT_EVENT_LEFT_UP);
        assert_eq!(release_event_kind(EVENT_KEY_UP, 0), INPUT_EVENT_KEY_ZERO_UP);
        assert_eq!(release_event_kind(EVENT_KEY_UP, 51), INPUT_EVENT_KEY_DELETE_UP);
        assert_eq!(release_event_kind(EVENT_KEY_UP, 7), INPUT_EVENT_OTHER);
        assert_eq!(
            release_event_kind(EVENT_TAP_DISABLED_BY_TIMEOUT, 0),
            INPUT_EVENT_TAP_DISABLED
        );
        assert_eq!(
            release_event_kind(EVENT_TAP_DISABLED_BY_USER_INPUT, 0),
            INPUT_EVENT_TAP_DISABLED
        );
        assert_eq!(release_event_kind(EVENT_LEFT_MOUSE_UP, 3), INPUT_EVENT_OTHER);
    }

    // "interactive input has no default configuration"
    #[test]
    fn interactive_input_has_no_default_configuration() {
        assert_eq!(InteractiveConfig::parse(None).unwrap(), None);
    }

    // "strict trusted interactive JSON accepts bounded regions and scroll capability"
    #[test]
    fn strict_trusted_interactive_json_accepts_bounded_regions_and_scroll_capability() {
        let config = InteractiveConfig::parse(Some(GOOD)).unwrap().unwrap();
        assert!(config.enabled && config.surfaces.len() == 1);
        assert_eq!(config.surfaces[0].backend.as_deref(), Some("scroll"));
        assert_eq!(config.surfaces[0].region, Rect::new(1.0, 2.0, 100.0, 100.0));
    }

    // "interactive JSON rejects unknown fields, booleans-as-numbers, duplicates and oversized policy"
    #[test]
    fn interactive_json_rejects_unknown_fields_booleans_as_numbers_duplicates_and_oversized_policy() {
        let padded = format!("{GOOD}{}", " ".repeat(8193));
        let cases = [
            GOOD.replace("\"enabled\":true", "\"enabled\":1"),
            GOOD.replace("\"x\":1", "\"x\":true"),
            GOOD.replace("\"x\":1", "\"x\":-1"),
            GOOD.replace("\"drag\",\"swipe\"", "\"drag\",\"drag\""),
            GOOD.replace("\"scroll\"", "\"unsupported\""),
            GOOD.replace("\"width\":100", "\"width\":4096"),
            padded,
            // Added: unknown keys at every level and malformed shapes.
            GOOD.replace("\"enabled\":true", "\"enabled\":true,\"extra\":1"),
            GOOD.replace("\"id\":\"canvas\"", "\"id\":\"canvas\",\"extra\":1"),
            GOOD.replace("\"height\":100", "\"height\":100,\"z\":1"),
            GOOD.replace("\"swipe_backend\":\"scroll\"", "\"swipe_backend\":null"),
            GOOD.replace("\"kinds\":[\"drag\",\"swipe\"]", "\"kinds\":[\"drag\",1]"),
            "[]".to_owned(),
            "not json".to_owned(),
            GOOD.replace("\"surfaces\":[", "\"surfaces\":[1,"),
        ];
        for text in cases {
            assert!(
                denied(InteractiveConfig::parse(Some(&text))),
                "{}",
                &text[..text.len().min(120)]
            );
        }
    }

    // "native CLI surface IDs support at most 100 UTF16 code units"
    #[test]
    fn surface_ids_support_at_most_100_utf16_code_units() {
        let accepted = GOOD.replace("canvas", &"界".repeat(100));
        let config = InteractiveConfig::parse(Some(&accepted)).unwrap().unwrap();
        assert_eq!(config.surfaces[0].id.encode_utf16().count(), 100);
        assert!(denied(InteractiveConfig::parse(Some(&GOOD.replace("canvas", &"界".repeat(101))))));
    }

    fn with_rows(rows: Vec<Value>) -> String {
        json!({"enabled": true, "surfaces": rows}).to_string()
    }

    fn template() -> Value {
        let object: Value = serde_json::from_str(GOOD).unwrap();
        object["surfaces"][0].clone()
    }

    // "at most 16 trusted surfaces and unique IDs"
    #[test]
    fn at_most_16_trusted_surfaces_and_unique_ids() {
        for count in [2, 17] {
            assert!(denied(InteractiveConfig::parse(Some(&with_rows(vec![template(); count])))));
        }
        let mut rows = Vec::new();
        for index in 0..16 {
            let mut row = template();
            row["id"] = json!(format!("s{index}"));
            rows.push(row);
        }
        assert_eq!(
            InteractiveConfig::parse(Some(&with_rows(rows))).unwrap().unwrap().surfaces.len(),
            16
        );
    }

    // "interactive surfaces preserve Unicode spelling and order and reject canonically equal IDs"
    #[test]
    fn interactive_surfaces_preserve_unicode_spelling_and_order_and_reject_canonically_equal_ids() {
        let (decomposed, composed) = ("e\u{301}", "\u{e9}");
        let policy = |ids: &[&str]| {
            with_rows(
                ids.iter()
                    .map(|id| {
                        let mut row = template();
                        row["id"] = json!(id);
                        row
                    })
                    .collect(),
            )
        };
        let accepted = InteractiveConfig::parse(Some(&policy(&[decomposed, "second"])))
            .unwrap()
            .unwrap();
        let ids: Vec<&[u8]> = accepted.surfaces.iter().map(|s| s.id.as_bytes()).collect();
        assert_eq!(ids, vec![decomposed.as_bytes(), b"second".as_slice()]);
        assert!(denied(InteractiveConfig::parse(Some(&policy(&[decomposed, composed])))));
    }

    fn valid_path() -> Vec<Value> {
        vec![
            json!({"x": 10, "y": 10, "t_ms": 0}),
            json!({"x": 80, "y": 70, "t_ms": 200}),
        ]
    }

    fn region() -> Rect {
        Rect::new(1.0, 2.0, 100.0, 100.0)
    }

    fn plan(rows: Vec<Value>) -> Outcome<GesturePath> {
        gesture_points(Some(&Value::Array(rows)), 128, 128, region())
    }

    // "gesture path requires bounded source coordinates, time, region and nonzero motion"
    #[test]
    fn gesture_path_requires_bounded_source_coordinates_time_region_and_nonzero_motion() {
        let valid = valid_path();
        assert_eq!(plan(valid.clone()).unwrap().count, 2);
        let paths = vec![
            vec![],
            vec![valid[0].clone()],
            vec![json!({"x": 10, "y": 10, "t_ms": 1}), valid[1].clone()],
            vec![valid[0].clone(), json!({"x": 80, "y": 70, "t_ms": 5001})],
            vec![valid[0].clone(), json!({"x": 128, "y": 70, "t_ms": 200})],
            vec![valid[0].clone(), json!({"x": 0, "y": 70, "t_ms": 200})],
            vec![valid[0].clone(), json!({"x": 10, "y": 10, "t_ms": 200})],
            vec![valid[0].clone(), json!({"x": 80, "y": 70, "t_ms": 0})],
            vec![valid[0].clone(); 65],
        ];
        for path in paths {
            assert!(denied(plan(path.clone())), "{path:?}");
        }
        assert!(denied(gesture_points(None, 128, 128, region())));
        assert!(denied(gesture_points(Some(&json!("x")), 128, 128, region())));
    }

    // "gesture path rejects unknown keys and booleans"
    #[test]
    fn gesture_path_rejects_unknown_keys_and_booleans() {
        let valid = valid_path();
        assert!(denied(plan(vec![json!({"x": true, "y": 10, "t_ms": 0}), valid[1].clone()])));
        assert!(denied(plan(vec![
            valid[0].clone(),
            json!({"x": 80, "y": 70, "t_ms": 200, "extra": 1})
        ])));
        assert!(denied(plan(vec![valid[0].clone(), json!({"x": 80, "t_ms": 200})])));
    }

    // "gesture plan keeps fractional times and excludes the maximum edge of a surface"
    #[test]
    fn gesture_plan_keeps_fractional_times_and_excludes_the_maximum_edge_of_a_surface() {
        let start = json!({"x": 1, "y": 2, "t_ms": 0});
        let end = json!({"x": 4, "y": 8, "t_ms": 16.25});
        let path = plan(vec![start.clone(), end]).unwrap();
        assert_eq!(path.count, 2);
        assert_eq!((path.first.x, path.first.y), (1.0, 2.0));
        assert_eq!(path.samples.len(), 2);
        assert_eq!((path.samples[0].x, path.samples[0].y, path.samples[0].time_ms), (2.5, 5.0, 8.125));
        assert_eq!((path.samples[1].x, path.samples[1].y, path.samples[1].time_ms), (4.0, 8.0, 16.25));
        assert!(denied(plan(vec![start, json!({"x": 101, "y": 8, "t_ms": 16.25})])));
    }

    // "per-axis source pixels transform to exact negative desktop points"
    #[test]
    fn per_axis_source_pixels_transform_to_exact_negative_desktop_points() {
        let window = CaptureWindow {
            window_id: 3,
            pid: 123,
            started: "1:1".into(),
            bundle_id: "fixture".into(),
            title: String::new(),
            frame: Rect::new(-100.0, -20.0, 200.0, 100.0),
            on_screen: true,
            layer: 0,
            native: None,
        };
        let frame = InputFrame {
            token: "input_test".into(),
            window,
            width: 400,
            height: 100,
            expires: 0.0,
        };
        assert_eq!(frame.desktop(20.0, 10.0), (-90.0, -10.0));
    }

    // "Unicode chunks preserve complete scalar boundaries and exact text"
    #[test]
    fn unicode_chunks_preserve_complete_scalar_boundaries_and_exact_text() {
        let value = "界🙂".repeat(60);
        let chunks = unicode_chunks(&value);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 32));
        let joined: Vec<u16> = chunks.concat();
        assert_eq!(String::from_utf16(&joined).unwrap(), value);
        assert!(unicode_chunks("").is_empty());
    }

    // "typing prefix verification requires exact text plus UTF16 caret and full selection"
    #[test]
    fn typing_prefix_verification_requires_exact_text_plus_utf16_caret_and_full_selection() {
        let value = "界🙂";
        assert!(input_text_state_matches(value, (0, 3), value, 0, 3));
        assert!(input_text_state_matches(value, (3, 0), value, 3, 0));
        assert!(!input_text_state_matches(value, (2, 0), value, 3, 0));
        assert!(!input_text_state_matches("界🙂x", (3, 0), value, 3, 0));
        assert!(!input_text_state_matches(value, (0, 0), value, 0, 3));
        assert!(input_text_state_matches("e\u{301}", (0, 2), "\u{e9}", 0, 2));
        assert!(input_text_state_matches("\u{304c}", (1, 0), "\u{304b}\u{3099}", 1, 0));
        assert!(!input_text_state_matches("\u{304b}", (1, 0), "\u{304c}", 1, 0));
    }

    #[test]
    fn typed_text_rejects_control_characters_and_oversize() {
        assert!(valid_input_text("abc 界🙂"));
        for bad in ["a\nb", "\u{7f}", "\u{85}", "a\0b"] {
            assert!(!valid_input_text(bad), "{bad:?}");
        }
        assert!(valid_input_text(&"a".repeat(4096)));
        assert!(!valid_input_text(&"a".repeat(4097)));
    }

    // "exclusive lease rejects second helper and releases without unlink races"
    #[test]
    fn exclusive_lease_rejects_second_helper_and_releases_without_unlink_races() {
        let path = temp_path("lease");
        let first = NativeInputLease::new(Some(&path), false).unwrap();
        assert!(denied(NativeInputLease::new(Some(&path), false)));
        drop(first);
        let second = NativeInputLease::new(Some(&path), false).unwrap();
        drop(second);
        let _ = fs::remove_file(&path);
    }

    // "lease refuses symlink and unsafe file permissions"
    #[test]
    fn lease_refuses_symlink_and_unsafe_file_permissions() {
        let path = temp_path("lease");
        let other = format!("{path}-other");
        fs::write(&other, b"").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&other, &path).unwrap();
        assert!(denied(NativeInputLease::new(Some(&path), false)));
        fs::remove_file(&path).unwrap();
        assert!(denied(NativeInputLease::new(Some(&other), false)));
        let _ = fs::remove_file(&other);
    }

    // "owned-input journal survives owner death and blocks ordinary new owners until recovery"
    #[test]
    fn owned_input_journal_survives_owner_death_and_blocks_ordinary_new_owners_until_recovery() {
        let path = temp_path("journal");
        let first = NativeInputLease::new(Some(&path), false).unwrap();
        first
            .mark(NativeInputLease::LEFT | NativeInputLease::KEY0 | NativeInputLease::KEY51)
            .unwrap();
        drop(first);
        let mut expected = b"ADLINP1\n".to_vec();
        expected.extend_from_slice(&[7, 0, 0, 0]);
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(denied(NativeInputLease::new(Some(&path), false)));
        let recovery = NativeInputLease::new(Some(&path), true).unwrap();
        assert_eq!(recovery.owned(), 7);
        recovery
            .clear(NativeInputLease::LEFT | NativeInputLease::KEY0 | NativeInputLease::KEY51)
            .unwrap();
        drop(recovery);
        let clean = NativeInputLease::new(Some(&path), false).unwrap();
        assert_eq!(clean.owned(), 0);
        drop(clean);
        let _ = fs::remove_file(&path);
    }

    // "post-journal denial clears only a never-dispatched intent before any input"
    #[test]
    fn post_journal_denial_clears_only_a_never_dispatched_intent_before_any_input() {
        let path = temp_path("arm");
        let lease = NativeInputLease::new(Some(&path), false).unwrap();
        let mut verified = false;
        let result = arm_native_input(&lease, NativeInputLease::LEFT, || {
            verified = true;
            Err(fail("E_CANCELLED"))
        });
        assert_eq!(result.unwrap_err().code, "E_CANCELLED");
        assert!(verified && lease.owned() == 0);
        arm_native_input(&lease, NativeInputLease::KEY0, || Ok(())).unwrap();
        assert_eq!(lease.owned(), NativeInputLease::KEY0);
        let again = arm_native_input(&lease, NativeInputLease::KEY0, || Err(fail("SHOULD_NOT_RUN")));
        assert_eq!(again.unwrap_err().code, "E_PARTIAL_EXECUTION");
        assert_eq!(lease.owned(), NativeInputLease::KEY0);
        lease.clear(NativeInputLease::KEY0).unwrap();
        drop(lease);
        let _ = fs::remove_file(&path);
    }

    // "recovery refuses malformed or unknown ownership journals instead of broad input release"
    #[test]
    fn recovery_refuses_malformed_or_unknown_ownership_journals_instead_of_broad_input_release() {
        let path = temp_path("journal");
        let mut unknown = b"ADLINP1\n".to_vec();
        unknown.extend_from_slice(&[8, 0, 0, 0]);
        for bytes in [b"invalid".to_vec(), unknown] {
            fs::write(&path, &bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(denied(NativeInputLease::new(Some(&path), true)));
        }
        let _ = fs::remove_file(&path);
    }

    // "AX reads retry only transient cannotComplete and have a bounded convergence window"
    #[test]
    fn ax_reads_retry_only_transient_cannot_complete_and_have_a_bounded_convergence_window() {
        let cancellation = InputCancellation::new();
        let mut attempts = 0;
        let status = input_read_status_with(&cancellation, || {
            attempts += 1;
            if attempts < 3 {
                AxStatus::CannotComplete
            } else {
                AxStatus::Success
            }
        })
        .unwrap();
        assert!(status == AxStatus::Success && attempts == 3);
        attempts = 0;
        let permanent = input_read_status_with(&cancellation, || {
            attempts += 1;
            AxStatus::AttributeUnsupported
        })
        .unwrap();
        assert!(permanent == AxStatus::AttributeUnsupported && attempts == 1);
        let started = uptime();
        let busy = input_read_status_with(&cancellation, || AxStatus::CannotComplete).unwrap();
        let elapsed = uptime() - started;
        assert!(busy == AxStatus::CannotComplete && (0.24..0.5).contains(&elapsed), "{elapsed}");
    }

    // "cancel during read-only AX convergence prevents another provider call"
    #[test]
    fn cancel_during_read_only_ax_convergence_prevents_another_provider_call() {
        let cancellation = InputCancellation::new();
        cancellation.begin("r_busy").unwrap();
        let mut attempts = 0;
        let result = input_read_status_with(&cancellation, || {
            attempts += 1;
            cancellation.cancel("r_busy");
            AxStatus::CannotComplete
        });
        assert!(denied(result));
        assert_eq!(attempts, 1);
        cancellation.end();
    }

    #[test]
    fn wait_released_is_bounded() {
        let mut polls = 0;
        wait_released(|| {
            polls += 1;
            polls < 3
        })
        .unwrap();
        let started = uptime();
        let error = wait_released(|| true).unwrap_err();
        assert!(error.code == "E_PARTIAL_EXECUTION" && error.uncertain);
        assert!(uptime() - started < 0.5);
    }
}
