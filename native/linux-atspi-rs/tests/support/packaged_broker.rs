use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const REQUEST_LIMIT: usize = 8192;

#[derive(Debug, Default, PartialEq, Eq)]
enum Status {
    #[default]
    Empty,
    Pending,
    Approved,
    Denied,
    Consumed,
}

impl Status {
    fn wire_name(&self) -> &str {
        match self {
            Self::Empty => panic!("approval request never arrived"),
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Consumed => "consumed",
        }
    }
}

#[derive(Default)]
struct State {
    ticket: Value,
    status: Status,
    consumed: usize,
}

pub struct Broker {
    pub origin: String,
    pub token: String,
    state: Arc<Mutex<State>>,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Broker {
    pub fn start(epoch: &str, application: &str, values: [&str; 2]) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        // A fixture credential scoped to this ephemeral loopback listener.
        let token = "T".repeat(43);
        let credential = format!("Bearer {token}");
        let epoch = epoch.to_owned();
        let application = application.to_owned();
        let values = values.map(str::to_owned);
        let state = Arc::new(Mutex::new(State::default()));
        let live = state.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match socket.accept() {
                    Ok((stream, _)) => {
                        serve(stream, &live, &credential, &epoch, &application, &values)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture broker accept: {error}"),
                }
            }
        });
        Self {
            origin,
            token,
            state,
            stopped,
            worker: Some(worker),
        }
    }

    pub fn decide(&self, request: &Value, approved: bool) {
        let mut state = self.state.lock().unwrap();
        assert_eq!(&state.ticket["request_id"], request);
        assert_eq!(state.status, Status::Pending);
        state.status = if approved {
            Status::Approved
        } else {
            Status::Denied
        };
    }

    pub fn verify_consumed(&self) {
        assert_eq!(self.state.lock().unwrap().consumed, 1);
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

fn serve(
    mut stream: TcpStream,
    state: &Mutex<State>,
    credential: &str,
    epoch: &str,
    application: &str,
    values: &[String; 2],
) {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut headers = String::new();
    {
        let mut bounded = (&mut reader).take(REQUEST_LIMIT as u64 + 1);
        loop {
            let start = headers.len();
            assert_ne!(
                bounded.read_line(&mut headers).unwrap(),
                0,
                "incomplete broker request"
            );
            assert!(headers.len() <= REQUEST_LIMIT);
            if &headers[start..] == "\r\n" {
                break;
            }
        }
    }
    let mut lines = headers.lines();
    let mut request = lines.next().unwrap().split_ascii_whitespace();
    let method = request.next().unwrap();
    let path = request.next().unwrap();
    assert_eq!(request.next(), Some("HTTP/1.1"));
    assert!(request.next().is_none());
    let mut authenticated = false;
    let mut length = None;
    for (name, content) in lines.filter_map(|line| line.split_once(':')) {
        if name.eq_ignore_ascii_case("authorization") {
            assert!(!authenticated, "duplicate approval authorization");
            assert_eq!(content.trim(), credential);
            authenticated = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            assert!(length.is_none(), "duplicate content length");
            length = Some(content.trim().parse::<usize>().unwrap());
        }
    }
    assert!(authenticated, "missing authorization on approval request");
    let length = length.unwrap_or(0);
    assert!(length <= REQUEST_LIMIT);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();

    let mut state = state.lock().unwrap();
    if method == "POST" {
        assert_eq!(path, "/v1/requests");
        let expected_value = match state.status {
            Status::Empty => &values[0],
            Status::Denied => &values[1],
            ref other => panic!("unexpected new approval after {other:?}"),
        };
        state.ticket = serde_json::from_slice(&body).unwrap();
        assert_eq!(state.ticket["control_epoch"], epoch);
        let summary = &state.ticket["summary"];
        assert_eq!(summary["surface"], "desktop");
        assert_eq!(summary["application"], application);
        assert_eq!(summary["action"], "fill");
        assert_eq!(summary["name"], "Name");
        assert_eq!(summary["value"]["preview"].as_str(), Some(expected_value.as_str()));
        state.status = Status::Pending;
    } else {
        let id = state.ticket["request_id"].as_str().unwrap();
        assert_eq!(path, format!("/v1/requests/{id}"));
        assert!(matches!(method, "GET" | "DELETE"));
        assert!(body.is_empty());
    }
    let consumed = method == "DELETE";
    if consumed {
        assert_eq!(state.status, Status::Approved);
        state.status = Status::Consumed;
        state.consumed += 1;
    }
    let response = json!({
        "v": 1,
        "request_id": state.ticket["request_id"],
        "binding": state.ticket["binding"],
        "expires_at": state.ticket["expires_at"],
        "status": state.status.wire_name(),
        "consumed_now": consumed,
    })
    .to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
}
