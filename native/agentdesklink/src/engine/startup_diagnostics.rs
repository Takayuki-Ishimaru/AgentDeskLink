//! Bounded counters for the attempts to open a session (`adl_capabilities.startup.sessions`).
//!
//! Only counts, fixed stage names and durations are kept: no target, no URL, no error text. An
//! attempt is recorded once it reached the adapter; a request that was refused before that (an
//! invalid argument, the session limit) is not an attempt. There is no hidden retry: every
//! attempt is one the caller made.

use std::{collections::BTreeMap, sync::Mutex, time::Instant};

use serde_json::{Value, json};

#[derive(Clone)]
struct Record {
    outcome: &'static str,
    stages_ms: BTreeMap<&'static str, u64>,
    failed_stage: Option<&'static str>,
}

#[derive(Default)]
struct Counts {
    attempts: u64,
    successful: u64,
    running: u64,
    first: Option<bool>,
    last: Option<Record>,
}

#[derive(Default)]
pub(super) struct Startup {
    counts: Mutex<Counts>,
}

/// One attempt. It finishes exactly once; a later `finish` is ignored. An attempt dropped without
/// a verdict counts as failed, so a panic or an early return never leaves it running.
pub(super) struct Attempt<'a> {
    startup: &'a Startup,
    number: u64,
    stage: &'static str,
    clock: Instant,
    stages: BTreeMap<&'static str, u64>,
    ended: bool,
}

impl Startup {
    pub(super) fn start(&self) -> Attempt<'_> {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.attempts += 1;
        counts.running += 1;
        counts.last = Some(Record {
            outcome: "running",
            stages_ms: BTreeMap::new(),
            failed_stage: None,
        });
        Attempt {
            startup: self,
            number: counts.attempts,
            stage: "initialization",
            clock: Instant::now(),
            stages: BTreeMap::new(),
            ended: false,
        }
    }

    pub(super) fn snapshot(&self) -> Value {
        let counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let mut value = json!({"attempts":counts.attempts,"successful":counts.successful,
            "failed":counts.attempts - counts.successful - counts.running,"running":counts.running});
        if let Some(first) = counts.first {
            value["first_attempt_succeeded"] = json!(first);
        }
        if let Some(last) = &counts.last {
            let mut row = json!({"outcome":last.outcome,"stages_ms":last.stages_ms});
            if let Some(stage) = last.failed_stage {
                row["failed_stage"] = json!(stage);
            }
            value["last"] = row;
        }
        value
    }

    fn forget(&self, attempt: &Attempt<'_>) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.attempts -= 1;
        counts.running -= 1;
        if attempt.number == counts.attempts + 1 {
            counts.last = None;
        }
    }
}

impl Attempt<'_> {
    /// Ends the current stage and starts the named one.
    pub(super) fn stage(&mut self, name: &'static str) {
        let now = Instant::now();
        self.stages
            .insert(self.stage, now.duration_since(self.clock).as_millis() as u64);
        self.clock = now;
        self.stage = name;
    }

    pub(super) fn finish(&mut self, success: bool) {
        if std::mem::replace(&mut self.ended, true) {
            return;
        }
        self.stages
            .insert(self.stage, self.clock.elapsed().as_millis() as u64);
        let mut counts = self.startup.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.running -= 1;
        if success {
            counts.successful += 1;
        }
        if self.number == 1 {
            counts.first = Some(success);
        }
        // `last` is the most recently started attempt, whichever finishes first.
        if self.number == counts.attempts {
            counts.last = Some(Record {
                outcome: if success { "succeeded" } else { "failed" },
                stages_ms: self.stages.clone(),
                failed_stage: (!success).then_some(self.stage),
            });
        }
    }

    /// Takes the attempt back: the request was refused before it reached the adapter.
    pub(super) fn discard(&mut self) {
        if !std::mem::replace(&mut self.ended, true) {
            self.startup.forget(self);
        }
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.finish(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ports startup-diagnostics.test.ts: "startup diagnostics record first-attempt success and
    // stage failures without a hidden retry".
    #[test]
    fn first_attempt_success_and_stage_failures_are_recorded_without_a_retry() {
        let startup = Startup::default();
        let mut first = startup.start();
        first.stage("browser_launch");
        first.finish(false);
        first.finish(true);
        let mut second = startup.start();
        second.stage("page_creation");
        second.finish(true);
        let snapshot = startup.snapshot();
        assert_eq!(snapshot["attempts"], 2);
        assert_eq!(snapshot["successful"], 1);
        assert_eq!(snapshot["failed"], 1);
        assert_eq!(snapshot["first_attempt_succeeded"], false);
        assert_eq!(snapshot["last"]["outcome"], "succeeded");
        assert!(snapshot["last"]["stages_ms"]["page_creation"].is_u64());
        assert!(snapshot["last"].get("failed_stage").is_none());
    }

    // Ports "concurrent attempts count only finished failures and preserve the first started
    // attempt".
    #[test]
    fn concurrent_attempts_count_only_finished_failures_and_keep_the_first_started() {
        let startup = Startup::default();
        let mut a = startup.start();
        let mut b = startup.start();
        let snapshot = startup.snapshot();
        assert_eq!((snapshot["failed"].clone(), snapshot["running"].clone()), (json!(0), json!(2)));
        b.finish(true);
        assert!(startup.snapshot().get("first_attempt_succeeded").is_none());
        a.finish(false);
        let snapshot = startup.snapshot();
        assert_eq!(snapshot["first_attempt_succeeded"], false);
        assert_eq!(snapshot["failed"], 1);
        assert_eq!(snapshot["last"]["outcome"], "succeeded");
    }

    #[test]
    fn a_failed_attempt_names_only_its_stage_and_a_dropped_one_counts_as_failed() {
        let startup = Startup::default();
        {
            let mut attempt = startup.start();
            attempt.stage("adapter_open");
        }
        let snapshot = startup.snapshot();
        assert_eq!(snapshot["failed"], 1);
        assert_eq!(snapshot["running"], 0);
        assert_eq!(snapshot["last"]["failed_stage"], "adapter_open");
        assert_eq!(snapshot["first_attempt_succeeded"], false);
    }

    #[test]
    fn a_refused_request_is_not_an_attempt() {
        let startup = Startup::default();
        startup.start().discard();
        assert_eq!(startup.snapshot()["attempts"], 0);
        assert!(startup.snapshot().get("last").is_none());
        let mut attempt = startup.start();
        attempt.finish(true);
        assert_eq!(startup.snapshot()["first_attempt_succeeded"], true);
    }
}
