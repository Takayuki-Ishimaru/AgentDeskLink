use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Status,
    Launch,
    Quit,
}

impl Action {
    pub fn is_mutation(self) -> bool {
        self != Self::Status
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Launch => "launch",
            Self::Quit => "quit",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub application_id: String,
    pub action: Action,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub running: bool,
    pub managed: bool,
    pub changed: bool,
}

impl State {
    pub fn valid_for(&self, action: Action) -> bool {
        if self.managed && !self.running {
            return false;
        }
        !self.changed
            || match action {
                Action::Status => false,
                Action::Launch => self.managed,
                Action::Quit => !self.managed,
            }
    }
}

pub const fn platform_supported() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn advertises_only_explicit_platform_supported_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config.json");
        for enabled in [false, true] {
            std::fs::write(&file, json!({"desktop": {
                "helper": directory.path().join("unused-helper"),
                "applicationId":"fixture", "applicationPath":directory.path().join("unused-fixture"),
                "lifecycle":{"enabled":enabled}
            }}).to_string()).unwrap();
            let config =
                crate::config::Config::load(&["--config".into(), file.clone().into_os_string()])
                    .unwrap();
            let engine = crate::engine::Engine::new(config);
            let advertised = engine.tools().iter().any(|tool| tool["name"] == "adl_app");
            assert_eq!(advertised, enabled && platform_supported());
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let result = engine.call(
                "adl_app",
                json!({"application_id":"different","action":"launch"}),
                &cancel,
            );
            let result: serde_json::Value =
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(
                result["error"]["code"],
                if platform_supported() {
                    "E_POLICY_DENIED"
                } else {
                    "E_UNSUPPORTED_ACTION"
                }
            );
        }
    }

    #[test]
    fn lifecycle_requests_cannot_provide_a_path_pid_or_command() {
        let request: Request =
            from_value(json!({"application_id":"fixture","action":"status"})).unwrap();
        assert_eq!(request.application_id, "fixture");
        assert_eq!(request.action, Action::Status);
        assert!(!request.action.is_mutation());
        for field in ["path", "pid", "command", "args", "target_id"] {
            let mut input = json!({"application_id":"fixture","action":"launch"});
            input[field] = json!("extra");
            assert!(from_value::<Request>(input).is_err());
        }
        assert!(
            from_value::<Request>(json!({"application_id":"fixture","action":"terminate"}))
                .is_err()
        );
    }

    #[test]
    fn accepts_only_consistent_confirmed_helper_states() {
        let cases = [
            ((true, false, false), [true, true, true]),
            ((false, true, false), [false, false, false]),
            ((true, false, true), [false, false, true]),
            ((true, true, true), [false, true, false]),
            ((false, false, true), [false, false, true]),
        ];
        for ((running, managed, changed), expected) in cases {
            let state = State {
                running,
                managed,
                changed,
            };
            for (index, action) in [Action::Status, Action::Launch, Action::Quit]
                .into_iter()
                .enumerate()
            {
                assert_eq!(state.valid_for(action), expected[index]);
            }
        }
        assert!(from_value::<State>(json!({"managed":false,"changed":false})).is_err());
        assert!(
            from_value::<State>(json!({"running":false,"managed":false,"changed":false,"pid":42}))
                .is_err()
        );
    }
}
