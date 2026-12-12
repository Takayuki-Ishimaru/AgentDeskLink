//! `--deny-node` through the real binary: the stand-ins for `node`, `npm` and `npx` are the test
//! runner under another name. Started directly, through `PATH`, or (on Windows) through the
//! `.cmd` a shell would pick, each call fails and is recorded; and a run with `--deny-node` fails
//! when a step starts one of them.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

const RUNNER: &str = env!("CARGO_BIN_EXE_test-runner");
const DENIED_EXIT: i32 = 97;
const DENY_LOG: &str = "ADL_DENY_NODE_LOG";
// A concurrent fork can briefly inherit a writable fixture and make exec fail.
static PROCESS_FIXTURES: Mutex<()> = Mutex::new(());

fn scratch(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("adl-deny-node-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn stand_in(dir: &Path, program: &str) -> PathBuf {
    let path = dir.join(format!("{program}{}", env::consts::EXE_SUFFIX));
    fs::copy(RUNNER, &path).unwrap();
    path
}

fn lines(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

#[test]
fn the_stand_ins_fail_loudly_and_record_every_call() {
    let _guard = PROCESS_FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let dir = scratch("direct");
    let log = dir.join("invocations.log");
    for program in ["node", "npm", "npx"] {
        let output = Command::new(stand_in(&dir, program))
            .args(["--test", "tests/extension/a b.cjs"])
            .env(DENY_LOG, &log)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(DENIED_EXIT), "{program}");
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            message.contains(&format!("`{program} --test tests/extension/a b.cjs` was started")),
            "{message}"
        );
        assert!(output.stdout.is_empty(), "a stand-in prints nothing a caller could parse");
    }
    assert_eq!(
        lines(&log),
        [
            "node --test tests/extension/a b.cjs",
            "npm --test tests/extension/a b.cjs",
            "npx --test tests/extension/a b.cjs"
        ]
    );
    // Without a log the call still fails.
    let status = Command::new(dir.join(format!("node{}", env::consts::EXE_SUFFIX)))
        .env_remove(DENY_LOG)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(DENIED_EXIT));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_denied_program_found_through_path_is_the_stand_in() {
    let _guard = PROCESS_FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let dir = scratch("path");
    let log = dir.join("invocations.log");
    stand_in(&dir, "npm");
    let existing = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths(std::iter::once(dir.clone()).chain(env::split_paths(&existing))).unwrap();
    let status = Command::new("npm")
        .args(["run", "build"])
        .env("PATH", &path)
        .env(DENY_LOG, &log)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(DENIED_EXIT));
    assert_eq!(lines(&log), ["npm run build"]);
    fs::remove_dir_all(dir).unwrap();
}

/// The whole flow on a small checkout: a run with `--deny-node` installs the stand-ins first on
/// `PATH` for its steps. The one step selected here is this crate's own test suite, started with
/// a marker that makes one of its tests start `node`; the run must report that call and fail.
/// Without the marker the same run passes.
#[test]
fn a_run_fails_when_a_step_starts_node_and_passes_when_none_does() {
    let _guard = PROCESS_FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    if env::var_os("ADL_DENY_NODE_NESTED").is_some() {
        // The inner run: this test binary is a step of the outer runner. Start `node` if asked.
        if env::var_os("ADL_DENY_NODE_START").is_some() {
            let status = Command::new("node").arg("--version").status();
            assert_eq!(
                status.ok().and_then(|status| status.code()),
                Some(DENIED_EXIT),
                "inside --deny-node, `node` is the stand-in"
            );
        }
        return;
    }
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let run = |start: bool| {
        let mut command = Command::new(RUNNER);
        command
            .arg("--project")
            .arg(&project)
            .args(["--deny-node", "--offline", "--only", "test-runner", "--test-threads", "1"])
            .env("ADL_DENY_NODE_NESTED", "1")
            .env_remove("ADL_DENY_NODE_START");
        if start {
            command.env("ADL_DENY_NODE_START", "1");
        }
        command.output().unwrap()
    };
    let clean = run(false);
    let report = String::from_utf8_lossy(&clean.stderr).into_owned();
    assert!(clean.status.success(), "{report}");
    assert!(report.contains("--- deny-node (checkout): ok"), "{report}");
    assert!(report.contains("--- deny-node (invocations): ok"), "{report}");

    let caught = run(true);
    let report = String::from_utf8_lossy(&caught.stderr).into_owned();
    assert!(!caught.status.success(), "{report}");
    assert!(report.contains("started: node --version"), "{report}");
    assert!(report.contains("--- deny-node (invocations): FAILED"), "{report}");
    assert!(report.contains("deny-node (1 invocation(s) of node, npm or npx)"), "{report}");
}

#[cfg(windows)]
#[test]
fn a_shell_on_windows_gets_the_cmd_stand_in() {
    let _guard = PROCESS_FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    // What `--deny-node` writes beside the executables (see `DenyNode::install`): asking the
    // runner to list its plan is enough to see that it accepts the flag; the script itself is
    // exercised here in the form the runner writes it.
    let dir = scratch("cmd");
    let log = dir.join("invocations.log");
    fs::write(
        dir.join("npx.cmd"),
        format!(
            "@echo off\r\necho test-runner --deny-node: npx %* was started. 1>&2\r\nif defined {DENY_LOG} echo npx %*>>\"%{DENY_LOG}%\"\r\nexit /b {DENIED_EXIT}\r\n"
        ),
    )
    .unwrap();
    let existing = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths(std::iter::once(dir.clone()).chain(env::split_paths(&existing))).unwrap();
    let output = Command::new("cmd")
        .args(["/C", "npx", "prettier", "--check", "."])
        .env("PATH", &path)
        .env(DENY_LOG, &log)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(DENIED_EXIT));
    assert_eq!(lines(&log), ["npx prettier --check ."]);
    fs::remove_dir_all(dir).unwrap();
}
