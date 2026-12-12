use std::fs;
use std::path::Path;
use std::process::Command;

fn verify(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_native-vsix"))
        .arg("verify")
        .args(args)
        .env("PATH", "")
        .output()
        .unwrap()
}

fn project(root: &Path, version: &str) {
    fs::write(
        root.join("package.json"),
        format!("{{\"name\":\"agentdesklink\",\"version\":\"{version}\"}}"),
    )
    .unwrap();
}

#[test]
fn missing_input_reports_usage_without_reading_the_filesystem() {
    for args in [
        vec![],
        vec!["--target", "linux-x64"],
        vec!["--universal"],
        vec!["--universal", "--project"],
    ] {
        let result = verify(&args);
        assert_eq!(result.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("Usage:"));
    }
}

#[test]
fn default_component_path_names_the_exact_archive_when_absent() {
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "9.9.9");
    let result = verify(&[
        "--project",
        root.path().to_str().unwrap(),
        "--target",
        "linux-x64",
    ]);
    assert!(!result.status.success());
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(
        text.contains(
            &root
                .path()
                .join("artifacts")
                .join("agentdesklink-linux-x64-9.9.9-native.vsix")
                .display()
                .to_string()
        ),
        "{text}"
    );
}

#[test]
fn default_component_path_follows_the_requested_target() {
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "1.2.3-beta.4");
    let result = verify(&[
        "--project",
        root.path().to_str().unwrap(),
        "--target",
        "darwin-arm64",
        "--version",
        "1.2.3-beta.4",
    ]);
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(
        text.contains("agentdesklink-darwin-arm64-1.2.3-beta.4-native.vsix"),
        "{text}"
    );
}

#[test]
fn defaults_to_the_host_target_and_rejects_version_paths() {
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "9.9.9");
    let path = root.path().to_str().unwrap();
    if let Some(host) = native_vsix::Target::host() {
        let result = verify(&["--project", path]);
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains(&format!("agentdesklink-{}-9.9.9-native.vsix", host.name()))
        );
    }
    let invalid = verify(&[
        "--project",
        path,
        "--target",
        "linux-x64",
        "--version",
        "../escape",
    ]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Usage:"));
    project(root.path(), "../escape");
    let inferred = verify(&["--project", path, "--target", "linux-x64"]);
    assert!(!inferred.status.success());
    assert!(String::from_utf8_lossy(&inferred.stderr).contains("invalid package version"));
}

#[test]
fn explicit_path_takes_precedence_over_the_default_archive() {
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "9.9.9");
    let explicit = root.path().join("explicit-component.vsix");
    fs::write(&explicit, b"not a zip archive").unwrap();
    let result = verify(&[
        explicit.to_str().unwrap(),
        "--project",
        root.path().to_str().unwrap(),
        "--target",
        "linux-x64",
    ]);
    assert!(!result.status.success());
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(text.contains("explicit-component.vsix"), "{text}");
    assert!(
        !text.contains("agentdesklink-linux-x64-9.9.9-native.vsix"),
        "{text}"
    );
}

#[test]
fn false_archive_at_the_default_path_reports_the_exact_archive() {
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "0.0.7");
    let artifacts = root.path().join("artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    fs::write(
        artifacts.join("agentdesklink-linux-x64-0.0.7-native.vsix"),
        b"not a zip archive",
    )
    .unwrap();
    let result = verify(&[
        "--project",
        root.path().to_str().unwrap(),
        "--target",
        "linux-x64",
    ]);
    assert!(!result.status.success());
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(
        text.contains("agentdesklink-linux-x64-0.0.7-native.vsix"),
        "{text}"
    );
}

#[test]
fn universal_default_is_rejected_as_unimplemented() {
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "4.5.6");
    let result = verify(&[
        "--universal",
        "--project",
        root.path().to_str().unwrap(),
        "--version",
        "4.5.6",
    ]);
    assert!(!result.status.success());
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(
        text.contains("universal archive verification is not implemented"),
        "{text}"
    );
    assert!(!text.contains("agentdesklink-4.5.6-native.vsix"), "{text}");
    let explicit = verify(&["fake.vsix", "--universal"]);
    assert!(
        String::from_utf8_lossy(&explicit.stderr)
            .contains("universal archive verification is not implemented")
    );
}
