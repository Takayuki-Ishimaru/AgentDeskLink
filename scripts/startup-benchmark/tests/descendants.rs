#![cfg(target_os = "linux")]

use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn shell_path(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

#[test]
fn a_timed_out_runtime_does_not_leave_a_separate_process_group() {
    let directory = tempfile::tempdir().unwrap();
    let server = directory.path().join("server.sh");
    let detached = directory.path().join("detached.sh");
    let pid_file = directory.path().join("detached.pid");
    fs::write(
        &detached,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > {}\nexec /bin/sleep 60\n",
            shell_path(&pid_file),
        ),
    )
    .unwrap();
    fs::write(&server, format!(
        "#!/bin/sh\n/usr/bin/setsid /bin/sh {} &\nIFS= read -r request\nprintf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{{}}}}'\nwait\n",
        shell_path(&detached),
    )).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_adl-startup-benchmark"))
        .arg("--server")
        .arg(&server)
        .args(["--chromium", "/bin/sh", "--attempts", "3"])
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total_attempts"], 1, "{report}");
    assert_eq!(
        report["attempts"][0]["cleanup_completed"], false,
        "{report}"
    );
    assert_eq!(
        report["attempts"][0]["descendants_terminated"], true,
        "{report}"
    );
    let pid = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    assert!(
        !Path::new("/proc").join(pid.to_string()).exists(),
        "detached child survived cleanup"
    );
}
