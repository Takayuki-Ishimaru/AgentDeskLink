#![cfg(target_os = "linux")]

#[path = "support/packaged_broker.rs"]
mod packaged_broker;

use packaged_broker::Broker;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const OWNER: &str = "packaged-linux-atspi";
const TITLE: &str = "ADL Packaged Fixture";
const EPOCH: &str = "11111111-1111-4111-8111-111111111111";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "adl-packaged-atspi-{}-{unique}",
            std::process::id()
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let result = fs::remove_dir_all(&self.0);
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

struct Runtime {
    server: PathBuf,
    helper: PathBuf,
    helper_digest: String,
}

impl Runtime {
    fn packaged() -> Self {
        let mut directory = PathBuf::from(
            env::var_os("ADL_PACKAGED_EXTENSION")
                .expect("set ADL_PACKAGED_EXTENSION to the extracted extension"),
        )
        .join("runtime")
        .canonicalize()
        .unwrap();
        let arch = match env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            unsupported => panic!("unsupported Linux test architecture {unsupported}"),
        };
        let target = format!("linux-{arch}");
        let mut manifest = runtime_manifest(&directory);
        if manifest["schemaVersion"] == 3 {
            assert!(
                manifest["targets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry == &target),
                "universal package lacks {target}"
            );
            directory = directory.join(&target);
            assert!(fs::symlink_metadata(&directory).unwrap().is_dir());
            manifest = runtime_manifest(&directory);
        }
        assert_eq!(manifest["schemaVersion"], 4);
        assert_eq!(manifest["target"], target);
        assert_eq!(manifest["executable"], "agentdesklink");
        assert_eq!(
            manifest["helper"]["executable"],
            "helper/adl-linux-atspi-helper"
        );
        let helper_digest = manifest["helper"]["sha256"].as_str().unwrap().to_owned();
        let server = checked_executable(
            &directory,
            "agentdesklink",
            manifest["sha256"].as_str().unwrap(),
            128,
        );
        let helper = checked_executable(
            &directory,
            "helper/adl-linux-atspi-helper",
            &helper_digest,
            64,
        );
        Self {
            server,
            helper,
            helper_digest,
        }
    }
}

fn runtime_manifest(directory: &Path) -> Value {
    let file = directory.join("manifest.json").canonicalize().unwrap();
    assert!(file.starts_with(directory));
    serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
}

fn checked_executable(directory: &Path, relative: &str, expected: &str, max_mib: u64) -> PathBuf {
    let path = directory.join(relative);
    let metadata = fs::symlink_metadata(&path).unwrap();
    assert!(
        metadata.is_file() && metadata.permissions().mode() & 0o100 != 0,
        "{path:?}"
    );
    let path = path.canonicalize().unwrap();
    assert!(path.starts_with(directory), "{path:?}");
    let limit = max_mib * 1024 * 1024;
    let mut file = fs::File::open(&path).unwrap().take(limit + 1);
    let mut digest = Sha256::new();
    let size = io::copy(&mut file, &mut digest).unwrap();
    assert!(size > 0 && size <= limit, "{path:?}");
    assert_eq!(format!("{:x}", digest.finalize()), expected, "{path:?}");
    path
}

fn command(executable: &Path, scratch: &Path) -> Command {
    let mut command = Command::new(executable);
    command.current_dir(scratch).env_clear().env("PATH", "");
    for key in [
        "DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "AT_SPI_BUS_ADDRESS",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "NO_AT_BRIDGE",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

struct Mcp {
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    process: Process,
    sequence: u64,
}

impl Mcp {
    fn connect(runtime: &Runtime, scratch: &Path, flag: &str, configuration: &Path) -> Self {
        let mut process = Process(
            command(&runtime.server, scratch)
                .arg(flag)
                .arg(configuration)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let input = process.0.stdin.take();
        let stdout = process.0.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let reply = serde_json::from_str(&line).expect("JSON from packaged MCP on stdout");
                if sender.send(reply).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            input,
            output,
            process,
            sequence: 0,
        };
        let initialized = client.rpc(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "clientInfo": {"name": OWNER, "version": "1"},
                "capabilities": {},
            }),
        );
        assert_eq!(
            initialized["result"]["protocolVersion"], "2025-11-25",
            "{initialized}"
        );
        writeln!(
            client.input.as_mut().unwrap(),
            "{}",
            json!({
                "jsonrpc": "2.0", "method": "notifications/initialized",
            })
        )
        .unwrap();
        client
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.sequence += 1;
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({
                "jsonrpc": "2.0", "id": self.sequence, "method": method, "params": params,
            })
        )
        .unwrap();
        let reply = self
            .output
            .recv_timeout(Duration::from_secs(15))
            .unwrap_or_else(|error| panic!("{method}: {error}"));
        assert_eq!(reply["id"], self.sequence, "{reply}");
        reply
    }

    fn wire(&mut self, name: &str, arguments: Value) -> Value {
        self.rpc("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn payload(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.wire(name, arguments);
        let text = reply["result"]["content"]
            .as_array()
            .and_then(|parts| parts.iter().find(|part| part["type"] == "text"))
            .and_then(|part| part["text"].as_str())
            .unwrap_or_else(|| panic!("{name}: missing text in {reply}"));
        serde_json::from_str(text).unwrap()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.payload(name, arguments);
        assert_eq!(reply["ok"], true, "{name}: {reply}");
        reply
    }

    fn refuse(&mut self, name: &str, arguments: Value, code: &str) {
        let reply = self.payload(name, arguments);
        assert_eq!(reply["error"]["code"], code, "{name}: {reply}");
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.input.take());
        let deadline = Instant::now() + Duration::from_secs(3);
        while matches!(self.process.0.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn write_private(path: &Path, value: &Value) {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    serde_json::to_writer(&mut file, value).unwrap();
}

struct OpenFixture {
    session: String,
    revision: u64,
    field: Value,
}

impl OpenFixture {
    fn reference(&self) -> Value {
        json!({"session_id": self.session})
    }

    fn intent(&self, value: &str) -> Value {
        json!({
            "session_id": self.session, "expected_revision": self.revision,
            "element_id": self.field["id"], "action": {"operation": "fill", "value": value},
        })
    }

    fn prepare(&self, client: &mut Mcp, value: &str, status: &str) -> Value {
        let plan = client.call("adl_prepare_desktop", self.intent(value));
        assert_eq!(plan["status"], status, "{plan}");
        assert!(plan["confirmation_id"].is_string(), "{plan}");
        json!({
            "session_id": self.session, "action": "commit", "expected_revision": self.revision,
            "confirmation_id": plan["confirmation_id"],
        })
    }

    fn assert_unchanged(&self, client: &mut Mcp) {
        let observed = client.call("adl_observe", self.reference());
        assert_eq!(observed["revision"], self.revision, "{observed}");
        assert_eq!(
            name_field(&observed)["value"],
            self.field["value"],
            "{observed}"
        );
    }

    fn assert_filled(&self, client: &mut Mcp, commit: Value, value: &str) {
        assert_eq!(client.call("adl_act", commit.clone())["status"], "applied");
        let observed = client.call("adl_observe", self.reference());
        assert_eq!(name_field(&observed)["value"], value, "{observed}");
        assert!(
            observed["revision"].as_u64().unwrap() > self.revision,
            "{observed}"
        );
        client.refuse("adl_act", commit, "E_STALE_STATE");
    }

    fn close(self, client: &mut Mcp) {
        assert_eq!(client.call("adl_close", self.reference())["closed"], true);
    }
}

fn name_field(observation: &Value) -> &Value {
    find_element(observation, "textbox", "Name")
}

fn find_element<'a>(observation: &'a Value, role: &str, name: &str) -> &'a Value {
    observation["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["role"] == role && element["name"] == name)
        .unwrap_or_else(|| panic!("{role} {name} is absent in {observation}"))
}

fn desktop_action(
    client: &mut Mcp,
    session: &OpenFixture,
    observation: &Value,
    role: &str,
    name: &str,
    mut action: Value,
) -> Value {
    action["session_id"] = json!(session.session);
    action["expected_revision"] = observation["revision"].clone();
    action["element_id"] = find_element(observation, role, name)["id"].clone();
    let mut result = client.payload("adl_act", action.clone());
    if result["error"]["code"] == "E_STALE_STATE" {
        // A stale desktop action is known not to have dispatched. Resolve a
        // fresh observation once if GTK publishes another accessibility event.
        let fresh = client.call("adl_observe", session.reference());
        action["expected_revision"] = fresh["revision"].clone();
        action["element_id"] = find_element(&fresh, role, name)["id"].clone();
        result = client.payload("adl_act", action);
    }
    result
}

fn apply_control(
    client: &mut Mcp,
    session: &OpenFixture,
    observation: &Value,
    role: &str,
    name: &str,
    action: Value,
) -> Value {
    let applied = desktop_action(client, session, observation, role, name, action);
    assert_eq!(applied["status"], "applied", "{role} {name}: {applied}");
    let after = client.call("adl_observe", session.reference());
    assert_eq!(after["revision"], applied["revision"], "{after}");
    assert!(after["revision"].as_u64().unwrap() > observation["revision"].as_u64().unwrap());
    after
}

fn exercise_standard_controls(client: &mut Mcp, session: &OpenFixture) {
    let starting = client.call("adl_observe", session.reference());
    find_element(&starting, "text", "Status: ready");
    let password = desktop_action(
        client,
        session,
        &starting,
        "textbox",
        "[redacted]",
        json!({"action": "fill", "value": "synthetic-secret"}),
    );
    assert_eq!(password["error"]["code"], "E_POLICY_DENIED", "{password}");

    let consequential = desktop_action(
        client,
        session,
        &starting,
        "button",
        "Delete all",
        json!({"action": "click"}),
    );
    assert_eq!(
        consequential["error"]["code"], "E_APPROVAL_REQUIRED",
        "{consequential}"
    );
    let observed = client.call("adl_observe", session.reference());
    find_element(&observed, "text", "Status: ready");

    let observed = apply_control(
        client,
        session,
        &observed,
        "button",
        "Run",
        json!({"action": "click"}),
    );
    find_element(&observed, "text", "Status: clicked 1");
    let observed = apply_control(
        client,
        session,
        &observed,
        "checkbox",
        "Enabled",
        json!({"action": "check", "checked": true}),
    );
    assert_eq!(
        find_element(&observed, "checkbox", "Enabled")["checked"],
        true
    );
    let observed = apply_control(
        client,
        session,
        &observed,
        "combobox",
        "Flavour",
        json!({"action": "select", "value": "Gamma"}),
    );
    assert_eq!(
        find_element(&observed, "combobox", "Flavour")["value"],
        "Gamma"
    );

    let unknown = desktop_action(
        client,
        session,
        &observed,
        "combobox",
        "Flavour",
        json!({"action": "select", "value": "Delta"}),
    );
    assert_eq!(unknown["error"]["code"], "E_TARGET_NOT_FOUND", "{unknown}");
    let observed = client.call("adl_observe", session.reference());
    assert_eq!(
        find_element(&observed, "combobox", "Flavour")["value"],
        "Gamma"
    );
    let observed = apply_control(
        client,
        session,
        &observed,
        "option",
        "Beta",
        json!({"action": "select"}),
    );
    assert_eq!(
        find_element(&observed, "combobox", "Flavour")["value"],
        "Beta"
    );

    let observed = apply_control(
        client,
        session,
        &observed,
        "tab",
        "Second",
        json!({"action": "click"}),
    );
    assert_eq!(find_element(&observed, "tab", "Second")["selected"], true);
    let observed = apply_control(
        client,
        session,
        &observed,
        "button",
        "Second Page Button",
        json!({"action": "click"}),
    );
    find_element(&observed, "text", "Status: page second");
}

fn open_fixture(
    client: &mut Mcp,
    fixture: &mut Process,
    app: &str,
    read_only: bool,
) -> OpenFixture {
    let capabilities = client.call("adl_capabilities", json!({}));
    assert_eq!(capabilities["runtime"], "native");
    assert_eq!(capabilities["adapters"]["desktop"]["available"], true);
    assert_eq!(capabilities["adapters"]["desktop"]["mutations"], !read_only);
    let deadline = Instant::now() + Duration::from_secs(15);
    let target = loop {
        assert!(
            fixture.0.try_wait().unwrap().is_none(),
            "GTK fixture exited"
        );
        let result = client.call("adl_targets", json!({"surface": "desktop"}));
        let targets = result["targets"].as_array().unwrap();
        if !targets.is_empty() {
            assert_eq!(targets.len(), 1, "{result}");
            break targets[0].clone();
        }
        assert!(Instant::now() < deadline, "no GTK fixture discovered");
        thread::sleep(Duration::from_millis(150));
    };
    assert_eq!(target["surface"], "desktop");
    assert_eq!(target["application"], app);
    assert_eq!(target["name"], TITLE);
    assert_eq!(target["read_only"], read_only);
    assert_eq!(
        target["window"]["display_ids"],
        json!([format!("x11:{}", env::var("DISPLAY").unwrap())])
    );
    let session = client.call(
        "adl_open",
        json!({
            "target_id": target["target_id"], "mode": "background_semantic",
        }),
    );
    assert_eq!(session["read_only"], read_only);
    let session = session["session_id"].as_str().unwrap().to_owned();
    let observation = client.call("adl_observe", json!({"session_id":session}));
    let field = name_field(&observation).clone();
    assert_eq!(field["enabled"], true);
    let password = observation["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["role"] == "textbox" && element["sensitive"] == true)
        .expect("a redacted password control");
    assert_eq!(password["name"], "[redacted]");
    assert!(password["value"].is_null(), "{password}");
    OpenFixture {
        session,
        revision: observation["revision"].as_u64().unwrap(),
        field,
    }
}

#[test]
#[ignore = "needs a packaged Linux VSIX and an isolated AT-SPI desktop"]
fn packaged_linux_atspi() {
    assert!(
        env::var_os("DISPLAY").is_some() && env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some(),
        "run this test with native/linux-atspi/tests/run-xvfb.sh"
    );
    let runtime = Runtime::packaged();
    let scratch = Scratch::new();
    let directory = &scratch.0;
    let python = Path::new("/usr/bin/python3").canonicalize().unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../linux-atspi/fixture/fixture.py");
    let app = format!("adl-packaged-fixture-{}", std::process::id());
    let mut fixture = Process(
        command(&python, directory)
            .arg(path)
            .env("ADL_FIXTURE_APP_NAME", &app)
            .env("ADL_FIXTURE_TITLE", TITLE)
            .env("GDK_BACKEND", "x11")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let control = directory.join("control.json");
    write_private(&control, &json!({"epoch": EPOCH, "stopped": false}));
    let launch = directory.join("launch.json");
    let permissions = |mode| {
        json!({
            "desktopAppId": app, "desktopAppPath": python, "operationMode": mode,
        })
        .to_string()
    };
    let mut descriptor = json!({
        "schemaVersion": 2, "owner": OWNER, "generation": "initial", "enabled": true,
        "cwd": directory, "env": {
            "ADL_BUNDLED_HELPER_PATH": runtime.helper, "ADL_BUNDLED_HELPER_SHA256": runtime.helper_digest,
            "ADL_MCP_PERMISSIONS": permissions("read_only"),
            "ADL_OPERATION_CONTROL": control, "ADL_OPERATION_EPOCH": EPOCH,
        },
    });
    write_private(&launch, &descriptor);
    {
        let mut client = Mcp::connect(&runtime, directory, "--managed", &launch);
        let session = open_fixture(&mut client, &mut fixture, &app, true);
        let refused = client.wire(
            "adl_prepare_desktop",
            session.intent("read-only must refuse"),
        );
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Tool adl_prepare_desktop not found"),
            "{refused}"
        );
        session.close(&mut client);
    }

    let configuration = directory.join("native.json");
    write_private(
        &configuration,
        &json!({"desktop": {
            "helper": runtime.helper, "applicationId": app, "applicationPath": python,
            "operationMode": "standard",
        }}),
    );
    {
        let mut client = Mcp::connect(&runtime, directory, "--config", &configuration);
        let session = open_fixture(&mut client, &mut fixture, &app, false);
        let value = "Packaged AT-SPI fixture value";
        let commit = session.prepare(&mut client, value, "ready");
        session.assert_filled(&mut client, commit, value);
        exercise_standard_controls(&mut client, &session);
        session.close(&mut client);
    }

    let denied_value = "Managed Linux fixture denial";
    let approved_value = "Managed Linux fixture approval";
    let broker = Broker::start(EPOCH, &app, [denied_value, approved_value]);
    descriptor["generation"] = json!("managed-ask");
    descriptor["env"]["ADL_MCP_PERMISSIONS"] = json!(permissions("ask"));
    descriptor["env"]["ADL_APPROVAL_URL"] = json!(broker.origin);
    descriptor["env"]["ADL_APPROVAL_TOKEN"] = json!(broker.token);
    descriptor["env"]["ADL_APPROVAL_EPOCH"] = json!(EPOCH);
    write_private(&launch, &descriptor);
    let mut client = Mcp::connect(&runtime, directory, "--managed", &launch);
    assert_eq!(
        client.call("adl_capabilities", json!({}))["operation_mode"],
        "ask"
    );
    let session = open_fixture(&mut client, &mut fixture, &app, false);
    let denied = session.prepare(&mut client, denied_value, "pending");
    assert_eq!(client.call("adl_act", denied.clone())["status"], "pending");
    session.assert_unchanged(&mut client);
    broker.decide(&denied["confirmation_id"], false);
    client.refuse("adl_act", denied, "E_APPROVAL_DENIED");
    session.assert_unchanged(&mut client);
    client.refuse(
        "adl_prepare_desktop",
        session.intent(denied_value),
        "E_APPROVAL_DENIED",
    );
    let approved = session.prepare(&mut client, approved_value, "pending");
    broker.decide(&approved["confirmation_id"], true);
    assert_eq!(
        client.call("adl_approvals", session.reference())["status"],
        "approved"
    );
    session.assert_filled(&mut client, approved, approved_value);
    broker.verify_consumed();
    session.close(&mut client);
    let gone = open_fixture(&mut client, &mut fixture, &app, false);
    fixture.0.kill().unwrap();
    fixture.0.wait().unwrap();
    client.refuse("adl_observe", gone.reference(), "E_TARGET_NOT_FOUND");
    assert_eq!(
        client.call("adl_targets", json!({"surface":"desktop"}))["targets"],
        json!([])
    );
}
