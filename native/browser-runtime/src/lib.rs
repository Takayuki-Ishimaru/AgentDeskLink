use std::cell::RefCell;
use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

mod cache;
pub mod dom_scroll;
mod drag;
pub mod gesture;
mod headers;
pub mod input;
mod key_input;
mod launch;
mod locator;
mod read;
mod tab_order;

pub use key_input::PressKey;
pub use tab_order::{
    FocusKind, FocusNode, next_focus_stop, next_tab_stop, next_tab_stop_with_radios,
};

const MAX_INPUT: u32 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Operation {
    GestureValidate {
        plan: Value,
        policy: Value,
        reference: Value,
    },
    GestureProbe(gesture::LiveProbe),
    DragStep {
        state: drag::State,
        step: drag::Event,
    },
    LauncherNew,
    LauncherEvent {
        launcher: u64,
        event: launch::Event,
    },
    LauncherDrop {
        launcher: u64,
    },
    LocatorStep {
        state: locator::State,
        event: locator::Event,
    },
    ReadParams {
        command: read::Command,
    },
    ReadError {
        description: String,
    },
    DocumentIdentity {
        frame_id: String,
        loader_id: String,
    },
    RequestHeaders {
        headers: Vec<(String, String)>,
        host: String,
        resource_type: Option<String>,
    },
    ResponseHeaders {
        headers: Vec<(String, Option<headers::IncomingHeader>)>,
        cookies: Vec<String>,
    },
    CacheEligible {
        method: String,
        kind: String,
        header_names: Vec<String>,
    },
    CacheNew,
    CacheGet {
        cache: u64,
        key: String,
        now: f64,
    },
    CachePut {
        cache: u64,
        key: String,
        id: u64,
        status: u16,
        set_cookie: bool,
        vary: bool,
        control: String,
        age: Option<f64>,
        date: Option<f64>,
        now: f64,
        body_len: usize,
    },
    CacheClear {
        cache: u64,
    },
    CacheDrop {
        cache: u64,
    },
    ScrollStep {
        state: dom_scroll::State,
        event: dom_scroll::Event,
    },
    MouseInput {
        intent: input::MouseIntent,
        point: input::Point,
    },
    TouchInput {
        phase: input::TouchPhase,
        point: Option<input::Point>,
    },
    KeyInput {
        empty: bool,
        is_mac: bool,
    },
}

fn handle(runtime: &mut Runtime, request: Operation) -> Value {
    match request {
        Operation::GestureValidate {
            plan,
            policy,
            reference,
        } => gesture::validate(&plan, &policy, &reference),
        Operation::GestureProbe(request) => gesture::probe(&request),
        Operation::DragStep { state, step } => json!(drag::step(state, step)),
        Operation::LauncherNew => {
            runtime.next_launcher += 1;
            let launcher = runtime.next_launcher;
            runtime
                .launchers
                .insert(launcher, launch::Launcher::default());
            json!(launcher)
        }
        Operation::LauncherEvent { launcher, event } => {
            json!(
                runtime
                    .launchers
                    .get_mut(&launcher)
                    .map(|launcher| launcher.event(event))
            )
        }
        Operation::LauncherDrop { launcher } => {
            json!(runtime.launchers.remove(&launcher).is_some())
        }
        Operation::LocatorStep { state, event } => json!(locator::transition(state, event)),
        Operation::ReadParams { command } => read::params(command),
        Operation::ReadError { description } => json!(read::exception_code(&description)),
        Operation::DocumentIdentity {
            frame_id,
            loader_id,
        } => json!(read::document_identity(frame_id, loader_id)),
        Operation::RequestHeaders {
            headers,
            host,
            resource_type,
        } => json!(headers::request_headers(headers, host, resource_type)),
        Operation::ResponseHeaders { headers, cookies } => {
            json!(headers::response_headers(headers, cookies))
        }
        Operation::CacheEligible {
            method,
            kind,
            header_names,
        } => {
            json!(cache::request_eligible(&method, &kind, &header_names))
        }
        Operation::CacheNew => {
            runtime.next_cache += 1;
            runtime
                .caches
                .insert(runtime.next_cache, cache::ResourceCache::default());
            json!(runtime.next_cache)
        }
        Operation::CacheGet { cache, key, now } => {
            json!(
                runtime
                    .caches
                    .get_mut(&cache)
                    .map_or((None, None), |entry| entry.get(&key, now))
            )
        }
        Operation::CachePut {
            cache,
            key,
            id,
            status,
            set_cookie,
            vary,
            control,
            age,
            date,
            now,
            body_len,
        } => {
            let evicted = age.zip(date).and_then(|(age, date)| {
                let remaining = cache::expiry(cache::Freshness {
                    status,
                    set_cookie,
                    vary,
                    control: &control,
                    age,
                    date,
                    now,
                    body_len,
                })?;
                let entry = runtime.caches.get_mut(&cache)?;
                Some(entry.put(key, id, now + remaining, body_len))
            });
            json!(evicted)
        }
        Operation::CacheClear { cache } => {
            if let Some(entry) = runtime.caches.get_mut(&cache) {
                entry.clear();
            }
            Value::Null
        }
        Operation::CacheDrop { cache } => {
            runtime.caches.remove(&cache);
            Value::Null
        }
        Operation::ScrollStep { state, event } => json!(dom_scroll::transition(state, event)),
        Operation::MouseInput { intent, point } => json!(input::mouse(intent, point)),
        Operation::TouchInput { phase, point } => json!(input::touch(phase, point)),
        Operation::KeyInput { empty, is_mac } => json!(key_input::plan(empty, is_mac)),
    }
}

#[derive(Default)]
struct Runtime {
    input: Vec<u8>,
    output: Vec<u8>,
    next_cache: u64,
    caches: HashMap<u64, cache::ResourceCache>,
    next_launcher: u64,
    launchers: HashMap<u64, launch::Launcher>,
}

thread_local! { static BROWSER: RefCell<Runtime> = RefCell::default(); }

// The byte interface of the JSON dispatcher above (`handle`). It was the entry
// of the retired JavaScript host; the server calls the modules directly, and
// this crate's own tests are the only callers left.
#[unsafe(no_mangle)]
pub extern "C" fn browser_input(size: u32) -> *mut u8 {
    BROWSER.with_borrow_mut(|buffer| {
        buffer.input.clear();
        buffer.output.clear();
        if size == 0 || size > MAX_INPUT {
            return std::ptr::null_mut();
        }
        buffer.input.resize(size as usize, 0);
        buffer.input.as_mut_ptr()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn browser_run() -> bool {
    BROWSER.with_borrow_mut(|buffer| {
        let Ok(request) = serde_json::from_slice(&buffer.input) else {
            return false;
        };
        let result = handle(buffer, request);
        serde_json::to_writer(&mut buffer.output, &result).is_ok()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn browser_output() -> *const u8 {
    BROWSER.with_borrow(|buffer| buffer.output.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn browser_output_len() -> usize {
    BROWSER.with_borrow(|buffer| buffer.output.len())
}

#[unsafe(no_mangle)]
pub extern "C" fn browser_clear() {
    BROWSER.with_borrow_mut(|buffer| {
        buffer.input.clear();
        buffer.output.clear();
    });
}

#[cfg(test)]
mod tests {
    use super::Operation;

    #[test]
    fn key_input_rejects_malformed_requests() {
        for request in [
            r#"{"op":"key_input","empty":true}"#,
            r#"{"op":"key_input","is_mac":false}"#,
            r#"{"op":"key_input","empty":"yes","is_mac":false}"#,
            r#"{"op":"key_input","empty":true,"is_mac":1}"#,
        ] {
            assert!(
                serde_json::from_str::<Operation>(request).is_err(),
                "{request}"
            );
        }
        assert!(
            serde_json::from_str::<Operation>(r#"{"op":"key_input","empty":true,"is_mac":false}"#)
                .is_ok()
        );
    }
}
