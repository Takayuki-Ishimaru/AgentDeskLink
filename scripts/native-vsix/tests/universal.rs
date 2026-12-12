use native_vsix::{assemble_universal, build_from_project, verify_component, Target};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::{write::FileOptions, CompressionMethod, ZipArchive, ZipWriter};

const TARGETS: [&str; 3] = ["darwin-arm64", "win32-x64", "linux-x64"];
const TYPES: &str = "[Content_Types].xml";
const VSIX: &str = "extension.vsixmanifest";
const PRODUCT: &str = "extension/package.json";
const INDEX: &str = "extension/runtime/manifest.json";
const SETTINGS: &str = "extension/media/settings.js";

fn write(root: &Path, relative: &str, bytes: impl AsRef<[u8]>) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

struct Fixture {
    temp: tempfile::TempDir,
    components: Vec<PathBuf>,
}

#[test]
fn defaults_verify_a_component_and_enforce_both_inferred_archive_fields() {
    let fixture = Fixture::new();
    let project = fixture.temp.path().join("shared project");
    let artifacts = project.join("artifacts");
    fs::create_dir(&artifacts).unwrap();
    let source = &fixture.components[2];
    for name in [
        "agentdesklink-linux-x64-0.1.12-native.vsix",
        "agentdesklink-linux-x64-0.1.13-native.vsix",
        "agentdesklink-win32-x64-0.1.12-native.vsix",
    ] {
        fs::copy(source, artifacts.join(name)).unwrap();
    }
    let verify = |target: &str| {
        Command::new(env!("CARGO_BIN_EXE_native-vsix"))
            .args(["verify", "--project"])
            .arg(&project)
            .args(["--target", target, "--require-desktop-helper"])
            .env("PATH", "")
            .output().unwrap()
    };
    let correct = verify("linux-x64");
    assert!(correct.status.success(), "{}", String::from_utf8_lossy(&correct.stderr));
    let wrong_target = verify("win32-x64");
    assert!(!wrong_target.status.success());
    let package = project.join("package.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&package).unwrap()).unwrap();
    document["version"] = json!("0.1.13");
    fs::write(&package, serde_json::to_vec(&document).unwrap()).unwrap();
    let wrong_version = verify("linux-x64");
    assert!(!wrong_version.status.success());
    assert!(String::from_utf8_lossy(&wrong_version.stderr).contains("0.1.13-native.vsix"));
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("shared project");
        write(
            &project,
            "package.json",
            json!({
                "name": "agentdesklink", "publisher": "agentdesklink", "version": "0.1.12",
                "displayName": "AgentDeskLink", "description": "Project source",
                "main": "./dist/extension/extension.cjs", "icon": "media/extension-icon.png",
                "engines": {"vscode": "^1.101.0", "node": ">=24"},
            })
            .to_string(),
        );
        for path in [
            "LICENSE",
            "dist/extension/extension.cjs",
            "media/extension-icon.png",
            "media/settings.js",
            "media/settings.css",
            "config/demo.json",
        ] {
            write(&project, path, format!("shared {path}\n"));
        }
        // The host index names the one loader by digest.
        write(
            &project,
            "dist/extension/host-assets.json",
            json!({"dist/extension/extension.cjs": format!(
                "{:x}",
                Sha256::digest("shared dist/extension/extension.cjs\n")
            )})
            .to_string(),
        );

        let mut components = Vec::new();
        for target in TARGETS {
            let runtime = temp.path().join(format!("prepared {target}"));
            let (executable, helper, license) = match target {
                "darwin-arm64" => ("agentdesklink", "helper/adl-macos-ax-helper", None),
                "win32-x64" => (
                    "agentdesklink.exe",
                    "helper/adl-windows-uia-helper.exe",
                    None,
                ),
                "linux-x64" => (
                    "agentdesklink",
                    "helper/adl-linux-atspi-helper",
                    Some("helper/THIRD_PARTY_NOTICES.txt"),
                ),
                _ => unreachable!(),
            };
            let program = format!("{target} program");
            let desktop = format!("{target} desktop helper");
            write(&runtime, executable, &program);
            write(&runtime, helper, &desktop);
            if let Some(license) = license {
                write(&runtime, license, format!("{target} desktop notices"));
            }
            write(&runtime, "agentdesklink.NOTICES.txt", "Rust server notices");
            write(&runtime, "manifest.json", json!({
                "schemaVersion": 4, "target": target, "executable": executable,
                "sha256": format!("{:x}", Sha256::digest(&program)),
                "helper": {"executable": helper, "sha256": format!("{:x}", Sha256::digest(&desktop))},
            }).to_string());
            let archive = temp.path().join(format!("{target}.vsix"));
            build_from_project(&project, &runtime, Target::parse(target).unwrap(), &archive)
                .unwrap();
            components.push(archive);
        }
        Self { temp, components }
    }

    fn output(&self) -> PathBuf {
        self.temp.path().join("new universal.vsix")
    }

    fn reject(&self, error: &str) {
        let result = assemble_universal(&self.components, "0.1.12", &self.output()).unwrap_err();
        assert!(result.to_string().contains(error), "{result}");
        assert!(!self.output().exists());
    }

    fn change(&mut self, index: usize, edit: impl FnOnce(&mut Vec<FixtureEntry>)) {
        let old = &self.components[index];
        let mut archive = ZipArchive::new(File::open(old).unwrap()).unwrap();
        let mut entries = Vec::new();
        for index in 0..archive.len() {
            let mut file = archive.by_index(index).unwrap();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            entries.push(FixtureEntry {
                name: file.name().to_owned(),
                bytes,
                mode: file.unix_mode().unwrap_or(0o644),
                link: false,
            });
        }
        edit(&mut entries);
        let (temporary, path) = tempfile::Builder::new()
            .suffix(".vsix")
            .tempfile_in(self.temp.path())
            .unwrap()
            .keep()
            .unwrap();
        let mut zip = ZipWriter::new(temporary);
        for entry in entries {
            let options = FileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(entry.mode & 0o777);
            if entry.link {
                zip.add_symlink(entry.name, "../outside", options).unwrap();
            } else {
                zip.start_file(entry.name, options).unwrap();
                zip.write_all(&entry.bytes).unwrap();
            }
        }
        zip.finish().unwrap();
        self.components[index] = path;
    }
}

struct FixtureEntry {
    name: String,
    bytes: Vec<u8>,
    mode: u32,
    link: bool,
}

fn payload<'a>(entries: &'a mut [FixtureEntry], name: &str) -> &'a mut Vec<u8> {
    &mut entries
        .iter_mut()
        .find(|entry| entry.name == name)
        .unwrap()
        .bytes
}

fn text(archive: &mut ZipArchive<File>, name: &str) -> String {
    let mut text = String::new();
    archive
        .by_name(name)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}

#[test]
fn verify_cli_reads_component_in_place_and_reports_the_verified_hashes() {
    let fixture = Fixture::new();
    let path = &fixture.components[2];
    let before = fs::read(path).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_native-vsix"))
        .arg("verify")
        .arg(path)
        .args([
            "--target",
            "linux-x64",
            "--version",
            "0.1.12",
            "--require-desktop-helper",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let verified: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(verified["target"], "linux-x64");
    assert_eq!(verified["version"], "0.1.12");
    assert_eq!(
        verified["executableSha256"],
        format!("{:x}", Sha256::digest(b"linux-x64 program"))
    );
    assert_eq!(
        verified["desktopHelperSha256"],
        format!("{:x}", Sha256::digest(b"linux-x64 desktop helper"))
    );
    let zip = ZipArchive::new(File::open(path).unwrap()).unwrap();
    assert_eq!(verified["files"], zip.len());
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn verify_checks_target_version_and_optional_helper_policy() {
    let mut fixture = Fixture::new();
    let path = &fixture.components[2];
    let error = verify_component(path, Target::parse("win32-x64"), None, false)
        .err()
        .unwrap();
    assert!(error.to_string().contains("component target mismatch"));
    let error = verify_component(path, None, Some("0.1.13"), false)
        .err()
        .unwrap();
    assert!(error.to_string().contains("product version mismatch"));

    fixture.change(2, |entries| {
        let bytes = payload(entries, INDEX);
        let mut runtime: Value = serde_json::from_slice(bytes).unwrap();
        runtime["helper"] = Value::Null;
        *bytes = serde_json::to_vec(&runtime).unwrap();
        entries.retain(|entry| !entry.name.starts_with("extension/runtime/helper/"));
    });
    let path = &fixture.components[2];
    assert!(verify_component(path, None, None, false)
        .unwrap()
        .desktop_helper_sha256
        .is_none());
    let error = verify_component(path, None, None, true).err().unwrap();
    assert!(error.to_string().contains("missing its desktop helper"));
}

#[test]
fn verify_rejects_a_component_with_a_changed_runtime_program() {
    let mut fixture = Fixture::new();
    fixture.change(1, |entries| {
        payload(entries, "extension/runtime/agentdesklink.exe").push(b'!')
    });
    let error = verify_component(&fixture.components[1], None, None, false)
        .err()
        .unwrap();
    assert!(error.to_string().contains("size or checksum"));
}

#[test]
fn verification_and_assembly_require_owner_execute_for_unix_programs() {
    let mut fixture = Fixture::new();
    let pristine = fixture.components.clone();
    for (index, executable, mode) in [
        (2, "agentdesklink", 0o644),
        (2, "helper/adl-linux-atspi-helper", 0o644),
        (0, "agentdesklink", 0o645),
        (0, "helper/adl-macos-ax-helper", 0o645),
    ] {
        fixture.components = pristine.clone();
        fixture.change(index, |entries| {
            let name = format!("extension/runtime/{executable}");
            entries
                .iter_mut()
                .find(|entry| entry.name == name)
                .unwrap()
                .mode = mode;
        });
        let error = verify_component(&fixture.components[index], None, None, true)
            .err()
            .unwrap();
        let expected = format!("native {executable} lacks owner execute permission");
        assert!(error.to_string().contains(&expected), "{error}");
        fixture.reject(&expected);
    }
    // The Windows fixture emits both PE program entries with ordinary file permissions.
    verify_component(&pristine[1], Target::parse("win32-x64"), None, true).unwrap();
}

#[test]
fn checked_native_components_are_relocated_and_keep_distinct_runtime_hashes() {
    let mut fixture = Fixture::new();
    fixture.change(2, |entries| {
        let types = payload(entries, TYPES);
        *types = String::from_utf8(types.clone()).unwrap().replace(
            "</Types>",
            "<Override PartName=\"/extension/runtime/agentdesklink\" ContentType=\"application/octet-stream\"/></Types>",
        ).into_bytes();
    });
    let output = fixture.output();
    let mut components = fixture.components.clone();
    components.reverse();
    let mut command = Command::new(env!("CARGO_BIN_EXE_native-vsix"));
    command.args(["assemble-universal", "--version", "0.1.12"]);
    for component in components {
        command.arg("--component").arg(component);
    }
    let result = command
        .arg("--output")
        .arg(&output)
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&text(&mut archive, INDEX)).unwrap(),
        json!({"schemaVersion": 3, "targets": TARGETS})
    );
    let manifest = text(&mut archive, VSIX);
    assert!(!manifest.contains("TargetPlatform"));
    assert!(
        manifest.contains("Id=\"agentdesklink\" Version=\"0.1.12\" Publisher=\"agentdesklink\"")
    );
    let mime = text(&mut archive, TYPES);
    assert!(mime.contains("Extension=\".exe\""));
    assert!(mime.contains("PartName=\"/extension/runtime/linux-x64/agentdesklink\""));
    assert_eq!(text(&mut archive, SETTINGS), "shared media/settings.js\n");
    assert!(text(&mut archive, "extension/readme.md").starts_with("# AgentDeskLink Native\n"));
    assert_eq!(
        text(&mut archive, "extension/dist/extension/extension.cjs"),
        "shared dist/extension/extension.cjs\n"
    );
    assert!(!archive.file_names().any(|name| name.contains("/dist/src/")));
    for target in TARGETS {
        let path = format!("extension/runtime/{target}");
        let manifest: Value =
            serde_json::from_str(&text(&mut archive, &format!("{path}/manifest.json"))).unwrap();
        assert_eq!(manifest["schemaVersion"], 4);
        assert_eq!(manifest["target"], target);
        assert_eq!(
            text(&mut archive, &format!("{path}/agentdesklink.NOTICES.txt")),
            "Rust server notices"
        );
        let helper_notice = match target {
            "linux-x64" => Some("helper/THIRD_PARTY_NOTICES.txt"),
            _ => None,
        };
        if let Some(notice) = helper_notice {
            assert_eq!(
                text(&mut archive, &format!("{path}/{notice}")),
                format!("{target} desktop notices")
            );
        }
        assert_eq!(
            text(&mut archive, &format!("{path}/agentdesklink.NOTICES.txt")),
            "Rust server notices"
        );
        let server = format!("{path}/{}", manifest["executable"].as_str().unwrap());
        let bytes = text(&mut archive, &server);
        assert_eq!(bytes, format!("{target} program"));
        assert_eq!(manifest["sha256"], format!("{:x}", Sha256::digest(bytes)));
        let helper = format!(
            "{path}/{}",
            manifest["helper"]["executable"].as_str().unwrap()
        );
        let bytes = text(&mut archive, &helper);
        assert_eq!(
            manifest["helper"]["sha256"],
            format!("{:x}", Sha256::digest(bytes))
        );
        let expected_mode = if target.starts_with("win32-") {
            0o644
        } else {
            0o755
        };
        assert_eq!(
            archive.by_name(&helper).unwrap().unix_mode().unwrap() & 0o777,
            expected_mode
        );
    }
    assert!(archive.by_name("extension/runtime/agentdesklink").is_err());
    assert!(archive.file_names().all(|name| !name
        .split('/')
        .any(|part| matches!(part, "node_modules" | "node" | "node.exe"))
        && name != "extension/dist/src/server.js"));
}

#[test]
fn rejects_mixed_profile_invalid_checksums_missing_and_duplicate_targets() {
    let mut fixture = Fixture::new();
    let pristine = fixture.components.clone();
    assert!(
        assemble_universal(&fixture.components[..2], "0.1.12", &fixture.output())
            .unwrap_err()
            .to_string()
            .contains("exactly three")
    );
    fixture.components[2] = pristine[1].clone();
    fixture.reject("duplicate component target");
    fixture.components = pristine.clone();
    fixture.change(2, |entries| {
        let package = payload(entries, PRODUCT);
        let mut metadata: Value = serde_json::from_slice(package).unwrap();
        metadata["agentdesklinkProfile"] = json!("compatibility");
        *package = metadata.to_string().into_bytes();
    });
    fixture.reject("native product identity or profile");
    fixture.components = pristine.clone();
    fixture.change(2, |entries| {
        let package = payload(entries, PRODUCT);
        let mut metadata: Value = serde_json::from_slice(package).unwrap();
        metadata["publisher"] = json!("different-publisher");
        *package = metadata.to_string().into_bytes();
    });
    fixture.reject("native product identity or profile");
    fixture.components = pristine.clone();
    fixture.change(2, |entries| {
        let index = payload(entries, INDEX);
        *index = json!({"schemaVersion": 2, "target": "linux-x64", "node": "node"})
            .to_string()
            .into_bytes();
    });
    fixture.reject("invalid native runtime manifest");
    for (target, relative) in [
        (1, "agentdesklink.exe"),
        (1, "helper/adl-windows-uia-helper.exe"),
        (2, "agentdesklink"),
        (2, "helper/adl-linux-atspi-helper"),
    ] {
        fixture.components = pristine.clone();
        fixture.change(target, |entries| {
            payload(entries, &format!("extension/runtime/{relative}")).push(b'!')
        });
        fixture.reject(&format!("native {relative} size or checksum"));
    }
    fixture.components = pristine;
    fixture.change(2, |entries| {
        payload(entries, "extension/runtime/helper/THIRD_PARTY_NOTICES.txt").clear()
    });
    fixture.reject(
        "missing or empty component file: extension/runtime/helper/THIRD_PARTY_NOTICES.txt",
    );
}

#[test]
fn rejects_unequal_shared_sets_and_values_and_unverifiable_xml_metadata() {
    let mut fixture = Fixture::new();
    let pristine = fixture.components.clone();
    fixture.change(0, |entries| payload(entries, SETTINGS).push(b'!'));
    fixture.reject("shared file conflict");
    fixture.components = pristine.clone();
    fixture.change(0, |entries| {
        entries.retain(|entry| entry.name != "extension/media/settings.css")
    });
    fixture.reject("shared file conflict");
    fixture.components = pristine.clone();
    fixture.change(0, |entries| {
        let manifest = payload(entries, VSIX);
        *manifest = String::from_utf8(manifest.clone())
            .unwrap()
            .replace("Version=\"0.1.12\"", "Version=\"0.1.13\"")
            .into_bytes();
    });
    fixture.reject("VSIX version mismatch");
    fixture.components = pristine;
    fixture.change(1, |entries| {
        let types = payload(entries, TYPES);
        *types = String::from_utf8(types.clone())
            .unwrap()
            .replace("application/javascript", "text/plain")
            .into_bytes();
    });
    fixture.reject("conflicting content types");
}

#[test]
fn rejects_unsafe_zip_names_links_compatibility_paths_and_oversized_metadata() {
    let mut fixture = Fixture::new();
    let pristine = fixture.components.clone();
    for (name, link, error) in [
        ("extension/media/SETTINGS.js", false, "case-colliding"),
        ("extension/runtime/../../outside", false, "unsafe ZIP path"),
        ("extension/media\\outside", false, "unsafe ZIP path"),
        ("extension/runtime/link", true, "archive symlink"),
        (
            "extension/runtime/node",
            false,
            "unexpected native component path",
        ),
        (
            "extension/node_modules/example.js",
            false,
            "unexpected native component path",
        ),
        (
            "extension/dist/src/server.js",
            false,
            "unexpected native component path",
        ),
        (
            "extension/runtime/helper/adl-macos-ax-helper",
            false,
            "unexpected native component path",
        ),
    ] {
        fixture.components = pristine.clone();
        fixture.change(2, |entries| {
            entries.push(FixtureEntry {
                name: name.to_owned(),
                bytes: b"fixture".to_vec(),
                mode: 0o644,
                link,
            })
        });
        fixture.reject(error);
    }
    fixture.components = pristine;
    fixture.change(2, |entries| {
        *payload(entries, TYPES) = vec![b'x'; 8 * 1024 * 1024 + 1]
    });
    fixture.reject("metadata size budget exceeded");
}

#[test]
fn publication_never_replaces_an_existing_or_racing_output() {
    let fixture = Fixture::new();
    let output = fixture.output();
    let run = || assemble_universal(&fixture.components, "0.1.12", &output);
    let gate = std::sync::Barrier::new(2);
    let wins = std::thread::scope(|scope| {
        let work = || {
            gate.wait();
            run()
        };
        let left = scope.spawn(work);
        let right = scope.spawn(work);
        [left.join().unwrap(), right.join().unwrap()]
            .into_iter()
            .filter(|result| result.is_ok())
            .count()
    });
    assert_eq!(wins, 1);
    let original = fs::read(&output).unwrap();
    assert!(ZipArchive::new(std::io::Cursor::new(&original)).is_ok());
    assert_eq!(run().unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&output).unwrap(), original);
}
