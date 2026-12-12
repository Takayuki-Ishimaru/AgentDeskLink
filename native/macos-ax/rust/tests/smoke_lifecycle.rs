//! Manual macOS smoke (was tools/lifecycle.mjs): 300 close/reopen cycles of the synthetic
//! ADLFixture windows against the real helper; every retired target and session is refused.
//!
//! Run on a Mac after `native/macos-ax/build.sh`, with Accessibility granted and no other GUI test
//! using the desktop:  cargo test --test smoke_lifecycle -- --ignored --nocapture
#![cfg(target_os = "macos")]

#[path = "support/peer.rs"]
mod peer;

use peer::*;
use serde_json::{json, Value};
use std::{collections::HashSet, fs, time::Duration};

const CYCLES: usize = 300;

struct Run {
    helper: Peer,
    request: u64,
}

impl Run {
    /// One helper call; `discover` and `snapshot` retry while AppKit has not finished materializing windows.
    fn call(&mut self, op: &str, extra: Value) -> Value {
        for tries in 0.. {
            self.request += 1;
            let reply = self.helper.send(&merged(
                &json!({"op": op, "request_id": self.request.to_string()}),
                extra.clone(),
            ));
            if reply["ok"] == true {
                return reply["result"].clone();
            }
            if (op == "discover" || op == "snapshot") && reply["error"]["code"] == "E_TARGET_NOT_FOUND" && tries < 20 {
                pause(25);
                continue;
            }
            assert_eq!(reply["ok"], true, "{reply}");
        }
        unreachable!()
    }
}

#[test]
#[ignore = "manual macOS smoke: needs build/ADLFixture.app, build/adl-macos-ax-helper and a quiet desktop"]
fn lifecycle_cycles_retire_targets_and_sessions() {
    let mut fixture = Peer::spawn::<&str>(&fixture_executable(), &[], Duration::from_secs(5), Stderr::Discard);
    fixture.next();
    let app = fixture_executable().to_string_lossy().into_owned();
    let helper = Peer::spawn(
        &helper_executable(),
        &["--app-id", "local.agentdesklink.fixture", "--app-path", app.as_str()],
        Duration::from_secs(5),
        Stderr::Discard,
    );
    let mut run = Run { helper, request: 0 };
    let mut retired: HashSet<String> = HashSet::new();
    let mut completed = 0usize;
    for i in 0..CYCLES {
        let discovered = run.call("discover", json!({}));
        let targets = discovered["targets"].as_array().expect("targets");
        assert_eq!(targets.len(), 3);
        for target in targets {
            assert!(!retired.contains(target["target_id"].as_str().unwrap()));
        }
        let target = targets.iter().find(|t| t["window"]["bounds"]["x"] == 50).expect("window at x = 50");
        let target_id = target["target_id"].clone();
        let session = run.call("open", json!({"target_id": target_id, "mode": "background_semantic"}));
        let owner = json!({"target_id": target_id, "session_id": session["session_id"]});
        run.call("snapshot", owner.clone());
        fixture.send(&json!({"op": "close", "index": 0}));
        fixture.send(&json!({"op": "reopen", "index": 0, "screen": 0}));
        run.request += 1;
        let old = run.helper.send(&merged(
            &json!({"op": "snapshot", "request_id": run.request.to_string()}),
            owner.clone(),
        ));
        assert_eq!(old["ok"], false, "a retired session must be refused: {old}");
        run.call("close", owner);
        retired.insert(target_id.as_str().unwrap().to_owned());
        completed += 1;
        if i % 50 == 49 {
            println!("{}", json!({"cycles": completed}));
        }
    }
    let record = json!({
        "ok": true, "cycles": completed, "retired_ids_rejected": retired.len(), "requests": run.request,
    });
    let directory = macos_ax_root().join("../../artifacts");
    fs::create_dir_all(&directory).expect("artifacts directory");
    fs::write(directory.join("macos-lifecycle.json"), serde_json::to_string_pretty(&record).unwrap())
        .expect("write lifecycle record");
    fixture.kill();
    run.helper.kill();
}
