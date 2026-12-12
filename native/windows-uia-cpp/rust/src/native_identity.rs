const MAX_FOCUS_COMPONENTS: usize = 256;
#[cfg(windows)]
pub(crate) const FOCUS_CAPACITY: usize = 2 + MAX_FOCUS_COMPONENTS * 8;
#[cfg(windows)]
pub(crate) use windows::{
    adl_uia_executable_path, adl_uia_executable_path_for_pid, adl_uia_focus_identity,
    adl_uia_process_start,
};
#[cfg(windows)]
pub(crate) use windows::adl_uia_canonical_path;

fn normalize_path(path: &mut [u16], lower: impl Fn(u16) -> u16) -> usize {
    const SLASH: u16 = b'\\' as u16;
    const QUESTION: u16 = b'?' as u16;
    for unit in path.iter_mut() {
        if *unit == b'/' as u16 {
            *unit = SLASH;
        }
    }
    let mut len = path.len();
    if path.starts_with(&[SLASH, SLASH, QUESTION, SLASH])
        || path.starts_with(&[SLASH, QUESTION, QUESTION, SLASH])
    {
        path.copy_within(4.., 0);
        len -= 4;
    }
    while len > 3 && path[len - 1] == SLASH {
        len -= 1;
    }
    for unit in &mut path[..len] {
        *unit = lower(*unit);
    }
    len
}

fn encode_focus(values: &[i32], output: &mut [u8]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if values.is_empty() || values.len() > MAX_FOCUS_COMPONENTS {
        return 0;
    }
    let required = 2 + values.len() * 8;
    if output.len() < required {
        return 0;
    }
    output[..2].copy_from_slice(b"r:");
    for (chunk, value) in output[2..required].chunks_exact_mut(8).zip(values) {
        let mut value = *value as u32;
        for digit in chunk.iter_mut().rev() {
            *digit = HEX[(value & 15) as usize];
            value >>= 4;
        }
    }
    required
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{ffi::c_void, ptr, slice};

    type Handle = *mut c_void;
    const MAX_PATH_UNITS: usize = 4096;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_READ_WRITE_DELETE: u32 = 0x0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_NAME_NORMALIZED_VOLUME_NAME_DOS: u32 = 0;
    const VT_I4: u16 = 3;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn QueryFullProcessImageNameW(
            process: Handle,
            flags: u32,
            path: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CreateFileW(
            path: *const u16,
            access: u32,
            share: u32,
            security: *mut c_void,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn GetFinalPathNameByHandleW(
            file: Handle,
            path: *mut u16,
            capacity: u32,
            flags: u32,
        ) -> u32;
        #[allow(clashing_extern_declarations)]
        fn GetProcessTimes(
            process: Handle,
            created: *mut FileTime,
            exited: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }

    #[link(name = "oleaut32")]
    extern "system" {
        fn SafeArrayGetDim(array: *mut c_void) -> u32;
        fn SafeArrayGetVartype(array: *mut c_void, kind: *mut u16) -> i32;
        fn SafeArrayGetElemsize(array: *mut c_void) -> u32;
        fn SafeArrayGetLBound(array: *mut c_void, dimension: u32, bound: *mut i32) -> i32;
        fn SafeArrayGetUBound(array: *mut c_void, dimension: u32, bound: *mut i32) -> i32;
        fn SafeArrayGetElement(array: *mut c_void, index: *mut i32, value: *mut c_void) -> i32;
    }

    extern "C" {
        // MSVC declares wint_t as unsigned short. Use the same CRT mapping as
        // the former C++ code, including any active CRT locale.
        fn towlower(unit: u16) -> u16;
    }

    struct OwnedHandle(Handle);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    fn checked_capacity(capacity: usize) -> bool {
        (1..=MAX_PATH_UNITS).contains(&capacity)
    }

    unsafe fn normalize_output(output: *mut u16, length: u32) -> usize {
        let out = unsafe { slice::from_raw_parts_mut(output, length as usize) };
        normalize_path(out, |unit| unsafe { towlower(unit) })
    }

    /// The caller holds the process handle and a writable UTF-16 buffer.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_executable_path(
        process: Handle,
        output: *mut u16,
        capacity: usize,
    ) -> usize {
        if process.is_null() || output.is_null() || !checked_capacity(capacity) {
            return 0;
        }
        let mut length = capacity as u32;
        if unsafe { QueryFullProcessImageNameW(process, 0, output, &mut length) } == 0
            || length == 0
            || length as usize >= capacity
        {
            return 0;
        }
        unsafe { normalize_output(output, length) }
    }

    /// The caller holds a writable UTF-16 buffer. Only query rights are requested.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_executable_path_for_pid(
        pid: u32,
        output: *mut u16,
        capacity: usize,
    ) -> usize {
        if pid == 0 || output.is_null() || !checked_capacity(capacity) {
            return 0;
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return 0;
        }
        let process = OwnedHandle(process);
        unsafe { adl_uia_executable_path(process.0, output, capacity) }
    }

    /// `path` is a borrowed NUL-terminated UTF-16 path and `output` is writable.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_canonical_path(
        path: *const u16,
        output: *mut u16,
        capacity: usize,
    ) -> usize {
        if path.is_null() || output.is_null() || !checked_capacity(capacity) {
            return 0;
        }
        let file = unsafe {
            CreateFileW(
                path,
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ_WRITE_DELETE,
                ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                ptr::null_mut(),
            )
        };
        if file as isize == -1 {
            return 0;
        }
        let file = OwnedHandle(file);
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.0,
                output,
                capacity as u32,
                FILE_NAME_NORMALIZED_VOLUME_NAME_DOS,
            )
        };
        if length == 0 || length as usize >= capacity {
            return 0;
        }
        unsafe { normalize_output(output, length) }
    }

    /// The caller holds the process handle and a writable creation-time slot.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_process_start(process: Handle, result: *mut u64) -> bool {
        if result.is_null() {
            return false;
        }
        unsafe { result.write(0) };
        if process.is_null() {
            return false;
        }
        let mut created = FileTime::default();
        let mut exited = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        if unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
            == 0
        {
            return false;
        }
        unsafe { result.write((u64::from(created.high) << 32) | u64::from(created.low)) };
        true
    }

    /// The caller owns the SAFEARRAY and keeps it valid and unchanged during
    /// this call. Output is borrowed and contains an identity only on success.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_focus_identity(
        array: *mut c_void,
        output: *mut u8,
        capacity: usize,
    ) -> usize {
        let mut kind = 0;
        let mut lower = 0;
        let mut upper = -1;
        if array.is_null()
            || output.is_null()
            || unsafe { SafeArrayGetDim(array) } != 1
            || unsafe { SafeArrayGetVartype(array, &mut kind) } < 0
            || kind != VT_I4
            || unsafe { SafeArrayGetElemsize(array) } != std::mem::size_of::<i32>() as u32
            || unsafe { SafeArrayGetLBound(array, 1, &mut lower) } < 0
            || unsafe { SafeArrayGetUBound(array, 1, &mut upper) } < 0
        {
            return 0;
        }
        let count = i64::from(upper) - i64::from(lower) + 1;
        if !(1..=MAX_FOCUS_COMPONENTS as i64).contains(&count) {
            return 0;
        }
        let required = 2 + count as usize * 8;
        if capacity < required {
            return 0;
        }
        let mut components = [0_i32; MAX_FOCUS_COMPONENTS];
        let components = &mut components[..count as usize];
        for (offset, value) in components.iter_mut().enumerate() {
            let mut index = (i64::from(lower) + offset as i64) as i32;
            if unsafe { SafeArrayGetElement(array, &mut index, (value as *mut i32).cast()) } < 0 {
                return 0;
            }
        }
        encode_focus(components, unsafe {
            slice::from_raw_parts_mut(output, required)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_normalization_preserves_roots_and_windows_prefix_behavior() {
        for (input, expected) in [
            (r"\\?\C:/APP/EXE\\", r"c:\app\exe"),
            (r"\??\C:\", r"c:\"),
            (r"\\SERVER\Share\\", r"\\server\share"),
            (r"C:\Ä😀\Tool.EXE", r"c:\Ä😀\tool.exe"),
        ] {
            let mut path: Vec<_> = input.encode_utf16().collect();
            let len = normalize_path(&mut path, |unit| match unit {
                65..=90 => unit + 32,
                _ => unit,
            });
            assert_eq!(String::from_utf16(&path[..len]).unwrap(), expected);
        }
    }

    #[test]
    fn complete_focus_identity_retains_signed_components_without_truncation() {
        let mut encoded = [0_u8; 2 + MAX_FOCUS_COMPONENTS * 8];
        let mut input = [0_i32; MAX_FOCUS_COMPONENTS];
        input[MAX_FOCUS_COMPONENTS - 2] = i32::MIN;
        input[MAX_FOCUS_COMPONENTS - 1] = -1;
        assert_eq!(encode_focus(&input, &mut encoded), encoded.len());
        assert!(encoded.starts_with(b"r:00000000"));
        assert!(encoded.ends_with(b"80000000ffffffff"));
        assert_eq!(encode_focus(&input, &mut encoded[1..]), 0);
        assert_eq!(encode_focus(&[], &mut encoded), 0);
        assert_eq!(
            encode_focus(&[0; MAX_FOCUS_COMPONENTS + 1], &mut encoded),
            0
        );
    }
}
