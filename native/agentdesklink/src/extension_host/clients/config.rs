//! P6. Reading and editing client configuration files (the editing half of
//! `ai-clients.ts`; `config-fs.ts` is replaced by direct calls to
//! `adl_extension_core::read_config_file` and `write_config_file`, through
//! `HostConfigFiles`).
//!
//! The JSONC and TOML edits, the registration plan and the compare-and-swap
//! transaction (comments, unknown settings, CRLF and BOM kept, a failing
//! backup leaves the file untouched, a concurrent editor wins) are
//! `adl_extension_core::client_config`. This layer only turns its errors
//! (an unknown client, an empty command) into a result row, the way the shim
//! showed them, and names the file access the host uses.

use adl_extension_core::client_config::{
    ClientInfo, ClientResult, ConfigFiles, HostConfigFiles, Registration, Status,
    configure_client, inspect_client,
};
use std::sync::Arc;

/// Shared file access of the clients module. Tests substitute their own to
/// interleave another writer.
pub type Files = Arc<dyn ConfigFiles + Send + Sync>;

pub fn host_files() -> Files {
    #[cfg(debug_assertions)]
    if std::env::var_os("ADL_CLIENTS_TEST_CONFIG_GATE").is_some() {
        return Arc::new(Gated);
    }
    Arc::new(HostConfigFiles)
}

/// Debug builds only (`seams`): the real files, but a write waits at the
/// gate first, so a test can edit the file between the read and the write.
#[cfg(debug_assertions)]
struct Gated;

#[cfg(debug_assertions)]
impl ConfigFiles for Gated {
    fn read(&self, path: &std::path::Path) -> Result<(Option<Vec<u8>>, u32), String> {
        HostConfigFiles.read(path)
    }

    fn write(&self, path: &std::path::Path, edit: &adl_extension_core::client_config::ConfigEdit) -> Result<(), String> {
        // Only the config whose file name the test named waits; the others pass.
        let only = std::env::var_os("ADL_CLIENTS_TEST_CONFIG_GATE_FILE");
        if only.is_none_or(|name| path.file_name() == Some(name.as_os_str())) {
            super::seams::gate("ADL_CLIENTS_TEST_CONFIG_GATE");
        }
        HostConfigFiles.write(path, edit)
    }
}

fn failed(client: &ClientInfo, message: String) -> ClientResult {
    ClientResult {
        id: client.id.clone(),
        name: client.name.clone(),
        config_path: client.config_path.clone(),
        status: Status::Error,
        message,
    }
}

/// Whether `client` holds the managed entry. Never changes anything.
pub fn inspect(client: &ClientInfo, registration: &Registration, files: &Files) -> ClientResult {
    inspect_client(client, registration, files.as_ref()).unwrap_or_else(|message| failed(client, message))
}

/// Adds, enables, replaces (`previous` is the registration being replaced)
/// or removes the managed entry.
pub fn configure(
    client: &ClientInfo,
    registration: &Registration,
    enabled: bool,
    previous: Option<&Registration>,
    files: &Files,
) -> ClientResult {
    configure_client(client, registration, enabled, previous, files.as_ref())
        .unwrap_or_else(|message| failed(client, message))
}

/// The word the panel shows for a status (`ClientResult['status']`).
pub fn status_name(status: Status) -> &'static str {
    match status {
        Status::Enabled => "enabled",
        Status::Disabled => "disabled",
        Status::Conflict => "conflict",
        Status::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn client(id: &str, path: PathBuf) -> ClientInfo {
        ClientInfo {
            id: id.into(),
            name: id.into(),
            config_path: path,
            format: "json".into(),
            detected: true,
            reason: String::new(),
        }
    }

    // ai-clients-contract.test.cjs: "foreign names, malformed JSON ... preserve bytes" (error rows, not panics).
    #[test]
    fn programming_errors_become_error_rows() {
        let dir = tempfile::tempdir().unwrap();
        let files = host_files();
        let registration = Registration { command: "/x/agentdesklink".into(), args: vec!["--managed".into()] };
        let unknown = client("not-a-client", dir.path().join("c.json"));
        let result = configure(&unknown, &registration, true, None, &files);
        assert_eq!(result.status, Status::Error);
        assert!(result.message.contains("unknown client id"));
        let empty = Registration { command: String::new(), args: Vec::new() };
        let known = client("cursor", dir.path().join("mcp.json"));
        assert_eq!(inspect(&known, &empty, &files).status, Status::Error);
        assert!(!dir.path().join("mcp.json").exists());
    }

    #[test]
    fn enabling_creates_and_disabling_removes_the_entry_in_a_fresh_file() {
        let dir = tempfile::tempdir().unwrap();
        let files = host_files();
        let registration = Registration { command: "/x/agentdesklink".into(), args: vec!["--managed".into(), "/x/launch.json".into()] };
        let cursor = client("cursor", dir.path().join("mcp.json"));
        assert_eq!(inspect(&cursor, &registration, &files).status, Status::Disabled);
        assert_eq!(configure(&cursor, &registration, true, None, &files).status, Status::Enabled);
        assert_eq!(inspect(&cursor, &registration, &files).status, Status::Enabled);
        assert_eq!(configure(&cursor, &registration, false, None, &files).status, Status::Disabled);
        assert_eq!(status_name(inspect(&cursor, &registration, &files).status), "disabled");
    }
}
