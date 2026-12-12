use super::{Reply, request_string};
use serde_json::{Value, json};

pub const UNIVERSAL_TARGETS: [&str; 3] = ["darwin-arm64", "win32-x64", "linux-x64"];
const PLATFORMS: [&str; 3] = ["darwin", "win32", "linux"];

pub fn host(request: &Value) -> Reply {
    let platform = request_string(request, "platform")?;
    let arch = request_string(request, "arch")?;
    if !PLATFORMS.contains(&platform) || !matches!(arch, "x64" | "arm64") {
        return Err(format!(
            "このプラットフォームには対応していません / unsupported host platform/arch: {platform}-{arch}"
        ));
    }
    Ok(json!(format!("{platform}-{arch}")))
}

pub fn parse(request: &Value) -> Reply {
    let target = request_string(request, "target")?;
    let platform = request_string(request, "platform")?;
    let child = request["child"] == true;
    let text = request_string(request, "text")?;
    let raw: Value = serde_json::from_str(text).map_err(|_| {
        "manifest.json が読み取れません / manifest.json is not valid JSON".to_owned()
    })?;
    if !child && schema_is(&raw, 3.0) {
        parse_universal(&raw, target)
    } else if schema_is(&raw, 4.0) {
        parse_native(raw, target, platform)
    } else {
        parse_component(raw, target, platform, child)
    }
}

fn parse_native(raw: Value, target: &str, platform: &str) -> Reply {
    let expected = if platform == "win32" {
        "agentdesklink.exe"
    } else {
        "agentdesklink"
    };
    let valid_helper = raw.get("helper").is_some_and(|helper| {
        helper.is_null()
            || helper.as_object().is_some_and(|fields| {
                fields.len() == 2
                    && desktop_helper_path(platform)
                        .is_some_and(|path| helper["executable"] == path)
                    && valid_digest(&helper["sha256"])
            })
    });
    if raw.as_object().is_none_or(|fields| fields.len() != 5)
        || raw["executable"] != expected
        || !valid_helper
        || !valid_digest(&raw["sha256"])
    {
        return Err(
            "ネイティブランタイムのマニフェストが不正です / invalid native runtime manifest"
                .to_owned(),
        );
    }
    if raw["target"] != target {
        return Err(format!(
            "対象プラットフォーム不一致 / native runtime target mismatch: expected {target}"
        ));
    }
    Ok(json!({ "manifest": raw }))
}

fn desktop_helper_path(platform: &str) -> Option<&'static str> {
    match platform {
        "darwin" => Some("helper/adl-macos-ax-helper"),
        "win32" => Some("helper/adl-windows-uia-helper.exe"),
        "linux" => Some("helper/adl-linux-atspi-helper"),
        _ => None,
    }
}

fn valid_digest(value: &Value) -> bool {
    value.as_str().is_some_and(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

fn schema_is(raw: &Value, version: f64) -> bool {
    raw["schemaVersion"].as_f64() == Some(version)
}

fn parse_universal(raw: &Value, expected: &str) -> Reply {
    if raw
        .as_object()
        .is_none_or(|map| map.len() != 2 || !map.contains_key("targets"))
    {
        return Err("index の manifest.json のキーが不正です / universal manifest must have exactly schemaVersion and targets".to_owned());
    }
    let targets = raw["targets"]
        .as_array()
        .filter(|targets| !targets.is_empty())
        .ok_or_else(|| {
            "index の targets が不正です / universal manifest targets must be a non-empty array"
                .to_owned()
        })?;
    let mut seen = Vec::new();
    for target in targets {
        let target = target
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "index の targets に不正な値 / target names must be non-empty strings".to_owned()
            })?;
        if seen.contains(&target) {
            return Err(format!(
                "index の targets に重複 / duplicate target in universal manifest: {target}"
            ));
        }
        if !UNIVERSAL_TARGETS.contains(&target) {
            return Err(format!(
                "index の targets に未対応のターゲット / unknown target in universal manifest: {target}"
            ));
        }
        seen.push(target);
    }
    if !seen.contains(&expected) {
        return Err(format!(
            "このホストは同梱されていません / host {expected} is not bundled in this universal runtime (targets: {})",
            seen.join(", ")
        ));
    }
    Ok(json!({ "child": expected }))
}

fn parse_component(raw: Value, expected: &str, platform: &str, child: bool) -> Reply {
    if !schema_is(&raw, 2.0) {
        return Err("manifest.json の schemaVersion が未対応です / unsupported manifest schemaVersion (expected 2)".to_owned());
    }
    for key in ["target", "nodeVersion", "playwrightVersion", "node"] {
        if raw[key].as_str().is_none_or(str::is_empty) {
            return Err(format!(
                "manifest.json に {key} がありません / manifest is missing {key}"
            ));
        }
    }
    let node_version = raw["nodeVersion"].as_str().unwrap();
    let version = node_version.strip_prefix('v').unwrap_or_default();
    let parts = version.split('.').collect::<Vec<_>>();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|n| n.is_ascii_digit()))
    {
        return Err(format!(
            "manifest.json の nodeVersion が不正です / nodeVersion must be vMAJOR.MINOR.PATCH: {node_version}"
        ));
    }
    let major = parts[0].trim_start_matches('0');
    if major.len() < 2 || (major.len() == 2 && major < "24") {
        return Err(format!(
            "manifest.json の Node バージョンが古いです / bundled Node must be >= 24: {node_version}"
        ));
    }
    if raw["browserMode"] != "auto" {
        return Err("browserMode は auto が必要です / browserMode must be auto".to_owned());
    }
    if !raw
        .get("helper")
        .is_some_and(|value| value.is_null() || value.is_string())
    {
        return Err(
            "manifest.json の helper が不正です / manifest helper must be a string or null"
                .to_owned(),
        );
    }
    let target = raw["target"].as_str().unwrap();
    if target != expected {
        let detail = if child {
            format!("child manifest は {target}、ディレクトリは {expected}")
        } else {
            format!("manifest は {target}、このマシンは {expected}")
        };
        return Err(format!(
            "対象プラットフォーム不一致 / target mismatch: {detail}"
        ));
    }
    let node = raw["node"].as_str().unwrap();
    let expected_node = if platform == "win32" {
        "node.exe"
    } else {
        "node"
    };
    if node != expected_node {
        return Err(format!(
            "node フィールドが不一致 / node must be \"{expected_node}\" on {platform}: {node}"
        ));
    }
    let expected_helper =
        desktop_helper_path(platform).ok_or_else(|| "unsupported component platform".to_owned())?;
    if raw["helper"] != expected_helper {
        let actual = raw["helper"].as_str().unwrap_or("null");
        return Err(format!(
            "{platform} の helper は {expected_helper} でなければなりません / helper must be {expected_helper} on {platform}: {actual}"
        ));
    }
    Ok(json!({ "manifest": raw }))
}
