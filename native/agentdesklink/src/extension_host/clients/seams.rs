//! P6. Test seams of the clients module. Compiled into debug builds only, so
//! a release build contains none of them and reads none of these variables.
//!
//! | Variable | Effect |
//! |---|---|
//! | `ADL_CLIENTS_HERMETIC` | `detect`: ignore `/Applications` and `%LOCALAPPDATA%\Programs` |
//! | `ADL_CLIENTS_TEST_LAUNCH` | `launch::test_launch`: replaces the MCP definition |
//! | `ADL_CLIENTS_TEST_INSTALL_GATE` | [`gate`] before the runtime is installed |
//! | `ADL_CLIENTS_TEST_PUBLISH_GATE` | [`gate`] after the runtime was installed, before the enabled descriptor is written |
//! | `ADL_CLIENTS_TEST_CONFIG_GATE` | [`gate`] before a client config is written |
//! | `ADL_CLIENTS_TEST_CONFIG_GATE_FILE` | with the config gate: only the config with this file name waits |
//! | `ADL_CLIENTS_TEST_FAKE_RUNTIME` | `descriptor::install_runtime`: `1` writes a placeholder instead of copying the executable |
//! | `ADL_CLIENTS_TEST_PID_FILE` | [`announce`]: the sidecar writes its process id there |
//!
//! A gate lets a test act between two steps of the sidecar: while the file
//! named by the variable exists, the step waits; the sidecar creates
//! `<file>.reached` when it arrives, so the test knows when to act, and the
//! test removes the gate file to let it go on (at most 30 s).

use std::{
    env, fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

pub fn gate(variable: &str) {
    let Some(file) = env::var_os(variable).map(PathBuf::from) else {
        return;
    };
    if !file.exists() {
        return;
    }
    let mut reached = file.clone().into_os_string();
    reached.push(".reached");
    let _ = fs::write(PathBuf::from(reached), b"");
    let deadline = Instant::now() + Duration::from_secs(30);
    while file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn announce() {
    if let Some(file) = env::var_os("ADL_CLIENTS_TEST_PID_FILE") {
        let _ = fs::write(file, std::process::id().to_string());
    }
}
