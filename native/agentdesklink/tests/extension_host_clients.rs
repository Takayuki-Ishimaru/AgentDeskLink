//! External AI clients through the real `agentdesklink --host-extension` (P6).
//!
//! The sidecar runs against a temporary home and global storage directory
//! (`HOME`, `USERPROFILE`, `APPDATA`, ... point there, `ADL_CLIENTS_HERMETIC`
//! hides the machine's own installations), and the test plays VS Code: it
//! sends the bulk enable and disable commands and host changes, answers the
//! settings updates and looks at the files. The MCP definition that the
//! provider (P3) will supply is replaced by a launch file
//! (`ADL_CLIENTS_TEST_LAUNCH`); gates (`ADL_CLIENTS_TEST_*_GATE`) stop the
//! sidecar between two steps so that a test can act there. Both exist in debug
//! builds only (`extension_host::clients::seams`). Nothing here touches the
//! real configuration of any AI client.
//!
//! The 35 tests replace, one for one, the tests of
//! `ai-clients.test.cjs` (2), `ai-clients-contract.test.cjs` (19),
//! `client-manager.test.cjs` (7) and `native-client-descriptor.test.cjs` (7);
//! each names the old test it replaces. The editing rules themselves are also
//! covered one level down by `native/extension-core/tests/client_config.rs`.
#![cfg(all(debug_assertions, any(unix, windows)))]

#[path = "support/vscode_peer.rs"]
mod vscode_peer;

use adl_extension_core::{edit_config, read_config_descriptor, write_config_descriptor};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use vscode_peer::{Message, Options, Reply, VsCodePeer, WAIT};

const EPOCH: &str = "12345678-1234-4123-8123-123456789abc";

fn exe_name() -> &'static str {
    if cfg!(windows) { "agentdesklink.exe" } else { "agentdesklink" }
}

fn write_private(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).unwrap().write_all(bytes).unwrap();
}

fn text(path: &Path) -> String {
    String::from_utf8(fs::read(path).unwrap()).unwrap()
}

fn json_file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn names(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    found.sort();
    found
}

fn quoted(value: &str) -> String {
    serde_json::to_string(value).unwrap()
}

/// `state` of the JSONC editor for the entry `agentdesklink` in `mcpServers`.
fn jsonc_state(source: &str, command: &str, args: &[String]) -> String {
    let registration = json!({"command": command, "args": args}).to_string();
    let request = json!({"map": "mcpServers", "name": "agentdesklink", "registration": registration});
    let reply = edit_config(3, source.as_bytes(), request.to_string().as_bytes()).unwrap();
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    reply["status"].as_str().unwrap_or("error").to_owned()
}

fn comments(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < source.len() {
        if source[i..].starts_with("/*") {
            let end = source[i..].find("*/").map_or(source.len(), |n| i + n + 2);
            found.push(source[i..end].to_owned());
            i = end;
        } else if source[i..].starts_with("//") {
            let end = source[i..].find(['\r', '\n']).map_or(source.len(), |n| i + n);
            found.push(source[i..end].to_owned());
            i = end;
        } else {
            i += source[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    found
}

// ---------------------------------------------------------------------------
// The site: a temporary home, global storage and workspace
// ---------------------------------------------------------------------------

struct Site {
    dir: tempfile::TempDir,
    home: PathBuf,
    storage: PathBuf,
    workspace: PathBuf,
    bin: PathBuf,
}

impl Site {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let site = Self {
            home: root.join("home"),
            storage: root.join("storage"),
            workspace: root.join("workspace"),
            bin: root.join("bin"),
            dir,
        };
        for path in [&site.home, &site.workspace, &site.bin] {
            fs::create_dir_all(path).unwrap();
        }
        write_private(
            &site.storage.join("operations.json"),
            json!({"epoch": EPOCH, "stopped": false}).to_string().as_bytes(),
        );
        site.spec("launch", json!({}));
        site
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn ai_dir(&self) -> PathBuf {
        self.storage.join("ai-clients")
    }

    fn descriptor_path(&self) -> PathBuf {
        self.ai_dir().join("launch.json")
    }

    fn descriptor(&self) -> Value {
        json_file(&self.descriptor_path())
    }

    fn registration(&self) -> (String, Vec<String>) {
        (
            self.ai_dir().join(exe_name()).to_string_lossy().into_owned(),
            vec!["--managed".to_owned(), self.descriptor_path().to_string_lossy().into_owned()],
        )
    }

    /// The registration of earlier releases (node + `launcher.cjs`).
    fn legacy_registration(&self) -> (String, Vec<String>) {
        (
            self.ai_dir()
                .join(if cfg!(windows) { "node.exe" } else { "node" })
                .to_string_lossy()
                .into_owned(),
            vec![
                self.ai_dir().join("launcher.cjs").to_string_lossy().into_owned(),
                self.descriptor_path().to_string_lossy().into_owned(),
            ],
        )
    }

    /// Writes `<name>`'s launch file (see `launch::test_launch`) and returns it.
    fn spec(&self, name: &str, patch: Value) -> PathBuf {
        let mut spec = json!({
            "env": {
                "ADL_OPERATION_CONTROL": self.storage.join("operations.json").to_string_lossy(),
                "ADL_OPERATION_EPOCH": EPOCH,
            },
            "cwd": self.home.to_string_lossy(),
        });
        for (key, value) in patch.as_object().unwrap() {
            if key == "env" {
                for (name, value) in value.as_object().unwrap() {
                    spec["env"][name] = value.clone();
                }
            } else {
                spec[key] = value.clone();
            }
        }
        let path = self.path(&format!("spec-{name}.json"));
        fs::write(&path, spec.to_string()).unwrap();
        path
    }

    /// Where `id` keeps its config on the machine the test runs on.
    fn client_path(&self, id: &str) -> PathBuf {
        let h = &self.home;
        let root = if cfg!(windows) {
            h.join("Roaming")
        } else if cfg!(target_os = "macos") {
            h.join("Library").join("Application Support")
        } else {
            h.join(".config")
        };
        match id {
            "claude-code" => h.join(".claude.json"),
            "claude-desktop" => root.join("Claude").join("claude_desktop_config.json"),
            "codex" => h.join(".codex").join("config.toml"),
            "cursor" => h.join(".cursor").join("mcp.json"),
            "windsurf" => h.join(".codeium").join("windsurf").join("mcp_config.json"),
            "devin" => {
                let base = if cfg!(windows) { h.join("Roaming") } else { h.join(".config") };
                base.join("devin").join("mcp_config.json")
            }
            "gemini" => h.join(".gemini").join("settings.json"),
            "cline" => h.join(".cline").join("data").join("settings").join("cline_mcp_settings.json"),
            "roo-code" => root
                .join("Code")
                .join("User")
                .join("globalStorage")
                .join("rooveterinaryinc.roo-cline")
                .join("settings")
                .join("mcp_settings.json"),
            other => panic!("unknown client {other}"),
        }
    }

    fn put(&self, id: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.client_path(id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn put_descriptor(&self, descriptor: &Value) {
        write_private(&self.descriptor_path(), descriptor.to_string().as_bytes());
    }

    fn peer(&self, owner: &str) -> Tester {
        self.peer_with(owner, &self.path("spec-launch.json"), false, &[])
    }

    /// Starts a sidecar for the window that has `owner` open.
    fn peer_with(&self, owner: &str, spec: &Path, sync_clients: bool, env: &[(&str, String)]) -> Tester {
        self.peer_configured(owner, spec, sync_clients, env, |_| {})
    }

    /// `peer_with`, with more of the window set up before the sidecar starts.
    fn peer_configured(
        &self,
        owner: &str,
        spec: &Path,
        sync_clients: bool,
        env: &[(&str, String)],
        configure: impl FnOnce(&mut Options),
    ) -> Tester {
        let home = self.home.to_string_lossy().into_owned();
        let pid_file = self.path(&format!("pid-{owner}"));
        let mut options = Options {
            global_storage_path: self.storage.to_string_lossy().into_owned(),
            extension_path: self.dir.path().to_string_lossy().into_owned(),
            ..Options::default()
        };
        options.shim.folders = vec![(
            format!("file:///{owner}"),
            self.workspace.to_string_lossy().into_owned(),
        )];
        options.shim.declare("enabled", json!(true)).declare("syncClients", json!(false));
        // Stored already: enabling a window that is enabled changes no policy, so the
        // operation epoch the test launches with stays current.
        options.shim.config.get_mut("enabled").unwrap().workspace = Some(json!(true));
        if sync_clients {
            options.shim.config.get_mut("syncClients").unwrap().workspace = Some(json!(true));
        }
        let set = |key: &str, value: String| (key.to_owned(), value);
        options.env = vec![
            set("HOME", home.clone()),
            set("USERPROFILE", home.clone()),
            set("APPDATA", self.home.join("Roaming").to_string_lossy().into_owned()),
            set("LOCALAPPDATA", self.home.join("Local").to_string_lossy().into_owned()),
            set("XDG_CONFIG_HOME", self.home.join(".config").to_string_lossy().into_owned()),
            set("CLAUDE_CONFIG_DIR", home),
            set("CODEX_HOME", self.home.join(".codex").to_string_lossy().into_owned()),
            set("CLINE_MCP_SETTINGS_PATH", self.client_path("cline").to_string_lossy().into_owned()),
            set("PATH", self.bin.to_string_lossy().into_owned()),
            set("ADL_CLIENTS_HERMETIC", "1".into()),
            // Only the test that runs the installed copy asks for the real one.
            set("ADL_CLIENTS_TEST_FAKE_RUNTIME", "1".into()),
            set("ADL_CLIENTS_TEST_LAUNCH", spec.to_string_lossy().into_owned()),
            set("ADL_CLIENTS_TEST_PID_FILE", pid_file.to_string_lossy().into_owned()),
        ];
        options.env.extend(env.iter().map(|(key, value)| ((*key).to_owned(), value.clone())));
        configure(&mut options);
        Tester {
            peer: VsCodePeer::start(options),
            done: HashMap::new(),
            pid_file,
        }
    }
}

/// The test's VS Code: a sidecar, plus the answers it needs while the test
/// waits for something.
struct Tester {
    peer: VsCodePeer,
    /// Responses that arrived while the test was waiting for a file.
    done: HashMap<u64, Result<Value, Value>>,
    pid_file: PathBuf,
}

impl Tester {
    /// Answers the sidecar's requests like VS Code for `duration`.
    fn pump(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.peer.next(left.min(Duration::from_millis(10))) {
                Some(Message::Request { id, method, params }) => {
                    let (reply, changed) = self.peer.shim.apply(&method, &params);
                    if let Some(keys) = changed {
                        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                        self.peer.host_changed("config", &keys);
                    }
                    match reply {
                        Reply::Result(value) => self.peer.respond(id, value),
                        Reply::Error { code, message } => self.peer.respond_error(id, &code, &message),
                        Reply::Hold => {}
                    }
                }
                Some(Message::Response { id, result }) => {
                    self.done.insert(id, result);
                }
                Some(Message::Notification { .. }) | None => {}
            }
        }
    }

    fn start(&mut self, command: &str) -> u64 {
        self.peer.request("command.run", json!({"id": format!("agentdesklink.{command}")}))
    }

    fn finish(&mut self, id: u64) -> Result<Value, Value> {
        match self.done.remove(&id) {
            Some(result) => result,
            None => self.peer.response(id),
        }
    }

    fn run(&mut self, command: &str) -> Result<Value, Value> {
        let id = self.start(command);
        self.finish(id)
    }

    fn enable(&mut self) {
        self.run("enableAllClients").expect("enableAllClients succeeds");
    }

    fn disable(&mut self) {
        self.run("disableAllClients").expect("disableAllClients succeeds");
    }

    fn refresh(&mut self) {
        self.run("refreshClients").expect("refreshClients succeeds");
    }

    /// Pumps until `condition` holds.
    fn until(&mut self, what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}; log: {:?}", self.logs());
            self.pump(Duration::from_millis(10));
        }
    }

    /// The user changes a workspace setting.
    fn user_sets(&mut self, key: &str, value: Value) {
        self.peer.shim.config.get_mut(key).expect("declared setting").workspace = Some(value);
        self.peer.host_changed("config", &[key]);
    }

    /// Opens the settings view, as the shim does when the user shows it.
    fn open_panel(&mut self) {
        let resources = json!({"css": "vscode-resource://media/settings.css", "js": "vscode-resource://media/settings.js", "brand": "vscode-resource://media/brand-mark.png"});
        let id = self.peer.request("panel.open", json!({"cspSource": "vscode-resource://media", "resources": resources}));
        let opened = self.finish(id).expect("panel.open succeeds");
        assert!(opened["html"].as_str().is_some_and(|html| html.contains("clients-list")));
        self.panel_sends(json!({"type": "ready", "state": null}));
    }

    /// A message of the webview.
    fn panel_sends(&mut self, message: Value) {
        self.peer.notify("panel.message", json!({"message": message}));
    }

    /// What the newest render shows for `id`: the field of its instruction.
    fn shown(&self, id: &str, field: &str) -> Value {
        self.peer
            .shim
            .seen
            .iter()
            .rev()
            .find(|(method, params)| method == "panel.post" && params["message"]["type"] == "render")
            .and_then(|(_, params)| {
                params["message"]["ops"]
                    .as_array()?
                    .iter()
                    .filter(|op| op["id"] == id && op.get("rev").is_none())
                    .find_map(|op| op.get(field).cloned())
            })
            .unwrap_or(Value::Null)
    }

    /// The status the newest render shows in the row of the client `name`.
    fn client_row(&self, name: &str) -> Option<String> {
        self.shown("clients-list", "rows").as_array()?.iter().find_map(|row| {
            (row["cells"][0]["text"] == name).then(|| row["cells"][1]["text"].as_str().unwrap_or("").to_owned())
        })
    }

    /// Pumps until the newest render shows `status` for the client `name`.
    fn until_row(&mut self, name: &str, status: &str) {
        let deadline = Instant::now() + WAIT;
        while self.client_row(name).as_deref() != Some(status) {
            assert!(
                Instant::now() < deadline,
                "the panel never showed {status:?} for {name}; it shows {:?}; log: {:?}",
                self.client_row(name),
                self.logs()
            );
            self.pump(Duration::from_millis(10));
        }
    }

    fn logs(&self) -> Vec<String> {
        self.peer
            .shim
            .seen
            .iter()
            .filter(|(method, _)| method == "log")
            .map(|(_, params)| params["text"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn logged(&self, needle: &str) -> bool {
        self.logs().iter().any(|line| line.contains(needle))
    }

    fn pid(&mut self) -> u32 {
        let pid_file = self.pid_file.clone();
        self.until("the sidecar's process id", || fs::read_to_string(&pid_file).is_ok_and(|pid| !pid.is_empty()));
        fs::read_to_string(&self.pid_file).unwrap().parse().unwrap()
    }
}

fn all_ids() -> [&'static str; 9] {
    ["claude-code", "claude-desktop", "codex", "cursor", "windsurf", "devin", "gemini", "cline", "roo-code"]
}

fn put_every_client(site: &Site) {
    for id in all_ids() {
        site.put(id, if id == "codex" { "# empty\n" } else { "{}" });
    }
}

fn all_files(root: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(path);
            }
        }
    }
    found
}

// ===========================================================================
// ai-clients.test.cjs
// ===========================================================================

// ai-clients.test.cjs: "CLIENT_IDS lists every supported target and detectClients returns all of them"
#[test]
fn client_ids_list_every_supported_target_and_detection_returns_all_of_them() {
    let site = Site::new();
    put_every_client(&site);
    let mut t = site.peer("a");
    t.enable();
    let (command, args) = site.registration();
    for id in all_ids() {
        let config = text(&site.client_path(id));
        assert!(config.contains("agentdesklink"), "{id} is registered: {config}");
        if id != "codex" {
            assert_eq!(jsonc_state(&config, &command, &args), "enabled", "{id}");
        }
    }
}

// ai-clients.test.cjs: "per-target config paths on macOS, Linux and Windows"
// (the host's table here; the three platforms are `detect::tests::config_paths_follow_the_platform`)
#[test]
fn per_target_config_paths_on_macos_linux_and_windows() {
    let site = Site::new();
    put_every_client(&site);
    let before = all_files(&site.home);
    assert_eq!(before.len(), 9, "nine distinct config files");
    let mut t = site.peer("a");
    t.enable();
    let after: BTreeSet<PathBuf> = all_files(&site.home)
        .into_iter()
        .filter(|path| !path.to_string_lossy().contains(".agentdesklink."))
        .collect();
    assert_eq!(after, before, "every registration went to its client's own file, and nowhere else");
    for id in all_ids() {
        assert!(text(&site.client_path(id)).contains("--managed"), "{id}");
    }
}

// ===========================================================================
// ai-clients-contract.test.cjs
// ===========================================================================

// ai-clients-contract.test.cjs: "the native extension host bridge registers JSONC and TOML through the Rust executable"
#[test]
fn the_sidecar_registers_jsonc_and_toml_and_toml_keeps_a_backup() {
    let site = Site::new();
    let cursor = site.put("cursor", "{\n// preserved\n\"mcpServers\": {},\n}\n");
    let original = "\u{feff}# preserved\r\n[mcp_servers.other]\r\ncommand = \"keep\"\r\n";
    let codex = site.put("codex", original);
    let mut t = site.peer("a");
    t.enable();
    let (command, args) = site.registration();
    assert_eq!(jsonc_state(&text(&cursor), &command, &args), "enabled");
    assert!(text(&cursor).contains("preserved") && text(&codex).contains("preserved"));
    assert!(text(&codex).contains(&quoted(&command)));
    let backups: Vec<String> = names(codex.parent().unwrap())
        .into_iter()
        .filter(|name| name.starts_with("config.toml.agentdesklink.bak-"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(text(&codex.with_file_name(&backups[0])), original);
}

// ai-clients-contract.test.cjs: "a fresh home detects no clients, including Claude Code whose config is directly in home"
#[test]
fn a_fresh_home_detects_no_clients_and_enabling_creates_no_client_files() {
    let site = Site::new();
    let mut t = site.peer("a");
    t.enable();
    // The only client the fake extension list names (anthropic.claude-code) is detected without a file.
    assert_eq!(names(&site.home), [".claude.json"], "no other client is detected in a fresh home");
    assert_eq!(site.descriptor()["enabled"], true, "the descriptor is published all the same");
}

// ai-clients-contract.test.cjs: "macOS Claude Desktop uses Application Support, while env overrides and injected PATH detection work"
// (the Application Support path itself is `detect::tests::config_paths_follow_the_platform`)
#[test]
fn environment_overrides_and_path_detection_decide_where_clients_are() {
    let site = Site::new();
    fs::write(site.bin.join(if cfg!(windows) { "claude.exe" } else { "claude" }), "#!/bin/sh\n").unwrap();
    let alternate_codex = site.home.join("alternate-codex");
    let alternate_claude = site.home.join("alternate-claude");
    fs::create_dir(&alternate_codex).unwrap();
    fs::create_dir(&alternate_claude).unwrap();
    let mut t = site.peer_with(
        "a",
        &site.path("spec-launch.json"),
        false,
        &[
            ("CODEX_HOME", alternate_codex.to_string_lossy().into_owned()),
            ("CLAUDE_CONFIG_DIR", alternate_claude.to_string_lossy().into_owned()),
        ],
    );
    t.enable();
    assert!(text(&alternate_claude.join(".claude.json")).contains("agentdesklink"), "found by the executable on PATH");
    assert!(text(&alternate_codex.join("config.toml")).contains("agentdesklink"));
    assert!(!site.home.join(".claude.json").exists() && !site.home.join(".codex").exists());
}

// ai-clients-contract.test.cjs: "enable/disable changes an existing JSONC map and preserves comments and unknown settings"
#[test]
fn enable_disable_changes_an_existing_jsonc_map_and_preserves_comments_and_unknown_settings() {
    let site = Site::new();
    let cursor = site.put("cursor", "{\n// keep comment\n\"secret\":\"preserve\",\"mcpServers\":{\"existing\":{\"command\":\"keep\"}},\n}\n");
    let mut t = site.peer("a");
    t.enable();
    let (command, args) = site.registration();
    let first = text(&cursor);
    assert_eq!(jsonc_state(&first, &command, &args), "enabled", "the managed entry holds exactly the registration");
    assert!(first.contains("keep comment") && first.contains("\"secret\":\"preserve\""));
    t.enable();
    assert_eq!(text(&cursor), first, "enabling twice changes nothing");
    t.disable();
    let last = text(&cursor);
    assert_eq!(jsonc_state(&last, &command, &args), "absent");
    assert!(last.contains("\"existing\":{\"command\":\"keep\"}") && last.contains("keep comment"));
}

// ai-clients-contract.test.cjs: "adding a missing server map preserves JSONC comments and disable absent creates nothing"
#[test]
fn adding_a_missing_server_map_preserves_comments_and_disabling_an_absent_one_creates_nothing() {
    let site = Site::new();
    let gemini = site.put("gemini", "{\n// retain me\n\"theme\":\"dark\"\n}\n");
    let mut t = site.peer("a");
    t.enable();
    assert!(text(&gemini).contains("retain me") && text(&gemini).contains("agentdesklink"));
    t.disable();
    let roo = site.client_path("roo-code");
    assert!(!roo.parent().unwrap().exists(), "an undetected client's directory is not created");
}

// ai-clients-contract.test.cjs: "JSONC toggles only managed flag tokens and keeps arbitrary escaped UTF-16"
// (an isolated surrogate in the command itself is `extension-core`'s `jsonc_toggles_only_managed_flag_tokens...`)
#[test]
fn jsonc_toggles_only_managed_flag_tokens_and_keeps_escaped_utf16_elsewhere() {
    let site = Site::new();
    let (command, args) = site.registration();
    let original = format!(
        "{{\r\n\"mcpServers\":{{\r\n\"agentdesklink\":{{\r\n\"command\":{},\"args\":{},\r\n\"disabled\":true /* managed flag */,\"enabled\":false,\"private\":\"\\udbff\",\r\n}},\r\n\"foreign\":{{\"command\":\"leave\"}},\r\n}},\r\n}}\r\n",
        quoted(&command),
        json!(args)
    );
    let cursor = site.put("cursor", &original);
    let mut t = site.peer("a");
    t.enable();
    assert_eq!(
        text(&cursor),
        original.replace("\"disabled\":true", "\"disabled\":false").replace("\"enabled\":false", "\"enabled\":true")
    );
}

// ai-clients-contract.test.cjs: "JSONC removes only the owned property and one real delimiter, preserving adjacent comments"
#[test]
fn jsonc_removes_only_the_owned_property_and_one_real_delimiter_preserving_adjacent_comments() {
    let site = Site::new();
    let (command, args) = site.registration();
    let owned = format!("\"agentdesklink\":{}", json!({"command": command, "args": args}));
    let mut t = site.peer("a");
    for order in [
        format!("{owned} /* owned neighbor , */ , // keep foreign\r\n\"foreign\":{{\"command\":\"other\"}}"),
        format!("\"foreign\":{{\"command\":\"other\"}} /* middle , */ , // keep before\r\n{owned} /* keep after , */"),
        format!("\"foreign\":{{\"command\":\"other\"}},\r\n{owned} /* trailing , */ , // keep foreign\r\n"),
    ] {
        let source = format!("{{\r\n\"mcpServers\":{{{order}\r\n}},\r\n}}\r\n");
        let cursor = site.put("cursor", &source);
        t.disable();
        let updated = text(&cursor);
        assert_eq!(jsonc_state(&updated, &command, &args), "absent");
        assert!(updated.contains("\"foreign\":{\"command\":\"other\"}") && !updated.contains("agentdesklink"), "{updated:?}");
        for comment in comments(&source) {
            assert!(updated.contains(&comment), "{comment:?} in {updated:?}");
        }
    }
}

// ai-clients-contract.test.cjs: "TOML retains datetime types, quoted tables, arrays and multiline string values"
#[test]
fn toml_retains_datetime_types_quoted_tables_arrays_and_multiline_string_values() {
    let site = Site::new();
    let original = "stamp = 1979-05-27T07:32:00Z\nnote = \"\"\"hello\nworld\"\"\"\n[\"quoted.table\"]\nitems=[1,2]\n[mcp_servers.other]\ncommand=\"keep\"\n";
    let codex = site.put("codex", original);
    let mut t = site.peer("a");
    t.enable();
    let enabled = text(&codex);
    assert!(enabled.starts_with(original), "everything that was there stays, byte for byte: {enabled:?}");
    assert!(enabled.contains("[mcp_servers.agentdesklink]") && enabled.contains(&quoted(&site.registration().0)));
    t.disable();
    let disabled = text(&codex);
    assert!(disabled.starts_with(original) && !disabled.contains("agentdesklink"), "{disabled:?}");
}

// ai-clients-contract.test.cjs: "Codex edits only its TOML table, preserves CRLF and quoted/special keys, and backs up each change"
#[test]
fn codex_edits_only_its_toml_table_preserves_crlf_and_quoted_keys_and_backs_up_each_change() {
    let site = Site::new();
    let (command, args) = site.registration();
    let table = format!(
        "[mcp_servers.\"agentdesklink\"]\r\ncommand = {} # managed command\r\nargs = {}\r\ndisabled = true\r\n[mcp_servers.\"agentdesklink\".policy]\r\nmode = \"keep?\"\r\n",
        quoted(&command),
        json!(args)
    );
    let head = "# keep heading\r\nroot = \"keep # [text]\"\r\nnote = \"\"\"line one\r\nescaped \\\"\"\" marker\r\n[mcp_servers.agentdesklink]\r\nline three\"\"\"\r\n[\"quoted.table\"]\r\n\"key.with.dot\" = \"keep\"\r\n[mcp_servers]\r\n\"other.server\" = { command = \"leave\", args = [\"x\"] }\r\n";
    let tail = "[[models]]\r\nid = \"first\"\r\n[[models]]\r\nid = \"second\"\r\n[other]\r\n# untouched comment\r\nvalue = 3\r\n";
    let original = format!("{head}{table}{tail}");
    let codex = site.put("codex", &original);
    let backups = |codex: &Path| -> Vec<String> {
        names(codex.parent().unwrap()).into_iter().filter(|name| name.starts_with("config.toml.agentdesklink.bak-")).collect()
    };
    let mut t = site.peer("a");
    t.enable();
    let enabled = text(&codex);
    assert_eq!(enabled, original.replace("disabled = true", "disabled = false"), "enabling changes only the managed flag");
    assert!(!enabled.replace("\r\n", "").contains('\n'), "line endings remain CRLF");
    let found = backups(&codex);
    assert_eq!(found.len(), 1);
    assert_eq!(text(&codex.with_file_name(&found[0])), original);
    t.disable();
    let disabled = text(&codex);
    assert_eq!(disabled, format!("{head}{tail}"), "disabling removes only the managed table and its sub-table");
    let found = backups(&codex);
    assert_eq!(found.len(), 2);
    assert!(found.iter().any(|name| text(&codex.with_file_name(name)).contains("[mcp_servers.\"agentdesklink\"]")));
}

fn symlink_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).is_ok();
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(target, link).is_ok();
}

// ai-clients-contract.test.cjs: "foreign names, malformed JSON, duplicate server names, symlinks and held locks preserve bytes"
#[test]
fn foreign_names_malformed_json_duplicates_symlinks_and_held_locks_preserve_bytes() {
    let site = Site::new();
    let mut t = site.peer("a");
    for body in [
        r#"{"mcpServers":{"agentdesklink":{"command":"foreign"}}}"#,
        r#"{"mcpServers":[]}"#,
        "[1]",
        "{bad",
        r#"{"mcpServers":{},"mcpServers":{}}"#,
        r#"{"mcpServers":{"agentdesklink":{},"agentdesklink":{}}}"#,
    ] {
        let cursor = site.put("cursor", body);
        t.enable();
        assert_eq!(text(&cursor), body);
    }
    assert!(t.logged("cursor"), "the refusals are reported: {:?}", t.logs());
    let cursor = site.put("cursor", "{}");
    let lock = PathBuf::from(format!("{}.agentdesklink.lock", cursor.display()));
    fs::write(&lock, "held").unwrap();
    let start = Instant::now();
    t.enable();
    assert!(start.elapsed() < Duration::from_secs(5), "a lock refusal does not make the command wait");
    assert_eq!(text(&cursor), "{}");
    fs::remove_file(&lock).unwrap();
    fs::remove_file(&cursor).unwrap();
    let target = site.home.join("target.json");
    fs::write(&target, "{}").unwrap();
    if !symlink_file(&target, &cursor) {
        eprintln!("skipped the symlink half: symlinks need a privilege on this machine");
        return;
    }
    t.enable();
    assert_eq!(text(&target), "{}");
}

// ai-clients-contract.test.cjs: "Codex config stays intact if creating its backup fails"
// The backup name carries a timestamp, so the failing backup itself is injected below the editor
// (`extension-core`'s `a_failing_backup_stops_the_transaction_before_the_config_is_touched`). Here the
// same promise is checked end to end for an edit that cannot be completed: the Codex config, the
// directory and the lock stay exactly as they were, and no backup is left behind.
#[test]
fn codex_config_stays_intact_and_leaves_no_backup_when_its_edit_cannot_complete() {
    let site = Site::new();
    let original = "[mcp_servers.other]\r\ncommand=\"keep\"\r\n";
    let codex = site.put("codex", original);
    let lock = PathBuf::from(format!("{}.agentdesklink.lock", codex.display()));
    fs::write(&lock, "held").unwrap();
    let mut t = site.peer("a");
    t.enable();
    assert_eq!(text(&codex), original);
    assert_eq!(names(codex.parent().unwrap()), ["config.toml", "config.toml.agentdesklink.lock"]);
    assert_eq!(text(&lock), "held", "a lock that is not ours is left alone");
    fs::remove_file(&lock).unwrap();
    let foreign = "[mcp_servers.agentdesklink]\r\ncommand=\"foreign\"\r\n";
    fs::write(&codex, foreign).unwrap();
    t.enable();
    assert_eq!(text(&codex), foreign);
    assert_eq!(names(codex.parent().unwrap()), ["config.toml"], "a refused edit makes no backup");
}

// ai-clients-contract.test.cjs: "an explicit registration replacement edits only owned TOML launch values and flags"
#[test]
fn an_explicit_claim_replaces_only_owned_toml_launch_values_and_flags() {
    let site = Site::new();
    let (old_command, old_args) = site.legacy_registration();
    let before = format!(
        "[mcp_servers.agentdesklink]\r\ncommand = {} # keep comment\r\nargs = {}\r\nenabled = false\r\nallowed_tools = [\"adl_targets\"]\r\n",
        quoted(&old_command),
        json!(old_args)
    );
    let codex = site.put("codex", &before);
    // Without a claim (the window only follows its settings) the old registration is left alone.
    let mut t = site.peer_with("a", &site.path("spec-launch.json"), true, &[]);
    t.refresh();
    assert_eq!(text(&codex), before);
    t.enable();
    let (command, args) = site.registration();
    assert_eq!(
        text(&codex),
        before
            .replace(&quoted(&old_command), &quoted(&command))
            .replace(&json!(old_args).to_string(), &format!("[{}]", args.iter().map(|arg| quoted(arg)).collect::<Vec<_>>().join(", ")))
            .replace("enabled = false", "enabled = true")
    );
}

// ai-clients-contract.test.cjs: "bulk enable restores an owned server disabled inside a client without discarding tool policy"
#[test]
fn bulk_enable_restores_a_disabled_owned_server_without_discarding_tool_policy() {
    let site = Site::new();
    let (command, args) = site.registration();
    let cline = site.put(
        "cline",
        json!({"mcpServers": {"agentdesklink": {"command": command, "args": args, "disabled": true, "alwaysAllow": ["read"]}}}).to_string(),
    );
    let codex = site.put(
        "codex",
        format!(
            "[mcp_servers.agentdesklink]\ncommand = {}\nargs = {}\nenabled = false\ndisabled_tools = [\"write\"]\n",
            quoted(&command),
            json!(args)
        ),
    );
    let mut t = site.peer("a");
    t.enable();
    let cline_text = text(&cline);
    assert!(cline_text.contains("\"alwaysAllow\":[\"read\"]") && !cline_text.contains("\"disabled\":true"), "{cline_text}");
    let codex_text = text(&codex);
    assert!(codex_text.contains("enabled = true") && !codex_text.contains("enabled = false"), "{codex_text}");
    assert!(codex_text.contains("disabled_tools = [\"write\"]"));
}

/// Starts an enable that stops at the config gate and returns once the sidecar stands there.
fn enable_at_config_gate(t: &mut Tester, site: &Site) -> (u64, PathBuf) {
    let gate = site.path("config-gate");
    fs::write(&gate, "").unwrap();
    let id = t.start("enableAllClients");
    let reached = PathBuf::from(format!("{}.reached", gate.display()));
    t.until("the sidecar to be about to write a client config", || reached.exists());
    (id, gate)
}

const GATE: (&str, &str) = ("ADL_CLIENTS_TEST_CONFIG_GATE", "config-gate");

fn gated(site: &Site) -> Tester {
    site.peer_with(
        "a",
        &site.path("spec-launch.json"),
        false,
        &[
            (GATE.0, site.path(GATE.1).to_string_lossy().into_owned()),
            ("ADL_CLIENTS_TEST_CONFIG_GATE_FILE", "mcp.json".to_owned()),
        ],
    )
}

// ai-clients-contract.test.cjs: "a concurrent editor changing the file during temporary write wins without data loss"
#[test]
fn a_concurrent_editor_changing_the_file_wins_without_data_loss() {
    let site = Site::new();
    let cursor = site.put("cursor", "{}");
    let mut t = gated(&site);
    let (id, gate) = enable_at_config_gate(&mut t, &site);
    fs::write(&cursor, r#"{"concurrent":true}"#).unwrap();
    fs::remove_file(gate).unwrap();
    t.finish(id).expect("the command itself succeeds");
    assert_eq!(text(&cursor), r#"{"concurrent":true}"#);
    assert!(t.logged("cursor"), "the lost race is reported: {:?}", t.logs());
}

// ai-clients-contract.test.cjs: "a concurrent byte change survives even when the UTF-8 replacement text is the same"
#[test]
fn a_concurrent_byte_change_survives_even_when_the_utf8_replacement_text_is_the_same() {
    let site = Site::new();
    let cursor = site.put("cursor", "// \u{fffd}\n{}");
    let mut t = gated(&site);
    let (id, gate) = enable_at_config_gate(&mut t, &site);
    let changed = [b"// ".as_slice(), &[0x81], b"\n{}"].concat();
    fs::write(&cursor, &changed).unwrap();
    fs::remove_file(gate).unwrap();
    t.finish(id).unwrap();
    assert_eq!(fs::read(&cursor).unwrap(), changed);
    assert!(t.logs().iter().any(|line| line.contains("cursor") && line.contains("config changed")), "{:?}", t.logs());
}

// ai-clients-contract.test.cjs: "ill-formed UTF-8 in a comment is refused before writing or backing up the config"
#[test]
fn ill_formed_utf8_in_a_comment_is_refused_before_writing_or_backing_up_the_config() {
    let site = Site::new();
    let mut t = site.peer("a");
    for (id, comment) in [("cursor", "// "), ("codex", "# ")] {
        let path = site.put(id, "");
        let initial = [comment.as_bytes(), &[0x80], b"\r\n"].concat();
        fs::write(&path, &initial).unwrap();
        let before = names(path.parent().unwrap());
        t.enable();
        assert_eq!(fs::read(&path).unwrap(), initial, "{id}");
        assert_eq!(names(path.parent().unwrap()), before, "{id}: no backup, temporary file or lock");
    }
    assert!(t.logs().iter().any(|line| line.contains("not valid UTF-8")), "{:?}", t.logs());
}

// ai-clients-contract.test.cjs: "valid UTF-8 BOM and CRLF survive JSONC and TOML edits"
#[test]
fn a_valid_utf8_bom_and_crlf_survive_jsonc_and_toml_edits() {
    let site = Site::new();
    let mut t = site.peer("a");
    for (id, original) in [
        ("cursor", "\u{feff}{\r\n  // retain this comment\r\n  \"mcpServers\": {}\r\n}\r\n"),
        ("codex", "\u{feff}# retain this comment\r\n[mcp_servers]\r\n"),
    ] {
        let path = site.put(id, original);
        t.enable();
        let updated = text(&path);
        assert!(updated.starts_with('\u{feff}'), "{id}");
        assert!(updated.contains("retain this comment\r\n") && updated.contains("agentdesklink"), "{id}");
        assert!(!updated.replace("\r\n", "").contains('\n'), "{id}");
    }
}

// ai-clients-contract.test.cjs: "a pre-existing temporary file is preserved and the config lock is released"
#[test]
fn a_preexisting_temporary_file_is_preserved_and_the_config_lock_is_released() {
    let site = Site::new();
    let cursor = site.put("cursor", "{}");
    let mut t = site.peer("a");
    let temporary = PathBuf::from(format!("{}.agentdesklink.tmp-{}", cursor.display(), t.pid()));
    fs::write(&temporary, "foreign contents").unwrap();
    t.enable();
    assert_eq!(text(&temporary), "foreign contents");
    assert_eq!(text(&cursor), "{}");
    assert!(!PathBuf::from(format!("{}.agentdesklink.lock", cursor.display())).exists());
    assert!(t.logged("cursor"));
}

// ai-clients-contract.test.cjs: "Claude config over 2 MiB stays editable up to the 16 MiB bound and keeps JSONC comments"
#[test]
fn claude_config_over_2_mib_stays_editable_and_keeps_jsonc_comments() {
    let site = Site::new();
    let body = format!("{{\n// preserve large config\n\"payload\":\"{}\",\n\"mcpServers\":{{}}\n}}", "x".repeat(3 * 1024 * 1024));
    let claude = site.put("claude-code", body);
    let mut t = site.peer("a");
    t.enable();
    let updated = text(&claude);
    assert!(updated.len() > 2 * 1024 * 1024);
    assert!(updated.contains("preserve large config") && updated.contains("agentdesklink"));
    t.disable();
    assert!(text(&claude).contains("preserve large config") && !text(&claude).contains("agentdesklink"));
}

// ===========================================================================
// client-manager.test.cjs
// ===========================================================================

fn claude_servers(site: &Site) -> Value {
    json_file(&site.client_path("claude-code"))["mcpServers"].clone()
}

fn put_claude(site: &Site) -> PathBuf {
    site.put("claude-code", json!({"otherSetting": 42, "mcpServers": {"existing": {"command": "keep-me"}}}).to_string())
}

// client-manager.test.cjs: "detection is read-only; bulk enable and disable preserve existing settings and use stable absolute launch paths"
#[test]
fn detection_is_read_only_and_bulk_enable_and_disable_preserve_settings_and_use_stable_absolute_paths() {
    let site = Site::new();
    let claude = put_claude(&site);
    let mut t = site.peer("a");
    t.refresh();
    assert!(!site.ai_dir().exists(), "starting and refreshing create nothing");
    t.enable();
    let configured = json_file(&claude);
    assert_eq!(configured["otherSetting"], 42);
    assert_eq!(configured["mcpServers"]["existing"]["command"], "keep-me");
    let registered = &configured["mcpServers"]["agentdesklink"];
    assert!(Path::new(registered["command"].as_str().unwrap()).is_absolute());
    assert_eq!(registered["args"], json!(["--managed", site.descriptor_path().to_string_lossy()]));
    assert_eq!(site.descriptor()["owner"], "file:///a");
    assert_eq!(t.peer.shim.config["enabled"].workspace, Some(json!(true)));
    assert_eq!(t.peer.shim.config["syncClients"].workspace, Some(json!(true)));
    t.disable();
    assert_eq!(site.descriptor()["enabled"], false);
    let disabled = json_file(&claude);
    assert!(disabled["mcpServers"].get("agentdesklink").is_none());
    assert_eq!(disabled["mcpServers"]["existing"]["command"], "keep-me");
    assert_eq!(t.peer.shim.config["syncClients"].workspace, Some(json!(false)));
}

// client-manager.test.cjs: "disable cancels an enable waiting for browser/runtime preparation"
#[test]
fn a_disable_cancels_an_enable_waiting_for_preparation() {
    let site = Site::new();
    put_claude(&site);
    let hold = site.path("hold");
    fs::write(&hold, "").unwrap();
    let spec = site.spec("slow", json!({"hold": hold.to_string_lossy()}));
    let mut t = site.peer_with("a", &spec, false, &[]);
    let enabling = t.start("enableAllClients");
    let path = site.descriptor_path();
    t.until("the reservation", || path.exists());
    let reserved = site.descriptor();
    assert_eq!((reserved["enabled"].clone(), reserved["owner"].clone()), (json!(false), json!("file:///a")));
    t.user_sets("enabled", json!(false));
    t.finish(enabling).expect("the cancelled enable ends quietly");
    assert_eq!(site.descriptor()["enabled"], false);
    assert!(claude_servers(&site).get("agentdesklink").is_none());
}

// client-manager.test.cjs: "revocation is immediate before failed config cleanup and permission refresh"
#[test]
fn revocation_is_immediate_before_the_refresh_publishes_new_permissions() {
    let site = Site::new();
    put_claude(&site);
    let hold = site.path("hold");
    let spec = site.spec("refresh", json!({"hold": hold.to_string_lossy(), "env": {"ADL_MCP_PERMISSIONS": "{}"}}));
    let mut t = site.peer_with("a", &spec, false, &[]);
    t.enable();
    let before = site.descriptor();
    assert_eq!(before["enabled"], true);
    fs::write(&hold, "").unwrap();
    t.peer.host_changed("config", &["allowAllOperations"]);
    t.until("the descriptor to be revoked at once", || site.descriptor()["enabled"] == false);
    assert_ne!(site.descriptor()["generation"], before["generation"]);
    site.spec("refresh", json!({"hold": hold.to_string_lossy(), "env": {"ADL_MCP_PERMISSIONS": "{\"allowAllOperations\":false}"}}));
    fs::remove_file(&hold).unwrap();
    t.until("the refreshed descriptor", || site.descriptor()["enabled"] == true);
    assert_eq!(site.descriptor()["env"]["ADL_MCP_PERMISSIONS"], "{\"allowAllOperations\":false}");
}

// client-manager.test.cjs: "other windows cannot silently take over or disable the active workspace"
#[test]
fn other_windows_cannot_silently_take_over_or_disable_the_active_workspace() {
    let site = Site::new();
    put_claude(&site);
    let mut a = site.peer("a");
    a.enable();
    // Window b only follows its settings: it must not take the registration over.
    let mut b = site.peer_with("b", &site.path("spec-launch.json"), true, &[]);
    b.refresh();
    assert!(b.logged("他のワークスペース"), "{:?}", b.logs());
    assert_eq!(site.descriptor()["owner"], "file:///a");
    b.enable();
    assert_eq!(site.descriptor()["owner"], "file:///b");
    // Window a turns its own synchronisation off: the registration is b's now.
    a.user_sets("syncClients", json!(false));
    a.refresh();
    assert_eq!(site.descriptor()["enabled"], true);
    assert!(claude_servers(&site)["agentdesklink"].is_object());
    a.disable();
    assert_eq!(site.descriptor()["enabled"], false);
    assert!(claude_servers(&site).get("agentdesklink").is_none());
}

// client-manager.test.cjs: "trust loss and disposal prevent publication after asynchronous preparation"
#[test]
fn trust_loss_and_disposal_prevent_publication_after_preparation() {
    for dispose in [false, true] {
        let site = Site::new();
        put_claude(&site);
        let hold = site.path("hold");
        fs::write(&hold, "").unwrap();
        let spec = site.spec("slow", json!({"hold": hold.to_string_lossy()}));
        let mut t = site.peer_with("a", &spec, false, &[]);
        let enabling = t.start("enableAllClients");
        let path = site.descriptor_path();
        t.until("the reservation", || path.exists());
        if dispose {
            t.peer.close_input();
            assert_eq!(t.peer.exit_code(Duration::from_secs(10)), 0);
        } else {
            t.peer.shim.trusted = false;
            t.peer.host_changed("trust", &[]);
            fs::remove_file(&hold).unwrap();
            t.finish(enabling).unwrap();
            t.pump(Duration::from_millis(200));
        }
        assert_eq!(site.descriptor()["enabled"], false, "dispose={dispose}");
        assert!(claude_servers(&site).get("agentdesklink").is_none(), "dispose={dispose}");
    }
}

// client-manager.test.cjs: "one malformed client does not prevent other clients registering, or revocation on disable"
#[test]
fn one_malformed_client_does_not_prevent_other_clients_registering_or_revocation_on_disable() {
    let site = Site::new();
    put_claude(&site);
    let cursor = site.put("cursor", "{broken");
    let mut t = site.peer("a");
    t.enable();
    assert!(t.logs().iter().any(|line| line.contains("cursor") && line.contains("error")), "{:?}", t.logs());
    assert!(claude_servers(&site)["agentdesklink"].is_object());
    t.disable();
    assert_eq!(site.descriptor()["enabled"], false);
    assert_eq!(text(&cursor), "{broken");
}

// client-manager.test.cjs: "a later explicit action in another window wins over an older slow enable"
#[test]
fn a_later_explicit_action_in_another_window_wins_over_an_older_slow_enable() {
    let site = Site::new();
    put_claude(&site);
    let hold = site.path("hold");
    fs::write(&hold, "").unwrap();
    let slow = site.spec("slow", json!({"hold": hold.to_string_lossy()}));
    let mut a = site.peer_with("a", &slow, false, &[]);
    let enabling = a.start("enableAllClients");
    let path = site.descriptor_path();
    a.until("a's reservation", || path.exists());
    let mut b = site.peer("b");
    b.enable();
    fs::remove_file(&hold).unwrap();
    a.finish(enabling).unwrap();
    let current = site.descriptor();
    assert_eq!((current["owner"].clone(), current["enabled"].clone()), (json!("file:///b"), json!(true)));
}

// ===========================================================================
// native-client-descriptor.test.cjs
// ===========================================================================

fn mcp_call(child: &mut std::process::Child, reader: &mut impl BufRead, id: u64, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let input = child.stdin.as_mut().unwrap();
    writeln!(input, "{line}").unwrap();
    input.flush().unwrap();
    let mut reply = String::new();
    reader.read_line(&mut reply).unwrap();
    let message: Value = serde_json::from_str(&reply).unwrap_or_else(|_| panic!("missing managed MCP reply to {method}"));
    assert_eq!(message["id"], id);
    message["result"].clone()
}

// native-client-descriptor.test.cjs: "the native profile reserves a private schema-2 descriptor and revokes its running Rust server"
#[test]
fn the_native_profile_reserves_a_private_schema_2_descriptor_and_revokes_its_running_rust_server() {
    let site = Site::new();
    let claude = put_claude(&site);
    let hold = site.path("hold");
    fs::write(&hold, "").unwrap();
    let spec = site.spec("slow", json!({"hold": hold.to_string_lossy()}));
    let mut t = site.peer_with("a", &spec, false, &[("ADL_CLIENTS_TEST_FAKE_RUNTIME", "0".to_owned())]);
    let enabling = t.start("enableAllClients");
    let path = site.descriptor_path();
    t.until("the reservation", || path.exists());
    let reserved = site.descriptor();
    assert_eq!(reserved["schemaVersion"], 2);
    assert_eq!(reserved["enabled"], false);
    assert_eq!(reserved["env"], json!({}));
    assert!(reserved.get("command").is_none());
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);
    fs::remove_file(&hold).unwrap();
    t.finish(enabling).unwrap();
    let active = site.descriptor();
    assert_eq!((active["enabled"].clone(), active["owner"].clone()), (json!(true), json!("file:///a")));
    let registration = json_file(&claude)["mcpServers"]["agentdesklink"].clone();
    assert_eq!(registration["args"], json!(["--managed", path.to_string_lossy()]));
    let runtime = PathBuf::from(registration["command"].as_str().unwrap());
    assert_eq!(names(&site.ai_dir()), {
        let mut expected = vec![runtime.file_name().unwrap().to_string_lossy().into_owned(), "launch.json".to_owned()];
        expected.sort();
        expected
    });
    let mut command = Command::new(&runtime);
    command
        .args(registration["args"].as_array().unwrap().iter().map(|arg| arg.as_str().unwrap()))
        .current_dir(&site.home)
        .env_clear()
        .env("PATH", &site.bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let mut child = command.spawn().expect("the managed runtime starts");
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let initialized = mcp_call(
        &mut child,
        &mut reader,
        1,
        "initialize",
        json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "native-descriptor-fixture", "version": "1"}}),
    );
    assert_eq!(initialized["protocolVersion"], "2025-11-25");
    let tools = mcp_call(&mut child, &mut reader, 2, "tools/list", json!({}));
    assert!(tools["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "adl_capabilities"));
    t.disable();
    let revoked = site.descriptor();
    assert_eq!(revoked["enabled"], false);
    assert_ne!(revoked["generation"], active["generation"]);
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the managed MCP process did not exit after descriptor revocation");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));
    assert!(json_file(&claude)["mcpServers"].get("agentdesklink").is_none());
}

// native-client-descriptor.test.cjs: "a native extension migrates a compatibility registration only on an explicit claim"
#[test]
fn a_compatibility_registration_is_migrated_only_on_an_explicit_claim() {
    let site = Site::new();
    let (old_command, old_args) = site.legacy_registration();
    site.put_descriptor(&json!({
        "schemaVersion": 1, "owner": "file:///a", "generation": "legacy", "enabled": true,
        "command": std::env::current_exe().unwrap().to_string_lossy(), "args": [], "env": {},
        "cwd": site.home.to_string_lossy(),
    }));
    let registration = json!({"command": old_command, "args": old_args, "alwaysAllow": ["preserve-client-policy"]});
    let claude = site.put("claude-code", json!({"mcpServers": {"agentdesklink": registration}}).to_string());
    let mut t = site.peer_with("a", &site.path("spec-launch.json"), true, &[]);
    t.refresh();
    assert_eq!(json_file(&claude)["mcpServers"]["agentdesklink"], registration, "no claim, no migration");
    assert_eq!(site.descriptor()["schemaVersion"], 2);
    t.enable();
    let updated = json_file(&claude)["mcpServers"]["agentdesklink"].clone();
    assert_eq!(updated["args"], json!(["--managed", site.descriptor_path().to_string_lossy()]));
    assert_eq!(updated["alwaysAllow"], registration["alwaysAllow"]);
}

fn competing(owner: &str) -> Vec<u8> {
    json!({"schemaVersion": 2, "owner": owner, "generation": "competing", "enabled": false, "env": {}, "cwd": "/"})
        .to_string()
        .into_bytes()
}

fn overwrite_descriptor(path: &Path, bytes: &[u8], cwd: &Path) {
    let (snapshot, mode) = read_config_descriptor(path).unwrap().expect("a descriptor");
    let mut value: Value = serde_json::from_slice(bytes).unwrap();
    value["cwd"] = json!(cwd.to_string_lossy());
    write_config_descriptor(path, Some(&snapshot), value.to_string().as_bytes(), mode, std::process::id()).unwrap();
}

// native-client-descriptor.test.cjs: "native publication cannot overwrite a competing descriptor owner"
#[test]
fn native_publication_cannot_overwrite_a_competing_descriptor_owner() {
    let site = Site::new();
    put_claude(&site);
    let gate = site.path("publish-gate");
    let mut t = site.peer_with(
        "a",
        &site.path("spec-launch.json"),
        false,
        &[("ADL_CLIENTS_TEST_PUBLISH_GATE", gate.to_string_lossy().into_owned())],
    );
    fs::write(&gate, "").unwrap();
    let enabling = t.start("enableAllClients");
    let reached = PathBuf::from(format!("{}.reached", gate.display()));
    t.until("the runtime to be installed", || reached.exists());
    overwrite_descriptor(&site.descriptor_path(), &competing("file:///b"), &site.home);
    fs::remove_file(&gate).unwrap();
    t.finish(enabling).unwrap();
    assert!(t.logged("changed"), "{:?}", t.logs());
    let descriptor = site.descriptor();
    assert_eq!((descriptor["owner"].clone(), descriptor["enabled"].clone()), (json!("file:///b"), json!(false)));
    assert!(claude_servers(&site).get("agentdesklink").is_none());
    t.peer.shim.config.get_mut("syncClients").unwrap().workspace = Some(json!(true));
    t.peer.host_changed("config", &["syncClients"]);
    t.refresh();
    assert!(t.logged("他のワークスペース"), "{:?}", t.logs());
    assert_eq!(site.descriptor()["generation"], "competing");
}

// native-client-descriptor.test.cjs: "native disable survives a busy reservation followed by another editor publishing enable"
#[test]
fn native_disable_survives_a_busy_reservation_followed_by_another_editor_publishing_enable() {
    let site = Site::new();
    put_claude(&site);
    let gate = site.path("publish-gate");
    let mut installer = site.peer_with(
        "a",
        &site.path("spec-launch.json"),
        false,
        &[("ADL_CLIENTS_TEST_PUBLISH_GATE", gate.to_string_lossy().into_owned())],
    );
    let mut other = site.peer("b");
    fs::write(&gate, "").unwrap();
    let enabling = installer.start("enableAllClients");
    let reached = PathBuf::from(format!("{}.reached", gate.display()));
    installer.until("the runtime to be installed", || reached.exists());
    assert_eq!(site.descriptor()["enabled"], false);
    // Another writer holds the descriptor's lock while the other window disables.
    let lock = PathBuf::from(format!("{}.agentdesklink.lock", site.descriptor_path().display()));
    fs::write(&lock, "").unwrap();
    let disabling = other.start("disableAllClients");
    other.pump(Duration::from_millis(60));
    fs::remove_file(&lock).unwrap();
    // The other window's disable ends while the older enable still waits to publish.
    other.finish(disabling).expect("the disable is retried until the lock is gone");
    assert!(!other.logged("locked by another writer"), "the retry hid the momentary lock: {:?}", other.logs());
    assert_eq!(site.descriptor()["enabled"], false);
    // Now the older, slow enable goes on. The later disable wins: nothing is published.
    fs::remove_file(&gate).unwrap();
    installer.finish(enabling).unwrap();
    assert_eq!(site.descriptor()["enabled"], false, "the older enable published nothing after the revocation");
    assert!(site.descriptor()["env"].as_object().is_some_and(|env| env.is_empty()), "{}", site.descriptor());
    assert!(claude_servers(&site).get("agentdesklink").is_none(), "and registered no client");
    // It stays that way: nothing of the older enable is left to run.
    installer.pump(Duration::from_millis(300));
    other.pump(Duration::from_millis(50));
    assert_eq!(site.descriptor()["enabled"], false);
    assert!(claude_servers(&site).get("agentdesklink").is_none());
}

// The wiring between the panel and the manager (the old `clientState` hook and
// the `postState` calls of `client-manager.ts`): the panel lists what the
// manager knows, and every change of the manager reaches an open panel without
// anything else asking for a render.
#[test]
fn the_panel_lists_the_clients_and_follows_every_change_of_the_manager() {
    let site = Site::new();
    put_claude(&site);
    let mut t = site.peer("a");
    t.open_panel();
    t.until_row("Claude Code", "Not configured");
    assert_eq!(t.client_row("Cursor").as_deref(), Some("Not detected"));
    assert_eq!(t.shown("clients-state", "text"), "0 configured");
    // From the command palette, not from the panel: the manager reports.
    t.enable();
    t.until_row("Claude Code", "Configured");
    assert_eq!(t.shown("clients-state", "text"), "1 configured");
    assert_eq!(t.shown("clients-error", "text"), "");
    // The panel's own button.
    t.panel_sends(json!({"type": "disableAllClients"}));
    t.until_row("Claude Code", "Not configured");
    assert_eq!(site.descriptor()["enabled"], false);
    // A client that appears is listed after a refresh.
    site.put("cursor", "{}");
    t.panel_sends(json!({"type": "refreshClients"}));
    t.until_row("Cursor", "Not configured");
    // A failure of the manager is shown where the panel shows client problems.
    site.put("cursor", "{broken");
    t.enable();
    t.until_row("Cursor", "Error");
    t.until_row("Claude Code", "Configured");
    t.until_row("Cursor", "Error");
    assert!(t.shown("clients-error", "text").as_str().is_some_and(|text| text.starts_with("Cursor: ")), "{}", t.shown("clients-error", "text"));
}

fn tier_settings(options: &mut Options) {
    options
        .shim
        .declare("operationMode", json!("ask"))
        .declare("allowAllOperations", json!(false))
        .declare("allowPhysicalInput", json!(false))
        .declare("allowAllApplications", json!(false));
}

// The tier change of the panel (`setOperationMode` of `extension.ts`): the
// registrations are revoked with the old tier and this window registers them
// again with the launch of the new one (`clients.sync(true, true)`).
#[test]
fn a_tier_change_in_the_panel_registers_the_clients_again_with_the_new_launch() {
    let site = Site::new();
    put_claude(&site);
    let spec = site.spec("tier", json!({"env": {"TIER": "ask"}}));
    let mut t = site.peer_configured("a", &spec, false, &[], tier_settings);
    t.enable();
    let before = site.descriptor();
    assert_eq!((before["enabled"].clone(), before["env"]["TIER"].clone()), (json!(true), json!("ask")));
    t.open_panel();
    t.until_row("Claude Code", "Configured");
    // What the provider would hand out under the new tier.
    site.spec("tier", json!({"env": {"TIER": "standard"}}));
    t.panel_sends(json!({"type": "setOperationMode", "mode": "standard"}));
    let deadline = Instant::now() + WAIT;
    loop {
        let now = fs::read(site.descriptor_path()).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).unwrap_or(Value::Null);
        if now["enabled"] == true && now["env"]["TIER"] == "standard" {
            assert_ne!(now["generation"], before["generation"]);
            assert_eq!(now["owner"], "file:///a");
            break;
        }
        assert!(Instant::now() < deadline, "not registered again: {now}; log: {:?}", t.logs());
        t.pump(Duration::from_millis(10));
    }
    assert_eq!(t.peer.shim.config["operationMode"].workspace, Some(json!("standard")));
    t.until_row("Claude Code", "Configured");
    assert_eq!(t.shown("operation-mode", "value"), "standard");
    assert_eq!(t.shown("operation-mode-error", "text"), "");
    // Without `syncClients` nothing is registered by a tier change.
    let site = Site::new();
    put_claude(&site);
    let mut t = site.peer_configured("a", &site.path("spec-launch.json"), false, &[], tier_settings);
    t.open_panel();
    t.until_row("Claude Code", "Not configured");
    t.panel_sends(json!({"type": "setOperationMode", "mode": "standard"}));
    let deadline = Instant::now() + WAIT;
    while t.peer.shim.config["operationMode"].workspace != Some(json!("standard")) || t.shown("operation-mode", "value") != "standard" {
        assert!(Instant::now() < deadline, "the tier was not saved; log: {:?}", t.logs());
        t.pump(Duration::from_millis(10));
    }
    t.pump(Duration::from_millis(200));
    assert!(!site.descriptor_path().exists(), "nothing was registered");
    assert!(claude_servers(&site).get("agentdesklink").is_none());
}

// native-client-descriptor.test.cjs: "native invalid, oversized, linked, or nonprivate descriptors are preserved and block publication"
#[test]
fn native_invalid_oversized_linked_or_nonprivate_descriptors_are_preserved_and_block_publication() {
    let mut cases: Vec<(&str, Vec<u8>, u32, &str)> = vec![
        ("invalid", b"{".to_vec(), 0o600, "invalid managed launch descriptor"),
        ("oversized", vec![b' '; 256 * 1024 + 1], 0o600, "256 KiB"),
    ];
    if cfg!(unix) {
        cases.push(("nonprivate", b"{}".to_vec(), 0o644, "owner-only"));
    }
    for (name, contents, mode, message) in cases {
        let site = Site::new();
        write_private(&site.descriptor_path(), &contents);
        #[cfg(unix)]
        fs::set_permissions(site.descriptor_path(), std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        #[cfg(not(unix))]
        let _ = mode;
        let mut t = site.peer("a");
        let error = t.run("enableAllClients").expect_err(name);
        assert!(error["message"].as_str().unwrap().contains(message), "{name}: {error}");
        assert_eq!(fs::read(site.descriptor_path()).unwrap(), contents, "{name}");
        assert_eq!(names(&site.ai_dir()), ["launch.json"], "{name}");
        assert!(!site.client_path("claude-code").exists(), "{name}");
    }
    // A linked parent directory.
    let site = Site::new();
    let outside = site.path("outside");
    fs::create_dir(&outside).unwrap();
    let original = outside.join("launch.json");
    let contents = b"{ \"sentinel\": true }";
    write_private(&original, contents);
    if !link_directory(&outside, &site.ai_dir()) {
        eprintln!("skipped the linked-parent half: links need a privilege on this machine");
        return;
    }
    let mut t = site.peer("a");
    let error = t.run("enableAllClients").expect_err("a linked parent");
    let message = error["message"].as_str().unwrap().to_lowercase();
    assert!(message.contains("symlink") || message.contains("reparse"), "{message}");
    assert_eq!(fs::read(&original).unwrap(), contents);
    assert_eq!(names(&outside), ["launch.json"]);
}

fn link_directory(target: &Path, link: &Path) -> bool {
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).is_ok();
    #[cfg(windows)]
    return Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
}

// native-client-descriptor.test.cjs: "a launch that is not the native runtime is never installed or registered"
#[test]
fn a_launch_that_is_not_the_native_runtime_is_never_installed_or_registered() {
    let site = Site::new();
    let foreign = site.spec("foreign", json!({"command": std::env::current_exe().unwrap().to_string_lossy()}));
    let mut t = site.peer_with("a", &foreign, false, &[]);
    t.enable();
    assert!(t.logged("native runtime"), "{:?}", t.logs());
    assert_eq!(names(&site.ai_dir()), ["launch.json"]);
    assert_eq!(site.descriptor()["enabled"], false);
    assert!(!site.client_path("claude-code").exists());
    let unprepared = site.spec("foreign", json!({"none": true}));
    assert!(unprepared.exists());
    t.enable();
    assert!(t.logged("MCP の準備が完了していません"), "{:?}", t.logs());
    assert_eq!(site.descriptor()["enabled"], false);
    assert!(!site.client_path("claude-code").exists());
}

// native-client-descriptor.test.cjs: "the unavailable native config helper does not read or update a descriptor through Node"
// Abolished with the helper (design 5.1). The contract that outlives it: a descriptor of an earlier release
// (schema 1) is read and revoked through the one native API, keeps its schema and fields, and is never
// published again.
#[test]
fn a_schema_1_descriptor_is_revoked_as_schema_1_and_never_published_again() {
    let site = Site::new();
    let original = json!({
        "schemaVersion": 1, "owner": "file:///a", "generation": "legacy", "enabled": true,
        "command": std::env::current_exe().unwrap().to_string_lossy(), "args": ["x"], "env": {"K": "v"},
        "cwd": site.home.to_string_lossy(),
    });
    site.put_descriptor(&original);
    let mut t = site.peer("a");
    t.disable();
    let revoked = site.descriptor();
    assert_eq!(revoked["enabled"], false);
    assert_ne!(revoked["generation"], "legacy");
    for key in ["schemaVersion", "owner", "command", "args", "env", "cwd"] {
        assert_eq!(revoked[key], original[key], "{key} is kept");
    }
    assert!(!site.ai_dir().join(exe_name()).exists(), "disabling installs nothing");
}
