#![cfg(any(unix, windows))]

use adl_extension_core::{read_config_file, write_config_file};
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

const LIMIT: usize = 16 * 1024 * 1024;
const ORIGINAL: &[u8] = b"\xEF\xBB\xBF# retain comment\r\n[existing]\r\nvalue = 1\r\n";
const UPDATED: &[u8] = b"\xEF\xBB\xBF# retain comment\r\n[existing]\r\nvalue = 2\r\n";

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
        let directory = base.join(format!("adl-native-settings-{}-{time}-{attempt}", pid()));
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

#[test]
fn reads_missing_paths_creates_secure_parents_and_keeps_backup_bytes_and_mode() {
    let fixture = Fixture::new();
    let directory = fixture.path("profile/clients");
    let path = directory.join("config.toml");
    assert_eq!(read_config_file(&path).unwrap(), None);
    assert!(!directory.exists(), "read is side-effect-free");
    write_config_file(&path, None, ORIGINAL, 0o640, true, pid()).unwrap();
    let (snapshot, mode) = read_config_file(&path).unwrap().unwrap();
    assert_eq!(snapshot, ORIGINAL);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode, 0o640);
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    #[cfg(windows)]
    assert_eq!(mode, 0o666);
    assert_eq!(
        names(&directory),
        ["config.toml"],
        "an absent snapshot does not create a backup"
    );
    write_config_file(&path, Some(&snapshot), UPDATED, mode, true, pid()).unwrap();
    assert_eq!(
        read_config_file(&path).unwrap(),
        Some((UPDATED.to_vec(), mode))
    );
    let adjacent = names(&directory);
    assert_eq!(adjacent.len(), 2);
    let backup = adjacent
        .into_iter()
        .find(|name| name.starts_with("config.toml.agentdesklink.bak-"))
        .unwrap();
    assert_eq!(
        read_config_file(&directory.join(backup)).unwrap(),
        Some((ORIGINAL.to_vec(), mode))
    );
}

#[test]
fn rejects_relative_invalid_utf8_large_and_non_regular_paths_without_writing() {
    assert!(
        read_config_file(Path::new("relative.json"))
            .unwrap_err()
            .contains("absolute")
    );
    let fixture = Fixture::new();
    let missing = fixture.path("untouched/new.json");
    assert!(
        write_config_file(&missing, None, b"\xFF", 0o600, false, pid())
            .unwrap_err()
            .contains("UTF-8")
    );
    assert!(!missing.parent().unwrap().exists());
    assert!(write_config_file(&missing, None, b"{}", 0o1777, false, pid()).is_err());
    assert!(write_config_file(&missing, None, b"{}", 0o600, false, 0).is_err());
    let malformed = fixture.path("settings.json");
    fs::write(&malformed, b"// \xFF\r\n{}").unwrap();
    assert!(read_config_file(&malformed).unwrap_err().contains("UTF-8"));
    assert!(
        write_config_file(
            &malformed,
            Some(b"// \xFF\r\n{}"),
            b"{}",
            0o600,
            true,
            pid()
        )
        .unwrap_err()
        .contains("UTF-8")
    );
    assert_eq!(fs::read(&malformed).unwrap(), b"// \xFF\r\n{}");
    let big = fixture.path("big.json");
    let file = fs::File::create(&big).unwrap();
    file.set_len(LIMIT as u64).unwrap();
    assert_eq!(read_config_file(&big).unwrap().unwrap().0.len(), LIMIT);
    file.set_len(LIMIT as u64 + 1).unwrap();
    assert!(read_config_file(&big).unwrap_err().contains("16 MiB"));
    assert!(
        write_config_file(&missing, None, &vec![0; LIMIT + 1], 0o600, false, pid())
            .unwrap_err()
            .contains("16 MiB")
    );
    assert!(!missing.parent().unwrap().exists());
    assert!(
        read_config_file(&fixture.0)
            .unwrap_err()
            .contains("regular file")
    );
    assert_eq!(names(&fixture.0), ["big.json", "settings.json"]);
}

#[test]
fn compare_and_swap_preserves_foreign_target_and_preexisting_lock_and_temporary_file() {
    let fixture = Fixture::new();
    let path = fixture.path("config.toml");
    fs::write(&path, ORIGINAL).unwrap();
    let (_, mode) = read_config_file(&path).unwrap().unwrap();
    for snapshot in [None, Some(&b"stale"[..])] {
        assert!(
            write_config_file(&path, snapshot, UPDATED, mode, true, pid())
                .unwrap_err()
                .contains("changed")
        );
        assert_eq!(names(&fixture.0), ["config.toml"]);
        assert_eq!(fs::read(&path).unwrap(), ORIGINAL);
    }
    let lock = fixture.path("config.toml.agentdesklink.lock");
    fs::write(&lock, b"foreign lock").unwrap();
    assert!(
        write_config_file(&path, Some(ORIGINAL), UPDATED, mode, false, pid())
            .unwrap_err()
            .contains("locked")
    );
    assert_eq!(fs::read(&lock).unwrap(), b"foreign lock");
    fs::remove_file(&lock).unwrap();
    let temporary = fixture.path(format!("config.toml.agentdesklink.tmp-{}", pid()));
    fs::write(&temporary, b"foreign temporary").unwrap();
    assert!(write_config_file(&path, Some(ORIGINAL), UPDATED, mode, false, pid()).is_err());
    assert_eq!(fs::read(&temporary).unwrap(), b"foreign temporary");
    assert_eq!(fs::read(&path).unwrap(), ORIGINAL);
    assert!(!lock.exists());
}

#[test]
fn concurrent_writers_with_one_snapshot_produce_exactly_one_winner() {
    let fixture = Fixture::new();
    let path = fixture.path("config.toml");
    fs::write(&path, ORIGINAL).unwrap();
    let (_, mode) = read_config_file(&path).unwrap().unwrap();
    let count = 8;
    let ready = Arc::new(Barrier::new(count));
    let writers: Vec<_> = (0..count)
        .map(|i| {
            let path = path.clone();
            let ready = Arc::clone(&ready);
            thread::spawn(move || {
                let updated = format!("# writer {i}\r\n");
                ready.wait();
                write_config_file(
                    &path,
                    Some(ORIGINAL),
                    updated.as_bytes(),
                    mode,
                    false,
                    pid(),
                )
                .ok()
                .map(|()| updated)
            })
        })
        .collect();
    let successes: Vec<_> = writers
        .into_iter()
        .filter_map(|writer| writer.join().unwrap())
        .collect();
    assert_eq!(successes.len(), 1);
    assert_eq!(fs::read(&path).unwrap(), successes[0].as_bytes());
    assert_eq!(names(&fixture.0), ["config.toml"]);
}

#[cfg(unix)]
#[test]
fn refuses_symlinks_and_fifos_without_following_or_waiting() {
    use std::{os::unix::fs::symlink, process::Command};
    let fixture = Fixture::new();
    let destination = fixture.path("destination");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("existing.json"), b"unchanged").unwrap();
    let parent_link = fixture.path("parent-link");
    symlink(&destination, &parent_link).unwrap();
    let unreachable = parent_link.join("missing/config.json");
    assert!(
        read_config_file(&unreachable)
            .unwrap_err()
            .contains("parent directory")
    );
    assert!(
        write_config_file(&unreachable, None, b"{}", 0o600, true, pid())
            .unwrap_err()
            .contains("parent directory")
    );
    assert!(!destination.join("missing").exists());

    let file_link = fixture.path("file-link.json");
    symlink(destination.join("existing.json"), &file_link).unwrap();
    assert!(
        read_config_file(&file_link)
            .unwrap_err()
            .contains("symlink")
    );
    assert!(
        write_config_file(&file_link, Some(b"unchanged"), b"{}", 0o600, false, pid())
            .unwrap_err()
            .contains("symlink")
    );
    assert_eq!(
        fs::read(destination.join("existing.json")).unwrap(),
        b"unchanged"
    );

    let fifo = fixture.path("fifo.json");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        read_config_file(&fifo)
            .unwrap_err()
            .contains("regular file")
    );
    assert!(write_config_file(&fifo, Some(b""), b"{}", 0o600, false, pid()).is_err());
}

#[cfg(windows)]
#[test]
fn refuses_windows_directory_junctions_before_creating_descendants() {
    use std::{os::windows::process::CommandExt, process::Command};
    let fixture = Fixture::new();
    let destination = fixture.path("real-directory");
    let junction = fixture.path("junction");
    fs::create_dir(&destination).unwrap();
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/j"])
        .arg(&junction)
        .arg(&destination)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read_config_file(&junction)
            .unwrap_err()
            .contains("config file is a symlink")
    );
    let missing = junction.join("untouched/config.json");
    assert!(
        read_config_file(&missing)
            .unwrap_err()
            .contains("parent directory")
    );
    assert!(
        write_config_file(&missing, None, b"{}", 0o600, true, pid())
            .unwrap_err()
            .contains("parent directory")
    );
    assert!(names(&destination).is_empty());
    fs::remove_dir(junction).unwrap();
}
