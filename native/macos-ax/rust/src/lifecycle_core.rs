//! Fixed application lifecycle (`--lifecycle-enabled`): status, launch, quit
//! of the single configured application. No caller-supplied commands,
//! arguments, documents or URLs.
//!
//! The logic is generic over a `LifecycleHost` so that it runs against a fake
//! host on any Unix machine; `mac::lifecycle` supplies the AppKit host.
use crate::failure::{fail, fail_uncertain, Failure, Outcome};
use crate::lifecycle::{
    adl_mac_lifecycle_action, adl_mac_lifecycle_created_after, adl_mac_lifecycle_identity_matches,
    Action,
};
use crate::request::InputCancellation;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const LAUNCH_SECONDS: f64 = 3.5;
const QUIT_SECONDS: f64 = 3.0;
const POLL_SECONDS: f64 = 0.01;

/// The `application` operation. `check` is invoked before each side effect and
/// after completion to re-verify focus.
pub trait ApplicationControl {
    fn request(&self, action: &str, check: &mut dyn FnMut() -> Outcome<()>) -> Outcome<Value>;
}

/// Delivered on an arbitrary thread when the launch completes.
pub type LaunchFinish<A> = Box<dyn Fn(Option<A>, Option<Failure>) + Send + Sync>;

pub trait LifecycleHost: Send + Sync + 'static {
    type App: Clone + Send + Sync + 'static;

    fn running_applications(&self) -> Outcome<Vec<Self::App>>;
    fn application(&self, pid: i32) -> Option<Self::App>;
    fn frontmost_pid(&self) -> Option<i32>;
    /// Kernel start stamp `seconds:microseconds`.
    fn process_start(&self, pid: i32) -> Option<String>;
    fn pid(&self, app: &Self::App) -> i32;
    fn is_terminated(&self, app: &Self::App) -> bool;
    fn bundle_identifier(&self, app: &Self::App) -> Option<String>;
    /// Executable path with symlinks resolved.
    fn executable_path(&self, app: &Self::App) -> Option<String>;
    /// Bundle identifier and resolved executable path of the bundle directory.
    fn bundle_identity(&self, bundle_path: &str) -> Option<(String, String)>;
    /// Submit a background launch. `finish` is called once, on any thread.
    fn launch(&self, bundle_path: &str, finish: LaunchFinish<Self::App>) -> Outcome<()>;
    fn terminate(&self, app: &Self::App) -> bool;
    fn no_edited_documents(&self, pid: i32) -> bool;
    /// Pump the main run loop for at most `seconds`.
    fn wait(&self, seconds: f64);
    /// Monotonic seconds (`systemUptime`).
    fn uptime(&self) -> f64;
    /// Seconds since the Unix epoch.
    fn unix_time(&self) -> f64;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedApplicationIdentity {
    pub pid: i32,
    pub started: String,
}

impl ManagedApplicationIdentity {
    pub fn matches(&self, pid: i32, started: Option<&str>) -> bool {
        let Some(started) = started else {
            return false;
        };
        unsafe {
            adl_mac_lifecycle_identity_matches(
                self.pid,
                self.started.as_ptr().cast(),
                self.started.len(),
                pid,
                started.as_ptr().cast(),
                started.len(),
            )
        }
    }

    pub fn created_after(&self, earliest: f64, excluding: &HashSet<i32>) -> bool {
        unsafe {
            adl_mac_lifecycle_created_after(
                self.started.as_ptr().cast(),
                self.started.len(),
                earliest,
                excluding.contains(&self.pid),
            )
        }
    }
}

/// Ownership is published under a lock before the waiter reads it.
#[derive(Default)]
pub struct ManagedApplicationOwnership(Mutex<Option<ManagedApplicationIdentity>>);

impl ManagedApplicationOwnership {
    pub fn identity(&self) -> Option<ManagedApplicationIdentity> {
        self.0.lock().unwrap().clone()
    }

    pub fn set(&self, identity: Option<ManagedApplicationIdentity>) {
        *self.0.lock().unwrap() = identity;
    }
}

/// Publish-once launch result, readable from the waiting thread.
pub struct ApplicationLaunchCompletion<A> {
    stored: Mutex<Option<Result<A, Failure>>>,
}

impl<A> Default for ApplicationLaunchCompletion<A> {
    fn default() -> Self {
        Self {
            stored: Mutex::new(None),
        }
    }
}

impl<A: Clone> ApplicationLaunchCompletion<A> {
    pub fn finish(&self, app: Option<A>, error: Option<Failure>) {
        let mut stored = self.stored.lock().unwrap();
        if stored.is_some() {
            return;
        }
        *stored = Some(match (app, error) {
            (Some(app), None) => Ok(app),
            (_, error) => Err(error.unwrap_or(fail("E_BACKEND_UNAVAILABLE"))),
        });
    }

    pub fn result(&self) -> Option<Result<A, Failure>> {
        self.stored.lock().unwrap().clone()
    }
}

pub struct ApplicationLifecycle<H: LifecycleHost> {
    host: Arc<H>,
    app_id: String,
    app_path: String,
    enabled: bool,
    ownership: Arc<ManagedApplicationOwnership>,
    cancellation: &'static InputCancellation,
}

impl<H: LifecycleHost> ApplicationLifecycle<H> {
    pub fn new(host: H, app_id: &str, app_path: &str, enabled: bool) -> Self {
        Self::with_cancellation(host, app_id, app_path, enabled, InputCancellation::shared())
    }

    pub fn with_cancellation(
        host: H,
        app_id: &str,
        app_path: &str,
        enabled: bool,
        cancellation: &'static InputCancellation,
    ) -> Self {
        Self {
            host: Arc::new(host),
            app_id: app_id.to_owned(),
            app_path: app_path.to_owned(),
            enabled,
            ownership: Arc::new(ManagedApplicationOwnership::default()),
            cancellation,
        }
    }

    pub fn ownership(&self) -> &ManagedApplicationOwnership {
        &self.ownership
    }

    fn approved(&self, app: &H::App) -> bool {
        let host = &*self.host;
        !host.is_terminated(app)
            && host.bundle_identifier(app).as_deref() == Some(self.app_id.as_str())
            && host.executable_path(app).as_deref() == Some(self.app_path.as_str())
            && host.process_start(host.pid(app)).is_some()
    }

    fn running(&self) -> Outcome<Vec<H::App>> {
        Ok(self
            .host
            .running_applications()?
            .into_iter()
            .filter(|app| self.approved(app))
            .collect())
    }

    fn owned(&self) -> Option<H::App> {
        let identity = self.ownership.identity()?;
        let host = &*self.host;
        let live = host.application(identity.pid).filter(|app| {
            !host.is_terminated(app) && {
                let pid = host.pid(app);
                identity.matches(pid, host.process_start(pid).as_deref())
            }
        });
        let Some(app) = live else {
            self.ownership.set(None);
            return None;
        };
        // Launch Services may return the PID before AppKit has populated bundle
        // metadata. Keep the exact start-time identity, but do not authorize quit
        // until the executable path and bundle ID can also be verified.
        self.approved(&app).then_some(app)
    }

    fn state(&self, changed: bool) -> Outcome<Value> {
        let own = self.owned().is_some();
        // The application inventory can lag behind the launch callback.
        let running = if own { true } else { !self.running()?.is_empty() };
        Ok(json!({"running": running, "managed": own, "changed": changed}))
    }

    fn bundle_url(&self) -> Outcome<String> {
        let mut path = PathBuf::from(&self.app_path);
        for _ in 0..8 {
            if path.extension().is_some_and(|extension| extension == "app") {
                let text = path.to_string_lossy().into_owned();
                return match self.host.bundle_identity(&text) {
                    Some((identifier, executable))
                        if identifier == self.app_id && executable == self.app_path =>
                    {
                        Ok(text)
                    }
                    _ => Err(fail("E_POLICY_DENIED")),
                };
            }
            match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() && parent != path => {
                    path = parent.to_path_buf();
                }
                _ => break,
            }
        }
        Err(fail("E_POLICY_DENIED"))
    }

    fn launch(&self, check: &mut dyn FnMut() -> Outcome<()>) -> Outcome<Value> {
        if !self.running()?.is_empty() {
            return self.state(false);
        }
        let url = self.bundle_url()?;
        let prior: HashSet<i32> = self
            .host
            .running_applications()?
            .iter()
            .map(|app| self.host.pid(app))
            .collect();
        let earliest = self.host.unix_time();
        let completion = Arc::new(ApplicationLaunchCompletion::<H::App>::default());
        self.cancellation.check()?;
        check()?;
        let finish = {
            let completion = Arc::clone(&completion);
            let ownership = Arc::clone(&self.ownership);
            let host = Arc::clone(&self.host);
            Box::new(move |app: Option<H::App>, error: Option<Failure>| {
                if let Some(app) = &app {
                    let pid = host.pid(app);
                    if let Some(started) = host.process_start(pid) {
                        let identity = ManagedApplicationIdentity { pid, started };
                        if identity.created_after(earliest, &prior) {
                            ownership.set(Some(identity));
                        }
                    }
                }
                completion.finish(app, error);
            }) as LaunchFinish<H::App>
        };
        self.host.launch(&url, finish)?;
        let deadline = self.host.uptime() + LAUNCH_SECONDS;
        // Completion plus exact live process identity proves launch; window
        // discovery is a separate operation and may be empty.
        let waited = (|| -> Outcome<()> {
            while completion.result().is_none() {
                self.cancellation.check()?;
                if self.host.uptime() >= deadline {
                    return Err(fail("E_TIMEOUT"));
                }
                self.host.wait(POLL_SECONDS);
            }
            let Some(Ok(app)) = completion.result() else {
                return Err(fail("E_BACKEND_UNAVAILABLE"));
            };
            while self.owned().is_none() {
                self.cancellation.check()?;
                if self.host.is_terminated(&app) || self.host.uptime() >= deadline {
                    return Err(fail("E_TIMEOUT"));
                }
                self.host.wait(POLL_SECONDS);
            }
            check()
        })();
        waited.map_err(|failure| fail_uncertain(failure.code, true))?;
        self.state(true)
    }

    fn quit(&self, check: &mut dyn FnMut() -> Outcome<()>) -> Outcome<Value> {
        let Some(app) = self.owned() else {
            if self.running()?.is_empty() {
                return self.state(false);
            }
            return Err(fail("E_POLICY_DENIED"));
        };
        let pid = self.host.pid(&app);
        // Never quit an instance currently used by the human, or discard edited documents.
        if self.host.frontmost_pid() == Some(pid) {
            return Err(fail("E_INTERFERENCE_RISK"));
        }
        if !self.host.no_edited_documents(pid) {
            return Err(fail("E_POLICY_DENIED"));
        }
        self.cancellation.check()?;
        check()?;
        let still_owned = self.owned().is_some_and(|owned| self.host.pid(&owned) == pid);
        if !(still_owned && self.host.terminate(&app)) {
            return Err(fail("E_POLICY_DENIED"));
        }
        let deadline = self.host.uptime() + QUIT_SECONDS;
        let waited = (|| -> Outcome<()> {
            while self.approved(&app) {
                self.cancellation.check()?;
                if self.host.uptime() >= deadline {
                    return Err(fail("E_TIMEOUT"));
                }
                self.host.wait(POLL_SECONDS);
            }
            self.ownership.set(None);
            check()
        })();
        waited.map_err(|failure| fail_uncertain(failure.code, true))?;
        self.state(true)
    }
}

impl<H: LifecycleHost> ApplicationControl for ApplicationLifecycle<H> {
    fn request(&self, action: &str, check: &mut dyn FnMut() -> Outcome<()>) -> Outcome<Value> {
        if !self.enabled {
            return Err(fail("E_POLICY_DENIED"));
        }
        let operation = unsafe { adl_mac_lifecycle_action(action.as_ptr().cast(), action.len()) };
        if operation == Action::Invalid {
            return Err(fail("E_INVALID_ARGUMENT"));
        }
        self.cancellation.check()?;
        check()?;
        match operation {
            Action::Status => self.state(false),
            Action::Launch => self.launch(check),
            _ => self.quit(check),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const APP_ID: &str = "local.adl.fixture";
    const APP_PATH: &str = "/Applications/Fixture.app/Contents/MacOS/Fixture";
    const BUNDLE: &str = "/Applications/Fixture.app";

    #[derive(Clone)]
    struct FakeApp {
        pid: i32,
    }

    struct FakeProcess {
        pid: i32,
        started: String,
        bundle: String,
        executable: String,
        terminated: bool,
    }

    type Step = Box<dyn FnOnce(&FakeHost) + Send>;

    #[derive(Default)]
    struct FakeState {
        apps: Vec<FakeProcess>,
        frontmost: Option<i32>,
        edited_ok: bool,
        bundle_ok: bool,
        uptime: f64,
        finish: Option<LaunchFinish<FakeApp>>,
        steps: Vec<Step>,
        terminate_calls: usize,
        terminate_exits: bool,
        launch_calls: usize,
    }

    struct FakeHost(Mutex<FakeState>);

    impl FakeHost {
        fn new() -> Self {
            Self(Mutex::new(FakeState {
                edited_ok: true,
                bundle_ok: true,
                terminate_exits: true,
                ..FakeState::default()
            }))
        }

        fn add(&self, pid: i32, started: &str) {
            self.0.lock().unwrap().apps.push(FakeProcess {
                pid,
                started: started.into(),
                bundle: APP_ID.into(),
                executable: APP_PATH.into(),
                terminated: false,
            });
        }

        fn step(&self, step: impl FnOnce(&FakeHost) + Send + 'static) {
            self.0.lock().unwrap().steps.push(Box::new(step));
        }

        fn deliver(&self, app: Option<FakeApp>, error: Option<Failure>) {
            let finish = self.0.lock().unwrap().finish.take();
            if let Some(finish) = finish {
                finish(app, error);
            }
        }
    }

    impl LifecycleHost for FakeHost {
        type App = FakeApp;

        fn running_applications(&self) -> Outcome<Vec<FakeApp>> {
            let state = self.0.lock().unwrap();
            Ok(state.apps.iter().map(|app| FakeApp { pid: app.pid }).collect())
        }

        fn application(&self, pid: i32) -> Option<FakeApp> {
            let state = self.0.lock().unwrap();
            state.apps.iter().any(|app| app.pid == pid).then_some(FakeApp { pid })
        }

        fn frontmost_pid(&self) -> Option<i32> {
            self.0.lock().unwrap().frontmost
        }

        fn process_start(&self, pid: i32) -> Option<String> {
            let state = self.0.lock().unwrap();
            state
                .apps
                .iter()
                .find(|app| app.pid == pid && !app.terminated)
                .map(|app| app.started.clone())
        }

        fn pid(&self, app: &FakeApp) -> i32 {
            app.pid
        }

        fn is_terminated(&self, app: &FakeApp) -> bool {
            let state = self.0.lock().unwrap();
            state
                .apps
                .iter()
                .find(|candidate| candidate.pid == app.pid)
                .is_none_or(|candidate| candidate.terminated)
        }

        fn bundle_identifier(&self, app: &FakeApp) -> Option<String> {
            let state = self.0.lock().unwrap();
            state.apps.iter().find(|a| a.pid == app.pid).map(|a| a.bundle.clone())
        }

        fn executable_path(&self, app: &FakeApp) -> Option<String> {
            let state = self.0.lock().unwrap();
            state.apps.iter().find(|a| a.pid == app.pid).map(|a| a.executable.clone())
        }

        fn bundle_identity(&self, bundle_path: &str) -> Option<(String, String)> {
            let ok = self.0.lock().unwrap().bundle_ok;
            (ok && bundle_path == BUNDLE).then(|| (APP_ID.to_owned(), APP_PATH.to_owned()))
        }

        fn launch(&self, bundle_path: &str, finish: LaunchFinish<FakeApp>) -> Outcome<()> {
            assert_eq!(bundle_path, BUNDLE);
            let mut state = self.0.lock().unwrap();
            state.launch_calls += 1;
            state.finish = Some(finish);
            Ok(())
        }

        fn terminate(&self, app: &FakeApp) -> bool {
            let mut state = self.0.lock().unwrap();
            state.terminate_calls += 1;
            if state.terminate_exits {
                if let Some(process) = state.apps.iter_mut().find(|p| p.pid == app.pid) {
                    process.terminated = true;
                }
            }
            true
        }

        fn no_edited_documents(&self, _pid: i32) -> bool {
            self.0.lock().unwrap().edited_ok
        }

        fn wait(&self, seconds: f64) {
            let step = {
                let mut state = self.0.lock().unwrap();
                state.uptime += seconds;
                (!state.steps.is_empty()).then(|| state.steps.remove(0))
            };
            if let Some(step) = step {
                step(self);
            }
        }

        fn uptime(&self) -> f64 {
            self.0.lock().unwrap().uptime
        }

        fn unix_time(&self) -> f64 {
            1000.0
        }
    }

    fn leaked() -> &'static InputCancellation {
        Box::leak(Box::new(InputCancellation::new()))
    }

    fn control(host: FakeHost, enabled: bool) -> ApplicationLifecycle<FakeHost> {
        ApplicationLifecycle::with_cancellation(host, APP_ID, APP_PATH, enabled, leaked())
    }

    fn ok() -> impl FnMut() -> Outcome<()> {
        || Ok(())
    }

    fn code(result: Outcome<Value>) -> (&'static str, bool) {
        let failure = result.unwrap_err();
        (failure.code, failure.uncertain)
    }

    // tests/lifecycle/main.swift: "ownership includes PID and kernel start time,
    // rejecting reused PIDs"
    #[test]
    fn ownership_includes_pid_and_kernel_start_time_rejecting_reused_pids() {
        let owner = ManagedApplicationIdentity { pid: 123, started: "100:23".into() };
        assert!(owner.matches(123, Some("100:23")));
        assert!(!owner.matches(124, Some("100:23")));
        assert!(!owner.matches(123, Some("100:24")));
        assert!(!owner.matches(123, None));
    }

    // "launch cannot adopt a pre-existing or older process"
    #[test]
    fn launch_cannot_adopt_a_pre_existing_or_older_process() {
        let owner = ManagedApplicationIdentity { pid: 123, started: "100:250000".into() };
        assert!(owner.created_after(100.2, &HashSet::new()));
        assert!(!owner.created_after(100.2, &HashSet::from([123])));
        assert!(!owner.created_after(100.3, &HashSet::new()));
        let bad = ManagedApplicationIdentity { pid: 123, started: "bad".into() };
        assert!(!bad.created_after(0.0, &HashSet::new()));
    }

    // "launch completion publishes success only after cross-thread ownership is available"
    #[test]
    fn launch_completion_publishes_success_only_after_cross_thread_ownership_is_available() {
        let ownership = Arc::new(ManagedApplicationOwnership::default());
        let completion = Arc::new(ApplicationLaunchCompletion::<FakeApp>::default());
        assert!(completion.result().is_none() && ownership.identity().is_none());
        let (o, c) = (Arc::clone(&ownership), Arc::clone(&completion));
        thread::spawn(move || {
            o.set(Some(ManagedApplicationIdentity { pid: 7, started: "100:250000".into() }));
            c.finish(Some(FakeApp { pid: 7 }), None);
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while completion.result().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        let Some(Ok(launched)) = completion.result() else {
            panic!("missing completion");
        };
        let identity = ownership.identity().unwrap();
        assert!(identity.matches(launched.pid, Some("100:250000")));
        completion.finish(None, Some(fail("LATE_ERROR")));
        assert!(matches!(completion.result(), Some(Ok(_))));
    }

    // "launch errors and missing applications complete without a partial success"
    #[test]
    fn launch_errors_and_missing_applications_complete_without_a_partial_success() {
        for error in [None, Some(fail("LAUNCH_FAILED"))] {
            let completion = Arc::new(ApplicationLaunchCompletion::<FakeApp>::default());
            let workers: Vec<_> = (0..100)
                .map(|_| {
                    let completion = Arc::clone(&completion);
                    thread::spawn(move || completion.finish(None, error))
                })
                .collect();
            for worker in workers {
                worker.join().unwrap();
            }
            let Some(Err(failure)) = completion.result() else {
                panic!("expected failure");
            };
            assert_eq!(failure.code, error.map_or("E_BACKEND_UNAVAILABLE", |e| e.code));
        }
        let both = ApplicationLaunchCompletion::<FakeApp>::default();
        both.finish(Some(FakeApp { pid: 1 }), Some(fail("E_X")));
        assert!(matches!(both.result(), Some(Err(_))));
    }

    // "concurrent ownership updates never expose a torn process identity"
    #[test]
    fn concurrent_ownership_updates_never_expose_a_torn_process_identity() {
        let ownership = Arc::new(ManagedApplicationOwnership::default());
        let torn = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..8)
            .map(|worker| {
                let (ownership, torn) = (Arc::clone(&ownership), Arc::clone(&torn));
                thread::spawn(move || {
                    for step in 0..125 {
                        let index = worker * 125 + step;
                        ownership.set(Some(ManagedApplicationIdentity {
                            pid: index,
                            started: index.to_string(),
                        }));
                        if let Some(identity) = ownership.identity() {
                            if identity.started != identity.pid.to_string() {
                                torn.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(torn.load(Ordering::Relaxed), 0);
        assert!(ownership.identity().is_some());
        ownership.set(None);
        assert!(ownership.identity().is_none());
    }

    // "lifecycle absent opt-in denies every operation"
    #[test]
    fn lifecycle_absent_opt_in_denies_every_operation() {
        let app = control(FakeHost::new(), false);
        for action in ["status", "launch", "quit"] {
            assert_eq!(code(app.request(action, &mut ok())), ("E_POLICY_DENIED", false));
        }
        assert_eq!(app.host.0.lock().unwrap().launch_calls, 0);
    }

    // "only fixed launch status quit actions exist"
    #[test]
    fn only_fixed_launch_status_quit_actions_exist() {
        let app = control(FakeHost::new(), true);
        for action in ["shell", "force", "activate", "open-url", "", "STATUS"] {
            assert_eq!(code(app.request(action, &mut ok())), ("E_INVALID_ARGUMENT", false));
        }
    }

    // "a bare executable cannot be used as an arbitrary command"
    #[test]
    fn a_bare_executable_cannot_be_used_as_an_arbitrary_command() {
        let app = ApplicationLifecycle::with_cancellation(
            FakeHost::new(),
            "local.adl.never",
            "/bin/sh",
            true,
            leaked(),
        );
        assert_eq!(code(app.request("launch", &mut ok())), ("E_POLICY_DENIED", false));
        let status = app.request("status", &mut ok()).unwrap();
        assert_eq!(status["running"], false);
        assert_eq!(status["managed"], false);
        assert_eq!(app.request("quit", &mut ok()).unwrap()["changed"], false);
        assert_eq!(app.host.0.lock().unwrap().launch_calls, 0);
    }

    // "pre-cancellation blocks dispatch"
    #[test]
    fn pre_cancellation_blocks_dispatch() {
        let cancellation = leaked();
        cancellation.begin("lifecycle-test-cancel").unwrap();
        cancellation.cancel("lifecycle-test-cancel");
        let app = ApplicationLifecycle::with_cancellation(
            FakeHost::new(),
            "local.adl.never",
            "/bin/sh",
            true,
            cancellation,
        );
        assert_eq!(code(app.request("launch", &mut ok())), ("E_CANCELLED", false));
        cancellation.end();
    }

    // New: status, launch and quit flows against the fake host.
    #[test]
    fn status_reports_an_unmanaged_running_instance() {
        let host = FakeHost::new();
        host.add(10, "1:1");
        let app = control(host, true);
        let status = app.request("status", &mut ok()).unwrap();
        assert_eq!(status, json!({"running": true, "managed": false, "changed": false}));
    }

    #[test]
    fn launch_of_an_already_running_instance_changes_nothing() {
        let host = FakeHost::new();
        host.add(10, "1:1");
        let app = control(host, true);
        let state = app.request("launch", &mut ok()).unwrap();
        assert_eq!(state["changed"], false);
        assert_eq!(app.host.0.lock().unwrap().launch_calls, 0);
    }

    fn launching_host(started: &str, delivered: bool) -> FakeHost {
        let host = FakeHost::new();
        let started = started.to_owned();
        host.step(move |host| {
            host.add(500, &started);
            if delivered {
                host.deliver(Some(FakeApp { pid: 500 }), None);
            }
        });
        host
    }

    #[test]
    fn launch_publishes_ownership_and_reports_a_managed_change() {
        let app = control(launching_host("1000:500000", true), true);
        let state = app.request("launch", &mut ok()).unwrap();
        assert_eq!(state, json!({"running": true, "managed": true, "changed": true}));
        assert_eq!(app.ownership().identity().unwrap().pid, 500);
        // Quit of the owned instance.
        app.host.0.lock().unwrap().frontmost = Some(1);
        let quit = app.request("quit", &mut ok()).unwrap();
        assert_eq!(quit["changed"], true);
        assert_eq!(quit["managed"], false);
        assert!(app.ownership().identity().is_none());
        assert_eq!(app.host.0.lock().unwrap().terminate_calls, 1);
    }

    #[test]
    fn launch_of_an_older_process_is_not_adopted_and_times_out() {
        let app = control(launching_host("999:0", true), true);
        assert_eq!(code(app.request("launch", &mut ok())), ("E_TIMEOUT", true));
        assert!(app.ownership().identity().is_none());
    }

    #[test]
    fn launch_without_a_completion_times_out_as_uncertain() {
        let app = control(FakeHost::new(), true);
        assert_eq!(code(app.request("launch", &mut ok())), ("E_TIMEOUT", true));
        let waited = app.host.0.lock().unwrap().uptime;
        assert!((3.5..3.6).contains(&waited), "{waited}");
    }

    #[test]
    fn launch_failure_from_the_system_is_reported_as_backend_unavailable() {
        let host = FakeHost::new();
        host.step(|host| host.deliver(None, Some(fail("E_BACKEND_UNAVAILABLE"))));
        let app = control(host, true);
        assert_eq!(code(app.request("launch", &mut ok())), ("E_BACKEND_UNAVAILABLE", true));
    }

    #[test]
    fn launch_ends_when_the_launched_process_terminates_early() {
        let host = FakeHost::new();
        host.step(|host| {
            host.add(500, "1000:500000");
            host.deliver(Some(FakeApp { pid: 500 }), None);
            // The process dies before ownership can be verified.
            host.0.lock().unwrap().apps[0].bundle = "other".into();
        });
        host.step(|host| host.0.lock().unwrap().apps[0].terminated = true);
        let app = control(host, true);
        assert_eq!(code(app.request("launch", &mut ok())), ("E_TIMEOUT", true));
    }

    #[test]
    fn launch_is_cancelled_while_waiting() {
        let cancellation = leaked();
        let host = FakeHost::new();
        host.step(move |_| cancellation.cancel("launch-wait"));
        let app = ApplicationLifecycle::with_cancellation(host, APP_ID, APP_PATH, true, cancellation);
        cancellation.begin("launch-wait").unwrap();
        assert_eq!(code(app.request("launch", &mut ok())), ("E_CANCELLED", true));
        cancellation.end();
    }

    #[test]
    fn a_failing_focus_check_after_launch_is_uncertain() {
        let app = control(launching_host("1000:500000", true), true);
        let mut calls = 0;
        let mut check = || {
            calls += 1;
            if calls >= 3 { Err(fail("E_FOCUS_CHANGED")) } else { Ok(()) }
        };
        assert_eq!(code(app.request("launch", &mut check)), ("E_FOCUS_CHANGED", true));
    }

    #[test]
    fn a_failing_focus_check_before_launch_never_submits_it() {
        let app = control(FakeHost::new(), true);
        let mut check = || Err(fail("E_FOCUS_CHANGED"));
        assert_eq!(code(app.request("launch", &mut check)), ("E_FOCUS_CHANGED", false));
        assert_eq!(app.host.0.lock().unwrap().launch_calls, 0);
    }

    fn owned_host() -> ApplicationLifecycle<FakeHost> {
        let app = control(launching_host("1000:500000", true), true);
        app.request("launch", &mut ok()).unwrap();
        app
    }

    #[test]
    fn quit_refuses_the_instance_the_human_is_using() {
        let app = owned_host();
        app.host.0.lock().unwrap().frontmost = Some(500);
        assert_eq!(code(app.request("quit", &mut ok())), ("E_INTERFERENCE_RISK", false));
        assert_eq!(app.host.0.lock().unwrap().terminate_calls, 0);
    }

    #[test]
    fn quit_refuses_to_discard_edited_documents() {
        let app = owned_host();
        app.host.0.lock().unwrap().edited_ok = false;
        assert_eq!(code(app.request("quit", &mut ok())), ("E_POLICY_DENIED", false));
        assert_eq!(app.host.0.lock().unwrap().terminate_calls, 0);
    }

    #[test]
    fn quit_refuses_an_instance_it_does_not_own() {
        let host = FakeHost::new();
        host.add(10, "1:1");
        let app = control(host, true);
        assert_eq!(code(app.request("quit", &mut ok())), ("E_POLICY_DENIED", false));
    }

    #[test]
    fn quit_times_out_when_the_application_keeps_running() {
        let app = owned_host();
        app.host.0.lock().unwrap().terminate_exits = false;
        assert_eq!(code(app.request("quit", &mut ok())), ("E_TIMEOUT", true));
        assert!(app.ownership().identity().is_some());
    }

    #[test]
    fn a_failing_focus_check_after_quit_is_uncertain() {
        let app = owned_host();
        let mut calls = 0;
        let mut check = || {
            calls += 1;
            if calls >= 3 { Err(fail("E_FOCUS_CHANGED")) } else { Ok(()) }
        };
        assert_eq!(code(app.request("quit", &mut check)), ("E_FOCUS_CHANGED", true));
    }

    #[test]
    fn a_reused_pid_is_never_owned() {
        let app = owned_host();
        app.host.0.lock().unwrap().apps[0].started = "2000:1".into();
        assert!(app.owned().is_none());
        assert!(app.ownership().identity().is_none());
    }
}
