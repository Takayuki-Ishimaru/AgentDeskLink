//! `adl-acceptance demo-server`: a loopback-only page for semantic browser verification.

use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

pub const PAGE: &str = include_str!("../../../examples/demo.html");
pub const DEFAULT_PORT: u16 = 4173;

fn respond(mut stream: TcpStream) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut data = Vec::new();
    let mut chunk = [0u8; 2048];
    while !data.windows(4).any(|w| w == b"\r\n\r\n") && data.len() < 16 * 1024 {
        let left = deadline.checked_duration_since(Instant::now()).ok_or(io::ErrorKind::TimedOut)?;
        stream.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        data.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&data);
    let response = if head.starts_with("GET ") {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{PAGE}",
            PAGE.len()
        )
    } else {
        "HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
    };
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(response.as_bytes())
}

/// Bind and serve forever; port 0 picks a free port. `on_ready` receives the bound address.
pub fn serve(port: u16, on_ready: impl FnOnce(&str)) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    on_ready(&format!("http://{}", listener.local_addr()?));
    for stream in listener.incoming().flatten() {
        thread::spawn(move || {
            let _ = respond(stream);
        });
    }
    Ok(())
}
