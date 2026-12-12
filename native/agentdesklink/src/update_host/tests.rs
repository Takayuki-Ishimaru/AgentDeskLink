use super::*;
use super::support::*;
use std::{ffi::OsStr, thread};

#[test]
fn discover_reads_the_fixed_endpoint_and_selects_a_candidate() {
    let (platform, arch) = host();
    let archive = vsix(VERSION, platform, arch);
    let script = Script::serving(releases(VERSION, &digest(&archive), None), Vec::new());
    let found = discover(&*script, None, &AtomicBool::new(false))
        .unwrap()
        .expect("a release");
    assert_eq!(found.version, VERSION);
    assert_eq!(found.sha256, digest(&archive));
    assert_eq!(
        found.url,
        asset_url(VERSION, platform, arch, &format!("v{VERSION}"))
    );
    assert_eq!(script.requests(), vec![RELEASES_URL]);
    // No release for this target: `None`, not an error.
    let none = Script::serving(b"[]".to_vec(), Vec::new());
    assert_eq!(discover(&*none, None, &AtomicBool::new(false)), Ok(None));
}

// Replaces the rollout rules of update-source.test.cjs for the native host: the machine id
// is passed through, a held release is not offered and a missing id ignores the marker.
#[test]
fn discover_applies_the_rollout_only_when_an_id_is_given() {
    let (platform, arch) = host();
    let archive = vsix(VERSION, platform, arch);
    let held = Script::serving(
        releases(
            VERSION,
            &digest(&archive),
            Some("Notes\n<!-- adl-rollout: 0 -->\n"),
        ),
        Vec::new(),
    );
    let cancelled = AtomicBool::new(false);
    assert_eq!(discover(&*held, Some("machine-0"), &cancelled), Ok(None));
    assert!(discover(&*held, None, &cancelled).unwrap().is_some());
}

#[test]
fn discover_refuses_bad_input_cancellation_and_bad_metadata() {
    let script = Script::serving(b"[]".to_vec(), Vec::new());
    let long = "m".repeat(1025);
    assert_eq!(
        discover(&*script, Some(&long), &AtomicBool::new(false)),
        Err(INVALID_REQUEST.to_owned())
    );
    assert!(script.requests().is_empty(), "nothing was requested");

    let hung = Script::serving(b"[]".to_vec(), Vec::new());
    hung.hang("releases");
    let cancelled = Arc::new(AtomicBool::new(false));
    let waiting = {
        let hung = Arc::clone(&hung);
        let cancelled = Arc::clone(&cancelled);
        thread::spawn(move || discover(&*hung, None, &cancelled))
    };
    while hung.requests().is_empty() {
        thread::sleep(Duration::from_millis(5));
    }
    cancelled.store(true, Ordering::Release);
    assert_eq!(waiting.join().unwrap(), Err(INTERRUPTED.to_owned()));

    for body in [&b"not json"[..], br#"{"message":"rate limited"}"#] {
        let script = Script::serving(body.to_vec(), Vec::new());
        assert!(discover(&*script, None, &AtomicBool::new(false)).is_err());
    }
    let failing = Script::serving(Vec::new(), Vec::new());
    failing.fail("releases");
    assert!(discover(&*failing, None, &AtomicBool::new(false)).is_err());
}

#[test]
fn stage_downloads_through_the_transport_and_releases_the_file_on_drop() {
    let (platform, arch) = host();
    let archive = vsix(VERSION, platform, arch);
    let script = Script::serving(Vec::new(), archive.clone());
    let parent = Builder::new().prefix("scope-").tempdir().unwrap();
    let found = candidate(
        &asset_url(VERSION, platform, arch, &format!("v{VERSION}")),
        &digest(&archive),
    );
    let staged = stage_in(parent.path(), &*script, &found, &AtomicBool::new(false)).unwrap();
    assert_eq!(std::fs::read(&staged.file).unwrap(), archive);
    drop(staged);
    assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 0);
    // A wrong digest never leaves a file either.
    let wrong = candidate(&found.url, &"0".repeat(64));
    assert_eq!(
        stage_in(parent.path(), &*script, &wrong, &AtomicBool::new(false)).err(),
        Some(INVALID_DIGEST.to_owned())
    );
    assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 0);
}

#[test]
fn update_scope_rejects_non_github_routes() {
    for candidate in [
        "http://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases?per_page=100",
        "https://user@github.com/Takayuki-Ishimaru/AgentDeskLink/releases/download/v1.0.0/a.vsix",
        "https://example.com/",
    ] {
        assert!(!allowed(&Url::parse(candidate).unwrap()));
    }
    assert!(allowed(&Url::parse(RELEASES_URL).unwrap()));
}

#[test]
fn native_verified_stage_leases_private_file() {
    let (platform, arch) = host();
    let archive = vsix(VERSION, platform, arch);
    let url = asset_url(VERSION, platform, arch, &format!("v{VERSION}"));
    let parent = Builder::new().prefix("scope-").tempdir().unwrap();
    let staged = stage_with(
        parent.path(),
        &candidate(&url, &digest(&archive)),
        &AtomicBool::new(false),
        |next, output| {
            assert_eq!(next, Url::parse(&url).unwrap());
            for chunk in archive.chunks(7) {
                output.write_all(chunk).unwrap();
            }
            Ok(())
        },
    ).unwrap();
    assert_eq!(staged.file.file_name().unwrap(), OsStr::new("agentdesklink.vsix"));
    let directory = staged.file.parent().unwrap();
    assert_eq!(directory.parent().unwrap(), parent.path());
    let name = directory.file_name().unwrap().to_os_string().into_string().unwrap();
    assert!(name.starts_with("agentdesklink-update-"));
    assert_eq!(std::fs::read_dir(directory).unwrap().count(), 1);
    assert_eq!(std::fs::read(&staged.file).unwrap(), archive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&staged.file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let file = staged.file.clone();
    drop(staged);
    assert!(!file.exists());
    assert!(!file.parent().unwrap().exists());
    let leftovers: Vec<_> = std::fs::read_dir(parent.path()).unwrap().collect();
    assert!(leftovers.is_empty());
}

#[test]
fn native_verified_stage_leases_private_file_rejects_tampered_digest() {
    let (platform, arch) = host();
    let archive = vsix(VERSION, platform, arch);
    let url = asset_url(VERSION, platform, arch, VERSION);
    let parent = Builder::new().prefix("scope-").tempdir().unwrap();
    let wrong = "0".repeat(64);
    let error = match stage_with(parent.path(), &candidate(&url, &wrong), &AtomicBool::new(false), |_, output| {
        output.write_all(&archive).unwrap();
        Ok(())
    }) {
        Ok(_) => panic!("tampered digest accepted"),
        Err(error) => error,
    };
    assert_eq!(error, INVALID_DIGEST);
    let leftovers: Vec<_> = std::fs::read_dir(parent.path()).unwrap().collect();
    assert!(leftovers.is_empty());
}

#[test]
fn stage_rejects_corrupt_archive_and_leaves_no_files() {
    let (platform, arch) = host();
    let url = asset_url(VERSION, platform, arch, VERSION);
    let parent = Builder::new().prefix("scope-").tempdir().unwrap();
    let other_platform = if platform == "darwin" { "linux" } else { "darwin" };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("truncated", vsix(VERSION, platform, arch)[..40].to_vec()),
        ("garbage", b"not a zip archive at all".to_vec()),
        ("wrong-version", vsix("8.8.8", platform, arch)),
        ("wrong-platform", vsix(VERSION, other_platform, arch)),
        ("wrong-component", {
            let mut bytes = vsix(VERSION, platform, arch);
            let needle = b"native-engine-bytes";
            let at = bytes
                .windows(needle.len())
                .rposition(|window| window == needle)
                .unwrap();
            bytes[at] = b'X';
            bytes
        }),
    ];
    for (label, archive) in cases {
        let error = match stage_with(parent.path(), &candidate(&url, &digest(&archive)), &AtomicBool::new(false), |_, output| {
            output.write_all(&archive).unwrap();
            Ok(())
        }) {
            Ok(_) => panic!("{label} accepted"),
            Err(error) => error,
        };
        assert_eq!(error, INVALID_ARCHIVE, "{label}");
    }
    let leftovers: Vec<_> = std::fs::read_dir(parent.path()).unwrap().collect();
    assert!(leftovers.is_empty());
}

#[test]
fn stage_cancellation_mid_download_is_contained() {
    let (platform, arch) = host();
    let archive = vsix(VERSION, platform, arch);
    let url = asset_url(VERSION, platform, arch, VERSION);
    let sha = digest(&archive);
    let parent = Builder::new().prefix("scope-").tempdir().unwrap();
    let cancelled = AtomicBool::new(false);
    let error = match stage_with(parent.path(), &candidate(&url, &sha), &cancelled, |_, output| {
        output.write_all(&archive[..archive.len() / 2]).unwrap();
        cancelled.store(true, Ordering::Release);
        Ok(())
    }) {
        Ok(_) => panic!("cancelled download accepted"),
        Err(error) => error,
    };
    assert_eq!(error, INTERRUPTED);
    let leftovers: Vec<_> = std::fs::read_dir(parent.path()).unwrap().collect();
    assert!(leftovers.is_empty());
}

#[test]
fn stage_initial_cancellation_never_fetches() {
    let (platform, arch) = host();
    let url = asset_url(VERSION, platform, arch, VERSION);
    let parent = Builder::new().prefix("scope-").tempdir().unwrap();
    let cancelled = AtomicBool::new(true);
    let error = match stage_with(parent.path(), &candidate(&url, &"f".repeat(64)), &cancelled, |_, _| {
        panic!("cancelled stage fetched");
    }) {
        Ok(_) => panic!("cancelled stage fetched"),
        Err(error) => error,
    };
    assert_eq!(error, INTERRUPTED);
    let leftovers: Vec<_> = std::fs::read_dir(parent.path()).unwrap().collect();
    assert!(leftovers.is_empty());
}

#[test]
fn asset_rejects_bad_urls_and_candidates() {
    let (platform, arch) = host();
    let good = asset_url(VERSION, platform, arch, &format!("v{VERSION}"));
    assert_eq!(asset(&candidate(&good, &"a".repeat(64)), platform, arch).unwrap().as_str(), good);
    assert_eq!(
        asset(&candidate(&asset_url(VERSION, platform, arch, VERSION), &"a".repeat(64)), platform, arch)
            .unwrap()
            .as_str(),
        asset_url(VERSION, platform, arch, VERSION)
    );
    let bad: Vec<(&str, String, &str)> = vec![
        ("credentials", "https://user@github.com".into(), DENIED_URL),
        ("userinfo", "https://user:pw@github.com".into(), DENIED_URL),
        ("http", good.replace("https://", "http://"), DENIED_URL),
        ("port", good.replace(".com/", ".com:8443/"), DENIED_URL),
        ("fragment", format!("{good}#x"), DENIED_URL),
        ("other-repo", good.replace(REPOSITORY, "someone-else/AgentDeskLink"), DENIED_URL),
        ("other-path", good.replace("/releases/download/", "/releases/FILES/"), DENIED_URL),
        ("query", format!("{good}?token=1"), DENIED_URL),
        ("cdn", "https://release-assets.githubusercontent.com/x/y".into(), DENIED_URL),
        ("wrong-arch", good.replace(arch, "ppc64"), DENIED_URL),
        ("wrong-platform", good.replace(platform, "plan9"), DENIED_URL),
        ("wrong-version-name", good.replace(VERSION, "0.0.1"), DENIED_URL),
        ("bad-tag", good.replace(&format!("/v{VERSION}/"), "/latest/"), DENIED_URL),
        ("bad-component", good.replace("/agentdesklink-", "/bad-name-"), DENIED_URL),
        ("unparseable", "https:/github.com".into(), DENIED_URL),
    ];
    for (label, url, expected) in bad {
        let error = asset(&candidate(&url, &"a".repeat(64)), platform, arch).unwrap_err();
        assert_eq!(error, expected, "{label}");
    }
    let malformed: Vec<(&str, Candidate)> = vec![
        ("empty-version", Candidate { version: String::new(), url: good.clone(), sha256: "a".repeat(64) }),
        ("long-version", Candidate { version: "9".repeat(129), url: good.clone(), sha256: "a".repeat(64) }),
        ("slash-version", Candidate { version: "1.0/0".into(), url: good.clone(), sha256: "a".repeat(64) }),
        ("short-sha", candidate(&good, &"a".repeat(63))),
        ("upper-sha", candidate(&good, &"A".repeat(64))),
        ("nonhex-sha", candidate(&good, &"z".repeat(64))),
    ];
    for (label, request) in malformed {
        let error = asset(&request, platform, arch).unwrap_err();
        assert_eq!(error, INVALID_REQUEST, "{label}");
    }
}

fn redirect_chain(initial: &Url, redirects: usize, calls: &mut Vec<Url>) -> Result<()> {
    calls.clear();
    follow(initial.clone(), |url| {
        calls.push(url.clone());
        Ok(if calls.len() <= redirects {
            StreamedResponse {
                status: 301,
                location: Some(format!("https://release-assets.githubusercontent.com/hop/{}", calls.len())),
            }
        } else {
            StreamedResponse { status: 200, location: None }
        })
    })
}

#[test]
fn native_redirects_revalidate_every_hop() {
    let (platform, arch) = host();
    let initial = Url::parse(&asset_url(VERSION, platform, arch, &format!("v{VERSION}"))).unwrap();
    let cdn = "https://release-assets.githubusercontent.com/github-production-release-asset/123?token=secret%2F1&sig=2";
    let mut calls: Vec<Url> = Vec::new();
    let mut transfer = |url: &Url| {
        calls.push(url.clone());
        Ok(match calls.len() {
            1 => StreamedResponse { status: 302, location: Some(cdn.to_owned()) },
            2 => StreamedResponse { status: 307, location: Some("final/next.vsix".to_owned()) },
            _ => StreamedResponse { status: 200, location: None },
        })
    };
    follow(initial.clone(), &mut transfer).unwrap();
    assert_eq!(
        calls,
        vec![
            initial.clone(),
            Url::parse(cdn).unwrap(),
            Url::parse("https://release-assets.githubusercontent.com/github-production-release-asset/final/next.vsix").unwrap(),
        ]
    );

    calls.clear();
    let error = follow(initial.clone(), |url| {
        calls.push(url.clone());
        Ok(StreamedResponse { status: 302, location: Some("https://evil.example.com/asset.vsix".to_owned()) })
    })
    .unwrap_err();
    assert_eq!(error, DENIED_URL);
    assert_eq!(calls, vec![initial.clone()]);

    calls.clear();
    let error = follow(Url::parse("https://evil.example.com/start").unwrap(), |url| {
        calls.push(url.clone());
        Ok(StreamedResponse { status: 200, location: None })
    })
    .unwrap_err();
    assert_eq!(error, DENIED_URL);
    assert!(calls.is_empty());

    calls.clear();
    let error = follow(initial.clone(), |url| {
        calls.push(url.clone());
        Ok(StreamedResponse { status: 302, location: Some(String::new()) })
    })
    .unwrap_err();
    assert!(error.contains("リダイレクト"));
    assert_eq!(calls.len(), 1);

    calls.clear();
    let error = follow(initial.clone(), |url| {
        calls.push(url.clone());
        Ok(StreamedResponse { status: 404, location: None })
    })
    .unwrap_err();
    assert_eq!(error, "更新先が HTTP 404 を返しました。");

    redirect_chain(&initial, 5, &mut calls).unwrap();
    assert_eq!(calls.len(), 6);
    assert_eq!(calls[0], initial);
    assert_eq!(calls[1].host_str().unwrap(), "release-assets.githubusercontent.com");
    let error = match redirect_chain(&initial, 6, &mut calls) {
        Ok(()) => panic!("sixth redirect accepted"),
        Err(error) => error,
    };
    assert!(error.contains("リダイレクト"), "{error}");
    assert_eq!(calls.len(), 6);
}
