#[path = "../src/audit.rs"]
mod audit;

use audit::{AuditLog, Event};
use serde_json::Value;
use std::{collections::BTreeSet, fs, sync::Arc, thread};

fn rows(path: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn startup_creates_missing_parents_and_preserves_existing_records() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("nested/logs/audit.jsonl");
    let log = AuditLog::open(&path).unwrap();
    assert!(path.is_file());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    let first = log
        .record(Event::Open {
            session_id: "s_test",
        })
        .unwrap();
    let second = AuditLog::open(&path)
        .unwrap()
        .record(Event::ActionCompleted {
            session_id: "s_test",
            action: "fill",
        })
        .unwrap();
    let capture = log
        .record(Event::Capture {
            session_id: "s_test",
        })
        .unwrap();
    // A session that a navigation moved to another origin: the record names no address.
    let moved = log
        .record(Event::OriginChanged {
            session_id: "s_test",
        })
        .unwrap();
    let mut results = rows(&path);
    let last = results.pop().unwrap();
    assert_eq!(last["event"], "origin_changed");
    assert_eq!(last["audit_id"], moved);
    assert_eq!(last["session_id"], "s_test");
    assert_eq!(last.as_object().unwrap().len(), 4);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["event"], "open");
    assert_eq!(results[0]["audit_id"], first);
    assert_eq!(results[1]["event"], "action_completed");
    assert_eq!(results[1]["audit_id"], second);
    assert_eq!(results[1]["session_id"], "s_test");
    assert_eq!(results[1]["action"], "fill");
    assert_eq!(results[2]["event"], "capture");
    assert_eq!(results[2]["audit_id"], capture);
    for row in results {
        let id = row["audit_id"].as_str().unwrap();
        uuid::Uuid::parse_str(id.strip_prefix("a_").unwrap()).unwrap();
        let timestamp = row["time"].as_str().unwrap();
        assert!(timestamp.ends_with('Z'));
        chrono::DateTime::parse_from_rfc3339(timestamp).unwrap();
        let keys: BTreeSet<_> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            keys.is_subset(
                &["audit_id", "time", "event", "session_id", "action"]
                    .into_iter()
                    .collect()
            )
        );
    }
}

#[test]
fn a_directory_and_an_unwritable_parent_shape_fail_at_startup() {
    let work = tempfile::tempdir().unwrap();
    assert!(AuditLog::open(work.path()).is_err());
    let parent = work.path().join("ordinary-file");
    fs::write(&parent, b"original").unwrap();
    assert!(AuditLog::open(&parent.join("audit.jsonl")).is_err());
    assert_eq!(fs::read(parent).unwrap(), b"original");
}

#[test]
fn application_lifecycle_record_has_no_session_or_application_identifier() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("audit.jsonl");
    let log = AuditLog::open(&path).unwrap();
    log.record(Event::ApplicationLifecycle { action: "quit" })
        .unwrap();
    let result = rows(&path);
    assert_eq!(result[0]["event"], "application_lifecycle");
    assert_eq!(result[0]["action"], "quit");
    assert!(result[0].get("session_id").is_none());
    assert!(result[0].get("application_id").is_none());
}

#[cfg(unix)]
#[test]
fn keeps_the_log_private_on_each_open() {
    use std::os::unix::fs::PermissionsExt;
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("audit.jsonl");
    fs::write(&path, b"").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let log = AuditLog::open(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    log.record(Event::Open {
        session_id: "s_test",
    })
    .unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn concurrent_records_are_complete_and_have_unique_receipts() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("audit.jsonl");
    let log = Arc::new(AuditLog::open(&path).unwrap());
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let log = Arc::clone(&log);
            thread::spawn(move || {
                for _ in 0..12 {
                    log.record(Event::ActionStarted {
                        session_id: "s_test",
                        action: "click",
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let results = rows(&path);
    assert_eq!(results.len(), 96);
    let receipts: BTreeSet<_> = results
        .iter()
        .map(|row| row["audit_id"].as_str().unwrap())
        .collect();
    assert_eq!(receipts.len(), 96);
    assert!(results.iter().all(|row| row["event"] == "action_started"));
}
