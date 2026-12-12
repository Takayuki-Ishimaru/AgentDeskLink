mod approval;
mod approval_grant;
mod approval_ticket;
#[cfg(any(unix, windows))]
pub mod client_config;
mod clients;
mod config_io;
#[cfg(any(unix, windows))]
mod config_native;
mod jsonc_config;
mod jsonc_edit;
mod jsonc_syntax;
mod jsonc_utf16;
mod launch;
mod manifest;
mod native_api;
mod panel;
mod panel_copy;
mod panel_markup;
mod panel_permission;
mod panel_view;
mod permission_projection;
mod toml_config;
mod toml_index;
mod update;
mod update_archive;
mod workspace_config;

use serde_json::{Value, json};

pub use update::{allows_url as allows_github_update_url, find as find_github_update};
pub use update_archive::verify_native_update_archive;

pub use native_api::*;

#[cfg(any(unix, windows))]
pub use config_native::{
    MANAGED_DESCRIPTOR_LIMIT, install_managed_runtime, read_config_descriptor, read_config_file,
    read_operation_control, read_operation_control_snapshot, write_config_descriptor,
    write_config_file, write_operation_control,
};

type Reply = Result<Value, String>;

fn dispatch_call(operation: u32, request: &Value) -> Reply {
    match operation {
        0 => manifest::host(request),
        1 => manifest::parse(request),
        2 => launch::readiness(request),
        3 => launch::current(request),
        4 => launch::conflict(request),
        5 => launch::fingerprint(request),
        6 => update::find(request),
        7 => update::allows_url(request),
        8 => update::bucket(request),
        9 => update::is_newer(request),
        10 => approval::parse(request),
        11 => approval::visible_text(request),
        12 => clients::plans(request),
        13 => clients::detected(request),
        14 => clients::target(request),
        15 => clients::owned(request),
        16 => config_io::run(false, request),
        17 => config_io::run(true, request),
        18 => panel::command(request),
        19 => panel_view::project(request),
        20 => panel::desktop_write_order(request),
        21 => workspace_config::run(request),
        22 => workspace_config::profiles(request),
        23 => panel_markup::render(request),
        24 => approval_ticket::step(request),
        25 => approval_grant::ledger(request),
        26 => panel_permission::run(request),
        27 => clients::registration_plan(request),
        28 => permission_projection::run(request),
        _ => Err("unknown extension-core operation".to_owned()),
    }
}

fn request_string<'a>(request: &'a Value, key: &str) -> Result<&'a str, String> {
    request[key]
        .as_str()
        .ok_or_else(|| format!("missing string input: {key}"))
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_whitespace() && ch != '\u{85}' || ch == '\u{feff}')
}

/// Process one extension host call. The JSON reply carries either a result or an error message.
pub fn dispatch(operation: u32, input: &[u8]) -> Vec<u8> {
    let result = serde_json::from_slice(input)
        .map_err(|_| "invalid extension-core input".to_owned())
        .and_then(|request| dispatch_call(operation, &request));
    let value = match result {
        Ok(result) => json!({ "result": result }),
        Err(error) => json!({ "error": error }),
    };
    value.to_string().into_bytes()
}

/// Apply a bounded settings edit to source bytes without wrapping them in JSON.
pub fn edit_config(format: u32, source: &[u8], request: &[u8]) -> Option<Vec<u8>> {
    let source = std::str::from_utf8(source).ok()?;
    let request = serde_json::from_slice(request).ok()?;
    match format {
        0 => Some(jsonc_config::edit(source, &request)?.into_bytes()),
        1 => Some(toml_config::edit(source, &request)?.into_bytes()),
        2 => toml_index::read(source, &request),
        3 => jsonc_config::inspect(source, &request),
        _ => None,
    }
}

fn apply_splices(source: &str, mut edits: Vec<(std::ops::Range<usize>, &str)>) -> Option<String> {
    edits.sort_by_key(|(range, _)| range.start);
    let mut output = String::with_capacity(source.len());
    let mut last = 0;
    for (range, value) in edits {
        output.push_str(source.get(last..range.start)?);
        output.push_str(value);
        last = range.end;
    }
    output.push_str(source.get(last..)?);
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_preserves_errors_and_results_as_distinct_replies() {
        let result = dispatch(0, br#"{"platform":"win32","arch":"arm64"}"#);
        assert_eq!(
            serde_json::from_slice::<Value>(&result).unwrap(),
            json!({"result":"win32-arm64"})
        );
        let bad = dispatch(0, br#"{"platform":"win32","arch":"x86"}"#);
        assert!(
            serde_json::from_slice::<Value>(&bad).unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("unsupported")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&dispatch(0, b"{")).unwrap(),
            json!({"error":"invalid extension-core input"})
        );
    }
}
