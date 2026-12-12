use super::*;

#[cfg(target_os = "linux")]
mod visible;

#[test]
fn visible_arguments_keep_browser_isolation_and_omit_the_default_tab() {
    let profile = Path::new("private chromium fixture");
    let proxy = "http://127.0.0.1:40117";
    let headless = arguments(BrowserLaunch::default().mode, proxy, profile);
    let visible = arguments(BrowserLaunchMode::Visible, proxy, profile);
    assert_eq!(headless.first().unwrap(), "--headless=new");
    assert_eq!(headless.last().unwrap(), "about:blank");
    assert_eq!(visible.first().unwrap(), "--no-startup-window");
    assert!(!visible.iter().any(|argument| argument == "about:blank"));
    assert_eq!(&visible[1..], &headless[1..headless.len() - 1]);
    for argument in [
        "--remote-debugging-pipe",
        "--proxy-server=http://127.0.0.1:40117",
        "--proxy-bypass-list=<-loopback>",
        "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
        "--user-data-dir=private chromium fixture",
    ] {
        assert!(visible.iter().any(|actual| actual == argument));
    }
}

#[test]
fn visible_bootstrap_requires_one_exact_blank_page_in_the_private_context() {
    assert_eq!(
        target_arguments("private", BrowserLaunchMode::Headless),
        json!({"url":"about:blank","browserContextId":"private"})
    );
    assert_eq!(
        target_arguments("private", BrowserLaunchMode::Visible),
        json!({"url":"about:blank","browserContextId":"private","newWindow":true})
    );
    let page =
        json!({"type":"page","targetId":"own","browserContextId":"private","url":"about:blank"});
    assert_eq!(require_only_page(&json!({"targetInfos":[]}), None), Ok(()));
    let actual = json!({"targetInfos":[page]});
    assert_eq!(require_only_page(&actual, Some(("own", "private"))), Ok(()));
    assert_eq!(require_only_page(&actual, None), Err(Error::Browser));
    assert_eq!(
        require_only_page(&actual, Some(("own", "default"))),
        Err(Error::Browser)
    );
    assert_eq!(
        require_only_page(&actual, Some(("other", "private"))),
        Err(Error::Browser)
    );
    let mut replaced = actual.clone();
    replaced["targetInfos"][0]["url"] = json!("https://other.example/");
    assert_eq!(
        require_only_page(&replaced, Some(("own", "private"))),
        Err(Error::Browser)
    );
    replaced["targetInfos"] = json!([page, page]);
    assert_eq!(
        require_only_page(&replaced, Some(("own", "private"))),
        Err(Error::Browser)
    );
}

#[test]
fn visible_bootstrap_rejects_an_invisible_or_invalid_window() {
    let mut reply =
        json!({"windowId":1,"bounds":{"width":800,"height":600,"windowState":"normal"}});
    assert_eq!(require_window(&reply), Ok(()));
    reply["bounds"]["windowState"] = json!("minimized");
    assert_eq!(require_window(&reply), Err(Error::Browser));
    reply["bounds"]["windowState"] = json!("normal");
    reply["bounds"]["width"] = json!(0);
    assert_eq!(require_window(&reply), Err(Error::Browser));
}

#[test]
fn visible_mode_refuses_armed_trusted_receipts_before_starting_a_process() {
    use crate::{BrowserOptions, Chromium};
    let cancel = AtomicBool::new(false);
    let options = BrowserOptions::default();
    for (trusted_click, trusted_drag) in [(true, false), (false, true), (true, true)] {
        let launch = BrowserLaunch {
            mode: BrowserLaunchMode::Visible,
            trusted_click,
            trusted_drag,
            ..BrowserLaunch::default()
        };
        assert!(matches!(
            Chromium::open_scoped_with_launch(
                Path::new("absent"),
                "invalid-url",
                &options,
                launch,
                &cancel
            ),
            Err(Error::Unsupported)
        ));
    }
}
