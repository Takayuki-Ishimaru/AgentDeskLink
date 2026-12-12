//! Rust ports of `tests/extension/update-source.test.cjs` (12 cases) and of the update
//! selection case of `tests/extension/universal-runtime-contract.test.cjs`.
//! The `fetchUpdateBytes` redirect/timeout half of the old URL test belongs to the update host
//! (`update_host`), not to this crate; only its URL allow-list is ported here.

use adl_extension_core::{
    GITHUB_RELEASES_URL, GitHubUpdate, find_update, is_github_update_url, is_newer_update,
    rollout_bucket,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const REPOSITORY: &str = "https://github.com/Takayuki-Ishimaru/AgentDeskLink";
const API: &str = "https://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases?per_page=100";

fn digest() -> String {
    "a".repeat(64)
}

fn release(version: &str, target: &str, extra: Value) -> Value {
    let name = format!("agentdesklink-{target}-{version}.vsix");
    let mut value = json!({
        "tag_name": format!("v{version}"),
        "draft": false,
        "prerelease": true,
        "assets": [{
            "name": name,
            "state": "uploaded",
            "digest": format!("sha256:{}", digest()),
            "browser_download_url": format!("{REPOSITORY}/releases/download/v{version}/{name}"),
        }],
    });
    for (key, field) in extra.as_object().into_iter().flatten() {
        value[key] = field.clone();
    }
    value
}

fn mac(version: &str) -> Value {
    release(version, "darwin-arm64", json!({}))
}

fn find(releases: &[Value], platform: &str, arch: &str) -> Option<GitHubUpdate> {
    find_update(&Value::Array(releases.to_vec()), platform, arch, None, false).unwrap()
}

fn version_of(update: Option<GitHubUpdate>) -> Option<String> {
    update.map(|update| update.version)
}

// update-source.test.cjs: "fixed GitHub source selects published beta releases by SemVer and exact target"
#[test]
fn fixed_github_source_selects_published_beta_releases_by_semver_and_exact_target() {
    assert_eq!(GITHUB_RELEASES_URL, API);
    let result = find(
        &[
            mac("0.9.0"),
            mac("0.10.0"),
            release("0.11.0", "win32-x64", json!({})),
            release("9.0.0", "darwin-arm64", json!({"draft": true})),
            release("8.0.0", "darwin-arm64", json!({"tag_name": "not-a-version"})),
        ],
        "darwin",
        "arm64",
    );
    assert_eq!(
        result,
        Some(GitHubUpdate {
            version: "0.10.0".into(),
            url: format!("{REPOSITORY}/releases/download/v0.10.0/agentdesklink-darwin-arm64-0.10.0.vsix"),
            sha256: digest(),
        })
    );
    assert_eq!(find(&[mac("0.10.0")], "linux", "x64"), None);
    assert_eq!(find(&[], "darwin", "arm64"), None);
}

fn native(version: &str, target: &str, body: Option<&str>) -> Value {
    let mut candidate = release(version, target, json!({}));
    if let Some(body) = body {
        candidate["body"] = json!(body);
    }
    let asset = &mut candidate["assets"][0];
    let name = if target.is_empty() {
        format!("agentdesklink-{version}.vsix")
    } else {
        asset["name"].as_str().unwrap().to_owned()
    }
    .replace(".vsix", "-native.vsix");
    let tag = candidate["tag_name"].as_str().unwrap().to_owned();
    candidate["assets"][0]["name"] = json!(name);
    candidate["assets"][0]["browser_download_url"] =
        json!(format!("{REPOSITORY}/releases/download/{tag}/{name}"));
    candidate
}

// update-source.test.cjs: "native updates select only exact host component assets from canonical tags and honor rollout"
#[test]
fn native_updates_select_only_exact_host_component_assets_from_canonical_tags_and_honor_rollout() {
    let mut good = native("0.10.0-beta.2", "darwin-arm64", None);
    let held = native("0.11.0", "darwin-arm64", Some("<!-- adl-rollout: 0 -->"));
    let mut wrong_tag = native("9.0.0", "darwin-arm64", None);
    wrong_tag["tag_name"] = json!("v9.0.0\n");
    let name = wrong_tag["assets"][0]["name"].as_str().unwrap().to_owned();
    wrong_tag["assets"][0]["browser_download_url"] =
        json!(format!("{REPOSITORY}/releases/download/v9.0.0\n/{name}"));
    let updates = |good: &Value| {
        Value::Array(vec![
            mac("10.0.0"),
            native("11.0.0", "win32-x64", None),
            native("12.0.0", "", None),
            wrong_tag.clone(),
            good.clone(),
            held.clone(),
        ])
    };
    let native_find = |releases: &Value, rollout: Option<&str>, platform, arch| {
        find_update(releases, platform, arch, rollout, true).unwrap()
    };
    let all = updates(&good);
    assert_eq!(native_find(&all, None, "darwin", "arm64").unwrap().version, "0.11.0");
    let eligible = native_find(&all, Some("machine-1"), "darwin", "arm64").unwrap();
    assert_eq!(
        eligible,
        GitHubUpdate {
            version: "0.10.0-beta.2".into(),
            url: good["assets"][0]["browser_download_url"].as_str().unwrap().into(),
            sha256: digest(),
        }
    );
    assert_eq!(
        find_update(&all, "darwin", "arm64", None, false).unwrap().unwrap().version,
        "10.0.0"
    );
    assert_eq!(native_find(&all, None, "linux", "x64"), None);
    good["assets"][0]["digest"] = json!("sha256:short");
    assert_eq!(native_find(&Value::Array(vec![good]), None, "darwin", "arm64"), None);
}

// update-source.test.cjs: "GitHub source handles stable and SemVer prerelease tags without relying on API ordering"
#[test]
fn stable_and_prerelease_tags_do_not_depend_on_api_ordering() {
    let beta = |version: &str| release(version, "darwin-arm64", json!({}));
    assert_eq!(
        version_of(find(&[beta("1.0.0-beta.2"), beta("1.0.0-beta.10")], "darwin", "arm64")).unwrap(),
        "1.0.0-beta.10"
    );
    assert_eq!(
        version_of(find(
            &[release("1.0.0", "darwin-arm64", json!({"prerelease": false})), beta("1.0.0-beta.10")],
            "darwin",
            "arm64"
        ))
        .unwrap(),
        "1.0.0"
    );
}

// update-source.test.cjs: "prerelease precedence preserves ties in the original JavaScript number comparison"
#[test]
fn prerelease_precedence_preserves_ties_of_the_javascript_number_comparison() {
    let first = "1.2.3-99999999999999999998";
    let second = "1.2.3-99999999999999999999";
    assert_eq!(version_of(find(&[mac(first), mac(second)], "darwin", "arm64")).unwrap(), first);
    let (a, b) = (format!("{first}.a"), format!("{second}.b"));
    assert_eq!(version_of(find(&[mac(&a), mac(&b)], "darwin", "arm64")).unwrap(), a);
    // The same comparison backs "is newer": equal under JS numbers means not newer.
    assert!(!is_newer_update(second, first).unwrap());
}

// update-source.test.cjs: "release assets need a matching name, SHA-256 and canonical URL in the fixed repository"
#[test]
fn release_assets_need_a_matching_name_sha256_and_canonical_url_in_the_fixed_repository() {
    let good = mac("0.10.0");
    let asset = good["assets"][0].clone();
    let url = asset["browser_download_url"].as_str().unwrap().to_owned();
    let changes = [
        json!({"name": "agentdesklink-win32-x64-0.10.0.vsix"}),
        json!({"digest": null}),
        json!({"digest": "sha256:bad"}),
        json!({"state": "new"}),
        json!({"browser_download_url": url.replace("Takayuki-Ishimaru", "another-owner")}),
        json!({"browser_download_url": url.replace("v0.10.0/", "v0.9.0/")}),
        json!({"browser_download_url": format!("{url}?download=1")}),
        json!({"browser_download_url": "https://downloads.example/update.vsix"}),
    ];
    for changed in changes {
        let mut candidate = good.clone();
        for (key, value) in changed.as_object().unwrap() {
            candidate["assets"][0][key] = value.clone();
        }
        assert_eq!(find(&[candidate], "darwin", "arm64"), None, "{changed}");
    }
    let mut upper = good.clone();
    upper["assets"][0]["digest"] = json!(format!("sha256:{}", digest().to_uppercase()));
    assert_eq!(find(&[upper], "darwin", "arm64").unwrap().sha256, digest());
    for malformed in [json!(null), json!({}), json!({"message": "rate limited"})] {
        assert!(find_update(&malformed, "darwin", "arm64", None, false).is_err(), "{malformed}");
    }
    assert_eq!(
        find(&[json!(null), json!({}), json!({"tag_name": "v1.0.0", "assets": null})], "darwin", "arm64"),
        None
    );
}

// update-source.test.cjs: "update requests reject non-GitHub redirects before contacting them and allow GitHub asset CDN"
// (URL allow-list half; the fetch/redirect half belongs to update_host)
#[test]
fn update_urls_allow_only_github_release_endpoints_and_the_asset_cdn() {
    let asset = mac("0.10.0")["assets"][0]["browser_download_url"].as_str().unwrap().to_owned();
    for url in [
        API.to_owned(),
        asset.clone(),
        "https://release-assets.githubusercontent.com/github-production-release-asset/123/a?token=example".to_owned(),
    ] {
        assert!(is_github_update_url(&url), "{url}");
    }
    for url in [
        "https://example.com/update".to_owned(),
        "https://github.com.evil.example/a".to_owned(),
        asset.replace("Takayuki-Ishimaru", "another-owner"),
        "http://release-assets.githubusercontent.com/a".to_owned(),
        "https://user:pass@github.com/a".to_owned(),
        // Extra rejections the WHATWG URL parser makes visible to the allow-list.
        format!("{asset}#fragment"),
        "https://github.com:8443/Takayuki-Ishimaru/AgentDeskLink/releases/download/v1/a".to_owned(),
        "https://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases".to_owned(),
        "not a url".to_owned(),
    ] {
        assert!(!is_github_update_url(&url), "{url}");
    }
    // Normalization the URL parser applies before the allow-list sees the parts.
    assert!(is_github_update_url(&asset.replace("https://github.com", "HTTPS://GITHUB.COM:443")));
    assert!(!is_github_update_url(&asset.replace("/releases/download/", "/releases/../x/download/")));
}

fn marker(percent: &str) -> String {
    format!("Beta notes\n<!-- adl-rollout: {percent} -->\nMore notes\n")
}

fn with_body(version: &str, body: Option<Value>) -> Value {
    let mut value = mac(version);
    if let Some(body) = body {
        value["body"] = body;
    }
    value
}

fn text_body(version: &str, body: &str) -> Value {
    with_body(version, Some(json!(body)))
}

/// `rolloutId` None is a manual check.
fn pick(releases: &[Value], rollout_id: Option<&str>) -> Option<String> {
    find_update(&Value::Array(releases.to_vec()), "darwin", "arm64", rollout_id, false)
        .unwrap()
        .map(|update| update.version)
}

fn bucket_of(id: &str, version: &str) -> u32 {
    let hash = Sha256::new().chain_update(id).chain_update("\n").chain_update(version).finalize();
    u32::from_be_bytes(hash[..4].try_into().unwrap()) % 100
}

fn id_where(version: &str, accept: impl Fn(u32) -> bool) -> String {
    (0..)
        .map(|i| format!("machine-{i}"))
        .find(|id| accept(bucket_of(id, version)))
        .unwrap()
}

// update-source.test.cjs: "rolloutBucket is a deterministic 0..99 value of SHA-256(id, newline, version)"
#[test]
fn rollout_bucket_is_a_deterministic_0_to_99_value_of_sha256_id_newline_version() {
    assert_eq!(rollout_bucket("machine-1", "0.2.0"), 42);
    assert_eq!(rollout_bucket("machine-1", "0.2.1"), 94);
    assert_eq!(rollout_bucket("", "1.0.0"), 30);
    let mut seen = std::collections::BTreeSet::new();
    for i in 0..300 {
        let id = format!("id-{i}");
        let version = format!("1.{}.0", i % 7);
        let bucket = rollout_bucket(&id, &version);
        assert_eq!(bucket, rollout_bucket(&id, &version));
        assert_eq!(bucket, bucket_of(&id, &version));
        assert!(bucket <= 99, "{id} {bucket}");
        seen.insert(bucket);
    }
    assert!(seen.len() > 50, "buckets spread over the range");
    let per_version: std::collections::BTreeSet<_> = ["0.1.5", "0.1.6", "0.2.0", "1.0.0", "1.0.1"]
        .iter()
        .map(|version| rollout_bucket("machine-1", version))
        .collect();
    assert!(per_version.len() > 1, "the same installation lands in different buckets per version");
}

// update-source.test.cjs: "staged rollout: no marker, 100 and a non-string body are eligible for automatic checks; 0 holds only automatic checks"
#[test]
fn staged_rollout_no_marker_100_and_non_string_body_are_eligible_and_0_holds_only_automatic_checks() {
    let bodies = [
        None,
        Some(json!(null)),
        Some(json!(5)),
        Some(json!({})),
        Some(json!("")),
        Some(json!("Release notes without a marker")),
        Some(json!(marker("100"))),
    ];
    for body in bodies {
        for i in 0..40 {
            let release = with_body("0.10.0", body.clone());
            assert_eq!(pick(&[release], Some(&format!("machine-{i}"))).as_deref(), Some("0.10.0"), "{body:?}");
        }
        assert_eq!(pick(&[with_body("0.10.0", body.clone())], None).as_deref(), Some("0.10.0"));
    }
    for i in 0..40 {
        assert_eq!(pick(&[text_body("0.10.0", &marker("0"))], Some(&format!("machine-{i}"))), None);
    }
    assert_eq!(pick(&[text_body("0.10.0", &marker("0"))], None).as_deref(), Some("0.10.0"), "a manual check ignores the marker");
}

// update-source.test.cjs: "staged rollout: a share of N admits exactly the installations whose bucket is below N"
#[test]
fn staged_rollout_a_share_of_n_admits_exactly_the_installations_whose_bucket_is_below_n() {
    let below = id_where("0.10.0", |bucket| bucket < 50);
    let above = id_where("0.10.0", |bucket| bucket >= 50);
    assert!(rollout_bucket(&below, "0.10.0") < 50 && rollout_bucket(&above, "0.10.0") >= 50);
    let fifty = text_body("0.10.0", &marker("50"));
    assert_eq!(pick(&[fifty.clone()], Some(&below)).as_deref(), Some("0.10.0"));
    assert_eq!(pick(&[fifty.clone()], Some(&above)), None);
    assert_eq!(pick(&[fifty.clone()], None).as_deref(), Some("0.10.0"));
    let mut admitted = 0;
    for i in 0..200 {
        let id = format!("machine-{i}");
        let eligible = rollout_bucket(&id, "0.10.0") < 50;
        admitted += u32::from(eligible);
        assert_eq!(pick(&[fifty.clone()], Some(&id)).is_some(), eligible, "{id}");
    }
    assert!(admitted > 50 && admitted < 150, "roughly half admitted, got {admitted}/200");
    // The threshold is exclusive: bucket b is held at N=b and admitted at N=b+1.
    for id in ["machine-1", "machine-2", "machine-3"] {
        let bucket = rollout_bucket(id, "0.10.0");
        assert_eq!(pick(&[text_body("0.10.0", &marker(&bucket.to_string()))], Some(id)), None, "{id} at {bucket}");
        assert_eq!(
            pick(&[text_body("0.10.0", &marker(&(bucket + 1).to_string()))], Some(id)).as_deref(),
            Some("0.10.0"),
            "{id} at {}",
            bucket + 1
        );
    }
    // The bucket belongs to the release version, not to the installation alone.
    let differs = (0..400)
        .map(|i| format!("machine-{i}"))
        .find(|id| rollout_bucket(id, "0.10.0") < 50 && rollout_bucket(id, "0.11.0") >= 50)
        .unwrap();
    assert_eq!(
        pick(&[text_body("0.11.0", &marker("50")), text_body("0.10.0", &marker("50"))], Some(&differs)).as_deref(),
        Some("0.10.0")
    );
}

// update-source.test.cjs: "staged rollout: marker lines are whitespace tolerant and matched per line"
#[test]
fn staged_rollout_marker_lines_are_whitespace_tolerant_and_matched_per_line() {
    for body in [
        "<!--adl-rollout:0-->",
        "  <!--   adl-rollout :   0   -->  ",
        "\t<!-- adl-rollout:\t0 -->",
        "Notes\r\n<!-- adl-rollout: 0 -->\r\nMore\r\n",
        "First\n\nSecond\n<!-- adl-rollout: 0 -->",
        "<!-- adl-rollout: 0 -->\nSecond line",
        "a\n<!-- adl-rollout: 0 -->\n<!-- adl-rollout: 0 -->\nb",
    ] {
        assert_eq!(pick(&[text_body("0.10.0", body)], Some("machine-1")), None, "{body:?}");
        assert_eq!(pick(&[text_body("0.10.0", body)], None).as_deref(), Some("0.10.0"), "{body:?}");
    }
    for body in [
        "<!-- adl-rollout: 100 -->",
        "<!--adl-rollout:100-->\r\n",
        "<!-- adl-rollout: 100 -->\n<!-- adl-rollout: 100 -->",
    ] {
        assert_eq!(pick(&[text_body("0.10.0", body)], Some("machine-1")).as_deref(), Some("0.10.0"), "{body:?}");
    }
    // Other comments and text that merely mention the marker are not markers.
    for body in ["<!-- note: 0 -->", "adl-rollout: 0", "See `<!-- adl-rollout: 0 -->` in the docs"] {
        assert_eq!(pick(&[text_body("0.10.0", body)], Some("machine-1")).as_deref(), Some("0.10.0"), "{body:?}");
    }
}

// update-source.test.cjs: "staged rollout: invalid or conflicting markers hold the release for automatic checks and are ignored by manual ones"
#[test]
fn staged_rollout_invalid_or_conflicting_markers_hold_automatic_checks_only() {
    let mut bodies: Vec<String> = ["101", "-1", "1.5", "abc", "", "1e1", "+10", "10%", "99999999999999999999"]
        .iter()
        .map(|percent| marker(percent))
        .collect();
    bodies.extend(
        [
            "<!-- adl-rollout -->",
            "<!-- adl-rollout 10 -->",
            "<!-- adl-rollout: -->",
            "<!-- adl-rollout: 10 20 -->",
            "<!-- adl-rollout: 10 -->\n<!-- adl-rollout: 20 -->",
            "<!-- adl-rollout: 100 -->\n<!-- adl-rollout: 0 -->",
            "<!-- adl-rollout: 0 -->\n<!-- adl-rollout: 100 -->",
            "<!-- adl-rollout: 50 -->\n<!-- adl-rollout: abc -->",
        ]
        .map(str::to_owned),
    );
    for body in bodies {
        for i in 0..40 {
            assert_eq!(pick(&[text_body("0.10.0", &body)], Some(&format!("machine-{i}"))), None, "{i} {body:?}");
        }
        assert_eq!(pick(&[text_body("0.10.0", &body)], None).as_deref(), Some("0.10.0"), "{body:?}");
    }
}

// update-source.test.cjs: "staged rollout: a held newest release does not hide an older eligible release"
#[test]
fn staged_rollout_a_held_newest_release_does_not_hide_an_older_eligible_release() {
    let releases = vec![
        text_body("0.11.0", &marker("0")),
        text_body("0.10.0", &marker("100")),
        with_body("0.9.0", None),
    ];
    assert_eq!(pick(&releases, Some("machine-1")).as_deref(), Some("0.10.0"));
    let reversed: Vec<Value> = releases.iter().rev().cloned().collect();
    assert_eq!(pick(&reversed, Some("machine-1")).as_deref(), Some("0.10.0"), "API order does not matter");
    assert_eq!(pick(&releases, None).as_deref(), Some("0.11.0"), "a manual check takes the newest release");
    assert_eq!(
        pick(
            &[text_body("0.11.0", &marker("abc")), text_body("0.10.0", &marker("0")), with_body("0.9.0", None)],
            Some("machine-1")
        )
        .as_deref(),
        Some("0.9.0")
    );
    assert_eq!(
        pick(&[text_body("0.11.0", &marker("0")), text_body("0.10.0", &marker("0"))], Some("machine-1")),
        None,
        "every release held"
    );
    // Newest staged at 50: an installation above the share falls back, one below it takes the newest.
    let below = id_where("0.11.0", |bucket| bucket < 50);
    let above = id_where("0.11.0", |bucket| bucket >= 50);
    let staged = vec![text_body("0.11.0", &marker("50")), with_body("0.10.0", None)];
    assert!(rollout_bucket(&below, "0.11.0") < 50 && rollout_bucket(&above, "0.11.0") >= 50);
    assert_eq!(pick(&staged, Some(&below)).as_deref(), Some("0.11.0"));
    assert_eq!(pick(&staged, Some(&above)).as_deref(), Some("0.10.0"));
    // Releases for another platform never stand in for a held one.
    assert_eq!(
        pick(
            &[text_body("0.11.0", &marker("0")), release("0.12.0", "win32-x64", json!({}))],
            Some("machine-1")
        ),
        None
    );
}

// universal-runtime-contract.test.cjs: "smaller native update assets are preferred with a universal fallback"
#[test]
fn smaller_target_assets_are_preferred_with_a_universal_fallback() {
    let sha = digest();
    let asset = |name: &str| {
        json!({
            "name": name,
            "state": "uploaded",
            "digest": format!("sha256:{sha}"),
            "browser_download_url": format!("{REPOSITORY}/releases/download/v0.1.3/{name}"),
        })
    };
    let base = json!({
        "tag_name": "v0.1.3",
        "draft": false,
        "prerelease": true,
        "assets": [asset("agentdesklink-darwin-arm64-0.1.3.vsix"), asset("agentdesklink-0.1.3.vsix")],
    });
    let with_assets = |assets: Vec<Value>| {
        let mut value = base.clone();
        value["assets"] = Value::Array(assets);
        value
    };
    for target in ["darwin-arm64", "win32-x64", "linux-x64"] {
        let (platform, arch) = target.split_once('-').unwrap();
        let expected = if target == "darwin-arm64" {
            "agentdesklink-darwin-arm64-0.1.3.vsix"
        } else {
            "agentdesklink-0.1.3.vsix"
        };
        assert_eq!(
            find(&[base.clone()], platform, arch).unwrap().url,
            format!("{REPOSITORY}/releases/download/v0.1.3/{expected}")
        );
    }
    assert_eq!(find(&[with_assets(vec![asset("agentdesklink-0.1.3.vsix")])], "linux", "arm64"), None);
    assert_eq!(
        find(&[with_assets(vec![asset("agentdesklink-darwin-arm64-0.1.3.vsix")])], "darwin", "arm64")
            .unwrap()
            .sha256,
        sha
    );
    let mut bad = asset("agentdesklink-0.1.3.vsix");
    bad["digest"] = json!("bad");
    assert_eq!(find(&[with_assets(vec![bad])], "linux", "x64"), None);
}
