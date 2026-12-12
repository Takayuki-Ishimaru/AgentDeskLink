use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Launching,
    Ready {
        browser: u64,
    },
    Closing {
        browser: u64,
    },
    Closed,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Acquire {
        request: u64,
        headless: Option<bool>,
        executable: Option<String>,
    },
    Cancel {
        request: u64,
    },
    Launched {
        generation: u64,
        browser: u64,
    },
    LaunchFailed {
        generation: u64,
    },
    Disconnected {
        generation: u64,
        browser: u64,
    },
    Stopping,
    Shutdown {
        request: u64,
    },
    BrowserClosed {
        browser: u64,
    },
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOptions {
    headless: bool,
    chromium_sandbox: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    executable_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Result {
    Browser { browser: u64 },
    Cancelled,
    LaunchFailed,
    Shutdown,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Effect {
    Launch {
        generation: u64,
        options: LaunchOptions,
    },
    Watch {
        generation: u64,
        browser: u64,
    },
    Close {
        browser: u64,
    },
    Discard {
        browser: u64,
    },
    Disconnected {
        browser: u64,
        notify: bool,
    },
    Complete {
        request: u64,
        result: Result,
    },
}

#[derive(Default)]
pub struct Launcher {
    phase: Phase,
    generation: u64,
    stopping: bool,
    waiting: BTreeSet<u64>,
    shutdown: Vec<u64>,
}

fn complete(effects: &mut Vec<Effect>, requests: impl IntoIterator<Item = u64>, result: Result) {
    effects.extend(
        requests
            .into_iter()
            .map(|request| Effect::Complete { request, result }),
    );
}

impl Launcher {
    pub fn event(&mut self, event: Event) -> Vec<Effect> {
        let mut effects = Vec::new();
        match event {
            Event::Acquire {
                request,
                headless,
                executable,
            } => {
                if self.stopping {
                    complete(&mut effects, [request], Result::Cancelled);
                } else if let Phase::Ready { browser } = self.phase {
                    complete(&mut effects, [request], Result::Browser { browser });
                } else {
                    self.waiting.insert(request);
                    if matches!(self.phase, Phase::Idle) {
                        self.generation += 1;
                        self.phase = Phase::Launching;
                        effects.push(Effect::Launch {
                            generation: self.generation,
                            options: LaunchOptions {
                                headless: headless.unwrap_or(true),
                                chromium_sandbox: true,
                                executable_path: executable.filter(|path| !path.is_empty()),
                            },
                        });
                    }
                }
            }
            Event::Cancel { request } => {
                if self.waiting.remove(&request) {
                    complete(&mut effects, [request], Result::Cancelled);
                }
            }
            Event::Launched {
                generation,
                browser,
            } => {
                if generation == self.generation && matches!(self.phase, Phase::Launching) {
                    self.phase = Phase::Ready { browser };
                    if !self.stopping {
                        effects.push(Effect::Watch {
                            generation,
                            browser,
                        });
                        complete(
                            &mut effects,
                            std::mem::take(&mut self.waiting),
                            Result::Browser { browser },
                        );
                    }
                } else {
                    effects.push(Effect::Discard { browser });
                }
            }
            Event::LaunchFailed { generation } => {
                if generation == self.generation && matches!(self.phase, Phase::Launching) {
                    self.phase = Phase::Idle;
                    complete(
                        &mut effects,
                        std::mem::take(&mut self.waiting),
                        Result::LaunchFailed,
                    );
                }
            }
            Event::Disconnected {
                generation,
                browser,
            } => {
                if generation == self.generation
                    && matches!(self.phase, Phase::Ready { browser: current } if current == browser)
                {
                    self.phase = Phase::Idle;
                    effects.push(Effect::Disconnected {
                        browser,
                        notify: !self.stopping,
                    });
                }
            }
            Event::Stopping | Event::Shutdown { .. } => {
                self.stopping = true;
                complete(
                    &mut effects,
                    std::mem::take(&mut self.waiting),
                    Result::Cancelled,
                );
                if let Event::Shutdown { request } = event {
                    self.shutdown.push(request);
                }
            }
            Event::BrowserClosed { browser } => {
                if matches!(self.phase, Phase::Closing { browser: closing } if closing == browser) {
                    self.phase = Phase::Closed;
                }
            }
        }
        if !self.shutdown.is_empty() {
            match self.phase {
                Phase::Idle | Phase::Closed => {
                    self.phase = Phase::Closed;
                    complete(&mut effects, self.shutdown.drain(..), Result::Shutdown);
                }
                Phase::Ready { browser } => {
                    self.phase = Phase::Closing { browser };
                    effects.push(Effect::Close { browser });
                }
                _ => {}
            }
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acquire(request: u64) -> Event {
        Event::Acquire {
            request,
            headless: Some(false),
            executable: Some("custom Chromium".into()),
        }
    }

    fn settled(request: u64, result: Result) -> Effect {
        Effect::Complete { request, result }
    }

    #[test]
    fn one_sandboxed_launch_serves_concurrent_acquisitions() {
        let mut launcher = Launcher::default();
        assert_eq!(
            launcher.event(acquire(1)),
            vec![Effect::Launch {
                generation: 1,
                options: LaunchOptions {
                    headless: false,
                    chromium_sandbox: true,
                    executable_path: Some("custom Chromium".into())
                },
            }]
        );
        assert!(launcher.event(acquire(2)).is_empty());
        assert_eq!(
            launcher.event(Event::Launched {
                generation: 1,
                browser: 9
            }),
            vec![
                Effect::Watch {
                    generation: 1,
                    browser: 9
                },
                settled(1, Result::Browser { browser: 9 }),
                settled(2, Result::Browser { browser: 9 }),
            ]
        );
        assert_eq!(
            launcher.event(acquire(3)),
            vec![settled(3, Result::Browser { browser: 9 })]
        );
    }

    #[test]
    fn cancellation_does_not_cancel_another_waiter_or_reuse_a_closed_handle() {
        let mut launcher = Launcher::default();
        launcher.event(acquire(1));
        launcher.event(acquire(2));
        assert_eq!(
            launcher.event(Event::Cancel { request: 1 }),
            vec![settled(1, Result::Cancelled)]
        );
        assert_eq!(
            launcher.event(Event::Launched {
                generation: 1,
                browser: 9
            }),
            vec![
                Effect::Watch {
                    generation: 1,
                    browser: 9
                },
                settled(2, Result::Browser { browser: 9 }),
            ]
        );
        assert!(
            launcher
                .event(Event::Disconnected {
                    generation: 0,
                    browser: 9
                })
                .is_empty()
        );
        assert_eq!(
            launcher.event(Event::Disconnected {
                generation: 1,
                browser: 9
            }),
            vec![Effect::Disconnected {
                browser: 9,
                notify: true
            }]
        );
        assert!(matches!(
            launcher.event(acquire(3)).as_slice(),
            [Effect::Launch { generation: 2, .. }]
        ));
        assert_eq!(
            launcher.event(Event::LaunchFailed { generation: 2 }),
            vec![settled(3, Result::LaunchFailed)]
        );
        assert!(matches!(
            launcher.event(acquire(4)).as_slice(),
            [Effect::Launch { generation: 3, .. }]
        ));
    }

    #[test]
    fn shutdown_waits_for_an_in_flight_launch_and_closes_exactly_once() {
        let mut launcher = Launcher::default();
        launcher.event(acquire(1));
        assert_eq!(
            launcher.event(Event::Stopping),
            vec![settled(1, Result::Cancelled)]
        );
        assert!(launcher.event(Event::Shutdown { request: 2 }).is_empty());
        assert_eq!(
            launcher.event(Event::Launched {
                generation: 1,
                browser: 9
            }),
            vec![Effect::Close { browser: 9 }]
        );
        assert!(launcher.event(Event::Shutdown { request: 3 }).is_empty());
        assert_eq!(
            launcher.event(Event::BrowserClosed { browser: 9 }),
            vec![settled(2, Result::Shutdown), settled(3, Result::Shutdown)]
        );
        assert_eq!(
            launcher.event(acquire(4)),
            vec![settled(4, Result::Cancelled)]
        );
    }

    #[test]
    fn shutdown_plans_close_only_after_the_session_cleanup_barrier() {
        let mut launcher = Launcher::default();
        launcher.event(acquire(1));
        launcher.event(Event::Launched {
            generation: 1,
            browser: 9,
        });
        assert!(launcher.event(Event::Stopping).is_empty());
        assert_eq!(
            launcher.event(Event::Shutdown { request: 2 }),
            vec![Effect::Close { browser: 9 }]
        );
        assert!(
            launcher
                .event(Event::Disconnected {
                    generation: 1,
                    browser: 9
                })
                .is_empty()
        );
        assert_eq!(
            launcher.event(Event::BrowserClosed { browser: 9 }),
            vec![settled(2, Result::Shutdown)]
        );
    }
}
