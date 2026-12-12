use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

pub(crate) struct Child {
    process: OwnedHandle,
    job: Option<OwnedHandle>,
}

pub(crate) fn pipe() -> io::Result<(File, File)> {
    let mut reader = null_mut();
    let mut writer = null_mut();
    // SAFETY: Windows writes both independently owned I/O handles on success.
    // These pipes match Chromium's synchronous ReadFile/WriteFile contract.
    unsafe {
        if CreatePipe(&mut reader, &mut writer, null(), 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((File::from_raw_handle(reader), File::from_raw_handle(writer)))
    }
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: This pointer was initialized by Windows and its backing storage is still live.
        unsafe { DeleteProcThreadAttributeList(self.0) };
    }
}

pub(crate) fn spawn(
    executable: &Path,
    mut arguments: Vec<OsString>,
    input: File,
    output: File,
) -> io::Result<Child> {
    let null_file = OpenOptions::new().read(true).write(true).open("NUL")?;
    let input_handle = input.as_raw_handle();
    let output_handle = output.as_raw_handle();
    let null_handle = null_file.as_raw_handle();
    let mut inherited: [HANDLE; 3] = [input_handle, output_handle, null_handle];
    arguments.push(
        format!(
            "--remote-debugging-io-pipes={},{}",
            input_handle as usize, output_handle as usize
        )
        .into(),
    );
    let application = wide(executable.as_os_str())?;
    let mut command = Vec::new();
    append_arg(&mut command, executable.as_os_str())?;
    for argument in arguments {
        append_arg(&mut command, &argument)?;
    }
    command.push(0);
    let mut environment = environment_block();

    // SAFETY: Only the listed child-side handles and NUL are inheritable here. All
    // buffers outlive CreateProcessW, and the returned raw handles are adopted once.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(job);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        for &handle in &inherited {
            if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let attributes = storage.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = Attributes(attributes);
        if UpdateProcThreadAttribute(
            attributes.0,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherited.as_mut_ptr().cast(),
            size_of::<[HANDLE; 3]>(),
            null_mut(),
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut startup: STARTUPINFOEXW = zeroed();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = null_handle;
        startup.StartupInfo.hStdOutput = null_handle;
        startup.StartupInfo.hStdError = null_handle;
        startup.lpAttributeList = attributes.0;
        let mut child: PROCESS_INFORMATION = zeroed();
        if CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT,
            environment.as_mut_ptr().cast(),
            null(),
            &startup.StartupInfo,
            &mut child,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let thread = OwnedHandle::from_raw_handle(child.hThread);
        let process = OwnedHandle::from_raw_handle(child.hProcess);
        if AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) == 0
            || ResumeThread(thread.as_raw_handle()) == u32::MAX
        {
            let error = io::Error::last_os_error();
            TerminateProcess(process.as_raw_handle(), 1);
            WaitForSingleObject(process.as_raw_handle(), 1000);
            return Err(error);
        }
        Ok(Child {
            process,
            job: Some(job),
        })
    }
}

fn environment_block() -> Vec<u16> {
    let mut entries: Vec<_> = super::chromium_environment().collect();
    entries.sort_by_cached_key(|(name, _)| name.to_string_lossy().to_ascii_uppercase());
    let mut block = Vec::new();
    for (name, value) in entries {
        block.extend(name.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

impl Child {
    pub(crate) fn shutdown(&mut self, grace: Duration) {
        let Some(job) = self.job.take() else {
            return;
        };
        let handle = self.process.as_raw_handle();
        // SAFETY: Both owned handles name this browser and its process tree only.
        unsafe {
            WaitForSingleObject(handle, grace.as_millis() as u32);
            TerminateJobObject(job.as_raw_handle(), 1);
            let until = Instant::now() + Duration::from_secs(1);
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = zeroed();
            while QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            ) != 0
                && info.ActiveProcesses > 0
                && Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // The last job handle also terminates descendants after a graceful leader exit.
        drop(job);
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.shutdown(Duration::ZERO);
    }
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = value.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in launch argument",
        ));
    }
    units.push(0);
    Ok(units)
}

fn append_arg(command: &mut Vec<u16>, value: &OsStr) -> io::Result<()> {
    if !command.is_empty() {
        command.push(b' ' as u16);
    }
    command.push(b'"' as u16);
    let mut slashes = 0;
    for unit in value.encode_wide() {
        match unit {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in launch argument",
                ));
            }
            92 => slashes += 1,
            34 => {
                command.extend(std::iter::repeat_n(92, slashes * 2 + 1));
                command.push(unit);
                slashes = 0;
            }
            _ => {
                command.extend(std::iter::repeat_n(92, slashes));
                command.push(unit);
                slashes = 0;
            }
        }
    }
    command.extend(std::iter::repeat_n(92, slashes * 2));
    command.push(b'"' as u16);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::OpenProcess;

    #[test]
    fn forced_shutdown_terminates_the_inherited_job_tree() {
        let folder = tempfile::tempdir().unwrap();
        let pid_file = folder.path().join("pid.txt");
        let quoted_path = pid_file.to_string_lossy().replace('\'', "''");
        let script = format!(
            concat!(
                "$child = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') ",
                "-ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 60' ",
                "-WindowStyle Hidden -PassThru; ",
                "Set-Content -Encoding ASCII -LiteralPath '{}' -Value $child.Id; ",
                "Start-Sleep -Seconds 60; #"
            ),
            quoted_path
        );
        let shell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let (input, _sender) = pipe().unwrap();
        let (_receiver, output) = pipe().unwrap();
        let mut child = spawn(
            &shell,
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ],
            input,
            output,
        )
        .unwrap();
        // Cold PowerShell startup is separate from the one-second shutdown check.
        let until = Instant::now() + Duration::from_secs(25);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|data| data.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert_eq!(
                unsafe { WaitForSingleObject(child.process.as_raw_handle(), 0) },
                WAIT_TIMEOUT,
                "fixture leader exited before starting the descendant"
            );
            assert!(Instant::now() < until, "fixture child did not start");
            std::thread::sleep(Duration::from_millis(20));
        };
        // SAFETY: This PID was written by the test-owned fixture. Synchronization
        // access allows us to observe its termination without any external effects.
        let descendant = unsafe {
            let handle = OpenProcess(0x0010_0000, 0, pid);
            assert!(!handle.is_null());
            OwnedHandle::from_raw_handle(handle)
        };
        child.shutdown(Duration::ZERO);
        assert_eq!(
            unsafe { WaitForSingleObject(descendant.as_raw_handle(), 1000) },
            WAIT_OBJECT_0
        );
    }
}
