#![cfg(any(unix, windows))]

use adl_extension_core::{
    MANAGED_DESCRIPTOR_LIMIT, read_config_descriptor, write_config_descriptor,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
const BROAD: &str = "refusing: managed launch descriptor permissions must be owner-only";
const OVERSIZE: &str = "refusing: managed launch descriptor is larger than 256 KiB";
const UTF8: &str = "refusing: config file is not valid UTF-8";
const STALE: &str = "refusing: config changed since it was read";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let attempt = SERIAL.fetch_add(1, Ordering::Relaxed);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().canonicalize().unwrap();
        let directory = base.join(format!(
            "adl-descriptor-{}-{time}-{attempt}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    fn path(&self, entry: impl AsRef<Path>) -> PathBuf {
        self.0.join(entry)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pid() -> u32 {
    std::process::id()
}

fn names(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn chmod(path: &Path, value: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(value)).unwrap();
}

#[cfg(windows)]
fn chmod(_path: &Path, _value: u32) {}

#[test]
fn absence_returns_none_and_creation_is_owner_only() {
    let fixture = Fixture::new();
    let path = fixture.path("launcher.json");
    assert_eq!(read_config_descriptor(&path).unwrap(), None);
    write_config_descriptor(&path, None, b"descriptor", 0o600, pid()).unwrap();
    let (bytes, mode) = read_config_descriptor(&path).unwrap().unwrap();
    assert_eq!(bytes, b"descriptor");
    assert_eq!(mode, if cfg!(windows) { 0o666 } else { 0o600 });
    assert_eq!(names(&fixture.0), ["launcher.json"]);
    #[cfg(unix)]
    assert_eq!(file_mode(&path), 0o600);
}

#[test]
fn max_boundary_is_accepted_and_oversize_is_refused() {
    let fixture = Fixture::new();
    let path = fixture.path("launcher.json");
    let exact = vec![b'a'; MANAGED_DESCRIPTOR_LIMIT];
    write_config_descriptor(&path, None, &exact, 0o600, pid()).unwrap();
    let (bytes, _) = read_config_descriptor(&path).unwrap().unwrap();
    assert_eq!(bytes.len(), MANAGED_DESCRIPTOR_LIMIT);
    let too_big = vec![b'a'; MANAGED_DESCRIPTOR_LIMIT + 1];
    assert_eq!(
        write_config_descriptor(&path, Some(&exact), &too_big, 0o600, pid()).unwrap_err(),
        OVERSIZE
    );
    assert_eq!(
        write_config_descriptor(&path, Some(&too_big), &exact, 0o600, pid()).unwrap_err(),
        OVERSIZE
    );
    let big = fixture.path("big.json");
    fs::write(&big, &too_big).unwrap();
    chmod(&big, 0o600);
    assert_eq!(read_config_descriptor(&big).unwrap_err(), OVERSIZE);
    assert_eq!(names(&fixture.0), ["big.json", "launcher.json"]);
}

#[test]
fn staleness_and_commit_leave_no_backups_or_locks() {
    let fixture = Fixture::new();
    let path = fixture.path("launcher.json");
    write_config_descriptor(&path, None, b"one", 0o600, pid()).unwrap();
    assert_eq!(
        write_config_descriptor(&path, Some(b"stale"), b"two", 0o600, pid()).unwrap_err(),
        STALE
    );
    assert_eq!(read_config_descriptor(&path).unwrap().unwrap().0, b"one");
    assert_eq!(names(&fixture.0), ["launcher.json"]);
    let (bytes, mode) = read_config_descriptor(&path).unwrap().unwrap();
    write_config_descriptor(&path, Some(&bytes), b"three", mode, pid()).unwrap();
    assert_eq!(read_config_descriptor(&path).unwrap().unwrap().0, b"three");
    assert_eq!(names(&fixture.0), ["launcher.json"]);
}

#[test]
fn broad_posix_existing_file_is_refused_and_owner_only_is_preserved() {
    let fixture = Fixture::new();
    let path = fixture.path("launcher.json");
    write_config_descriptor(&path, None, b"secret", 0o600, pid()).unwrap();
    #[cfg(unix)]
    {
        chmod(&path, 0o644);
        assert_eq!(read_config_descriptor(&path).unwrap_err(), BROAD);
        assert_eq!(
            write_config_descriptor(&path, Some(b"secret"), b"next", 0o600, pid()).unwrap_err(),
            STALE
        );
        assert_eq!(
            write_config_descriptor(&path, Some(b"secret"), b"next", 0o644, pid()).unwrap_err(),
            BROAD
        );
        chmod(&path, 0o400);
    }
    let (bytes, mode) = read_config_descriptor(&path).unwrap().unwrap();
    write_config_descriptor(&path, Some(&bytes), b"updated", mode, pid()).unwrap();
    assert_eq!(
        read_config_descriptor(&path).unwrap().unwrap().0,
        b"updated"
    );
    #[cfg(unix)]
    assert_eq!(file_mode(&path), 0o400);
    assert_eq!(names(&fixture.0), ["launcher.json"]);
}

#[test]
fn new_descriptor_refuses_broad_incoming_mode_on_posix() {
    let fixture = Fixture::new();
    let path = fixture.path("launcher.json");
    #[cfg(unix)]
    {
        assert_eq!(
            write_config_descriptor(&path, None, b"secret", 0o644, pid()).unwrap_err(),
            BROAD
        );
        assert!(!path.exists());
    }
    write_config_descriptor(&path, None, b"secret", 0o600, pid()).unwrap();
    #[cfg(unix)]
    assert_eq!(file_mode(&path), 0o600);
}

#[cfg(unix)]
#[test]
fn refuses_symlink_leaf_and_symlink_ancestor() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let outside = fixture.path("outside");
    fs::create_dir(&outside).unwrap();
    let real = outside.join("real.json");
    fs::write(&real, b"secret").unwrap();
    chmod(&real, 0o600);
    let link = fixture.path("link.json");
    symlink(&real, &link).unwrap();
    assert!(
        read_config_descriptor(&link)
            .unwrap_err()
            .contains("symlink")
    );
    assert!(
        write_config_descriptor(&link, Some(b"secret"), b"next", 0o600, pid())
            .unwrap_err()
            .contains("symlink")
    );
    let parent = fixture.path("parent");
    fs::create_dir(&parent).unwrap();
    let linked = fixture.path("linked");
    symlink(&parent, &linked).unwrap();
    let nested = linked.join("desc.json");
    assert!(
        read_config_descriptor(&nested)
            .unwrap_err()
            .contains("symlink")
    );
}

#[test]
fn refuses_invalid_utf8_without_writing() {
    let fixture = Fixture::new();
    let path = fixture.path("launcher.json");
    assert_eq!(
        write_config_descriptor(&path, None, b"\xFF\xFE", 0o600, pid()).unwrap_err(),
        UTF8
    );
    assert!(!path.exists());
    fs::write(&path, b"\xFF\xFE").unwrap();
    chmod(&path, 0o600);
    assert_eq!(read_config_descriptor(&path).unwrap_err(), UTF8);
}

#[test]
fn concurrent_writers_with_one_snapshot_produce_exactly_one_winner() {
    let fixture = Fixture::new();
    let path = fixture.path("launcher.json");
    write_config_descriptor(&path, None, b"base", 0o600, pid()).unwrap();
    let (bytes, mode) = read_config_descriptor(&path).unwrap().unwrap();
    let snapshot = Arc::new(bytes);
    let barrier = Arc::new(Barrier::new(2));
    let winners = Arc::new(AtomicU64::new(0));
    let handles: Vec<_> = (0..2)
        .map(|index| {
            let path = path.clone();
            let snapshot = Arc::clone(&snapshot);
            let barrier = Arc::clone(&barrier);
            let winners = Arc::clone(&winners);
            thread::spawn(move || {
                barrier.wait();
                let updated = format!("writer-{index}");
                if write_config_descriptor(&path, Some(&snapshot), updated.as_bytes(), mode, pid())
                    .is_ok()
                {
                    winners.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(winners.load(Ordering::SeqCst), 1);
    assert_eq!(names(&fixture.0), ["launcher.json"]);
}
