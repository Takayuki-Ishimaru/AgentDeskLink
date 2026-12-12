use super::{strip_engine_environment, verify_helper};
use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{TryRecvError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const STDOUT_LIMIT: usize = 4096;

#[derive(Deserialize)]
struct ReleaseReceipt {
    released_input: bool,
}

pub(super) fn release_input(helper: &Path, expected_sha256: &str) -> bool {
    if !helper.is_absolute() {
        return false;
    }
    let Ok(helper) = helper.canonicalize() else {
        return false;
    };
    #[cfg(windows)]
    if !helper
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return false;
    }
    let Ok(_verified) = verify_helper(&helper, expected_sha256) else {
        return false;
    };

    let mut command = Command::new(helper);
    strip_engine_environment(&mut command, std::env::vars_os().map(|(key, _)| key));
    run_release(command.arg("--release-input"), RELEASE_TIMEOUT)
}

fn run_release(command: &mut Command, timeout: Duration) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let deadline = Instant::now() + timeout;
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(stdout) = child.stdout.take() {
        let (received, receipt) = sync_channel(1);
        let reader = thread::Builder::new()
            .name("native-desktop-release-stdout".into())
            .spawn(move || {
                let _ = received.send(read_receipt(stdout));
            });
        if reader.is_ok() {
            let mut acknowledged = false;
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                if !acknowledged {
                    match receipt.try_recv() {
                        Ok(true) => acknowledged = true,
                        Err(TryRecvError::Empty) => {}
                        Ok(false) | Err(TryRecvError::Disconnected) => break,
                    }
                }
                match child.try_wait() {
                    Ok(Some(status)) if !status.success() => return false,
                    Ok(Some(_)) if acknowledged => return Instant::now() < deadline,
                    Ok(_) => thread::sleep(remaining.min(POLL_INTERVAL)),
                    Err(_) => break,
                }
            }
        }
    }

    stop_child(child);
    false
}

fn read_receipt(stdout: impl Read) -> bool {
    let mut bytes = Vec::new();
    stdout
        .take((STDOUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes.len() <= STDOUT_LIMIT
        && bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{')
        && serde_json::from_slice::<ReleaseReceipt>(&bytes)
            .is_ok_and(|receipt| receipt.released_input)
}

fn stop_child(mut child: Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = child.kill();
    if !matches!(child.try_wait(), Ok(Some(_))) {
        // Reap asynchronously so delayed OS exit cannot extend the caller's deadline.
        let _ = thread::Builder::new()
            .name("native-desktop-release-reap".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECEIPT: &[u8] = b"{\"released_input\":true}\r\n";

    #[test]
    fn receipt_must_be_explicit_unambiguous_and_bounded() {
        assert!(read_receipt(RECEIPT));
        for invalid in [
            b"".as_slice(),
            b"{\"released_input\":false}",
            b"{\"released_input\":\"true\"}",
            b"{\"released_input\":true,\"released_input\":true}",
            b"{\"other\":true}",
            b"[true]",
            b"{\"released_input\":true} {}",
            b"{\"released_input\":true}\xff",
        ] {
            assert!(!read_receipt(invalid), "{invalid:?}");
        }
        let mut padded = RECEIPT.to_vec();
        padded.resize(STDOUT_LIMIT, b' ');
        assert!(read_receipt(padded.as_slice()));
        padded.push(b' ');
        assert!(!read_receipt(padded.as_slice()));
    }

    #[test]
    fn invalid_helpers_are_refused() {
        let exe = std::env::current_exe().unwrap();
        assert!(!release_input(Path::new("helper"), &"0".repeat(64)));
        assert!(!release_input(&exe, "not-a-digest"));
        assert!(!release_input(&exe, &"0".repeat(64)));
    }

    // The fixture is cmd.exe, not PowerShell: PowerShell needs several seconds to
    // start on a busy Windows machine, which made this test race the production
    // three-second release deadline instead of testing the receipt rules.
    #[cfg(windows)]
    fn fixture(script: &str) -> Command {
        use std::os::windows::process::CommandExt;
        let windows = std::env::var_os("SystemRoot").unwrap();
        let mut command = Command::new(Path::new(&windows).join(r"System32\cmd.exe"));
        command.raw_arg(format!("/D /Q /S /C \"{script}\""));
        command
    }

    #[cfg(unix)]
    fn fixture(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    #[cfg(any(windows, unix))]
    fn child_needs_eof_and_receipt_and_successful_exit() {
        // `more` returns only at end of input; stdin is closed, so the receipt follows it.
        #[cfg(windows)]
        let (emit, exit) = (
            "more >nul & echo {\"released_input\":true}&",
            |code| format!(" exit /b {code}"),
        );
        #[cfg(unix)]
        let (emit, exit) = (
            "if read -r line; then exit 9; fi; printf '%s' '{\"released_input\":true}';",
            |code| format!(" exit {code}"),
        );
        // Generous: this test is about the receipt rules, not about how quickly
        // a loaded machine starts a process. The production deadline is exercised
        // by `hanging_child_is_bounded`.
        let patient = Duration::from_secs(60);
        assert!(run_release(
            &mut fixture(&format!("{emit}{}", exit(0))),
            patient
        ));
        assert!(!run_release(
            &mut fixture(&format!("{emit}{}", exit(2))),
            patient
        ));
        assert!(!run_release(&mut fixture(exit(0).trim()), patient));
    }

    #[test]
    #[cfg(any(windows, unix))]
    fn hanging_child_is_bounded() {
        #[cfg(windows)]
        let mut child = fixture("ping -n 8 127.0.0.1 >nul");
        #[cfg(unix)]
        let mut child = fixture("exec sleep 30");
        let start = Instant::now();
        assert!(!run_release(&mut child, Duration::from_millis(150)));
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
