#![cfg(unix)]

use std::{
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[test]
fn closing_mcp_lifetime_stops_the_owned_browser_group() {
    let (read_input, _input) = io::pipe().unwrap();
    let (mut output, write_output) = io::pipe().unwrap();
    let input_fd = read_input.as_raw_fd();
    let output_fd = write_output.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentdesklink"));
    command
        .args([
            "--chromium-process-guard",
            "/bin/sh",
            "-c",
            "/bin/sleep 60 & printf ready >&4; wait",
        ])
        .stdin(Stdio::piped());
    // SAFETY: Both endpoints remain owned until the guardian starts. Copies at
    // fd >= 5 avoid clobbering either source while mapping the CDP endpoints.
    unsafe {
        command.pre_exec(move || {
            let read = libc::fcntl(input_fd, libc::F_DUPFD_CLOEXEC, 5);
            let write = libc::fcntl(output_fd, libc::F_DUPFD_CLOEXEC, 5);
            if read < 0 || write < 0 || libc::dup2(read, 3) < 0 || libc::dup2(write, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut guard = command.spawn().unwrap();
    drop(write_output);
    drop(read_input);
    let (started, startup) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut ready = [0; 5];
        output.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");
        started.send(()).unwrap();
        assert_eq!(
            output.read(&mut [0]).unwrap(),
            0,
            "owned group retained its pipe"
        );
    });
    let launched = startup.recv_timeout(Duration::from_secs(5));
    drop(guard.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = guard.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if Instant::now() >= deadline {
            let _ = guard.kill();
            let _ = guard.wait();
            panic!("guardian did not exit after lifetime EOF");
        }
        thread::sleep(Duration::from_millis(10));
    }
    launched.expect("browser fixture did not report startup");
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        reader.is_finished(),
        "a browser descendant held the CDP pipe"
    );
    reader.join().unwrap();
}
