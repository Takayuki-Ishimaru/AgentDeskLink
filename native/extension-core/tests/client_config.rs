#![cfg(any(unix, windows))]
//! Rust ports of `tests/extension/ai-clients-contract.test.cjs` (19 cases) and
//! `tests/extension/ai-clients.test.cjs` (2 cases): client detection, JSONC and TOML
//! registration edits, backups, conflicts and concurrent edits through `client_config`.

use adl_extension_core::{
    ConfigStep,
    client_config::{
        CLIENT_IDS, ClientInfo, ConfigEdit, ConfigFiles, DetectOptions, HostConfigFiles,
        Registration, Status, configure_client, detect_clients, inspect_client,
    },
    config_transaction, edit_config,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const PLATFORM: &str = if cfg!(windows) { "win32" } else if cfg!(target_os = "macos") { "darwin" } else { "linux" };

struct Fixture {
    home: PathBuf,
    env: HashMap<String, String>,
    platform: String,
    rows: Vec<ClientInfo>,
}

impl Fixture {
    fn new() -> Self {
        Self::on(PLATFORM)
    }

    fn on(platform: &str) -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let home = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("adl-clients-contract-{}-{time}-{}", std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&home).unwrap();
        let env = HashMap::from([
            ("PATH".to_owned(), String::new()),
            ("APPDATA".to_owned(), home.join("Roaming").to_string_lossy().into_owned()),
            ("LOCALAPPDATA".to_owned(), home.join("Local").to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".to_owned(), home.join(".config").to_string_lossy().into_owned()),
        ]);
        let mut fixture = Self { home, env, platform: platform.to_owned(), rows: Vec::new() };
        fixture.rows = detect_clients(&fixture.options());
        fixture
    }

    fn options(&self) -> DetectOptions {
        DetectOptions {
            home: self.home.to_string_lossy().into_owned(),
            platform: self.platform.clone(),
            env: self.env.clone(),
            extension_ids: Vec::new(),
            system_installations: false,
        }
    }

    fn get(&self, id: &str) -> ClientInfo {
        self.rows.iter().find(|row| row.id == id).unwrap_or_else(|| panic!("missing client {id}")).clone()
    }

    fn put(&self, id: &str, text: impl AsRef<[u8]>) -> ClientInfo {
        let client = self.get(id);
        fs::create_dir_all(client.config_path.parent().unwrap()).unwrap();
        fs::write(&client.config_path, text).unwrap();
        client
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn registration() -> Registration {
    Registration { command: "/managed/node".into(), args: vec!["/managed/launcher.cjs".into(), "/managed/launch.json".into()] }
}

fn configure(client: &ClientInfo, reg: &Registration, enabled: bool) -> adl_extension_core::client_config::ClientResult {
    configure_client(client, reg, enabled, None, &HostConfigFiles).unwrap()
}

fn status(client: &ClientInfo, reg: &Registration) -> Status {
    inspect_client(client, reg, &HostConfigFiles).unwrap().status
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

fn backups(config: &Path) -> Vec<String> {
    names(config.parent().unwrap()).into_iter().filter(|name| name.starts_with("config.toml.agentdesklink.bak-")).collect()
}

fn read(path: &Path) -> String {
    String::from_utf8(fs::read(path).unwrap()).unwrap()
}

/// `inspect` of the JSONC editor: whether `text` holds the managed registration, with its state.
fn jsonc_state(text: &str, reg: &Value) -> String {
    let request = json!({"map": "mcpServers", "name": "agentdesklink", "registration": reg.to_string()});
    let reply = edit_config(3, text.as_bytes(), request.to_string().as_bytes()).unwrap();
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    reply["status"].as_str().unwrap_or("error").to_owned()
}

fn toml_json(item: &toml_edit::Item) -> Value {
    use toml_edit::{Item, Value as V};
    fn value(v: &V) -> Value {
        match v {
            V::String(s) => json!(s.value()),
            V::Integer(i) => json!(i.value()),
            V::Float(f) => json!(f.value()),
            V::Boolean(b) => json!(b.value()),
            V::Datetime(d) => json!(d.value().to_string()),
            V::Array(a) => Value::Array(a.iter().map(value).collect()),
            V::InlineTable(t) => Value::Object(t.iter().map(|(k, v)| (k.to_owned(), value(v))).collect()),
        }
    }
    match item {
        Item::None => Value::Null,
        Item::Value(v) => value(v),
        Item::Table(t) => Value::Object(t.iter().map(|(k, v)| (k.to_owned(), toml_json(v))).collect()),
        Item::ArrayOfTables(a) => Value::Array(a.iter().map(|t| Value::Object(t.iter().map(|(k, v)| (k.to_owned(), toml_json(v))).collect())).collect()),
    }
}

fn parse_toml(text: &str) -> Value {
    toml_json(text.parse::<toml_edit::DocumentMut>().unwrap().as_item())
}

// ai-clients.test.cjs: "CLIENT_IDS lists every supported target and detectClients returns all of them"
#[test]
fn client_ids_list_every_supported_target_and_detection_returns_all_of_them() {
    let mut expected = ["claude-code", "claude-desktop", "cline", "codex", "cursor", "devin", "gemini", "roo-code", "windsurf"];
    let mut ids = CLIENT_IDS;
    ids.sort();
    expected.sort();
    assert_eq!(ids, expected);
    let fixture = Fixture::on("linux");
    let mut found: Vec<&str> = fixture.rows.iter().map(|row| row.id.as_str()).collect();
    found.sort();
    assert_eq!(found, expected);
    for row in &fixture.rows {
        assert!(!row.name.is_empty() && !row.reason.is_empty());
        assert!(["json", "toml"].contains(&row.format.as_str()));
    }
}

// ai-clients.test.cjs: "per-target config paths on macOS, Linux and Windows"
#[test]
fn per_target_config_paths_on_macos_linux_and_windows() {
    let join = |home: &Path, parts: &[&str]| parts.iter().fold(home.to_path_buf(), |path, part| path.join(part));
    let storage = ["Code", "User", "globalStorage", "rooveterinaryinc.roo-cline", "settings", "mcp_settings.json"];
    for platform in ["darwin", "linux", "win32"] {
        let fixture = Fixture::on(platform);
        let h = fixture.home.as_path();
        let roaming = join(h, &["Roaming"]);
        let config_root = match platform {
            "darwin" => join(h, &["Library", "Application Support"]),
            "win32" => roaming.clone(),
            _ => join(h, &[".config"]),
        };
        let expected: Vec<(&str, PathBuf)> = vec![
            ("claude-code", join(h, &[".claude.json"])),
            ("claude-desktop", config_root.join("Claude").join("claude_desktop_config.json")),
            ("codex", join(h, &[".codex", "config.toml"])),
            ("cursor", join(h, &[".cursor", "mcp.json"])),
            ("windsurf", join(h, &[".codeium", "windsurf", "mcp_config.json"])),
            ("devin", if platform == "win32" { roaming.join("devin").join("mcp_config.json") } else { join(h, &[".config", "devin", "mcp_config.json"]) }),
            ("gemini", join(h, &[".gemini", "settings.json"])),
            ("cline", join(h, &[".cline", "data", "settings", "cline_mcp_settings.json"])),
            ("roo-code", storage.iter().fold(config_root.clone(), |path, part| path.join(part))),
        ];
        for (id, path) in expected {
            assert_eq!(fixture.get(id).config_path, path, "{platform} {id}");
        }
        assert_eq!(fixture.get("codex").format, "toml");
    }
}

// ai-clients-contract.test.cjs: "the native extension host bridge registers JSONC and TOML through the Rust executable"
// (the Rust API is the only path now: every test below runs through it; this one checks both formats end to end)
#[test]
fn jsonc_and_toml_register_end_to_end_and_toml_keeps_a_backup() {
    let fixture = Fixture::new();
    let native = Registration { command: "/native/agentdesklink".into(), args: vec!["--managed".into(), "/home/launch.json".into()] };
    let cursor = fixture.put("cursor", "{\n// preserved\n\"mcpServers\": {},\n}\n");
    let original = "\u{feff}# preserved\r\n[mcp_servers.other]\r\ncommand = \"keep\"\r\n";
    let codex = fixture.put("codex", original);
    for client in [&cursor, &codex] {
        let result = configure(client, &native, true);
        assert_eq!(result.status, Status::Enabled, "{}", result.message);
        assert_eq!(status(client, &native), Status::Enabled);
        assert!(read(&client.config_path).contains("preserved"));
    }
    let found = backups(&codex.config_path);
    assert_eq!(found.len(), 1);
    assert_eq!(read(&codex.config_path.with_file_name(&found[0])), original);
}

// ai-clients-contract.test.cjs: "a fresh home detects no clients, including Claude Code whose config is directly in home"
#[test]
fn a_fresh_home_detects_no_clients() {
    let fixture = Fixture::new();
    let detected: Vec<&str> = fixture.rows.iter().filter(|row| row.detected).map(|row| row.id.as_str()).collect();
    assert!(detected.is_empty(), "{detected:?}");
}

// ai-clients-contract.test.cjs: "macOS Claude Desktop uses Application Support, while env overrides and injected PATH detection work"
#[test]
fn macos_claude_desktop_uses_application_support_and_env_overrides_and_path_detection_work() {
    let fixture = Fixture::on("darwin");
    assert_eq!(
        fixture.get("claude-desktop").config_path,
        fixture.home.join("Library").join("Application Support").join("Claude").join("claude_desktop_config.json")
    );
    let bin = fixture.home.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("claude"), "#!/bin/sh\n").unwrap();
    let mut options = fixture.options();
    options.env.insert("PATH".into(), bin.to_string_lossy().into_owned());
    options.env.insert("CODEX_HOME".into(), fixture.home.join("alternate-codex").to_string_lossy().into_owned());
    options.env.insert("CLAUDE_CONFIG_DIR".into(), fixture.home.join("alternate-claude").to_string_lossy().into_owned());
    let rows = detect_clients(&options);
    let row = |id: &str| rows.iter().find(|row| row.id == id).unwrap().clone();
    assert!(row("claude-code").detected);
    assert_eq!(row("codex").config_path, fixture.home.join("alternate-codex").join("config.toml"));
    assert_eq!(row("claude-code").config_path, fixture.home.join("alternate-claude").join(".claude.json"));
}

// ai-clients-contract.test.cjs: "enable/disable changes an existing JSONC map and preserves comments and unknown settings"
#[test]
fn enable_disable_changes_an_existing_jsonc_map_and_preserves_comments_and_unknown_settings() {
    let fixture = Fixture::new();
    let reg = registration();
    let client = fixture.put("cursor", "{\n// keep comment\n\"secret\":\"preserve\",\"mcpServers\":{\"existing\":{\"command\":\"keep\"}},\n}\n");
    assert_eq!(configure(&client, &reg, true).status, Status::Enabled);
    let first = read(&client.config_path);
    let value = json!({"command": reg.command, "args": reg.args});
    assert_eq!(jsonc_state(&first, &value), "enabled", "the managed entry holds exactly the registration");
    assert!(first.contains("keep comment"));
    assert!(first.contains("\"secret\":\"preserve\""));
    assert_eq!(configure(&client, &reg, true).status, Status::Enabled);
    assert_eq!(read(&client.config_path), first, "enabling twice changes nothing");
    assert_eq!(configure(&client, &reg, false).status, Status::Disabled);
    let last = read(&client.config_path);
    assert_eq!(jsonc_state(&last, &value), "absent");
    assert!(last.contains("\"existing\":{\"command\":\"keep\"}"));
    assert!(last.contains("keep comment"));
}

// ai-clients-contract.test.cjs: "adding a missing server map preserves JSONC comments and disable absent creates nothing"
#[test]
fn adding_a_missing_server_map_preserves_comments_and_disabling_an_absent_one_creates_nothing() {
    let fixture = Fixture::new();
    let reg = registration();
    let client = fixture.put("gemini", "{\n// retain me\n\"theme\":\"dark\"\n}\n");
    assert_eq!(configure(&client, &reg, true).status, Status::Enabled);
    assert!(read(&client.config_path).contains("retain me"));
    let missing = fixture.get("roo-code");
    assert_eq!(configure(&missing, &reg, false).status, Status::Disabled);
    assert!(!missing.config_path.parent().unwrap().exists());
}

// ai-clients-contract.test.cjs: "JSONC toggles only managed flag tokens and keeps arbitrary escaped UTF-16"
// Rust strings cannot hold lone surrogates, so this drives the editor with the JSON escapes directly.
#[test]
fn jsonc_toggles_only_managed_flag_tokens_and_keeps_arbitrary_escaped_utf16() {
    let registration = r#"{"command":"test-\ud800","args":["\udfff","👩‍💻"]}"#;
    let original = format!(
        "{{\r\n\"mcpServers\":{{\r\n\"agentdesklink\":{{\r\n\"command\":\"test-\\ud800\",\"args\":[\"\\udfff\",\"👩‍💻\"],\r\n\"disabled\":true /* managed flag */,\"enabled\":false,\"private\":\"\\udbff\",\r\n}},\r\n\"foreign\":{{\"command\":\"leave\"}},\r\n}},\r\n}}\r\n"
    );
    let request = json!({"action": "enable", "map": "mcpServers", "name": "agentdesklink", "registration": registration});
    let edited = edit_config(0, original.as_bytes(), request.to_string().as_bytes()).unwrap();
    assert_eq!(
        String::from_utf8(edited).unwrap(),
        original.replace("\"disabled\":true", "\"disabled\":false").replace("\"enabled\":false", "\"enabled\":true")
    );
}

fn comments(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if text[i..].starts_with("/*") {
            let end = text[i..].find("*/").map_or(text.len(), |n| i + n + 2);
            found.push(text[i..end].to_owned());
            i = end;
        } else if text[i..].starts_with("//") {
            let end = text[i..].find(['\r', '\n']).map_or(text.len(), |n| i + n);
            found.push(text[i..end].to_owned());
            i = end;
        } else {
            i += 1;
        }
    }
    found
}

// ai-clients-contract.test.cjs: "JSONC removes only the owned property and one real delimiter, preserving adjacent comments"
#[test]
fn jsonc_removes_only_the_owned_property_and_one_real_delimiter_preserving_adjacent_comments() {
    let fixture = Fixture::new();
    let reg = registration();
    let owned = format!("\"agentdesklink\":{}", json!({"command": reg.command, "args": reg.args}));
    for order in [
        format!("{owned} /* owned neighbor , */ , // keep foreign\r\n\"foreign\":{{\"command\":\"other\"}}"),
        format!("\"foreign\":{{\"command\":\"other\"}} /* middle , */ , // keep before\r\n{owned} /* keep after , */"),
        format!("\"foreign\":{{\"command\":\"other\"}},\r\n{owned} /* trailing , */ , // keep foreign\r\n"),
    ] {
        let source = format!("{{\r\n\"mcpServers\":{{{order}\r\n}},\r\n}}\r\n");
        let client = fixture.put("cursor", &source);
        let result = configure(&client, &reg, false);
        assert_eq!(result.status, Status::Disabled, "{}", result.message);
        let updated = read(&client.config_path);
        assert_eq!(jsonc_state(&updated, &json!({"command": reg.command, "args": reg.args})), "absent");
        assert!(updated.contains("\"foreign\":{\"command\":\"other\"}"), "{updated:?}");
        assert!(!updated.contains("agentdesklink"));
        for comment in comments(&source) {
            assert!(updated.contains(&comment), "{comment:?} in {updated:?}");
        }
    }
}

// ai-clients-contract.test.cjs: "TOML retains datetime types, quoted tables, arrays and multiline string values"
#[test]
fn toml_retains_datetime_types_quoted_tables_arrays_and_multiline_string_values() {
    let fixture = Fixture::new();
    let reg = registration();
    let original = "stamp = 1979-05-27T07:32:00Z\nnote = \"\"\"hello\nworld\"\"\"\n[\"quoted.table\"]\nitems=[1,2]\n[mcp_servers.other]\ncommand=\"keep\"\n";
    let client = fixture.put("codex", original);
    assert_eq!(configure(&client, &reg, true).status, Status::Enabled);
    let value = parse_toml(&read(&client.config_path));
    assert_eq!(value["stamp"], parse_toml(original)["stamp"]);
    assert_eq!(value["note"], "hello\nworld");
    assert_eq!(value["quoted.table"]["items"], json!([1, 2]));
    assert_eq!(value["mcp_servers"]["other"]["command"], "keep");
    assert_eq!(configure(&client, &reg, false).status, Status::Disabled);
    assert_eq!(parse_toml(&read(&client.config_path))["mcp_servers"].get("agentdesklink"), None);
}

// ai-clients-contract.test.cjs: "Codex edits only its TOML table, preserves CRLF and quoted/special keys, and backs up each change"
#[test]
fn codex_edits_only_its_toml_table_preserves_crlf_and_quoted_keys_and_backs_up_each_change() {
    let fixture = Fixture::new();
    let reg = Registration { command: "/old".into(), args: vec!["old".into()] };
    let original = "# keep heading\r\nroot = \"keep # [text]\"\r\nnote = \"\"\"line one\r\nescaped \\\"\"\" marker\r\n[mcp_servers.agentdesklink]\r\nline three\"\"\"\r\n[\"quoted.table\"]\r\n\"key.with.dot\" = \"keep\"\r\n[mcp_servers]\r\n\"other.server\" = { command = \"leave\", args = [\"x\"] }\r\n[mcp_servers.\"agentdesklink\"]\r\ncommand = \"/old\" # managed command\r\nargs = [\"old\"]\r\ndisabled = true\r\n[mcp_servers.\"agentdesklink\".policy]\r\nmode = \"keep?\"\r\n[[models]]\r\nid = \"first\"\r\n[[models]]\r\nid = \"second\"\r\n[other]\r\n# untouched comment\r\nvalue = 3\r\n";
    let client = fixture.put("codex", original);
    assert_eq!(configure(&client, &reg, true).status, Status::Enabled);
    let updated = read(&client.config_path);
    let mut expected = parse_toml(original);
    expected["mcp_servers"]["agentdesklink"]["disabled"] = json!(false);
    let value = parse_toml(&updated);
    assert_eq!(value, expected, "enabling changes only the managed table values");
    assert_eq!(value["root"], "keep # [text]");
    assert!(value["note"].as_str().unwrap().contains("[mcp_servers.agentdesklink]"));
    assert_eq!(value["quoted.table"]["key.with.dot"], "keep");
    assert_eq!(value["models"], json!([{"id": "first"}, {"id": "second"}]));
    assert_eq!(value["mcp_servers"]["other.server"]["command"], "leave");
    assert_eq!(value["other"]["value"], 3);
    assert_eq!(value["mcp_servers"]["agentdesklink"]["args"], json!(["old"]));
    assert_eq!(value["mcp_servers"]["agentdesklink"]["policy"]["mode"], "keep?");
    assert!(updated.contains("# keep heading\r\n") && updated.contains("# untouched comment\r\n"));
    assert!(!updated.replace("\r\n", "").contains('\n'), "line endings remain CRLF");
    let found = backups(&client.config_path);
    assert_eq!(found.len(), 1);
    assert_eq!(read(&client.config_path.with_file_name(&found[0])), original);

    assert_eq!(configure(&client, &reg, false).status, Status::Disabled);
    let updated = read(&client.config_path);
    let mut expected = parse_toml(original);
    expected["mcp_servers"].as_object_mut().unwrap().remove("agentdesklink");
    let value = parse_toml(&updated);
    assert_eq!(value, expected, "disabling removes only the managed table");
    assert_eq!(value["mcp_servers"]["other.server"]["command"], "leave");
    assert_eq!(value["models"], json!([{"id": "first"}, {"id": "second"}]));
    assert!(updated.contains("# untouched comment\r\n"));
    let found = backups(&client.config_path);
    assert_eq!(found.len(), 2);
    assert!(found.iter().any(|name| read(&client.config_path.with_file_name(name)).contains("[mcp_servers.\"agentdesklink\"]")));
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(target, link).is_ok()
}

// ai-clients-contract.test.cjs: "foreign names, malformed JSON, duplicate server names, symlinks and held locks preserve bytes"
#[test]
fn foreign_names_malformed_json_duplicates_symlinks_and_held_locks_preserve_bytes() {
    let fixture = Fixture::new();
    let reg = registration();
    for body in [
        r#"{"mcpServers":{"agentdesklink":{"command":"foreign"}}}"#,
        r#"{"mcpServers":[]}"#,
        "[1]",
        "{bad",
        r#"{"mcpServers":{},"mcpServers":{}}"#,
        r#"{"mcpServers":{"agentdesklink":{},"agentdesklink":{}}}"#,
    ] {
        let client = fixture.put("cursor", body);
        let result = configure(&client, &reg, true);
        assert!(matches!(result.status, Status::Conflict | Status::Error), "{body}: {result:?}");
        assert_eq!(read(&client.config_path), body);
    }
    let client = fixture.put("cursor", "{}");
    let lock = PathBuf::from(format!("{}.agentdesklink.lock", client.config_path.display()));
    fs::write(&lock, "held").unwrap();
    let start = Instant::now();
    assert_eq!(configure(&client, &reg, true).status, Status::Error);
    assert!(start.elapsed().as_millis() < 250, "lock refusal must not block the caller");
    assert_eq!(read(&client.config_path), "{}");
    fs::remove_file(&lock).unwrap();
    fs::remove_file(&client.config_path).unwrap();
    let target = fixture.home.join("target.json");
    fs::write(&target, "{}").unwrap();
    if !symlink(&target, &client.config_path) {
        eprintln!("skipped the symlink half: symlinks need a privilege on this machine");
        return;
    }
    assert_eq!(configure(&client, &reg, true).status, Status::Error);
    assert_eq!(read(&target), "{}");
}

// ai-clients-contract.test.cjs: "Codex config stays intact if creating its backup fails"
// The backup name is unpredictable, so the failure is injected below the editor: the config
// transaction must stop before creating the temporary file or replacing the target.
#[test]
fn a_failing_backup_stops_the_transaction_before_the_config_is_touched() {
    let mut steps: Vec<(ConfigStep, i32)> = Vec::new();
    let reply = config_transaction(true, &json!({"ancestors": 0, "backup": true}), |step, subject| {
        steps.push((step, subject));
        match (step, subject) {
            (ConfigStep::Stat, _) => 0o644,
            (ConfigStep::MatchesSnapshot, _) => 1,
            (ConfigStep::OpenExclusive, adl_extension_core::BACKUP) => -1,
            _ => 0,
        }
    })
    .unwrap();
    assert_eq!(reply["error"], "cannot create a backup of the config file");
    assert!(!steps.iter().any(|(step, subject)| matches!(step, ConfigStep::OpenExclusive | ConfigStep::Replace) && *subject == adl_extension_core::TEMP));
    assert!(!steps.iter().any(|(step, _)| *step == ConfigStep::Replace));
    assert!(steps.contains(&(ConfigStep::Remove, adl_extension_core::LOCK)), "the lock is released");
}

struct Counting<'a> {
    reads: std::cell::Cell<u32>,
    inner: &'a dyn ConfigFiles,
}

impl ConfigFiles for Counting<'_> {
    fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String> {
        self.reads.set(self.reads.get() + 1);
        self.inner.read(path)
    }

    fn write(&self, path: &Path, edit: &ConfigEdit) -> Result<(), String> {
        self.inner.write(path, edit)
    }
}

// ai-clients-contract.test.cjs: "an explicit registration replacement edits only owned TOML launch values and flags"
#[test]
fn an_explicit_registration_replacement_edits_only_owned_toml_launch_values_and_flags() {
    let fixture = Fixture::new();
    let before = "[mcp_servers.agentdesklink]\r\ncommand = \"old\" # keep comment\r\nargs = [\"compat\"]\r\nenabled = false\r\nallowed_tools = [\"adl_targets\"]\r\n";
    let client = fixture.put("codex", before);
    let old = Registration { command: "old".into(), args: vec!["compat".into()] };
    let next = Registration { command: "native".into(), args: vec!["--managed".into(), "/record".into()] };
    let foreign = Registration { command: "foreign".into(), ..old.clone() };
    assert_eq!(configure_client(&client, &next, true, Some(&foreign), &HostConfigFiles).unwrap().status, Status::Conflict);
    assert_eq!(read(&client.config_path), before);
    let files = Counting { reads: 0.into(), inner: &HostConfigFiles };
    let updated = configure_client(&client, &next, true, Some(&old), &files).unwrap();
    assert_eq!(files.reads.get(), 1);
    assert_eq!(updated.status, Status::Enabled, "{}", updated.message);
    assert_eq!(
        read(&client.config_path),
        before
            .replace("command = \"old\"", "command = \"native\"")
            .replace("args = [\"compat\"]", "args = [\"--managed\", \"/record\"]")
            .replace("enabled = false", "enabled = true")
    );
}

// ai-clients-contract.test.cjs: "bulk enable restores an owned server disabled inside a client without discarding tool policy"
#[test]
fn bulk_enable_restores_a_disabled_owned_server_without_discarding_tool_policy() {
    let fixture = Fixture::new();
    let reg = registration();
    let cline = fixture.put(
        "cline",
        json!({"mcpServers": {"agentdesklink": {"command": reg.command, "args": reg.args, "disabled": true, "alwaysAllow": ["read"]}}}).to_string(),
    );
    let codex = fixture.put(
        "codex",
        format!(
            "[mcp_servers.agentdesklink]\ncommand = {:?}\nargs = {}\nenabled = false\ndisabled_tools = [\"write\"]\n",
            reg.command,
            json!(reg.args)
        ),
    );
    for client in [&cline, &codex] {
        assert_eq!(status(client, &reg), Status::Disabled, "{}", client.id);
        assert_eq!(configure(client, &reg, true).status, Status::Enabled, "{}", client.id);
        assert_eq!(status(client, &reg), Status::Enabled);
    }
    let cline_text = read(&cline.config_path);
    assert!(cline_text.contains("\"alwaysAllow\":[\"read\"]") && !cline_text.contains("\"disabled\":true"), "{cline_text}");
    let entry = &parse_toml(&read(&codex.config_path))["mcp_servers"]["agentdesklink"];
    assert_ne!(entry["enabled"], json!(false));
    assert_eq!(entry["disabled_tools"], json!(["write"]));
}

/// Runs another writer's change between the read of the snapshot and the publish.
struct Interleaved<'a> {
    change: Vec<u8>,
    inner: &'a dyn ConfigFiles,
}

impl ConfigFiles for Interleaved<'_> {
    fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String> {
        self.inner.read(path)
    }

    fn write(&self, path: &Path, edit: &ConfigEdit) -> Result<(), String> {
        fs::write(path, &self.change).unwrap();
        self.inner.write(path, edit)
    }
}

// ai-clients-contract.test.cjs: "a concurrent editor changing the file during temporary write wins without data loss"
#[test]
fn a_concurrent_editor_changing_the_file_wins_without_data_loss() {
    let fixture = Fixture::new();
    let client = fixture.put("cursor", "{}");
    let files = Interleaved { change: br#"{"concurrent":true}"#.to_vec(), inner: &HostConfigFiles };
    let result = configure_client(&client, &registration(), true, None, &files).unwrap();
    assert_eq!(result.status, Status::Error);
    assert_eq!(read(&client.config_path), r#"{"concurrent":true}"#);
}

// ai-clients-contract.test.cjs: "a concurrent byte change survives even when the UTF-8 replacement text is the same"
#[test]
fn a_concurrent_byte_change_survives_even_when_the_utf8_replacement_text_is_the_same() {
    let fixture = Fixture::new();
    let client = fixture.put("cursor", "// \u{fffd}\n{}");
    let changed = [b"// ".as_slice(), &[0x81], b"\n{}"].concat();
    let files = Interleaved { change: changed.clone(), inner: &HostConfigFiles };
    let result = configure_client(&client, &registration(), true, None, &files).unwrap();
    assert_eq!(result.status, Status::Error);
    assert!(result.message.contains("config changed"), "{}", result.message);
    assert_eq!(fs::read(&client.config_path).unwrap(), changed);
}

// ai-clients-contract.test.cjs: "ill-formed UTF-8 in a comment is refused before writing or backing up the config"
#[test]
fn ill_formed_utf8_in_a_comment_is_refused_before_writing_or_backing_up_the_config() {
    let fixture = Fixture::new();
    for (id, comment) in [("cursor", "// "), ("codex", "# ")] {
        let client = fixture.put(id, "");
        let initial = [comment.as_bytes(), &[0x80], b"\r\n"].concat();
        fs::write(&client.config_path, &initial).unwrap();
        let dir = client.config_path.parent().unwrap().to_owned();
        let before = names(&dir);
        let result = configure(&client, &registration(), true);
        assert_eq!(result.status, Status::Error);
        assert!(result.message.contains("not valid UTF-8"), "{}", result.message);
        assert_eq!(fs::read(&client.config_path).unwrap(), initial);
        assert_eq!(names(&dir), before);
    }
}

// ai-clients-contract.test.cjs: "valid UTF-8 BOM and CRLF survive JSONC and TOML edits"
#[test]
fn a_valid_utf8_bom_and_crlf_survive_jsonc_and_toml_edits() {
    let fixture = Fixture::new();
    for (id, original) in [
        ("cursor", "\u{feff}{\r\n  // retain this comment\r\n  \"mcpServers\": {}\r\n}\r\n"),
        ("codex", "\u{feff}# retain this comment\r\n[mcp_servers]\r\n"),
    ] {
        let client = fixture.put(id, original);
        let result = configure(&client, &registration(), true);
        assert_eq!(result.status, Status::Enabled, "{}", result.message);
        let updated = read(&client.config_path);
        assert!(updated.starts_with('\u{feff}'));
        assert!(updated.contains("retain this comment\r\n") && updated.contains("agentdesklink"));
        assert!(!updated.replace("\r\n", "").contains('\n'), "{id}");
    }
}

// ai-clients-contract.test.cjs: "a pre-existing temporary file is preserved and the config lock is released"
#[test]
fn a_preexisting_temporary_file_is_preserved_and_the_config_lock_is_released() {
    let fixture = Fixture::new();
    let client = fixture.put("cursor", "{}");
    let temp = PathBuf::from(format!("{}.agentdesklink.tmp-{}", client.config_path.display(), std::process::id()));
    fs::write(&temp, "foreign contents").unwrap();
    assert_eq!(configure(&client, &registration(), true).status, Status::Error);
    assert_eq!(read(&temp), "foreign contents");
    assert_eq!(read(&client.config_path), "{}");
    assert!(!PathBuf::from(format!("{}.agentdesklink.lock", client.config_path.display())).exists());
}

// ai-clients-contract.test.cjs: "Claude config over 2 MiB stays editable up to the 16 MiB bound and keeps JSONC comments"
#[test]
fn claude_config_over_2_mib_stays_editable_and_keeps_jsonc_comments() {
    let fixture = Fixture::new();
    let reg = registration();
    let body = format!("{{\n// preserve large config\n\"payload\":\"{}\",\n\"mcpServers\":{{}}\n}}", "x".repeat(3 * 1024 * 1024));
    let client = fixture.put("claude-code", body);
    assert_eq!(configure(&client, &reg, true).status, Status::Enabled);
    let updated = read(&client.config_path);
    assert!(updated.len() > 2 * 1024 * 1024);
    assert!(updated.contains("preserve large config") && updated.contains("agentdesklink"));
    assert_eq!(configure(&client, &reg, false).status, Status::Disabled);
    assert!(read(&client.config_path).contains("preserve large config"));
}
