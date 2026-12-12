use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn package() -> Value {
    serde_json::from_reader(BufReader::new(
        File::open(root().join("package.json")).unwrap(),
    ))
    .unwrap()
}

#[test]
fn release_files_are_exactly_the_public_payload_allowlist() {
    let package = package();
    let mut files: Vec<_> = package["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    let mut expected = [
        "runtime/**",
        "dist/extension/*.cjs",
        "dist/extension/host-assets.json",
        "config",
        "README.md",
        "README_en.md",
        "LICENSE",
        "release-docs/**/*.md",
        "media",
    ];
    files.sort_unstable();
    expected.sort_unstable();
    assert_eq!(files, expected);
    // The old Node server and its npm dependencies are gone from the package manifest.
    assert!(package.get("bin").is_none());
    assert!(package["dependencies"]
        .as_object()
        .is_none_or(|map| map.is_empty()));
}

/// `package.json` is the extension manifest and nothing else: no npm scripts,
/// no dependencies of any kind, no Node.js engine and no module type. The
/// entry VS Code loads is the one shim.
#[test]
fn package_json_is_only_the_extension_manifest() {
    let package = package();
    let keys: Vec<&str> = package
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for key in [
        "scripts",
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
        "overrides",
        "type",
        "bin",
        "workspaces",
        "packageManager",
    ] {
        assert!(
            !keys.contains(&key),
            "package.json must not have {key:?}: {keys:?}"
        );
    }
    assert_eq!(package["engines"], json!({"vscode": "^1.101.0"}));
    assert_eq!(package["main"], "./dist/extension/extension.cjs");
    assert_eq!(package["activationEvents"], json!(["onStartupFinished"]));
    for key in [
        "name",
        "displayName",
        "description",
        "version",
        "publisher",
        "license",
        "icon",
        "capabilities",
        "contributes",
    ] {
        assert!(keys.contains(&key), "package.json lost {key:?}");
    }
    for stale in ["package-lock.json", ".prettierrc.json", ".prettierignore"] {
        assert!(
            !root().join(stale).exists(),
            "{stale} belongs to the npm tooling that is gone"
        );
    }
}

/// Replaces `contract.test.cjs` "manifest contributes the sidebar, workspace
/// switch and application update settings".
#[test]
fn manifest_contributes_the_sidebar_workspace_switch_and_application_update_settings() {
    let package = package();
    let contributes = &package["contributes"];
    let any = |list: &Value, test: &dyn Fn(&Value) -> bool| {
        list.as_array()
            .is_some_and(|items| items.iter().any(test))
    };
    assert!(any(&contributes["viewsContainers"]["activitybar"], &|item| {
        item["id"] == "agentdesklink"
            && item["icon"]
                .as_str()
                .is_some_and(|icon| root().join(icon).is_file())
    }));
    assert!(any(&contributes["views"]["agentdesklink"], &|item| {
        item["id"] == "agentdesklink.settings" && item["type"] == "webview"
    }));
    assert!(any(&contributes["mcpServerDefinitionProviders"], &|item| {
        item["id"] == "agentdesklink.mcp" && item["label"] == "AgentDeskLink"
    }));
    assert_eq!(package["galleryBanner"]["color"], "#191827");

    let properties = &contributes["configuration"]["properties"];
    let setting = |key: &str| &properties[format!("agentdesklink.{key}").as_str()];
    assert_eq!(setting("enabled")["default"], true);
    assert_eq!(setting("enabled")["scope"], "window");
    for key in [
        "allowAllOperations",
        "allowPhysicalInput",
        "allowUnredactedImages",
        "allowLoopback",
        "allowPrivateNetwork",
        "allowPersonalData",
    ] {
        assert_eq!(
            setting(key)["default"],
            json!(key != "allowPersonalData"),
            "{key}"
        );
        assert_eq!(setting(key)["scope"], "window", "{key}");
    }
    assert_eq!(setting("browserOrigins")["default"], json!([]));
    assert_eq!(setting("browserResourceOrigins")["default"], json!([]));
    assert_eq!(setting("browserResourceOrigins")["scope"], "window");
    assert_eq!(setting("sessionIdleMinutes")["default"], 15);
    assert_eq!(setting("sessionIdleMinutes")["scope"], "window");
    assert_eq!(setting("sessionIdleMinutes")["minimum"], 1);
    assert_eq!(setting("sessionIdleMinutes")["maximum"], 60);
    assert_eq!(setting("browserHeadless")["default"], true);
    assert_eq!(setting("browserHeadless")["scope"], "window");
    assert_eq!(setting("browserProxyServer")["default"], "");
    assert_eq!(setting("browserProxyServer")["scope"], "window");
    for key in ["desktopAppId", "desktopAppPath"] {
        assert_eq!(setting(key)["default"], "", "{key}");
    }
    for key in ["autoUpdate", "checkForUpdates"] {
        assert_eq!(setting(key)["scope"], "application", "{key}");
    }
    assert!(
        setting("updateManifestUrl").is_null(),
        "the update source is fixed to GitHub"
    );
    // Every contributed setting is in the product's own namespace: the shim
    // builds its snapshot from this list and refuses any other key.
    for name in properties.as_object().unwrap().keys() {
        assert!(name.starts_with("agentdesklink."), "{name}");
    }

    let css = fs::read_to_string(root().join("media/settings.css"))
        .unwrap()
        .to_lowercase();
    for colour in ["#ff6b1a", "#c6a7e8", "#4057d6", "#191827", "#f2eef5"] {
        assert!(css.contains(colour), "media/settings.css lost {colour}");
    }
    assert!(css.contains("--vscode-foreground"));
    assert!(css.contains("--vscode-focusborder"));
    // The packager writes its own file list; an ignore file would be a second one.
    assert!(!root().join(".vscodeignore").exists());
}
