use super::*;
use adl_chromium_driver::ScrollDirection::{Down, Up};

pub(super) const SCROLL_PAGE: &str = r#"<!doctype html><title>Whole page scroll fixture</title>
<link rel="icon" href="data:,">
<style>
  html { scroll-behavior: smooth }
  #receipt, #network { position: fixed; background: white; top: 40px; left: 4px }
  #network { top: 75px }
  #spacer { height: 2400px }
</style>
<button id="arm" type="button">Arm scroll fixture mutation</button>
<output id="receipt">Scroll fixture starts at top</output>
<output id="network"></output>
<div id="spacer"></div>
<script>
  const receipt = document.querySelector('#receipt');
  const root = document.scrollingElement;
  Element.prototype.scrollBy = () => { receipt.textContent = 'Wrong world'; };
  addEventListener('scroll', () => {
    receipt.textContent = root.scrollTop === 0 ? 'Scrolled back to top' :
      Math.abs(root.scrollTop - root.clientHeight * 0.8) <= 1 ? 'Scrolled by one planned step' :
      'Scrolled further';
    fetch('/scroll-forbidden').catch(() => {
      document.querySelector('#network').textContent = 'Scroll request blocked';
    });
  });
  document.querySelector('#arm').onclick = () => {
    setTimeout(() => {
      document.querySelector('#spacer').style.height = '3000px';
      receipt.textContent = 'Scroll geometry changed';
    }, 1500);
  };
</script>"#;

fn open_page(fixture: &Fixture, javascript: bool) -> Chromium {
    let executable =
        PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"));
    Chromium::open_scoped_with_cancel(
        &executable,
        &format!("{}/scroll", fixture.origin),
        &BrowserOptions {
            allowed_origins: vec![fixture.origin.clone()],
            allow_loopback: true,
            javascript,
            ..Default::default()
        },
        &AtomicBool::new(false),
    )
    .unwrap()
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_page_scroll_instant_edges_cancellation_and_egress() {
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open_page(&fixture, true);
    let allow = || true;
    cancel.store(true, Ordering::Release);
    assert_eq!(
        browser.scroll_page_with_guard(Down, &cancel, &allow),
        Err(DriverError::Cancelled)
    );
    cancel.store(false, Ordering::Release);
    assert_eq!(
        browser.scroll_page_with_guard(Down, &cancel, &|| false),
        Err(DriverError::Cancelled)
    );
    let cancel_before_dispatch = || {
        cancel.store(true, Ordering::Release);
        true
    };
    assert_eq!(
        browser.scroll_page_with_guard(Down, &cancel, &cancel_before_dispatch),
        Err(DriverError::Cancelled)
    );
    cancel.store(false, Ordering::Release);
    wait_for_text(&mut browser, "Scroll fixture starts at top");

    assert_eq!(
        browser.scroll_page_with_guard(Down, &cancel, &allow),
        Ok(true)
    );
    wait_for_text(&mut browser, "Scrolled by one planned step");
    wait_for_text(&mut browser, "Scroll request blocked");
    assert_eq!(
        browser.scroll_page_with_guard(Up, &cancel, &allow),
        Ok(true)
    );
    wait_for_text(&mut browser, "Scrolled back to top");
    assert_eq!(
        browser.scroll_page_with_guard(Up, &cancel, &allow),
        Ok(false)
    );
    assert!((0..24).any(|_| {
        !browser
            .scroll_page_with_guard(Down, &cancel, &allow)
            .unwrap()
    }));
    assert_eq!(
        browser.scroll_page_with_guard(Down, &cancel, &allow),
        Ok(false)
    );
    assert_eq!(
        browser.scroll_page_with_guard(Up, &cancel, &allow),
        Ok(true)
    );
    assert_eq!(
        fixture.requests.lock().unwrap().as_slice(),
        &["GET /scroll HTTP/1.1"]
    );

    browser
        .navigate(&format!("{}/second", fixture.origin))
        .unwrap();
    assert_eq!(
        browser.scroll_page_with_guard(Down, &cancel, &allow),
        Err(DriverError::Unsupported)
    );
    let mut read_only = open_page(&fixture, false);
    assert_eq!(
        read_only.scroll_page_with_guard(Down, &cancel, &allow),
        Err(DriverError::Unsupported)
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_page_scroll_rechecks_geometry_after_the_guard() {
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open_page(&fixture, true);
    let observed = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let button = observed
        .elements
        .iter()
        .find(|element| element.label == "Arm scroll fixture mutation")
        .unwrap();
    browser
        .click_observed_with_guard(&button.reference, &cancel, &|| true)
        .unwrap();
    let entered = AtomicBool::new(false);
    assert_eq!(
        browser.scroll_page_with_guard(Down, &cancel, &|| {
            entered.store(true, Ordering::Release);
            thread::sleep(Duration::from_millis(1800));
            true
        }),
        Err(DriverError::Stale)
    );
    assert!(entered.load(Ordering::Acquire));
    wait_for_text(&mut browser, "Scroll geometry changed");
    assert_eq!(
        browser.scroll_page_with_guard(Up, &cancel, &|| true),
        Ok(false)
    );
}
