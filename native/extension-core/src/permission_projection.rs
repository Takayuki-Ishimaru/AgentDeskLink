use serde_json::{Value, json};

fn absolute(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    if let [drive, b':', b'/' | b'\\', ..] = path.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        return true;
    }
    path.strip_prefix("\\\\").is_some_and(|rest| {
        let mut names = rest.split('\\');
        names.next().is_some_and(|name| !name.is_empty())
            && names.next().is_some_and(|name| !name.is_empty())
    })
}

pub(crate) fn run(request: &Value) -> crate::Reply {
    let invalid = || "invalid effective permission input".to_owned();
    let mut permissions = request["permissions"]
        .as_object()
        .ok_or_else(invalid)?
        .clone();
    let platform = request["platform"].as_str().ok_or_else(invalid)?;
    let helper = request["helperPath"].as_str().ok_or_else(invalid)?;
    let app_path = permissions.remove("desktopAppPath").ok_or_else(invalid)?;
    let app_path = app_path.as_str().ok_or_else(invalid)?;
    if !matches!(
        permissions.get("operationMode").and_then(Value::as_str),
        Some("read_only" | "standard" | "ask")
    ) {
        return Err(invalid());
    }
    let id = permissions
        .get("desktopAppId")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let flag = |key: &str| {
        permissions
            .get(key)
            .and_then(Value::as_bool)
            .ok_or_else(invalid)
    };
    let broad = flag("allowAllApplications")?;
    let all_operations = flag("allowAllOperations")?;
    let physical = flag("allowPhysicalInput")?;
    let images_requested = flag("allowUnredactedImages")?;
    let linux = platform == "linux";
    let platform_supported = matches!(platform, "linux" | "win32" | "darwin");
    let helper_ready = absolute(helper);
    let desktop =
        platform_supported && helper_ready && (broad || !id.is_empty() && absolute(app_path));
    let mut reasons = Vec::new();
    if physical || images_requested || !id.is_empty() || broad {
        if !platform_supported {
            reasons.push("Native control requires macOS, Windows or Linux / ネイティブ操作はmacOS・Windows・Linuxのみ対応です。");
        } else {
            if !broad && (id.is_empty() || app_path.is_empty()) {
                reasons.push(if linux {
                    "Configure the AT-SPI application name and the absolute executable path / AT-SPIアプリケーション名と実行ファイルの絶対パスが必要です。"
                } else {
                    "Configure an application ID and absolute path / アプリIDと絶対パスが必要です。"
                });
            }
            if !helper_ready {
                reasons.push(if linux {
                    "The Linux AT-SPI helper is not ready; install at-spi2-core (sudo apt install at-spi2-core) and enable accessibility / Linux AT-SPI helperが未準備です。at-spi2-coreを導入してアクセシビリティを有効にしてください。"
                } else {
                    "The native runtime is not ready / ネイティブの実行環境がまだ準備されていません。"
                });
            }
            if linux && (physical || images_requested) {
                reasons.push("Physical input and unredacted native images are unsupported on Linux; only AT-SPI semantic control is available / Linuxでは物理入力と無加工ネイティブ画像は未対応です（AT-SPIによる意味的操作のみ）。");
            } else if !linux && physical && !images_requested {
                reasons.push("Physical input needs unredacted native images / 物理入力には無加工ネイティブ画像の許可が必要です。");
            }
        }
    }
    let images = desktop && !linux && images_requested;
    let selected_id = if desktop {
        if broad { "*" } else { id }
    } else {
        ""
    };
    let selected_id = json!(selected_id);
    permissions.insert("desktopAppId".to_owned(), selected_id);
    permissions.insert("allowPhysicalInput".to_owned(), json!(images && physical));
    permissions.insert("allowUnredactedImages".to_owned(), json!(images));
    permissions.insert("allowAllApplications".to_owned(), json!(desktop && broad));
    if all_operations {
        permissions.insert("operationMode".to_owned(), json!("all"));
    }
    permissions.insert("reasons".to_owned(), json!(reasons));
    Ok(Value::Object(permissions))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_and_helper_scope_the_projected_desktop_flags() {
        let grants = json!({
            "desktopAppId":"fixture","desktopAppPath":"C:\\fixture.exe",
            "allowAllApplications":false,"allowAllOperations":false,
            "allowUnredactedImages":true,"allowPhysicalInput":true,"operationMode":"ask"
        });
        for (platform, helper, expected, preserve_input) in [
            ("win32", r"C:\helper.exe", "fixture", true),
            ("darwin", "/helper", "fixture", true),
            ("linux", "/usr/bin/adl", "fixture", false),
            ("linux", "relative", "", false),
            ("unsupported", "/helper", "", false),
        ] {
            let projected =
                run(&json!({"permissions":grants,"helperPath":helper,"platform":platform}))
                    .unwrap();
            assert_eq!(projected["desktopAppId"], expected);
            assert_eq!(projected["allowPhysicalInput"], preserve_input);
            assert_eq!(projected["allowUnredactedImages"], preserve_input);
            assert_eq!(projected["operationMode"], "ask");
            assert!(projected.get("desktopAppPath").is_none());
        }
    }

    #[test]
    fn recognized_absolute_paths_match_the_settings_boundary() {
        for path in ["/", "C:/dir/app", r"C:\dir\app", r"\\server\share\app"] {
            assert!(absolute(path), "{path}");
        }
        for path in ["C:", r"C:relative", "", r"\\server", r"\\\share\file"] {
            assert!(!absolute(path), "{path}");
        }
    }

    #[test]
    fn an_array_cannot_supply_an_operation_mode() {
        let input = json!({
            "permissions": {
                "desktopAppId":"", "desktopAppPath":"",
                "allowAllApplications":false,"allowAllOperations":false,
                "allowUnredactedImages":false,"allowPhysicalInput":false,"operationMode":["ask"]
            },
            "platform":"linux", "helperPath":""
        });
        assert!(run(&input).is_err());
    }
}
