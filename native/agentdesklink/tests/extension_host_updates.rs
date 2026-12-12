//! Updates through the real `agentdesklink --host-extension` (P7).
//!
//! The sidecar serves release metadata and the package from a local directory
//! (`ADL_UPDATE_FIXTURE_DIR`, honoured by debug builds only), so no test ever
//! contacts GitHub. The directory holds `releases.json`, the asset under its
//! canonical file name, `<name>.hang` to keep a request open until it is
//! cancelled, and `requests.log`, one line per URL the sidecar asked for.
//! Each test names the `contract.test.cjs` test it replaces; the finer cases
//! are unit tests in `extension_host::updates` and `update_host`.
#![cfg(debug_assertions)]

#[path = "support/vscode_peer.rs"]
mod vscode_peer;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use vscode_peer::{Message, Options, VsCodePeer, WAIT};
use zip::{CompressionMethod, ZipWriter, write::FileOptions};

const VERSION: &str = "9.9.9";
const RELEASES_URL: &str =
    "https://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases?per_page=100";

fn target() -> (&'static str, &'static str) {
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
    (platform, arch)
}

fn asset_name() -> String {
    let (platform, arch) = target();
    format!("agentdesklink-{platform}-{arch}-{VERSION}-native.vsix")
}

fn vsix() -> Vec<u8> {
    let (platform, arch) = target();
    let executable = if cfg!(windows) {
        "agentdesklink.exe"
    } else {
        "agentdesklink"
    };
    let engine = b"native-engine-bytes";
    let product = json!({
        "name": "agentdesklink", "publisher": "agentdesklink", "version": VERSION,
        "agentdesklinkProfile": "native",
    });
    let manifest = json!({
        "schemaVersion": 4, "target": format!("{platform}-{arch}"), "executable": executable,
        "sha256": format!("{:x}", Sha256::digest(engine)), "helper": null,
    });
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = FileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, data) in [
        (
            "extension/package.json".to_owned(),
            product.to_string().into_bytes(),
        ),
        (
            "extension/runtime/manifest.json".to_owned(),
            manifest.to_string().into_bytes(),
        ),
        (format!("extension/runtime/{executable}"), engine.to_vec()),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(&data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

struct Site {
    dir: tempfile::TempDir,
}

impl Site {
    /// Serves a release of `VERSION` whose notes are `body` and whose
    /// promised digest is `digest` (the real one when `None`).
    fn new(body: Option<&str>, digest: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let archive = vsix();
        let digest = digest
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{:x}", Sha256::digest(&archive)));
        let (platform, arch) = target();
        let name = asset_name();
        let releases = json!([{
            "tag_name": format!("v{VERSION}"), "draft": false, "prerelease": true, "body": body,
            "assets": [{
                "name": name, "state": "uploaded", "digest": format!("sha256:{digest}"),
                "browser_download_url": format!(
                    "https://github.com/Takayuki-Ishimaru/AgentDeskLink/releases/download/v{VERSION}/agentdesklink-{platform}-{arch}-{VERSION}-native.vsix"
                ),
            }],
        }]);
        fs::write(dir.path().join("releases.json"), releases.to_string()).unwrap();
        fs::write(dir.path().join(&name), archive).unwrap();
        Self { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn requests(&self) -> Vec<String> {
        fs::read_to_string(self.path().join("requests.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn downloads(&self) -> usize {
        self.requests()
            .iter()
            .filter(|url| url.ends_with(".vsix"))
            .count()
    }

    fn hang(&self, name: &str) {
        fs::write(self.path().join(format!("{name}.hang")), "").unwrap();
    }

    fn release(&self, name: &str) {
        let _ = fs::remove_file(self.path().join(format!("{name}.hang")));
    }
}

fn options(site: &Site, check: bool, auto: bool) -> Options {
    let mut options = Options {
        auto: false,
        env: vec![(
            "ADL_UPDATE_FIXTURE_DIR".into(),
            site.path().display().to_string(),
        )],
        ..Options::default()
    };
    options
        .shim
        .declare("checkForUpdates", json!(check))
        .declare("autoUpdate", json!(auto));
    options
}

fn start(site: &Site, check: bool, auto: bool) -> VsCodePeer {
    VsCodePeer::start(options(site, check, auto))
}

fn setting(peer: &mut VsCodePeer, key: &str, value: bool) {
    peer.shim.config.get_mut(key).unwrap().global = Some(json!(value));
    peer.host_changed("config", &[key]);
}

fn run(peer: &mut VsCodePeer) -> u64 {
    peer.request("command.run", json!({"id": "agentdesklink.checkForUpdates"}))
}

/// Answers every request of the sidecar until `id` is answered. Returns the
/// requests that were seen on the way as `(method, params)`.
fn finish(peer: &mut VsCodePeer, id: u64) -> Vec<(String, Value)> {
    peer.auto = true;
    let result = peer.response(id);
    peer.auto = false;
    assert_eq!(result, Ok(Value::Null), "stderr: {}", peer.stderr());
    peer.shim.seen.clone()
}

fn installs(seen: &[(String, Value)]) -> Vec<String> {
    seen.iter()
        .filter(|(method, params)| method == "host.run" && params["action"] == "installVsix")
        .map(|(_, params)| params["path"].as_str().unwrap().to_owned())
        .collect()
}

fn settle(peer: &mut VsCodePeer) -> Vec<(String, Value)> {
    // Everything the sidecar has said by now: a final no-op command round trip.
    let id = peer.request("command.run", json!({"id": "agentdesklink.openLogs"}));
    finish(peer, id)
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn marker(percent: u32) -> String {
    format!("Notes\n<!-- adl-rollout: {percent} -->\n")
}

// Replaces 'disabled checks make no request while defaults and legacy URL settings use the
// fixed endpoint' (disabled half) and the disabled half of 'manual update retry ...'.
#[test]
fn no_network_while_updates_are_disabled() {
    let site = Site::new(None, None);
    let mut peer = start(&site, false, true);
    let id = run(&mut peer);
    let seen = finish(&mut peer, id);
    assert!(installs(&seen).is_empty());
    assert!(site.requests().is_empty(), "{:?}", site.requests());
    // The 5 second timer is disabled too.
    thread::sleep(Duration::from_millis(5600));
    let seen = settle(&mut peer);
    assert!(site.requests().is_empty(), "{:?}", site.requests());
    assert!(installs(&seen).is_empty());
}

// Replaces 'disabled checks make no request ...' (enabled half), 'auto update installs the
// fixed GitHub asset once ...' and 'native edition releases the staged VSIX while the reload
// prompt is unanswered' on the real binary: the package exists while VS Code installs it and is
// gone while the prompt is open.
#[test]
fn a_verified_update_installs_once_and_releases_the_file_before_the_prompt() {
    let site = Site::new(None, None);
    let mut peer = start(&site, true, true);
    let id = run(&mut peer);
    let (install, params) = peer.expect_request("host.run");
    assert_eq!(params["action"], "installVsix");
    let staged = PathBuf::from(params["path"].as_str().unwrap());
    assert!(staged.is_file(), "VS Code receives an existing file");
    assert_eq!(staged.file_name().unwrap(), "agentdesklink.vsix");
    peer.respond(install, Value::Null);
    assert_eq!(peer.response(id), Ok(Value::Null));
    // The reload prompt is open (unanswered) and the staged file is already gone.
    let (prompt, params) = peer.expect_request("ui.message");
    assert_eq!(params["items"][0]["title"], "再読み込み");
    assert!(params["text"].as_str().unwrap().contains(VERSION));
    assert!(!staged.exists());
    assert!(!staged.parent().unwrap().exists());
    // A second check while the prompt is open neither requests nor installs anything.
    let again = run(&mut peer);
    assert_eq!(peer.response(again), Ok(Value::Null));
    assert_eq!(
        site.requests(),
        vec![
            RELEASES_URL.to_owned(),
            format!(
                "https://github.com/Takayuki-Ishimaru/AgentDeskLink/releases/download/v{VERSION}/{}",
                asset_name()
            )
        ]
    );
    peer.respond(prompt, json!("reload"));
    let (_, params) = peer.expect_request("host.run");
    assert_eq!(params["action"], "reloadWindow");
}

// Replaces 'notification-only mode never downloads and a digest mismatch never installs'
// (digest half).
#[test]
fn a_digest_mismatch_never_installs() {
    let site = Site::new(None, Some(&"b".repeat(64)));
    let mut peer = start(&site, true, true);
    let id = run(&mut peer);
    let seen = finish(&mut peer, id);
    assert_eq!(site.downloads(), 1, "downloaded before hashing");
    assert!(installs(&seen).is_empty());
    // A failed manual update can show a warning without offering any action.
    assert!(!seen.iter().any(|(method, params)| {
        method == "ui.message" && params["items"].as_array().is_some_and(|items| !items.is_empty())
    }));
}

// Replaces 'notification-only mode never downloads and a digest mismatch never installs'
// (notification half) and 'manual update checks ignore the staged rollout marker'.
#[test]
fn notification_only_mode_never_downloads_and_a_manual_check_ignores_the_rollout() {
    let site = Site::new(Some(&marker(0)), None);
    let mut peer = start(&site, true, false);
    let id = run(&mut peer);
    peer.auto = true;
    let (_, params) = {
        let message = peer.wait_for("the announcement", |message| {
            matches!(message, Message::Request { method, .. } if method == "ui.message")
        });
        match message {
            Message::Request { id, params, .. } => (id, params),
            _ => unreachable!(),
        }
    };
    peer.auto = false;
    assert!(params["text"].as_str().unwrap().contains(VERSION));
    assert_eq!(peer.response(id), Ok(Value::Null));
    assert_eq!(site.downloads(), 0);
    assert_eq!(site.requests(), vec![RELEASES_URL.to_owned()]);
}

// Replaces 'automatic update checks follow the staged rollout share for the VS Code machine id'
// through the 5 second startup timer: a held release is not offered.
#[test]
fn the_startup_check_holds_a_release_the_rollout_has_not_reached() {
    let site = Site::new(Some(&marker(0)), None);
    let mut peer = start(&site, true, false);
    wait_until("the startup check", || !site.requests().is_empty());
    assert_eq!(site.requests(), vec![RELEASES_URL.to_owned()]);
    let seen = settle(&mut peer);
    assert!(
        !seen
            .iter()
            .any(|(method, params)| method == "ui.message" && params["text"].is_string())
    );
    assert_eq!(site.downloads(), 0);
}

// Replaces the startup half of 'native edition installs the same-platform Rust package after a
// scheduled check': a release at 100 % is installed by the timer.
#[test]
fn the_startup_check_installs_a_fully_rolled_out_release() {
    let site = Site::new(Some(&marker(100)), None);
    let mut peer = start(&site, true, true);
    let (install, params) = peer.expect_request("host.run");
    assert_eq!(params["action"], "installVsix");
    assert!(Path::new(params["path"].as_str().unwrap()).is_file());
    peer.respond(install, Value::Null);
}

// Replaces 'cancelling or disposing during metadata or the VSIX download never installs' and
// 'native edition cancels a download when the update setting changes' on the real binary. A
// follow-up check completing proves that the cancelled run ended and freed the lane.
#[test]
fn cancelling_at_any_stage_never_installs_and_frees_the_lane() {
    for phase in ["releases.json", &asset_name()] {
        for action in ["autoUpdate", "checkForUpdates", "$/cancel"] {
            let site = Site::new(None, None);
            site.hang(phase);
            let mut peer = start(&site, true, true);
            let first = run(&mut peer);
            let wanted = if phase == "releases.json" { 1 } else { 2 };
            wait_until("the request", || site.requests().len() == wanted);
            match action {
                "$/cancel" => peer.cancel(first),
                key => setting(&mut peer, key, false),
            }
            site.release(phase);
            let again = run(&mut peer);
            let seen = finish(&mut peer, again);
            if action == "$/cancel" {
                // The cancelled command was answered once, with `cancelled`. The follow-up
                // command is a new request with unchanged settings, so it installs: exactly one
                // install in total proves the cancelled run installed nothing.
                assert_eq!(peer.responses[&first], 1);
                assert_eq!(installs(&seen).len(), 1, "{phase} {action}");
            } else {
                assert!(installs(&seen).is_empty(), "{phase} {action}");
            }
        }
    }
}

// Replaces 'cancelling or disposing ... (dispose)': the end of input ends the sidecar within
// its deadline even while a download is open, and nothing is installed.
#[test]
fn ending_the_input_during_a_download_ends_the_sidecar_without_an_install() {
    let site = Site::new(None, None);
    site.hang(&asset_name());
    let mut peer = start(&site, true, true);
    let _ = run(&mut peer);
    wait_until("the download", || site.requests().len() == 2);
    peer.close_input();
    assert!(
        peer.wait_exit(vscode_peer::EXIT_DEADLINE * 3).is_some(),
        "stderr: {}",
        peer.stderr()
    );
    let installed = peer
        .shim
        .seen
        .iter()
        .any(|(method, params)| method == "host.run" && params["action"] == "installVsix");
    assert!(!installed);
}

// Replaces 'manual update retry waits for a cancelled check and then uses the new settings' and
// 'cancelled update retry handles concurrent state without overlapping checks': the retries wait
// for the cancelled run, then run one after another with the new settings.
#[test]
fn retries_wait_for_the_cancelled_check_and_use_the_new_settings() {
    let site = Site::new(None, None);
    site.hang("releases.json");
    let mut peer = start(&site, true, true);
    let first = run(&mut peer);
    wait_until("the first request", || site.requests().len() == 1);
    setting(&mut peer, "autoUpdate", false);
    let retries: Vec<u64> = (0..3).map(|_| run(&mut peer)).collect();
    site.release("releases.json");
    peer.auto = true;
    for id in std::iter::once(first).chain(retries) {
        assert_eq!(peer.response(id), Ok(Value::Null), "command {id}");
    }
    assert_eq!(site.requests().len(), 4, "one cancelled run and three retries");
    assert_eq!(site.downloads(), 0, "the new setting only announces");
    assert!(installs(&peer.shim.seen).is_empty());
}
