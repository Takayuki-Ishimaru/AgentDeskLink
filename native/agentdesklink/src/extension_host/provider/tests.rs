//! Unit tests of the provider against `FakeVsCode`. The runtime bundle is a
//! fixture directory, the browser detection is replaced, and the operation
//! control file is a real file in a temporary directory.

use super::*;
use crate::extension_host::{
    browser::{Discovery, Installed, fixture_browser},
    host::{ConfigTarget, StateScope},
    runtime::tests::write_native_child,
    settings::{DEFAULTS_STATE, KEY_NAMES},
    testing::{Call, FakeVsCode},
    wire::code,
};
use std::{
    fs,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
};

/// The replaced browser detection: counts and records its calls and can hold
/// a computation in the middle of its setup.
struct Detector {
    calls: AtomicUsize,
    requests: Mutex<Vec<(Option<String>, Option<String>)>>,
    installed: Mutex<Vec<Installed>>,
    hold: AtomicBool,
    entered: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

struct Harness {
    fake: Arc<FakeVsCode>,
    context: Arc<Context>,
    detector: Arc<Detector>,
    entered: Receiver<()>,
    release: Sender<()>,
    bundle: tempfile::TempDir,
    _storage: tempfile::TempDir,
}

#[derive(Clone, Copy)]
struct Options {
    /// The default-value profile: old restrictive defaults unless `fresh`.
    fresh: bool,
    trusted: bool,
    empty: bool,
    helper: bool,
    /// Leave the runtime verification pending and the control thread
    /// unstarted, so a computation that touched either would not return.
    untouched: bool,
    /// The approval broker listens (`approval::start`).
    broker: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            fresh: false,
            trusted: true,
            empty: false,
            helper: true,
            untouched: false,
            broker: true,
        }
    }
}

fn target() -> String {
    format!("{}-{}", runtime::platform(), runtime::arch())
}

impl Harness {
    fn new(settings: &[(&str, Value)]) -> Self {
        Self::with(settings, Options::default())
    }

    fn with(settings: &[(&str, Value)], options: Options) -> Self {
        let fake = FakeVsCode::new();
        for key in KEY_NAMES {
            fake.declare(key, Value::Null);
        }
        // Settings of removed versions, still present in old workspaces.
        fake.declare("nodePath", Value::Null);
        fake.declare("configPath", Value::Null);
        fake.set_memento(
            StateScope::Workspace,
            DEFAULTS_STATE,
            json!(if options.fresh { "fresh" } else { "legacy" }),
        );
        fake.set_memento(StateScope::Global, DEFAULTS_STATE, json!("fresh"));
        for (key, value) in settings {
            fake.user_sets(key, value.clone(), ConfigTarget::Workspace);
        }
        if !options.trusted {
            fake.set_trusted(false);
        }
        if options.empty {
            fake.set_folders(&[]);
        }
        let storage = tempfile::tempdir().unwrap();
        let storage_path = storage.path().canonicalize().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        write_native_child(&bundle.path().join("runtime"), &target(), options.helper);
        let exec = bundle.path().join("host").join("Code.exe");
        fs::create_dir_all(exec.parent().unwrap()).unwrap();
        fs::write(&exec, "host").unwrap();
        let context = fake.context_with(|init| {
            init.global_storage_path = storage_path.to_string_lossy().into_owned();
            init.extension_path = bundle.path().to_string_lossy().into_owned();
            init.exec_path = exec.to_string_lossy().into_owned();
        });
        let (enter, entered) = channel();
        let (release, released) = channel();
        let detector = Arc::new(Detector {
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            installed: Mutex::new(Vec::new()),
            hold: AtomicBool::new(false),
            entered: Mutex::new(enter),
            release: Mutex::new(released),
        });
        let probe = Arc::clone(&detector);
        browser::set_detector_for_test(&context, move |choice, runtime_settings| {
            probe.calls.fetch_add(1, Ordering::SeqCst);
            probe.requests.lock().unwrap().push((
                choice.map(str::to_owned),
                runtime_settings.map(str::to_owned),
            ));
            if probe.hold.load(Ordering::SeqCst) {
                let _ = probe.entered.lock().unwrap().send(());
                let _ = probe
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30));
            }
            crate::browser_host::discover(None, runtime_settings).map_err(str::to_owned)?;
            let installed = probe.installed.lock().unwrap().clone();
            Ok(Discovery {
                selected: installed
                    .iter()
                    .find(|browser| Some(browser.id) == choice && browser.usable)
                    .cloned(),
                installed,
            })
        });
        settings::start(&context);
        policy::start(&context);
        if options.broker {
            approval::start(&context);
        }
        start(&context);
        let harness = Self {
            fake,
            context,
            detector,
            entered,
            release,
            bundle,
            _storage: storage,
        };
        if options.untouched {
            runtime::set_for_test(&harness.context, None);
        } else {
            control::start_for_test(&harness.context);
            harness.verify_bundle();
        }
        harness.fake.take_calls();
        harness
    }

    /// Runs the bundle check as the verification thread would.
    fn verify_bundle(&self) {
        let outcome = runtime::resolve(self.bundle.path(), runtime::platform(), runtime::arch());
        runtime::set_for_test(&self.context, Some(outcome));
    }

    fn executable(&self) -> PathBuf {
        self.bundle.path().join("runtime").join(if cfg!(windows) {
            "agentdesklink.exe"
        } else {
            "agentdesklink"
        })
    }

    fn set(&self, key: &str, value: Value) {
        self.fake.user_sets(key, value, ConfigTarget::Workspace);
    }

    fn definitions(&self) -> Vec<Definition> {
        let context = &self.context;
        within(|| definitions(context, &Cancel::new())).definitions
    }

    fn one(&self) -> Definition {
        let mut definitions = self.definitions();
        assert_eq!(
            definitions.len(),
            1,
            "no definition: {:?}",
            status(&self.context).last_error
        );
        definitions.remove(0)
    }

    fn calls(&self) -> usize {
        self.detector.calls.load(Ordering::SeqCst)
    }

    /// Starts a computation that stops inside its setup until `release`.
    fn held(&self, cancel: &Cancel) -> thread::JoinHandle<Computed> {
        self.detector.hold.store(true, Ordering::SeqCst);
        let (context, cancel) = (Arc::clone(&self.context), cancel.clone());
        let running = thread::spawn(move || definitions(&context, &cancel));
        self.entered
            .recv_timeout(Duration::from_secs(20))
            .expect("the computation reaches the browser detection");
        self.detector.hold.store(false, Ordering::SeqCst);
        running
    }

    fn release(&self) {
        self.release.send(()).unwrap();
    }

    fn epoch(&self) -> String {
        control::read(&self.context).unwrap().epoch
    }
}

/// Fails instead of hanging when a computation waits for something it must
/// not touch.
fn within<T: Send>(action: impl FnOnce() -> T + Send) -> T {
    thread::scope(|scope| {
        let (done, finished) = channel();
        scope.spawn(move || {
            let _ = done.send(action());
        });
        finished
            .recv_timeout(Duration::from_secs(30))
            .expect("the computation returns")
    })
}

fn env<'a>(definition: &'a Definition, key: &str) -> Option<&'a str> {
    definition
        .env
        .get(key)
        .unwrap_or_else(|| panic!("{key} is not in the environment"))
        .as_deref()
}

fn grants(definition: &Definition) -> Value {
    serde_json::from_str(env(definition, "ADL_MCP_PERMISSIONS").unwrap()).unwrap()
}

fn runtime_settings(definition: &Definition) -> Value {
    serde_json::from_str(env(definition, "ADL_MCP_RUNTIME_SETTINGS").unwrap()).unwrap()
}

const ENABLED: (&str, Value) = ("enabled", Value::Bool(true));

// Replaces contract.test.cjs: "MCP is opt-in and absent in empty and untrusted
// windows" and "disabled, untrusted and empty windows never touch the runtime
// bundle".
#[test]
fn disabled_untrusted_and_empty_windows_publish_nothing_and_never_touch_the_runtime() {
    let untouched = Options {
        untouched: true,
        ..Options::default()
    };
    for (settings, options, reason) in [
        (vec![], untouched, None),
        (
            vec![ENABLED],
            Options {
                trusted: false,
                ..untouched
            },
            Some("Workspace is not trusted"),
        ),
        (
            vec![ENABLED],
            Options {
                empty: true,
                ..untouched
            },
            Some("No workspace folder is open"),
        ),
    ] {
        let h = Harness::with(&settings, options);
        // The verification is still pending and the control thread has not
        // run: an answer proves that neither was waited for.
        assert_eq!(runtime::describe(&h.context)["state"], "pending");
        assert!(h.definitions().is_empty());
        let context = &h.context;
        let answer = within(|| provide(context, context.seq(), &Cancel::new())).unwrap();
        assert_eq!(answer, json!({"seq": h.context.seq(), "definitions": []}));
        assert_eq!(h.calls(), 0, "no browser detection");
        assert!(
            !control::control_path(&h.context).exists(),
            "no control file"
        );
        let shown = status(&h.context);
        assert_eq!(shown.last_error.is_some(), reason.is_some());
        if let (Some(error), Some(reason)) = (&shown.last_error, reason) {
            assert!(error.contains(reason), "{error}");
            assert!(!error.contains("Bundled runtime"));
        }
        assert!(!shown.native_runtime && !shown.preparing);
        assert!(
            h.fake.logs().is_empty(),
            "nothing is reported about the bundle"
        );
    }
}

// Replaces contract.test.cjs: "the extension publishes the trusted Rust server
// without a Node runtime or browser installer" (the definition), "an explicit
// restricted profile starts the bundled Rust server and preserves its deny
// permissions", "provider versions stay stable across reads and change only
// when MCP settings refresh" and "stop command and sidebar revoke definitions
// and explicit resume creates a fresh generation".
#[test]
fn a_trusted_enabled_workspace_publishes_the_bundled_server() {
    let h = Harness::new(&[ENABLED]);
    let first = h.one();
    assert_eq!(first.label, "agentdesklink");
    assert_eq!(first.command, h.executable().to_string_lossy());
    assert!(first.args.is_empty());
    assert_eq!(first.cwd_folder, "file:///workspace");
    assert_eq!(env(&first, "ADL_NATIVE_BROWSER_JAVASCRIPT"), Some("1"));
    // Unset whatever the server could inherit.
    for key in [
        "ADL_APPROVAL_URL",
        "ADL_APPROVAL_TOKEN",
        "ADL_APPROVAL_EPOCH",
    ] {
        assert_eq!(env(&first, key), None, "{key}");
    }
    assert!(!first.env.contains_key("ADL_BROWSER_EXECUTABLE"));
    assert!(!first.env.contains_key("PLAYWRIGHT_BROWSERS_PATH"));
    assert!(!first.env.contains_key("ADL_ALLOW_ALL_OPERATIONS"));
    assert_eq!(
        env(&first, "ADL_OPERATION_CONTROL"),
        Some(&*control::control_path(&h.context).to_string_lossy())
    );
    assert_eq!(env(&first, "ADL_OPERATION_EPOCH"), Some(h.epoch().as_str()));
    assert_eq!(
        env(&first, "ADL_MCP_PERMISSIONS"),
        Some(
            r#"{"browserOrigins":[],"browserResourceOrigins":[],"allowPersonalData":false,"desktopAppId":"","desktopAppPath":"","allowAllOperations":false,"operationMode":"read_only","allowPhysicalInput":false,"allowUnredactedImages":false,"allowLoopback":false,"allowPrivateNetwork":false,"allowAllBrowserOrigins":false,"allowAllApplications":false}"#
        )
    );
    assert_eq!(runtime_settings(&first)["sessionTtlMs"], 900_000);
    let (extension, fingerprint) = first.version.split_once('+').unwrap();
    assert_eq!(extension, env!("CARGO_PKG_VERSION"));
    assert_eq!(fingerprint.len(), 16);
    assert!(fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let wire = first.to_json();
    assert_eq!(wire["env"]["ADL_APPROVAL_TOKEN"], Value::Null);
    assert_eq!(wire["cwdFolder"], "file:///workspace");
    assert_eq!(wire["args"], json!([]));
    assert_eq!(first.launch_env().get("ADL_APPROVAL_URL"), None);
    assert_eq!(first.launch_env()["ADL_NATIVE_BROWSER_JAVASCRIPT"], "1");
    let shown = status(&h.context);
    assert!(shown.native_runtime && !shown.approval_available && shown.last_error.is_none());

    // Reads are stable, and a removed setting changes nothing.
    assert_eq!(h.one(), first);
    h.set("nodePath", json!("/opt/another-node"));
    assert_eq!(
        h.one().version,
        first.version,
        "a removed setting is ignored"
    );

    // Stop: nothing is published and the file says so.
    h.fake.take_calls();
    control::emergency_stop(&h.context, &Cancel::new()).unwrap();
    assert!(h.fake.calls().contains(&Call::McpChanged));
    assert!(h.definitions().is_empty());
    assert!(control::read(&h.context).unwrap().stopped);
    assert!(
        status(&h.context)
            .last_error
            .unwrap()
            .contains("緊急停止中")
    );
    assert!(mcp_status(&h.context, true).contains("緊急停止中"));

    // Resume: a fresh epoch and a new version.
    control::resume(&h.context, &Cancel::new()).unwrap();
    let after = h.one();
    assert_ne!(
        env(&after, "ADL_OPERATION_EPOCH"),
        env(&first, "ADL_OPERATION_EPOCH")
    );
    assert_ne!(after.version, first.version);

    // Disabling tells VS Code and withdraws the definition.
    h.fake.take_calls();
    h.set("enabled", json!(false));
    assert!(h.fake.calls().contains(&Call::McpChanged));
    assert!(h.definitions().is_empty());
    assert_eq!(mcp_status(&h.context, false), "MCP は無効です。");
}

// Replaces contract.test.cjs: "fresh settings grant all operations, URLs and
// applications without registration", "a fresh workspace records fresh
// permission defaults" and "an explicitly selected read-only profile survives
// the permissive defaults and completes setup" (what reaches the server).
#[test]
fn the_default_value_profiles_reach_the_server() {
    let fresh = Options {
        fresh: true,
        ..Options::default()
    };
    // Fresh: MCP is on without any setting.
    let h = Harness::with(&[], fresh);
    let granted = grants(&h.one());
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
    assert_eq!(granted["allowPersonalData"], false);
    assert_eq!(granted["browserOrigins"], json!([]));
    assert_eq!(granted["operationMode"], "standard");

    let h = Harness::with(&[ENABLED, ("operationMode", json!("read_only"))], fresh);
    let granted = grants(&h.one());
    assert_eq!(granted["allowAllOperations"], false);
    assert_eq!(granted["allowPhysicalInput"], false);
    assert_eq!(granted["allowAllBrowserOrigins"], true);

    // Legacy: MCP stays off until it is enabled, and omitted grants deny.
    let h = Harness::new(&[]);
    assert!(h.definitions().is_empty());
    let h = Harness::new(&[
        ENABLED,
        ("allowAllOperations", json!(true)),
        ("allowLoopback", json!(true)),
    ]);
    let granted = grants(&h.one());
    assert_eq!(granted["allowAllOperations"], true);
    assert_eq!(granted["allowLoopback"], true);
    assert_eq!(granted["allowAllBrowserOrigins"], false);
    assert_eq!(granted["operationMode"], "read_only");
}

// Replaces contract.test.cjs: "concurrent provider calls coalesce and
// cancellation or races during async setup publish nothing" (the first half:
// two callers, one computation).
#[test]
fn concurrent_calls_join_one_computation() {
    let h = Harness::new(&[ENABLED]);
    let first = h.held(&Cancel::new());
    let second = {
        let context = Arc::clone(&h.context);
        thread::spawn(move || definitions(&context, &Cancel::new()))
    };
    // The second caller is waiting for the first one's result.
    thread::sleep(Duration::from_millis(100));
    assert!(!second.is_finished());
    assert!(status(&h.context).preparing);
    assert_eq!(h.calls(), 1);
    h.release();
    let (first, second) = (first.join().unwrap(), second.join().unwrap());
    assert_eq!(first.definitions.len(), 1);
    assert_eq!(first, second);
    assert_eq!(h.calls(), 1, "one setup served both callers");
    assert!(!status(&h.context).preparing);
    // A later call computes again and finds the same definition.
    assert_eq!(h.one(), first.definitions[0]);
    assert_eq!(h.calls(), 2);
}

// Replaces contract.test.cjs: "concurrent provider calls coalesce and
// cancellation or races during async setup publish nothing" (cancellation).
#[test]
fn a_cancelled_call_publishes_nothing_and_does_not_cancel_the_others() {
    let h = Harness::new(&[ENABLED]);
    // Cancelled before it starts.
    let gone = Cancel::new();
    gone.cancel();
    assert!(definitions(&h.context, &gone).definitions.is_empty());
    assert!(
        provide(&h.context, h.context.seq(), &gone)
            .unwrap_err()
            .is(code::CANCELLED)
    );
    assert_eq!(h.calls(), 0);

    // Cancelled during the setup, while another caller waits for the result.
    let cancel = Cancel::new();
    let cancelled = h.held(&cancel);
    let patient = {
        let context = Arc::clone(&h.context);
        thread::spawn(move || definitions(&context, &Cancel::new()))
    };
    thread::sleep(Duration::from_millis(50));
    cancel.cancel();
    h.release();
    assert!(cancelled.join().unwrap().definitions.is_empty());
    // The other caller computes for itself instead of inheriting the cancel.
    assert_eq!(patient.join().unwrap().definitions.len(), 1);
    assert_eq!(h.calls(), 2);

    // Cancelled while waiting for the runtime verification.
    runtime::set_for_test(&h.context, None);
    let cancel = Cancel::new();
    let waiting = {
        let (context, cancel) = (Arc::clone(&h.context), cancel.clone());
        thread::spawn(move || provide(&context, context.seq(), &cancel))
    };
    thread::sleep(Duration::from_millis(50));
    assert!(!waiting.is_finished());
    cancel.cancel();
    assert!(waiting.join().unwrap().unwrap_err().is(code::CANCELLED));
    h.verify_bundle();
    assert_eq!(
        h.definitions().len(),
        1,
        "a cancelled call leaves nothing behind"
    );
}

// Replaces contract.test.cjs: "concurrent provider calls coalesce and
// cancellation or races during async setup publish nothing" (the races:
// disabled, stopped, trust, folders, disposal, and an obsolete setting) and
// "browser preparation does not block disabling MCP or overwrite newer panel
// settings" (a change is processed while a setup is in progress).
#[test]
fn a_change_during_the_setup_publishes_nothing() {
    type Change = fn(&Harness);
    let changes: [(&str, Change, usize); 8] = [
        ("disabled", |h| h.set("enabled", json!(false)), 0),
        (
            "stopped",
            |h| control::emergency_stop(&h.context, &Cancel::new()).unwrap(),
            0,
        ),
        ("trust", |h| h.fake.set_trusted(false), 0),
        ("no folder", |h| h.fake.set_folders(&[]), 0),
        (
            "another folder",
            |h| h.fake.set_folders(&["/workspace", "/new"]),
            0,
        ),
        ("disposed", |h| shutdown(&h.context), 0),
        ("policy", |h| h.set("allowLoopback", json!(true)), 0),
        // A setting of a removed version no longer affects the setup.
        (
            "obsolete setting",
            |h| h.set("configPath", json!("other-policy.json")),
            1,
        ),
    ];
    for (name, change, expected) in changes {
        let h = Harness::new(&[ENABLED]);
        let running = h.held(&Cancel::new());
        change(&h);
        h.release();
        assert_eq!(
            running.join().unwrap().definitions.len(),
            expected,
            "{name}"
        );
        if expected == 0 {
            assert!(!status(&h.context).native_runtime, "{name}");
        }
    }
}

// Replaces contract.test.cjs: "a missing or incomplete runtime, an unsupported
// platform and a Node bundle fail closed".
#[test]
fn a_missing_or_incomplete_runtime_fails_closed_and_a_repair_is_picked_up() {
    type Damage = fn(&Harness);
    let cases: [(&str, Damage); 5] = [
        ("no bundle", |h| {
            fs::remove_dir_all(h.bundle.path().join("runtime")).unwrap()
        }),
        ("no executable", |h| {
            fs::remove_file(h.executable()).unwrap()
        }),
        ("another target", |h| {
            let file = h.bundle.path().join("runtime").join("manifest.json");
            let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            manifest["target"] = json!("linux-ia32");
            fs::write(file, manifest.to_string()).unwrap();
        }),
        ("no helper", |h| {
            fs::remove_dir_all(h.bundle.path().join("runtime").join("helper")).unwrap()
        }),
        ("a Node bundle", |h| {
            let file = h.bundle.path().join("runtime").join("manifest.json");
            let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            manifest["schemaVersion"] = json!(2);
            fs::write(file, manifest.to_string()).unwrap();
        }),
    ];
    for (name, damage) in cases {
        let h = Harness::new(&[ENABLED]);
        damage(&h);
        h.verify_bundle();
        assert!(h.definitions().is_empty(), "{name}");
        let shown = status(&h.context);
        let error = shown.last_error.expect(name);
        assert!(error.contains("Bundled runtime"), "{name}: {error}");
        assert!(!shown.native_runtime, "{name}");
        assert_eq!(h.calls(), 0, "{name}: no browser is looked for");
        assert!(
            h.fake
                .logs()
                .iter()
                .any(|line| line.contains("startup failed_stage=runtime_resolution")),
            "{name}"
        );
        assert_eq!(
            mcp_status(&h.context, false),
            "設定を確認してください。MCP は提供されていません。"
        );
        assert_eq!(mcp_error(&h.context), Some(error));
    }
    // A repaired bundle is published by the next setup attempt.
    let h = Harness::new(&[ENABLED]);
    let executable = fs::read(h.executable()).unwrap();
    fs::remove_file(h.executable()).unwrap();
    h.verify_bundle();
    assert!(h.definitions().is_empty());
    fs::write(h.executable(), executable).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(h.executable(), fs::Permissions::from_mode(0o755)).unwrap();
    }
    h.fake.take_calls();
    h.verify_bundle();
    invalidate(&h.context);
    assert!(h.fake.calls().contains(&Call::McpChanged));
    assert_eq!(h.one().command, h.executable().to_string_lossy());
    assert_eq!(status(&h.context).last_error, None);
}

// Replaces contract.test.cjs: "native VSIX passes its verified desktop helper
// while excluding the editor from approval" (the helper in the environment)
// and runtime.test.cjs: "a runtime without a desktop helper resolves with an
// empty environment" (as published).
#[test]
fn the_verified_helper_and_its_digest_are_published() {
    let h = Harness::new(&[ENABLED]);
    let definition = h.one();
    let helper = env(&definition, "ADL_BUNDLED_HELPER_PATH").unwrap();
    assert!(PathBuf::from(helper).is_file());
    assert!(PathBuf::from(helper).starts_with(h.bundle.path().join("runtime").join("helper")));
    let digest = env(&definition, "ADL_BUNDLED_HELPER_SHA256").unwrap();
    assert_eq!(digest, runtime::tests::sha256(&fs::read(helper).unwrap()));
    assert_eq!(status(&h.context).helper, Some(PathBuf::from(helper)));

    let bare = Harness::with(
        &[ENABLED],
        Options {
            helper: false,
            ..Options::default()
        },
    );
    let definition = bare.one();
    assert_eq!(env(&definition, "ADL_BUNDLED_HELPER_PATH"), None);
    assert_eq!(env(&definition, "ADL_BUNDLED_HELPER_SHA256"), None);
    assert_eq!(status(&bare.context).helper, None);
}

fn validator(
    check: impl Fn(&str, &str) -> Option<(String, String)> + Send + Sync + 'static,
) -> DesktopValidator {
    Arc::new(check)
}

// Replaces contract.test.cjs: "native VSIX honours the All tier and the
// wildcard origin grant as configured" (the approval environment), "an
// explicit restricted profile ... receives no approval endpoint", "Ask broker
// is withheld when physical native control targets the VS Code host", "Ask
// broker is withheld when a semantic-only native target is the VS Code host",
// "native VSIX passes its verified desktop helper while excluding the editor
// from approval" and "native VSIX never publishes credentials before the
// rotation acknowledgment" (as far as the provider is concerned: credentials
// come only from the broker, for the current epoch, and a rotation while they
// are fetched publishes nothing).
#[test]
fn approval_credentials_are_published_only_when_an_approval_can_be_trusted() {
    let app = |h: &Harness| {
        h.bundle
            .path()
            .join("fixture-app.exe")
            .to_string_lossy()
            .into_owned()
    };

    // Read-only and standard tiers ask for nothing.
    let h = Harness::new(&[ENABLED, ("operationMode", json!("standard"))]);
    assert_eq!(env(&h.one(), "ADL_APPROVAL_URL"), None);
    assert!(!approval::available(&h.context));

    // Ask with a safe application.
    h.set("desktopAppId", json!("fixture"));
    h.set("desktopAppPath", json!(app(&h)));
    h.set("operationMode", json!("ask"));
    let asking = h.one();
    assert!(
        env(&asking, "ADL_APPROVAL_URL")
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let token = env(&asking, "ADL_APPROVAL_TOKEN").unwrap().to_owned();
    assert_eq!(token.len(), 43);
    assert_eq!(
        env(&asking, "ADL_APPROVAL_EPOCH"),
        env(&asking, "ADL_OPERATION_EPOCH")
    );
    assert!(status(&h.context).approval_available);
    assert!(approval::available(&h.context));
    assert_eq!(mcp_error(&h.context), None);
    assert_eq!(mcp_status(&h.context, false), NATIVE_STATUS);

    // A policy change revokes the token; the next definition carries a new one.
    h.set("browserOrigins", json!(["https://example.com"]));
    assert!(!approval::available(&h.context));
    assert!(!status(&h.context).approval_available);
    let renewed = h.one();
    let fresh = env(&renewed, "ADL_APPROVAL_TOKEN").unwrap();
    assert_ne!(fresh, token);
    assert_eq!(
        env(&renewed, "ADL_APPROVAL_EPOCH"),
        env(&renewed, "ADL_OPERATION_EPOCH")
    );

    // The All tier receives the approval host for the human handoff.
    h.set("allowAllOperations", json!(true));
    h.set("operationMode", json!("standard"));
    let all = h.one();
    assert_eq!(
        env(&all, "ADL_APPROVAL_EPOCH"),
        env(&all, "ADL_OPERATION_EPOCH")
    );

    // The editor itself as the target: no approval host at either tier.
    h.set("desktopAppId", json!("com.microsoft.vscode"));
    h.set("desktopAppPath", json!(h.context.init.exec_path.clone()));
    let with_editor = h.one();
    assert_eq!(
        env(&with_editor, "ADL_APPROVAL_TOKEN"),
        None,
        "the All tier also protects the host"
    );
    assert!(env(&with_editor, "ADL_BUNDLED_HELPER_PATH").is_some());
    // No approval is asked at the All tier, so there is nothing to report.
    assert_eq!(mcp_error(&h.context), None);
    h.set("allowAllOperations", json!(false));
    h.set("operationMode", json!("ask"));
    let asking = h.one();
    assert_eq!(env(&asking, "ADL_APPROVAL_URL"), None);
    assert!(!status(&h.context).approval_available);
    // What the broker's gate is told: a request for this epoch is not current
    // while the target can operate the approval host.
    let facts = |h: &Harness| {
        let epoch = h.epoch();
        h.context
            .state
            .with(|host| policy::approval_facts(host, &h.context.init, &epoch))
    };
    assert!(!facts(&h).current);
    assert_eq!(facts(&h).applications, ["com.microsoft.vscode"]);
    let conflict = mcp_error(&h.context).unwrap();
    assert!(conflict.contains("native target can control the VS Code host"));
    assert_eq!(mcp_status(&h.context, false), conflict);
    let reasons = panel_permissions(&h.context, false)["effective"]["reasons"].clone();
    assert!(reasons.as_array().unwrap().iter().any(|reason| {
        reason
            .as_str()
            .unwrap()
            .contains("click its approval dialog")
    }));

    // Without a helper nothing can operate the host.
    let bare = Harness::with(
        &[
            ENABLED,
            ("operationMode", json!("ask")),
            ("desktopAppId", json!("com.microsoft.vscode")),
            ("desktopAppPath", json!("/apps/code")),
        ],
        Options {
            helper: false,
            ..Options::default()
        },
    );
    assert!(env(&bare.one(), "ADL_APPROVAL_URL").is_some());

    // No broker, a gate that never says current, a stopped operation: nothing
    // is published.
    let none = Harness::with(
        &[ENABLED, ("operationMode", json!("ask"))],
        Options {
            broker: false,
            ..Options::default()
        },
    );
    assert_eq!(env(&none.one(), "ADL_APPROVAL_URL"), None);
    let h = Harness::new(&[ENABLED, ("operationMode", json!("ask"))]);
    struct Refusing;
    impl approval::Gate for Refusing {
        fn facts(&self, _: &host::Host, _: &host::Init, _: &str) -> approval::Facts {
            approval::Facts::default()
        }
    }
    approval::set_gate(&h.context, Arc::new(Refusing));
    assert_eq!(env(&h.one(), "ADL_APPROVAL_TOKEN"), None);
    assert!(!status(&h.context).approval_available);
}

// Replaces contract.test.cjs: "native VSIX requires a supported helper and
// valid explicit app for the managed window-image grant" (what a launch
// receives; the panel's own writes are P5's).
#[test]
fn window_images_need_a_supported_helper_and_a_verified_application() {
    let supported = cfg!(any(windows, target_os = "macos"));
    let h = Harness::new(&[ENABLED, ("allowUnredactedImages", json!(true))]);
    let app = h
        .bundle
        .path()
        .join("image-fixture.exe")
        .to_string_lossy()
        .into_owned();
    // No application is configured.
    assert_eq!(grants(&h.one())["allowUnredactedImages"], false);

    // An application, but nothing can validate it yet.
    h.set("desktopAppId", json!("image-fixture"));
    h.set("desktopAppPath", json!(app.clone()));
    assert_eq!(grants(&h.one())["allowUnredactedImages"], false);

    // The validator accepts exactly the saved pair.
    let known = app.clone();
    set_desktop_validator(
        &h.context,
        validator(move |id, path| {
            (path.trim() == known).then(|| (id.trim().to_owned(), path.trim().to_owned()))
        }),
    );
    assert_eq!(grants(&h.one())["allowUnredactedImages"], supported);
    let current = settings::mcp_permissions(&settings::current(&h.context));
    assert_eq!(has_image_target(&h.context, &current), supported);
    assert_eq!(can_enable_window_images(&h.context, &current), supported);
    let summary = panel_permissions(&h.context, false);
    assert_eq!(summary["effective"]["allowUnredactedImages"], supported);
    assert_eq!(summary["nativeControls"]["windowImagesEditable"], true);

    // A different pathname cannot borrow validation from its trimmed form.
    h.set("desktopAppPath", json!(format!("{app} ")));
    assert_eq!(grants(&h.one())["allowUnredactedImages"], false);
    let current = settings::mcp_permissions(&settings::current(&h.context));
    assert!(!can_enable_window_images(&h.context, &current));

    // The application disappears: the next launch does not get the grant.
    h.set("desktopAppPath", json!(app.clone()));
    set_desktop_validator(&h.context, validator(|_, _| None));
    assert_eq!(grants(&h.one())["allowUnredactedImages"], false);
    assert_eq!(
        panel_permissions(&h.context, false)["effective"]["allowUnredactedImages"],
        false
    );

    // A malformed grant denies everything and names the setting.
    h.set("allowUnredactedImages", json!("malformed"));
    assert_eq!(grants(&h.one())["allowUnredactedImages"], false);
    let reasons = panel_permissions(&h.context, false)["effective"]["reasons"].to_string();
    assert!(
        reasons.contains("agentdesklink.allowUnredactedImages"),
        "{reasons}"
    );
    assert!(reasons.contains("All grants are denied"));

    // "All applications" names no single application to validate.
    let broad = Harness::new(&[
        ENABLED,
        ("allowUnredactedImages", json!(true)),
        ("allowAllApplications", json!(true)),
    ]);
    assert_eq!(grants(&broad.one())["allowUnredactedImages"], supported);
    assert_eq!(
        status(&broad.context).image_target,
        supported.then(|| ("*".to_owned(), String::new()))
    );

    // Without the helper there is nothing to capture with.
    let bare = Harness::with(
        &[
            ENABLED,
            ("allowUnredactedImages", json!(true)),
            ("allowAllApplications", json!(true)),
        ],
        Options {
            helper: false,
            ..Options::default()
        },
    );
    assert_eq!(grants(&bare.one())["allowUnredactedImages"], false);
}

// Replaces contract.test.cjs: "native VSIX resolves saved and manual browser
// choices through the Rust executable", "native VSIX publishes explicit proxy
// settings to the Rust server", "native VSIX publishes an explicit visible
// browser setting to the Rust server", "browserProxyConnectByHostname is a
// trusted per-workspace boolean that defaults to off" and "the proxy hostname
// mode is saved in the workspace, passed to the server with the runtime
// settings and revokes the policy" (what the provider publishes).
#[test]
fn browser_choices_and_runtime_settings_reach_the_server_and_the_detection() {
    let h = Harness::new(&[ENABLED, ("autoUpdate", json!(false))]);
    let edge = fixture_browser("msedge", "/opt/native-discovery-fixture/msedge");
    *h.detector.installed.lock().unwrap() = vec![edge.clone()];
    let last = |h: &Harness| h.detector.requests.lock().unwrap().last().cloned().unwrap();

    // Automatic: the server looks for a browser itself.
    let automatic = h.one();
    assert!(!automatic.env.contains_key("ADL_BROWSER_EXECUTABLE"));
    let (choice, runtime) = last(&h);
    assert_eq!(choice, None);
    let sent: Value = serde_json::from_str(&runtime.unwrap()).unwrap();
    assert_eq!(sent["browserHeadless"], true);
    assert_eq!(sent, runtime_settings(&automatic));
    assert_eq!(browser::in_use(&h.context), None);
    assert_eq!(browser::installed(&h.context), std::slice::from_ref(&edge));

    // A stale saved value is passed on and selects nothing.
    h.context
        .update_state(
            StateScope::Global,
            browser::CHOICE_KEY,
            json!("/forbidden/browser.exe"),
        )
        .unwrap();
    let expired = h.one();
    assert_eq!(last(&h).0.as_deref(), Some("/forbidden/browser.exe"));
    assert!(!expired.env.contains_key("ADL_BROWSER_EXECUTABLE"));

    // A manual choice.
    browser::use_installed(&h.context, "msedge").unwrap();
    let selected = h.one();
    assert_eq!(last(&h).0.as_deref(), Some("msedge"));
    assert_eq!(
        env(&selected, "ADL_BROWSER_EXECUTABLE"),
        Some(edge.executable_path.as_str())
    );
    assert_eq!(browser::in_use(&h.context), Some(edge));
    assert_eq!(
        browser::panel_view(&h.context)["using"]["path"],
        "/opt/native-discovery-fixture/msedge"
    );
    assert_ne!(selected.version, automatic.version);

    browser::clear_choice(&h.context).unwrap();
    assert!(!h.one().env.contains_key("ADL_BROWSER_EXECUTABLE"));
    assert_eq!(browser::in_use(&h.context), None);

    // Proxy and visibility settings travel with the runtime settings, to the
    // detection and to the server, and each change renews the definition.
    let before = h.one();
    h.set("browserProxyServer", json!("https://proxy.example:8443"));
    let proxied = h.one();
    assert_eq!(
        runtime_settings(&proxied)["browserProxyServer"],
        "https://proxy.example:8443"
    );
    assert_ne!(
        runtime_settings(&proxied)["browserProxyConnectByHostname"],
        true,
        "off by default"
    );
    assert_ne!(proxied.version, before.version);
    h.fake.take_calls();
    h.set("browserProxyConnectByHostname", json!(true));
    assert!(h.fake.calls().contains(&Call::McpChanged));
    let by_hostname = h.one();
    for encoded in [
        last(&h).1.unwrap(),
        env(&by_hostname, "ADL_MCP_RUNTIME_SETTINGS")
            .unwrap()
            .to_owned(),
    ] {
        let runtime: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(runtime["browserProxyServer"], "https://proxy.example:8443");
        assert_eq!(runtime["browserProxyConnectByHostname"], true);
    }
    assert_ne!(by_hostname.version, proxied.version);
    assert_ne!(
        env(&by_hostname, "ADL_OPERATION_EPOCH"),
        env(&proxied, "ADL_OPERATION_EPOCH")
    );
    h.set("browserProxyConnectByHostname", json!(false));
    assert_ne!(
        runtime_settings(&h.one())["browserProxyConnectByHostname"],
        true
    );
    h.set("browserHeadless", json!(false));
    let visible = h.one();
    assert_eq!(runtime_settings(&visible)["browserHeadless"], false);
    let sent: Value = serde_json::from_str(&last(&h).1.unwrap()).unwrap();
    assert_eq!(sent["browserHeadless"], false);

    // Settings the runtime cannot use: nothing is published and no browser
    // is looked for.
    let calls = h.calls();
    h.set("sessionIdleMinutes", json!(0));
    assert!(h.definitions().is_empty());
    assert_eq!(
        status(&h.context).last_error.as_deref(),
        Some(settings::INVALID_RUNTIME_SETTINGS)
    );
    assert_eq!(h.calls(), calls);
    h.set("sessionIdleMinutes", json!(30));
    assert_eq!(runtime_settings(&h.one())["sessionTtlMs"], 1_800_000);
}

// Replaces contract.test.cjs: "saved invalid permission settings deny grants,
// report the key and clear after repair", "panel saves exact resource origins
// and trusted boolean grants with default-deny env transport" (the transport)
// and "consequential label lists are trusted window settings: declared,
// transported, validated, and a change revokes the policy".
#[test]
fn grants_are_transported_as_saved_and_invalid_ones_deny_everything() {
    let h = Harness::new(&[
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
    ]);
    let plain = grants(&h.one());
    assert_eq!(
        plain["browserOrigins"],
        json!(["http://127.0.0.1:4000", "https://example.com"])
    );
    assert_eq!(
        plain["browserResourceOrigins"],
        json!(["https://cdn.example"])
    );
    for key in ["allowLoopback", "allowPrivateNetwork", "allowPersonalData"] {
        assert_eq!(plain[key], true, "{key}");
    }
    // Defaults add nothing to the transported grants.
    assert!(plain.get("consequentialAllowLabels").is_none());
    assert!(plain.get("consequentialDenyLabels").is_none());

    h.set("consequentialAllowLabels", json!(["Delete"]));
    h.set("consequentialDenyLabels", json!(["Sort order"]));
    let labelled = grants(&h.one());
    assert_eq!(labelled["consequentialAllowLabels"], json!(["Delete"]));
    assert_eq!(labelled["consequentialDenyLabels"], json!(["Sort order"]));
    // A change revokes the policy: the epoch is renewed.
    for (key, first) in [
        ("consequentialAllowLabels", "Delete"),
        ("consequentialDenyLabels", "Sort order"),
    ] {
        let before = h.one();
        let extra = format!("Extra {key}");
        h.set(key, json!([first, extra]));
        let after = h.one();
        assert_ne!(
            env(&after, "ADL_OPERATION_EPOCH"),
            env(&before, "ADL_OPERATION_EPOCH"),
            "{key}"
        );
        assert!(
            grants(&after)[key]
                .as_array()
                .unwrap()
                .contains(&json!(extra)),
            "{key}"
        );
    }

    // A malformed list denies every grant instead of yielding a partial one.
    let many: Vec<String> = (0..65).map(|index| format!("label {index}")).collect();
    h.set("consequentialDenyLabels", json!(many));
    let denied = grants(&h.one());
    assert_eq!(denied["browserOrigins"], json!([]));
    assert_eq!(denied["allowLoopback"], false);
    assert!(denied.get("consequentialAllowLabels").is_none());
    let error = mcp_error(&h.context).unwrap();
    assert!(
        error.contains("agentdesklink.consequentialDenyLabels"),
        "{error}"
    );
    assert_eq!(
        mcp_status(&h.context, false),
        "権限設定が無効です。修正するまですべての権限を拒否します。"
    );
    h.set("consequentialDenyLabels", json!([]));

    for (key, bad, good, named) in [
        (
            "desktopAppId",
            json!("test.app"),
            json!(""),
            "desktopAppPath",
        ),
        (
            "browserOrigins",
            json!(["https://example.com/path"]),
            json!(["https://example.com"]),
            "browserOrigins",
        ),
    ] {
        h.set(key, bad);
        let error = mcp_error(&h.context).unwrap();
        assert!(error.contains(&format!("agentdesklink.{named}")), "{error}");
        assert!(error.contains("expected") && error.contains("All grants"));
        let denied = grants(&h.one());
        assert_eq!(denied["browserOrigins"], json!([]));
        assert_eq!(denied["allowAllOperations"], false);
        h.set(key, good);
        assert_eq!(
            mcp_error(&h.context),
            None,
            "cleared after the repair of {key}"
        );
    }
}

// New with the sidecar (design 2.3 and docs/EXTENSION_HOST_PROTOCOL.md
// section 5): the answer names the `seq` it is valid for, and nothing
// computed for an older state is put on the wire. Replaces the guarantee of
// `current()` in "concurrent provider calls coalesce and cancellation or
// races during async setup publish nothing".
#[test]
fn an_answer_names_the_seq_it_is_valid_for() {
    let h = Harness::new(&[ENABLED]);
    let seq = h.context.seq();
    let first = provide(&h.context, seq, &Cancel::new()).unwrap();
    assert_eq!(first["seq"], seq);
    assert_eq!(first["definitions"].as_array().unwrap().len(), 1);

    // A change that is not part of the policy: the request was sent for the
    // older `seq`, the answer is valid for (and names) the newer one.
    h.fake.take_calls();
    h.fake
        .user_sets("autoUpdate", json!(false), ConfigTarget::Global);
    assert!(
        h.fake.calls().contains(&Call::McpChanged),
        "VS Code is told to ask again"
    );
    let later = provide(&h.context, seq, &Cancel::new()).unwrap();
    assert_eq!(later["seq"], seq + 1);
    assert_eq!(later["definitions"], first["definitions"]);

    // The shim is ahead of the sidecar (its change has not arrived yet):
    // nothing computed for the older snapshot is sent.
    h.fake.set_notify(false);
    h.fake
        .user_sets("enabled", json!(false), ConfigTarget::Workspace);
    let ahead = provide(&h.context, seq + 2, &Cancel::new()).unwrap();
    assert_eq!(ahead, json!({"seq": seq + 1, "definitions": []}));
    h.fake
        .deliver(crate::extension_host::host::Cause::Config, &["enabled"]);
    h.fake.set_notify(true);
    assert_eq!(
        provide(&h.context, seq + 2, &Cancel::new()).unwrap(),
        json!({"seq": seq + 2, "definitions": []})
    );

    // Settings change while a definition is computed.
    h.set("enabled", json!(true));
    let seq = h.context.seq();
    let held = |h: &Harness| {
        h.detector.hold.store(true, Ordering::SeqCst);
        let context = Arc::clone(&h.context);
        let running = thread::spawn(move || provide(&context, seq, &Cancel::new()));
        h.entered.recv_timeout(Duration::from_secs(20)).unwrap();
        h.detector.hold.store(false, Ordering::SeqCst);
        running
    };
    // Not part of the policy: the definition is still valid, for the new seq.
    let running = held(&h);
    h.fake
        .user_sets("checkForUpdates", json!(false), ConfigTarget::Global);
    h.release();
    let answer = running.join().unwrap().unwrap();
    assert_eq!(answer["seq"], seq + 1);
    assert_eq!(answer["definitions"].as_array().unwrap().len(), 1);
    // Part of the policy: nothing is published for the old state.
    let running = held(&h);
    h.set("allowLoopback", json!(true));
    h.release();
    let answer = running.join().unwrap().unwrap();
    assert_eq!(answer["definitions"], json!([]));
    assert!(answer["seq"].as_u64().unwrap() <= h.context.seq());
    // The next request gets the definition for the new policy.
    let answer = provide(&h.context, h.context.seq(), &Cancel::new()).unwrap();
    assert_eq!(answer["seq"], h.context.seq());
    let permissions = answer["definitions"][0]["env"]["ADL_MCP_PERMISSIONS"]
        .as_str()
        .unwrap();
    assert!(permissions.contains(r#""allowLoopback":true"#));
}

// Replaces contract.test.cjs: "the extension publishes the trusted Rust server
// without a Node runtime or browser installer" (the panel state), "native VSIX
// honours the All tier and the wildcard origin grant as configured" (the
// effective tier) and "stop stays available in untrusted and empty windows
// and ignores removed UI messages" (the status while stopped).
#[test]
fn the_panel_summary_follows_the_published_definition() {
    let h = Harness::with(
        &[
            ENABLED,
            (
                "browserOrigins",
                json!(["http://127.0.0.1:4000", "https://example.com"]),
            ),
            (
                "browserResourceOrigins",
                json!(["https://static.example.com"]),
            ),
            ("allowLoopback", json!(true)),
            ("operationMode", json!("standard")),
            ("allowAllOperations", json!(false)),
        ],
        Options {
            helper: false,
            ..Options::default()
        },
    );
    h.one();
    let summary = panel_permissions(&h.context, false);
    let effective = &summary["effective"];
    assert_eq!(effective["operationMode"], "standard");
    assert_eq!(summary["nativeControls"]["selectedMode"], "standard");
    assert_eq!(
        effective["browserOrigins"],
        json!(["http://127.0.0.1:4000", "https://example.com"])
    );
    assert_eq!(
        effective["browserResourceOrigins"],
        json!(["https://static.example.com"])
    );
    assert_eq!(effective["desktopAppId"], "");
    assert_eq!(effective["allowLoopback"], true);
    for key in [
        "allowAllOperations",
        "allowAllBrowserOrigins",
        "allowAllApplications",
        "allowPrivateNetwork",
        "allowPersonalData",
        "allowPhysicalInput",
        "allowUnredactedImages",
    ] {
        assert_eq!(effective[key], false, "{key}");
    }
    let status_line = mcp_status(&h.context, false);
    assert!(status_line.contains("acts within the selected permission tier"));
    let reasons = effective["reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 2);
    assert_eq!(reasons[0], json!(status_line));
    assert!(
        reasons[1]
            .as_str()
            .unwrap()
            .contains("no desktop helper for the Rust runtime")
    );
    assert_eq!(summary["requested"]["operationMode"], "standard");

    h.set("browserOrigins", json!(["invalid origin"]));
    let invalid = panel_permissions(&h.context, false);
    assert_eq!(invalid["effective"]["browserOrigins"], json!([]));
    let reasons = invalid["effective"]["reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 3);
    assert!(
        reasons[2]
            .as_str()
            .unwrap()
            .contains("agentdesklink.browserOrigins")
    );
    assert!(
        reasons[2]
            .as_str()
            .unwrap()
            .contains("All grants are denied")
    );

    // The All tier as configured.
    let all = Harness::new(&[
        ENABLED,
        ("browserOrigins", json!(["https://example.com"])),
        ("allowAllBrowserOrigins", json!(true)),
        ("operationMode", json!("standard")),
        ("allowAllOperations", json!(true)),
    ]);
    all.one();
    let summary = panel_permissions(&all.context, false);
    assert_eq!(summary["effective"]["operationMode"], "all");
    assert_eq!(summary["nativeControls"]["selectedMode"], "all");
    assert_eq!(summary["effective"]["allowAllOperations"], true);
    assert_eq!(summary["effective"]["allowAllBrowserOrigins"], true);
    // While stopped nothing is in effect.
    let stopped = panel_permissions(&all.context, true);
    assert_eq!(stopped["effective"]["operationMode"], "read_only");
    assert_eq!(stopped["effective"]["allowAllBrowserOrigins"], false);
    assert_eq!(stopped["nativeControls"]["selectedMode"], "all");

    // The status line in windows that cannot run MCP.
    for (options, text) in [
        (
            Options {
                trusted: false,
                ..Options::default()
            },
            "ワークスペースを信頼すると MCP を利用できます。",
        ),
        (
            Options {
                empty: true,
                ..Options::default()
            },
            "フォルダーを開くと MCP を利用できます。",
        ),
    ] {
        let h = Harness::with(&[ENABLED], options);
        assert_eq!(mcp_status(&h.context, false), text);
        // The stop works there too.
        control::emergency_stop(&h.context, &Cancel::new()).unwrap();
        assert!(control::stopped(&h.context));
        control::resume(&h.context, &Cancel::new()).unwrap();
        assert!(!control::stopped(&h.context));
    }
}

// The contract of `invalidate`: callable while the state lock is held.
#[test]
fn invalidation_inside_the_state_lock_takes_effect_when_the_lock_is_free() {
    let h = Harness::new(&[ENABLED]);
    let first = h.one();
    h.fake.take_calls();
    h.context.state.with(|_| invalidate(&h.context));
    let deadline = Instant::now() + Duration::from_secs(10);
    while status(&h.context).native_runtime {
        assert!(Instant::now() < deadline, "the definition is withdrawn");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(h.fake.calls().contains(&Call::McpChanged));
    assert_ne!(h.one().version, first.version);
    // After shutdown nothing is published any more.
    shutdown(&h.context);
    assert!(h.definitions().is_empty());
}
