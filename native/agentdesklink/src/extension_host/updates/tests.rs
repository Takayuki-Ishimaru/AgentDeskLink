//! Unit tests of the update module on `FakeVsCode` with a scripted transport.
//! Each test names the `contract.test.cjs` test it replaces.

use super::*;
use crate::{
    extension_host::{
        host::{ConfigTarget, Init},
        testing::{Answer, Call, FakeVsCode},
    },
    update_host::support::{self, Script, VERSION},
};
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    time::Instant,
};

const CURRENT: &str = "0.1.12";

struct Fixture {
    fake: Arc<FakeVsCode>,
    context: Arc<Context>,
    script: Arc<Script>,
}

fn fixture_with(releases: Vec<u8>, asset: Vec<u8>, adjust: impl FnOnce(&mut Init)) -> Fixture {
    let fake = FakeVsCode::new();
    fake.declare("checkForUpdates", json!(true))
        .declare("autoUpdate", json!(true));
    let context = fake.context_with(adjust);
    let script = Script::serving(releases, asset);
    let transport: Arc<dyn Transport> = script.clone();
    context
        .state
        .with(|host| host.updates.transport = Some(transport));
    Fixture {
        fake,
        context,
        script,
    }
}

/// A valid package of `VERSION` and matching release metadata.
fn fixture() -> Fixture {
    let (platform, arch) = update_host::host();
    let archive = support::vsix(VERSION, platform, arch);
    let releases = support::releases(VERSION, &support::digest(&archive), None);
    fixture_with(releases, archive, |_| {})
}

fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn off(fixture: &Fixture, key: &str) {
    fixture
        .fake
        .user_sets(key, json!(false), ConfigTarget::Global);
}

fn installs(fixture: &Fixture) -> Vec<String> {
    fixture
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::HostRun(HostAction::InstallVsix { path }) => Some(path),
            _ => None,
        })
        .collect()
}

fn manual(fixture: &Fixture) {
    check(&fixture.context, true, &Cancel::new()).unwrap();
}

fn toasts(fixture: &Fixture) -> Vec<String> {
    fixture
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::UiMessage(message) => Some(message.text),
            _ => None,
        })
        .collect()
}

/// Runs a check on the updates lane, as the router does.
fn on_lane(fixture: &Fixture, manual: bool) -> Receiver<()> {
    let (done, finished) = channel();
    let context = Arc::clone(&fixture.context);
    fixture.context.lanes.spawn(Lane::Updates, move || {
        let _ = check(&context, manual, &Cancel::new());
        let _ = done.send(());
    });
    finished
}

fn settles(finished: &Receiver<()>, what: &str) {
    match finished.recv_timeout(Duration::from_secs(2)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("{what} did not settle within 2 seconds"),
        Err(RecvTimeoutError::Disconnected) => panic!("{what} was lost"),
    }
}

// Replaces contract.test.cjs 'disabled checks make no request while defaults and legacy URL
// settings use the fixed endpoint' (first half: disabled).
#[test]
fn disabled_checks_make_no_request_neither_manual_nor_timed() {
    let fixture = fixture();
    off(&fixture, "checkForUpdates");
    manual(&fixture);
    queue_automatic(&fixture.context);
    fixture.context.lanes.flush(Lane::Updates);
    assert!(fixture.script.requests().is_empty());
    assert_eq!(status(&fixture.context), "更新確認は無効です。");
    assert!(installs(&fixture).is_empty());
}

// Replaces 'disabled checks make no request ...' (second half: enabled uses the one fixed
// endpoint) and 'the updater ignores a release that only offers a non-native package'.
#[test]
fn enabled_check_uses_only_the_fixed_endpoint_and_ignores_releases_without_a_native_asset() {
    let fixture = fixture_with(b"[]".to_vec(), Vec::new(), |_| {});
    manual(&fixture);
    assert_eq!(fixture.script.requests(), vec![update_host::RELEASES_URL]);
    assert_eq!(
        status(&fixture.context),
        "この OS・CPU に対応する更新はありません。"
    );
    assert!(installs(&fixture).is_empty());
}

// Replaces 'auto update installs the fixed GitHub asset once and ignores legacy URLs on the
// download too': one metadata request, one download of the canonical asset, one install.
#[test]
fn auto_update_installs_the_canonical_asset_once() {
    let fixture = fixture();
    manual(&fixture);
    manual(&fixture);
    assert_eq!(fixture.script.count("releases"), 1);
    assert_eq!(fixture.script.count("asset"), 1);
    let (platform, arch) = update_host::host();
    assert_eq!(
        fixture.script.requests()[1],
        support::asset_url(VERSION, platform, arch, &format!("v{VERSION}"))
    );
    let installed = installs(&fixture);
    assert_eq!(installed.len(), 1, "never installs twice");
    assert!(installed[0].ends_with("agentdesklink.vsix"));
    assert!(status(&fixture.context).contains("更新済み"));
}

// Replaces 'notification-only mode never downloads and a digest mismatch never installs'
// (notification half).
#[test]
fn notification_only_mode_announces_and_never_downloads() {
    let fixture = fixture();
    off(&fixture, "autoUpdate");
    manual(&fixture);
    assert_eq!(fixture.script.count("asset"), 0);
    assert!(installs(&fixture).is_empty());
    assert!(status(&fixture.context).contains("利用可能"));
    until("the announcement", || {
        toasts(&fixture).iter().any(|text| text.contains(VERSION))
    });
}

// Covers the lastNotified rule of updates.ts: an automatic check announces a version once, a
// manual check every time (no JS test existed for it).
#[test]
fn an_automatic_check_announces_a_version_once_and_a_manual_one_every_time() {
    let fixture = fixture();
    off(&fixture, "autoUpdate");
    for _ in 0..2 {
        check(&fixture.context, false, &Cancel::new()).unwrap();
    }
    until("one announcement", || toasts(&fixture).len() == 1);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(toasts(&fixture).len(), 1);
    manual(&fixture);
    until("a second announcement", || toasts(&fixture).len() == 2);
}

// Replaces 'notification-only mode never downloads and a digest mismatch never installs'
// (digest half) and the invalid-ZIP, bad-checksum and mismatched-version cases of
// 'native edition refuses ...'.
#[test]
fn a_digest_mismatch_or_a_bad_package_never_installs() {
    let (platform, arch) = update_host::host();
    let good = support::vsix(VERSION, platform, arch);
    let other = support::vsix("8.8.8", platform, arch);
    for (label, releases, asset) in [
        (
            "bad checksum",
            support::releases(VERSION, &"b".repeat(64), None),
            good,
        ),
        (
            "invalid zip",
            support::releases(VERSION, &support::digest(b"not a ZIP"), None),
            b"not a ZIP".to_vec(),
        ),
        (
            "mismatched version",
            support::releases(VERSION, &support::digest(&other), None),
            other,
        ),
    ] {
        let fixture = fixture_with(releases, asset, |_| {});
        manual(&fixture);
        assert_eq!(
            fixture.script.count("asset"),
            1,
            "{label}: downloaded before hashing"
        );
        assert!(installs(&fixture).is_empty(), "{label}");
        assert_eq!(status(&fixture.context), FAILED, "{label}");
    }
}

// Replaces 'equal, older, incompatible and malformed releases never download or install'.
#[test]
fn equal_older_and_malformed_releases_never_download_or_install() {
    for version in [CURRENT, "0.0.0"] {
        let fixture = fixture_with(
            support::releases(version, &"a".repeat(64), None),
            Vec::new(),
            |_| {},
        );
        manual(&fixture);
        assert_eq!(
            fixture.script.requests(),
            vec![update_host::RELEASES_URL],
            "{version}"
        );
        assert!(installs(&fixture).is_empty());
        assert!(
            status(&fixture.context).contains("最新のバージョンです"),
            "{version}"
        );
    }
    for body in [
        br#"{"message":"rate limited"}"#.to_vec(),
        b"not json".to_vec(),
    ] {
        let fixture = fixture_with(body, Vec::new(), |_| {});
        manual(&fixture);
        assert!(installs(&fixture).is_empty());
        assert_eq!(status(&fixture.context), FAILED);
    }
}

// A network failure is reported on the status line and, for a manual check, as a warning
// (updates.ts catch branch; no separate JS test).
#[test]
fn a_network_failure_is_reported_and_a_manual_check_warns() {
    let fixture = fixture();
    fixture.script.fail("releases");
    manual(&fixture);
    assert_eq!(status(&fixture.context), FAILED);
    until("the warning", || {
        toasts(&fixture).contains(&FAILED.to_owned())
    });
    assert!(installs(&fixture).is_empty());
}

fn rollout_machine(version: &str, accept: impl Fn(u64) -> bool) -> String {
    (0..)
        .map(|index| format!("machine-{index}"))
        .find(|id| {
            let bucket = core::call(
                Operation::UpdateBucket,
                &json!({"id": id, "version": version}),
            )
            .unwrap()
            .as_u64()
            .unwrap();
            accept(bucket)
        })
        .unwrap()
}

/// Whether the release is offered (notification-only mode keeps it simple).
fn offered(body: Option<&str>, manual: bool, machine: &str) -> bool {
    let machine = machine.to_owned();
    let fixture = fixture_with(
        support::releases(VERSION, &"a".repeat(64), body),
        Vec::new(),
        move |init| init.machine_id = machine,
    );
    off(&fixture, "autoUpdate");
    check(&fixture.context, manual, &Cancel::new()).unwrap();
    assert_eq!(fixture.script.requests(), vec![update_host::RELEASES_URL]);
    status(&fixture.context).contains("利用可能")
}

fn marker(percent: &str) -> String {
    format!("Notes\n<!-- adl-rollout: {percent} -->\n")
}

// Replaces 'automatic update checks follow the staged rollout share for the VS Code machine id'.
#[test]
fn automatic_checks_follow_the_staged_rollout_share() {
    let below = rollout_machine(VERSION, |bucket| bucket < 50);
    let above = rollout_machine(VERSION, |bucket| bucket >= 50);
    for body in [None, Some(marker("100"))] {
        assert!(offered(body.as_deref(), false, "machine-0"), "{body:?}");
    }
    for body in [marker("0"), marker("abc")] {
        assert!(!offered(Some(&body), false, "machine-0"), "{body}");
    }
    assert!(
        offered(Some(&marker("50")), false, &below),
        "below the share"
    );
    assert!(
        !offered(Some(&marker("50")), false, &above),
        "above the share"
    );
}

// Replaces 'manual update checks ignore the staged rollout marker'.
#[test]
fn manual_checks_ignore_the_staged_rollout_marker() {
    let above = rollout_machine(VERSION, |bucket| bucket >= 50);
    for body in [marker("0"), marker("abc")] {
        assert!(offered(Some(&body), true, "machine-0"), "{body}");
    }
    assert!(offered(Some(&marker("50")), true, &above));
}

// Replaces 'cancelling or disposing during metadata or the VSIX download never installs
// (metadata|vsix: disableChecks|disableAutoUpdate|dispose)' and 'native edition cancels a
// download when the update setting changes'; "request" is the new `$/cancel` of the command.
#[test]
fn cancelling_or_disposing_at_any_stage_never_installs() {
    for phase in ["releases", "asset"] {
        for action in ["checkForUpdates", "autoUpdate", "dispose", "request"] {
            let fixture = fixture();
            fixture.script.hang(phase);
            let cancel = Cancel::new();
            let (done, finished) = channel();
            {
                let context = Arc::clone(&fixture.context);
                let cancel = cancel.clone();
                fixture.context.lanes.spawn(Lane::Updates, move || {
                    let _ = check(&context, true, &cancel);
                    let _ = done.send(());
                });
            }
            until("the request", || fixture.script.count(phase) == 1);
            match action {
                "dispose" => {
                    fixture.context.stopping.cancel();
                    shutdown(&fixture.context);
                }
                "request" => {
                    cancel.cancel();
                }
                key => off(&fixture, key),
            }
            settles(&finished, &format!("{phase}: {action}"));
            assert!(installs(&fixture).is_empty(), "{phase}: {action}");
            assert!(
                !status(&fixture.context).contains("更新しました"),
                "{phase}: {action}"
            );
        }
    }
}

// Cancellation that arrives when the download is already complete (a setting changes in the
// last moment) must still prevent the install (no separate JS test).
#[test]
fn a_setting_changed_after_the_download_prevents_the_install() {
    let fixture = fixture();
    let fake = Arc::clone(&fixture.fake);
    fixture.script.after(move |kind| {
        if kind == "asset" {
            fake.user_sets("autoUpdate", json!(false), ConfigTarget::Global);
        }
    });
    manual(&fixture);
    assert_eq!(fixture.script.count("asset"), 1);
    assert!(installs(&fixture).is_empty());
}

// Replaces 'native edition releases the staged VSIX while the reload prompt is unanswered'.
#[test]
fn the_staged_file_is_released_while_the_reload_prompt_is_open() {
    let fixture = fixture();
    fixture.fake.answer_message(Answer::Wait);
    manual(&fixture);
    let path = std::path::PathBuf::from(installs(&fixture).remove(0));
    assert!(!path.exists(), "the staged file is gone");
    assert!(!path.parent().unwrap().exists(), "and so is its directory");
    until("the prompt", || {
        fixture.fake.calls().iter().any(|call| {
            matches!(call,
                Call::UiMessage(message) if message.items.len() == 1 && message.items[0].title == "再読み込み")
        })
    });
    // The prompt is still open: a second check returns and installs nothing more.
    manual(&fixture);
    assert_eq!(installs(&fixture).len(), 1);
    assert_eq!(fixture.script.count("releases"), 1);
    fixture.context.stopping.cancel();
}

// Covers the reload prompt of updates.ts (button 再読み込み runs reloadWindow, closing does not).
#[test]
fn choosing_reload_reloads_the_window_and_dismissing_does_not() {
    let fixture = fixture();
    fixture.fake.answer_message(Answer::Pick("reload".into()));
    manual(&fixture);
    until("the reload", || {
        fixture
            .fake
            .calls()
            .contains(&Call::HostRun(HostAction::ReloadWindow))
    });
    let fixture = self::fixture();
    fixture.fake.answer_message(Answer::Dismiss);
    manual(&fixture);
    until("the prompt", || {
        fixture
            .fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::UiMessage(_)))
    });
    thread::sleep(Duration::from_millis(50));
    assert!(
        !fixture
            .fake
            .calls()
            .contains(&Call::HostRun(HostAction::ReloadWindow))
    );
}

// An install that VS Code refuses is a failed check and the staged file is still released
// (updates.ts `finally { await staged.release() }`; no separate JS test).
#[test]
fn a_refused_install_is_a_failed_check_and_leaves_no_file() {
    let fixture = fixture();
    fixture
        .fake
        .fail_next("host.run", RpcError::failed("install refused"));
    manual(&fixture);
    let path = std::path::PathBuf::from(installs(&fixture).remove(0));
    assert!(!path.exists());
    assert_eq!(status(&fixture.context), FAILED);
}

// Replaces 'manual update retry waits for a cancelled check and then uses the new settings'
// and the three modes of 'cancelled update retry handles ... state without overlapping checks'.
// Difference: retries are not merged, each runs after the one before it.
#[test]
fn retries_never_overlap_and_use_the_new_settings() {
    for mode in ["concurrent", "disabled", "disposed"] {
        let fixture = fixture();
        fixture.script.hang("releases");
        let first = on_lane(&fixture, true);
        until("the first request", || fixture.script.count("releases") == 1);
        off(&fixture, "autoUpdate");
        let retries: Vec<_> = (0..3).map(|_| on_lane(&fixture, true)).collect();
        fixture.script.unhang("releases");
        match mode {
            "disabled" => off(&fixture, "checkForUpdates"),
            "disposed" => {
                fixture.context.stopping.cancel();
                shutdown(&fixture.context);
            }
            _ => {}
        }
        settles(&first, mode);
        for retry in &retries {
            settles(retry, mode);
        }
        assert_eq!(fixture.script.peak(), 1, "{mode}: checks never overlap");
        assert!(installs(&fixture).is_empty(), "{mode}");
        if mode == "concurrent" {
            // Each retry ran after the cancelled run and saw the new settings: it announced
            // the release and downloaded nothing.
            assert_eq!(fixture.script.count("releases"), 4);
            assert_eq!(fixture.script.count("asset"), 0);
            assert!(status(&fixture.context).contains("利用可能"));
        } else {
            assert!(fixture.script.count("releases") <= 4, "{mode}");
        }
    }
}

// The timer queues at most one automatic check behind a running one (the old `check` returned
// the running promise instead of starting a second one).
#[test]
fn automatic_checks_queue_once_and_never_overlap_a_running_check() {
    let fixture = fixture();
    fixture.script.hang("releases");
    let running = on_lane(&fixture, true);
    until("the running check", || fixture.script.count("releases") == 1);
    for _ in 0..5 {
        queue_automatic(&fixture.context);
    }
    fixture.script.unhang("releases");
    settles(&running, "running check");
    fixture.context.lanes.flush(Lane::Updates);
    assert_eq!(fixture.script.peak(), 1);
    // The manual check installed; the one queued automatic check returned at once.
    assert_eq!(fixture.script.count("releases"), 1);
    assert!(!fixture.context.state.with(|host| host.updates.auto_queued));
    assert_eq!(installs(&fixture).len(), 1);
}

// Covers `UpdateChecker.status()`.
#[test]
fn the_status_line_follows_the_state() {
    let fixture = fixture();
    assert_eq!(
        status(&fixture.context),
        "GitHub を起動後と6時間ごとに確認します。"
    );
    manual(&fixture);
    assert!(status(&fixture.context).contains(&format!("v{VERSION} に更新済みです")));
    let fixture = self::fixture();
    off(&fixture, "checkForUpdates");
    assert_eq!(status(&fixture.context), "更新確認は無効です。");
}
