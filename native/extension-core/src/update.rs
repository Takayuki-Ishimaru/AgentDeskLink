use crate::{Reply, js_trim, manifest::UNIVERSAL_TARGETS, request_string};
use semver::{BuildMetadata, Version};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;

const REPOSITORY: &str = "Takayuki-Ishimaru/AgentDeskLink";

fn parse_version(input: &str) -> Option<Version> {
    if input.encode_utf16().count() > 256 {
        return None;
    }
    let input = js_trim(input);
    let mut version = Version::parse(input.strip_prefix('v').unwrap_or(input)).ok()?;
    if [version.major, version.minor, version.patch]
        .into_iter()
        .any(|value| value > 9_007_199_254_740_991)
    {
        return None;
    }
    version.build = BuildMetadata::EMPTY;
    Some(version)
}

fn is_greater(a: &Version, b: &Version) -> bool {
    if (a.major, a.minor, a.patch) != (b.major, b.minor, b.patch)
        || a.pre.is_empty()
        || b.pre.is_empty()
    {
        return a > b;
    }
    let a = a.pre.as_str().split('.');
    let b = b.pre.as_str().split('.');
    // Node's SemVer comparator used JS Numbers for numeric parts at the first
    // difference. Two distinct, very large inputs can therefore tie outright.
    for (left, right) in a.clone().zip(b.clone()) {
        if left == right {
            continue;
        }
        let numeric_left = left.bytes().all(|byte| byte.is_ascii_digit());
        let numeric_right = right.bytes().all(|byte| byte.is_ascii_digit());
        let order = match (numeric_left, numeric_right) {
            (true, true) => left
                .parse::<f64>()
                .unwrap()
                .total_cmp(&right.parse::<f64>().unwrap()),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.cmp(right),
        };
        return order == Ordering::Greater;
    }
    a.count() > b.count()
}

fn trim_horizontal(value: &str) -> &str {
    value.trim_matches([' ', '\t'])
}

fn release_rollout(body: &Value) -> u32 {
    let Some(body) = body.as_str() else {
        return 100;
    };
    let mut found = None;
    for line in body.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
        let comment = trim_horizontal(line)
            .strip_prefix("<!--")
            .and_then(|line| line.strip_suffix("-->"));
        let Some(rest) = comment.and_then(|line| trim_horizontal(line).strip_prefix("adl-rollout"))
        else {
            continue;
        };
        // Mirrors the ASCII word boundary after the marker in the release notes format.
        if rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            continue;
        }
        let percent = trim_horizontal(rest)
            .strip_prefix(':')
            .map(trim_horizontal)
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| {
                let digits = digits.trim_start_matches('0');
                if digits.is_empty() {
                    Some(0)
                } else {
                    digits.parse::<u32>().ok()
                }
            });
        let Some(percent) =
            percent.filter(|percent| *percent <= 100 && found.is_none_or(|old| old == *percent))
        else {
            return 0;
        };
        found = Some(percent);
    }
    found.unwrap_or(100)
}

fn rollout_bucket(id: &str, version: &str) -> u32 {
    let digest = Sha256::new()
        .chain_update(id)
        .chain_update(b"\n")
        .chain_update(version)
        .finalize();
    u32::from_be_bytes(digest[..4].try_into().unwrap()) % 100
}

pub fn bucket(request: &Value) -> Reply {
    Ok(json!(rollout_bucket(
        request_string(request, "id")?,
        request_string(request, "version")?
    )))
}

pub fn is_newer(request: &Value) -> Reply {
    let latest = request_string(request, "latest")?;
    let current = request_string(request, "current")?;
    let a = parse_version(latest).ok_or_else(|| format!("Invalid Version: {latest}"))?;
    let b = parse_version(current).ok_or_else(|| format!("Invalid Version: {current}"))?;
    Ok(json!(is_greater(&a, &b)))
}

fn digest(asset: &Value) -> Option<String> {
    let value = asset["digest"].as_str()?;
    let (algorithm, hash) = value.split_once(':')?;
    (algorithm.eq_ignore_ascii_case("sha256")
        && hash.len() == 64
        && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| hash.to_ascii_lowercase())
}

pub fn find(request: &Value) -> Reply {
    let releases = request["releases"]
        .as_array()
        .ok_or_else(|| "GitHub リリース情報の形式が不正です。".to_owned())?;
    let platform = request_string(request, "platform")?;
    let arch = request_string(request, "arch")?;
    let target = format!("{platform}-{arch}");
    let native = request["native"] == true;
    if native && crate::manifest::host(request).is_err() {
        return Ok(Value::Null);
    }
    let rollout_id = request["rolloutId"].as_str();
    let mut best: Option<(Version, Value)> = None;
    for release in releases {
        if release["draft"] != false {
            continue;
        }
        let Some(tag) = release["tag_name"].as_str() else {
            continue;
        };
        let Some(version) = parse_version(tag.strip_prefix('v').unwrap_or(tag)) else {
            continue;
        };
        let Some(assets) = release["assets"].as_array() else {
            continue;
        };
        let version_text = version.to_string();
        if native && tag.strip_prefix('v').unwrap_or(tag) != version_text {
            continue;
        }
        if rollout_id.is_some_and(|id| {
            rollout_bucket(id, &version_text) >= release_rollout(&release["body"])
        }) {
            continue;
        }

        let suffix = if native { "-native" } else { "" };
        let first = format!("agentdesklink-{target}-{version_text}{suffix}.vsix");
        let universal = (!native && UNIVERSAL_TARGETS.contains(&target.as_str()))
            .then(|| format!("agentdesklink-{version_text}.vsix"));
        let result = std::iter::once(first).chain(universal).find_map(|name| {
            let url = format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{name}");
            assets.iter().find_map(|asset| {
                if asset["name"] != name
                    || asset["state"] != "uploaded"
                    || asset["browser_download_url"] != url
                {
                    return None;
                }
                let sha256 = digest(asset)?;
                Some(json!({ "version": version_text, "url": url, "sha256": sha256 }))
            })
        });
        if let Some(result) = result.filter(|_| {
            best.as_ref()
                .is_none_or(|(prior, _)| is_greater(&version, prior))
        }) {
            best = Some((version, result));
        }
    }
    Ok(best.map_or(Value::Null, |(_, result)| result))
}

pub fn allows_url(request: &Value) -> Reply {
    let allowed = request["secure"] == true
        && match request["host"].as_str() {
            Some("api.github.com") => {
                request["path"] == format!("/repos/{REPOSITORY}/releases")
                    && request["query"] == "?per_page=100"
            }
            Some("github.com") => {
                request["query"] == ""
                    && request["path"].as_str().is_some_and(|path| {
                        let prefix = format!("/{REPOSITORY}/releases/download/");
                        path.strip_prefix(&prefix)
                            .and_then(|rest| rest.split_once('/'))
                            .is_some_and(|(tag, asset)| {
                                !tag.is_empty() && !asset.is_empty() && !asset.contains('/')
                            })
                    })
            }
            Some("release-assets.githubusercontent.com") => true,
            _ => false,
        };
    Ok(json!(allowed))
}
