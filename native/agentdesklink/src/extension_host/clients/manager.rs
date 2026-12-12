//! P6. Ownership, synchronisation and revocation of client registrations
//! (replaces `client-manager.ts`).
//!
//! External clients share one explicitly selected workspace. Opening another
//! window never takes over its grants; the bulk-enable action (`take`) is the
//! ownership boundary. The manager is independent of the rest of the sidecar:
//! everything it needs from the host comes through [`Env`], and every file it
//! touches through [`Files`] and [`DescriptorFiles`], so the unit tests (and
//! `tests/extension_host_clients.rs` through the real binary) cover it
//! without a VS Code.
//!
//! # Revocation is immediate, publication is not
//!
//! [`Manager::begin`] and [`Manager::revoke`] run on the caller's thread and
//! return after the descriptor of this window (or of every window) was
//! rewritten as disabled with a new generation. The managed runtimes that were
//! started from the old descriptor stop on their next check. The slow part
//! (waiting for the MCP launch, installing the runtime, editing client
//! configs) is [`Manager::run`]. A later `begin`, `revoke` or `dispose` makes
//! an older run stale: it stops waiting (its [`Cancel`] fires), publishes
//! nothing and edits nothing.
//!
//! # The reservation
//!
//! An enable first writes a disabled descriptor with a fresh generation
//! (owner, empty environment). Only the run that still finds exactly that
//! generation and owner after the launch is ready installs the runtime and
//! publishes the enabled descriptor, and the publication is a
//! compare-and-swap against the bytes it read. Another window's later enable
//! or disable changes the descriptor and so cancels this one.
//!
//! # A revocation is never overwritten by an older enable
//!
//! Three rules together make "the later disable wins" hold between windows,
//! whatever the timing:
//!
//! 1. The publication is the compare-and-swap above, so a revocation that
//!    reached the descriptor (a new generation) stops every older enable.
//! 2. A bulk enable or disable stops `ai-clients-control.json` before it
//!    revokes ([`Env::can_enable`] is then false in every window). The enable
//!    asks again immediately before it publishes and once more after: an
//!    enable that finds itself stale or held after its descriptor was written
//!    takes its own publication back (`Manager::retract`). So even a
//!    revocation that could not write (a momentary lock) is not overtaken.
//! 3. A revocation that met a writer is not dropped: [`Manager::revoke`]
//!    retries it in the background, [`Manager::revoke_waiting`] and a disable
//!    wait for it, until it is written or a newer action of this window took
//!    its place.

use super::{
    config::{self, Files},
    descriptor::{self, Descriptor, DescriptorFiles, Paths},
    detect,
};
use crate::extension_host::host::Cancel;
use adl_extension_core::client_config::{ClientInfo, ClientResult, DetectOptions, Status};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, Weak},
    thread,
    time::Duration,
};
use uuid::Uuid;

pub const OTHER_OWNER: &str =
    "他のワークスペースがAIクライアントの接続を管理しています。一括有効で切り替えられます。";
pub const NOT_ALLOWED: &str = "信頼できるフォルダーで MCP を有効にしてください。";
pub const NOT_PREPARED: &str =
    "MCP の準備が完了していません。設定と緊急停止の状態を確認してください。";
const NOT_DETECTED: &str = "未検出 / Not detected";
/// How long a revocation waits for another writer of the descriptor: 80
/// periods of 25 ms (2 s). A writer holds the lock for a few milliseconds; a
/// lock that stays longer was left behind and is reported.
const RETRIES: usize = 80;
const RETRY_PERIOD: Duration = Duration::from_millis(25);

/// What the MCP server definition says about how to start the runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub command: PathBuf,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

/// What the manager needs from its host.
pub trait Env: Send + Sync {
    fn detect_options(&self) -> DetectOptions;
    /// This window's owner id (its workspace folders).
    fn owner(&self) -> String;
    /// Trusted, enabled, has a folder, operations not stopped, external
    /// clients allowed.
    fn can_enable(&self) -> bool;
    /// Prepares the runtime launch (waits for it). `Ok(None)`: nothing to
    /// launch. Must return soon after `cancel` fires.
    fn launch(&self, cancel: &Cancel) -> Result<Option<Launch>, String>;
    /// State changed: the panel should be rendered again.
    fn changed(&self);
    /// One diagnostic line for the output channel.
    fn log(&self, line: &str);
}

/// Copies the runtime (`source`) beside the descriptor reserved with
/// `generation`.
pub type Installer = Arc<dyn Fn(&Path, &Path, &str) -> Result<(), String> + Send + Sync>;

pub struct Manager {
    /// For the background retry of a revocation.
    me: Weak<Manager>,
    env: Arc<dyn Env>,
    config_files: Files,
    descriptor_files: Arc<dyn DescriptorFiles>,
    installer: Installer,
    paths: Paths,
    storage_dir: PathBuf,
    inner: Mutex<Inner>,
    /// Runs one at a time; a stale run waits here and then finds itself stale.
    queue: Mutex<()>,
}

struct Inner {
    revision: u64,
    disposed: bool,
    /// Cancels the newest run.
    run: Cancel,
    results: HashMap<String, ClientResult>,
    clients: Vec<ClientInfo>,
    error: String,
    busy: bool,
}

/// One client as the panel shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub info: ClientInfo,
    /// `enabled`, `disabled`, `conflict`, `error` or `not-detected`.
    pub status: &'static str,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    Ready,
    /// The immediate revocation of a disable met a writer; retry shortly.
    Retry(String),
    /// The revocation failed for good; the error was recorded.
    Abandoned,
}

/// The immediate part of a sync, already done. Pass it to [`Manager::run`].
pub struct Ticket {
    enabled: bool,
    take: bool,
    revision: u64,
    cancel: Cancel,
    pending: Pending,
}

fn retryable(error: &str) -> bool {
    matches!(
        error,
        "refusing: config is locked by another writer"
            | "refusing: config changed since it was read"
            | "refusing: config changed before replacement"
            // On Windows a lock file that its owner is deleting at this very
            // moment cannot be created yet (the name is still pending
            // deletion), which reads as a failure to create it.
            | "cannot create the config lock file"
    )
}

impl Manager {
    pub fn new(
        env: Arc<dyn Env>,
        storage_dir: &Path,
        config_files: Files,
        descriptor_files: Arc<dyn DescriptorFiles>,
        installer: Installer,
    ) -> Arc<Self> {
        let manager = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            env,
            config_files,
            descriptor_files,
            installer,
            paths: Paths::new(storage_dir),
            storage_dir: std::path::absolute(storage_dir).unwrap_or_else(|_| storage_dir.to_owned()),
            inner: Mutex::new(Inner {
                revision: 0,
                disposed: false,
                run: Cancel::new(),
                results: HashMap::new(),
                clients: Vec::new(),
                error: String::new(),
                busy: false,
            }),
            queue: Mutex::new(()),
        });
        manager.detect();
        manager
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn error(&self) -> String {
        self.lock().error.clone()
    }

    pub fn busy(&self) -> bool {
        self.lock().busy
    }

    /// Looks at the machine again and forgets the last results.
    pub fn detect(&self) {
        let clients = detect::detect(&self.env.detect_options());
        {
            let mut inner = self.lock();
            inner.results.clear();
            inner.clients = clients;
        }
        self.env.changed();
    }

    pub fn rows(&self) -> Vec<Row> {
        let (clients, results) = {
            let inner = self.lock();
            (inner.clients.clone(), inner.results.clone())
        };
        let registration = self.paths.registration();
        clients
            .into_iter()
            .map(|info| {
                if !info.detected {
                    return Row {
                        info,
                        status: "not-detected",
                        message: NOT_DETECTED.to_owned(),
                    };
                }
                let result = match results.get(&info.id) {
                    Some(result) => result.clone(),
                    None => {
                        let result = config::inspect(&info, &registration, &self.config_files);
                        if result.status == Status::Conflict {
                            config::inspect(&info, &self.paths.legacy_registration(), &self.config_files)
                        } else {
                            result
                        }
                    }
                };
                Row {
                    status: config::status_name(result.status),
                    message: result.message,
                    info,
                }
            })
            .collect()
    }

    /// The window that owns the registration, if the descriptor names one.
    pub fn owner(&self) -> Option<String> {
        descriptor::load(self.descriptor_files.as_ref(), &self.paths.descriptor)
            .ok()?
            .value
            .map(|value| value.owner)
    }

    fn live(&self, ticket: &Ticket) -> bool {
        let inner = self.lock();
        !inner.disposed && inner.revision == ticket.revision && !ticket.cancel.is_cancelled()
    }

    /// Makes every older run stale and returns the token of the new one.
    fn advance(&self) -> (u64, Cancel) {
        let mut inner = self.lock();
        inner.run.cancel();
        inner.run = Cancel::new();
        inner.revision += 1;
        (inner.revision, inner.run.clone())
    }

    fn record_error(&self, error: String) {
        self.env.log(&format!(
            "AI クライアントの同期に失敗しました: {error} / Could not synchronise the AI clients: {error}"
        ));
        self.lock().error = error;
        self.env.changed();
    }

    /// Rewrites the descriptor as disabled with a new generation, for this
    /// window's registration, or for every window's when `all_owners`.
    fn revoke_descriptor(&self, all_owners: bool) -> Result<(), String> {
        let files = self.descriptor_files.as_ref();
        let loaded = descriptor::load(files, &self.paths.descriptor)?;
        if let Some(previous) = &loaded.value
            && (all_owners || previous.owner == self.env.owner())
        {
            let mut next = previous.clone();
            next.enabled = false;
            next.generation = Uuid::new_v4().to_string();
            loaded.write(files, &self.paths.descriptor, &next)?;
        }
        Ok(())
    }

    /// Runs before any slow preparation or config write, so that a failed
    /// cleanup still revokes connected clients and old saved launch commands.
    ///
    /// Never waits (the caller may be the reader thread). When another writer
    /// holds the descriptor at this moment, the revocation is retried on a
    /// thread of its own until it is written, and this returns `Ok`: every
    /// run of this window is already stale, and an enable of another window
    /// cannot overtake it (see the module documentation).
    pub fn revoke(&self, all_owners: bool) -> Result<(), String> {
        let (revision, _) = self.advance();
        match self.revoke_descriptor(all_owners) {
            Err(error) if retryable(&error) => {
                let Some(manager) = self.me.upgrade() else {
                    self.record_error(error.clone());
                    return Err(error);
                };
                let pending = error.clone();
                let spawned = thread::Builder::new()
                    .name("adl-clients-revoke".into())
                    .spawn(move || manager.revoke_later(all_owners, revision, pending));
                if spawned.is_err() {
                    self.record_error(error.clone());
                    return Err(error);
                }
                Ok(())
            }
            Err(error) => {
                self.record_error(error.clone());
                Err(error)
            }
            Ok(()) => Ok(()),
        }
    }

    /// The background half of [`Manager::revoke`]. Stops when a newer action
    /// of this window (which revokes by itself) or `dispose` took its place.
    fn revoke_later(&self, all_owners: bool, revision: u64, mut error: String) {
        let current = || {
            let inner = self.lock();
            !inner.disposed && inner.revision == revision
        };
        for _ in 0..RETRIES {
            thread::sleep(RETRY_PERIOD);
            if !current() {
                return;
            }
            match self.revoke_descriptor(all_owners) {
                Ok(()) => return,
                Err(retry) => error = retry,
            }
            if !retryable(&error) {
                break;
            }
        }
        if current() {
            self.record_error(error);
        }
    }

    /// Like `revoke`, for a caller that may wait (a command on its lane): a
    /// busy writer is retried for up to 2 s, so a disable is not lost to
    /// another window's momentary lock.
    pub fn revoke_waiting(&self, all_owners: bool) -> Result<(), String> {
        self.advance();
        let mut revoked = self.revoke_descriptor(all_owners);
        for _ in 0..RETRIES {
            if !matches!(&revoked, Err(error) if retryable(error)) {
                break;
            }
            thread::sleep(RETRY_PERIOD);
            revoked = self.revoke_descriptor(all_owners);
        }
        if let Err(error) = &revoked {
            self.record_error(error.clone());
        }
        revoked
    }

    /// Takes back a publication of this run that turned out to be too late
    /// (the run is stale, or enabling is no longer allowed): the descriptor
    /// is rewritten as disabled, provided it still is that publication. A
    /// descriptor somebody else wrote since is theirs and stays.
    fn retract(&self, published: &Descriptor) {
        let files = self.descriptor_files.as_ref();
        let mut last = String::new();
        for attempt in 0..=RETRIES {
            if attempt > 0 {
                thread::sleep(RETRY_PERIOD);
            }
            let result = descriptor::load(files, &self.paths.descriptor).and_then(|loaded| {
                match &loaded.value {
                    Some(current)
                        if current.generation == published.generation
                            && current.owner == published.owner
                            && current.enabled =>
                    {
                        let mut next = current.clone();
                        next.enabled = false;
                        next.generation = Uuid::new_v4().to_string();
                        loaded.write(files, &self.paths.descriptor, &next)
                    }
                    _ => Ok(()),
                }
            });
            match result {
                Ok(()) => return,
                Err(error) if retryable(&error) => last = error,
                Err(error) => {
                    last = error;
                    break;
                }
            }
        }
        self.record_error(last);
    }

    /// The immediate part of `sync`: revokes now. A failed revocation of an
    /// enable stops it; a busy writer during a disable is retried by `run`.
    pub fn begin(&self, enabled: bool, take_ownership: bool) -> Ticket {
        let (revision, cancel) = self.advance();
        let pending = match self.revoke_descriptor(take_ownership) {
            Ok(()) => Pending::Ready,
            Err(error) if !enabled && retryable(&error) => Pending::Retry(error),
            Err(error) => {
                self.record_error(error);
                Pending::Abandoned
            }
        };
        Ticket {
            enabled,
            take: take_ownership,
            revision,
            cancel,
            pending,
        }
    }

    /// The slow part. Blocks until done or stale. `request` is the cancel
    /// token of the command or hook that asked: firing it stops this run at
    /// its next stage.
    pub fn run(&self, ticket: Ticket, request: &Cancel) {
        let link = ticket.cancel.clone();
        let _subscription = request.subscribe(move || {
            link.cancel();
        });
        let revoked = match &ticket.pending {
            Pending::Abandoned => return,
            Pending::Retry(error) => self.retry_disable(&ticket, error.clone()),
            Pending::Ready => true,
        };
        let _serial = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if revoked {
            self.perform(&ticket);
        }
    }

    /// `begin` and `run` together.
    pub fn sync(&self, enabled: bool, take_ownership: bool, request: &Cancel) {
        let ticket = self.begin(enabled, take_ownership);
        self.run(ticket, request);
    }

    fn retry_disable(&self, ticket: &Ticket, mut error: String) -> bool {
        for _ in 0..RETRIES {
            if !retryable(&error) {
                break;
            }
            if ticket.cancel.wait(RETRY_PERIOD) || !self.live(ticket) {
                return false;
            }
            match self.revoke_descriptor(ticket.take) {
                Ok(()) => return true,
                Err(retry) => error = retry,
            }
        }
        if self.live(ticket) {
            self.record_error(error);
        }
        false
    }

    fn perform(&self, ticket: &Ticket) {
        if !self.live(ticket) {
            return;
        }
        {
            let mut inner = self.lock();
            inner.busy = true;
            inner.error.clear();
            inner.results.clear();
        }
        self.env.changed();
        let outcome = self.perform_steps(ticket);
        if let Err(message) = &outcome {
            self.env.log(&format!(
                "AI クライアントの同期に失敗しました: {message} / Could not synchronise the AI clients: {message}"
            ));
        }
        {
            let mut inner = self.lock();
            if let Err(message) = outcome {
                inner.error = message;
            }
            inner.busy = false;
        }
        self.env.changed();
    }

    fn perform_steps(&self, ticket: &Ticket) -> Result<(), String> {
        self.detect();
        let files = self.descriptor_files.as_ref();
        let path = &self.paths.descriptor;
        let owner = self.env.owner();
        let loaded = descriptor::load(files, path)?;
        if let Some(previous) = &loaded.value
            && previous.owner != owner
            && !ticket.take
        {
            return Err(OTHER_OWNER.to_owned());
        }
        if ticket.enabled {
            if !self.env.can_enable() {
                return Err(NOT_ALLOWED.to_owned());
            }
            // Reserve ownership before slow runtime and browser preparation.
            // Another window's later enable or disable invalidates exactly
            // this reservation.
            let reservation = Descriptor::new(
                &owner,
                &Uuid::new_v4().to_string(),
                false,
                BTreeMap::new(),
                &self.storage_dir.to_string_lossy(),
            );
            loaded.write(files, path, &reservation)?;
            let launch = self.env.launch(&ticket.cancel);
            if !self.live(ticket) || !self.env.can_enable() {
                return Ok(());
            }
            let claim = descriptor::load(files, path)?;
            match &claim.value {
                Some(value)
                    if value.generation == reservation.generation && value.owner == reservation.owner => {}
                _ => return Ok(()),
            }
            let launch = launch?.ok_or_else(|| NOT_PREPARED.to_owned())?;
            (self.installer)(&launch.command, path, &reservation.generation)?;
            // The installation took time too. A disable of this window made
            // the run stale; a bulk enable or disable of another window holds
            // the external clients before it revokes.
            if !self.live(ticket) || !self.env.can_enable() {
                return Ok(());
            }
            let published = Descriptor::new(
                &reservation.owner,
                &Uuid::new_v4().to_string(),
                true,
                launch.env,
                &launch.cwd.to_string_lossy(),
            );
            claim.write(files, path, &published)?;
            // A revocation that began while this was being written may have
            // met the lock of this very write; it must still win.
            if !self.live(ticket) || !self.env.can_enable() {
                self.retract(&published);
                return Ok(());
            }
        }
        if !self.live(ticket) {
            return Ok(());
        }
        self.configure_clients(ticket);
        Ok(())
    }

    /// Disable also visits previously known paths when an app was uninstalled.
    fn configure_clients(&self, ticket: &Ticket) {
        let clients = self.lock().clients.clone();
        let registration = self.paths.registration();
        let legacy = self.paths.legacy_registration();
        for client in &clients {
            if !self.live(ticket) {
                break;
            }
            if !client.detected && ticket.enabled {
                continue;
            }
            let previous = (ticket.enabled && ticket.take).then_some(&legacy);
            let mut result =
                config::configure(client, &registration, ticket.enabled, previous, &self.config_files);
            if !ticket.enabled && result.status == Status::Conflict {
                result = config::configure(client, &legacy, false, None, &self.config_files);
            }
            if matches!(result.status, Status::Error | Status::Conflict) {
                self.env.log(&format!(
                    "AI クライアント {}: {} ({}) / AI client {}: {} ({})",
                    client.id,
                    config::status_name(result.status),
                    result.message,
                    client.id,
                    config::status_name(result.status),
                    result.message
                ));
            }
            if client.detected || matches!(result.status, Status::Error | Status::Conflict) {
                self.lock().results.insert(client.id.clone(), result);
            }
        }
    }

    /// Ends every run in flight; nothing is published afterwards. The
    /// descriptor is left as it is (the registrations outlive the window).
    pub fn dispose(&self) {
        let mut inner = self.lock();
        inner.disposed = true;
        inner.revision += 1;
        inner.run.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_host::clients::descriptor::{DescriptorFiles, HostDescriptorFiles, load};
    use std::{
        fs,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        thread,
    };

    struct TestEnv {
        home: PathBuf,
        owner: Mutex<String>,
        allowed: AtomicBool,
        gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        launches: AtomicUsize,
        env_value: Mutex<String>,
    }

    impl Env for TestEnv {
        fn detect_options(&self) -> DetectOptions {
            DetectOptions {
                home: self.home.to_string_lossy().into_owned(),
                platform: "linux".into(),
                env: HashMap::from([("PATH".to_owned(), String::new())]),
                extension_ids: Vec::new(),
                system_installations: false,
            }
        }
        fn owner(&self) -> String {
            self.owner.lock().unwrap().clone()
        }
        fn can_enable(&self) -> bool {
            self.allowed.load(Ordering::SeqCst)
        }
        fn launch(&self, cancel: &Cancel) -> Result<Option<Launch>, String> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                // Waits until the test releases the preparation or the run is cancelled.
                while gate.recv_timeout(Duration::from_millis(10)).is_err() {
                    if cancel.is_cancelled() {
                        return Err("cancelled".into());
                    }
                }
            }
            Ok(Some(Launch {
                command: std::env::current_exe().unwrap(),
                env: BTreeMap::from([("K".to_owned(), self.env_value.lock().unwrap().clone())]),
                cwd: self.home.clone(),
            }))
        }
        fn changed(&self) {}
        fn log(&self, _: &str) {}
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        env: Arc<TestEnv>,
        manager: Arc<Manager>,
        storage: PathBuf,
    }

    impl Fixture {
        fn with_owner(dir: tempfile::TempDir, owner: &str) -> Self {
            let home = dir.path().join("home");
            let storage = dir.path().join("storage");
            fs::create_dir_all(&home).unwrap();
            let env = Arc::new(TestEnv {
                home,
                owner: Mutex::new(owner.to_owned()),
                allowed: AtomicBool::new(true),
                gate: Mutex::new(None),
                launches: AtomicUsize::new(0),
                env_value: Mutex::new("one".into()),
            });
            let manager = Self::manager(&env, &storage);
            Self { _dir: dir, env, manager, storage }
        }

        fn new() -> Self {
            let fixture = Self::with_owner(tempfile::tempdir().unwrap(), "workspace-a");
            fs::write(fixture.env.home.join(".claude.json"), r#"{"otherSetting":42,"mcpServers":{"existing":{"command":"keep-me"}}}"#).unwrap();
            fixture.manager.detect();
            fixture
        }

        fn manager(env: &Arc<TestEnv>, storage: &Path) -> Arc<Manager> {
            // The real runtime is the (large) test executable; the installer is replaced.
            let installer: Installer = Arc::new(|_, descriptor, generation| {
                fs::write(descriptor.parent().unwrap().join("agentdesklink"), generation).map_err(|e| e.to_string())
            });
            Manager::new(
                env.clone(),
                storage,
                config::host_files(),
                Arc::new(HostDescriptorFiles),
                installer,
            )
        }

        fn descriptor(&self) -> Descriptor {
            load(&HostDescriptorFiles, &self.manager.paths().descriptor).unwrap().value.unwrap()
        }

        fn claude(&self) -> serde_json::Value {
            serde_json::from_slice(&fs::read(self.env.home.join(".claude.json")).unwrap()).unwrap()
        }
    }

    fn never() -> Cancel {
        Cancel::new()
    }

    // client-manager.test.cjs: "detection is read-only; bulk enable and disable preserve existing settings ...".
    #[test]
    fn enable_publishes_the_descriptor_and_the_registration_and_disable_removes_them() {
        let f = Fixture::new();
        assert!(!f.storage.exists(), "detection creates nothing");
        assert_eq!(f.manager.rows().iter().find(|r| r.info.id == "claude-code").unwrap().status, "disabled");
        f.manager.sync(true, true, &never());
        assert_eq!(f.manager.error(), "");
        let registered = &f.claude()["mcpServers"]["agentdesklink"];
        assert_eq!(registered["args"][0], "--managed");
        assert_eq!(f.claude()["otherSetting"], 42);
        let published = f.descriptor();
        assert!(published.enabled);
        assert_eq!(published.env["K"], "one");
        assert_eq!(f.manager.rows().iter().find(|r| r.info.id == "claude-code").unwrap().status, "enabled");
        f.manager.sync(false, true, &never());
        assert!(!f.descriptor().enabled);
        assert!(f.claude()["mcpServers"].get("agentdesklink").is_none());
        assert_eq!(f.claude()["mcpServers"]["existing"]["command"], "keep-me");
    }

    // client-manager.test.cjs: "disable cancels an enable waiting for browser/runtime preparation".
    #[test]
    fn a_disable_during_preparation_leaves_the_reservation_unpublished() {
        let f = Fixture::new();
        let (release, gate) = std::sync::mpsc::channel();
        *f.env.gate.lock().unwrap() = Some(gate);
        let enabling = {
            let manager = f.manager.clone();
            thread::spawn(move || manager.sync(true, true, &Cancel::new()))
        };
        while f.env.launches.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        let reserved = f.descriptor();
        assert!(!reserved.enabled && reserved.env.is_empty());
        let ticket = f.manager.begin(false, true);
        assert!(!f.descriptor().enabled);
        drop(release);
        enabling.join().unwrap();
        f.manager.run(ticket, &never());
        assert!(!f.descriptor().enabled);
        assert!(f.claude()["mcpServers"].get("agentdesklink").is_none());
    }

    // client-manager.test.cjs: "revocation is immediate before failed config cleanup and permission refresh".
    #[test]
    fn begin_revokes_at_once_with_a_new_generation_and_the_refresh_publishes_new_environment() {
        let f = Fixture::new();
        f.manager.sync(true, true, &never());
        let before = f.descriptor();
        *f.env.env_value.lock().unwrap() = "two".into();
        let ticket = f.manager.begin(true, false);
        let revoked = f.descriptor();
        assert!(!revoked.enabled);
        assert_ne!(before.generation, revoked.generation);
        f.manager.run(ticket, &never());
        let current = f.descriptor();
        assert!(current.enabled);
        assert_eq!(current.env["K"], "two");
    }

    // client-manager.test.cjs: "other windows cannot silently take over or disable the active workspace".
    #[test]
    fn another_window_needs_an_explicit_take_to_replace_or_disable() {
        let f = Fixture::new();
        f.manager.sync(true, true, &never());
        let other = Fixture::manager(&Arc::new(TestEnv {
            home: f.env.home.clone(),
            owner: Mutex::new("workspace-b".into()),
            allowed: AtomicBool::new(true),
            gate: Mutex::new(None),
            launches: AtomicUsize::new(0),
            env_value: Mutex::new("b".into()),
        }), &f.storage);
        other.sync(true, false, &never());
        assert!(other.error().contains("他のワークスペース"));
        assert_eq!(f.descriptor().owner, "workspace-a");
        other.sync(true, true, &never());
        assert_eq!(f.descriptor().owner, "workspace-b");
        f.manager.sync(false, false, &never());
        assert!(f.descriptor().enabled, "the former owner cannot disable the new one's registration");
        assert!(f.claude()["mcpServers"]["agentdesklink"].is_object());
        f.manager.sync(false, true, &never());
        assert!(!f.descriptor().enabled);
        assert!(f.claude()["mcpServers"].get("agentdesklink").is_none());
    }

    // client-manager.test.cjs: "trust loss and disposal prevent publication after asynchronous preparation".
    #[test]
    fn trust_loss_and_disposal_prevent_publication() {
        for dispose in [false, true] {
            let f = Fixture::new();
            let (release, gate) = std::sync::mpsc::channel();
            *f.env.gate.lock().unwrap() = Some(gate);
            let enabling = {
                let manager = f.manager.clone();
                thread::spawn(move || manager.sync(true, true, &Cancel::new()))
            };
            while f.env.launches.load(Ordering::SeqCst) == 0 {
                thread::sleep(Duration::from_millis(5));
            }
            if dispose {
                f.manager.dispose();
            } else {
                f.env.allowed.store(false, Ordering::SeqCst);
            }
            let _ = release.send(());
            enabling.join().unwrap();
            assert!(!f.descriptor().enabled, "dispose={dispose}");
            assert!(f.claude()["mcpServers"].get("agentdesklink").is_none());
        }
    }

    // client-manager.test.cjs: "one malformed client does not prevent other clients registering, or revocation on disable".
    #[test]
    fn a_malformed_client_does_not_block_the_others() {
        let f = Fixture::new();
        let cursor = f.env.home.join(".cursor");
        fs::create_dir(&cursor).unwrap();
        fs::write(cursor.join("mcp.json"), "{broken").unwrap();
        f.manager.sync(true, true, &never());
        let status = |id: &str| f.manager.rows().into_iter().find(|r| r.info.id == id).unwrap().status;
        assert_eq!(status("cursor"), "error");
        assert_eq!(status("claude-code"), "enabled");
        f.manager.sync(false, true, &never());
        assert!(!f.descriptor().enabled);
        assert_eq!(fs::read_to_string(cursor.join("mcp.json")).unwrap(), "{broken");
    }

    // client-manager.test.cjs: "a later explicit action in another window wins over an older slow enable".
    #[test]
    fn a_later_explicit_action_in_another_window_wins_over_an_older_slow_enable() {
        let f = Fixture::new();
        let (release, gate) = std::sync::mpsc::channel();
        *f.env.gate.lock().unwrap() = Some(gate);
        let slow = {
            let manager = f.manager.clone();
            thread::spawn(move || manager.sync(true, true, &Cancel::new()))
        };
        while f.env.launches.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        let other = Fixture::manager(&Arc::new(TestEnv {
            home: f.env.home.clone(),
            owner: Mutex::new("workspace-b".into()),
            allowed: AtomicBool::new(true),
            gate: Mutex::new(None),
            launches: AtomicUsize::new(0),
            env_value: Mutex::new("b".into()),
        }), &f.storage);
        other.sync(true, true, &never());
        let _ = release.send(());
        slow.join().unwrap();
        let current = f.descriptor();
        assert_eq!((current.owner.as_str(), current.enabled), ("workspace-b", true));
    }

    #[test]
    fn a_cancelled_request_stops_the_run_without_publishing() {
        let f = Fixture::new();
        let (_release, gate) = std::sync::mpsc::channel::<()>();
        *f.env.gate.lock().unwrap() = Some(gate);
        let request = Cancel::new();
        let canceller = {
            let request = request.clone();
            let env = f.env.clone();
            thread::spawn(move || {
                while env.launches.load(Ordering::SeqCst) == 0 {
                    thread::sleep(Duration::from_millis(5));
                }
                request.cancel();
            })
        };
        f.manager.sync(true, true, &request);
        canceller.join().unwrap();
        assert!(!f.descriptor().enabled);
        assert_eq!(f.manager.error(), "", "a cancellation is not an error");
    }

    fn second_env(f: &Fixture) -> Arc<TestEnv> {
        Arc::new(TestEnv {
            home: f.env.home.clone(),
            owner: Mutex::new("workspace-a".into()),
            allowed: AtomicBool::new(true),
            gate: Mutex::new(None),
            launches: AtomicUsize::new(0),
            env_value: Mutex::new("late".into()),
        })
    }

    // Rule 2 of the module documentation: another window's bulk action holds
    // the external clients before it revokes; an enable that was still
    // installing its runtime then publishes nothing.
    #[test]
    fn a_hold_that_appears_during_the_installation_stops_the_publication() {
        let f = Fixture::new();
        let env = second_env(&f);
        let held = env.clone();
        let installer: Installer = Arc::new(move |_, _, _| {
            held.allowed.store(false, Ordering::SeqCst);
            Ok(())
        });
        let manager = Manager::new(env, &f.storage, config::host_files(), Arc::new(HostDescriptorFiles), installer);
        manager.sync(true, true, &never());
        let current = f.descriptor();
        assert!(!current.enabled && current.env.is_empty(), "only the reservation was written");
        assert_eq!(manager.error(), "");
        assert!(f.claude()["mcpServers"].get("agentdesklink").is_none());
    }

    /// Lets the write of an enabled descriptor through and then acts as the
    /// other window whose revocation met the lock of that write.
    struct LateRevocation {
        env: Arc<TestEnv>,
        writes: AtomicUsize,
    }

    impl DescriptorFiles for LateRevocation {
        fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String> {
            HostDescriptorFiles.read(path)
        }
        fn write(&self, path: &Path, snapshot: Option<&[u8]>, updated: &[u8], mode: u32) -> Result<(), String> {
            HostDescriptorFiles.write(path, snapshot, updated, mode)?;
            let value: serde_json::Value = serde_json::from_slice(updated).unwrap();
            if value["enabled"] == true {
                self.writes.fetch_add(1, Ordering::SeqCst);
                self.env.allowed.store(false, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    // Rule 2, the other half: the hold arrived while the enabled descriptor
    // was being written. The enable takes its own publication back.
    #[test]
    fn a_publication_that_turns_out_too_late_is_taken_back() {
        let f = Fixture::new();
        let env = second_env(&f);
        let files = Arc::new(LateRevocation { env: env.clone(), writes: AtomicUsize::new(0) });
        let installer: Installer = Arc::new(|_, _, _| Ok(()));
        let manager = Manager::new(env, &f.storage, config::host_files(), files.clone(), installer);
        manager.sync(true, true, &never());
        assert_eq!(files.writes.load(Ordering::SeqCst), 1, "the enabled descriptor was written once");
        let current = f.descriptor();
        assert!(!current.enabled, "and taken back");
        assert_eq!(current.owner, "workspace-a");
        assert_eq!(manager.error(), "");
        assert!(f.claude()["mcpServers"].get("agentdesklink").is_none(), "no client was registered");
    }

    // Rule 3: a revocation from the reader thread never waits, and is not lost
    // to a writer that holds the descriptor at that moment.
    #[test]
    fn a_revocation_that_meets_a_writer_is_retried_until_it_is_written() {
        let f = Fixture::new();
        f.manager.sync(true, true, &never());
        let enabled = f.descriptor();
        assert!(enabled.enabled);
        let lock = PathBuf::from(format!("{}.agentdesklink.lock", f.manager.paths().descriptor.display()));
        fs::write(&lock, "").unwrap();
        let started = std::time::Instant::now();
        assert_eq!(f.manager.revoke(true), Ok(()));
        assert!(started.elapsed() < Duration::from_millis(500), "the caller does not wait for the writer");
        assert!(f.descriptor().enabled, "the writer still holds the descriptor");
        thread::sleep(Duration::from_millis(60));
        fs::remove_file(&lock).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while f.descriptor().enabled {
            assert!(std::time::Instant::now() < deadline, "the revocation was lost");
            thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(f.descriptor().generation, enabled.generation);
        assert_eq!(f.manager.error(), "");
    }

    // The retry belongs to the action that asked for it: a newer enable of
    // this window is not revoked by an older revocation that was still waiting.
    #[test]
    fn a_waiting_revocation_does_not_undo_a_newer_enable() {
        let f = Fixture::new();
        f.manager.sync(true, true, &never());
        let lock = PathBuf::from(format!("{}.agentdesklink.lock", f.manager.paths().descriptor.display()));
        fs::write(&lock, "").unwrap();
        assert_eq!(f.manager.revoke(true), Ok(()));
        // The newer action: its own immediate revocation meets the lock too
        // and is reported; then the lock goes and the user enables again.
        fs::remove_file(&lock).unwrap();
        f.manager.sync(true, true, &never());
        thread::sleep(Duration::from_millis(150));
        assert!(f.descriptor().enabled, "the stale retry stopped");
    }
}
