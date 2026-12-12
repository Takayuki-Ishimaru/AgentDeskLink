//! P6. Detection of installed AI clients (the detection half of
//! `ai-clients.ts`).
//!
//! The rules (where each client keeps its config, what counts as installed)
//! live in `adl_extension_core::client_config::detect_clients`. This file only
//! decides what the machine looks like: the platform the sidecar runs on, the
//! home directory and the few environment variables that move config files.
//! Nothing here falls back to anything else, so a test that sets those
//! variables never sees the developer's real home.

use adl_extension_core::client_config::{ClientInfo, DetectOptions, detect_clients};
use std::{collections::HashMap, env, path::Path};

/// Environment variables that decide where a client keeps its config or
/// whether its executable is on the path.
const ENV_KEYS: [&str; 8] = [
    "PATH",
    "PATHEXT",
    "APPDATA",
    "LOCALAPPDATA",
    "XDG_CONFIG_HOME",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "CLINE_MCP_SETTINGS_PATH",
];

/// The platform in the names the plans use. The sidecar runs on the machine
/// of the extension host, so its own OS is the platform.
pub fn platform() -> &'static str {
    match env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        _ => "linux",
    }
}

/// The user's home directory, empty when the environment names none.
pub fn home_dir() -> String {
    let value = |key: &str| env::var(key).ok().filter(|value| !value.is_empty());
    if cfg!(windows) {
        value("USERPROFILE")
            .or_else(|| {
                let (drive, path) = (value("HOMEDRIVE")?, value("HOMEPATH")?);
                Some(format!("{drive}{path}"))
            })
            .unwrap_or_default()
    } else {
        value("HOME").unwrap_or_default()
    }
}

/// `true` when installations outside the home directory (`/Applications`,
/// `%LOCALAPPDATA%\Programs`) are looked at. Debug builds let a test turn
/// that off with `ADL_CLIENTS_HERMETIC=1`, so the result depends only on the
/// temporary home.
fn system_installations() -> bool {
    !(cfg!(debug_assertions) && env::var_os("ADL_CLIENTS_HERMETIC").is_some())
}

/// What the real machine looks like, for `Init::extensions` = the installed
/// extension ids.
pub fn options(extension_ids: &[String]) -> DetectOptions {
    let environment: HashMap<String, String> = ENV_KEYS
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), env::var(key).ok()?)))
        .collect();
    DetectOptions {
        home: home_dir(),
        platform: platform().to_owned(),
        env: environment,
        extension_ids: extension_ids.to_vec(),
        system_installations: system_installations(),
    }
}

/// Every supported client with its config path and whether it is installed.
/// Without an absolute home directory nothing can be located safely (a
/// relative path would be resolved against the extension's directory), so no
/// client is reported.
pub fn detect(options: &DetectOptions) -> Vec<ClientInfo> {
    if !Path::new(&options.home).is_absolute() {
        return Vec::new();
    }
    detect_clients(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn options_for(platform: &str, home: &Path) -> DetectOptions {
        let text = |path: std::path::PathBuf| path.to_string_lossy().into_owned();
        DetectOptions {
            home: text(home.to_path_buf()),
            platform: platform.to_owned(),
            env: HashMap::from([
                ("PATH".to_owned(), String::new()),
                ("APPDATA".to_owned(), text(home.join("Roaming"))),
                ("XDG_CONFIG_HOME".to_owned(), text(home.join(".config"))),
            ]),
            extension_ids: Vec::new(),
            system_installations: false,
        }
    }

    // ai-clients.test.cjs: "CLIENT_IDS lists every supported target and detectClients returns all of them".
    #[test]
    fn every_supported_client_is_reported_even_on_an_empty_home() {
        let home = tempfile::tempdir().unwrap();
        let rows = detect(&options_for("linux", home.path()));
        let mut ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            ["claude-code", "claude-desktop", "cline", "codex", "cursor", "devin", "gemini", "roo-code", "windsurf"]
        );
        assert!(rows.iter().all(|row| !row.detected));
    }

    // ai-clients.test.cjs: "per-target config paths on macOS, Linux and Windows".
    #[test]
    fn config_paths_follow_the_platform() {
        let home = tempfile::tempdir().unwrap();
        let path = |platform: &str, id: &str| {
            detect(&options_for(platform, home.path()))
                .into_iter()
                .find(|row| row.id == id)
                .unwrap()
                .config_path
        };
        assert_eq!(
            path("darwin", "claude-desktop"),
            home.path().join("Library").join("Application Support").join("Claude").join("claude_desktop_config.json")
        );
        assert_eq!(
            path("win32", "claude-desktop"),
            home.path().join("Roaming").join("Claude").join("claude_desktop_config.json")
        );
        assert_eq!(
            path("linux", "claude-desktop"),
            home.path().join(".config").join("Claude").join("claude_desktop_config.json")
        );
        assert_eq!(path("linux", "codex"), home.path().join(".codex").join("config.toml"));
    }

    #[test]
    fn a_config_file_in_the_home_marks_its_client_as_installed() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".claude.json"), "{}").unwrap();
        let rows = detect(&options_for("linux", home.path()));
        let detected: Vec<_> = rows.iter().filter(|row| row.detected).map(|row| row.id.as_str()).collect();
        assert_eq!(detected, ["claude-code"]);
    }

    #[test]
    fn without_an_absolute_home_nothing_is_detected() {
        let mut options = options_for("linux", Path::new("relative"));
        assert!(detect(&options).is_empty());
        options.home = String::new();
        assert!(detect(&options).is_empty());
    }

    #[test]
    fn the_sidecar_platform_is_one_of_the_three_known_names() {
        assert!(["win32", "darwin", "linux"].contains(&platform()));
        assert_eq!(options(&["a.b".to_owned()]).extension_ids, ["a.b"]);
    }
}
