use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::{Value, json};

use crate::cdp::Cdp;
use crate::{DriverError as Error, Result, string};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BrowserLaunchMode {
    #[default]
    Headless,
    Visible,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BrowserLaunch {
    pub mode: BrowserLaunchMode,
    pub trusted_click: bool,
    pub trusted_drag: bool,
    pub compatibility_input: bool,
    /// Hover and key input on any admitted origin of an ordinary session (see `guarded_input`).
    /// Needs a headless browser and page script; it keeps the session's navigation reach, and
    /// clicks stay DOM actions.
    pub guarded_input: bool,
    pub proxy: Option<crate::BrowserProxy>,
    /// Admit RFC 1918, carrier-grade NAT and IPv6 unique-local destinations of
    /// the granted origins. Loopback stays governed by `allow_loopback`.
    pub private_network: bool,
    /// Admit static subresources (styles, images, media, fonts, scripts and
    /// manifests) from any origin whose address class is admitted. Documents
    /// and writes stay bound to the granted document origins.
    pub any_resource_origin: bool,
    /// Origins a top-level navigation may move the session to (see `cross_origin`): by a server
    /// redirect, and with `direct_navigation` by a navigation the caller asks for. Ignored for a
    /// launch with trusted input, drag, compatibility input or a manual handoff.
    pub navigation_origins: Vec<String>,
    /// Like `navigation_origins`, for every HTTP(S) origin whose address class is admitted.
    pub any_navigation_origin: bool,
    /// Whether `navigate` and a followed link may open an origin of the navigation reach
    /// themselves. Without it they stay on the origins the session has been bound to.
    pub direct_navigation: bool,
}

pub(crate) fn arguments(mode: BrowserLaunchMode, proxy: &str, profile: &Path) -> Vec<OsString> {
    let mode_flag = match mode {
        BrowserLaunchMode::Headless => "--headless=new",
        BrowserLaunchMode::Visible => "--no-startup-window",
    };
    let mut arguments: Vec<OsString> = [
        mode_flag,
        "--remote-debugging-pipe",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-sync",
        "--disable-gpu",
        "--disable-breakpad",
        "--disable-extensions",
        "--disable-quic",
        "--disable-background-mode",
        "--proxy-bypass-list=<-loopback>",
        "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    arguments.push(format!("--proxy-server={proxy}").into());
    let mut directory = OsString::from("--user-data-dir=");
    directory.push(profile);
    arguments.push(directory);
    if mode == BrowserLaunchMode::Headless {
        arguments.push("about:blank".into());
    }
    arguments
}

pub(crate) fn private_target(
    cdp: &mut Cdp,
    context: &str,
    mode: BrowserLaunchMode,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<String> {
    let visible = mode == BrowserLaunchMode::Visible;
    if visible {
        let startup = cdp.command("Target.getTargets", json!({}), None, until, cancel)?;
        require_only_page(&startup, None)?;
    }
    let target = cdp.command(
        "Target.createTarget",
        target_arguments(context, mode),
        None,
        until,
        cancel,
    )?;
    let target = string(&target, "targetId")?;
    if visible {
        let window = cdp.command(
            "Browser.getWindowForTarget",
            json!({"targetId":target}),
            None,
            until,
            cancel,
        )?;
        require_window(&window)?;
        let current = cdp.command("Target.getTargets", json!({}), None, until, cancel)?;
        require_only_page(&current, Some((target, context)))?;
    }
    Ok(target.to_owned())
}

fn target_arguments(context: &str, mode: BrowserLaunchMode) -> Value {
    let mut arguments = json!({"url":"about:blank","browserContextId":context});
    if mode == BrowserLaunchMode::Visible {
        arguments["newWindow"] = json!(true);
    }
    arguments
}

fn require_only_page(response: &Value, expected: Option<(&str, &str)>) -> Result<()> {
    let targets = response["targetInfos"].as_array().ok_or(Error::Browser)?;
    let mut pages = targets.iter().filter(|target| target["type"] == "page");
    match (expected, pages.next()) {
        (None, None) => Ok(()),
        (Some((id, context)), Some(page))
            if page["targetId"] == id
                && page["browserContextId"] == context
                && page["url"] == "about:blank"
                && pages.next().is_none() =>
        {
            Ok(())
        }
        _ => Err(Error::Browser),
    }
}

fn require_window(window: &Value) -> Result<()> {
    let bounds = &window["bounds"];
    if window["windowId"].as_i64().is_none_or(|id| id <= 0)
        || !matches!(bounds["windowState"].as_str(), Some("normal" | "maximized"))
        || ["width", "height"]
            .iter()
            .any(|name| bounds[name].as_i64().is_none_or(|value| value <= 0))
    {
        return Err(Error::Browser);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
