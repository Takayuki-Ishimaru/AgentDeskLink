//! Runs the packaged extension in a real VS Code (docs/NODE_FREE_DESIGN.md 5.2).
//!
//! The shim is the one piece that cannot be tested outside VS Code. This test
//! downloads a pinned VS Code build (SHA-256 checked), starts it with the
//! unpacked VSIX as the development extension and `tests/vscode/host-entry.cjs`
//! as the test entry, and judges what happened from the sidecar's trace
//! (`ADL_EXTENSION_HOST_TRACE`, docs/EXTENSION_HOST_PROTOCOL.md 10).
//!
//! | Variable | Meaning |
//! |---|---|
//! | `ADL_VSIX_SMOKE_ARCHIVE` | Required. A component VSIX for this host, or the universal VSIX |
//! | `ADL_VSCODE_DIR` | Use this unpacked VS Code instead of downloading one |
//! | `ADL_VSCODE_HOST_LEVEL` | `full` (default) or `wire`, see [`Level`] |
//! | `ADL_VSCODE_VISIBLE` | Windows: `1` shows the window. By default VS Code runs on a private desktop, where it is not visible and cannot take the focus |
//! | `ADL_VSCODE_HOST_SETTLE_MS` | Pause of the test entry between its steps (default 2000) |
//! | `ADL_VSCODE_NO_SANDBOX` | Linux: `1` passes `--no-sandbox` (containers without a setuid sandbox) |
//! | `ADL_VSCODE_HOSTED_MAC_CONTROL` | Hosted macOS: classify missing Webview execution only if a stock VS Code Webview also fails |
//!
//! Linux without a display wraps the start in `xvfb-run`.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use zip::ZipArchive;

const DOWNLOADS: &str = "https://vscode.download.prss.microsoft.com/dbazure/download/stable/2901c5ac6db8a986a5666c3af51ff804d05af0d4";
const LIMIT: Duration = Duration::from_secs(180);
const ENTRY: &str = include_str!("../../../tests/vscode/host-entry.cjs");
const COMMANDS: [&str; 3] = [
    "agentdesklink.openLogs",
    "agentdesklink.emergencyStop",
    "agentdesklink.openSettings",
];

/// VS Code 1.101.2, the oldest version the extension supports (`engines.vscode`).
struct Build {
    file: &'static str,
    sha256: &'static str,
    program: &'static str,
}

fn pinned() -> Option<Build> {
    Some(match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => Build {
            file: "VSCode-win32-x64-1.101.2.zip",
            sha256: "a9ab94db2dd7aadaca783ac5daf3e225725850e5765e430e29a9c3f5bee9317a",
            program: "Code.exe",
        },
        ("linux", "x86_64") => Build {
            file: "code-stable-x64-1750797851.tar.gz",
            sha256: "ef62ab0835017bec498e7498fe79eb347f7610fe2da7bd71d5f69d8743ded033",
            program: "VSCode-linux-x64/code",
        },
        ("macos", "aarch64") => Build {
            file: "VSCode-darwin-arm64.zip",
            sha256: "b96385fd01a05e870a64090530de0a87b1e38904d2222f8f54fcb757dd30ac00",
            program: "Visual Studio Code.app/Contents/MacOS/Electron",
        },
        _ => return None,
    })
}

/// How much of the design's expectations to assert.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    /// The shim and the wire: `initialize`, registered commands, `command.run`,
    /// `host.run`, `mcp.provide`, a clean end. For narrowing down a failure.
    Wire,
    /// Also the product behaviour of design 5.2 item 4: one MCP definition,
    /// emergency stop empties it, the panel opens. The default.
    Full,
}

fn level() -> Level {
    match env::var("ADL_VSCODE_HOST_LEVEL").as_deref() {
        Ok("full") | Err(_) => Level::Full,
        Ok("wire") => Level::Wire,
        Ok(other) => panic!("ADL_VSCODE_HOST_LEVEL must be wire or full, not {other}"),
    }
}

fn sha256(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buffer[..count]);
    }
}

fn run(command: &mut Command, what: &str) {
    let status = command
        .stdin(Stdio::null())
        .status()
        .unwrap_or_else(|error| panic!("{what}: {error}"));
    assert!(status.success(), "{what}: {status}");
}

/// The verified archive of the pinned build. A cached copy is checked again on
/// every use, so a changed file is never unpacked.
fn archive(build: &Build) -> PathBuf {
    let cache = env::temp_dir().join("adl-vscode-cache");
    fs::create_dir_all(&cache).unwrap();
    let path = cache.join(format!("{}-{}", &build.sha256[..16], build.file));
    if path.is_file() && sha256(&path).unwrap() == build.sha256 {
        return path;
    }
    let partial = cache.join(format!("{}.{}.partial", build.file, std::process::id()));
    run(
        Command::new("curl")
            // Only the exact pinned HTTPS URL, without the caller's curl configuration.
            .args(["--disable", "--fail", "--silent", "--show-error"])
            // An interrupted transfer is retried before the digest is checked.
            .args(["--retry", "2", "--retry-all-errors", "--retry-delay", "1"])
            .args(["--proto", "=https", "--connect-timeout", "20"])
            .args(["--max-time", "900", "--max-filesize", "419430400"])
            .arg("--output")
            .arg(&partial)
            .arg(format!("{DOWNLOADS}/{}", build.file)),
        "downloading VS Code",
    );
    let found = sha256(&partial).unwrap();
    if found != build.sha256 {
        let _ = fs::remove_file(&partial);
        panic!("VS Code archive digest mismatch: {found}");
    }
    let _ = fs::remove_file(&path);
    fs::rename(&partial, &path).unwrap();
    path
}

/// Unpacks the verified archive into a new directory and returns the program.
fn vscode(scratch: &Path) -> PathBuf {
    if let Some(directory) = env::var_os("ADL_VSCODE_DIR").filter(|value| !value.is_empty()) {
        let build = pinned().map_or("code", |build| build.program);
        let program = [build, "code", "Code.exe"]
            .iter()
            .map(|name| Path::new(&directory).join(name))
            .find(|path| path.is_file());
        return program.expect("ADL_VSCODE_DIR does not contain the VS Code program");
    }
    let build = pinned().expect("no pinned VS Code build for this host; set ADL_VSCODE_DIR");
    let archive = archive(&build);
    let directory = scratch.join("vscode");
    fs::create_dir(&directory).unwrap();
    match env::consts::OS {
        "linux" => run(
            Command::new("tar")
                .arg("-xzf")
                .arg(&archive)
                .arg("-C")
                .arg(&directory),
            "unpacking VS Code",
        ),
        // The application bundle needs its symbolic links and modes.
        "macos" => run(
            Command::new("ditto")
                .args(["-x", "-k"])
                .arg(&archive)
                .arg(&directory),
            "unpacking VS Code",
        ),
        _ => ZipArchive::new(File::open(&archive).unwrap())
            .unwrap()
            .extract(&directory)
            .unwrap(),
    }
    let program = directory.join(build.program);
    assert!(program.is_file(), "missing {}", program.display());
    program
}

/// Unpacks `extension/` of the VSIX the way VS Code installs it.
fn unpack_extension(vsix: &Path, destination: &Path) -> PathBuf {
    let mut zip = ZipArchive::new(File::open(vsix).unwrap()).unwrap();
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).unwrap();
        let name = entry.enclosed_name().expect("unsafe VSIX path").to_owned();
        if !name.starts_with("extension") || entry.is_dir() {
            continue;
        }
        let path = destination.join(&name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        io::copy(&mut entry, &mut File::create_new(&path).unwrap()).unwrap();
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o777)).unwrap();
        }
    }
    let extension = destination.join("extension");
    assert!(extension.join("package.json").is_file());
    assert!(extension.join("dist/extension/extension.cjs").is_file());
    extension
}

/// Runs with a private home and strips variables inherited from a working VS Code.
/// Only the Mac's standard system utilities are visible on PATH on macOS.
fn environment(
    home: &Path,
    output: &RunOutput,
    expect_panel: bool,
) -> Vec<(OsString, Option<OsString>)> {
    let mut changes: Vec<(OsString, Option<OsString>)> = env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            // The entry's pause between its steps may be set by the caller.
            name.starts_with("VSCODE_")
                || name.starts_with("ELECTRON_")
                || (name.starts_with("ADL_") && name != "ADL_VSCODE_HOST_SETTLE_MS")
        })
        .map(|name| (name, None))
        .collect();
    let path = if cfg!(target_os = "macos") { "/usr/bin:/bin:/usr/sbin:/sbin" } else { "" };
    changes.push(("PATH".into(), Some(path.into())));
    changes.push(("ADL_EXTENSION_HOST_TRACE".into(), Some(output.trace.as_os_str().into())));
    changes.push(("ADL_VSCODE_ENTRY_DONE".into(), Some(output.entry_done.as_os_str().into())));
    changes.push(("ADL_VSCODE_ENTRY_STAGE".into(), Some(output.entry_stage.as_os_str().into())));
    changes.push(("ADL_VSCODE_EXPECT_PANEL".into(), Some(if expect_panel { "1" } else { "0" }.into())));
    for name in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
    ] {
        let directory = home.join(name.to_ascii_lowercase());
        fs::create_dir_all(&directory).unwrap();
        changes.push((name.into(), Some(directory.into())));
    }
    changes
}

#[cfg(windows)]
mod private_desktop {
    //! Starts a process on a desktop of its own. Its windows are not shown on
    //! the user's desktop and cannot take the input focus. A job object ends
    //! every process of the tree with the test.
    use std::{
        collections::BTreeMap,
        ffi::{c_void, OsStr, OsString},
        io,
        os::windows::ffi::OsStrExt,
        path::Path,
        ptr,
        time::Duration,
    };

    type Handle = *mut c_void;

    #[repr(C)]
    struct StartupInfo {
        size: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        position: [u32; 2],
        extent: [u32; 2],
        characters: [u32; 2],
        fill: u32,
        flags: u32,
        show: u16,
        reserved_size: u16,
        reserved_data: *mut u8,
        standard: [Handle; 3],
    }

    #[repr(C)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        process_id: u32,
        thread_id: u32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateDesktopW(
            name: *const u16,
            device: *const u16,
            mode: *const c_void,
            flags: u32,
            access: u32,
            security: *const c_void,
        ) -> Handle;
        fn CloseDesktop(desktop: Handle) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateProcessW(
            application: *const u16,
            command_line: *mut u16,
            process_security: *const c_void,
            thread_security: *const c_void,
            inherit: i32,
            flags: u32,
            environment: *const c_void,
            directory: *const u16,
            startup: *const StartupInfo,
            information: *mut ProcessInformation,
        ) -> i32;
        fn CreateJobObjectW(security: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, data: *const c_void, size: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn QueryInformationJobObject(
            job: Handle,
            class: i32,
            data: *mut c_void,
            size: u32,
            returned: *mut u32,
        ) -> i32;
        fn ResumeThread(thread: Handle) -> u32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    /// One argument in the quoting the C runtime undoes.
    fn quote(argument: &OsStr, line: &mut Vec<u16>) {
        let units: Vec<u16> = argument.encode_wide().collect();
        let plain = !units.is_empty()
            && !units
                .iter()
                .any(|&unit| unit == b' ' as u16 || unit == b'\t' as u16 || unit == b'"' as u16);
        if plain {
            line.extend(units);
            return;
        }
        line.push(b'"' as u16);
        let mut backslashes = 0;
        for unit in units {
            if unit == b'\\' as u16 {
                backslashes += 1;
            } else {
                if unit == b'"' as u16 {
                    line.extend(std::iter::repeat_n(b'\\' as u16, backslashes + 1));
                }
                backslashes = 0;
            }
            line.push(unit);
        }
        line.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
        line.push(b'"' as u16);
    }

    struct Owned(Handle);

    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Processes of the job that are still running.
    fn active(job: &Owned) -> io::Result<u32> {
        // JOBOBJECT_BASIC_ACCOUNTING_INFORMATION (48 bytes): ActiveProcesses is
        // the 32-bit field at offset 40.
        let mut accounting = [0_u32; 12];
        let size = size_of_val(&accounting) as u32;
        let read = unsafe {
            QueryInformationJobObject(job.0, 1, accounting.as_mut_ptr().cast(), size, ptr::null_mut())
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(accounting[10])
    }

    /// Runs the program to its end and returns its exit code, or `None` when
    /// it was still running after `limit`. After the program ended, the
    /// processes it started get `grace` to end by themselves: the sidecar ends
    /// when the extension host is gone. Whatever is left then is ended with
    /// the job, and the second value says how many processes that were.
    pub fn run(
        program: &Path,
        arguments: &[OsString],
        changes: &[(OsString, Option<OsString>)],
        limit: Duration,
        grace: Duration,
    ) -> io::Result<(Option<i32>, u32)> {
        let mut variables: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
            .map(|(name, value)| (name.to_string_lossy().to_ascii_uppercase(), (name, value)))
            .collect();
        for (name, value) in changes {
            let key = name.to_string_lossy().to_ascii_uppercase();
            match value {
                Some(value) => variables.insert(key, (name.clone(), value.clone())),
                None => variables.remove(&key),
            };
        }
        let mut block = Vec::new();
        for (name, value) in variables.values() {
            block.extend(name.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.extend([0, 0]);
        let mut line = Vec::new();
        quote(program.as_os_str(), &mut line);
        for argument in arguments {
            line.push(b' ' as u16);
            quote(argument, &mut line);
        }
        line.push(0);

        let mut name = wide(OsStr::new(&format!("adl-vscode-{}", std::process::id())));
        // GENERIC_ALL: the processes started on it create windows and menus.
        let desktop =
            unsafe { CreateDesktopW(name.as_ptr(), ptr::null(), ptr::null(), 0, 0x1000_0000, ptr::null()) };
        if desktop.is_null() {
            return Err(io::Error::last_os_error());
        }
        struct Desktop(Handle);
        impl Drop for Desktop {
            fn drop(&mut self) {
                unsafe { CloseDesktop(self.0) };
            }
        }
        let _desktop = Desktop(desktop);

        let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Owned(job);
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION (144 bytes): LimitFlags is the
        // 32-bit field at offset 16; 0x2000 is JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
        let mut limits = [0_u64; 18];
        limits[2] = 0x2000;
        if unsafe { SetInformationJobObject(job.0, 9, limits.as_ptr().cast(), 144) } == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut startup: StartupInfo = unsafe { std::mem::zeroed() };
        startup.size = size_of::<StartupInfo>() as u32;
        startup.desktop = name.as_mut_ptr();
        let mut information: ProcessInformation = unsafe { std::mem::zeroed() };
        // CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT: nothing runs outside the job.
        let created = unsafe {
            CreateProcessW(
                wide(program.as_os_str()).as_ptr(),
                line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                0x0000_0004 | 0x0000_0400,
                block.as_ptr().cast(),
                ptr::null(),
                &startup,
                &mut information,
            )
        };
        if created == 0 {
            return Err(io::Error::last_os_error());
        }
        let process = Owned(information.process);
        let thread = Owned(information.thread);
        if unsafe { AssignProcessToJobObject(job.0, process.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { ResumeThread(thread.0) };
        let waited = unsafe { WaitForSingleObject(process.0, limit.as_millis() as u32) };
        if waited != 0 {
            return Ok((None, active(&job)?));
        }
        let mut code = 0;
        if unsafe { GetExitCodeProcess(process.0, &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let until = std::time::Instant::now() + grace;
        while active(&job)? > 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok((Some(code as i32), active(&job)?))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostExit {
    Exited(i32),
    CompletedBeforeAppExit,
    TimedOut,
}

struct RunOutput {
    trace: PathBuf,
    entry_done: PathBuf,
    entry_stage: PathBuf,
    packaged: bool,
    hosted_mac_control: bool,
}

impl RunOutput {
    fn entry_completed(&self) -> bool {
        fs::read(&self.entry_done).is_ok_and(|bytes| bytes == b"ok\n") || self.stock_webview_unavailable()
    }

    fn stock_webview_unavailable(&self) -> bool {
        self.packaged
            && self.hosted_mac_control
            && fs::read(&self.entry_done).is_ok_and(|bytes| bytes == b"stock-webview-unavailable\n")
    }

    fn completed_before_app_exit(&self) -> bool {
        if !self.entry_completed() {
            return false;
        }
        if !self.packaged {
            return !self.trace.exists();
        }
        clean_session(&trace_records(&self.trace))
    }
}

fn wait(mut command: Command, limit: Duration, output: &RunOutput) -> HostExit {
    let mut child = command.stdin(Stdio::null()).spawn().expect("starting VS Code");
    let until = Instant::now() + limit;
    let mut close_after = None;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return HostExit::Exited(status.code().unwrap_or(-1));
        }
        let now = Instant::now();
        // macOS can keep the isolated Electron app alive after its test window
        // closes. Require the entry receipt and, for the package, a clean sidecar end.
        if cfg!(target_os = "macos") {
            if output.completed_before_app_exit() {
                close_after.get_or_insert(now + Duration::from_secs(5));
            } else {
                close_after = None;
            }
        }
        if now >= close_after.unwrap_or(until).min(until) {
            let exit = if close_after.is_some() {
                HostExit::CompletedBeforeAppExit
            } else {
                HostExit::TimedOut
            };
            let _ = child.kill();
            let _ = child.wait();
            return exit;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Starts the isolated VS Code and waits for its test entry and shutdown.
fn start(
    program: &Path,
    arguments: &[OsString],
    changes: &[(OsString, Option<OsString>)],
    output: &RunOutput,
) -> HostExit {
    #[cfg(windows)]
    if env::var_os("ADL_VSCODE_VISIBLE").is_none_or(|value| value != "1") {
        let (code, left) =
            private_desktop::run(program, arguments, changes, LIMIT, Duration::from_secs(15))
                .expect("starting VS Code");
        // The sidecar and every helper process must be gone soon after VS Code.
        assert!(code.is_none() || left == 0, "{left} processes outlived VS Code");
        return code.map_or(HostExit::TimedOut, HostExit::Exited);
    }
    let headless = cfg!(target_os = "linux")
        && env::var_os("DISPLAY").is_none()
        && env::var_os("WAYLAND_DISPLAY").is_none();
    let mut command = if headless {
        // xvfb-run needs the caller's PATH; `env` then clears it for VS Code.
        let mut command = Command::new("xvfb-run");
        command.args(["-a", "env", "PATH="]).arg(program);
        command
    } else {
        Command::new(program)
    };
    command.args(arguments);
    for (name, value) in changes {
        match value {
            Some(_) if headless && name == "PATH" => {}
            Some(value) => {
                command.env(name, value);
            }
            None => {
                command.env_remove(name);
            }
        }
    }
    wait(command, LIMIT, output)
}

struct Session {
    exit: HostExit,
    output: RunOutput,
    profile: PathBuf,
}

impl Session {
    fn assert_completed(&self, trace: &Trace) {
        assert!(
            matches!(self.exit, HostExit::Exited(0) | HostExit::CompletedBeforeAppExit)
                && self.output.entry_completed(),
            "VS Code or its test entry did not complete ({:?}, entry stage: {}):\n{}",
            self.exit,
            fs::read_to_string(&self.output.entry_stage).as_deref().unwrap_or("not started"),
            trace.dump()
        );
    }
}

fn open(program: &Path, scratch: &Path, extension: &Path, packaged: bool, level: Level) -> Session {
    let name = if packaged { "packaged" } else { "no-runtime" };
    let root = scratch.join(name);
    let profile = root.join("profile");
    let workspace = root.join("workspace");
    let output = RunOutput {
        trace: root.join("trace.jsonl"),
        entry_done: root.join("entry-done"),
        entry_stage: root.join("entry-stage"),
        packaged,
        hosted_mac_control: cfg!(target_os = "macos")
            && packaged
            && level == Level::Full
            && env::var_os("ADL_VSCODE_HOSTED_MAC_CONTROL").is_some_and(|value| value == "1"),
    };
    for directory in [&profile.join("User"), &workspace, &root.join("extensions")] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        profile.join("User/settings.json"),
        r#"{"agentdesklink.enabled":true,"agentdesklink.checkForUpdates":false,"agentdesklink.autoUpdate":false,"agentdesklink.syncClients":false,"security.workspace.trust.enabled":false,"update.mode":"none","telemetry.telemetryLevel":"off","extensions.autoUpdate":false,"extensions.autoCheckUpdates":false}"#,
    )
    .unwrap();
    let entry = extension.join("host-entry.cjs");
    fs::write(&entry, ENTRY).unwrap();
    let flag = |name: &str, path: &Path| {
        let mut flag = OsString::from(name);
        flag.push(path);
        flag
    };
    let mut arguments: Vec<OsString> = [
        "--skip-welcome",
        "--skip-release-notes",
        "--disable-updates",
        "--disable-workspace-trust",
    ]
    .map(OsString::from)
    .to_vec();
    if !cfg!(target_os = "macos") {
        arguments.push("--disable-gpu".into());
    } else {
        // The pinned VS Code's extension tests isolate built-ins and the OS keychain.
        arguments.extend([
            "--disable-extensions".into(),
            "--disable-telemetry".into(),
            "--no-cached-data".into(),
            "--use-inmemory-secretstorage".into(),
        ]);
    }
    if cfg!(target_os = "linux") && env::var_os("ADL_VSCODE_NO_SANDBOX").is_some_and(|v| v == "1") {
        arguments.push("--no-sandbox".into());
    }
    arguments.extend([
        "--user-data-dir".into(),
        profile.clone().into_os_string(),
        "--extensions-dir".into(),
        root.join("extensions").into_os_string(),
        flag("--extensionDevelopmentPath=", extension),
        flag("--extensionTestsPath=", &entry),
        workspace.into_os_string(),
    ]);
    let mut changes = environment(&root.join("home"), &output, packaged && level == Level::Full);
    if output.hosted_mac_control {
        changes.push(("ADL_VSCODE_HOSTED_MAC_CONTROL".into(), Some("1".into())));
    }
    let exit = start(program, &arguments, &changes, &output);
    Session {
        exit,
        output,
        profile,
    }
}

fn trace_records(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

// A restarted sidecar appends to the same file and reuses request IDs.
// Never match exchanges across processes or accept a previous process's clean end.
fn clean_session(lines: &[Value]) -> bool {
    let [first, middle @ .., last] = lines else { return false };
    first["event"] == "start"
        && last["event"] == "end"
        && last["detail"] == "clean"
        && !middle.iter().any(|line| {
            matches!(line["event"].as_str(), Some("start" | "end" | "violation" | "fatal"))
        })
}

/// The trace lines, once the sidecar has written its end. The sidecar ends at
/// most 1.5 s after the extension host is gone.
fn read_trace(path: &Path) -> Vec<Value> {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let lines = trace_records(path);
        let ended = lines.iter().any(|line| line["event"] == "end");
        if ended || Instant::now() >= until {
            return lines;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

struct Trace(Vec<Value>);

impl Trace {
    fn position(&self, from: usize, what: &str, wanted: impl Fn(&Value) -> bool) -> usize {
        self.0[from..]
            .iter()
            .position(wanted)
            .map(|index| index + from)
            .unwrap_or_else(|| panic!("the trace has no {what} after line {from}:\n{}", self.dump()))
    }

    /// The request `method` received from the shim (`recv`) or sent to it
    /// (`send`) that satisfies `wanted`, and the response to it.
    fn exchange(
        &self,
        from: usize,
        direction: &str,
        method: &str,
        wanted: impl Fn(&Value) -> bool,
    ) -> (usize, &Value) {
        let request = self.position(from, &format!("{direction} request {method}"), |line| {
            line["dir"] == direction
                && line["type"] == "request"
                && line["method"] == method
                && wanted(&line["params"])
        });
        let id = &self.0[request]["id"];
        let answered = if direction == "recv" { "send" } else { "recv" };
        let response = self.position(request, &format!("response to {method}"), |line| {
            line["dir"] == answered && line["type"] == "response" && &line["id"] == id
        });
        (request, &self.0[response])
    }

    fn dump(&self) -> String {
        self.0
            .iter()
            .map(|line| format!("  {line}\n"))
            .collect()
    }
}

fn assert_wire(trace: &Trace, level: Level, stock_webview_unavailable: bool) {
    assert!(clean_session(&trace.0), "expected one clean sidecar session:\n{}", trace.dump());

    // `initialize` is the first message and succeeds with protocol 1.
    assert_eq!(trace.0[1]["method"], "initialize", "{}", trace.dump());
    let (_, initialized) = trace.exchange(0, "recv", "initialize", |params| {
        params["protocol"] == 1
            && params["restart"] == false
            && params["snapshot"]["seq"].is_u64()
            && params["snapshot"]["trusted"] == true
            && params["snapshot"]["folders"].as_array().is_some_and(|folders| folders.len() == 1)
            && params["snapshot"]["config"]["enabled"]["value"] == true
            && params["platform"].is_string()
            && params["extensions"].is_array()
    });
    assert_eq!(initialized["result"]["protocol"], 1, "{}", trace.dump());
    assert!(initialized.get("error").is_none());

    // VS Code asks the provider again once the sidecar is ready.
    let (_, provided) = trace.exchange(0, "recv", "mcp.provide", |params| params["seq"].is_u64());
    assert!(provided["result"]["definitions"].is_array(), "{}", trace.dump());

    // The three commands of the test entry arrive in order and are answered.
    let mut from = 0;
    let mut commands = Vec::new();
    for id in COMMANDS {
        let (request, response) =
            trace.exchange(from, "recv", "command.run", |params| params["id"] == id);
        commands.push((request, response));
        from = request;
    }
    // The sidecar's requests reach VS Code through the shim and are answered.
    for (command, action) in [(0, "showLog"), (2, "focusPanel")] {
        let (_, done) = trace.exchange(commands[command].0, "send", "host.run", |params| {
            params["action"] == action
        });
        assert!(done.get("error").is_none(), "{action}: {}", trace.dump());
        assert!(commands[command].1.get("error").is_none(), "{}", trace.dump());
    }

    if level == Level::Wire {
        return;
    }
    // Design 5.2 item 4.
    let stop = commands[1].0;
    let before = trace.0[..stop].iter().rev().find(|line| {
        line["dir"] == "send" && line["type"] == "response" && line["method"] == "mcp.provide"
    });
    let definitions = |line: &Value| line["result"]["definitions"].as_array().map(Vec::len);
    assert_eq!(before.and_then(definitions), Some(1), "one definition before the stop");
    assert!(commands[1].1.get("error").is_none(), "emergency stop: {}", trace.dump());
    let after = trace.position(stop, "mcp.provide answer after the stop", |line| {
        line["dir"] == "send" && line["type"] == "response" && line["method"] == "mcp.provide"
    });
    assert_eq!(definitions(&trace.0[after]), Some(0), "no definition after the stop");
    let (opened, panel) = trace.exchange(commands[2].0, "recv", "panel.open", |_| true);
    assert!(panel["result"].is_object(), "{}", trace.dump());
    let render_from = if stock_webview_unavailable {
        opened
    } else {
        trace.position(opened, "settings Webview ready message", |line| {
            line["dir"] == "recv"
                && line["method"] == "panel.message"
                && line["params"]["message"]["type"] == "ready"
        })
    };
    trace.position(render_from, "settings render", |line| {
        line["dir"] == "send" && line["method"] == "panel.post"
    });
}

#[test]
#[ignore = "requires ADL_VSIX_SMOKE_ARCHIVE pointing at a trusted host component or universal VSIX; downloads and starts VS Code"]
fn packaged_extension_runs_in_vscode() {
    let vsix = PathBuf::from(
        env::var_os("ADL_VSIX_SMOKE_ARCHIVE").expect("set ADL_VSIX_SMOKE_ARCHIVE to a VSIX"),
    );
    let level = level();
    let mut temporary = tempfile::Builder::new();
    temporary.prefix("adl-vscode-");
    // Keep the macOS profile's Unix socket path short. The /private path also
    // avoids /tmp and /var symlinks, which the operation control writer rejects.
    let scratch = if cfg!(target_os = "macos") {
        temporary.tempdir_in("/private/tmp")
    } else {
        temporary.tempdir()
    }
    .expect("creating the VS Code test directory");
    let root = scratch.path();
    let program = vscode(root);
    let extension = unpack_extension(&vsix, &root.join("package"));

    // The packaged extension: the shim starts the sidecar and relays for it.
    let session = open(&program, root, &extension, true, level);
    let trace = Trace(read_trace(&session.output.trace));
    session.assert_completed(&trace);
    assert!(!trace.0.is_empty(), "the sidecar wrote no trace: it did not start");
    // Shown with `--nocapture`: what the shim and the sidecar exchanged.
    println!("sidecar trace ({} lines):
{}", trace.0.len(), trace.dump());
    let stock_webview_unavailable = session.output.stock_webview_unavailable();
    assert_wire(&trace, level, stock_webview_unavailable);
    if session.output.hosted_mac_control {
        let result = if stock_webview_unavailable {
            "The stock VS Code Webview could not run its script on the hosted Mac. The settings markup and render exchange passed."
        } else {
            "The AgentDeskLink settings Webview completed ready and render on the hosted Mac."
        };
        let _ = writeln!(io::stderr().lock(), "{result}");
    }
    if level == Level::Full {
        let control = session
            .profile
            .join("User/globalStorage/agentdesklink.agentdesklink/operations.json");
        let control: Value = serde_json::from_slice(&fs::read(&control).unwrap()).unwrap();
        assert_eq!(control["stopped"], true, "{control}");
    }

    // Without a native runtime the extension still activates and registers its
    // commands (the entry checks both), and no sidecar runs.
    fs::remove_dir_all(extension.join("runtime")).unwrap();
    let session = open(&program, root, &extension, false, level);
    session.assert_completed(&Trace(trace_records(&session.output.trace)));
    thread::sleep(Duration::from_secs(2));
    assert!(!session.output.trace.exists(), "a sidecar ran without a runtime");
}

#[test]
fn recovery_of_a_lingering_app_needs_completion_and_expected_sidecar_state() {
    let scratch = tempfile::tempdir().unwrap();
    let mut output = RunOutput {
        trace: scratch.path().join("trace.jsonl"),
        entry_done: scratch.path().join("entry-done"),
        entry_stage: scratch.path().join("entry-stage"),
        packaged: true,
        hosted_mac_control: false,
    };
    assert!(!output.completed_before_app_exit());
    let start = "{\"event\":\"start\"}\n";
    let clean = format!("{start}{{\"event\":\"end\",\"detail\":\"clean\"}}\n");
    fs::write(&output.trace, &clean).unwrap();
    fs::write(&output.entry_done, b"incomplete\n").unwrap();
    assert!(!output.completed_before_app_exit());
    fs::write(&output.entry_done, b"stock-webview-unavailable\n").unwrap();
    assert!(!output.completed_before_app_exit());
    output.hosted_mac_control = true;
    assert!(output.completed_before_app_exit());
    fs::write(&output.entry_done, b"ok\n").unwrap();
    assert!(output.completed_before_app_exit());
    fs::write(&output.trace, format!("{clean}{start}")).unwrap();
    assert!(!output.completed_before_app_exit());
    fs::write(&output.trace, format!("{clean}{clean}")).unwrap();
    assert!(!output.completed_before_app_exit());
    fs::write(&output.trace, format!("{start}{{\"event\":\"end\",\"detail\":\"broken\"}}\n")).unwrap();
    assert!(!output.completed_before_app_exit());
    output.packaged = false;
    assert!(!output.completed_before_app_exit());
    fs::remove_file(&output.trace).unwrap();
    assert!(output.completed_before_app_exit());
}
