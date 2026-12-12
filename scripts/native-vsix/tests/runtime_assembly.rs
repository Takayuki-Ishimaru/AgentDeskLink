use native_vsix::{prepare_runtime, Target};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGETS: &[&str] = &[
    "win32-x64",
    "win32-arm64",
    "linux-x64",
    "linux-arm64",
    "darwin-x64",
    "darwin-arm64",
];

fn file(root: &Path, relative: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    path
}

fn program(target: &str, description: &[u8]) -> Vec<u8> {
    let arm = target.ends_with("arm64");
    let mut bytes = vec![0; 128];
    if target.starts_with("linux-") {
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&3_u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&(if arm { 183_u16 } else { 62 }).to_le_bytes());
        bytes[20..24].copy_from_slice(&1_u32.to_le_bytes());
        bytes[52..54].copy_from_slice(&64_u16.to_le_bytes());
    } else if target.starts_with("win32-") {
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&64_u32.to_le_bytes());
        bytes[64..68].copy_from_slice(b"PE\0\0");
        bytes[68..70].copy_from_slice(&(if arm { 0xaa64_u16 } else { 0x8664 }).to_le_bytes());
        bytes[84..86].copy_from_slice(&2_u16.to_le_bytes());
        bytes[86..88].copy_from_slice(&2_u16.to_le_bytes());
        bytes[88..90].copy_from_slice(&0x020b_u16.to_le_bytes());
    } else {
        bytes[..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
        bytes[4..8]
            .copy_from_slice(&(if arm { 0x0100_000c_u32 } else { 0x0100_0007 }).to_le_bytes());
        bytes[12..16].copy_from_slice(&2_u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&1_u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&24_u32.to_le_bytes());
        bytes[32..36].copy_from_slice(&0x32_u32.to_le_bytes());
        bytes[36..40].copy_from_slice(&24_u32.to_le_bytes());
        bytes[40..44].copy_from_slice(&1_u32.to_le_bytes());
    }
    bytes.extend_from_slice(description);
    bytes
}

struct Fixture {
    _work: tempfile::TempDir,
    project: PathBuf,
    server: PathBuf,
    helper: PathBuf,
    notices: PathBuf,
    output: PathBuf,
    target: &'static str,
}

impl Fixture {
    fn new(target: &'static str) -> Self {
        let work = tempfile::tempdir().unwrap();
        let project = work.path().join("project with spaces");
        // Left over from an earlier build: nothing of it is copied.
        file(
            &project,
            "dist/native/engine-core.wasm",
            b"\0asm\x01\0\0\0",
        );
        file(&project, "dist/native/extra.txt", b"must not be copied");
        file(
            &project,
            "native/linux-atspi-rs/THIRD_PARTY_NOTICES.txt",
            b"Linux helper notices",
        );
        let server = file(
            work.path(),
            "inputs/built-server",
            program(target, b"server"),
        );
        let helper = file(
            work.path(),
            "inputs/built-helper",
            program(target, b"helper"),
        );
        let notices = file(
            work.path(),
            "inputs/notices",
            b"Rust server dependency notices\n",
        );
        let output = work.path().join("new runtime");
        Self {
            _work: work,
            project,
            server,
            helper,
            notices,
            output,
            target,
        }
    }

    fn prepare(&self) -> std::io::Result<()> {
        prepare_runtime(
            &self.project,
            Target::parse(self.target).unwrap(),
            &self.server,
            &self.helper,
            &self.notices,
            &self.output,
        )
    }
}

#[test]
fn cli_assembles_all_six_targets_without_node_or_cargo_on_path() {
    for &target in TARGETS {
        let fixture = Fixture::new(target);
        let completed = Command::new(env!("CARGO_BIN_EXE_native-vsix"))
            .env("PATH", "")
            .arg("prepare-runtime")
            .arg("--project")
            .arg(&fixture.project)
            .args(["--target", target])
            .arg("--server")
            .arg(&fixture.server)
            .arg("--helper")
            .arg(&fixture.helper)
            .arg("--server-notices")
            .arg(&fixture.notices)
            .arg("--output")
            .arg(&fixture.output)
            .output()
            .unwrap();
        assert!(
            completed.status.success(),
            "{target}: {}",
            String::from_utf8_lossy(&completed.stderr)
        );
        let (server, helper, notices) = if target.starts_with("win32-") {
            (
                "agentdesklink.exe",
                "helper/adl-windows-uia-helper.exe",
                None,
            )
        } else if target.starts_with("linux-") {
            (
                "agentdesklink",
                "helper/adl-linux-atspi-helper",
                Some(("helper/THIRD_PARTY_NOTICES.txt", "Linux helper notices")),
            )
        } else {
            ("agentdesklink", "helper/adl-macos-ax-helper", None)
        };
        let server_bytes = fs::read(&fixture.server).unwrap();
        let helper_bytes = fs::read(&fixture.helper).unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(fixture.output.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest,
            json!({
                "schemaVersion": 4, "target": target, "executable": server,
                "sha256": format!("{:x}", Sha256::digest(&server_bytes)),
                "helper": {"executable": helper, "sha256": format!("{:x}", Sha256::digest(&helper_bytes))},
            })
        );
        assert_eq!(fs::read(fixture.output.join(server)).unwrap(), server_bytes);
        assert_eq!(fs::read(fixture.output.join(helper)).unwrap(), helper_bytes);
        assert_eq!(
            fs::read(fixture.output.join("agentdesklink.NOTICES.txt")).unwrap(),
            fs::read(&fixture.notices).unwrap()
        );
        if let Some((name, content)) = notices {
            assert_eq!(
                fs::read_to_string(fixture.output.join(name)).unwrap(),
                content
            );
        }
        assert_eq!(
            fs::read_dir(fixture.output.join("helper")).unwrap().count(),
            usize::from(notices.is_some()) + 1
        );
        assert!(!fixture.output.join("extra.txt").exists());
        let mut names: Vec<String> = fs::read_dir(&fixture.output)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert!(
            !names
                .iter()
                .any(|name| name.ends_with(".wasm") || name == "engine-core.NOTICES.txt"),
            "{names:?}"
        );
        assert_eq!(
            names
                .iter()
                .filter(|name| name.ends_with(".NOTICES.txt"))
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["agentdesklink.NOTICES.txt"]
        );
        #[cfg(unix)]
        if !target.starts_with("win32-") {
            use std::os::unix::fs::PermissionsExt;
            for executable in [server, helper] {
                assert_eq!(
                    fs::metadata(fixture.output.join(executable))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o755
                );
            }
        }
    }
}

#[test]
fn wrong_architecture_missing_notices_and_oversized_programs_never_publish() {
    let fixture = Fixture::new("linux-x64");
    fs::write(&fixture.helper, program("linux-arm64", b"wrong CPU")).unwrap();
    let error = fixture.prepare().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("helper/adl-linux-atspi-helper does not match target linux-x64"),
        "{error}"
    );
    fs::write(&fixture.helper, program("linux-x64", b"helper")).unwrap();
    let notices = fs::read(&fixture.notices).unwrap();
    fs::remove_file(&fixture.notices).unwrap();
    assert_eq!(
        fixture.prepare().unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    fs::write(&fixture.notices, notices).unwrap();
    File::options()
        .write(true)
        .open(&fixture.helper)
        .unwrap()
        .set_len(64 * 1024 * 1024 + 1)
        .unwrap();
    assert!(fixture
        .prepare()
        .unwrap_err()
        .to_string()
        .contains("bad file size or type"));
    assert!(!fixture.output.exists());
    assert_eq!(
        fs::read_dir(fixture.output.parent().unwrap())
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn rejects_an_ios_mach_o_even_when_the_cpu_matches() {
    let fixture = Fixture::new("darwin-arm64");
    let mut ios = program("darwin-arm64", b"wrong platform");
    ios[40..44].copy_from_slice(&2_u32.to_le_bytes());
    fs::write(&fixture.server, ios).unwrap();
    let error = fixture.prepare().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("agentdesklink does not match target darwin-arm64"),
        "{error}"
    );
    assert!(!fixture.output.exists());
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_program_and_notices_inputs() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new("linux-x64");
    fs::remove_file(&fixture.helper).unwrap();
    symlink(&fixture.server, &fixture.helper).unwrap();
    assert!(fixture
        .prepare()
        .unwrap_err()
        .to_string()
        .contains("not a regular staging file"));
    fs::remove_file(&fixture.helper).unwrap();
    fs::write(&fixture.helper, program("linux-x64", b"helper")).unwrap();
    let real = fixture.notices.with_extension("real");
    fs::rename(&fixture.notices, &real).unwrap();
    symlink(&real, &fixture.notices).unwrap();
    assert!(fixture
        .prepare()
        .unwrap_err()
        .to_string()
        .contains("not a regular staging file"));
    assert!(!fixture.output.exists());
}

#[test]
fn runtime_directory_publication_is_atomic_and_never_replaces() {
    let fixture = Fixture::new("darwin-arm64");
    let gate = std::sync::Barrier::new(2);
    let successes = std::thread::scope(|scope| {
        let run = || {
            gate.wait();
            fixture.prepare()
        };
        let first = scope.spawn(run);
        let second = scope.spawn(run);
        [first.join().unwrap(), second.join().unwrap()]
            .into_iter()
            .filter(|result| result.is_ok())
            .count()
    });
    assert_eq!(successes, 1);
    assert!(fixture.output.join("manifest.json").is_file());
    assert_eq!(
        fixture.prepare().unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        fs::read_dir(fixture.output.parent().unwrap())
            .unwrap()
            .count(),
        3
    );
    let empty = fixture.output.with_file_name("existing empty directory");
    fs::create_dir(&empty).unwrap();
    let error = prepare_runtime(
        &fixture.project,
        Target::parse(fixture.target).unwrap(),
        &fixture.server,
        &fixture.helper,
        &fixture.notices,
        &empty,
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read_dir(empty).unwrap().count(), 0);
}
