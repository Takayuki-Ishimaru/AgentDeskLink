use std::{mem::size_of, ptr, slice};

const JOURNAL_MAGIC: [u8; 8] = *b"ADLINP1\n";
pub(crate) const JOURNAL_BYTES: usize = JOURNAL_MAGIC.len() + size_of::<u32>();
const INPUT_MASK: u32 = 0b111;

#[repr(C)]
pub struct InputJournal {
    mask: u32,
    valid: bool,
}

pub(crate) fn decode_journal(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return Some(0);
    }
    let bytes = bytes.strip_prefix(&JOURNAL_MAGIC)?;
    let mask = u32::from_le_bytes(bytes.try_into().ok()?);
    (mask & !INPUT_MASK == 0).then_some(mask)
}

pub(crate) fn encode_journal(mask: u32) -> Option<[u8; JOURNAL_BYTES]> {
    if mask & !INPUT_MASK != 0 {
        return None;
    }
    let mut bytes = [0; JOURNAL_BYTES];
    bytes[..JOURNAL_MAGIC.len()].copy_from_slice(&JOURNAL_MAGIC);
    bytes[JOURNAL_MAGIC.len()..].copy_from_slice(&mask.to_le_bytes());
    Some(bytes)
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_journal_decode(
    bytes: *const u8,
    length: usize,
) -> InputJournal {
    if length == 0 {
        return InputJournal {
            mask: 0,
            valid: true,
        };
    }
    let invalid = InputJournal {
        mask: 0,
        valid: false,
    };
    if length != JOURNAL_BYTES || bytes.is_null() {
        return invalid;
    }
    // The caller owns a stable byte span of exactly the journal size.
    match decode_journal(unsafe { slice::from_raw_parts(bytes, length) }) {
        Some(mask) => InputJournal { mask, valid: true },
        None => invalid,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_journal_encode(
    mask: u32,
    output: *mut u8,
    length: usize,
) -> bool {
    if length != JOURNAL_BYTES || output.is_null() {
        return false;
    }
    let Some(bytes) = encode_journal(mask) else {
        return false;
    };
    // The caller provides 12 writable bytes, which may be uninitialized.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
    true
}

const EVENT_DISABLED: u32 = 1;
const EVENT_LEFT_UP: u32 = 2;
const EVENT_KEY_ZERO_UP: u32 = 3;
const EVENT_KEY_DELETE_UP: u32 = 4;

fn receipt_index(event: u32) -> Option<usize> {
    match event {
        EVENT_LEFT_UP => Some(0),
        EVENT_KEY_ZERO_UP => Some(1),
        EVENT_KEY_DELETE_UP => Some(2),
        _ => None,
    }
}

#[repr(C)]
pub struct InputMonitorState {
    tag: i64,
    receipts: [u64; 3],
    valid: bool,
    changed: bool,
    armed: bool,
    stopped: bool,
    published: bool,
    tap_failed: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputReleaseStatus {
    Unavailable = 0,
    Waiting = 1,
    Confirmed = 2,
    CleanupOnly = 3,
}

#[no_mangle]
pub extern "C" fn adl_mac_input_monitor_new(tag: i64) -> InputMonitorState {
    InputMonitorState {
        tag,
        receipts: [0; 3],
        valid: false,
        changed: false,
        armed: false,
        stopped: false,
        published: false,
        tap_failed: false,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_monitor_publish(
    state: *mut InputMonitorState,
    tap_available: bool,
) -> bool {
    let Some(state) = (unsafe { state.as_mut() }) else {
        return true;
    };
    if !state.published {
        state.published = true;
        state.valid = tap_available && !state.stopped && !state.tap_failed;
    }
    state.stopped
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_monitor_event(
    state: *mut InputMonitorState,
    kind: u32,
    observed_tag: i64,
) {
    let Some(state) = (unsafe { state.as_mut() }) else {
        return;
    };
    if kind == EVENT_DISABLED {
        state.valid = false;
        state.changed = true;
        state.tap_failed = true;
        return;
    }
    if observed_tag != state.tag {
        state.changed |= state.armed;
        return;
    }
    if state.valid {
        if let Some(index) = receipt_index(kind) {
            state.receipts[index] = state.receipts[index].wrapping_add(1);
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_monitor_arm(state: *mut InputMonitorState) {
    if let Some(state) = unsafe { state.as_mut() } {
        state.armed = true;
        state.changed = false;
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_monitor_ready(state: *const InputMonitorState) -> bool {
    unsafe { state.as_ref() }.is_some_and(|state| state.valid && !state.changed)
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_monitor_stop(state: *mut InputMonitorState) {
    if let Some(state) = unsafe { state.as_mut() } {
        state.stopped = true;
        state.valid = false;
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_monitor_receipt(
    state: *const InputMonitorState,
    kind: u32,
) -> u64 {
    match (unsafe { state.as_ref() }, receipt_index(kind)) {
        (Some(state), Some(index)) => state.receipts[index],
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_monitor_release_status(
    state: *const InputMonitorState,
    kind: u32,
    after: u64,
) -> InputReleaseStatus {
    let (Some(state), Some(index)) = (unsafe { state.as_ref() }, receipt_index(kind)) else {
        return InputReleaseStatus::Unavailable;
    };
    if !state.valid {
        return InputReleaseStatus::Unavailable;
    }
    if state.receipts[index] <= after {
        return InputReleaseStatus::Waiting;
    }
    if state.changed {
        // Cleanup still requires OS verification that the button or key is up.
        return InputReleaseStatus::CleanupOnly;
    }
    InputReleaseStatus::Confirmed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_format_is_compatible_for_every_recoverable_mask() {
        let empty = unsafe { adl_mac_input_journal_decode(std::ptr::null(), 0) };
        assert!(empty.valid);
        assert_eq!(empty.mask, 0);
        for mask in 0_u32..=INPUT_MASK {
            let mut encoded = [0; JOURNAL_BYTES];
            assert!(unsafe {
                adl_mac_input_journal_encode(mask, encoded.as_mut_ptr(), encoded.len())
            });
            assert_eq!(&encoded[..8], b"ADLINP1\n");
            assert_eq!(&encoded[8..], &mask.to_le_bytes());
            let decoded = unsafe { adl_mac_input_journal_decode(encoded.as_ptr(), encoded.len()) };
            assert!(decoded.valid);
            assert_eq!(decoded.mask, mask);
        }
    }

    #[test]
    fn journal_rejects_incomplete_or_foreign_masks_and_leaves_failed_writes_untouched() {
        let mut bytes = *b"ADLINP1\n\x01\x00\x00\x00";
        for length in [1, 11, 13] {
            assert!(!unsafe { adl_mac_input_journal_decode(bytes.as_ptr(), length) }.valid);
        }
        bytes[8] = 8;
        assert!(!unsafe { adl_mac_input_journal_decode(bytes.as_ptr(), bytes.len()) }.valid);
        bytes[8] = 1;
        bytes[11] = 1;
        assert!(!unsafe { adl_mac_input_journal_decode(bytes.as_ptr(), bytes.len()) }.valid);
        bytes[11] = 0;
        bytes[0] = b'X';
        assert!(!unsafe { adl_mac_input_journal_decode(bytes.as_ptr(), bytes.len()) }.valid);
        assert!(!unsafe { adl_mac_input_journal_decode(std::ptr::null(), JOURNAL_BYTES) }.valid);
        let original = bytes;
        assert!(!unsafe { adl_mac_input_journal_encode(8, bytes.as_mut_ptr(), bytes.len()) });
        assert!(!unsafe { adl_mac_input_journal_encode(1, bytes.as_mut_ptr(), bytes.len() - 1) });
        assert_eq!(bytes, original);
    }

    #[test]
    fn monitor_requires_the_exact_tag_channel_and_new_counter_value() {
        let mut state = adl_mac_input_monitor_new(123);
        unsafe {
            assert!(!adl_mac_input_monitor_ready(&state));
            assert!(!adl_mac_input_monitor_publish(&mut state, true));
            adl_mac_input_monitor_event(&mut state, EVENT_KEY_ZERO_UP, 124);
            assert!(adl_mac_input_monitor_ready(&state));
            adl_mac_input_monitor_arm(&mut state);
            adl_mac_input_monitor_event(&mut state, 0, 123);
            assert!(adl_mac_input_monitor_ready(&state));
            assert_eq!(adl_mac_input_monitor_receipt(&state, EVENT_KEY_ZERO_UP), 0);
            adl_mac_input_monitor_event(&mut state, EVENT_KEY_ZERO_UP, 123);
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_KEY_ZERO_UP, 0),
                InputReleaseStatus::Confirmed
            );
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_KEY_ZERO_UP, 1),
                InputReleaseStatus::Waiting
            );
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_LEFT_UP, 0),
                InputReleaseStatus::Waiting
            );
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_KEY_DELETE_UP, 0),
                InputReleaseStatus::Waiting
            );
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, 255, 0),
                InputReleaseStatus::Unavailable
            );
        }
    }

    #[test]
    fn interference_allows_only_release_cleanup_and_a_failed_tap_confirms_nothing() {
        let mut state = adl_mac_input_monitor_new(123);
        unsafe {
            adl_mac_input_monitor_publish(&mut state, true);
            adl_mac_input_monitor_arm(&mut state);
            adl_mac_input_monitor_event(&mut state, EVENT_LEFT_UP, 124);
            assert!(!adl_mac_input_monitor_ready(&state));
            assert_eq!(adl_mac_input_monitor_receipt(&state, EVENT_LEFT_UP), 0);
            adl_mac_input_monitor_event(&mut state, EVENT_LEFT_UP, 123);
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_LEFT_UP, 0),
                InputReleaseStatus::CleanupOnly
            );
            adl_mac_input_monitor_arm(&mut state);
            assert!(adl_mac_input_monitor_ready(&state));
            adl_mac_input_monitor_event(&mut state, EVENT_KEY_DELETE_UP, 123);
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_KEY_DELETE_UP, 0),
                InputReleaseStatus::Confirmed
            );
            adl_mac_input_monitor_event(&mut state, 0, 124);
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_KEY_DELETE_UP, 0),
                InputReleaseStatus::CleanupOnly
            );
            adl_mac_input_monitor_event(&mut state, EVENT_DISABLED, 123);
            adl_mac_input_monitor_publish(&mut state, true);
            adl_mac_input_monitor_event(&mut state, EVENT_LEFT_UP, 123);
            assert_eq!(adl_mac_input_monitor_receipt(&state, EVENT_LEFT_UP), 1);
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_LEFT_UP, 0),
                InputReleaseStatus::Unavailable
            );
            adl_mac_input_monitor_arm(&mut state);
            assert!(!adl_mac_input_monitor_ready(&state));
        }
    }

    #[test]
    fn stop_before_tap_initialization_cannot_revive_the_monitor() {
        let mut state = adl_mac_input_monitor_new(123);
        unsafe {
            adl_mac_input_monitor_stop(&mut state);
            assert!(adl_mac_input_monitor_publish(&mut state, true));
            adl_mac_input_monitor_event(&mut state, EVENT_KEY_DELETE_UP, 123);
            assert!(!adl_mac_input_monitor_ready(&state));
            assert_eq!(
                adl_mac_input_monitor_release_status(&state, EVENT_KEY_DELETE_UP, 0),
                InputReleaseStatus::Unavailable
            );
        }
        let mut failed = adl_mac_input_monitor_new(123);
        unsafe {
            adl_mac_input_monitor_event(&mut failed, EVENT_DISABLED, 123);
            assert!(!adl_mac_input_monitor_publish(&mut failed, true));
            adl_mac_input_monitor_arm(&mut failed);
            assert!(!adl_mac_input_monitor_ready(&failed));
            assert_eq!(
                adl_mac_input_monitor_release_status(&failed, EVENT_LEFT_UP, 0),
                InputReleaseStatus::Unavailable
            );
        }
    }
}
