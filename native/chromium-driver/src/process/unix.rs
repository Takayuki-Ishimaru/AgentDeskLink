use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, ChildStdin, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const GUARD_FLAG: &str = "--chromium-process-guard";
static GUARD_BINARY: OnceLock<PathBuf> = OnceLock::new();
static GUARD_CLEANUP_FAILED: AtomicBool = AtomicBool::new(false);

pub(crate) struct Child(Option<process::Child>, Option<ChildStdin>);

pub fn enable_guard(executable: PathBuf) -> io::Result<()> {
    if !executable.is_absolute() || !executable.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    GUARD_BINARY
        .set(executable)
        .map_err(|_| io::Error::other("process guard already configured"))
}

pub fn guard_cleanup_succeeded() -> bool {
    !GUARD_CLEANUP_FAILED.load(Ordering::Acquire)
}

pub fn run_guard(arguments: &[OsString]) -> io::Result<()> {
    let (executable, args) = arguments.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    let executable = Path::new(executable);
    if !executable.is_absolute() || args.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: The parent descriptor setup below passes these two pipe endpoints
    // exclusively to this executable mode. Close them on exec unless explicitly
    // duplicated to the browser's debugging pipe.
    unsafe {
        for fd in [3, 4] {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    let input = unsafe { File::from_raw_fd(3) };
    let output = unsafe { File::from_raw_fd(4) };
    let mut child = spawn_direct(executable, args.to_vec(), input, output)?;
    // Stdin is an exclusive lifetime pipe. It is empty and closes if the MCP
    // process exits abruptly. Our direct Child still owns the browser group.
    let result = io::stdin().lock().read(&mut [0_u8]);
    let cleaned = child.finish(Duration::ZERO);
    result?;
    if cleaned {
        Ok(())
    } else {
        Err(io::Error::other("browser cleanup did not finish"))
    }
}

pub(crate) fn pipe() -> io::Result<(File, File)> {
    let (reader, writer) = io::pipe()?;
    Ok((
        File::from(OwnedFd::from(reader)),
        File::from(OwnedFd::from(writer)),
    ))
}

pub(crate) fn spawn(
    executable: &Path,
    arguments: Vec<OsString>,
    input: File,
    output: File,
) -> io::Result<Child> {
    let Some(guardian) = GUARD_BINARY.get() else {
        return spawn_direct(executable, arguments, input, output);
    };
    let mut command = Command::new(guardian);
    command
        .arg(GUARD_FLAG)
        .arg(executable)
        .args(arguments)
        // Keep the guardian alive if a terminal signal stops the MCP group.
        .process_group(0)
        .env_clear()
        .envs(super::chromium_environment())
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::null());
    map_cdp_pipes(&mut command, &input, &output);
    let mut child = command.spawn()?;
    let lifetime = child.stdin.take().expect("piped guardian lifetime");
    Ok(Child(Some(child), Some(lifetime)))
}

fn spawn_direct(
    executable: &Path,
    arguments: Vec<OsString>,
    input: File,
    output: File,
) -> io::Result<Child> {
    let mut command = Command::new(executable);
    command
        .args(arguments)
        .process_group(0)
        .env_clear()
        .envs(super::chromium_environment())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    map_cdp_pipes(&mut command, &input, &output);
    command.spawn().map(|child| Child(Some(child), None))
}

fn map_cdp_pipes(command: &mut Command, input: &File, output: &File) {
    let from = input.as_raw_fd();
    let to = output.as_raw_fd();
    // SAFETY: The two owned pipe ends stay alive until spawn returns. The child callback
    // uses only async-signal-safe fd operations, and clears CLOEXEC on exactly fd 3/4.
    unsafe {
        command.pre_exec(move || {
            let read = libc::fcntl(from, libc::F_DUPFD_CLOEXEC, 5);
            if read < 0 {
                return Err(io::Error::last_os_error());
            }
            let write = libc::fcntl(to, libc::F_DUPFD_CLOEXEC, 5);
            if write < 0 {
                let error = io::Error::last_os_error();
                libc::close(read);
                return Err(error);
            }
            let result = if libc::dup2(read, 3) < 0 || libc::dup2(write, 4) < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            };
            libc::close(read);
            libc::close(write);
            result
        });
    }
}

impl Child {
    pub(crate) fn shutdown(&mut self, grace: Duration) {
        self.finish(grace);
    }

    fn finish(&mut self, grace: Duration) -> bool {
        let Some(mut child) = self.0.take() else {
            return true;
        };
        if !grace.is_zero() {
            std::thread::sleep(grace);
        }
        if let Some(lifetime) = self.1.take() {
            drop(lifetime);
            // Killing the guardian would discard its ownership of the browser
            // group. It has its own bounded cleanup interval after EOF.
            let clean = wait_for_exit(&mut child, Duration::from_millis(1_250))
                .is_some_and(|status| status.success());
            if !clean {
                GUARD_CLEANUP_FAILED.store(true, Ordering::Release);
            }
            return clean;
        }
        let pid = child.id() as libc::pid_t;
        // SAFETY: Inspect without reaping before signaling our private group. A
        // finished leader still reserves its PID until the subsequent try_wait.
        let signalled = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
            {
                libc::kill(-pid, libc::SIGKILL) == 0
                    || io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            } else {
                false
            }
        };
        let exited = wait_for_exit(&mut child, Duration::from_secs(1));
        signalled && exited.is_some()
    }
}

fn wait_for_exit(child: &mut process::Child, budget: Duration) -> Option<process::ExitStatus> {
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => return None,
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.shutdown(Duration::ZERO);
    }
}

#[cfg(test)]
mod tests {
    use super::{Child, pipe, spawn};
    use std::ffi::OsString;
    use std::fs::File;
    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::AsRawFd;
    use std::path::Path;
    use std::time::{Duration, Instant};

    const ECHO: &str = "IFS= read -r line <&3; printf '%s\n' \"$line\" >&4";
    // Keep the leader's stdout unchanged while a subshell signals readiness.
    const TREE: &str = "/bin/sleep 60 & (printf '%s\n' started >&4); wait";

    fn fixture(script: &str) -> (Child, BufReader<File>, File) {
        let (child_read, parent_write) = pipe().expect("input pipe");
        let (parent_read, child_write) = pipe().expect("output pipe");
        let child = spawn(
            Path::new("/bin/sh"),
            vec![OsString::from("-c"), OsString::from(script)],
            child_read,
            child_write,
        )
        .expect("spawn /bin/sh");
        (child, BufReader::new(parent_read), parent_write)
    }

    fn assert_nul_standard_streams(child: &Child) {
        let directory = Path::new("/proc").join(child.0.as_ref().expect("child").id().to_string());
        for number in ["0", "1", "2"] {
            let target = std::fs::read_link(directory.join("fd").join(number));
            // A fixture that already exited has no /proc entry left to inspect.
            if let Ok(target) = target {
                assert_eq!(target.to_string_lossy(), "/dev/null", "fd {number} is NUL");
            }
        }
    }

    fn poll_readable(reader: &mut File, timeout: i32) -> bool {
        let mut descriptor = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: One valid pollfd for a live descriptor.
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        assert!(ready >= 0, "poll the child pipe");
        ready == 1
    }

    fn read_line(reader: &mut BufReader<File>) -> String {
        let mut line = String::new();
        assert!(
            poll_readable(reader.get_mut(), 5_000),
            "no line arrived from the child"
        );
        assert!(
            reader.read_line(&mut line).expect("read a line") > 0,
            "the child closed fd 4"
        );
        line
    }

    fn assert_eof(reader: &mut BufReader<File>, grace: Duration) {
        let wait = i32::try_from(grace.as_millis()).unwrap_or(0);
        assert!(
            poll_readable(reader.get_mut(), wait),
            "fd 4 stayed open after the process tree exited"
        );
        let mut line = String::new();
        let read = reader.read_line(&mut line).expect("read after end of file");
        assert_eq!(read, 0, "unexpected data after end of file: {line:?}");
    }

    #[test]
    fn fd_3_input_and_fd_4_output_carry_exact_isolated_lines() {
        // Each fixture exits after one line, so both requests go out before either
        // reply is read: the pairs are live at the same time.
        let (mut first, mut first_read, mut first_write) = fixture(ECHO);
        let (mut second, mut second_read, mut second_write) = fixture(ECHO);
        first_write.write_all(b"adl-first\n").expect("write fd 3");
        first_write.flush().expect("flush fd 3");
        second_write.write_all(b"adl-second\n").expect("write fd 3");
        second_write.flush().expect("flush fd 3");
        assert_eq!(read_line(&mut first_read), "adl-first\n");
        assert_eq!(read_line(&mut second_read), "adl-second\n");
        drop(first_write);
        assert_eof(&mut first_read, Duration::from_secs(5));
        drop(second_write);
        assert_eof(&mut second_read, Duration::from_secs(5));
        first.shutdown(Duration::ZERO);
        second.shutdown(Duration::ZERO);
    }

    #[test]
    fn shutdown_kills_the_whole_process_group() {
        let (mut child, mut reader, _writer) = fixture(TREE);
        assert_eq!(read_line(&mut reader), "started\n");
        // The readiness message proves the leader passed exec.
        assert_nul_standard_streams(&child);
        assert!(
            !poll_readable(reader.get_mut(), 200),
            "the grandchild must hold fd 4 open"
        );
        let started = Instant::now();
        child.shutdown(Duration::ZERO);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown blocked"
        );
        assert_eof(&mut reader, Duration::from_secs(5));
    }
}
