use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use adl_chromium_driver::{BrowserOptions, Chromium, DriverError};

use super::Fixture;

pub(super) const SECOND: &str = r#"<!doctype html><title>Second history page</title>
<h1>Second history page</h1><a href="/history-one">History link</a>
<form id="history-form" method="post" action="/send"><input type="text" name="q" value="fixture"></form>"#;
pub(super) const PUSH: &str = r#"<!doctype html><title>Script-created history</title>
<p>Same-URL script entry</p><script>history.pushState({fixture:true}, '', location.href)</script>"#;
pub(super) const UNCACHED: &str = r#"<!doctype html><title>Live history network fixture</title>
<h1>History page requiring a fresh request</h1>
<script>addEventListener('unload', () => {});</script>"#;

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_history_preserves_predecessor_after_chromium_prunes_old_entries() {
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let visit = |index| format!("{}/history-one?visit={index}", fixture.origin);
    let mut browser = Chromium::open(&executable, &visit(0)).unwrap();
    for index in 1..=54 {
        browser.navigate(&visit(index)).unwrap();
    }
    browser.back_with_guard(&cancel, &|| true).unwrap();
    assert_eq!(browser.snapshot().unwrap().url, visit(53));
    browser.back_with_guard(&cancel, &|| true).unwrap();
    assert_eq!(browser.snapshot().unwrap().url, visit(52));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_history_traverses_exact_prior_entries_without_replaying_effects() {
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let url = |name| format!("{}/{name}", fixture.origin);
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    for scoped in [false, true] {
        let mut browser = if scoped {
            Chromium::open_scoped_with_cancel(&executable, &url("history-one"), &options, &cancel)
                .unwrap()
        } else {
            Chromium::open(&executable, &url("history-one")).unwrap()
        };
        assert_eq!(
            browser.back_with_guard(&cancel, &|| true),
            Err(DriverError::Unsupported)
        );
        browser.navigate(&url("history-two")).unwrap();
        browser.navigate(&url("history-three")).unwrap();
        assert_eq!(
            browser.back_with_guard(&cancel, &|| false),
            Err(DriverError::Cancelled)
        );
        assert_eq!(
            browser.back_with_guard(&cancel, &|| {
                cancel.store(true, Ordering::Release);
                true
            }),
            Err(DriverError::Cancelled)
        );
        cancel.store(false, Ordering::Release);
        assert_eq!(browser.snapshot().unwrap().url, url("history-three"));
        browser.back_with_guard(&cancel, &|| true).unwrap();
        assert_eq!(browser.snapshot().unwrap().url, url("history-two"));
        let prior = browser
            .observe_semantics_with_cancel(&cancel)
            .unwrap()
            .elements
            .into_iter()
            .find(|row| row.label == "History link")
            .unwrap()
            .reference;
        let preview = scoped.then(|| {
            browser
                .prepare_form_with_cancel("#history-form", &[], &cancel)
                .unwrap()
        });
        browser.back_with_guard(&cancel, &|| true).unwrap();
        assert_eq!(browser.snapshot().unwrap().url, url("history-one"));
        assert_eq!(
            browser.navigate_target_with_cancel(&prior, &cancel),
            Err(DriverError::Stale)
        );
        if let Some(preview) = preview {
            assert!(matches!(
                browser.submit_form_with_cancel(preview.token, &cancel),
                Err(DriverError::Stale)
            ));
        }
        assert_eq!(
            browser.back_with_guard(&cancel, &|| true),
            Err(DriverError::Unsupported)
        );
        browser.close();
    }
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|line| line.starts_with("GET "))
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_history_rejects_unowned_cross_origin_and_interrupted_traversals() {
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let fixture = Fixture::open();
    let other = Fixture::open();
    let cancel = AtomicBool::new(false);
    let url = |name| format!("{}/{name}", fixture.origin);
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone(), other.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let open = |route| {
        Chromium::open_scoped_with_cancel(&executable, &url(route), &options, &cancel).unwrap()
    };
    let never = || panic!("invalid history must fail before dispatch authorization");

    let mut browser = open("history-one");
    browser.navigate(&url("history-push")).unwrap();
    assert_eq!(
        browser.back_with_guard(&cancel, &never),
        Err(DriverError::Stale)
    );
    browser.navigate(&url("history-two")).unwrap();
    assert_eq!(
        browser.back_with_guard(&cancel, &never),
        Err(DriverError::Unsupported)
    );
    assert_eq!(browser.snapshot().unwrap().url, url("history-two"));
    browser.close();

    let mut browser = open("history-one");
    let cross = format!("{}/history-two", other.origin);
    browser.navigate(&cross).unwrap();
    assert_eq!(
        browser.back_with_guard(&cancel, &never),
        Err(DriverError::Denied)
    );
    assert_eq!(browser.snapshot().unwrap().url, cross);
    browser.close();

    let mut browser = open("history-redirectable");
    browser.navigate(&url("history-two")).unwrap();
    fixture.replace_link.store(true, Ordering::Release);
    assert_eq!(
        browser.back_with_guard(&cancel, &|| true),
        Err(DriverError::InteractionUncertain)
    );
    assert!(matches!(browser.snapshot(), Err(DriverError::Browser)));
    assert!(
        !fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.contains("history-unexpected"))
    );

    fixture.replace_link.store(false, Ordering::Release);
    let mut browser = open("history-slow");
    browser.navigate(&url("history-two")).unwrap();
    fixture.replace_link.store(true, Ordering::Release);
    thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                if fixture
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|line| line.contains("GET /history-slow "))
                    .count()
                    == 2
                {
                    cancel.store(true, Ordering::Release);
                    return true;
                }
                thread::sleep(Duration::from_millis(10));
            }
            false
        });
        let traversed = browser.back_with_guard(&cancel, &|| true);
        assert!(
            watcher.join().unwrap(),
            "back did not start the second guarded GET"
        );
        assert_eq!(traversed, Err(DriverError::InteractionUncertain));
        assert!(matches!(browser.snapshot(), Err(DriverError::Browser)));
    });
}
