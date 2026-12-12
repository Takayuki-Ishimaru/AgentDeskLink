//! Wire format of the extension host protocol (`docs/EXTENSION_HOST_PROTOCOL.md`).
//!
//! This file knows nothing about VS Code or the sidecar's state. It frames
//! lines, classifies messages, encodes replies and owns the bounded send queue
//! with its coalescing rules. Everything here is pure or lock-local, so it is
//! tested without a process.

use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    fmt,
    io::{self, BufRead},
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
};

/// Protocol version. `initialize` must carry exactly this integer.
pub const PROTOCOL: u64 = 1;
/// Longest accepted line in bytes, not counting the terminating LF.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Request ids are integers in `1..=MAX_ID` (below 2^53).
pub const MAX_ID: u64 = (1 << 53) - 1;
/// Messages the sidecar may hold unsent before the connection fails.
pub const SEND_QUEUE_CAPACITY: usize = 256;
/// Longest `log` line in bytes; longer text is cut at a character boundary.
pub const MAX_LOG_BYTES: usize = 8 * 1024;
/// Largest accepted `panel.message` payload (its JSON encoding) in bytes.
pub const MAX_PANEL_MESSAGE_BYTES: usize = 256 * 1024;
/// Requests from the shim the sidecar keeps in flight; further ones get `busy`.
pub const MAX_INFLIGHT: usize = 64;

pub const CANCEL_METHOD: &str = "$/cancel";

/// Error codes of the protocol. The set is open: a receiver treats an unknown
/// code as a plain failure.
pub mod code {
    pub const CANCELLED: &str = "cancelled";
    pub const UNKNOWN_METHOD: &str = "unknown_method";
    pub const INVALID_PARAMS: &str = "invalid_params";
    pub const INTERNAL: &str = "internal";
    pub const TIMEOUT: &str = "timeout";
    pub const CLOSED: &str = "closed";
    pub const TOO_LARGE: &str = "too_large";
    pub const BUSY: &str = "busy";
    pub const PROTOCOL_MISMATCH: &str = "protocol_mismatch";
    pub const UNAVAILABLE: &str = "unavailable";
    pub const REJECTED: &str = "rejected";
    pub const FAILED: &str = "failed";
}

/// The `error` member of a response. `message` is user-facing (Japanese and
/// English) and never carries secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

impl RpcError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
    pub fn cancelled() -> Self {
        Self::new(code::CANCELLED, "取り消されました / Cancelled")
    }
    pub fn closed() -> Self {
        Self::new(
            code::CLOSED,
            "VS Code との接続が閉じました / The connection to VS Code closed",
        )
    }
    pub fn timeout() -> Self {
        Self::new(
            code::TIMEOUT,
            "VS Code が時間内に応答しませんでした / VS Code did not answer in time",
        )
    }
    pub fn internal() -> Self {
        Self::new(
            code::INTERNAL,
            "内部エラーが発生しました / An internal error occurred",
        )
    }
    pub fn unknown_method() -> Self {
        Self::new(
            code::UNKNOWN_METHOD,
            "未対応の要求です / This request is not supported",
        )
    }
    pub fn invalid_params() -> Self {
        Self::new(
            code::INVALID_PARAMS,
            "要求の形式が正しくありません / The request is malformed",
        )
    }
    pub fn too_large() -> Self {
        Self::new(
            code::TOO_LARGE,
            "メッセージが大きすぎます / The message is too large",
        )
    }
    pub fn busy() -> Self {
        Self::new(
            code::BUSY,
            "処理中の要求が多すぎます / Too many requests are in progress",
        )
    }
    pub fn unavailable() -> Self {
        Self::new(
            code::UNAVAILABLE,
            "この機能は利用できません / This feature is not available",
        )
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(code::FAILED, message)
    }
    #[cfg(test)]
    pub fn is(&self, code: &str) -> bool {
        self.code == code
    }
    pub fn to_json(&self) -> Value {
        json!({"code": self.code, "message": self.message})
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

/// Why a connection cannot continue. Every variant ends the sidecar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// A line exceeded [`MAX_LINE_BYTES`].
    TooLong,
    /// The line is not one valid message.
    Malformed(&'static str),
    /// Reading failed.
    Io,
}

impl WireError {
    pub fn describe(self) -> &'static str {
        match self {
            Self::TooLong => "extension host line exceeds 1 MiB",
            Self::Malformed(_) => "malformed extension host message",
            Self::Io => "extension host input failed",
        }
    }
    pub fn detail(self) -> &'static str {
        match self {
            Self::Malformed(detail) => detail,
            other => other.describe(),
        }
    }
}

/// Reads one LF-terminated line into `line` (without the LF). Returns
/// `Ok(false)` at end of input; bytes after the last LF are discarded because
/// a message only exists once its line is complete.
pub fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool, WireError> {
    line.clear();
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(WireError::Io),
        };
        if available.is_empty() {
            return Ok(false);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(available.len());
        if line.len() + take > MAX_LINE_BYTES {
            return Err(WireError::TooLong);
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(true);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    Request {
        id: u64,
        method: String,
        params: Value,
    },
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
    Notification {
        method: String,
        params: Value,
    },
}

fn parse_id(value: &Value) -> Result<u64, WireError> {
    // `as_u64` is `None` for negative numbers, fractions and exponents, so
    // only a plain integer literal is an id.
    match value.as_u64() {
        Some(id) if (1..=MAX_ID).contains(&id) => Ok(id),
        _ => Err(WireError::Malformed("id is not an integer in 1..2^53")),
    }
}

/// Classifies one line. A missing `params` reads as `null`; handlers decide
/// whether that is acceptable for their method.
pub fn parse(line: &[u8]) -> Result<Incoming, WireError> {
    let text = std::str::from_utf8(line).map_err(|_| WireError::Malformed("not UTF-8"))?;
    let value: Value = serde_json::from_str(text).map_err(|_| WireError::Malformed("not JSON"))?;
    let Value::Object(mut message) = value else {
        return Err(WireError::Malformed("not an object"));
    };
    let id = message.get("id").map(parse_id).transpose()?;
    let has_result = message.contains_key("result");
    let has_error = message.contains_key("error");
    if let Some(method) = message.remove("method") {
        let Value::String(method) = method else {
            return Err(WireError::Malformed("method is not a string"));
        };
        if method.is_empty() || has_result || has_error {
            return Err(WireError::Malformed("request carries a result"));
        }
        let params = message.remove("params").unwrap_or(Value::Null);
        return Ok(match id {
            Some(id) => Incoming::Request { id, method, params },
            None => Incoming::Notification { method, params },
        });
    }
    let id = id.ok_or(WireError::Malformed("neither method nor id"))?;
    let result = match (has_result, has_error) {
        (true, false) => Ok(message.remove("result").unwrap_or(Value::Null)),
        (false, true) => {
            let error = message.remove("error").unwrap_or(Value::Null);
            match (error["code"].as_str(), error["message"].as_str()) {
                (Some(code), Some(text)) if !code.is_empty() => Err(RpcError::new(code, text)),
                _ => return Err(WireError::Malformed("error lacks code or message")),
            }
        }
        _ => {
            return Err(WireError::Malformed(
                "response needs exactly one of result and error",
            ));
        }
    };
    Ok(Incoming::Response { id, result })
}

fn line(value: &Value) -> Vec<u8> {
    // `serde_json` escapes every control character, so the only LF is ours.
    let mut bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
    bytes.push(b'\n');
    bytes
}

/// A line is sendable when the receiver's [`read_line`] accepts it.
pub fn fits(line: &[u8]) -> bool {
    line.len() <= MAX_LINE_BYTES + 1
}

pub fn encode_request(id: u64, method: &str, params: &Value) -> Vec<u8> {
    line(&json!({"id": id, "method": method, "params": params}))
}

pub fn encode_notification(method: &str, params: &Value) -> Vec<u8> {
    line(&json!({"method": method, "params": params}))
}

/// Encodes a response. One that would exceed the line limit is replaced by a
/// `too_large` error so that the requester always gets exactly one answer.
pub fn encode_response(id: u64, result: &Result<Value, RpcError>) -> Vec<u8> {
    let encoded = line(&match result {
        Ok(value) => json!({"id": id, "result": value}),
        Err(error) => json!({"id": id, "error": error.to_json()}),
    });
    if fits(&encoded) {
        encoded
    } else {
        line(&json!({"id": id, "error": RpcError::too_large().to_json()}))
    }
}

/// Cuts `text` to at most `limit` bytes at a character boundary.
pub fn truncate(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What the queue may do with a message when the shim is slow.
pub enum Outgoing {
    /// Requests, responses and ordinary notifications: never dropped.
    Line(Vec<u8>),
    /// `panel.post`: only the newest unsent one is kept.
    PanelPost(Vec<u8>),
    /// `mcp.changed`: has no parameters, so one unsent copy is enough.
    McpChanged,
    /// `log`: the oldest unsent lines are dropped first and counted.
    Log { level: &'static str, text: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum PushError {
    /// The queue was closed; the message is discarded.
    Closed,
    /// A message that must not be dropped found the queue full.
    Overflow,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueStats {
    pub queued: usize,
    pub coalesced: u64,
    pub dropped_logs: u64,
}

enum Item {
    Line(Vec<u8>),
    PanelPost(Vec<u8>),
    McpChanged,
    Log { level: &'static str, text: String },
}

struct QueueState {
    items: VecDeque<Item>,
    /// Log lines dropped since the last `log` that was handed to the writer.
    unreported_logs: u64,
    stats: QueueStats,
    closed: bool,
}

/// Bounded queue between the sidecar's threads and the single writer thread.
/// Pushing never blocks, so a thread that holds the state lock or the reader
/// thread can always enqueue.
pub struct SendQueue {
    capacity: usize,
    state: Mutex<QueueState>,
    ready: Condvar,
}

impl SendQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(QueueState {
                items: VecDeque::new(),
                unreported_logs: 0,
                stats: QueueStats::default(),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, message: Outgoing) -> Result<(), PushError> {
        let mut state = self.lock();
        if state.closed {
            return Err(PushError::Closed);
        }
        // Coalescing removes the older copy and appends the new one, so the
        // newest state still arrives after everything queued before it.
        let duplicate = match &message {
            Outgoing::PanelPost(_) => state
                .items
                .iter()
                .position(|item| matches!(item, Item::PanelPost(_))),
            Outgoing::McpChanged => state
                .items
                .iter()
                .position(|item| matches!(item, Item::McpChanged)),
            _ => None,
        };
        if let Some(index) = duplicate {
            state.items.remove(index);
            state.stats.coalesced += 1;
        }
        if state.items.len() >= self.capacity {
            let oldest_log = state
                .items
                .iter()
                .position(|item| matches!(item, Item::Log { .. }));
            match (oldest_log, &message) {
                (Some(index), _) => {
                    state.items.remove(index);
                    state.unreported_logs += 1;
                    state.stats.dropped_logs += 1;
                }
                (None, Outgoing::Log { .. }) => {
                    state.unreported_logs += 1;
                    state.stats.dropped_logs += 1;
                    return Ok(());
                }
                (None, _) => return Err(PushError::Overflow),
            }
        }
        state.items.push_back(match message {
            Outgoing::Line(line) => Item::Line(line),
            Outgoing::PanelPost(line) => Item::PanelPost(line),
            Outgoing::McpChanged => Item::McpChanged,
            Outgoing::Log { level, text } => Item::Log { level, text },
        });
        state.stats.queued = state.items.len();
        drop(state);
        self.ready.notify_one();
        Ok(())
    }

    /// Blocks until a line is available. Returns `None` once the queue is
    /// closed and everything queued before the close has been taken.
    pub fn pop(&self) -> Option<Vec<u8>> {
        let mut state = self.lock();
        loop {
            if let Some(item) = state.items.pop_front() {
                state.stats.queued = state.items.len();
                return Some(match item {
                    Item::Line(line) | Item::PanelPost(line) => line,
                    Item::McpChanged => encode_notification("mcp.changed", &json!({})),
                    Item::Log { level, text } => {
                        let mut params = Map::new();
                        params.insert("level".into(), level.into());
                        params.insert("text".into(), text.into());
                        if state.unreported_logs > 0 {
                            params.insert("dropped".into(), state.unreported_logs.into());
                            state.unreported_logs = 0;
                        }
                        encode_notification("log", &Value::Object(params))
                    }
                });
            }
            if state.closed {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Stops accepting messages. Lines already queued are still delivered.
    pub fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
    }

    #[cfg(test)]
    pub fn stats(&self) -> QueueStats {
        self.lock().stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::BufReader, sync::Arc, thread, time::Duration};

    fn read_all(input: &[u8]) -> Result<Vec<Vec<u8>>, WireError> {
        // A tiny buffer makes every line span several `fill_buf` calls.
        let mut reader = BufReader::with_capacity(7, input);
        let mut lines = Vec::new();
        let mut line = Vec::new();
        while read_line(&mut reader, &mut line)? {
            lines.push(line.clone());
        }
        Ok(lines)
    }

    fn pop_json(queue: &SendQueue) -> Value {
        serde_json::from_slice(&queue.pop().unwrap()).unwrap()
    }

    #[test]
    fn lines_are_split_on_lf_and_a_partial_tail_is_discarded() {
        assert_eq!(
            read_all(b"{\"a\":1}\n\n{\"b\":2}\r\ntail").unwrap(),
            vec![b"{\"a\":1}".to_vec(), Vec::new(), b"{\"b\":2}\r".to_vec()]
        );
        assert!(read_all(b"").unwrap().is_empty());
    }

    #[test]
    fn a_line_of_exactly_one_mebibyte_is_accepted_and_one_more_byte_fails() {
        let mut exact = vec![b'x'; MAX_LINE_BYTES];
        exact.push(b'\n');
        assert_eq!(read_all(&exact).unwrap()[0].len(), MAX_LINE_BYTES);
        let mut over = vec![b'x'; MAX_LINE_BYTES + 1];
        assert_eq!(read_all(&over), Err(WireError::TooLong));
        over.push(b'\n');
        assert_eq!(read_all(&over), Err(WireError::TooLong));
    }

    #[test]
    fn requests_notifications_and_responses_are_classified() {
        assert_eq!(
            parse(br#"{"id":1,"method":"initialize","params":{"protocol":1}}"#),
            Ok(Incoming::Request {
                id: 1,
                method: "initialize".into(),
                params: json!({"protocol": 1})
            })
        );
        assert_eq!(
            parse(br#"{"method":"panel.closed"}"#),
            Ok(Incoming::Notification {
                method: "panel.closed".into(),
                params: Value::Null
            })
        );
        assert_eq!(
            parse(br#"{"id":9007199254740991,"result":null}"#),
            Ok(Incoming::Response {
                id: MAX_ID,
                result: Ok(Value::Null)
            })
        );
        assert_eq!(
            parse(br#"{"id":2,"error":{"code":"cancelled","message":"m"}}"#),
            Ok(Incoming::Response {
                id: 2,
                result: Err(RpcError::new("cancelled", "m"))
            })
        );
    }

    #[test]
    fn malformed_messages_are_rejected() {
        for line in [
            &b"\xff"[..],
            b"",
            b"{",
            b"[]",
            b"1",
            br#"{}"#,
            br#"{"id":0,"method":"m"}"#,
            br#"{"id":-1,"method":"m"}"#,
            br#"{"id":1.5,"method":"m"}"#,
            br#"{"id":1e2,"method":"m"}"#,
            br#"{"id":"1","method":"m"}"#,
            br#"{"id":null,"method":"m"}"#,
            br#"{"id":9007199254740992,"method":"m"}"#,
            br#"{"id":1,"method":7}"#,
            br#"{"id":1,"method":""}"#,
            br#"{"id":1,"method":"m","result":1}"#,
            br#"{"id":1}"#,
            br#"{"id":1,"result":1,"error":{"code":"c","message":"m"}}"#,
            br#"{"id":1,"error":"boom"}"#,
            br#"{"id":1,"error":{"code":"","message":"m"}}"#,
            br#"{"id":1,"error":{"code":"c"}}"#,
            br#"{"result":1}"#,
            br#"{"id":1,"method":"m"} {"id":2,"method":"m"}"#,
        ] {
            assert!(
                matches!(parse(line), Err(WireError::Malformed(_))),
                "{}",
                String::from_utf8_lossy(line)
            );
        }
    }

    #[test]
    fn encoded_messages_round_trip_on_one_line() {
        let request = encode_request(3, "ui.message", &json!({"text": "a\nb\u{2028}"}));
        assert_eq!(request.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(
            parse(&request[..request.len() - 1]),
            Ok(Incoming::Request {
                id: 3,
                method: "ui.message".into(),
                params: json!({"text": "a\nb\u{2028}"})
            })
        );
        let response = encode_response(3, &Err(RpcError::cancelled()));
        assert!(matches!(
            parse(&response[..response.len() - 1]),
            Ok(Incoming::Response { id: 3, result: Err(error) }) if error.is(code::CANCELLED)
        ));
        let notification = encode_notification("mcp.changed", &json!({}));
        assert!(matches!(
            parse(&notification[..notification.len() - 1]),
            Ok(Incoming::Notification { .. })
        ));
    }

    #[test]
    fn an_oversized_response_becomes_a_too_large_error() {
        let response = encode_response(4, &Ok(Value::String("x".repeat(MAX_LINE_BYTES))));
        assert!(fits(&response));
        assert!(matches!(
            parse(&response[..response.len() - 1]),
            Ok(Incoming::Response { id: 4, result: Err(error) }) if error.is(code::TOO_LARGE)
        ));
    }

    #[test]
    fn truncation_respects_character_boundaries() {
        assert_eq!(truncate("abc", 8), "abc");
        assert_eq!(truncate("あいう", 4), "あ");
        assert_eq!(truncate("あいう", 2), "");
    }

    #[test]
    fn panel_posts_coalesce_to_the_newest_and_keep_their_place_after_older_messages() {
        let queue = SendQueue::new(8);
        queue
            .push(Outgoing::PanelPost(encode_notification(
                "panel.post",
                &json!({"n": 1}),
            )))
            .unwrap();
        queue
            .push(Outgoing::Line(encode_response(1, &Ok(json!(1)))))
            .unwrap();
        queue
            .push(Outgoing::PanelPost(encode_notification(
                "panel.post",
                &json!({"n": 2}),
            )))
            .unwrap();
        queue
            .push(Outgoing::PanelPost(encode_notification(
                "panel.post",
                &json!({"n": 3}),
            )))
            .unwrap();
        assert_eq!(queue.stats().coalesced, 2);
        assert_eq!(pop_json(&queue)["id"], 1);
        assert_eq!(pop_json(&queue)["params"]["n"], 3);
        assert_eq!(queue.stats().queued, 0);
    }

    #[test]
    fn mcp_changed_is_queued_once() {
        let queue = SendQueue::new(8);
        for _ in 0..5 {
            queue.push(Outgoing::McpChanged).unwrap();
        }
        assert_eq!(queue.stats().queued, 1);
        assert_eq!(
            pop_json(&queue),
            json!({"method": "mcp.changed", "params": {}})
        );
        queue.push(Outgoing::McpChanged).unwrap();
        assert_eq!(
            queue.stats().queued,
            1,
            "a sent notification does not suppress the next"
        );
    }

    #[test]
    fn a_full_queue_drops_the_oldest_log_lines_and_reports_the_count() {
        let queue = SendQueue::new(3);
        for index in 0..6 {
            queue
                .push(Outgoing::Log {
                    level: "info",
                    text: format!("line {index}"),
                })
                .unwrap();
        }
        assert_eq!(queue.stats().dropped_logs, 3);
        let first = pop_json(&queue);
        assert_eq!(
            first["params"],
            json!({"level": "info", "text": "line 3", "dropped": 3})
        );
        assert_eq!(
            pop_json(&queue)["params"],
            json!({"level": "info", "text": "line 4"})
        );
    }

    #[test]
    fn a_full_queue_sacrifices_a_log_line_for_a_message_that_must_arrive() {
        let queue = SendQueue::new(2);
        queue
            .push(Outgoing::Log {
                level: "info",
                text: "old".into(),
            })
            .unwrap();
        queue
            .push(Outgoing::Line(encode_response(1, &Ok(json!(1)))))
            .unwrap();
        queue
            .push(Outgoing::Line(encode_response(2, &Ok(json!(2)))))
            .unwrap();
        assert_eq!(pop_json(&queue)["id"], 1);
        assert_eq!(pop_json(&queue)["id"], 2);
        // The loss is reported by the next log line that is sent.
        queue
            .push(Outgoing::Log {
                level: "warn",
                text: "new".into(),
            })
            .unwrap();
        assert_eq!(pop_json(&queue)["params"]["dropped"], 1);
    }

    #[test]
    fn a_full_queue_of_undroppable_messages_overflows() {
        let queue = SendQueue::new(2);
        queue.push(Outgoing::Line(b"1\n".to_vec())).unwrap();
        queue.push(Outgoing::McpChanged).unwrap();
        assert_eq!(
            queue.push(Outgoing::Line(b"2\n".to_vec())),
            Err(PushError::Overflow)
        );
        assert_eq!(
            queue.push(Outgoing::PanelPost(b"3\n".to_vec())),
            Err(PushError::Overflow)
        );
        // A duplicate replaces its older copy, and a log line is dropped, so
        // neither overflows.
        assert_eq!(queue.push(Outgoing::McpChanged), Ok(()));
        assert_eq!(
            queue.push(Outgoing::Log {
                level: "info",
                text: "x".into()
            }),
            Ok(())
        );
        assert_eq!(queue.stats().dropped_logs, 1);
        assert_eq!(queue.stats().queued, 2);
    }

    #[test]
    fn close_delivers_what_was_queued_and_then_ends_a_waiting_writer() {
        let queue = Arc::new(SendQueue::new(4));
        queue.push(Outgoing::Line(b"last\n".to_vec())).unwrap();
        queue.close();
        assert_eq!(queue.push(Outgoing::McpChanged), Err(PushError::Closed));
        assert_eq!(queue.pop(), Some(b"last\n".to_vec()));
        assert_eq!(queue.pop(), None);

        let queue = Arc::new(SendQueue::new(4));
        let writer = {
            let queue = Arc::clone(&queue);
            thread::spawn(move || queue.pop())
        };
        thread::sleep(Duration::from_millis(50));
        queue.close();
        assert_eq!(writer.join().unwrap(), None);
    }
}
