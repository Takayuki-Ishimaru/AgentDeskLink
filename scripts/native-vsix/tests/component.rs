use native_vsix::{build, build_from_project, verify_component, Target};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;
use zip::ZipArchive;


/// The WebAssembly build is gone with everything that loaded its output.
#[test]
fn the_cli_no_longer_knows_build_wasm() {
    let project = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_native-vsix"))
        .args(["build-wasm", "--project"])
        .arg(project.path())
        .arg("--output")
        .arg(project.path().join("assets"))
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let usage = String::from_utf8_lossy(&output.stderr);
    assert!(usage.contains("Usage: native-vsix"), "{usage}");
    assert!(!usage.contains("wasm"), "{usage}");
    assert!(!project.path().join("assets").exists());
}

#[test]
fn project_version_cli_reads_only_valid_release_versions() {
    let project = tempfile::tempdir().unwrap();
    let version = || {
        Command::new(env!("CARGO_BIN_EXE_native-vsix"))
            .args(["project-version", "--project"])
            .arg(project.path())
            .env("PATH", "")
            .output()
            .unwrap()
    };
    assert!(!version().status.success());
    write(
        project.path(),
        "package.json",
        br#"{"version":"1.2.3-beta.4"}"#,
    );
    let valid = version();
    assert!(valid.status.success());
    assert_eq!(valid.stdout, b"1.2.3-beta.4\n");
    for invalid in ["1.02.3", "1.2.3+build", "../../other", ""] {
        write(
            project.path(),
            "package.json",
            json!({"version": invalid}).to_string(),
        );
        let result = version();
        assert!(!result.status.success(), "{invalid}");
        assert!(result.stdout.is_empty(), "{invalid}");
    }
}

fn write(root: &Path, relative: &str, bytes: impl AsRef<[u8]>) {
    let dest = root.join(relative);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, bytes).unwrap();
}

fn change(root: &Path, relative: &str, edit: impl FnOnce(&mut Value)) {
    let mut value = serde_json::from_slice(&fs::read(root.join(relative)).unwrap()).unwrap();
    edit(&mut value);
    write(root, relative, serde_json::to_vec(&value).unwrap());
}

const SHIM: &str = include_str!("../../../src/extension/shim.cts");
const LOADER: &str = "dist/extension/extension.cjs";
const INDEX: &str = "dist/extension/host-assets.json";

/// The host index of a staged loader: the one file the extension host runs, by digest.
fn index_loader(root: &Path) {
    let digest = format!("{:x}", Sha256::digest(fs::read(root.join(LOADER)).unwrap()));
    write(root, INDEX, json!({ LOADER: digest }).to_string());
}

#[test]
fn rust_extension_build_packages_only_the_shim() {
    let project = Stage::new("linux-x64", true);
    let root = &project.root;
    fs::remove_file(root.join(LOADER)).unwrap();
    fs::remove_file(root.join(INDEX)).unwrap();
    write(root, "src/extension/shim.cts", SHIM);
    // Other sources and earlier outputs are neither compiled nor packaged.
    write(root, "src/extension/extension.ts", b"import \"unbundled-package\";");
    write(root, "dist/src/extension/extension.js", b"earlier output");
    let build_host = || {
        Command::new(env!("CARGO_BIN_EXE_native-vsix"))
            .args(["build-extension", "--project"])
            .arg(root)
            .env("PATH", "")
            .output()
            .unwrap()
    };
    let build_result = build_host();
    assert!(
        build_result.status.success(),
        "{}",
        String::from_utf8_lossy(&build_result.stderr)
    );
    let output = fs::read_to_string(root.join(LOADER)).unwrap();
    assert!(output.starts_with("\"use strict\";\n"));
    assert!(output.contains("const vscode = require(\"vscode\");"));
    assert!(output.contains("module.exports = {"));
    assert!(!output.contains("ExtensionContext") && !output.contains("import "));
    let index: Value = serde_json::from_slice(&fs::read(root.join(INDEX)).unwrap()).unwrap();
    assert_eq!(
        index,
        json!({ LOADER: format!("{:x}", Sha256::digest(&output)) }),
        "the index names the shim alone"
    );
    assert_eq!(
        fs::read(root.join("dist/src/extension/extension.js")).unwrap(),
        b"earlier output"
    );

    let target = Target::parse(project.target).unwrap();
    let runtime_dir = root.join("runtime");
    let index_contents = fs::read(root.join(INDEX)).unwrap();
    fs::remove_file(root.join(INDEX)).unwrap();
    let missing_index =
        build_from_project(root, &runtime_dir, target, &project.output()).unwrap_err();
    assert!(missing_index
        .to_string()
        .contains("missing VS Code host asset index"));
    // An index that names anything besides the shim is refused.
    let mut wide: Value = serde_json::from_slice(&index_contents).unwrap();
    wide["dist/src/extension/extension.js"] = wide[LOADER].clone();
    write(root, INDEX, wide.to_string());
    let wide_index = build_from_project(root, &runtime_dir, target, &project.output()).unwrap_err();
    assert!(wide_index
        .to_string()
        .contains("invalid VS Code host asset index"));
    write(root, INDEX, index_contents);
    build_from_project(root, &runtime_dir, target, &project.output()).unwrap();
    verify_component(&project.output(), Some(target), Some("0.1.12"), true).unwrap();
    let mut zip = ZipArchive::new(File::open(project.output()).unwrap()).unwrap();
    assert_eq!(text(&mut zip, &format!("extension/{LOADER}")), output);
    assert!(!zip.file_names().any(|name| name.contains("/dist/src/")
        || (name.ends_with(".js") && name != "extension/media/settings.js")
        || name.ends_with(".ts")));
    drop(zip);

    // A same-size edit cannot bypass the generated host asset index.
    write(root, LOADER, output.replace("activate", "activatf"));
    let changed = project.temp.path().join("changed.vsix");
    assert!(build_from_project(root, &runtime_dir, target, &changed).is_err());
    assert!(!changed.exists());
    write(root, LOADER, &output);

    // A shim that breaks its limits is not built, and the previous output stays.
    write(
        root,
        "src/extension/shim.cts",
        SHIM.replace("import path = require('node:path');", "import path = require('node:fs');"),
    );
    let rejected = build_host();
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("loaded modules differ"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert_eq!(fs::read_to_string(root.join(LOADER)).unwrap(), output);
}

/// The file set of a component: the shim, its index, the panel assets and the
/// runtime. No other JavaScript and nothing of the former module graph.
#[test]
fn component_contains_exactly_the_required_and_optional_files() {
    let stage = Stage::new("win32-x64", true);
    stage.build().unwrap();
    let archive = ZipArchive::new(File::open(stage.output()).unwrap()).unwrap();
    let mut names: Vec<&str> = archive.file_names().collect();
    names.sort_unstable();
    let mut expected = vec![
        "[Content_Types].xml".to_owned(),
        "extension.vsixmanifest".to_owned(),
        "extension/LICENSE.txt".to_owned(),
        "extension/config/demo.json".to_owned(),
        "extension/dist/extension/extension.cjs".to_owned(),
        "extension/dist/extension/host-assets.json".to_owned(),
        "extension/media/extension-icon.png".to_owned(),
        "extension/media/settings.css".to_owned(),
        "extension/media/settings.js".to_owned(),
        "extension/package.json".to_owned(),
        "extension/readme.md".to_owned(),
        "extension/runtime/agentdesklink.NOTICES.txt".to_owned(),
        "extension/runtime/agentdesklink.exe".to_owned(),
        "extension/runtime/helper/adl-windows-uia-helper.exe".to_owned(),
        "extension/runtime/manifest.json".to_owned(),
    ];
    expected.sort_unstable();
    assert_eq!(names, expected);
    // Nothing loads WebAssembly any more: no module and no module notices.
    assert!(!names.iter().any(|name| name.ends_with(".wasm")));
    assert_eq!(
        names
            .iter()
            .filter(|name| name.ends_with(".NOTICES.txt"))
            .map(|name| name.to_string())
            .collect::<Vec<_>>(),
        ["extension/runtime/agentdesklink.NOTICES.txt"]
    );

    for required in [LOADER, INDEX, "media/settings.js", "package.json", "LICENSE"] {
        let stage = Stage::new("win32-x64", true);
        fs::remove_file(stage.root.join(required)).unwrap();
        assert!(stage.build().is_err(), "built without {required}");
        assert!(!stage.output().exists());
    }
    // The former module graph is not part of a component any more.
    let stage = Stage::new("win32-x64", true);
    write(&stage.root, "dist/src/extension/runtime.js", b"old module");
    stage.reject("unexpected staging path: dist/src");
}

/// A released 0.1.12 installs an update only when its own check accepts the
/// archive (`native/extension-core/src/update_archive.rs`): product identity,
/// version and native profile, no dependencies, a schema 4 runtime manifest
/// whose digests match the packaged programs, and no Node.js files. It does not
/// ask for `dist/src` or WebAssembly, so a shim-only component must pass it.
#[test]
fn shim_only_component_passes_the_released_update_check() {
    for (target, platform, arch) in [
        ("win32-x64", "win32", "x64"),
        ("linux-x64", "linux", "x64"),
        ("darwin-arm64", "darwin", "arm64"),
    ] {
        let stage = Stage::new(target, true);
        stage.build().unwrap();
        let check = |version: &str, platform: &str, arch: &str| {
            adl_extension_core::verify_native_update_archive(
                File::open(stage.output()).unwrap(),
                json!({"platform": platform, "arch": arch, "version": version})
                    .to_string()
                    .as_bytes(),
            )
        };
        assert!(check("0.1.12", platform, arch), "{target}");
        assert!(!check("0.1.13", platform, arch), "{target}: wrong version");
        let (other, other_arch) = if platform == "linux" {
            ("win32", "x64")
        } else {
            ("linux", "x64")
        };
        assert!(!check("0.1.12", other, other_arch), "{target}: wrong host");
    }
    // The same check through the project path, with generated metadata.
    let project = Stage::new("linux-x64", true);
    let runtime = project.temp.path().join("prepared runtime");
    fs::rename(project.root.join("runtime"), &runtime).unwrap();
    change(&project.root, "package.json", |doc| {
        doc["dependencies"] = json!({"example": "1"});
        doc["engines"]["node"] = json!(">=24");
    });
    let target = Target::parse(project.target).unwrap();
    build_from_project(&project.root, &runtime, target, &project.output()).unwrap();
    assert!(adl_extension_core::verify_native_update_archive(
        File::open(project.output()).unwrap(),
        br#"{"platform":"linux","arch":"x64","version":"0.1.12"}"#,
    ));
}

struct Stage {
    temp: TempDir,
    root: PathBuf,
    target: &'static str,
}

impl Stage {
    fn new(target: &'static str, with_helper: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging with spaces");
        let package = json!({
            "name": "agentdesklink",
            "publisher": "agentdesklink",
            "displayName": "AgentDeskLink & Test",
            "description": "Native <description>",
            "version": "0.1.12",
            "agentdesklinkProfile": "native",
            "main": "./dist/extension/extension.cjs",
            "icon": "media/extension-icon.png",
            "engines": {"vscode": "^1.101.0"},
            "galleryBanner": {"color": "#191827", "theme": "dark"}
        });
        write(&root, "package.json", package.to_string());
        for relative in [
            "README.md",
            "LICENSE",
            "config/demo.json",
            "media/settings.js",
            "media/settings.css",
            "media/extension-icon.png",
            "dist/extension/extension.cjs",
            "runtime/agentdesklink.NOTICES.txt",
        ] {
            write(&root, relative, b"test payload\n");
        }
        index_loader(&root);
        let (executable, helper, notices) = match target {
            "linux-x64" | "linux-arm64" => (
                "agentdesklink",
                "helper/adl-linux-atspi-helper",
                Some("helper/THIRD_PARTY_NOTICES.txt"),
            ),
            "darwin-arm64" | "darwin-x64" => ("agentdesklink", "helper/adl-macos-ax-helper", None),
            "win32-x64" | "win32-arm64" => (
                "agentdesklink.exe",
                "helper/adl-windows-uia-helper.exe",
                None,
            ),
            _ => unreachable!(),
        };
        let binary = b"test runtime";
        write(&root, &format!("runtime/{executable}"), binary);
        let helper = if with_helper {
            let payload = b"test desktop helper";
            write(&root, &format!("runtime/{helper}"), payload);
            if let Some(notices) = notices {
                write(&root, &format!("runtime/{notices}"), b"helper notices\n");
            }
            json!({"executable": helper, "sha256": format!("{:x}", Sha256::digest(payload))})
        } else {
            Value::Null
        };
        write(
            &root,
            "runtime/manifest.json",
            json!({
                "schemaVersion": 4,
                "target": target,
                "executable": executable,
                "sha256": format!("{:x}", Sha256::digest(binary)),
                "helper": helper,
            })
            .to_string(),
        );
        Self { temp, root, target }
    }

    fn output(&self) -> PathBuf {
        self.temp.path().join("component.vsix")
    }

    fn build(&self) -> std::io::Result<()> {
        build(
            &self.root,
            Target::parse(self.target).unwrap(),
            &self.output(),
        )
    }

    fn reject(&self, part: &str) {
        let error = self.build().unwrap_err();
        assert!(error.to_string().contains(part), "{error}");
        assert!(!self.output().exists());
        assert_eq!(
            fs::read_dir(self.temp.path()).unwrap().count(),
            1,
            "failed archives must be removed"
        );
    }
}

fn text(zip: &mut ZipArchive<File>, name: &str) -> String {
    let mut text = String::new();
    zip.by_name(name)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}

#[test]
fn cli_writes_target_manifest_normalized_assets_and_unix_permissions() {
    let stage = Stage::new("linux-x64", true);
    let output = stage.root.join("new archive.vsix");
    let result = Command::new(env!("CARGO_BIN_EXE_native-vsix"))
        .arg("--stage")
        .arg(&stage.root)
        .args(["--target", stage.target])
        .arg("--output")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut zip = ZipArchive::new(File::open(output).unwrap()).unwrap();
    let manifest = text(&mut zip, "extension.vsixmanifest");
    for part in [
        "Id=\"agentdesklink\" Version=\"0.1.12\" Publisher=\"agentdesklink\" TargetPlatform=\"linux-x64\"",
        "Id=\"Microsoft.VisualStudio.Code.Engine\" Value=\"^1.101.0\"",
        "<InstallationTarget Id=\"Microsoft.VisualStudio.Code\"/>",
        "AgentDeskLink &amp; Test",
        "Native &lt;description&gt;",
        "Path=\"extension/readme.md\"",
        "Path=\"extension/LICENSE.txt\"",
        "Path=\"extension/media/extension-icon.png\"",
    ] {
        assert!(manifest.contains(part), "missing fragment {part}");
    }
    let types = text(&mut zip, "[Content_Types].xml");
    assert!(!types.contains("wasm"), "{types}");
    assert_eq!(text(&mut zip, "extension/readme.md"), "test payload\n");
    assert_eq!(text(&mut zip, "extension/LICENSE.txt"), "test payload\n");
    assert_eq!(
        text(&mut zip, "extension/package.json"),
        fs::read_to_string(stage.root.join("package.json")).unwrap()
    );
    for asset in ["agentdesklink", "helper/adl-linux-atspi-helper"] {
        assert_eq!(
            zip.by_name(&format!("extension/runtime/{asset}"))
                .unwrap()
                .unix_mode()
                .unwrap()
                & 0o777,
            0o755
        );
    }
    for asset in ["agentdesklink.NOTICES.txt", "helper/THIRD_PARTY_NOTICES.txt"] {
        assert_eq!(
            zip.by_name(&format!("extension/runtime/{asset}"))
                .unwrap()
                .unix_mode()
                .unwrap()
                & 0o777,
            0o644
        );
    }
    assert!(zip.file_names().all(|name| name.starts_with("extension/")
        || matches!(name, "extension.vsixmanifest" | "[Content_Types].xml")));
}

#[test]
fn historical_null_helper_and_platform_specific_licenses() {
    let legacy = Stage::new("darwin-arm64", false);
    legacy.build().unwrap();
    let mut archive = ZipArchive::new(File::open(legacy.output()).unwrap()).unwrap();
    assert!(
        text(&mut archive, "extension.vsixmanifest").contains("TargetPlatform=\"darwin-arm64\"")
    );
    assert!(!archive
        .file_names()
        .any(|name| name.starts_with("extension/runtime/helper/")));

    let windows = Stage::new("win32-x64", true);
    windows.build().unwrap();
    let mut archive = ZipArchive::new(File::open(windows.output()).unwrap()).unwrap();
    assert!(text(&mut archive, "[Content_Types].xml").contains("Extension=\".exe\""));
    assert_eq!(
        archive
            .by_name("extension/runtime/helper/adl-windows-uia-helper.exe")
            .unwrap()
            .unix_mode()
            .unwrap()
            & 0o777,
        0o644
    );
    assert!(archive
        .by_name("extension/runtime/agentdesklink.NOTICES.txt")
        .is_ok());
}

#[test]
fn additional_component_targets_use_their_platform_payload_and_mode() {
    for (target, program, mode) in [
        ("linux-arm64", "agentdesklink", 0o755),
        ("darwin-x64", "agentdesklink", 0o755),
        ("win32-arm64", "agentdesklink.exe", 0o644),
    ] {
        let stage = Stage::new(target, true);
        stage.build().unwrap();
        let mut archive = ZipArchive::new(File::open(stage.output()).unwrap()).unwrap();
        assert!(text(&mut archive, "extension.vsixmanifest")
            .contains(&format!("TargetPlatform=\"{target}\"")));
        assert_eq!(
            archive
                .by_name(&format!("extension/runtime/{program}"))
                .unwrap()
                .unix_mode()
                .unwrap()
                & 0o777,
            mode
        );
    }
}

#[test]
fn rejects_wrong_target_profile_and_checksums() {
    let stage = Stage::new("linux-x64", true);
    change(&stage.root, "runtime/manifest.json", |value| {
        value["target"] = json!("darwin-arm64")
    });
    stage.reject("schema, target, executable or checksum");
    change(&stage.root, "runtime/manifest.json", |value| {
        value["target"] = json!("linux-x64")
    });
    change(&stage.root, "package.json", |value| {
        value["agentdesklinkProfile"] = json!("compatibility")
    });
    stage.reject("native product identity");
    change(&stage.root, "package.json", |value| {
        value["agentdesklinkProfile"] = json!("native")
    });
    change(&stage.root, "package.json", |value| {
        value["engines"]["node"] = json!(">=24")
    });
    stage.reject("only the VS Code engine");
    change(&stage.root, "package.json", |value| {
        value["engines"].as_object_mut().unwrap().remove("node");
    });
    write(
        &stage.root,
        "runtime/helper/adl-linux-atspi-helper",
        b"tampered helper",
    );
    stage.reject("checksum mismatch: runtime/helper/adl-linux-atspi-helper");
    write(
        &stage.root,
        "runtime/helper/adl-linux-atspi-helper",
        b"test desktop helper",
    );
    write(&stage.root, "runtime/agentdesklink", b"tampered server");
    stage.reject("checksum mismatch: runtime/agentdesklink");
}

#[test]
fn rejects_unexpected_and_missing_files_and_size_budget() {
    let stage = Stage::new("win32-x64", true);
    write(&stage.root, "config/unrelated.txt", b"unrelated");
    stage.reject("unexpected staging path: config/unrelated.txt");
    fs::remove_file(stage.root.join("config/unrelated.txt")).unwrap();
    fs::remove_file(stage.root.join("runtime/agentdesklink.NOTICES.txt")).unwrap();
    stage.reject("missing staging file: runtime/agentdesklink.NOTICES.txt");
    write(&stage.root, "runtime/agentdesklink.NOTICES.txt", b"license");
    File::options()
        .write(true)
        .open(stage.root.join("runtime/helper/adl-windows-uia-helper.exe"))
        .unwrap()
        .set_len(64 * 1024 * 1024 + 1)
        .unwrap();
    stage.reject("staging size budget exceeded");
}

#[cfg(unix)]
#[test]
fn rejects_links_even_when_their_targets_are_regular_files() {
    use std::os::unix::fs::symlink;
    let stage = Stage::new("linux-x64", true);
    let icon = stage.root.join("media/extension-icon.png");
    fs::remove_file(&icon).unwrap();
    symlink(stage.root.join("media/settings.js"), &icon).unwrap();
    stage.reject("links are not permitted in staging");
    fs::remove_file(&icon).unwrap();
    write(&stage.root, "media/extension-icon.png", b"icon");
    let external = tempfile::tempdir().unwrap();
    fs::rename(stage.root.join("runtime"), external.path().join("runtime")).unwrap();
    symlink(external.path().join("runtime"), stage.root.join("runtime")).unwrap();
    stage.reject("not a regular staging file: runtime/manifest.json");
}

#[test]
fn concurrent_writers_publish_one_file_without_replacing_it() {
    let stage = Stage::new("darwin-arm64", true);
    let gate = std::sync::Barrier::new(2);
    let successes = std::thread::scope(|scope| {
        let start = || {
            gate.wait();
            stage.build()
        };
        let first = scope.spawn(start);
        let second = scope.spawn(start);
        [first.join().unwrap(), second.join().unwrap()]
            .into_iter()
            .filter(|result| result.is_ok())
            .count()
    });
    assert_eq!(successes, 1);
    let written = fs::read(stage.output()).unwrap();
    assert!(ZipArchive::new(std::io::Cursor::new(&written)).is_ok());
    assert_eq!(
        stage.build().unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(stage.output()).unwrap(), written);
    assert_eq!(fs::read_dir(stage.temp.path()).unwrap().count(), 2);
}

#[test]
fn project_cli_uses_prepared_runtime_and_sanitizes_native_metadata_without_node() {
    let project = Stage::new("linux-x64", true);
    let runtime = project.temp.path().join("prepared runtime");
    fs::rename(project.root.join("runtime"), &runtime).unwrap();
    write(
        &project.root,
        "runtime/manifest.json",
        b"unrelated local runtime",
    );
    write(&project.root, "dist/src/server.js", b"unapproved bridge");
    write(&project.root, "media/unrelated.txt", b"unapproved asset");
    write(
        &project.root,
        "node_modules/example/index.js",
        b"unapproved dependency",
    );
    change(&project.root, "package.json", |doc| {
        doc["agentdesklinkProfile"] = json!("compatibility");
        doc["description"] = json!("Compatibility description");
        doc["engines"]["node"] = json!(">=24");
        doc["bin"] = json!({"agentdesklink": "dist/src/server.js"});
        doc["dependencies"] = json!({"example": "1"});
        doc["devDependencies"] = json!({"tool": "1"});
        doc["scripts"] = json!({"build": "node scripts/build.mjs"});
        doc["files"] = json!(["**/*"]);
    });
    let unchanged_package = fs::read(project.root.join("package.json")).unwrap();
    let output = project.output();
    let result = Command::new(env!("CARGO_BIN_EXE_native-vsix"))
        .env("PATH", "")
        .arg("--project")
        .arg(&project.root)
        .arg("--runtime")
        .arg(&runtime)
        .args(["--target", project.target])
        .arg("--output")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
    let product: Value =
        serde_json::from_str(&text(&mut archive, "extension/package.json")).unwrap();
    assert_eq!(product["agentdesklinkProfile"], "native");
    assert_eq!(product["engines"], json!({"vscode": "^1.101.0"}));
    assert_eq!(
        product["description"],
        "Native Rust MCP server for configured sites and approved browser and desktop actions"
    );
    assert_eq!(
        product["files"],
        json!([
            "dist/extension/extension.cjs",
            "dist/extension/host-assets.json",
            "runtime/**",
            "config",
            "media",
            "LICENSE",
            "README.md"
        ])
    );
    for key in ["bin", "scripts", "dependencies", "devDependencies"] {
        assert!(product.get(key).is_none(), "still present: {key}");
    }
    assert!(text(&mut archive, "extension/readme.md").starts_with("# AgentDeskLink Native\n\n"));
    assert!(text(&mut archive, "extension/readme.md")
        .contains("macOS uses Accessibility, and Linux uses AT-SPI."));
    assert_eq!(
        text(&mut archive, "extension/runtime/manifest.json"),
        fs::read_to_string(runtime.join("manifest.json")).unwrap()
    );
    assert_eq!(
        text(&mut archive, "extension/runtime/agentdesklink"),
        "test runtime"
    );
    assert_eq!(
        text(&mut archive, "extension/LICENSE.txt"),
        "test payload\n"
    );
    for forbidden in [
        "extension/dist/src/server.js",
        "extension/media/unrelated.txt",
        "extension/node_modules/example/index.js",
    ] {
        assert!(
            archive.by_name(forbidden).is_err(),
            "unexpected ZIP path {forbidden}"
        );
    }
    assert_eq!(
        fs::read(project.root.join("package.json")).unwrap(),
        unchanged_package
    );
    let before = fs::read(&output).unwrap();
    assert_eq!(
        build_from_project(
            &project.root,
            &runtime,
            Target::parse(project.target).unwrap(),
            &output
        )
        .unwrap_err()
        .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(output).unwrap(), before);
}

#[test]
fn project_rejects_invalid_runtime_before_publishing() {
    let project = Stage::new("win32-x64", true);
    let runtime = project.root.join("runtime");
    let target = Target::parse(project.target).unwrap();
    let notices = fs::read(runtime.join("agentdesklink.NOTICES.txt")).unwrap();
    fs::remove_file(runtime.join("agentdesklink.NOTICES.txt")).unwrap();
    let result =
        build_from_project(&project.root, &runtime, target, &project.output()).unwrap_err();
    assert!(
        result
            .to_string()
            .contains("missing staging file: runtime/agentdesklink.NOTICES.txt"),
        "{result}"
    );
    write(&runtime, "agentdesklink.NOTICES.txt", &notices);
    write(&runtime, "unexpected.txt", b"unexpected");
    let result =
        build_from_project(&project.root, &runtime, target, &project.output()).unwrap_err();
    assert!(
        result
            .to_string()
            .contains("unexpected staging path: unexpected.txt"),
        "{result}"
    );
    assert!(!project.output().exists());
}

#[cfg(unix)]
#[test]
fn project_rejects_allowlisted_asset_and_directory_symlinks() {
    use std::os::unix::fs::symlink;
    let project = Stage::new("darwin-arm64", true);
    let runtime = project.root.join("runtime");
    let target = Target::parse(project.target).unwrap();
    let asset = project.root.join("dist/extension/extension.cjs");
    fs::remove_file(&asset).unwrap();
    symlink(project.root.join("media/settings.js"), &asset).unwrap();
    let error = build_from_project(&project.root, &runtime, target, &project.output()).unwrap_err();
    assert!(
        error.to_string().contains("not a regular staging file"),
        "{error}"
    );
    fs::remove_file(asset).unwrap();
    write(&project.root, "dist/extension/extension.cjs", b"bridge");
    index_loader(&project.root);
    let displaced = project.temp.path().join("outside config");
    fs::rename(project.root.join("config"), &displaced).unwrap();
    symlink(displaced, project.root.join("config")).unwrap();
    let error = build_from_project(&project.root, &runtime, target, &project.output()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("config must be a real directory"),
        "{error}"
    );
    assert!(!project.output().exists());
}

/// The WebAssembly modules of the retired JavaScript host and their notices
/// are not part of a component: the packager refuses a staging tree that
/// still has one, and `verify` refuses an archive that carries one.
#[test]
fn webassembly_files_are_refused_by_the_packager_and_by_verify() {
    for stale in ["engine-core.wasm", "engine-core.NOTICES.txt", "visual-codec.wasm"] {
        let stage = Stage::new("win32-x64", true);
        write(&stage.root, &format!("runtime/{stale}"), b"\0asm\x01\0\0\0");
        stage.reject(&format!("unexpected staging path: runtime/{stale}"));
        assert!(!stage.output().exists());
    }
    // An archive built by an older packager: a valid component plus one module.
    let stage = Stage::new("win32-x64", true);
    stage.build().unwrap();
    let mut source = ZipArchive::new(File::open(stage.output()).unwrap()).unwrap();
    let altered = stage.root.with_extension("altered.vsix");
    let mut writer = zip::ZipWriter::new(File::create(&altered).unwrap());
    for index in 0..source.len() {
        let entry = source.by_index_raw(index).unwrap();
        writer.raw_copy_file(entry).unwrap();
    }
    writer
        .start_file(
            "extension/runtime/engine-core.wasm",
            zip::write::FileOptions::default(),
        )
        .unwrap();
    std::io::Write::write_all(&mut writer, b"\0asm\x01\0\0\0").unwrap();
    writer.finish().unwrap();
    assert!(verify_component(&stage.output(), None, None, false).is_ok());
    let Err(error) = verify_component(&altered, None, None, false) else {
        panic!("an archive with a WebAssembly module was accepted");
    };
    assert!(
        error.to_string().contains("engine-core.wasm"),
        "{error}"
    );
}
