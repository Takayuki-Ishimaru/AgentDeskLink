//! Rust ports of the manifest cases of `tests/extension/runtime.test.cjs`,
//! `universal-runtime.test.cjs` and `universal-runtime-contract.test.cjs`.
//! The filesystem halves of those files (symlink anchors, digests of the bytes, execute-bit
//! repair, coalescing) belong to the sidecar's `extension_host::runtime`.

use adl_extension_core::{
    HelperManifest, ManifestSelection, NativeManifest, ONLY_NATIVE_RUNTIME, UNIVERSAL_TARGETS,
    host_target, parse_manifest,
};
use serde_json::{Value, json};

const TARGETS: [&str; 3] = ["darwin-arm64", "win32-x64", "linux-x64"];

fn digest(seed: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(seed.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn executable(target: &str) -> &'static str {
    if target.starts_with("win32") { "agentdesklink.exe" } else { "agentdesklink" }
}

fn helper(target: &str) -> &'static str {
    if target.starts_with("darwin") {
        "helper/adl-macos-ax-helper"
    } else if target.starts_with("win32") {
        "helper/adl-windows-uia-helper.exe"
    } else {
        "helper/adl-linux-atspi-helper"
    }
}

fn child(target: &str) -> Value {
    json!({
        "schemaVersion": 4,
        "target": target,
        "executable": executable(target),
        "sha256": digest(&format!("{target} program")),
        "helper": { "executable": helper(target), "sha256": digest(&format!("{target} helper")) },
    })
}

fn platform(target: &str) -> &str {
    target.split('-').next().unwrap()
}

fn parse(manifest: &Value, target: &str, child: bool) -> Result<ManifestSelection, String> {
    parse_manifest(&manifest.to_string(), target, platform(target), child)
}

// runtime.test.cjs: "schema-4 runtime for ${target} resolves its executable and desktop helper by digest"
// (manifest half: every target, including the hosts a universal bundle does not carry)
#[test]
fn schema_4_manifest_for_every_target_parses_with_its_executable_and_helper() {
    for target in ["darwin-arm64", "linux-x64", "win32-x64", "linux-arm64", "win32-arm64", "darwin-x64"] {
        let manifest = child(target);
        let (platform, arch) = target.split_once('-').unwrap();
        assert_eq!(host_target(platform, arch).unwrap(), target);
        assert_eq!(
            parse(&manifest, target, false).unwrap(),
            ManifestSelection::Native(NativeManifest {
                target: target.to_owned(),
                executable: executable(target).to_owned(),
                sha256: manifest["sha256"].as_str().unwrap().to_owned(),
                helper: Some(HelperManifest {
                    executable: helper(target).to_owned(),
                    sha256: manifest["helper"]["sha256"].as_str().unwrap().to_owned(),
                }),
            }),
            "{target}"
        );
    }
}

// runtime.test.cjs: "a runtime without a desktop helper resolves with an empty environment"
#[test]
fn a_manifest_without_a_desktop_helper_parses_with_no_helper() {
    let mut manifest = child("linux-x64");
    manifest["helper"] = Value::Null;
    let ManifestSelection::Native(parsed) = parse(&manifest, "linux-x64", false).unwrap() else {
        panic!("expected a component manifest");
    };
    assert_eq!(parsed.helper, None);
}

// runtime.test.cjs: "helper paths must match the platform and the digest"
#[test]
fn helper_paths_must_match_the_platform_and_the_digest() {
    let good = child("linux-x64");
    for (executable, sha256) in [
        ("other.exe".to_owned(), good["helper"]["sha256"].as_str().unwrap().to_owned()),
        (helper("darwin-arm64").to_owned(), good["helper"]["sha256"].as_str().unwrap().to_owned()),
        (helper("linux-x64").to_owned(), "x".to_owned()),
        (helper("linux-x64").to_owned(), digest("x").to_uppercase()),
    ] {
        let mut manifest = good.clone();
        manifest["helper"] = json!({ "executable": executable, "sha256": sha256 });
        let error = parse(&manifest, "linux-x64", false).unwrap_err();
        assert!(error.contains("invalid native runtime manifest"), "{executable}: {error}");
    }
    let mut extra = good.clone();
    extra["helper"]["extra"] = json!(1);
    assert!(parse(&extra, "linux-x64", false).is_err());
}

// runtime.test.cjs: "manifest rejects unsupported hosts, schemas, extra keys and mismatched targets"
#[test]
fn manifest_rejects_unsupported_hosts_schemas_extra_keys_and_mismatched_targets() {
    let good = child("linux-x64");
    let compatibility = json!({
        "schemaVersion": 2,
        "target": "linux-x64",
        "nodeVersion": "v24.22.1",
        "playwrightVersion": "1.64.1",
        "node": "node",
        "browserMode": "auto",
        "helper": "helper/adl-linux-atspi-helper",
    });
    let patched = |patch: Value| {
        let mut manifest = good.clone();
        for (key, value) in patch.as_object().unwrap() {
            manifest[key] = value.clone();
        }
        manifest
    };
    for manifest in [
        compatibility.clone(), // the Node runtime is gone: a schema-2 bundle is refused, never launched
        patched(json!({"schemaVersion": 1})),
        patched(json!({"target": "freebsd-x64"})),
        patched(json!({"target": "linux-ia32"})),
        patched(json!({"extra": true})),
        patched(json!({"executable": "node"})),
    ] {
        assert!(parse(&manifest, "linux-x64", false).is_err(), "{manifest}");
    }
    // The schema-2 component is syntactically valid for the old parser but never selected.
    assert_eq!(parse(&compatibility, "linux-x64", false).unwrap_err(), ONLY_NATIVE_RUNTIME);
    // A manifest for another target than the host, and an unsupported host.
    let error = parse_manifest(&good.to_string(), "linux-x64", "darwin", false).unwrap_err();
    assert!(error.contains("invalid native runtime manifest") || error.contains("target mismatch"), "{error}");
    assert!(host_target("freebsd", "x64").unwrap_err().contains("unsupported host platform/arch"));
    assert!(host_target("linux", "ia32").is_err());
    assert!(parse_manifest("{", "linux-x64", "linux", false).unwrap_err().contains("valid JSON"));
}

fn index(targets: Value) -> Value {
    json!({ "schemaVersion": 3, "targets": targets })
}

fn select(manifest: &Value, target: &str) -> Result<ManifestSelection, String> {
    parse(manifest, target, false)
}

// universal-runtime.test.cjs: "universal bundle selects the exact child per host and never falls back to another OS"
// universal-runtime-contract.test.cjs: "same universal bundle selects the exact local runtime on macOS, Windows and Linux"
#[test]
fn universal_index_selects_the_exact_child_per_host_and_never_falls_back_to_another_os() {
    assert_eq!(UNIVERSAL_TARGETS, TARGETS);
    let manifest = index(json!(TARGETS));
    for target in TARGETS {
        assert_eq!(select(&manifest, target).unwrap(), ManifestSelection::Child(target.to_owned()));
    }
    for target in ["linux-arm64", "win32-arm64", "darwin-x64"] {
        let error = select(&manifest, target).unwrap_err();
        assert!(error.contains("not bundled") || error.contains("対応"), "{target}: {error}");
    }
}

// universal-runtime.test.cjs: "index rejects malformed schema, extra keys, duplicate, empty and unknown target names"
// universal-runtime-contract.test.cjs: "missing target, malformed index, traversal names and escaping runtime directories fail closed"
#[test]
fn universal_index_rejects_malformed_schema_extra_keys_duplicate_empty_and_unknown_targets() {
    let bad: Vec<Value> = vec![
        json!({"schemaVersion": 3, "targets": ["linux-x64"], "extra": 1}),
        json!({"schemaVersion": 3, "targets": "linux-x64"}),
        json!({"schemaVersion": 3, "targets": [1]}),
        json!({"schemaVersion": 3, "targets": [""]}),
        json!({"schemaVersion": 3, "targets": ["LINUX-X64"]}),
        json!({"schemaVersion": 3, "targets": ["linux-x64 "]}),
        json!({"schemaVersion": 3, "targets": ["linux-x64", "linux-x64"]}),
        json!({"schemaVersion": 3, "targets": ["linux-x64/"]}),
        json!({"schemaVersion": 3, "targets": ["./linux-x64"]}),
        json!({"schemaVersion": 3, "targets": ["../linux-x64"]}),
        json!({"schemaVersion": 3, "targets": ["linux", "x64"]}),
        json!({"schemaVersion": 3, "targets": ["darwin-x64"]}),
        json!({"schemaVersion": 3}),
        json!({"schemaVersion": 2, "targets": ["linux-x64"]}),
        json!({"targets": ["linux-x64"]}),
        json!(["linux-x64"]),
        // contract file: the host target must be listed
        index(json!(["darwin-arm64"])),
        index(json!([])),
        index(Value::Null),
    ];
    for manifest in bad {
        assert!(select(&manifest, "linux-x64").is_err(), "{manifest}");
    }
    assert!(parse_manifest(r#"{"schemaVersion":3,targets:["linux-x64"]"#, "linux-x64", "linux", false)
        .unwrap_err()
        .contains("valid JSON"));
}

// universal-runtime.test.cjs: "child manifests must stay schema 4, match their directory and keep paths inside the bundle"
#[test]
fn child_manifests_must_stay_schema_4_and_match_their_directory() {
    let good = child("linux-x64");
    assert_eq!(parse(&good, "linux-x64", true).unwrap(), parse(&good, "linux-x64", false).unwrap());
    let patched = |patch: Value| {
        let mut manifest = good.clone();
        for (key, value) in patch.as_object().unwrap() {
            manifest[key] = value.clone();
        }
        manifest
    };
    for patch in [
        json!({"target": "darwin-arm64"}),
        json!({"target": "win32-x64"}),
        json!({"schemaVersion": 3}),
        json!({"schemaVersion": 2}),
        json!({"schemaVersion": 1}),
        json!({"executable": "../agentdesklink"}),
        json!({"executable": "agentdesklink.exe"}),
        json!({"helper": {"executable": "helper/x", "sha256": good["helper"]["sha256"]}}),
    ] {
        assert!(parse(&patched(patch.clone()), "linux-x64", true).is_err(), "{patch}");
    }
    // An index is never accepted as a child manifest.
    assert!(parse(&index(json!(TARGETS)), "linux-x64", true).is_err());
}

// universal-runtime.test.cjs: "a schema 2 Node component is refused in a flat runtime and inside a universal bundle"
#[test]
fn a_schema_2_node_component_is_refused_flat_and_as_a_universal_child() {
    let compatibility = json!({
        "schemaVersion": 2,
        "target": "linux-x64",
        "nodeVersion": "v24.22.1",
        "playwrightVersion": "1.64.1",
        "node": "node",
        "browserMode": "auto",
        "helper": "helper/adl-linux-atspi-helper",
    });
    for as_child in [false, true] {
        assert_eq!(parse(&compatibility, "linux-x64", as_child).unwrap_err(), ONLY_NATIVE_RUNTIME);
    }
}
