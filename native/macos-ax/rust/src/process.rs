use std::mem::{size_of, MaybeUninit};

#[repr(C)]
pub struct ProcessStart {
    pub seconds: u64,
    pub microseconds: u64,
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_process_start(pid: i32, stamp: *mut ProcessStart) -> bool {
    if stamp.is_null() {
        return false;
    }
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // libproc writes the Darwin structure only when this exact flavor and size match.
    let copied = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if copied != size {
        return false;
    }
    let info = unsafe { info.assume_init() };
    unsafe {
        stamp.write(ProcessStart {
            seconds: info.pbi_start_tvsec,
            microseconds: info.pbi_start_tvusec,
        });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_current_start_without_altering_failed_outputs() {
        let mut first = MaybeUninit::uninit();
        let pid = std::process::id() as i32;
        assert!(unsafe { adl_mac_process_start(pid, first.as_mut_ptr()) });
        let mut first = unsafe { first.assume_init() };
        assert!(first.seconds > 0);
        assert!(first.microseconds < 1_000_000);
        let mut second = MaybeUninit::uninit();
        assert!(unsafe { adl_mac_process_start(pid, second.as_mut_ptr()) });
        let second = unsafe { second.assume_init() };
        assert!(!unsafe { adl_mac_process_start(-1, &mut first) });
        assert_eq!(
            (first.seconds, first.microseconds),
            (second.seconds, second.microseconds)
        );
    }
}
