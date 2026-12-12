//! Explicit runtime-only probe: one journalled key-down inside the synthetic
//! fixture. Never run by the non-input contract suite. The smoke runner kills
//! it and recovers the journal with `--release-input`.

#[cfg(target_os = "macos")]
fn probe() -> adl_macos_core::failure::Outcome<()> {
    use adl_macos_core::failure::fail;
    use adl_macos_core::interactive_core::{require_input_idle, NativeInputLease};
    use adl_macos_core::mac::{app, quartz, run};

    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let fixture = app::frontmost_application().and_then(|app| app.bundle_identifier());
    if arguments != ["--key0-down"] || fixture.as_deref() != Some("local.agentdesklink.fixture") {
        return Err(fail("E_INTERFERENCE_RISK"));
    }
    require_input_idle(quartz::button_down, quartz::key_down)?;
    let lease = NativeInputLease::new(None, false)?;
    if !quartz::can_post() {
        return Err(fail("E_BACKEND_UNAVAILABLE"));
    }
    let source = quartz::EventSource::new().ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
    let down = quartz::Event::key(&source, 0, true).ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
    lease.mark(NativeInputLease::KEY0)?;
    down.set_flags(0);
    // Tagged like every helper post; the tag only identifies this process' event.
    if !down.post_tagged(1) {
        return Err(fail("E_INTERNAL"));
    }
    println!("{{\"owned_key0_down\":true}}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    // Keep the lease (and the held key) until the runner kills this process.
    loop {
        run::wait(1.0);
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::hint::black_box(&lease);
    }
}

#[cfg(target_os = "macos")]
fn main() {
    unsafe { libc::alarm(20) };
    if probe().is_err() {
        eprintln!("Recovery probe unavailable.");
        std::process::exit(2);
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("adl-macos-recovery-probe runs on macOS only.");
    std::process::exit(2);
}
