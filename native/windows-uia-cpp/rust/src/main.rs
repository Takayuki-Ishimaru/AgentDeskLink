//! AgentDeskLink Windows UI Automation helper: newline-delimited JSON server on
//! stdio. All behavior lives in the library; see README.md for the contract.

#[cfg(windows)]
fn main() {
    std::process::exit(adl_windows_uia_core::run_helper());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("adl-windows-uia-helper builds only for Windows");
    std::process::exit(2);
}
