#![allow(clippy::missing_safety_doc)]
//! macOS Accessibility helper. Every contract rule lives in Rust. The modules
//! that talk to AppKit, ApplicationServices, Quartz or ScreenCaptureKit are
//! macOS-only; everything else is platform independent and unit-tested on any
//! Unix host.
#[cfg(target_os = "macos")]
pub mod apple_ax;
#[cfg(target_os = "macos")]
pub mod apple_capture;
#[cfg(target_os = "macos")]
pub mod apple_input;
#[cfg(target_os = "macos")]
pub mod apple_run_loop;
#[cfg(target_os = "macos")]
pub mod apple_workspace;
#[cfg(any(target_os = "macos", test))]
pub mod ax_quit;
pub mod cancellation;
pub mod capture;
#[cfg(any(target_os = "macos", test))]
pub mod capture_completion;
#[cfg(unix)]
pub mod input_lease;
pub mod input_plan;
pub mod input_safety;
pub mod lifecycle;
#[cfg(target_os = "macos")]
pub mod process;
pub mod request_contract;
pub mod response;
pub mod text_format;
pub mod semantic;
pub mod transport;

pub mod ax_decode;
pub mod dispatch;
pub mod capture_broker;
pub mod failure;
pub mod interactive_core;
pub mod labels;
pub mod lifecycle_core;
pub mod request;
pub mod rules;
pub mod semantic_guard;
pub mod semantic_node;
pub mod semantic_policy;
pub mod util;

#[cfg(target_os = "macos")]
pub mod mac;
