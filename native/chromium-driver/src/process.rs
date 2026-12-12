use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub(crate) use platform::{Child, pipe};
#[cfg(unix)]
pub use unix::{enable_guard, guard_cleanup_succeeded, run_guard};

pub(crate) fn spawn(
    executable: &Path,
    arguments: Vec<OsString>,
    input: File,
    output: File,
) -> io::Result<Child> {
    platform::spawn(executable, arguments, input, output)
}

pub(crate) fn shutdown(child: &mut Child, grace: Duration) {
    child.shutdown(grace);
}

fn chromium_environment() -> impl Iterator<Item = (OsString, OsString)> {
    std::env::vars_os().filter(|(name, _)| {
        !name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("ADL_")
    })
}
