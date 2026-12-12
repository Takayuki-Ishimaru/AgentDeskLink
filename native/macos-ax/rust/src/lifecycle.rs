use std::{ffi::c_char, slice};

// Both values are decimal fields from Darwin's proc_bsdinfo. Bound the
// borrowed span before turning it into a slice.
const START_LIMIT: usize = 64;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Invalid = 0,
    Status = 1,
    Launch = 2,
    Quit = 3,
}

unsafe fn bytes<'a>(value: *const c_char, length: usize, limit: usize) -> Option<&'a [u8]> {
    if value.is_null() || length == 0 || length > limit {
        return None;
    }
    // Swift lends the UTF-8 buffer to the synchronous call.
    Some(unsafe { slice::from_raw_parts(value.cast(), length) })
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_lifecycle_action(value: *const c_char, length: usize) -> Action {
    match unsafe { bytes(value, length, 6) } {
        Some(b"status") => Action::Status,
        Some(b"launch") => Action::Launch,
        Some(b"quit") => Action::Quit,
        _ => Action::Invalid,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_lifecycle_identity_matches(
    expected_pid: i32,
    expected_start: *const c_char,
    expected_length: usize,
    observed_pid: i32,
    observed_start: *const c_char,
    observed_length: usize,
) -> bool {
    if expected_pid != observed_pid {
        return false;
    }
    match unsafe {
        (
            bytes(expected_start, expected_length, START_LIMIT),
            bytes(observed_start, observed_length, START_LIMIT),
        )
    } {
        (Some(expected), Some(observed)) => expected == observed,
        _ => false,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_lifecycle_created_after(
    start: *const c_char,
    length: usize,
    earliest: f64,
    prior: bool,
) -> bool {
    if prior {
        return false;
    }
    let Some(value) = unsafe { bytes(start, length, START_LIMIT) }
        .and_then(|value| std::str::from_utf8(value).ok())
    else {
        return false;
    };
    // Swift's previous split omitted empty fields and used the same floating
    // point comparison to the timestamp recorded immediately before launch.
    let mut fields = value.split(':').filter(|field| !field.is_empty());
    let (Some(seconds), Some(micros), None) = (fields.next(), fields.next(), fields.next()) else {
        return false;
    };
    let (Ok(seconds), Ok(micros)) = (seconds.parse::<f64>(), micros.parse::<f64>()) else {
        return false;
    };
    (0.0..1_000_000.0).contains(&micros) && seconds + micros / 1_000_000.0 >= earliest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_requires_a_fixed_action() {
        for (name, expected) in [
            ("status", Action::Status),
            ("launch", Action::Launch),
            ("quit", Action::Quit),
            ("activate", Action::Invalid),
            ("open-url", Action::Invalid),
            ("quit\0", Action::Invalid),
            ("QUIT", Action::Invalid),
        ] {
            assert_eq!(
                unsafe { adl_mac_lifecycle_action(name.as_ptr().cast(), name.len()) },
                expected
            );
        }
    }

    #[test]
    fn ownership_requires_pid_and_exact_observed_start() {
        let expected = "100:23";
        for (pid, observed, accepted) in [
            (123, "100:23", true),
            (124, "100:23", false),
            (123, "100:24", false),
            (123, "0100:23", false),
            (123, "", false),
        ] {
            assert_eq!(
                unsafe {
                    adl_mac_lifecycle_identity_matches(
                        123,
                        expected.as_ptr().cast(),
                        expected.len(),
                        pid,
                        observed.as_ptr().cast(),
                        observed.len(),
                    )
                },
                accepted
            );
        }
    }

    #[test]
    fn launch_does_not_adopt_an_older_or_preexisting_process() {
        for (start, earliest, prior, accepted) in [
            ("100:250000", 100.2, false, true),
            ("100:250000", 100.25, false, true),
            ("100:250000", 100.3, false, false),
            ("100:250000", 100.2, true, false),
            ("100:1000000", 99.0, false, false),
            ("100:-1", 99.0, false, false),
            ("100:NaN", 99.0, false, false),
            ("100:100:2", 99.0, false, false),
            ("bad", 0.0, false, false),
        ] {
            assert_eq!(
                unsafe {
                    adl_mac_lifecycle_created_after(
                        start.as_ptr().cast(),
                        start.len(),
                        earliest,
                        prior,
                    )
                },
                accepted,
                "{start}"
            );
        }
    }
}
