//! The operation control file through the functions the sidecar calls.
//! These were the tests of the retired `--host-operation` command line
//! (`tests/operation_control.rs`); the names are unchanged.

use super::*;
use std::{fs, path::PathBuf, sync::Barrier};

struct Fixture {
    _directory: tempfile::TempDir,
    file: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let file = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("operations.json");
        Self {
            _directory: directory,
            file,
        }
    }

    fn read(&self) -> Option<OperationState> {
        read(&self.file).unwrap()
    }

    fn initialize(&self) -> OperationState {
        initialize(&self.file).unwrap().unwrap()
    }

    fn lock(&self) -> PathBuf {
        self.file
            .with_file_name("operations.json.agentdesklink.lock")
    }
}

#[test]
fn initialize_and_rotate_preserve_a_stopped_state() {
    let fixture = Fixture::new();
    assert_eq!(fixture.read(), None);
    assert!(!fixture.file.exists());
    let initialized = fixture.initialize();
    assert!(!initialized.stopped);
    assert_eq!(fixture.initialize(), initialized);
    fs::write(
        fixture
            .file
            .with_file_name("launch.json.agentdesklink.lock"),
        b"unrelated lock",
    )
    .unwrap();
    let stopped = stop(&fixture.file).unwrap();
    assert!(stopped.stopped);
    assert_ne!(stopped.epoch, initialized.epoch);
    assert_eq!(fixture.initialize(), stopped);
    let rotated = rotate(&fixture.file).unwrap();
    assert!(rotated.stopped);
    assert_ne!(rotated.epoch, stopped.epoch);
    let resumed = resume(&fixture.file).unwrap();
    assert!(!resumed.stopped);
    assert_ne!(resumed.epoch, rotated.epoch);
    assert_eq!(fixture.read(), Some(resumed));
}

#[test]
fn later_pause_and_foreign_lock_keep_pending_resume_stopped() {
    let fixture = Fixture::new();
    let paused = pause(&fixture.file).unwrap().unwrap();
    assert!(paused.stopped);
    let lock = fixture.lock();
    fs::write(&lock, b"foreign lock").unwrap();
    assert_eq!(resume_expected(&fixture.file, &paused.epoch), Ok(false));
    assert_eq!(
        read(&fixture.file),
        Err("operation control has an incomplete write")
    );
    assert_eq!(
        serde_json::from_slice::<OperationState>(&fs::read(&fixture.file).unwrap()).unwrap(),
        paused
    );
    assert_eq!(fs::read(&lock).unwrap(), b"foreign lock");
    fs::remove_file(lock).unwrap();
    assert_eq!(fixture.read(), Some(paused.clone()));

    assert_eq!(pause(&fixture.file), Ok(None), "already stopped");
    let later_pause = fixture.read().unwrap();
    assert!(later_pause.stopped);
    assert_ne!(later_pause.epoch, paused.epoch);
    assert_eq!(resume_expected(&fixture.file, &paused.epoch), Ok(false));
    assert_eq!(fixture.read(), Some(later_pause));
    resume(&fixture.file).unwrap();
    let newest_pause = pause(&fixture.file).unwrap().unwrap();
    assert_eq!(resume_expected(&fixture.file, &newest_pause.epoch), Ok(true));
    assert!(!fixture.read().unwrap().stopped);
    assert_eq!(
        resume_expected(&fixture.file, "not-an-epoch"),
        Err(INVALID_REQUEST)
    );
}

#[test]
fn concurrent_initialize_and_rotate_do_not_undo_stop() {
    for competing in ["initialize", "rotate"] {
        let fixture = Fixture::new();
        if competing == "rotate" {
            fixture.initialize();
        }
        let start = Barrier::new(2);
        thread::scope(|scope| {
            let pending = scope.spawn(|| {
                start.wait();
                if competing == "rotate" {
                    rotate(&fixture.file).map(Some)
                } else {
                    initialize(&fixture.file)
                }
            });
            start.wait();
            assert!(stop(&fixture.file).unwrap().stopped);
            match pending.join().unwrap() {
                Err(error) => assert!(
                    error.contains("locked")
                        || error.contains("incomplete write")
                        || error.contains("changed"),
                    "{error}"
                ),
                Ok(state) => assert!(state.is_some_and(|state| is_epoch(&state.epoch))),
            }
        });
        assert!(fixture.read().unwrap().stopped);
        assert_eq!(
            fs::read_dir(fixture.file.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }
}

#[test]
fn malformed_invalid_utf8_and_oversized_state_do_not_initialize() {
    let fixture = Fixture::new();
    let state = fixture.initialize();
    let mut at_limit = serde_json::to_vec(&state).unwrap();
    at_limit.resize(512, b' ');
    fs::write(&fixture.file, &at_limit).unwrap();
    assert_eq!(fixture.read(), Some(state));
    for bytes in [b"{".as_slice(), b"\xff".as_slice(), &[b' '; 513]] {
        fs::write(&fixture.file, bytes).unwrap();
        assert!(read(&fixture.file).is_err());
        assert_eq!(fs::read(&fixture.file).unwrap(), bytes);
        assert!(initialize(&fixture.file).is_err());
        assert_eq!(fs::read(&fixture.file).unwrap(), bytes);
    }
}

#[cfg(unix)]
#[test]
fn nonprivate_state_and_linked_ancestors_are_refused() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = Fixture::new();
    fixture.initialize();
    let original = fs::read(&fixture.file).unwrap();
    assert_eq!(
        fs::metadata(&fixture.file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&fixture.file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read(&fixture.file).unwrap_err().contains("owner-only"));
    assert!(stop(&fixture.file).unwrap_err().contains("owner-only"));
    fs::set_permissions(&fixture.file, fs::Permissions::from_mode(0o600)).unwrap();
    let linked_file = fixture.file.with_file_name("linked.json");
    symlink(&fixture.file, &linked_file).unwrap();
    let linked_parent = fixture.file.with_file_name("linked-parent");
    symlink(fixture.file.parent().unwrap(), &linked_parent).unwrap();
    for linked in [
        linked_file,
        linked_parent.join(fixture.file.file_name().unwrap()),
    ] {
        assert!(read(&linked).unwrap_err().contains("symlink"));
        assert!(initialize(&linked).unwrap_err().contains("symlink"));
        assert!(stop(&linked).unwrap_err().contains("symlink"));
    }
    assert_eq!(fs::read(&fixture.file).unwrap(), original);
}

#[cfg(windows)]
#[test]
fn replacement_retries_while_a_reader_briefly_holds_the_target() {
    use std::{os::windows::fs::OpenOptionsExt, time::Instant};
    let fixture = Fixture::new();
    let state = fixture.initialize();
    // FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&fixture.file)
        .unwrap();
    let lock = fixture.lock();
    thread::scope(|scope| {
        let writer = scope.spawn(|| stop(&fixture.file));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !lock.exists() && Instant::now() < deadline {
            assert!(!writer.is_finished());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(lock.exists(), "writer did not reach its atomic transaction");
        thread::sleep(Duration::from_millis(125));
        assert!(!writer.is_finished(), "writer did not retry");
        drop(reader);
        let stopped = writer.join().unwrap().unwrap();
        assert!(stopped.stopped);
        assert_ne!(stopped.epoch, state.epoch);
        assert_eq!(fixture.read(), Some(stopped));
    });
    assert!(!lock.exists());
}
