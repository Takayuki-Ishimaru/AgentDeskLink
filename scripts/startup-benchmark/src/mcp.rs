use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_FRAME: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug)]
pub enum Error {
    Deadline,
    Spawn,
    Protocol,
    Tool,
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Deadline => "E_TIMEOUT",
            Self::Spawn => "E_SPAWN_FAILED",
            Self::Protocol => "E_PROTOCOL",
            Self::Tool => "E_TOOL_FAILED",
        }
    }
}

pub struct Client {
    child: Child,
    input: Option<ChildStdin>,
    messages: Option<Receiver<Result<Value, Error>>>,
    output_eof: Arc<AtomicBool>,
    next_id: u64,
}

impl Client {
    pub fn start(executable: &Path, config: &Path, cwd: &Path) -> Result<Self, Error> {
        let mut command = Command::new(executable);
        command
            .env_clear()
            .env("PATH", "")
            .current_dir(cwd)
            .arg(if cfg!(unix) {
                "--benchmark-config"
            } else {
                "--config"
            })
            .arg(config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for name in [
            "SystemRoot",
            "SYSTEMDRIVE",
            "WINDIR",
            "TEMP",
            "TMP",
            "TMPDIR",
            "HOME",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "XDG_RUNTIME_DIR",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "DBUS_SESSION_BUS_ADDRESS",
            "CHROME_DEVEL_SANDBOX",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command.spawn().map_err(|_| Error::Spawn)?;
        let input = child.stdin.take();
        let output = child.stdout.take().expect("piped child output");
        let (sender, messages) = sync_channel(1);
        let output_eof = Arc::new(AtomicBool::new(false));
        let reader_eof = Arc::clone(&output_eof);
        thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                let message = read_frame(&mut reader);
                let finished = message.is_err();
                if sender.send(message).is_err() || finished {
                    break;
                }
            }
            // The Unix browser guard keeps this output open until it has reaped Chromium.
            if io::copy(&mut reader, &mut io::sink()).is_ok() {
                reader_eof.store(true, Ordering::Release);
            }
        });
        Ok(Self {
            child,
            input,
            messages: Some(messages),
            output_eof,
            next_id: 0,
        })
    }

    pub fn initialize(&mut self, deadline: Instant) -> Result<(), Error> {
        let result = self.rpc(
            "initialize",
            json!({
                "protocolVersion":"2025-11-25",
                "clientInfo":{"name":"adl-startup-benchmark","version":"1"},
                "capabilities":{},
            }),
            deadline,
        )?;
        if result["protocolVersion"] != "2025-11-25" || !result["capabilities"].is_object() {
            return Err(Error::Protocol);
        }
        self.send(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            deadline,
        )
    }

    pub fn tool(&mut self, name: &str, args: Value, deadline: Instant) -> Result<Value, Error> {
        let result = self.rpc(
            "tools/call",
            json!({"name":name,"arguments":args}),
            deadline,
        )?;
        if result["isError"] == true {
            return Err(Error::Tool);
        }
        let block = &result["content"][0];
        if block["type"] != "text" {
            return Err(Error::Protocol);
        }
        let text = block["text"].as_str().ok_or(Error::Protocol)?;
        let reply: Value = serde_json::from_str(text).map_err(|_| Error::Protocol)?;
        if reply["ok"] != true {
            return Err(Error::Tool);
        }
        Ok(reply)
    }

    fn rpc(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value, Error> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            deadline,
        )?;
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(Error::Deadline)?;
        let frame = self
            .messages
            .as_ref()
            .ok_or(Error::Protocol)?
            .recv_timeout(remaining)
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => Error::Deadline,
                RecvTimeoutError::Disconnected => Error::Protocol,
            })??;
        if frame["jsonrpc"] != "2.0" || frame["id"].as_u64() != Some(id) {
            return Err(Error::Protocol);
        }
        if frame.get("error").is_some() {
            return Err(Error::Tool);
        }
        frame
            .get("result")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or(Error::Protocol)
    }

    fn send(&mut self, message: &Value, deadline: Instant) -> Result<(), Error> {
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        let mut packet = serde_json::to_vec(message).map_err(|_| Error::Protocol)?;
        // The fixture and session ID keep each request below a pipe's capacity.
        if packet.len() > 1023 {
            return Err(Error::Protocol);
        }
        packet.push(b'\n');
        self.input
            .as_mut()
            .ok_or(Error::Protocol)?
            .write_all(&packet)
            .map_err(|_| Error::Protocol)
    }

    pub fn shutdown(mut self, deadline: Instant) -> bool {
        self.input.take();
        self.messages.take();
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) if self.output_eof.load(Ordering::Acquire) => {
                    return status.success();
                }
                Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => return false,
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.input.take();
        self.messages.take();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_)))
                && self.output_eof.load(Ordering::Acquire)
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn read_frame(reader: &mut impl BufRead) -> Result<Value, Error> {
    let mut line = Vec::new();
    let length = reader
        .take(MAX_FRAME + 1)
        .read_until(b'\n', &mut line)
        .map_err(|_| Error::Protocol)?;
    if length == 0 || length as u64 > MAX_FRAME || line.last() != Some(&b'\n') {
        return Err(Error::Protocol);
    }
    serde_json::from_slice(&line).map_err(|_| Error::Protocol)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_partial_oversized_and_malformed_frames() {
        for bytes in [
            b"{\"id\":1}".to_vec(),
            b"bad\n".to_vec(),
            vec![b' '; MAX_FRAME as usize + 2],
        ] {
            assert!(matches!(
                read_frame(&mut bytes.as_slice()),
                Err(Error::Protocol)
            ));
        }
        assert_eq!(
            read_frame(&mut b"{\"id\":1}\n".as_slice()).unwrap(),
            json!({"id":1})
        );
    }
}
