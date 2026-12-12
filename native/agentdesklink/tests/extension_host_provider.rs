//! The MCP definition provider of `agentdesklink --host-extension`, exercised
//! on the real binary through the wire (`docs/EXTENSION_HOST_PROTOCOL.md`).
//!
//! Each test builds an extension directory whose `runtime/` holds this very
//! binary (a hard link, or a copy where links are not possible) with a
//! manifest that names its digest, so the sidecar's self-verification runs
//! for real. The tests replace the provider tests of
//! `tests/extension/contract.test.cjs`; each one names the old test it
//! replaces. Cases that need to stop a computation half way are unit tests in
//! `src/extension_host/provider/tests.rs`.

#[path = "support/vscode_peer.rs"]
mod vscode_peer;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        OnceLock,
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};
use vscode_peer::{Message, Options, Shim, VsCodePeer};

const DEFAULTS_STATE: &str = "agentdesklink.permissionDefaults.v011";
const SETTINGS: [&str; 23] = [
    "enabled",
    "syncClients",
    "autoUpdate",
    "checkForUpdates",
    "sessionIdleMinutes",
    "browserHeadless",
    "browserProxyServer",
    "browserProxyConnectByHostname",
    "operationMode",
    "browserOrigins",
    "browserResourceOrigins",
    "allowPersonalData",
    "desktopAppId",
    "desktopAppPath",
    "allowAllOperations",
    "allowPhysicalInput",
    "allowUnredactedImages",
    "allowLoopback",
    "allowPrivateNetwork",
    "allowAllBrowserOrigins",
    "allowAllApplications",
    "consequentialAllowLabels",
    "consequentialDenyLabels",
];

fn sidecar() -> PathBuf {
    std::env::var_os("ADL_NATIVE_TEST_SERVER")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into())
        .into()
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sidecar_digest() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| {
        let bytes = fs::read(sidecar()).expect("the sidecar binary is readable");
        assert!(
            bytes.len() <= 128 * 1024 * 1024,
            "the sidecar binary is larger than the 128 MiB a bundled runtime may have; \
             build the tests without debug information (CARGO_PROFILE_DEV_DEBUG=0)"
        );
        sha256(&bytes)
    })
}

/// `<platform>-<arch>` of this build in VS Code's naming.
fn target() -> String {
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{platform}-{arch}")
}

const PROGRAM: &str = if cfg!(windows) {
    "agentdesklink.exe"
} else {
    "agentdesklink"
};
const HELPER: &str = if cfg!(windows) {
    "helper/adl-windows-uia-helper.exe"
} else if cfg!(target_os = "macos") {
    "helper/adl-macos-ax-helper"
} else {
    "helper/adl-linux-atspi-helper"
};
const HELPER_BYTES: &[u8] = b"desktop helper fixture";

/// An installed extension: `runtime/` with this binary, and the global
/// storage directory of the installation.
struct Extension {
    root: tempfile::TempDir,
    storage: tempfile::TempDir,
}

impl Extension {
    fn new(helper: bool) -> Self {
        let extension = Self::without_runtime();
        let runtime = extension.runtime();
        fs::create_dir_all(runtime.join("helper")).unwrap();
        let program = runtime.join(PROGRAM);
        if fs::hard_link(sidecar(), &program).is_err() {
            fs::copy(sidecar(), &program).expect("the sidecar can be copied into the bundle");
        }
        if helper {
            fs::write(extension.helper(), HELPER_BYTES).unwrap();
            executable(&extension.helper());
        }
        extension.write_manifest(&json!({
            "schemaVersion": 4,
            "target": target(),
            "executable": PROGRAM,
            "sha256": sidecar_digest(),
            "helper": if helper {
                json!({"executable": HELPER, "sha256": sha256(HELPER_BYTES)})
            } else {
                Value::Null
            },
        }));
        extension
    }

    fn without_runtime() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            storage: tempfile::tempdir().unwrap(),
        }
    }

    fn runtime(&self) -> PathBuf {
        self.root.path().join("runtime")
    }

    fn program(&self) -> PathBuf {
        self.runtime().join(PROGRAM)
    }

    fn helper(&self) -> PathBuf {
        HELPER
            .split('/')
            .fold(self.runtime(), |path, part| path.join(part))
    }

    fn manifest(&self) -> Value {
        serde_json::from_slice(&fs::read(self.runtime().join("manifest.json")).unwrap()).unwrap()
    }

    fn write_manifest(&self, manifest: &Value) {
        fs::write(self.runtime().join("manifest.json"), manifest.to_string()).unwrap();
    }

    fn storage(&self) -> PathBuf {
        self.storage.path().canonicalize().unwrap()
    }

    fn control(&self) -> PathBuf {
        self.storage().join("operations.json")
    }

    /// The operation control file as it is stored. Another process may be
    /// replacing it at this moment, so a failed read is tried again.
    fn control_state(&self) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = fs::read(self.control())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            match state {
                Some(state) => return state,
                None => assert!(Instant::now() < deadline, "the control file is readable"),
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A window of this installation. `profile` is the workspace's
    /// default-value profile memento (`None` for a workspace opened for the
    /// first time).
    fn options(&self, profile: Option<&str>, settings: &[(&str, Value)]) -> Options {
        let mut shim = Shim::default();
        // The shim default is a fresh installation; the tests choose theirs.
        shim.global_state.clear();
        shim.workspace_state.clear();
        for key in SETTINGS {
            shim.declare(key, Value::Null);
        }
        for (key, value) in settings {
            shim.config.get_mut(*key).unwrap().workspace = Some(value.clone());
        }
        if let Some(profile) = profile {
            shim.global_state
                .insert(DEFAULTS_STATE.into(), json!("fresh"));
            shim.workspace_state
                .insert(DEFAULTS_STATE.into(), json!(profile));
        }
        Options {
            extension_path: self.root.path().to_string_lossy().into_owned(),
            global_storage_path: self.storage().to_string_lossy().into_owned(),
            shim,
            ..Options::default()
        }
    }

    /// A trusted window with one folder and the old restrictive defaults.
    fn window(&self, settings: &[(&str, Value)]) -> VsCodePeer {
        VsCodePeer::start(self.options(Some("legacy"), settings))
    }
}

fn executable(_file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(_file, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

const ENABLED: (&str, Value) = ("enabled", Value::Bool(true));

/// The user changes a workspace setting.
fn set(peer: &mut VsCodePeer, key: &str, value: Value) {
    peer.shim.config.get_mut(key).unwrap().workspace = Some(value);
    peer.host_changed("config", &[key]);
}

/// `mcp.provide` for the shim's current `seq`; the answer as the shim would
/// use it (definitions for another `seq` are discarded).
fn provide(peer: &mut VsCodePeer) -> Vec<Value> {
    let seq = peer.shim.seq;
    let answer = peer
        .call("mcp.provide", json!({"seq": seq}))
        .expect("mcp.provide answers");
    let definitions = answer["definitions"]
        .as_array()
        .expect("definitions")
        .clone();
    if answer["seq"] == seq {
        definitions
    } else {
        Vec::new()
    }
}

fn one(peer: &mut VsCodePeer) -> Value {
    let mut definitions = provide(peer);
    assert_eq!(
        definitions.len(),
        1,
        "no definition; log: {:?}; stderr: {}",
        logs(peer),
        peer.stderr()
    );
    definitions.remove(0)
}

/// The definition once the window has caught up with a change that another
/// process made to the control file (its watcher runs every 100 ms).
fn settled(peer: &mut VsCodePeer) -> Value {
    let deadline = Instant::now() + vscode_peer::WAIT;
    loop {
        if let Some(definition) = provide(peer).pop() {
            return definition;
        }
        assert!(Instant::now() < deadline, "log: {:?}", logs(peer));
        thread::sleep(Duration::from_millis(50));
    }
}

fn logs(peer: &VsCodePeer) -> Vec<String> {
    peer.shim
        .seen
        .iter()
        .filter(|(method, _)| method == "log")
        .map(|(_, params)| params["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn grants(definition: &Value) -> Value {
    serde_json::from_str(definition["env"]["ADL_MCP_PERMISSIONS"].as_str().unwrap()).unwrap()
}

fn command(peer: &mut VsCodePeer, id: &str) {
    assert_eq!(
        peer.call("command.run", json!({"id": id})),
        Ok(Value::Null),
        "{id}"
    );
}

/// Discards what the sidecar has sent so far, so that the next wait sees
/// only what happens from now on.
fn quiet(peer: &mut VsCodePeer) {
    while let Some(message) = peer.next(Duration::from_millis(300)) {
        if let Message::Request { id, method, params } = message {
            let (reply, _) = peer.shim.apply(&method, &params);
            if let vscode_peer::Reply::Result(result) = reply {
                peer.respond(id, result);
            }
        }
    }
}

// Replaces contract.test.cjs: "MCP is opt-in and absent in empty and untrusted
// windows" and "disabled, untrusted and empty windows never touch the runtime
// bundle".
#[test]
fn disabled_untrusted_and_folderless_windows_get_no_definition_and_the_runtime_is_not_touched() {
    // There is no bundle at all: touching it would be reported.
    for case in ["disabled", "untrusted", "no folder"] {
        let extension = Extension::without_runtime();
        let mut options = extension.options(Some("legacy"), &[]);
        match case {
            "disabled" => {}
            "untrusted" => {
                options.shim.config.get_mut("enabled").unwrap().workspace = Some(json!(true));
                options.shim.trusted = false;
            }
            _ => {
                options.shim.config.get_mut("enabled").unwrap().workspace = Some(json!(true));
                options.shim.folders.clear();
            }
        }
        let mut peer = VsCodePeer::start(options);
        for _ in 0..2 {
            let seq = peer.shim.seq;
            let answer = peer.call("mcp.provide", json!({"seq": seq})).unwrap();
            assert_eq!(answer, json!({"seq": seq, "definitions": []}), "{case}");
        }
        assert!(
            !logs(&peer)
                .iter()
                .any(|line| line.contains("Bundled runtime") || line.contains("failed_stage")),
            "{case}: the bundle was touched: {:?}",
            logs(&peer)
        );

        // The same window once MCP may run: now the missing bundle matters.
        peer.shim.config.get_mut("enabled").unwrap().workspace = Some(json!(true));
        peer.host_changed("config", &["enabled"]);
        if !peer.shim.trusted {
            peer.shim.trusted = true;
            peer.host_changed("trust", &[]);
        }
        if peer.shim.folders.is_empty() {
            peer.shim.folders = vec![("file:///workspace".into(), "/workspace".into())];
            peer.host_changed("folders", &[]);
        }
        assert!(provide(&mut peer).is_empty(), "{case}");
        let log = logs(&peer);
        assert!(
            log.iter()
                .any(|line| line.contains("startup failed_stage=runtime_resolution")),
            "{case}: {log:?}"
        );
        assert!(
            log.iter().any(|line| line.contains("Bundled runtime")),
            "{case}: {log:?}"
        );
    }
}

// Replaces contract.test.cjs: "the extension publishes the trusted Rust server
// without a Node runtime or browser installer", "an explicit restricted
// profile starts the bundled Rust server and preserves its deny permissions",
// "provider versions stay stable across reads and change only when MCP
// settings refresh" and the first half of "concurrent provider calls coalesce
// and cancellation or races during async setup publish nothing".
#[test]
fn a_verified_bundle_is_published_and_concurrent_requests_get_one_definition() {
    let extension = Extension::new(true);
    let mut peer = extension.window(&[ENABLED]);
    // Two requests before either is answered.
    let seq = peer.shim.seq;
    let first = peer.request("mcp.provide", json!({"seq": seq}));
    let second = peer.request("mcp.provide", json!({"seq": seq}));
    let first = peer.response(first).unwrap();
    let second = peer.response(second).unwrap();
    assert_eq!(first, second);
    assert_eq!(first["seq"], seq);
    let definitions = first["definitions"].as_array().unwrap();
    assert_eq!(definitions.len(), 1, "log: {:?}", logs(&peer));
    let definition = &definitions[0];

    assert_eq!(definition["label"], "agentdesklink");
    assert_eq!(
        definition["command"],
        json!(extension.program().to_string_lossy())
    );
    assert_eq!(definition["args"], json!([]));
    assert_eq!(definition["cwdFolder"], "file:///workspace");
    let env = definition["env"].as_object().unwrap();
    assert_eq!(env["ADL_NATIVE_BROWSER_JAVASCRIPT"], "1");
    for key in [
        "ADL_APPROVAL_URL",
        "ADL_APPROVAL_TOKEN",
        "ADL_APPROVAL_EPOCH",
    ] {
        assert_eq!(env[key], Value::Null, "{key} is unset for the server");
    }
    assert!(!env.contains_key("PLAYWRIGHT_BROWSERS_PATH"));
    assert_eq!(
        env["ADL_OPERATION_CONTROL"],
        json!(extension.control().to_string_lossy())
    );
    assert_eq!(
        extension.control_state(),
        json!({"epoch": env["ADL_OPERATION_EPOCH"], "stopped": false})
    );
    assert_eq!(
        grants(definition),
        json!({
            "browserOrigins": [], "browserResourceOrigins": [], "allowPersonalData": false,
            "desktopAppId": "", "desktopAppPath": "", "allowAllOperations": false,
            "operationMode": "read_only", "allowPhysicalInput": false,
            "allowUnredactedImages": false, "allowLoopback": false,
            "allowPrivateNetwork": false, "allowAllBrowserOrigins": false,
            "allowAllApplications": false,
        })
    );
    let version = definition["version"].as_str().unwrap();
    let (extension_version, fingerprint) = version.split_once('+').unwrap();
    assert_eq!(extension_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(fingerprint.len(), 16);

    // The bundle was verified once, for all requests.
    let verified = logs(&peer)
        .iter()
        .filter(|line| line.contains("startup runtime_resolution_ms="))
        .count();
    assert_eq!(verified, 1);

    // Reads are stable; a setting outside the policy keeps the version.
    assert_eq!(&one(&mut peer), definition);
    set(&mut peer, "autoUpdate", json!(false));
    assert_eq!(one(&mut peer)["version"], definition["version"]);
    // A policy setting renews the epoch and the version.
    set(&mut peer, "allowLoopback", json!(true));
    let changed = one(&mut peer);
    assert_ne!(changed["version"], definition["version"]);
    assert_ne!(
        changed["env"]["ADL_OPERATION_EPOCH"],
        env["ADL_OPERATION_EPOCH"]
    );
    assert_eq!(grants(&changed)["allowLoopback"], true);
    // Disabling withdraws the definition.
    set(&mut peer, "enabled", json!(false));
    peer.expect_notification("mcp.changed");
    assert!(provide(&mut peer).is_empty());
}

// Replaces contract.test.cjs: "concurrent provider calls coalesce and
// cancellation or races during async setup publish nothing" (cancellation).
#[test]
fn a_cancelled_request_is_answered_cancelled_and_the_next_one_gets_the_definition() {
    let extension = Extension::new(true);
    // A first activation: the sidecar stores the profile before anything
    // else, and nothing is published until the shim has answered. The shim
    // does not read yet, so the request below is still waiting when the
    // cancellation arrives.
    let mut peer = VsCodePeer::spawn(extension.options(None, &[ENABLED]));
    let initialize = peer.request("initialize", peer.initialize_params());
    let cancelled = peer.request("mcp.provide", json!({"seq": 1}));
    peer.cancel(cancelled);
    assert!(peer.response(initialize).is_ok());
    let error = peer.response(cancelled).unwrap_err();
    assert_eq!(error["code"], "cancelled");
    // The stored settings mark an older installation, so MCP is on only
    // because it was enabled explicitly; the definition is published now.
    let definition = one(&mut peer);
    assert_eq!(grants(&definition)["operationMode"], "read_only");
    assert_eq!(peer.responses[&cancelled], 1, "exactly one answer");
}

// New with the sidecar (design 2.3): `seq` decides whether an answer may be
// used. Replaces the `current()` half of contract.test.cjs: "concurrent
// provider calls coalesce and cancellation or races during async setup
// publish nothing" (disabled during the setup).
#[test]
fn nothing_is_published_for_settings_that_changed_while_it_was_computed() {
    let extension = Extension::new(true);
    let mut peer = VsCodePeer::spawn(extension.options(None, &[ENABLED]));
    let initialize = peer.request("initialize", peer.initialize_params());
    // The request is sent for seq 1; the user disables MCP before the
    // sidecar can answer (it is waiting for the shim, which has not read).
    let stale = peer.request("mcp.provide", json!({"seq": 1}));
    set(&mut peer, "enabled", json!(false));
    assert!(peer.response(initialize).is_ok());
    let answer = peer.response(stale).unwrap();
    assert_eq!(answer["definitions"], json!([]));
    assert!(answer["seq"].as_u64().unwrap() <= peer.shim.seq);
    peer.expect_notification("mcp.changed");

    // Enabled again: the answer names the current seq and is used.
    set(&mut peer, "enabled", json!(true));
    let seq = peer.shim.seq;
    let answer = peer.call("mcp.provide", json!({"seq": seq})).unwrap();
    assert_eq!(answer["seq"], seq);
    assert_eq!(answer["definitions"].as_array().unwrap().len(), 1);
    let version = answer["definitions"][0]["version"].clone();

    // A request that was sent before a change which does not touch the
    // policy: the answer is valid for, and names, the newer seq.
    quiet(&mut peer);
    set(&mut peer, "checkForUpdates", json!(false));
    peer.expect_notification("mcp.changed");
    let answer = peer.call("mcp.provide", json!({"seq": seq})).unwrap();
    assert_eq!(answer["seq"], seq + 1);
    assert_eq!(answer["definitions"][0]["version"], version);

    // The sidecar never answers for a seq it has not seen.
    let ahead = peer.call("mcp.provide", json!({"seq": seq + 5})).unwrap();
    assert_eq!(ahead, json!({"seq": seq + 1, "definitions": []}));
}

// Replaces contract.test.cjs: "a missing or incomplete runtime, an unsupported
// platform and a Node bundle fail closed", runtime.test.cjs: "schema-4 runtime
// for <target> resolves its executable and desktop helper by digest" (the two
// checksum failures) and rust-core.test.cjs: "the host-specific Rust core
// resolves universal runtime and corrupt bytes fail closed".
#[test]
fn every_self_verification_failure_withholds_the_definition() {
    type Damage = fn(&Extension);
    let cases: [(&str, Damage, &str); 10] = [
        (
            "no manifest",
            |e| fs::remove_file(e.runtime().join("manifest.json")).unwrap(),
            "manifest.json",
        ),
        (
            "a manifest that is not JSON",
            |e| fs::write(e.runtime().join("manifest.json"), "{").unwrap(),
            "valid JSON",
        ),
        (
            "a manifest of the retired Node runtime",
            |e| {
                let mut manifest = e.manifest();
                manifest["schemaVersion"] = json!(2);
                e.write_manifest(&manifest);
            },
            "Bundled runtime",
        ),
        (
            "the target constant: a manifest for another architecture",
            |e| {
                let mut manifest = e.manifest();
                let other = if target().ends_with("x64") {
                    target().replace("x64", "arm64")
                } else {
                    target().replace("arm64", "x64")
                };
                manifest["target"] = json!(other);
                e.write_manifest(&manifest);
            },
            "target mismatch",
        ),
        (
            "the target constant: an unknown target",
            |e| {
                let mut manifest = e.manifest();
                manifest["target"] = json!("linux-ia32");
                e.write_manifest(&manifest);
            },
            "target mismatch",
        ),
        (
            "SHA-256 of self: the bundled executable differs from the manifest",
            |e| {
                let mut manifest = e.manifest();
                manifest["sha256"] = json!("0".repeat(64));
                e.write_manifest(&manifest);
            },
            "native executable checksum mismatch",
        ),
        (
            "SHA-256 of self: the running executable is not the bundled one",
            |e| {
                fs::remove_file(e.program()).unwrap();
                fs::write(e.program(), b"another program").unwrap();
                executable(&e.program());
                let mut manifest = e.manifest();
                manifest["sha256"] = json!(sha256(b"another program"));
                e.write_manifest(&manifest);
            },
            "not the bundled runtime",
        ),
        (
            "SHA-256 of the helper",
            |e| fs::write(e.helper(), b"tampered helper").unwrap(),
            "native desktop helper checksum mismatch",
        ),
        (
            "the helper is missing",
            |e| fs::remove_file(e.helper()).unwrap(),
            "missing",
        ),
        (
            "a path that leaves the runtime directory",
            |e| {
                let mut manifest = e.manifest();
                manifest["executable"] = json!(format!("../{PROGRAM}"));
                e.write_manifest(&manifest);
            },
            "invalid native runtime manifest",
        ),
    ];
    for (name, damage, reason) in cases {
        let extension = Extension::new(true);
        damage(&extension);
        let mut peer = extension.window(&[ENABLED]);
        assert!(provide(&mut peer).is_empty(), "{name}");
        let log = logs(&peer);
        assert!(
            log.iter()
                .any(|line| line.contains("startup failed_stage=runtime_resolution")),
            "{name}: {log:?}"
        );
        assert!(
            log.iter()
                .any(|line| line.contains("Bundled runtime") && line.contains(reason)),
            "{name}: expected {reason:?} in {log:?}"
        );
        // It stays withheld: nothing but a new verification can change it.
        assert!(provide(&mut peer).is_empty(), "{name}");
    }
    // The same fixture without damage is published.
    let extension = Extension::new(true);
    one(&mut extension.window(&[ENABLED]));
}

// Replaces contract.test.cjs: "native VSIX passes its verified desktop helper
// while excluding the editor from approval" (the helper), runtime.test.cjs:
// "schema-4 runtime for <target> resolves its executable and desktop helper by
// digest" and "a runtime without a desktop helper resolves with an empty
// environment".
#[test]
fn the_helper_is_published_with_its_digest_and_only_when_the_bundle_has_one() {
    let extension = Extension::new(true);
    let definition = one(&mut extension.window(&[ENABLED]));
    assert_eq!(
        definition["env"]["ADL_BUNDLED_HELPER_PATH"],
        json!(extension.helper().to_string_lossy())
    );
    assert_eq!(
        definition["env"]["ADL_BUNDLED_HELPER_SHA256"],
        json!(sha256(HELPER_BYTES))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Execute bits lost in packaging are restored for the bundled files.
        let stripped = Extension::new(true);
        fs::set_permissions(stripped.helper(), fs::Permissions::from_mode(0o644)).unwrap();
        one(&mut stripped.window(&[ENABLED]));
        let mode = fs::metadata(stripped.helper())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    let bare = Extension::new(false);
    let definition = one(&mut bare.window(&[ENABLED]));
    assert_eq!(definition["env"]["ADL_BUNDLED_HELPER_PATH"], Value::Null);
    assert_eq!(definition["env"]["ADL_BUNDLED_HELPER_SHA256"], Value::Null);
}

// Replaces contract.test.cjs: "stop command and sidebar revoke definitions and
// explicit resume creates a fresh generation", "the native extension uses
// Rust control files for activation, stop, restart, and pending permission
// changes" (activation, stop, resume, the watcher) and "stop stays available
// in untrusted and empty windows and ignores removed UI messages".
#[test]
fn emergency_stop_and_resume_change_the_epoch() {
    let extension = Extension::new(true);
    let mut peer = extension.window(&[ENABLED]);
    let before = one(&mut peer);
    let first = before["env"]["ADL_OPERATION_EPOCH"].clone();
    assert_eq!(
        extension.control_state(),
        json!({"epoch": first, "stopped": false})
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(extension.control())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    quiet(&mut peer);
    command(&mut peer, "agentdesklink.emergencyStop");
    peer.expect_notification("mcp.changed");
    let stopped = extension.control_state();
    assert_eq!(stopped["stopped"], true);
    assert_ne!(stopped["epoch"], first);
    assert!(provide(&mut peer).is_empty());
    assert!(
        logs(&peer)
            .iter()
            .any(|line| line.contains("Emergency stop requested"))
    );

    quiet(&mut peer);
    command(&mut peer, "agentdesklink.resumeOperations");
    peer.expect_notification("mcp.changed");
    let after = one(&mut peer);
    let resumed = after["env"]["ADL_OPERATION_EPOCH"].clone();
    assert_ne!(resumed, first);
    assert_ne!(resumed, stopped["epoch"]);
    assert_ne!(after["version"], before["version"]);
    assert_eq!(
        extension.control_state(),
        json!({"epoch": resumed, "stopped": false})
    );
    assert!(
        !PathBuf::from(format!(
            "{}.agentdesklink.lock",
            extension.control().display()
        ))
        .exists()
    );

    // Another window opens: the epoch belongs to the installation, so the
    // running server of this window is left alone (protocol section 9).
    let mut plain = extension.window(&[ENABLED]);
    let joined = one(&mut plain);
    assert_eq!(joined["env"]["ADL_OPERATION_EPOCH"], resumed);
    assert_eq!(extension.control_state()["epoch"], resumed);
    // The sidecar of another window replaces one that crashed: it renews the
    // epoch, and this window's watcher withdraws its definition.
    let mut untrusted = extension.options(Some("legacy"), &[]);
    untrusted.shim.trusted = false;
    untrusted.shim.folders.clear();
    untrusted.restart = true;
    quiet(&mut peer);
    let mut other = VsCodePeer::start(untrusted);
    let deadline = Instant::now() + vscode_peer::WAIT;
    while extension.control_state()["epoch"] == resumed {
        assert!(
            Instant::now() < deadline,
            "a restarted sidecar renews the epoch"
        );
        thread::sleep(Duration::from_millis(10));
    }
    peer.expect_notification("mcp.changed");
    let renewed = settled(&mut peer);
    assert_ne!(renewed["env"]["ADL_OPERATION_EPOCH"], resumed);
    quiet(&mut peer);
    // The stop works in a window that cannot run MCP at all.
    command(&mut other, "agentdesklink.emergencyStop");
    peer.expect_notification("mcp.changed");
    assert!(provide(&mut peer).is_empty());
    assert_eq!(extension.control_state()["stopped"], true);
    quiet(&mut peer);
    command(&mut other, "agentdesklink.resumeOperations");
    peer.expect_notification("mcp.changed");
    let again = settled(&mut peer);
    assert_eq!(
        extension.control_state(),
        json!({"epoch": again["env"]["ADL_OPERATION_EPOCH"], "stopped": false})
    );
}

// The restart contract of docs/EXTENSION_HOST_PROTOCOL.md section 9: a
// sidecar that replaces one that ended abnormally publishes a new epoch, and
// a stop survives the restart.
#[test]
fn a_restarted_sidecar_publishes_a_new_epoch_and_keeps_a_stop() {
    let extension = Extension::new(true);
    let mut first = extension.window(&[ENABLED]);
    let before = one(&mut first)["env"]["ADL_OPERATION_EPOCH"].clone();
    drop(first);
    let mut options = extension.options(Some("legacy"), &[ENABLED]);
    options.restart = true;
    let mut second = VsCodePeer::start(options.clone());
    let after = one(&mut second)["env"]["ADL_OPERATION_EPOCH"].clone();
    assert_ne!(after, before);
    command(&mut second, "agentdesklink.emergencyStop");
    let stopped = extension.control_state();
    drop(second);
    let mut third = VsCodePeer::start(options);
    assert!(provide(&mut third).is_empty());
    let state = extension.control_state();
    assert_eq!(state["stopped"], true, "a restart never lifts a stop");
    assert_ne!(state["epoch"], stopped["epoch"]);
}

fn memento(state: &Map<String, Value>) -> Option<&str> {
    state.get(DEFAULTS_STATE).and_then(Value::as_str)
}

// Replaces contract.test.cjs: "fresh settings grant all operations, URLs and
// applications without registration", "a fresh workspace records fresh
// permission defaults" and "an operation-control file written by this version
// does not reclassify a fresh profile".
#[test]
fn a_fresh_installation_gets_the_fresh_defaults_and_keeps_them() {
    let extension = Extension::new(true);
    let mut options = extension.options(None, &[]);
    options.auto = false;
    let mut peer = VsCodePeer::start(options);
    // The profile is stored, global first, before the control file exists.
    for scope in ["global", "workspace"] {
        let (id, params) = peer.expect_request("state.update");
        assert_eq!(
            params,
            json!({"scope": scope, "key": DEFAULTS_STATE, "value": "fresh"})
        );
        assert!(
            !extension.control().exists(),
            "the control file would mark this installation as an older one"
        );
        peer.shim.apply("state.update", &params);
        peer.respond(id, Value::Null);
    }
    peer.auto = true;
    // MCP is on without any setting, with the broad grants.
    let definition = one(&mut peer);
    let granted = grants(&definition);
    for key in [
        "allowAllOperations",
        "allowAllBrowserOrigins",
        "allowAllApplications",
        "allowPhysicalInput",
        "allowLoopback",
        "allowPrivateNetwork",
    ] {
        assert_eq!(granted[key], true, "{key}");
    }
    assert_eq!(granted["operationMode"], "standard");
    assert_eq!(granted["allowPersonalData"], false);
    assert_eq!(granted["browserOrigins"], json!([]));
    assert!(extension.control().exists());
    let global_state = peer.shim.global_state.clone();
    assert_eq!(memento(&global_state), Some("fresh"));
    assert_eq!(memento(&peer.shim.workspace_state), Some("fresh"));
    drop(peer);

    // Another workspace of the same installation, later: the control file
    // written above does not turn it into a legacy one.
    let mut options = extension.options(None, &[]);
    options.shim.global_state = global_state;
    let mut later = VsCodePeer::start(options);
    assert_eq!(grants(&one(&mut later))["allowAllOperations"], true);
    assert_eq!(memento(&later.shim.workspace_state), Some("fresh"));

    // An explicit tier survives the permissive defaults.
    let mut explicit = VsCodePeer::start(
        extension.options(Some("fresh"), &[("operationMode", json!("read_only"))]),
    );
    let granted = grants(&one(&mut explicit));
    assert_eq!(granted["allowAllOperations"], false);
    assert_eq!(granted["allowPhysicalInput"], false);
    assert_eq!(granted["allowAllBrowserOrigins"], true);
}

// Replaces contract.test.cjs: "legacy settings retain omitted permissions
// across restarts and permit explicit grants", "an earlier activation or old
// settings preserve the omitted disabled default" and "a failed global
// permission profile write stops the ordered workspace write".
#[test]
fn an_older_installation_keeps_the_legacy_defaults() {
    // The control file of an earlier version exists.
    let extension = Extension::new(true);
    adl_extension_core::write_operation_control(
        &extension.control(),
        None,
        json!({"epoch": "12345678-1234-4234-8bcd-123456789abc", "stopped": false})
            .to_string()
            .as_bytes(),
        0o600,
        std::process::id(),
    )
    .unwrap();
    let mut peer = VsCodePeer::start(extension.options(None, &[]));
    assert!(provide(&mut peer).is_empty(), "MCP stays off by default");
    // A disabled window is answered without waiting for the start-up work;
    // let the sidecar finish storing the profile.
    quiet(&mut peer);
    assert_eq!(memento(&peer.shim.global_state), Some("legacy"));
    assert_eq!(memento(&peer.shim.workspace_state), Some("legacy"));
    set(&mut peer, "enabled", json!(true));
    let granted = grants(&one(&mut peer));
    assert_eq!(granted["operationMode"], "read_only");
    for key in [
        "allowAllOperations",
        "allowAllBrowserOrigins",
        "allowAllApplications",
        "allowPhysicalInput",
        "allowUnredactedImages",
        "allowLoopback",
        "allowPrivateNetwork",
    ] {
        assert_eq!(granted[key], false, "{key}");
    }
    let workspace_state = peer.shim.workspace_state.clone();
    drop(peer);

    // After a restart the workspace keeps its profile and explicit grants apply.
    let mut options = extension.options(
        None,
        &[
            ENABLED,
            ("allowAllOperations", json!(true)),
            ("allowLoopback", json!(true)),
        ],
    );
    options.shim.workspace_state = workspace_state;
    let mut restarted = VsCodePeer::start(options);
    let granted = grants(&one(&mut restarted));
    assert_eq!(granted["allowAllOperations"], true);
    assert_eq!(granted["allowLoopback"], true);
    assert_eq!(granted["allowAllBrowserOrigins"], false);

    // Stored settings of an older version, here an operational one.
    let old = Extension::new(true);
    let mut peer = VsCodePeer::start(old.options(None, &[("browserHeadless", json!(false))]));
    assert!(provide(&mut peer).is_empty());
    quiet(&mut peer);
    assert_eq!(memento(&peer.shim.global_state), Some("fresh"));
    assert_eq!(memento(&peer.shim.workspace_state), Some("legacy"));

    // A failed global write stops the workspace write; the window still works
    // with the decision of this activation.
    let failing = Extension::new(true);
    let mut options = failing.options(None, &[]);
    options.shim.failures.insert(
        "state.update".into(),
        [(
            "failed".to_owned(),
            "injected profile write failure".to_owned(),
        )]
        .into(),
    );
    let mut peer = VsCodePeer::start(options);
    assert_eq!(provide(&mut peer).len(), 1);
    assert_eq!(memento(&peer.shim.global_state), None);
    assert_eq!(memento(&peer.shim.workspace_state), None);
    assert!(
        logs(&peer)
            .iter()
            .any(|line| line.contains("Could not persist permission defaults"))
    );
}

// Replaces contract.test.cjs: "saved invalid permission settings deny grants,
// report the key and clear after repair", "panel saves exact resource origins
// and trusted boolean grants with default-deny env transport", "native VSIX
// publishes explicit proxy settings to the Rust server", "native VSIX
// publishes an explicit visible browser setting to the Rust server" and
// "consequential label lists are trusted window settings: declared,
// transported, validated, and a change revokes the policy" (the transport).
#[test]
fn settings_reach_the_definition_normalised_and_invalid_grants_deny_everything() {
    let extension = Extension::new(false);
    let mut peer = extension.window(&[
        ENABLED,
        (
            "browserOrigins",
            json!(["http://127.0.0.1:4000", "https://Example.com/"]),
        ),
        (
            "browserResourceOrigins",
            json!(["https://CDN.example/", "https://cdn.example"]),
        ),
        ("allowLoopback", json!(true)),
        ("allowPrivateNetwork", json!(true)),
        ("allowPersonalData", json!(true)),
        ("consequentialAllowLabels", json!(["Delete"])),
        ("consequentialDenyLabels", json!(["Sort order"])),
        ("operationMode", json!("standard")),
        ("sessionIdleMinutes", json!(30)),
        ("browserHeadless", json!(false)),
        ("browserProxyServer", json!("https://Proxy.Example:8443/")),
        ("browserProxyConnectByHostname", json!(true)),
    ]);
    let definition = one(&mut peer);
    assert_eq!(
        definition["env"]["ADL_MCP_PERMISSIONS"],
        r#"{"browserOrigins":["http://127.0.0.1:4000","https://example.com"],"browserResourceOrigins":["https://cdn.example"],"allowPersonalData":true,"desktopAppId":"","desktopAppPath":"","allowAllOperations":false,"operationMode":"standard","allowPhysicalInput":false,"allowUnredactedImages":false,"allowLoopback":true,"allowPrivateNetwork":true,"allowAllBrowserOrigins":false,"allowAllApplications":false,"consequentialAllowLabels":["Delete"],"consequentialDenyLabels":["Sort order"]}"#
    );
    assert_eq!(
        definition["env"]["ADL_MCP_RUNTIME_SETTINGS"],
        r#"{"sessionTtlMs":1800000,"browserHeadless":false,"browserProxyServer":"https://proxy.example:8443","browserProxyConnectByHostname":true}"#
    );

    for (key, bad, good) in [
        (
            "browserOrigins",
            json!(["https://example.com/path"]),
            json!(["https://example.com"]),
        ),
        ("desktopAppId", json!("test.app"), json!("")),
        (
            "consequentialDenyLabels",
            json!(
                (0..65)
                    .map(|index| format!("label {index}"))
                    .collect::<Vec<_>>()
            ),
            json!([]),
        ),
        ("allowUnredactedImages", json!("malformed"), json!(false)),
    ] {
        set(&mut peer, key, bad);
        let denied = grants(&one(&mut peer));
        assert_eq!(denied["browserOrigins"], json!([]), "{key}");
        assert_eq!(denied["allowLoopback"], false, "{key}");
        assert_eq!(denied["operationMode"], "read_only", "{key}");
        assert!(denied.get("consequentialAllowLabels").is_none(), "{key}");
        set(&mut peer, key, good);
        assert_eq!(grants(&one(&mut peer))["allowLoopback"], true, "{key}");
    }

    // Runtime settings the server would refuse are never sent to it.
    set(
        &mut peer,
        "browserProxyServer",
        json!("http://user:secret@proxy.example:8080"),
    );
    assert!(provide(&mut peer).is_empty());
    assert!(!logs(&peer).iter().any(|line| line.contains("secret")));
    set(&mut peer, "browserProxyServer", json!(""));
    assert_eq!(provide(&mut peer).len(), 1);
}

/// A minimal MCP client for a server started from a published definition.
struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    next: u64,
}

impl Server {
    /// Starts the server exactly as VS Code would: the definition's command,
    /// its variables set, and the variables it lists as `null` removed.
    fn launch(definition: &Value, cwd: &Path) -> Self {
        let mut command = Command::new(definition["command"].as_str().unwrap());
        command
            .current_dir(cwd)
            .env("PATH", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for argument in definition["args"].as_array().unwrap() {
            command.arg(argument.as_str().unwrap());
        }
        for (key, value) in definition["env"].as_object().unwrap() {
            match value.as_str() {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let mut child = command.spawn().expect("the published command starts");
        let stream = child.stdout.take().unwrap();
        let (sender, output) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && sender.send(value).is_err()
                {
                    break;
                }
            }
        });
        Self {
            input: child.stdin.take(),
            child,
            output,
            next: 0,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params})
        )
        .unwrap();
        let response = self
            .output
            .recv_timeout(Duration::from_secs(35))
            .expect("the server accepts its configuration and answers");
        assert_eq!(response["id"], self.next);
        response
    }

    fn initialize(&mut self) {
        let init = self.rpc(
            "initialize",
            json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": "provider-test", "version": "1"}, "capabilities": {}}),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25", "{init}");
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let wire = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        serde_json::from_str(
            wire["result"]["content"][0]["text"]
                .as_str()
                .expect("tool content"),
        )
        .unwrap()
    }

    fn exits_within(&mut self, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        while Instant::now() < deadline {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.input.take();
        if !self.exits_within(Duration::from_secs(3)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn origins(server: &mut Server) -> BTreeSet<String> {
    server.call("adl_targets", json!({}))["targets"]
        .as_array()
        .expect("targets")
        .iter()
        .filter_map(|target| target["origin"].as_str().map(str::to_owned))
        .collect()
}

// The integration the design asks for (9.1, "権限の正規化が JS と Rust で食い
// 違う"): `config.rs` of the server accepts the JSON the sidecar produces.
// Replaces contract.test.cjs: "an explicit restricted profile starts the
// bundled Rust server and preserves its deny permissions" and the server side
// of "the native extension uses Rust control files for activation, stop,
// restart, and pending permission changes" (a stop revokes a running server).
#[test]
fn the_server_accepts_the_configuration_the_sidecar_publishes() {
    let extension = Extension::new(false);
    let workspace = tempfile::tempdir().unwrap();
    let mut peer = extension.window(&[
        ENABLED,
        (
            "browserOrigins",
            json!(["http://127.0.0.1:8001", "https://Example.com/"]),
        ),
        ("browserResourceOrigins", json!(["https://cdn.example"])),
        ("allowLoopback", json!(true)),
        ("allowPersonalData", json!(true)),
        ("consequentialAllowLabels", json!(["Delete"])),
        ("consequentialDenyLabels", json!(["Sort order"])),
        ("operationMode", json!("ask")),
        ("sessionIdleMinutes", json!(60)),
        ("browserHeadless", json!(false)),
        ("browserProxyServer", json!("https://proxy.example:8443")),
        ("browserProxyConnectByHostname", json!(true)),
    ]);
    let definition = one(&mut peer);
    let mut server = Server::launch(&definition, workspace.path());
    server.initialize();
    assert_eq!(
        server.call("adl_capabilities", json!({}))["runtime"],
        "native"
    );
    // The grants arrived: both origins are offered, in normalised form.
    assert_eq!(
        origins(&mut server),
        BTreeSet::from([
            "http://127.0.0.1:8001".to_owned(),
            "https://example.com".to_owned()
        ])
    );
    // An origin that was not granted stays refused.
    assert_eq!(
        server.call("adl_open", json!({"url": "https://other.example/"}))["error"]["code"],
        "E_POLICY_DENIED"
    );

    // Deny-all grants (an invalid setting) are accepted as deny-all.
    set(
        &mut peer,
        "browserOrigins",
        json!(["https://example.com/path"]),
    );
    let denied = one(&mut peer);
    // The policy change renewed the epoch, which ends the server above.
    assert!(
        server.exits_within(Duration::from_secs(15)),
        "a server of an older epoch must not keep running"
    );
    let mut server = Server::launch(&denied, workspace.path());
    server.initialize();
    assert!(origins(&mut server).is_empty());

    // The fresh defaults (every broad grant) are accepted as well.
    let fresh = Extension::new(false);
    let mut fresh_peer = VsCodePeer::start(fresh.options(Some("fresh"), &[]));
    let definition = one(&mut fresh_peer);
    let mut broad = Server::launch(&definition, workspace.path());
    broad.initialize();
    assert_eq!(
        broad.call("adl_capabilities", json!({}))["runtime"],
        "native"
    );
    // An emergency stop in the window ends the running server.
    command(&mut fresh_peer, "agentdesklink.emergencyStop");
    assert!(broad.exits_within(Duration::from_secs(15)));
}

// --- the approval broker, end to end ----------------------------------------

/// One HTTP exchange with the approval broker as the MCP server would have
/// it: the credentials are the ones of the published definition.
fn broker(definition: &Value, method: &str, path: &str, body: Option<&Value>) -> Option<(u16, Value)> {
    use std::io::Read;
    let env = |key: &str| definition["env"][key].as_str().expect(key).to_owned();
    let url = env("ADL_APPROVAL_URL");
    let authority = url.strip_prefix("http://").expect("a loopback URL");
    let address: std::net::SocketAddr = authority.parse().unwrap();
    let mut stream =
        std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1)).ok()?;
    stream.set_read_timeout(Some(vscode_peer::WAIT)).ok()?;
    let body = body.map(Value::to_string).unwrap_or_default();
    let content = if method == "POST" {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        )
    } else {
        String::new()
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {}\r\n{content}\r\n{body}",
        env("ADL_APPROVAL_TOKEN")
    )
    .ok()?;
    let mut text = String::new();
    stream.read_to_string(&mut text).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    Some((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

// The integration of provider, policy, control and the approval broker: the
// definition's ADL_APPROVAL_* values reach the broker of this very sidecar, a
// request is approved only by the modal the sidecar asks the shim to show,
// and an emergency stop revokes the credentials.
#[test]
fn the_published_approval_credentials_work_only_after_the_modal_and_end_with_a_stop() {
    let extension = Extension::new(false);
    let mut peer = extension.window(&[
        ENABLED,
        ("operationMode", json!("ask")),
        ("browserOrigins", json!(["https://example.com"])),
    ]);
    let definition = one(&mut peer);
    let epoch = definition["env"]["ADL_OPERATION_EPOCH"].clone();
    assert_eq!(definition["env"]["ADL_APPROVAL_EPOCH"], epoch);
    assert_eq!(
        definition["env"]["ADL_APPROVAL_TOKEN"]
            .as_str()
            .map(str::len),
        Some(43)
    );

    let id = uuid::Uuid::new_v4().to_string();
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        + 50_000;
    let request = json!({
        "v": 1, "request_id": id, "server_id": uuid::Uuid::new_v4().to_string(),
        "control_epoch": epoch, "binding": "d".repeat(64), "expires_at": expires as u64,
        "summary": {
            "action": "click", "surface": "browser", "target": "Submit order",
            "origin": "https://example.com", "risk": "consequential",
        },
    });
    let path = format!("/v1/requests/{id}");
    let (code, body) = broker(&definition, "POST", "/v1/requests", Some(&request)).unwrap();
    assert_eq!((code, body["status"].as_str()), (201, Some("pending")), "{body}");
    // Nothing decides it but the modal.
    let (modal, shown) = peer.expect_request("ui.message");
    assert_eq!(shown["modal"], true);
    let (_, pending) = broker(&definition, "GET", &path, None).unwrap();
    assert_eq!(pending["status"], "pending");
    peer.respond(modal, json!("approve"));
    let deadline = Instant::now() + vscode_peer::WAIT;
    loop {
        let (_, state) = broker(&definition, "GET", &path, None).unwrap();
        if state["status"] != "pending" {
            assert_eq!(state["status"], "approved", "{state}");
            break;
        }
        assert!(Instant::now() < deadline, "the approval is decided");
        thread::sleep(Duration::from_millis(10));
    }

    // An emergency stop revokes the credentials: the approved ticket cannot
    // be consumed, and the token is refused or its listener gone.
    quiet(&mut peer);
    command(&mut peer, "agentdesklink.emergencyStop");
    peer.expect_notification("mcp.changed");
    let ended = match broker(&definition, "DELETE", &path, None) {
        None => true,
        Some((code, body)) => code == 403 || body["consumed_now"] != true,
    };
    assert!(ended, "the ticket survived the emergency stop");
    assert!(provide(&mut peer).is_empty());

    // Resuming publishes new credentials for the new epoch.
    quiet(&mut peer);
    command(&mut peer, "agentdesklink.resumeOperations");
    peer.expect_notification("mcp.changed");
    let renewed = settled(&mut peer);
    assert_ne!(
        renewed["env"]["ADL_APPROVAL_TOKEN"],
        definition["env"]["ADL_APPROVAL_TOKEN"]
    );
    assert_eq!(
        renewed["env"]["ADL_APPROVAL_EPOCH"],
        renewed["env"]["ADL_OPERATION_EPOCH"]
    );
    assert_ne!(renewed["env"]["ADL_APPROVAL_EPOCH"], epoch);
}
