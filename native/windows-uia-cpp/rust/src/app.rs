//! Process entry of the helper: launch-argument parsing, trusted configuration
//! and the JSONL request pump. Launch facts come only from our own argv.

use crate::input_host::{emergency_release_owned, InputLease};
use crate::json::{object, Json};
use crate::lifecycle_desktop::{adl_uia_on_lifecycle_desktop, adl_uia_run_lifecycle_worker};
use crate::protocol::{
    handle_request, load_controls, new_opaque_handle, Broker, ControlsTable, MAX_LINE_BYTES, MAX_RESPONSE_BYTES,
};
use crate::request_contract::{request_op, RequestOp};
use crate::transport::{adl_uia_serve_requests, adl_uia_write_response};
use crate::uia_backend::{make_per_monitor_aware_v2, ComApartment, LaunchConfig, WindowsBackend};
use std::ffi::{c_void, OsString};
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn fail(code: &str, message: &str) -> String {
    object([
        ("ok", false.into()),
        ("request_id", "".into()),
        ("error", object([("code", code.into()), ("message", message.into())])),
    ])
    .dump()
}

fn print_line(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || (bytes.len() >= 2 && bytes[0] == b'\\' && bytes[1] == b'\\')
}

fn read_whole_file(path: &str, cap: usize) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).map_err(|_| "cannot open controls file".to_owned())?;
    let mut body = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = file.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            return Ok(body);
        }
        if body.len() + read > cap {
            return Err("controls file larger than 64 KiB".to_owned());
        }
        body.extend_from_slice(&chunk[..read]);
    }
}

/// Reader-thread classifier: a request is a cancellation exactly when it is a
/// two-member object with a string `request_id` and `op` cancel_input.
unsafe extern "C" fn classify(
    data: *const u8,
    length: usize,
    request_id: *mut u8,
    capacity: usize,
    request_id_length: *mut usize,
) -> bool {
    unsafe { *request_id_length = 0 };
    let bytes = unsafe { std::slice::from_raw_parts(data, length) };
    let Ok(doc) = Json::parse_bytes(bytes) else {
        return false;
    };
    let Some(id) = doc.get("request_id").and_then(Json::as_str) else {
        return false;
    };
    if id.is_empty() || id.len() > capacity {
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(id.as_ptr(), request_id, id.len());
        *request_id_length = id.len();
    }
    if doc.len() != 2 {
        return false;
    }
    doc.get("op")
        .and_then(Json::as_str)
        .is_some_and(|op| request_op(op.as_bytes()) == RequestOp::CancelInput)
}

struct Dispatch<'a> {
    broker: Broker,
    backend: &'a WindowsBackend,
    controls: &'a ControlsTable,
}

unsafe extern "C" fn dispatch(context: *mut c_void, input: *const u8, length: usize, too_long: bool) -> bool {
    if length == 0 {
        return false;
    }
    let context = unsafe { &mut *context.cast::<Dispatch>() };
    let mut shutdown = false;
    let mut output = if too_long {
        fail("E_INPUT_TOO_LARGE", "request line exceeds 64 KiB")
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(input, length) };
        // Invalid UTF-8 is invalid JSON; "{" produces that exact response.
        let line = std::str::from_utf8(bytes).unwrap_or("{");
        match catch_unwind(AssertUnwindSafe(|| {
            handle_request(line, &mut context.broker, context.backend, context.controls, &mut shutdown)
        })) {
            Ok(output) => output,
            Err(_) => {
                shutdown = true;
                fail("E_INTERNAL", "request failed safely")
            }
        }
    };
    if output.len() > MAX_RESPONSE_BYTES {
        output = fail("E_OUTPUT_TOO_LARGE", "response exceeds bounded transport");
    }
    let written = unsafe { adl_uia_write_response(output.as_ptr(), output.len()) };
    shutdown || !written
}

unsafe extern "C" fn set_cancelled(context: *mut c_void, cancelled: bool) {
    unsafe { &*context.cast::<AtomicBool>() }.store(cancelled, Ordering::SeqCst);
}

fn run(args: &[String]) -> i32 {
    if args.len() == 2 && args[1] == "--release-input" {
        let mut lease = InputLease::new();
        let released = lease.acquire(true) && emergency_release_owned(&mut lease);
        print_line(&object([("released_input", released.into())]).dump());
        return if released { 0 } else { 2 };
    }
    let input_cancelled = Arc::new(AtomicBool::new(false));
    if !make_per_monitor_aware_v2() {
        print_line(&fail(
            "E_CONFIG",
            "SetProcessDpiAwarenessContext per-monitor v2 is unavailable",
        ));
        return 2;
    }
    let mut config = LaunchConfig {
        app_id: String::new(),
        input_cancelled: Arc::clone(&input_cancelled),
        interactive_config: Json::object(),
        visual_enabled: false,
        lifecycle_enabled: false,
        allow_all: false,
        all_apps: false,
        restrict_targets: false,
        operation_mode: String::new(),
        app_path: String::new(),
    };
    let mut controls_file = String::new();
    let mut interactive = String::new();
    let mut index = 1;
    while index < args.len() {
        let option = args[index].as_str();
        let mut value = |target: &mut String| -> bool {
            if index + 1 >= args.len() {
                return false;
            }
            index += 1;
            *target = args[index].clone();
            true
        };
        match option {
            "--app-id" => {
                if !value(&mut config.app_id) {
                    return 2;
                }
            }
            "--app-path" => {
                if !value(&mut config.app_path) {
                    return 2;
                }
            }
            "--visual-enabled" => config.visual_enabled = true,
            "--lifecycle-enabled" => config.lifecycle_enabled = true,
            "--allow-all" => config.allow_all = true,
            "--all-apps" => config.all_apps = true,
            "--restrict-targets" => config.restrict_targets = true,
            "--lifecycle-worker" => {} // Verified against the actual non-input desktop before COM.
            "--interactive-config" => {
                if !value(&mut interactive) {
                    return 2;
                }
            }
            "--controls-file" => {
                if !value(&mut controls_file) {
                    return 2;
                }
            }
            "--operation-mode" => {
                if !value(&mut config.operation_mode) {
                    return 2;
                }
                if config.operation_mode != "standard" && config.operation_mode != "ask" {
                    print_line(&fail("E_CONFIG", "--operation-mode must be standard or ask"));
                    return 2;
                }
            }
            _ => {
                print_line(&fail("E_CONFIG", "unknown argument"));
                return 2;
            }
        }
        index += 1;
    }
    if config.app_id.is_empty() || config.app_id.len() > 128 {
        print_line(&fail("E_CONFIG", "--app-id is required"));
        return 2;
    }
    if !absolute(&config.app_path) || (!controls_file.is_empty() && !absolute(&controls_file)) {
        print_line(&fail("E_CONFIG", "--app-path and --controls-file must be absolute paths"));
        return 2;
    }
    // A tier is one policy; it never silently overrides or is overridden by an allowlist or --allow-all.
    if !config.operation_mode.is_empty() && (config.allow_all || !controls_file.is_empty()) {
        print_line(&fail(
            "E_CONFIG",
            "--operation-mode cannot be combined with --allow-all or --controls-file",
        ));
        return 2;
    }
    let body = if controls_file.is_empty() {
        Ok(b"{}".to_vec())
    } else {
        read_whole_file(&controls_file, MAX_LINE_BYTES)
    };
    let body = match body {
        Ok(body) if !body.is_empty() => body,
        Ok(_) => {
            print_line(&fail("E_CONFIG", ""));
            return 2;
        }
        Err(message) => {
            print_line(&fail("E_CONFIG", &message));
            return 2;
        }
    };
    let Ok(doc) = Json::parse_bytes(&body) else {
        print_line(&fail("E_CONFIG", "controls file is not valid JSON"));
        return 2;
    };
    let mut controls = ControlsTable::default();
    if let Err(message) = load_controls(&doc, &mut controls) {
        print_line(&fail("E_CONFIG", &message));
        return 2;
    }
    controls.allow_all = config.allow_all;
    controls.operation_mode = config.operation_mode.clone();

    if !interactive.is_empty() {
        if interactive.len() > 8192 {
            print_line(&fail("E_CONFIG", "interactive configuration exceeds bounded inline JSON"));
            return 2;
        }
        let Ok(parsed) = Json::parse(&interactive) else {
            print_line(&fail("E_CONFIG", "invalid interactive configuration"));
            return 2;
        };
        config.interactive_config = parsed;
    }
    if config.lifecycle_enabled
        && config.interactive_config.get("enabled").and_then(Json::as_bool) == Some(true)
    {
        print_line(&fail("E_CONFIG", "lifecycle isolation cannot share physical input"));
        return 2;
    }

    let Some(apartment) = ComApartment::enter() else {
        print_line(&fail("E_UIA_INIT", "CoInitializeEx failed"));
        return 2;
    };
    let Some(backend) = WindowsBackend::create(&config) else {
        print_line(&fail(
            "E_CONFIG",
            "configured executable path could not be canonicalized",
        ));
        drop(apartment);
        return 2;
    };
    let mut context = Dispatch {
        broker: Broker::default(),
        backend: &backend,
        controls: &controls,
    };
    let served = unsafe {
        adl_uia_serve_requests(
            classify,
            dispatch,
            (&mut context as *mut Dispatch).cast(),
            set_cancelled,
            Arc::as_ptr(&input_cancelled).cast_mut().cast(),
        )
    };
    if !served {
        print_line(&fail("E_BACKEND_UNAVAILABLE", "request reader unavailable"));
    }
    context.broker.close_all(&backend); // EOF or shutdown releases every session, then the registry
    drop(context);
    drop(backend);
    drop(apartment);
    if served {
        0
    } else {
        2
    }
}

/// Entry point of the helper process; returns its exit code.
pub fn run_helper() -> i32 {
    let wide: Vec<Vec<u16>> = std::env::args_os()
        .map(|arg: OsString| arg.encode_wide().chain(std::iter::once(0)).collect())
        .collect();
    // Pre-scan on the raw arguments: a configured ID/path/JSON value is data even
    // when it resembles a flag.
    let (mut lifecycle, mut worker) = (0, 0);
    let mut index = 1;
    while index < wide.len() {
        let option = String::from_utf16_lossy(&wide[index][..wide[index].len() - 1]);
        match option.as_str() {
            "--app-id" | "--app-path" | "--controls-file" | "--interactive-config" | "--operation-mode" => {
                index += 2;
                continue;
            }
            "--lifecycle-enabled" => lifecycle += 1,
            "--lifecycle-worker" => worker += 1,
            _ => {}
        }
        index += 1;
    }
    if lifecycle > 1 || worker > 1 || (worker > 0 && (lifecycle == 0 || !adl_uia_on_lifecycle_desktop())) {
        print_line(&fail("E_CONFIG", "invalid isolated lifecycle worker"));
        return 2;
    }
    if lifecycle > 0 && worker == 0 {
        let pointers: Vec<*const u16> = wide.iter().map(|arg| arg.as_ptr()).collect();
        let token = new_opaque_handle();
        let mut code = 2;
        let started = unsafe {
            adl_uia_run_lifecycle_worker(
                pointers.len() as i32,
                pointers.as_ptr(),
                token.as_ptr(),
                token.len(),
                &mut code,
            )
        };
        if !started {
            print_line(&fail("E_BACKEND_UNAVAILABLE", "private desktop worker unavailable"));
            return 2;
        }
        return code;
    }
    // Convert once, without the current console codepage, before applying the
    // UTF-8 JSON protocol/config contract.
    let mut args = Vec::with_capacity(wide.len());
    for arg in &wide {
        let Ok(text) = String::from_utf16(&arg[..arg.len() - 1]) else {
            return 2;
        };
        if text.len() + 1 > 32768 {
            return 2;
        }
        args.push(text);
    }
    run(&args)
}
