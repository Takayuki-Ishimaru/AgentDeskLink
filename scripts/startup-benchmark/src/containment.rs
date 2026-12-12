#[cfg(not(target_os = "linux"))]
use std::io;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs,
        io::{self, Read},
        thread,
        time::{Duration, Instant},
    };

    pub fn prepare() -> io::Result<()> {
        // The standalone benchmark owns every child it creates. This takes effect
        // before starting any of them, including Chromium in its private group.
        // SAFETY: prctl takes an integer enable flag and no pointers for this option.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
            return Err(io::Error::last_os_error());
        }
        fs::read_dir("/proc/self/task")?;
        Ok(())
    }

    fn children() -> io::Result<Vec<libc::pid_t>> {
        let mut pids = Vec::new();
        for entry in fs::read_dir("/proc/self/task")? {
            let child_list = entry?.path().join("children");
            let file = match fs::File::open(child_list) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let mut text = String::new();
            file.take(16_385).read_to_string(&mut text)?;
            if text.len() > 16_384 {
                return Err(io::Error::other("too many descendants"));
            }
            for pid in text.split_ascii_whitespace() {
                let pid = pid.parse::<libc::pid_t>().map_err(io::Error::other)?;
                if pid <= 0 {
                    return Err(io::Error::other("invalid child identifier"));
                }
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    pub fn cleanup() -> (bool, bool) {
        let started = Instant::now();
        let force_after = started + Duration::from_millis(500);
        let deadline = started + Duration::from_secs(2);
        let mut forced = false;
        loop {
            if Instant::now() >= deadline {
                return (false, forced);
            }
            // SAFETY: This runs serially after the client's Child has been dropped.
            // The runner is the only waiter and has no unrelated children.
            let waited = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
            if waited > 0 {
                continue;
            }
            if waited == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return (error.raw_os_error() == Some(libc::ECHILD), forced);
            }
            if Instant::now() < force_after {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            let Ok(children) = children() else {
                return (false, forced);
            };
            for pid in children {
                // SAFETY: These are our direct, unreaped children. Their PIDs
                // cannot be reused while we hold the only wait path.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                forced = true;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{cleanup, prepare};

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn prepare() -> io::Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn prepare() -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(target_os = "linux"))]
pub fn cleanup() -> (bool, bool) {
    (true, false)
}
