use super::{Reply, request_string};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ALL_APPS_ERROR: &str = "Ask approvals require All applications to be off, so the AI cannot operate the approval host. / 都度承認では、AIが承認ホストを操作できないよう「すべてのアプリ」をオフにしてください。";
const REMOTE_ERROR: &str = "Ask approvals are disabled because this remote extension host cannot safely identify the native target. / リモート拡張ホストではネイティブ対象を安全に識別できないため、都度承認を無効にしています。";
const HOST_ERROR: &str = "Ask approvals are disabled because the native target can control the VS Code host and click its approval dialog. Remove the host app target; disabling physical input alone does not disable semantic control. / ネイティブ対象がVS Codeホストを操作し承認ダイアログを押せるため、都度承認を無効にしています。ホストアプリの許可を削除してください。物理入力をオフにしても意味的操作は可能です。";

pub fn readiness(request: &Value) -> Reply {
    let error = if request["enabled"] != true {
        Some(Value::Null)
    } else if request["trusted"] != true {
        Some(json!(
            "ワークスペースが信頼されていません / Workspace is not trusted."
        ))
    } else if request["hasFolders"] != true {
        Some(json!(
            "ワークスペースにフォルダーがありません / No workspace folder is open."
        ))
    } else if request["checkControl"] == true
        && (request["stopped"] != false || !request["epoch"].is_string())
    {
        Some(json!(
            "緊急停止中です。操作を再開するまで MCP は停止します。"
        ))
    } else {
        None
    };
    Ok(match error {
        Some(error) => json!({ "allowed": false, "message": error }),
        None => json!({ "allowed": true, "epoch": request["epoch"] }),
    })
}

pub fn current(request: &Value) -> Reply {
    let allowed = request["disposed"] == false
        && request["cancelled"] == false
        && request["generation"].is_number()
        && request["generation"] == request["currentGeneration"]
        && request["enabled"] == true
        && request["trusted"] == true
        && request["epoch"].is_string()
        && request["epoch"] == request["currentEpoch"]
        && request["stopped"] == false
        && request["initialFolders"].is_string()
        && request["initialFolders"] == request["currentFolders"];
    Ok(json!(allowed))
}

pub fn conflict(request: &Value) -> Reply {
    let app_id = request_string(request, "appId")?;
    let app_path = request_string(request, "appPath")?;
    if request["allowAllOperations"] == true
        || request["operationMode"] != "ask"
        || (request["allowAllApplications"] != true && (app_id.is_empty() || app_path.is_empty()))
    {
        return Ok(json!({ "probe": false }));
    }
    if request["allowAllApplications"] == true {
        return Ok(json!({ "probe": false, "message": ALL_APPS_ERROR }));
    }
    if request["remote"] == true {
        return Ok(json!({ "probe": false, "message": REMOTE_ERROR }));
    }
    if request["paths"].is_null() {
        return Ok(json!({ "probe": true }));
    }

    let paths = &request["paths"];
    let host_exe = request_string(paths, "hostBaseName")?.to_lowercase();
    let target_exe = request_string(paths, "targetBaseName")?.to_lowercase();
    let app_id = crate::js_trim(app_id).to_lowercase();
    let host_id = matches!(
        app_id.as_str(),
        "com.microsoft.vscode"
            | "com.microsoft.vscodeinsiders"
            | "com.microsoft.vscodeexploration"
            | "com.visualstudio.code.oss"
            | "com.todesktop.230313mzl4w4u92"
            | "com.exafunction.windsurf"
    );
    let host_exec_name = matches!(
        host_exe.strip_suffix(".exe").unwrap_or(&host_exe),
        "code" | "code-insiders" | "codium" | "cursor" | "windsurf"
    );
    let same_id = host_id || app_id == host_exe || (app_id == target_exe && host_exec_name);
    let same_exe = paths["hostExe"].is_string() && paths["hostExe"] == paths["targetExe"];
    let same_bundle = paths["hostBundle"]
        .as_str()
        .is_some_and(|bundle| !bundle.is_empty())
        && paths["hostBundle"] == paths["targetBundle"];
    Ok(if same_id || same_exe || same_bundle {
        json!({ "probe": false, "message": HOST_ERROR })
    } else {
        json!({ "probe": false })
    })
}

pub fn fingerprint(request: &Value) -> Reply {
    let bytes = request_string(request, "preimage")?;
    let digest = Sha256::digest(bytes.as_bytes());
    let prefix = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(json!(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Workspace grants, however broad, reach no server unless the workspace is
    // enabled, trusted, has a folder and is not stopped: the extension then
    // provides no launch at all.
    #[test]
    fn readiness_refuses_untrusted_disabled_folderless_and_stopped_workspaces() {
        let ready = json!({"enabled":true,"trusted":true,"hasFolders":true,
            "checkControl":true,"stopped":false,"epoch":"e1"});
        assert_eq!(
            readiness(&ready).unwrap(),
            json!({"allowed":true,"epoch":"e1"})
        );
        for (key, value) in [
            ("enabled", json!(false)),
            ("trusted", json!(false)),
            ("trusted", Value::Null),
            ("hasFolders", json!(false)),
            ("stopped", json!(true)),
            ("stopped", Value::Null),
            ("epoch", Value::Null),
        ] {
            let mut request = ready.clone();
            request[key] = value;
            assert_eq!(readiness(&request).unwrap()["allowed"], false, "{key}");
        }
        let mut launch = json!({"disposed":false,"cancelled":false,"generation":3,
            "currentGeneration":3,"enabled":true,"trusted":true,"epoch":"e1","currentEpoch":"e1",
            "stopped":false,"initialFolders":"a","currentFolders":"a"});
        assert_eq!(current(&launch).unwrap(), json!(true));
        launch["trusted"] = json!(false);
        assert_eq!(current(&launch).unwrap(), json!(false));
    }
}
