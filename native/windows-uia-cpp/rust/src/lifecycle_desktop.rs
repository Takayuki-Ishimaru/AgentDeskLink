use std::ffi::c_void;

const DESKTOP_PREFIX: [u16; 4] = [b'A' as u16, b'D' as u16, b'L' as u16, b'-' as u16];
const TOKEN_UNITS: usize = 32;

fn is_hex(unit: u16) -> bool {
    (u16::from(b'0')..=u16::from(b'9')).contains(&unit)
        || (u16::from(b'a')..=u16::from(b'f')).contains(&unit)
}

fn is_private_name(name: &[u16]) -> bool {
    name.len() == DESKTOP_PREFIX.len() + TOKEN_UNITS
        && name.starts_with(&DESKTOP_PREFIX)
        && name[DESKTOP_PREFIX.len()..].iter().copied().all(is_hex)
}

fn append_argument(command: &mut Vec<u16>, argument: &[u16]) {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    command.push(QUOTE);
    let mut slashes = 0;
    for &unit in argument {
        if unit == SLASH {
            slashes += 1;
            continue;
        }
        let preceding = if unit == QUOTE {
            slashes * 2 + 1
        } else {
            slashes
        };
        command.extend(std::iter::repeat(SLASH).take(preceding));
        slashes = 0;
        command.push(unit);
    }
    command.extend(std::iter::repeat(SLASH).take(slashes * 2));
    command.push(QUOTE);
}

type Handle = *mut c_void;

#[repr(C)]
struct StartupInfo {
    size: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    columns: u32,
    rows: u32,
    fill: u32,
    flags: u32,
    show: u16,
    reserved_size: u16,
    reserved_data: *mut u8,
    input: Handle,
    output: Handle,
    error: Handle,
}

#[repr(C)]
struct StartupInfoEx {
    startup: StartupInfo,
    attributes: *mut c_void,
}

#[repr(C)]
pub(crate) struct ProcessInfo {
    pub(crate) process: Handle,
    pub(crate) thread: Handle,
    pub(crate) process_id: u32,
    thread_id: u32,
}

#[repr(C, align(8))]
#[derive(Default)]
struct BasicJobLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    minimum_working_set: usize,
    maximum_working_set: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct JobLimits {
    basic: BasicJobLimits,
    io_counters: [u64; 6],
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}

#[cfg(windows)]
pub(crate) use windows::{adl_uia_on_lifecycle_desktop, adl_uia_run_lifecycle_worker, create_configured_application};

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{mem, ptr, slice};

    const MAX_COMMAND_UNITS: usize = 32_768;
    const DESKTOP_NAME_UNITS: usize = 256;
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const DESKTOP_CREATEWINDOW: u32 = 0x0002;
    const DESKTOP_CREATEMENU: u32 = 0x0004;
    const DESKTOP_HOOKCONTROL: u32 = 0x0008;
    const DESKTOP_ENUMERATE: u32 = 0x0040;
    const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
    const UOI_NAME: i32 = 2;
    const STD_HANDLES: [u32; 3] = [(-10_i32) as u32, (-11_i32) as u32, (-12_i32) as u32];
    const DUPLICATE_SAME_ACCESS: u32 = 2;
    const EXTENDED_JOB_LIMIT_INFORMATION: i32 = 9;
    const JOB_SILENT_BREAKAWAY_OK: u32 = 0x1000;
    const JOB_KILL_ON_CLOSE: u32 = 0x2000;
    const STARTF_USESTDHANDLES: u32 = 0x0100;
    const STARTF_FORCEOFFFEEDBACK: u32 = 0x0080;
    const STARTF_USESHOWWINDOW: u32 = 0x0001;
    const SW_SHOWNOACTIVATE: u16 = 4;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const HANDLE_LIST: usize = 0x0002_0002;
    const JOB_LIST: usize = 0x0002_000d;
    const WAIT_OBJECT_0: u32 = 0;
    const INFINITE: u32 = u32::MAX;

    #[link(name = "user32")]
    extern "system" {
        fn GetThreadDesktop(thread: u32) -> Handle;
        fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> Handle;
        fn GetUserObjectInformationW(
            handle: Handle,
            index: i32,
            buffer: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn CreateDesktopW(
            name: *const u16,
            device: *const u16,
            device_mode: *mut c_void,
            flags: u32,
            access: u32,
            security: *mut c_void,
        ) -> Handle;
        fn CloseDesktop(desktop: Handle) -> i32;
    }

    extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn GetCurrentProcess() -> Handle;
        fn GetStdHandle(which: u32) -> Handle;
        fn DuplicateHandle(
            source_process: Handle,
            source: Handle,
            target_process: Handle,
            target: *mut Handle,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
        fn CreateJobObjectW(security: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, kind: i32, info: *mut c_void, size: u32) -> i32;
        fn GetModuleFileNameW(module: Handle, path: *mut u16, capacity: u32) -> u32;
        fn InitializeProcThreadAttributeList(
            attributes: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            attributes: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *mut c_void,
            size: usize,
            old: *mut c_void,
            returned: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(attributes: *mut c_void);
        fn GetProcessHeap() -> Handle;
        fn HeapAlloc(heap: Handle, flags: u32, bytes: usize) -> *mut c_void;
        fn HeapFree(heap: Handle, flags: u32, address: *mut c_void) -> i32;
        fn CreateProcessW(
            app: *const u16,
            command: *mut u16,
            process_attributes: *mut c_void,
            thread_attributes: *mut c_void,
            inherit: i32,
            flags: u32,
            environment: *mut c_void,
            directory: *const u16,
            startup: *mut StartupInfo,
            process: *mut ProcessInfo,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    }

    extern "C" {
        fn _wcsicmp(a: *const u16, b: *const u16) -> i32;
    }

    /// Safety: path is a trusted NUL-terminated canonical UTF-16 executable.
    pub(crate) unsafe fn create_configured_application(path: *const u16) -> Option<ProcessInfo> {
        let mut startup: StartupInfo = unsafe { mem::zeroed() };
        startup.size = mem::size_of::<StartupInfo>() as u32;
        startup.flags = STARTF_USESHOWWINDOW | STARTF_FORCEOFFFEEDBACK;
        startup.show = SW_SHOWNOACTIVATE;
        let mut child = unsafe { mem::zeroed() };
        // Inherit the helper's private desktop, with no inherited handles or stdio.
        let created = unsafe {
            CreateProcessW(
                path,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                CREATE_NO_WINDOW,
                ptr::null_mut(),
                ptr::null(),
                &mut startup,
                &mut child,
            )
        };
        (created != 0).then_some(child)
    }

    struct OwnedDesktop(Handle);

    impl Drop for OwnedDesktop {
        fn drop(&mut self) {
            unsafe { CloseDesktop(self.0) };
        }
    }

    struct OwnedHandle(Handle);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    struct Attributes {
        heap: Handle,
        list: *mut c_void,
    }

    impl Attributes {
        fn new() -> Option<Self> {
            let mut bytes = 0;
            unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 2, 0, &mut bytes) };
            let heap = unsafe { GetProcessHeap() };
            if heap.is_null() || bytes == 0 {
                return None;
            }
            let list = unsafe { HeapAlloc(heap, 0, bytes) };
            if list.is_null() {
                return None;
            }
            if unsafe { InitializeProcThreadAttributeList(list, 2, 0, &mut bytes) } == 0 {
                unsafe { HeapFree(heap, 0, list) };
                return None;
            }
            Some(Self { heap, list })
        }

        // Windows borrows these values through DeleteProcThreadAttributeList.
        unsafe fn add<T>(&self, key: usize, value: *mut T) -> bool {
            unsafe {
                UpdateProcThreadAttribute(
                    self.list,
                    0,
                    key,
                    value.cast(),
                    mem::size_of::<T>(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) != 0
            }
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.list);
                HeapFree(self.heap, 0, self.list);
            }
        }
    }

    fn desktop_name(desktop: Handle, name: &mut [u16]) -> usize {
        if desktop.is_null() {
            return 0;
        }
        let size = mem::size_of_val(name) as u32;
        let mut needed = 0;
        if unsafe {
            GetUserObjectInformationW(
                desktop,
                UOI_NAME,
                name.as_mut_ptr().cast(),
                size,
                &mut needed,
            )
        } == 0
            || needed > size
        {
            return 0;
        }
        name.iter().position(|&unit| unit == 0).unwrap_or(0)
    }

    /// # Safety
    /// `desktop` is borrowed and `output` holds `capacity` writable UTF-16 units.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_desktop_name(
        desktop: Handle,
        output: *mut u16,
        capacity: usize,
    ) -> usize {
        if output.is_null() || !(1..=DESKTOP_NAME_UNITS).contains(&capacity) {
            return 0;
        }
        let name = unsafe { slice::from_raw_parts_mut(output, capacity) };
        name.fill(0);
        desktop_name(desktop, name)
    }

    #[no_mangle]
    pub extern "C" fn adl_uia_on_lifecycle_desktop() -> bool {
        let mut own = [0_u16; DESKTOP_NAME_UNITS];
        let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        let length = desktop_name(desktop, &mut own);
        if !is_private_name(&own[..length]) {
            return false;
        }
        let input = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
        if input.is_null() {
            return false;
        }
        let input = OwnedDesktop(input);
        let mut human = [0_u16; DESKTOP_NAME_UNITS];
        desktop_name(input.0, &mut human) != 0
            && unsafe { _wcsicmp(own.as_ptr(), human.as_ptr()) } != 0
    }

    fn duplicate_stdio(which: u32) -> Option<OwnedHandle> {
        let process = unsafe { GetCurrentProcess() };
        let original = unsafe { GetStdHandle(which) };
        if original.is_null() || original as isize == -1 {
            return None;
        }
        let mut duplicate = ptr::null_mut();
        let copied = unsafe {
            DuplicateHandle(
                process,
                original,
                process,
                &mut duplicate,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        };
        (copied != 0).then(|| OwnedHandle(duplicate))
    }

    fn worker_job() -> Option<OwnedHandle> {
        let job = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
        if job.is_null() {
            return None;
        }
        let job = OwnedHandle(job);
        let mut limits = JobLimits::default();
        limits.basic.flags = JOB_KILL_ON_CLOSE | JOB_SILENT_BREAKAWAY_OK;
        if unsafe {
            SetInformationJobObject(
                job.0,
                EXTENDED_JOB_LIMIT_INFORMATION,
                (&mut limits as *mut JobLimits).cast(),
                mem::size_of::<JobLimits>() as u32,
            )
        } == 0
        {
            return None;
        }
        Some(job)
    }

    unsafe fn argument<'a>(raw: *const u16) -> Option<&'a [u16]> {
        if raw.is_null() {
            return None;
        }
        for length in 0..MAX_COMMAND_UNITS {
            if unsafe { *raw.add(length) } == 0 {
                return Some(unsafe { slice::from_raw_parts(raw, length) });
            }
        }
        None
    }

    unsafe fn run_worker(args: &[*const u16], token: &[u8]) -> Option<i32> {
        let mut name = DESKTOP_PREFIX.to_vec();
        name.extend(token.iter().copied().map(u16::from));
        if !is_private_name(&name) {
            return None;
        }
        name.push(0);
        let desktop = unsafe {
            CreateDesktopW(
                name.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                0,
                DESKTOP_CREATEWINDOW
                    | DESKTOP_CREATEMENU
                    | DESKTOP_ENUMERATE
                    | DESKTOP_READOBJECTS
                    | DESKTOP_WRITEOBJECTS
                    | DESKTOP_HOOKCONTROL,
                ptr::null_mut(),
            )
        };
        if desktop.is_null() {
            return None;
        }
        let _desktop = OwnedDesktop(desktop);
        let copies = [
            duplicate_stdio(STD_HANDLES[0])?,
            duplicate_stdio(STD_HANDLES[1])?,
            duplicate_stdio(STD_HANDLES[2])?,
        ];
        let job = worker_job()?;

        let mut own = [0_u16; MAX_COMMAND_UNITS];
        let length =
            unsafe { GetModuleFileNameW(ptr::null_mut(), own.as_mut_ptr(), own.len() as u32) }
                as usize;
        if length == 0 || length >= own.len() {
            return None;
        }
        let mut command = Vec::new();
        append_argument(&mut command, &own[..length]);
        for &arg in args.iter().skip(1) {
            command.push(u16::from(b' '));
            append_argument(&mut command, unsafe { argument(arg) }?);
            if command.len() >= MAX_COMMAND_UNITS {
                return None;
            }
        }
        command.extend(" --lifecycle-worker".encode_utf16());
        command.push(0);
        if command.len() > MAX_COMMAND_UNITS {
            return None;
        }

        let mut inherited = [copies[0].0, copies[1].0, copies[2].0];
        let mut worker_job = job.0;
        let attributes = Attributes::new()?;
        if !unsafe { attributes.add(HANDLE_LIST, ptr::addr_of_mut!(inherited)) }
            || !unsafe { attributes.add(JOB_LIST, ptr::addr_of_mut!(worker_job)) }
        {
            return None;
        }
        // These C structures hold only pointers and integer fields.
        let mut startup: StartupInfoEx = unsafe { mem::zeroed() };
        startup.startup.size = mem::size_of::<StartupInfoEx>() as u32;
        startup.startup.desktop = name.as_mut_ptr();
        startup.startup.flags = STARTF_USESTDHANDLES | STARTF_FORCEOFFFEEDBACK;
        startup.startup.input = inherited[0];
        startup.startup.output = inherited[1];
        startup.startup.error = inherited[2];
        startup.attributes = attributes.list;
        let mut child: ProcessInfo = unsafe { mem::zeroed() };
        // The job assignment is atomic with creation, and the sole inheritable
        // handle list contains fresh copies of stdin, stdout and stderr.
        let started = unsafe {
            CreateProcessW(
                own.as_ptr(),
                command.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                ptr::null_mut(),
                ptr::null(),
                ptr::addr_of_mut!(startup).cast(),
                &mut child,
            )
        };
        drop(attributes);
        if started == 0 {
            return None;
        }
        let process = OwnedHandle(child.process);
        drop(OwnedHandle(child.thread));
        drop(copies);
        if unsafe { WaitForSingleObject(process.0, INFINITE) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 2;
        (unsafe { GetExitCodeProcess(process.0, &mut code) } != 0).then_some(code as i32)
    }

    /// # Safety
    /// All `argc` pointers form the live Windows CRT wide argv and stay valid
    /// throughout the call. `token` holds 32 bytes and `exit_code` is writable.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_run_lifecycle_worker(
        argc: i32,
        argv: *const *const u16,
        token: *const u8,
        token_length: usize,
        exit_code: *mut i32,
    ) -> bool {
        if argv.is_null()
            || token.is_null()
            || exit_code.is_null()
            || token_length != TOKEN_UNITS
            || !(1..MAX_COMMAND_UNITS as i32).contains(&argc)
        {
            return false;
        }
        let args = unsafe { slice::from_raw_parts(argv, argc as usize) };
        let token = unsafe { slice::from_raw_parts(token, token_length) };
        if let Some(code) = unsafe { run_worker(args, token) } {
            unsafe { exit_code.write(code) };
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_desktop_name_requires_exact_ascii_shape() {
        let valid = "ADL-0123456789abcdef0123456789abcdef";
        assert!(is_private_name(&valid.encode_utf16().collect::<Vec<_>>()));
        for invalid in [
            "Default",
            "ADL-0123",
            "ADL-0123456789abcdef0123456789abcdeF",
            "adl-0123456789abcdef0123456789abcdef",
        ] {
            assert!(!is_private_name(
                &invalid.encode_utf16().collect::<Vec<_>>()
            ));
        }
    }

    #[test]
    fn quotes_windows_arguments_without_losing_utf16_or_trailing_slashes() {
        for (arg, expected) in [
            ("", "\"\""),
            ("spaces あ", "\"spaces あ\""),
            (r"C:\space folder\", "\"C:\\space folder\\\\\""),
            ("a\\\"b", "\"a\\\\\\\"b\""),
            ("--lifecycle-worker", "\"--lifecycle-worker\""),
        ] {
            let mut quoted = Vec::new();
            append_argument(&mut quoted, &arg.encode_utf16().collect::<Vec<_>>());
            assert_eq!(String::from_utf16(&quoted).unwrap(), expected);
        }
        let mut surrogate = Vec::new();
        append_argument(&mut surrogate, &[0xd800]);
        assert_eq!(surrogate, [u16::from(b'"'), 0xd800, u16::from(b'"')]);
    }

    #[test]
    fn windows_startup_and_job_structs_have_sdk_sizes() {
        let x64 = std::mem::size_of::<usize>() == 8;
        assert_eq!(
            std::mem::size_of::<StartupInfo>(),
            if x64 { 104 } else { 68 }
        );
        assert_eq!(
            std::mem::size_of::<StartupInfoEx>(),
            if x64 { 112 } else { 72 }
        );
        assert_eq!(
            std::mem::size_of::<ProcessInfo>(),
            if x64 { 24 } else { 16 }
        );
        assert_eq!(
            std::mem::size_of::<BasicJobLimits>(),
            if x64 { 64 } else { 48 }
        );
        assert_eq!(
            std::mem::size_of::<JobLimits>(),
            if x64 { 144 } else { 112 }
        );
    }
}
