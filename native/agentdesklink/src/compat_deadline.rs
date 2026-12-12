use serde_json::Value;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

#[derive(Default)]
pub struct Limits {
    pub startup: Option<Duration>,
    pub action: Option<Duration>,
}

impl Limits {
    pub fn for_tool(&self, tool: &str, args: &Value) -> Option<Duration> {
        match tool {
            "adl_open" => self.startup.or(self.action),
            "adl_act" if args["action"] == "wait_for" && args.get("timeout_ms").is_some() => None,
            "adl_act"
            | "adl_observe"
            | "adl_targets"
            | "adl_close"
            | "adl_app"
            | "adl_capture"
            | "adl_prepare_input"
            | "adl_commit_input"
            | "adl_gesture"
            | "adl_forms"
            | "adl_prepare_form"
            | "adl_prepare_desktop" => self.action,
            _ => None,
        }
    }
}

pub fn run<T>(
    limit: Option<Duration>,
    cancelled: &AtomicBool,
    operation: impl FnOnce() -> T,
) -> io::Result<(T, bool)> {
    let Some(limit) = limit else {
        return Ok((operation(), false));
    };
    thread::scope(|scope| {
        let (finished, timer) = mpsc::channel::<()>();
        let watchdog = thread::Builder::new()
            .name("adl-compat-timeout".into())
            .spawn_scoped(scope, move || {
                timer.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout)
                    && cancelled
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
            })?;
        let result = operation();
        // Dropping the sender also stops the watchdog during panic unwinding.
        drop(finished);
        let expired = watchdog
            .join()
            .map_err(|_| io::Error::other("compatibility timer failed"))?;
        Ok((result, expired))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn startup_uses_its_own_limit_and_explicit_wait_keeps_its_limit() {
        let action = Duration::from_secs(15);
        let startup = Duration::from_secs(7);
        let limits = Limits {
            action: Some(action),
            startup: Some(startup),
        };
        assert_eq!(limits.for_tool("adl_open", &Value::Null), Some(startup));
        assert_eq!(
            limits.for_tool("adl_act", &json!({"action":"fill"})),
            Some(action)
        );
        assert_eq!(
            limits.for_tool("adl_act", &json!({"action":"wait_for","timeout_ms":1000})),
            None
        );
        assert_eq!(
            Limits {
                action: Some(action),
                startup: None
            }
            .for_tool("adl_open", &Value::Null),
            Some(action)
        );
    }

    #[test]
    fn a_late_expiry_is_distinct_from_an_explicit_cancellation() {
        let signal = AtomicBool::new(false);
        assert_eq!(
            run(Some(Duration::from_secs(1)), &signal, || 7).unwrap(),
            (7, false)
        );
        assert!(!signal.load(Ordering::Acquire));
        let (_, expired) = run(Some(Duration::from_millis(10)), &signal, || {
            let bound = std::time::Instant::now() + Duration::from_secs(2);
            while !signal.load(Ordering::Acquire) && std::time::Instant::now() < bound {
                thread::sleep(Duration::from_millis(1));
            }
        })
        .unwrap();
        assert!(expired);
        let (_, expired) = run(Some(Duration::from_millis(1)), &signal, || {
            thread::sleep(Duration::from_millis(20))
        })
        .unwrap();
        assert!(
            !expired,
            "an existing explicit cancellation must keep its result"
        );
    }
}
