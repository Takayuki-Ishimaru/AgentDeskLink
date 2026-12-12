use super::*;

#[test]
fn default_windows_order_and_explicit_edge_order_are_distinct() {
    let roots = ["pf64", "pf86", "local"].map(|path| Some(PathBuf::from(path)));
    let automatic = windows_candidates(roots.clone(), true);
    let explicit = windows_candidates(roots, false);
    assert_eq!(
        automatic[0].1,
        Path::new("pf64").join("Google/Chrome/Application/chrome.exe")
    );
    assert_eq!(
        automatic[1].1,
        Path::new("pf64").join("Microsoft/Edge/Application/msedge.exe")
    );
    assert_eq!(
        automatic[2].1,
        Path::new("pf86").join("Google/Chrome/Application/chrome.exe")
    );
    assert_eq!(
        explicit[3].1,
        Path::new("pf86").join("Microsoft/Edge/Application/msedge.exe")
    );
}

#[test]
fn mac_inventory_adds_user_installations_and_default_linux_keeps_order() {
    let system = mac_candidates(None);
    assert_eq!(system.len(), 3);
    assert_eq!(system[0].0.names().0, "chrome");
    let both = mac_candidates(Some(Path::new("fixture-user")));
    assert_eq!(both.len(), 6);
    assert_eq!(both[4].0.names().0, "chromium");
    assert_eq!(
        both[5].1,
        Path::new("fixture-user/Applications/Chromium.app/Contents/MacOS/Chromium")
    );

    let defaults = linux_candidates(true);
    assert_eq!(defaults[0].1, Path::new("/usr/bin/chromium"));
    assert_eq!(defaults[2].1, Path::new("/usr/bin/google-chrome"));
}

#[test]
fn bounded_browser_version_metadata_is_advisory() {
    assert!(version_tuple("130.1.2.4") > version_tuple("99.500.100.0"));
    for invalid in ["9.1", "130.0.0.1-beta", "+1.2.3.4", "4294967296.1.2.3"] {
        assert!(version_tuple(invalid).is_none());
    }
    assert_eq!(
        version_in_plist("<key>CFBundleShortVersionString</key>\n<string>130.0.1</string>")
            .as_deref(),
        Some("130.0.1")
    );
    assert!(version_in_plist("<key>CFBundleVersion</key><string>999.0.1</string>").is_none());
}

#[test]
fn snap_hints_identify_launchers_without_running_a_command() {
    assert!(snap_launcher(b"#!/bin/sh\nexec /usr/bin/SNAP run chromium"));
    assert!(!snap_launcher(b"binary content that contains snap"));
    assert!(!snap_launcher(b"#!/bin/sh\nexec snapdragon"));
}

#[test]
fn selection_requires_a_usable_id_and_keeps_inventory_ties() {
    let fixture = tempfile::tempdir().unwrap();
    let installed_file = fixture.path().join("first");
    let later_file = fixture.path().join("second");
    let empty_file = fixture.path().join("empty");
    for file in [&installed_file, &later_file, &empty_file] {
        fs::write(
            file,
            if file == &empty_file {
                ""
            } else {
                "browser fixture; never executed"
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let probed = installed(vec![
        (Browser::Edge, empty_file),
        (Browser::Edge, installed_file.clone()),
        (Browser::Edge, installed_file.clone()),
        (Browser::Edge, later_file),
    ]);
    assert_eq!(probed.len(), 2);
    assert_eq!(
        select(&probed, Some("msedge")).unwrap().executable_path,
        installed_file.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(select(&probed, installed_file.to_str()).is_none());
    assert!(select(&probed, None).is_none());
}

#[cfg(unix)]
#[test]
fn only_executable_files_are_listed_and_symlink_aliases_are_deduplicated() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = tempfile::tempdir().unwrap();
    let regular = fixture.path().join("regular");
    let executable = fixture.path().join("executable");
    let alias = fixture.path().join("alias");
    fs::write(&regular, b"not executable").unwrap();
    fs::set_permissions(&regular, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&executable, b"fixture; never executed").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&executable, &alias).unwrap();
    let probed = installed(vec![
        (Browser::Chrome, regular),
        (Browser::Chrome, executable.clone()),
        (Browser::Chrome, alias),
    ]);
    assert_eq!(probed.len(), 1);
    assert_eq!(
        Path::new(&probed[0].executable_path),
        executable.canonicalize().unwrap()
    );
}

#[test]
fn native_readiness_rejects_incompatible_runtime_settings_before_listing() {
    for runtime in [
        r#"{"browserProxyServer":"https://proxy.example/path"}"#,
        r#"{"browserProxyServer":"https://user:secret@proxy.example"}"#,
    ] {
        assert_eq!(
            find(None, Some(runtime)).unwrap_err(),
            "invalid native browser proxy settings"
        );
        assert!(
            discover(None, Some(runtime))
                .unwrap_err()
                .contains("Invalid browser proxy settings"),
            "the user sees the bilingual message"
        );
    }
}

#[test]
fn native_readiness_accepts_visible_mode_with_a_configured_proxy() {
    assert!(
        find(
            None,
            Some(r#"{"browserHeadless":false,"browserProxyServer":"https://proxy.example","browserProxyConnectByHostname":true}"#),
        )
        .is_ok()
    );
}

// The two tests below were the tests of the retired `--host-browser` command
// line (`tests/browser_host.rs`).

#[test]
fn real_native_discovery_accepts_desktop_only_and_rejects_invalid_settings() {
    // The machine's own browsers: whatever is installed, an unknown choice
    // selects nothing and is not an error.
    let result = discover(Some("not-an-installed-browser"), None).unwrap();
    assert_eq!(result.selected, None);
    let visible = r#"{"browserHeadless":false,"browserProxyServer":"https://proxy.example"}"#;
    assert!(discover(None, Some(visible)).is_ok());
    let incompatible = r#"{"browserProxyServer":"https://proxy.example/forbidden"}"#;
    assert!(
        discover(None, Some(incompatible))
            .unwrap_err()
            .contains("Invalid browser proxy settings")
    );
}

#[cfg(windows)]
#[test]
fn windows_native_discovery_reads_version_and_edge_tie_without_launching() {
    let fixture = tempfile::tempdir().unwrap();
    let pf86 = fixture.path().join("pf86");
    let local = fixture.path().join("local");
    let edge = |root: &Path| root.join("Microsoft/Edge/Application/msedge.exe");
    for root in [&pf86, &local] {
        let file = edge(root);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"not a PE; must not be run for discovery").unwrap();
    }
    fs::create_dir_all(edge(&pf86).with_file_name("99.25.99.1")).unwrap();
    fs::create_dir_all(edge(&pf86).with_file_name("130.0.4.9")).unwrap();
    fs::write(
        edge(&pf86).with_file_name("999.0.0.1"),
        b"not a version directory",
    )
    .unwrap();
    let found = installed(windows_candidates(
        [None, Some(pf86.clone()), Some(local.clone())],
        false,
    ));
    for expected in [edge(&pf86), edge(&local)].map(|file| file.canonicalize().unwrap()) {
        assert!(
            found
                .iter()
                .any(|browser| browser.executable_path == expected.to_str().unwrap()),
            "{found:?}"
        );
    }
    let selected = select(&found, Some("msedge")).expect("the first Edge is selected");
    assert_eq!(selected.id, "msedge");
    assert_eq!(selected.version.as_deref(), Some("130.0.4.9"));
    assert_eq!(
        selected.executable_path,
        edge(&pf86).canonicalize().unwrap().to_str().unwrap()
    );
}
