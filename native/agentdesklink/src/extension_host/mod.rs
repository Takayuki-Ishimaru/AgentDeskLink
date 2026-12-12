//! The sidecar: `agentdesklink --host-extension`.
//!
//! One process per VS Code window holds all extension logic. The shim
//! (`dist/extension/extension.cjs`) starts it, relays VS Code API calls and
//! nothing else. The wire contract is `docs/EXTENSION_HOST_PROTOCOL.md`; the
//! design is `docs/NODE_FREE_DESIGN.md`.
//!
//! # Module map
//!
//! | Module | Owner | Responsibility |
//! |---|---|---|
//! | `wire` | P1 | Framing, message classes, limits, send queue |
//! | `peer` | P1 | Requests to the shim, production `VsCode` |
//! | `host` | P1 | `trait VsCode`, snapshot, `Shared<Host>`, lanes, `Cancel`, `Context` |
//! | `core` | P1 | Typed entry to `adl_extension_core::dispatch` |
//! | `log` | P1 | Output-channel logger, test trace |
//! | `testing` | P1 | `FakeVsCode` for unit tests, probe methods for wire tests |
//! | `settings` `runtime` `control` `browser` `provider` `policy` | P3 | Settings, self-verification, operation control, browser detection, MCP definitions, revocation policy |
//! | `approval` `approval_dialog` `approval_text` | P4 | Approval broker |
//! | `panel` `panel_render` `desktop_app` | P5 | Settings panel |
//! | `clients` | P6 | External AI clients |
//! | `updates` | P7 | Updates |
//!
//! # Threads
//!
//! * The reader thread (the main thread) parses each line and routes it. It
//!   runs the `start`, `host_changed` and `shutdown` hooks itself, in receive
//!   order, so a revocation is complete before the next message is looked at.
//!   It never waits for the shim.
//! * Requests from the shim run on lanes (`host::Lane`) and may wait for the
//!   shim. `$/cancel` answers the request at once and triggers its `Cancel`.
//! * One writer thread drains the send queue.
//!
//! # Hooks every stateful module provides
//!
//! `start(&Arc<Context>)` after `initialize`, `host_changed(&Arc<Context>,
//! &HostChange)` after the snapshot was replaced, `shutdown(&Arc<Context>)`
//! once on `shutdown` or end of input. Hooks must return quickly and must not
//! call a blocking `VsCode` method; they queue long work on a lane.
//! The fixed call order is in `start_modules`, `host_changed` and
//! `shutdown_modules` below.
//!
//! Nothing in this tree may write to standard output: it is the wire.


pub mod approval;
pub mod approval_dialog;
pub mod approval_text;
pub mod browser;
pub mod clients;
pub mod control;
pub mod core;
pub mod desktop_app;
pub mod host;
pub mod log;
pub mod panel;
pub mod panel_render;
pub mod peer;
pub mod policy;
pub mod provider;
pub mod runtime;
pub mod settings;
pub mod testing;
pub mod updates;
pub mod wire;

use host::{Cancel, Cause, Context, HostAction, HostChange, Init, Lane, Snapshot, VsCode};
use log::{Direction, Trace};
use peer::Peer;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    io::{self, BufRead, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    process,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use wire::{
    CANCEL_METHOD, Incoming, MAX_INFLIGHT, MAX_PANEL_MESSAGE_BYTES, PROTOCOL, RpcError, SendQueue,
    WireError, code,
};

/// The sidecar ends at most this long after its input ended, whatever its
/// threads are doing (the contract is 1.5 s).
const EXIT_GRACE: Duration = Duration::from_millis(1000);

/// `<platform>-<arch>` in VS Code's naming, for example `win32-x64`.
pub fn target() -> String {
    let platform = match env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{platform}-{arch}")
}

fn start_modules(context: &Arc<Context>) {
    settings::start(context);
    runtime::start(context);
    control::start(context);
    browser::start(context);
    policy::start(context);
    approval::start(context);
    provider::start(context);
    clients::start(context);
    updates::start(context);
    panel::start(context);
}

/// Revocation first (`policy`, `approval`, `provider`), presentation last.
fn host_changed(context: &Arc<Context>, change: &HostChange) {
    settings::host_changed(context, change);
    policy::host_changed(context, change);
    approval::host_changed(context, change);
    provider::host_changed(context, change);
    clients::host_changed(context, change);
    updates::host_changed(context, change);
    panel::host_changed(context, change);
}

/// Replaces the snapshot and runs the `host_changed` hooks. The router calls
/// this for `host.changed`; `FakeVsCode` calls it for a simulated change.
/// `snapshot.seq` must be greater than the current one.
pub fn deliver_host_change(
    context: &Arc<Context>,
    cause: Cause,
    keys: Vec<String>,
    snapshot: Snapshot,
) -> Result<(), WireError> {
    let seq = snapshot.seq;
    let previous = context.state.with(|host| {
        (seq > host.snapshot.seq).then(|| std::mem::replace(&mut host.snapshot, snapshot))
    });
    let previous = previous.ok_or(WireError::Malformed("host.changed seq does not increase"))?;
    host_changed(
        context,
        &HostChange {
            seq,
            cause,
            keys,
            previous,
        },
    );
    Ok(())
}

fn shutdown_modules(context: &Arc<Context>) {
    approval::shutdown(context);
    provider::shutdown(context);
    clients::shutdown(context);
    updates::shutdown(context);
    control::shutdown(context);
    panel::shutdown(context);
}

type Handler = Box<dyn FnOnce(&Arc<Context>, &Cancel) -> Result<Value, RpcError> + Send>;

fn done(result: Result<(), RpcError>) -> Result<Value, RpcError> {
    result.map(|()| Value::Null)
}

/// The nine commands of the manifest. Anything else is refused.
fn command(id: &str) -> Option<(Lane, Handler)> {
    let entry: (Lane, Handler) = match id {
        "agentdesklink.openSettings" => (
            Lane::Misc,
            Box::new(|context, _| done(context.vscode.host_run(&HostAction::FocusPanel))),
        ),
        "agentdesklink.openLogs" => (
            Lane::Misc,
            Box::new(|context, _| done(context.vscode.host_run(&HostAction::ShowLog))),
        ),
        "agentdesklink.openWorkspaceSettings" => (
            Lane::Misc,
            Box::new(|context, _| done(context.vscode.host_run(&HostAction::OpenSettings))),
        ),
        "agentdesklink.checkForUpdates" => (
            Lane::Updates,
            Box::new(|context, cancel| done(updates::check(context, true, cancel))),
        ),
        "agentdesklink.emergencyStop" => (
            Lane::Control,
            Box::new(|context, cancel| done(control::emergency_stop(context, cancel))),
        ),
        "agentdesklink.resumeOperations" => (
            Lane::Control,
            Box::new(|context, cancel| done(control::resume(context, cancel))),
        ),
        "agentdesklink.enableAllClients" => (
            Lane::Clients,
            Box::new(|context, cancel| done(clients::set_all_enabled(context, true, cancel))),
        ),
        "agentdesklink.disableAllClients" => (
            Lane::Clients,
            Box::new(|context, cancel| done(clients::set_all_enabled(context, false, cancel))),
        ),
        "agentdesklink.refreshClients" => (
            Lane::Clients,
            Box::new(|context, cancel| done(clients::refresh(context, cancel))),
        ),
        _ => return None,
    };
    Some(entry)
}

struct Inflight {
    method: String,
    cancel: Cancel,
    responded: AtomicBool,
}

type InflightTable = Arc<Mutex<HashMap<u64, Arc<Inflight>>>>;

/// Sends the one response of a request. The first caller wins; a handler that
/// finishes after `$/cancel` was answered is silently ignored.
fn answer(
    peer: &Peer,
    table: &InflightTable,
    id: u64,
    entry: &Inflight,
    result: Result<Value, RpcError>,
) {
    if !entry.responded.swap(true, Ordering::SeqCst) {
        table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        peer.respond(id, &entry.method, &result);
    }
}

#[derive(Deserialize)]
struct HostChangedParams {
    seq: u64,
    cause: Cause,
    #[serde(default)]
    keys: Vec<String>,
    snapshot: Snapshot,
}

enum Flow {
    Continue,
    Stop,
}

enum Route {
    Refuse(RpcError),
    Lane(Lane, Handler),
    /// Probe requests are independent of each other and of the lanes.
    Thread(Handler),
}

struct Router {
    context: Arc<Context>,
    peer: Peer,
    trace: Arc<Trace>,
    inflight: InflightTable,
    probe: bool,
    last_id: u64,
    shut: bool,
}

impl Router {
    fn spawn(&self, lane: Option<Lane>, id: u64, entry: Arc<Inflight>, handler: Handler) {
        let context = Arc::clone(&self.context);
        let peer = self.peer.clone();
        let table = Arc::clone(&self.inflight);
        let job = move || {
            let result = if entry.cancel.is_cancelled() {
                Err(RpcError::cancelled())
            } else {
                catch_unwind(AssertUnwindSafe(|| handler(&context, &entry.cancel)))
                    .unwrap_or_else(|_| Err(RpcError::internal()))
            };
            answer(&peer, &table, id, &entry, result);
        };
        match lane {
            Some(lane) => self.context.lanes.spawn(lane, job),
            None => {
                let _ = thread::Builder::new().name("adl-probe".into()).spawn(job);
            }
        }
    }

    fn request(&mut self, id: u64, method: String, params: Value) -> Result<Flow, WireError> {
        if id <= self.last_id {
            return Err(WireError::Malformed("request id does not increase"));
        }
        self.last_id = id;
        self.trace
            .request(Direction::Received, id, &method, &params);
        let entry = Arc::new(Inflight {
            method,
            cancel: Cancel::new(),
            responded: AtomicBool::new(false),
        });
        if entry.method == "shutdown" {
            self.shutdown();
            self.peer.respond(id, "shutdown", &Ok(Value::Null));
            return Ok(Flow::Stop);
        }
        {
            let mut table = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
            if table.len() >= MAX_INFLIGHT {
                drop(table);
                self.peer.respond(id, &entry.method, &Err(RpcError::busy()));
                return Ok(Flow::Continue);
            }
            table.insert(id, Arc::clone(&entry));
        }
        let route = match entry.method.as_str() {
            "mcp.provide" => match params["seq"].as_u64() {
                Some(seq) => Route::Lane(
                    Lane::Provider,
                    Box::new(move |context, cancel| provider::provide(context, seq, cancel)),
                ),
                None => Route::Refuse(RpcError::invalid_params()),
            },
            "command.run" => match params["id"].as_str().and_then(command) {
                Some((lane, handler)) => Route::Lane(lane, handler),
                None => Route::Refuse(RpcError::invalid_params()),
            },
            "panel.open" => Route::Lane(
                Lane::Panel,
                Box::new(move |context, cancel| panel::open(context, &params, cancel)),
            ),
            testing::PROBE_METHOD if self.probe => {
                let peer = self.peer.clone();
                Route::Thread(Box::new(move |context, cancel| {
                    testing::probe(context, &peer, &params, cancel)
                }))
            }
            "initialize" => Route::Refuse(RpcError::new(
                code::REJECTED,
                "初期化は 1 回だけです / initialize is accepted once",
            )),
            _ => Route::Refuse(RpcError::unknown_method()),
        };
        match route {
            // Refusals are answered here, so they keep receive order.
            Route::Refuse(error) => answer(&self.peer, &self.inflight, id, &entry, Err(error)),
            Route::Lane(lane, handler) => self.spawn(Some(lane), id, entry, handler),
            Route::Thread(handler) => self.spawn(None, id, entry, handler),
        }
        Ok(Flow::Continue)
    }

    fn notification(&mut self, method: &str, params: Value) -> Result<(), WireError> {
        self.trace
            .notification(Direction::Received, method, &params);
        match method {
            CANCEL_METHOD => {
                let entry = params["id"].as_u64().and_then(|id| {
                    self.inflight
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(&id)
                        .cloned()
                        .map(|entry| (id, entry))
                });
                // Unknown, finished and never-issued ids are ignored: the
                // response may have crossed the cancellation.
                if let Some((id, entry)) = entry {
                    // Answer before waking the handler: once the response is
                    // claimed, whatever the handler returns is discarded, so
                    // a cancelled request can only ever answer `cancelled`.
                    answer(
                        &self.peer,
                        &self.inflight,
                        id,
                        &entry,
                        Err(RpcError::cancelled()),
                    );
                    entry.cancel.cancel();
                }
            }
            "host.changed" => {
                // A change the sidecar cannot read would leave it acting on a
                // stale snapshot, so it ends the connection instead.
                let change: HostChangedParams = serde_json::from_value(params)
                    .map_err(|_| WireError::Malformed("invalid host.changed"))?;
                if change.snapshot.seq != change.seq {
                    return Err(WireError::Malformed(
                        "host.changed seq differs from its snapshot",
                    ));
                }
                deliver_host_change(&self.context, change.cause, change.keys, change.snapshot)?;
            }
            "panel.message" => {
                let Value::Object(mut params) = params else {
                    return Ok(());
                };
                let message = params.remove("message").unwrap_or(Value::Null);
                let size = serde_json::to_vec(&message).map_or(usize::MAX, |bytes| bytes.len());
                if size > MAX_PANEL_MESSAGE_BYTES {
                    self.context
                        .log
                        .warn("パネルからの大きすぎるメッセージを無視しました / Ignored an oversized panel message");
                    return Ok(());
                }
                let context = Arc::clone(&self.context);
                self.context
                    .lanes
                    .spawn(Lane::Panel, move || panel::message(&context, message));
            }
            "panel.closed" => {
                let context = Arc::clone(&self.context);
                self.context
                    .lanes
                    .spawn(Lane::Panel, move || panel::closed(&context));
            }
            // Both ends ship in one VSIX, so an unknown notification is a
            // defect, but it cannot be answered and is harmless to skip.
            _ => {}
        }
        Ok(())
    }

    /// Runs the shutdown hooks once and withdraws everything in flight.
    fn shutdown(&mut self) {
        if std::mem::replace(&mut self.shut, true) {
            return;
        }
        self.context.stopping.cancel();
        shutdown_modules(&self.context);
    }

    fn end(&mut self) {
        // Requests to the shim can no longer be answered.
        self.peer.close();
        self.shutdown();
        let entries: Vec<_> = self
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for entry in entries {
            entry.cancel.cancel();
        }
    }
}

pub struct Options {
    /// Enables the `$/probe` request used by the wire tests.
    pub probe: bool,
}

impl Options {
    pub fn from_env() -> Self {
        Self {
            probe: env::var_os(testing::PROBE_ENV).is_some_and(|value| value == "1"),
        }
    }
}

/// Serves one connection until the input ends, `shutdown` is answered or the
/// connection fails. `ending` is called with the outcome as soon as it is
/// known, before any cleanup that could stall.
pub fn serve(
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
    options: Options,
    trace: Arc<Trace>,
    fatal: impl Fn(&'static str) + Send + Sync + 'static,
    ending: impl FnOnce(Result<(), &'static str>),
) -> Result<(), &'static str> {
    host::mark_reader_thread(true);
    let queue = Arc::new(SendQueue::new(wire::SEND_QUEUE_CAPACITY));
    let peer = Peer::new(Arc::clone(&queue), Arc::clone(&trace), fatal);
    let writer = {
        let peer = peer.clone();
        peer::spawn_writer(Arc::clone(&queue), output, move || {
            peer.fail("extension host output failed")
        })
    };
    let mut router = None;
    let result = connection(&mut input, &peer, &trace, &options, &mut router);
    trace.event(
        "end",
        match &result {
            Ok(()) => "clean",
            Err(reason) => reason,
        },
    );
    ending(result);
    match &mut router {
        Some(router) => router.end(),
        None => {
            peer.close();
        }
    }
    queue.close();
    let _ = writer.join();
    host::mark_reader_thread(false);
    result
}

fn connection(
    input: &mut impl BufRead,
    peer: &Peer,
    trace: &Arc<Trace>,
    options: &Options,
    slot: &mut Option<Router>,
) -> Result<(), &'static str> {
    let fail = |error: WireError| {
        trace.event("violation", error.detail());
        error.describe()
    };
    let mut line = Vec::new();
    if !wire::read_line(input, &mut line).map_err(fail)? {
        return Ok(());
    }
    let (id, params) = match wire::parse(&line).map_err(fail)? {
        Incoming::Request { id, method, params } if method == "initialize" => (id, params),
        _ => return Err("extension host did not start with initialize"),
    };
    trace.request(Direction::Received, id, "initialize", &params);
    // Exact match only: both ends ship in the same VSIX, so nothing is negotiated.
    if params["protocol"].as_u64() != Some(PROTOCOL) {
        peer.respond(
            id,
            "initialize",
            &Err(RpcError::new(
                code::PROTOCOL_MISMATCH,
                "拡張機能とネイティブランタイムの版が一致しません。拡張機能を再インストールしてください / The extension and its native runtime do not match. Reinstall the extension",
            )),
        );
        return Err("extension host protocol version mismatch");
    }
    let init: Init = match serde_json::from_value(params) {
        Ok(init) => init,
        Err(_) => {
            peer.respond(id, "initialize", &Err(RpcError::invalid_params()));
            return Err("invalid extension host initialize request");
        }
    };
    let vscode: Arc<dyn VsCode> = Arc::new(peer.clone());
    let context = Context::new(init, vscode);
    let router = slot.insert(Router {
        context: Arc::clone(&context),
        peer: peer.clone(),
        trace: Arc::clone(trace),
        inflight: Arc::default(),
        probe: options.probe,
        last_id: id,
        shut: false,
    });
    start_modules(&context);
    peer.respond(
        id,
        "initialize",
        &Ok(json!({
            "protocol": PROTOCOL,
            "version": env!("CARGO_PKG_VERSION"),
            "target": target(),
            "runtime": runtime::describe(&context),
        })),
    );
    loop {
        if !wire::read_line(input, &mut line).map_err(fail)? {
            return Ok(());
        }
        match wire::parse(&line).map_err(fail)? {
            Incoming::Request { id, method, params } => {
                if let Flow::Stop = router.request(id, method, params).map_err(fail)? {
                    return Ok(());
                }
            }
            Incoming::Notification { method, params } => {
                router.notification(&method, params).map_err(fail)?;
            }
            Incoming::Response { id, result } => peer.resolve(id, result).map_err(fail)?,
        }
    }
}

/// Entry point of `agentdesklink --host-extension`.
pub fn run() -> Result<(), &'static str> {
    let trace = Arc::new(Trace::from_env());
    trace.event("start", env!("CARGO_PKG_VERSION"));
    let fatal_trace = Arc::clone(&trace);
    let result = serve(
        io::stdin().lock(),
        io::stdout(),
        Options::from_env(),
        trace,
        move |reason| {
            // Raised off the reader thread, which may be blocked in a read.
            fatal_trace.event("fatal", reason);
            eprintln!("agentdesklink: {reason}");
            process::exit(1);
        },
        |outcome| {
            // The connection is over: nothing below may keep the process
            // alive, not a hook, a lane or a writer stuck in a full pipe.
            if let Err(reason) = outcome {
                eprintln!("agentdesklink: {reason}");
            }
            let _ = thread::Builder::new()
                .name("adl-exit-watchdog".into())
                .spawn(move || {
                    thread::sleep(EXIT_GRACE);
                    process::exit(i32::from(outcome.is_err()));
                });
        },
    );
    if result.is_err() {
        // Already reported above.
        process::exit(1);
    }
    Ok(())
}
