//! macOS bindings. Everything here belongs to the main thread unless noted.
#![allow(clippy::not_unsafe_ptr_arg_deref)]
pub mod app;
pub mod ax;
pub mod broker;
pub mod capture;
pub mod cf;
pub mod input;
pub mod lifecycle;
pub mod quartz;
pub mod run;
pub mod runner;

/// The kernel start stamp of a process as `seconds:microseconds`.
pub fn process_start(pid: i32) -> Option<String> {
    let mut stamp = crate::process::ProcessStart {
        seconds: 0,
        microseconds: 0,
    };
    unsafe { crate::process::adl_mac_process_start(pid, &mut stamp) }
        .then(|| format!("{}:{}", stamp.seconds, stamp.microseconds))
}
