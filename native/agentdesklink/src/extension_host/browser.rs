//! P3. Browser detection (replaces `native-browser.ts`).
//!
//! Calls `crate::browser_host` directly instead of spawning
//! `--host-browser`, and keeps the `agentdesklink.installedBrowser` memento
//! through `Context::update_state`.
//!
//! The provider runs a detection for every definition it computes and stores
//! the result here for the panel ([`installed`], [`in_use`]). The panel's
//! "use this browser" and "automatic" actions are [`use_installed`] and
//! [`clear_choice`]; both end with `provider::retry_setup`.

use super::{
    host::{Context, StateScope},
    provider,
    wire::RpcError,
};
use serde_json::{Value, json};
use std::{sync::Arc, thread};

pub use crate::browser_host::{Discovery, Installed};

/// The memento that holds the id of the browser the user picked.
pub const CHOICE_KEY: &str = "agentdesklink.installedBrowser";

pub const NOT_FOUND: &str =
    "指定されたブラウザーが見つかりません。 / The selected browser was not found.";

#[cfg(test)]
type Detector = Arc<dyn Fn(Option<&str>, Option<&str>) -> Result<Discovery, String> + Send + Sync>;

/// This module's part of `Host`: what the last detection found.
#[derive(Default)]
pub struct State {
    installed: Vec<Installed>,
    in_use: Option<Installed>,
    #[cfg(test)]
    detector: Option<Detector>,
}

/// The saved choice (`fallbackChoice`). An id is short; anything else is not
/// passed on.
pub fn choice(context: &Context) -> Option<String> {
    context.state.with(|host| {
        host.global_state
            .get(CHOICE_KEY)
            .and_then(Value::as_str)
            .filter(|choice| choice.len() <= 64)
            .map(str::to_owned)
    })
}

/// Finds the installed browsers (`discoverNativeBrowsers`). `choice` selects
/// one by id; `runtime_settings` is validated first, so a bad proxy setting
/// is reported before anything is probed.
pub fn discover(
    context: &Context,
    choice: Option<&str>,
    runtime_settings: Option<&str>,
) -> Result<Discovery, String> {
    #[cfg(test)]
    if let Some(detector) = context.state.with(|host| host.browser.detector.clone()) {
        return detector(choice, runtime_settings);
    }
    let _ = context;
    crate::browser_host::discover(choice, runtime_settings).map_err(str::to_owned)
}

/// Stores what a detection found, for the panel.
pub fn record_installed(context: &Context, installed: Vec<Installed>) {
    context
        .state
        .with(|host| host.browser.installed = installed);
}

/// Stores the browser a published definition names (`browserInUse`). `None`
/// means the server picks one itself, or nothing is published.
pub fn record_in_use(context: &Context, browser: Option<Installed>) {
    context.state.with(|host| host.browser.in_use = browser);
}

#[cfg(test)]
pub fn installed(context: &Context) -> Vec<Installed> {
    context.state.with(|host| host.browser.installed.clone())
}

#[cfg(test)]
pub fn in_use(context: &Context) -> Option<Installed> {
    context.state.with(|host| host.browser.in_use.clone())
}

/// The `browser` member of the panel state (`browserSetup`). The Rust runtime
/// drives an installed Chromium; nothing is downloaded or prepared here.
pub fn panel_view(context: &Context) -> Value {
    let (installed, using) = context
        .state
        .with(|host| (host.browser.installed.clone(), host.browser.in_use.clone()));
    let rows: Vec<Value> = installed
        .iter()
        .map(|browser| {
            let mut row = json!({
                "id": browser.id,
                "label": browser.label,
                "path": browser.executable_path,
                "usable": browser.usable,
            });
            if let Some(note) = browser.note {
                row["note"] = json!(note);
            }
            if let Some(version) = &browser.version {
                row["version"] = json!(version);
            }
            row
        })
        .collect();
    let using = using.map(|browser| {
        let mut row = json!({
            "id": browser.id,
            "label": browser.label,
            "path": browser.executable_path,
        });
        if let Some(version) = &browser.version {
            row["version"] = json!(version);
        }
        row
    });
    json!({
        "failed": false,
        "preparing": false,
        "hosts": [],
        "expected": {"playwright": ""},
        "installed": rows,
        "using": using,
    })
}

/// The panel's "use this browser" (`useInstalledBrowser`): saves the id when
/// it names a usable installed browser, then starts a new setup attempt. It
/// waits for the shim, so it must not run in a hook.
pub fn use_installed(context: &Arc<Context>, id: &str) -> Result<(), RpcError> {
    let found = discover(context, Some(id), None)
        .map_err(RpcError::failed)?
        .selected
        .ok_or_else(|| RpcError::failed(NOT_FOUND))?;
    context.update_state(StateScope::Global, CHOICE_KEY, json!(found.id))?;
    provider::retry_setup(context);
    Ok(())
}

/// The panel's "automatic" (`clearInstalledBrowser`).
pub fn clear_choice(context: &Arc<Context>) -> Result<(), RpcError> {
    context.update_state(StateScope::Global, CHOICE_KEY, Value::Null)?;
    provider::retry_setup(context);
    Ok(())
}

/// Starts detection in the background, so the panel can list the installed
/// browsers before any definition is requested. Must not block.
pub fn start(context: &Arc<Context>) {
    let worker = Arc::clone(context);
    let _ = thread::Builder::new()
        .name("adl-browser-detect".into())
        .spawn(move || {
            if let Ok(found) = discover(&worker, None, None) {
                // A detection for a definition may have finished first; both
                // list the same installation.
                record_installed(&worker, found.installed);
                super::panel::refresh(&worker);
            }
        });
}

/// Replaces the detection, so tests do not depend on this machine.
#[cfg(test)]
pub fn set_detector_for_test(
    context: &Context,
    detector: impl Fn(Option<&str>, Option<&str>) -> Result<Discovery, String> + Send + Sync + 'static,
) {
    context
        .state
        .with(|host| host.browser.detector = Some(Arc::new(detector)));
}

#[cfg(test)]
pub fn fixture_browser(id: &'static str, path: &str) -> Installed {
    Installed {
        id,
        label: match id {
            "msedge" => "Microsoft Edge".into(),
            "chrome" => "Google Chrome".into(),
            _ => "Chromium".into(),
        },
        executable_path: path.into(),
        usable: true,
        note: None,
        version: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_host::testing::{Call, FakeVsCode};
    use std::sync::Mutex;

    // Replaces contract.test.cjs: "native VSIX resolves saved and manual
    // browser choices through the Rust executable" (the saved choice, the
    // manual choice and clearing it; the published environment is in
    // `provider`).
    #[test]
    fn a_manual_choice_is_saved_only_for_a_usable_installed_browser() {
        let fake = FakeVsCode::new();
        fake.set_memento(
            StateScope::Global,
            CHOICE_KEY,
            json!("/forbidden/browser.exe"),
        );
        let context = fake.context();
        provider::start(&context);
        // A stale value is still passed on as the choice; it selects nothing.
        assert_eq!(choice(&context).as_deref(), Some("/forbidden/browser.exe"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let edge = fixture_browser("msedge", "/opt/edge/msedge");
        let installed = vec![edge.clone()];
        set_detector_for_test(&context, move |choice, runtime| {
            seen.lock()
                .unwrap()
                .push((choice.map(str::to_owned), runtime.map(str::to_owned)));
            Ok(Discovery {
                installed: installed.clone(),
                selected: installed
                    .iter()
                    .find(|browser| Some(browser.id) == choice)
                    .cloned(),
            })
        });
        let missing = use_installed(&context, "chrome").unwrap_err();
        assert!(
            missing.to_json()["message"]
                .as_str()
                .unwrap()
                .contains("was not found")
        );
        assert_eq!(choice(&context).as_deref(), Some("/forbidden/browser.exe"));

        use_installed(&context, "msedge").unwrap();
        assert_eq!(choice(&context).as_deref(), Some("msedge"));
        assert_eq!(
            fake.memento(StateScope::Global, CHOICE_KEY),
            Some(json!("msedge"))
        );
        // The manual lookup sends no runtime settings.
        assert_eq!(
            requests.lock().unwrap().last().unwrap(),
            &(Some("msedge".to_owned()), None)
        );
        assert!(
            fake.calls().contains(&Call::McpChanged),
            "a new setup attempt"
        );

        clear_choice(&context).unwrap();
        assert_eq!(choice(&context), None);
        assert_eq!(fake.memento(StateScope::Global, CHOICE_KEY), None);

        // An over-long value is never used as a choice.
        fake.set_memento(StateScope::Global, CHOICE_KEY, json!("x".repeat(65)));
        assert_eq!(choice(&fake.context()), None);
    }

    #[test]
    fn the_panel_view_lists_the_installed_browsers_and_the_one_in_use() {
        let fake = FakeVsCode::new();
        let context = fake.context();
        let mut snap = fixture_browser("chromium", "/snap/bin/chromium");
        snap.usable = false;
        snap.note = Some("note");
        let mut edge = fixture_browser("msedge", "/opt/edge/msedge");
        edge.version = Some("131.0.2903.86".into());
        record_installed(&context, vec![snap, edge.clone()]);
        record_in_use(&context, Some(edge));
        let view = panel_view(&context);
        assert_eq!(
            view["installed"][0],
            json!({"id": "chromium", "label": "Chromium", "path": "/snap/bin/chromium", "usable": false, "note": "note"})
        );
        assert_eq!(
            view["using"],
            json!({"id": "msedge", "label": "Microsoft Edge", "path": "/opt/edge/msedge", "version": "131.0.2903.86"})
        );
        assert_eq!(view["hosts"], json!([]));
        assert_eq!(view["failed"], false);
        record_in_use(&context, None);
        assert_eq!(panel_view(&context)["using"], Value::Null);
        assert_eq!(installed(&context).len(), 2);
        assert_eq!(in_use(&context), None);
    }

    // Replaces contract.test.cjs: the proxy validation that browser discovery
    // performs before probing ("native VSIX publishes explicit proxy settings
    // to the Rust server" passes its runtime settings through it).
    #[test]
    fn discovery_validates_the_runtime_settings_first() {
        let fake = FakeVsCode::new();
        let context = fake.context();
        let good = r#"{"sessionTtlMs":900000,"browserHeadless":true,"browserProxyServer":"https://proxy.example","browserProxyConnectByHostname":true}"#;
        assert!(discover(&context, None, Some(good)).is_ok());
        assert!(
            discover(&context, Some("no-such-browser"), None)
                .unwrap()
                .selected
                .is_none()
        );
        let bad = r#"{"browserProxyServer":"socks5://proxy.example"}"#;
        assert_eq!(
            discover(&context, None, Some(bad)).unwrap_err(),
            crate::browser_host::INVALID_PROXY
        );
        assert!(discover(&context, None, Some("{")).is_err());
    }
}
