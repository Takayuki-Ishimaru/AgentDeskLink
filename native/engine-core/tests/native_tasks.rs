
use adl_engine_core::{
    native_tasks::{
        MAX_RETAINED, MAX_WORKERS, NativeTasks, StepOutcome, StepState, SubmitError, TaskSnapshot,
    },
    task::{Cancel, Plan, Status, Step},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Barrier, atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

fn plan(steps: usize) -> Plan {
    Plan {
        revisions: vec![1],
        steps: (0..steps)
            .map(|_| Step {
                session: 0,
                expected_revision: None,
            })
            .collect(),
    }
}

fn snapshot(tasks: &NativeTasks, id: &str, status: Status) -> TaskSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found = tasks.inspect(id, false).expect("registered task");
        if found.status == status {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "{id} remained {:?}",
            found.status
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn ok(revision: u64) -> StepOutcome {
    StepOutcome::Ok {
        revision,
        data: json!({"revision": revision}),
    }
}

#[test]
fn revisions_propagate_per_session_and_explicit_override_is_preserved() {
    let tasks = NativeTasks::new();
    let plan = Plan {
        revisions: vec![1, 10],
        steps: vec![
            Step {
                session: 0,
                expected_revision: None,
            },
            Step {
                session: 1,
                expected_revision: None,
            },
            Step {
                session: 0,
                expected_revision: None,
            },
            Step {
                session: 1,
                expected_revision: Some(15),
            },
        ],
    };
    let queued = tasks
        .submit("sequence".into(), plan, |i, revision, _| {
            if revision == [1, 10, 2, 15][i] {
                ok(revision + 1)
            } else {
                StepOutcome::Failure {
                    data: json!(revision),
                }
            }
        })
        .unwrap();
    assert_eq!(queued.status, Status::Queued);
    let done = snapshot(&tasks, "sequence", Status::Completed);
    assert_eq!(
        done.steps
            .iter()
            .map(|step| step.session)
            .collect::<Vec<_>>(),
        [0, 1, 0, 1]
    );
    assert_eq!(done.steps[3].data, json!({"revision":16}));
}

#[test]
fn cancellation_preserves_already_executed_results_and_stops_following_steps() {
    let tasks = NativeTasks::new();
    let (started, running) = mpsc::sync_channel(0);
    let (finish, completing) = mpsc::channel();
    tasks
        .submit("cancel".into(), plan(3), move |index, revision, cancel| {
            assert_eq!(index, 0);
            started.send(()).unwrap();
            completing.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(cancel.load(Ordering::Acquire));
            ok(revision + 1)
        })
        .unwrap();
    running.recv_timeout(Duration::from_secs(5)).unwrap();
    let requested = tasks.inspect("cancel", true).unwrap();
    assert_eq!(requested.cancel, Some(Cancel::Controller));
    assert_eq!(requested.status, Status::Running);
    finish.send(()).unwrap();
    let settled = snapshot(&tasks, "cancel", Status::Cancelled);
    assert_eq!(
        settled
            .steps
            .iter()
            .map(|step| step.state)
            .collect::<Vec<_>>(),
        [
            StepState::Ok,
            StepState::NotExecuted,
            StepState::NotExecuted
        ]
    );
}

#[test]
fn confirmation_racing_with_publication_resolves_only_the_matched_step() {
    let tasks = Arc::new(NativeTasks::new());
    let (announce, watching) = mpsc::sync_channel(0);
    let (settle, publishing) = mpsc::channel();
    let worker = Arc::clone(&tasks);
    tasks
        .submit("early".into(), plan(2), move |index, _, _| {
            assert_eq!(index, 0);
            let watch = worker.watch_confirmation("ticket");
            announce.send(()).unwrap();
            publishing.recv_timeout(Duration::from_secs(5)).unwrap();
            StepOutcome::Blocked {
                confirmation_id: "ticket".into(),
                data: Value::Null,
                watch,
            }
        })
        .unwrap();
    watching.recv_timeout(Duration::from_secs(5)).unwrap();
    tasks.resolve_confirmation("unrelated", Err(json!("wrong")));
    tasks.resolve_confirmation("ticket", Ok(json!("sent")));
    tasks.resolve_confirmation("ticket", Err(json!("replay")));
    settle.send(()).unwrap();
    let resumed = snapshot(&tasks, "early", Status::ReadyToResume);
    assert_eq!(resumed.pending_request_id, None);
    assert_eq!(resumed.next_step_index, Some(1));
    assert_eq!(resumed.steps[0].data, json!("sent"));
    assert_eq!(resumed.steps[1].state, StepState::NotExecuted);
}

#[test]
fn multiple_waiters_share_the_result_and_a_cancelled_waiter_stays_cancelled() {
    let tasks = Arc::new(NativeTasks::new());
    for id in ["stopped", "waiting", "other"] {
        let worker = Arc::clone(&tasks);
        tasks
            .submit(id.into(), plan(2), move |_, _, _| StepOutcome::Blocked {
                confirmation_id: "same".into(),
                data: Value::Null,
                watch: worker.watch_confirmation("same"),
            })
            .unwrap();
        let blocked = snapshot(&tasks, id, Status::BlockedOnApproval);
        assert_eq!(blocked.next_step_index, Some(0));
        assert_eq!(blocked.pending_request_id.as_deref(), Some("same"));
    }
    assert_eq!(
        tasks.inspect("stopped", true).unwrap().cancel,
        Some(Cancel::Approval)
    );
    tasks.resolve_confirmation("same", Err(json!("denied")));
    for id in ["waiting", "other"] {
        let failed = snapshot(&tasks, id, Status::Failed);
        assert_eq!(failed.steps[0].data, json!("denied"));
        assert_eq!(failed.steps[1].state, StepState::NotExecuted);
    }
    assert_eq!(
        tasks.inspect("stopped", false).unwrap().status,
        Status::Cancelled
    );
}

#[test]
fn cancellation_while_running_withdraws_the_ticket_before_reporting_cancelled() {
    let tasks = NativeTasks::new();
    let gate = tasks.watch_confirmation("cancel-ticket");
    assert!(gate.defer_until_attached());
    let watch = gate.clone();
    let (start, running) = mpsc::sync_channel(0);
    let (settle, release) = mpsc::channel();
    tasks
        .submit("cancel-before-block".into(), plan(2), move |_, _, _| {
            start.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
            StepOutcome::Blocked {
                confirmation_id: "cancel-ticket".into(),
                data: Value::Null,
                watch: watch.clone(),
            }
        })
        .unwrap();
    running.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(gate.is_waiting_for_attachment());
    assert_eq!(
        tasks.inspect("cancel-before-block", true).unwrap().cancel,
        Some(Cancel::Controller)
    );
    // The broker may approve now, while the task's cancellation is already
    // acknowledged and its blocked step has not attached to the watch.
    assert!(!gate.claim());
    settle.send(()).unwrap();
    snapshot(&tasks, "cancel-before-block", Status::Cancelled);
    assert!(gate.is_withdrawn());
    assert!(!gate.claim());
    assert!(tasks.watch_confirmation("different-ticket").claim());
}

#[test]
fn cancellation_during_a_claimed_write_keeps_its_real_result() {
    let tasks = NativeTasks::new();
    let gate = tasks.watch_confirmation("claimed-ticket");
    assert!(gate.defer_until_attached());
    let watch = gate.clone();
    tasks
        .submit("claimed".into(), plan(2), move |_, _, _| {
            StepOutcome::Blocked {
                confirmation_id: "claimed-ticket".into(),
                data: Value::Null,
                watch: watch.clone(),
            }
        })
        .unwrap();
    snapshot(&tasks, "claimed", Status::BlockedOnApproval);
    assert!(!gate.is_waiting_for_attachment());
    assert!(gate.claim());
    assert!(!gate.claim());
    let racing_cancel = tasks.inspect("claimed", true).unwrap();
    assert_eq!(racing_cancel.cancel, None);
    assert_eq!(racing_cancel.status, Status::BlockedOnApproval);
    tasks.resolve_confirmation("claimed-ticket", Ok(json!("sent")));
    let stopped = tasks.inspect("claimed", true).unwrap();
    assert_eq!(stopped.status, Status::Cancelled);
    assert_eq!(stopped.steps[0].state, StepState::Ok);
    assert_eq!(stopped.steps[1].state, StepState::NotExecuted);
}

#[test]
fn validates_plans_caps_live_workers_and_permanently_stops_new_work() {
    let tasks = NativeTasks::new();
    assert_eq!(
        tasks
            .submit("invalid id".into(), plan(1), |_, _, _| ok(1))
            .unwrap_err(),
        SubmitError::InvalidId
    );
    assert_eq!(
        tasks
            .submit("invalid".into(), plan(21), |_, _, _| ok(1))
            .unwrap_err(),
        SubmitError::InvalidPlan
    );
    let keep_live = Arc::new(Barrier::new(MAX_WORKERS + 1));
    let (started, running) = mpsc::channel();
    for worker in 0..MAX_WORKERS {
        let hold = Arc::clone(&keep_live);
        let started = started.clone();
        tasks
            .submit(
                format!("worker-{worker}"),
                plan(2),
                move |_, revision, _| {
                    started.send(()).unwrap();
                    hold.wait();
                    ok(revision + 1)
                },
            )
            .unwrap();
    }
    for _ in 0..MAX_WORKERS {
        running.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let duplicate = tasks
        .submit("worker-0".into(), plan(1), |_, _, _| ok(1))
        .unwrap_err();
    let overflow = tasks
        .submit("overflow".into(), plan(1), |_, _, _| ok(1))
        .unwrap_err();
    let cancelled = tasks.cancel_all();
    assert!(!tasks.wait_idle(Duration::ZERO));
    keep_live.wait();
    assert_eq!(duplicate, SubmitError::DuplicateId);
    assert_eq!(overflow, SubmitError::Full);
    assert_eq!(cancelled.len(), MAX_WORKERS);
    assert_eq!(
        tasks
            .submit("later".into(), plan(1), |_, _, _| ok(1))
            .unwrap_err(),
        SubmitError::Stopped
    );
    for worker in 0..MAX_WORKERS {
        snapshot(&tasks, &format!("worker-{worker}"), Status::Cancelled);
    }
    assert!(tasks.wait_idle(Duration::from_secs(5)));
}

#[test]
fn evicts_old_terminal_entries_before_live_approval_and_expires_terminal_only() {
    let tasks = Arc::new(NativeTasks::new());
    let worker = Arc::clone(&tasks);
    tasks
        .submit("held".into(), plan(1), move |_, _, _| {
            StepOutcome::Blocked {
                confirmation_id: "hold".into(),
                data: Value::Null,
                watch: worker.watch_confirmation("hold"),
            }
        })
        .unwrap();
    snapshot(&tasks, "held", Status::BlockedOnApproval);
    for i in 0..MAX_RETAINED {
        let id = format!("done-{i}");
        tasks
            .submit(id.clone(), plan(1), |_, revision, _| ok(revision))
            .unwrap();
        snapshot(&tasks, &id, Status::Completed);
    }
    assert!(tasks.inspect("done-0", false).is_none());
    assert!(tasks.inspect("held", false).is_some());

    let expiring = NativeTasks::with_ttl(100).unwrap();
    expiring
        .submit("old".into(), plan(1), |_, _, _| StepOutcome::Failure {
            data: json!("known"),
        })
        .unwrap();
    assert_eq!(
        snapshot(&expiring, "old", Status::Failed).steps[0].data,
        json!("known")
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while expiring.inspect("old", false).is_some() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    expiring
        .submit("old".into(), plan(1), |_, revision, _| ok(revision))
        .unwrap();
    snapshot(&expiring, "old", Status::Completed);
}
