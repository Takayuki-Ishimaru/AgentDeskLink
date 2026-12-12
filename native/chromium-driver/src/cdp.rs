use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{DriverError as Error, Result, check};

const LIMIT: usize = 8 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(40);
/// How long a command may wait for room in the outgoing queue, and how many browser messages may
/// pile up meanwhile.
const SEND_WAIT: Duration = Duration::from_secs(5);
const MAX_STASH: usize = 4096;

pub(crate) struct Cdp {
    send: SyncSender<Vec<u8>>,
    receive: Receiver<Result<Value>>,
    /// Browser messages taken off the pipe while a command waited for room in the outgoing queue.
    stash: VecDeque<Result<Value>>,
    next: u64,
}

impl Cdp {
    pub(crate) fn new(read: File, mut write: File) -> Result<Self> {
        let (send, outgoing) = mpsc::sync_channel::<Vec<u8>>(4);
        let (incoming, receive) = mpsc::sync_channel(4);
        std::thread::Builder::new()
            .name("chromium-cdp-out".into())
            .spawn(move || {
                for packet in outgoing {
                    if write.write_all(&packet).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| Error::Transport)?;
        std::thread::Builder::new()
            .name("chromium-cdp-in".into())
            .spawn(move || {
                let mut reader = BufReader::new(read);
                loop {
                    let record = read_frame(&mut reader);
                    let failed = record.is_err();
                    if incoming.send(record).is_err() || failed {
                        break;
                    }
                }
            })
            .map_err(|_| Error::Transport)?;
        Ok(Self {
            send,
            receive,
            stash: VecDeque::new(),
            next: 0,
        })
    }

    pub(crate) fn send(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<u64> {
        self.next += 1;
        let mut packet = json!({ "id": self.next, "method": method, "params": params });
        if let Some(session) = session {
            packet["sessionId"] = json!(session);
        }
        let mut bytes = serde_json::to_vec(&packet).map_err(|_| Error::Transport)?;
        if bytes.len() >= LIMIT {
            return Err(Error::Limit);
        }
        bytes.push(0);
        self.enqueue(bytes)?;
        Ok(self.next)
    }

    /// A full outgoing queue is back-pressure, not a failure: the browser may be blocked writing
    /// events that nobody reads while a burst of commands (one refusal per paused request) waits
    /// for it. Keep its output flowing into the stash and retry for a bounded time.
    pub(crate) fn enqueue(&mut self, mut bytes: Vec<u8>) -> Result<()> {
        let start = Instant::now();
        loop {
            match self.send.try_send(bytes) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Disconnected(_)) => return Err(Error::Transport),
                Err(mpsc::TrySendError::Full(back)) => bytes = back,
            }
            if start.elapsed() >= SEND_WAIT {
                return Err(Error::Transport);
            }
            while let Ok(message) = self.receive.try_recv() {
                if self.stash.len() >= MAX_STASH {
                    return Err(Error::Limit);
                }
                self.stash.push_back(message);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub(crate) fn receive(&mut self, until: Instant, cancel: &AtomicBool) -> Result<Value> {
        loop {
            check(until, cancel)?;
            if let Some(message) = self.stash.pop_front() {
                return message;
            }
            let wait = POLL.min(until.saturating_duration_since(Instant::now()));
            match self.receive.recv_timeout(wait) {
                Ok(message) => return message,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Browser),
            }
        }
    }

    pub(crate) fn command(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        check(until, cancel)?;
        let id = self.send(method, params, session)?;
        loop {
            let message = self.receive(until, cancel)?;
            if message["id"].as_u64() == Some(id) {
                return result(message);
            }
            if message["method"] == "Fetch.requestPaused" {
                self.deny(&message)?;
            }
        }
    }

    pub(crate) fn deny(&mut self, event: &Value) -> Result<()> {
        let session = event["sessionId"].as_str().ok_or(Error::Browser)?;
        let id = event["params"]["requestId"]
            .as_str()
            .ok_or(Error::Browser)?;
        self.deny_request(session, id)
    }

    pub(crate) fn deny_request(&mut self, session: &str, id: &str) -> Result<()> {
        self.send(
            "Fetch.failRequest",
            json!({"requestId":id,"errorReason":"BlockedByClient"}),
            Some(session),
        )?;
        Ok(())
    }
}

fn read_frame(reader: &mut impl BufRead) -> Result<Value> {
    let mut output = Vec::new();
    loop {
        let bytes = reader.fill_buf().map_err(|_| Error::Transport)?;
        if bytes.is_empty() {
            return Err(Error::Browser);
        }
        let separator = bytes.iter().position(|byte| *byte == 0);
        let count = separator.unwrap_or(bytes.len());
        if output.len() + count > LIMIT {
            return Err(Error::Limit);
        }
        output.extend_from_slice(&bytes[..count]);
        reader.consume(count + usize::from(separator.is_some()));
        if separator.is_some() {
            return serde_json::from_slice(&output).map_err(|_| Error::Transport);
        }
    }
}

pub(crate) fn result(mut reply: Value) -> Result<Value> {
    let data = reply["result"].take();
    if reply.get("error").is_some() || !data.is_object() {
        return Err(Error::Browser);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_outgoing_queue_keeps_reading_the_browser_instead_of_failing() {
        // The "browser" reads its input only after everything it wants to say has been read.
        let (send, outgoing) = mpsc::sync_channel::<Vec<u8>>(1);
        let (incoming, receive) = mpsc::sync_channel::<Result<Value>>(1);
        let producer = std::thread::spawn(move || {
            for index in 0..20 {
                incoming.send(Ok(json!({"method":"event","params":{"index":index}}))).unwrap();
            }
        });
        let consumer = std::thread::spawn(move || {
            producer.join().unwrap();
            outgoing.iter().count()
        });
        let mut cdp = Cdp {
            send,
            receive,
            stash: VecDeque::new(),
            next: 0,
        };
        let cancel = AtomicBool::new(false);
        for _ in 0..8 {
            cdp.send("Fetch.failRequest", json!({}), Some("s")).unwrap();
        }
        let until = Instant::now() + Duration::from_secs(2);
        for index in 0..20 {
            assert_eq!(cdp.receive(until, &cancel).unwrap()["params"]["index"], index);
        }
        drop(cdp);
        assert_eq!(consumer.join().unwrap(), 8);
    }

    #[test]
    fn stdin_stdout_use_nul_framing_and_a_message_limit() {
        let mut input = BufReader::with_capacity(5, &b"{\"id\":1}\0{\"method\":\"test\"}\0"[..]);
        assert_eq!(read_frame(&mut input).unwrap()["id"], 1);
        assert_eq!(read_frame(&mut input).unwrap()["method"], "test");
        assert_eq!(read_frame(&mut input).unwrap_err(), Error::Browser);
        let oversized = vec![b' '; LIMIT + 1];
        assert_eq!(
            read_frame(&mut oversized.as_slice()).unwrap_err(),
            Error::Limit
        );
    }
}
