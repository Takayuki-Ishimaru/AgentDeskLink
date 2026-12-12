//! `adl-macos-ax-helper`: fixed semantic/lifecycle and opt-in image IPC. Background
//! paths never post input, activate applications, raise windows or set human focus.

#[cfg(target_os = "macos")]
fn main() {
    std::process::exit(adl_macos_core::mac::runner::run());
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("adl-macos-ax-helper runs on macOS only.");
    std::process::exit(2);
}
