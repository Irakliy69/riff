//! The few HTTP requests the pairing page and the extension are allowed to make.

use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use httparse::{EMPTY_HEADER, Header, Request, Status};
use tungstenite::handshake::derive_accept_key;

use crate::Assets;

pub const PAGE: &str = "/riff/connect";
pub const SOCKET_PREFIX: &str = "/riff/socket/";

/// Browsers attach cookies of other `127.0.0.1` apps, so leave room for them. They are
/// never looked at.
const MAX_HEAD: usize = 32 * 1024;
const MAX_HEADERS: usize = 64;
/// Browsers open spare connections; beyond this many, new ones wait in the backlog.
const MAX_CONNECTIONS: usize = 16;

const POLICY: &str = "Content-Security-Policy: default-src 'none'; script-src 'self'; \
    style-src 'self'; img-src 'self' data:; frame-ancestors 'none'; object-src 'none'; \
    base-uri 'none'; form-action 'none'\r\n\
    Cache-Control: no-store\r\n\
    Referrer-Policy: no-referrer\r\n\
    X-Content-Type-Options: nosniff\r\n\
    Cross-Origin-Resource-Policy: same-origin\r\n\
    Connection: close\r\n";

/// Exact values a request has to match.
pub struct Gate {
    pub host: String,
    pub origin: String,
    pub socket_path: String,
}

enum Route {
    Html,
    Css,
    Js,
    /// A valid WebSocket request: its `Sec-WebSocket-Accept` value and head length.
    Socket(String, usize),
}

impl Gate {
    /// `Ok(None)` means the head is not complete yet, `Err` is an HTTP status.
    fn route(&self, data: &[u8]) -> Result<Option<Route>, u16> {
        let mut headers = [EMPTY_HEADER; MAX_HEADERS];
        let mut request = Request::new(&mut headers);
        let length = match request.parse(data) {
            Ok(Status::Complete(length)) if length <= MAX_HEAD => length,
            Ok(Status::Partial) if data.len() < MAX_HEAD => return Ok(None),
            Ok(_) | Err(httparse::Error::TooManyHeaders) => return Err(431),
            Err(_) => return Err(400),
        };
        let headers = &*request.headers;
        if request.version != Some(1)
            || count(headers, "content-length") + count(headers, "transfer-encoding") > 0
        {
            return Err(400);
        }
        // Also stops DNS rebinding: the page is reachable under its literal address only.
        if single(headers, "host") != Some(self.host.as_bytes()) {
            return Err(403);
        }
        if request.method != Some("GET") {
            return Err(405);
        }
        match request.path.unwrap_or_default() {
            PAGE => Ok(Some(Route::Html)),
            "/riff/connect.css" => Ok(Some(Route::Css)),
            "/riff/connect.js" => Ok(Some(Route::Js)),
            path if path.starts_with(SOCKET_PREFIX) => {
                if single(headers, "origin") != Some(self.origin.as_bytes())
                    || !same_secret(path.as_bytes(), self.socket_path.as_bytes())
                {
                    return Err(403);
                }
                let key = single(headers, "sec-websocket-key").filter(|key| is_key(key));
                match key {
                    Some(key)
                        if has_token(headers, "connection", "upgrade")
                            && has_token(headers, "upgrade", "websocket")
                            && single(headers, "sec-websocket-version") == Some(b"13") =>
                    {
                        Ok(Some(Route::Socket(derive_accept_key(key), length)))
                    }
                    _ => Err(400),
                }
            }
            _ => Err(404),
        }
    }
}

fn named<'a>(headers: &'a [Header<'a>], name: &'a str) -> impl Iterator<Item = &'a [u8]> {
    headers
        .iter()
        .filter(move |header| header.name.eq_ignore_ascii_case(name))
        .map(|header| header.value)
}

fn count(headers: &[Header], name: &str) -> usize {
    named(headers, name).count()
}

/// The header value, unless it is missing or repeated.
fn single<'a>(headers: &'a [Header<'a>], name: &'a str) -> Option<&'a [u8]> {
    let mut values = named(headers, name);
    values.next().filter(|_| values.next().is_none())
}

fn has_token(headers: &[Header], name: &str, token: &str) -> bool {
    named(headers, name)
        .flat_map(|value| value.split(|byte| *byte == b','))
        .any(|item| item.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
}

/// Base64 of 16 bytes.
fn is_key(key: &[u8]) -> bool {
    key.len() == 24
        && key.ends_with(b"==")
        && key[..22]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

/// Compares without revealing the position of the first difference through timing.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

fn response(status: u16, kind: &str, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed\r\nAllow: GET",
        409 => "Conflict",
        _ => "Request Header Fields Too Large",
    };
    let length = body.len();
    format!(
        "HTTP/1.1 {status} {reason}\r\n{POLICY}Content-Type: {kind}; charset=utf-8\r\n\
         Content-Length: {length}\r\n\r\n{body}"
    )
    .into_bytes()
}

struct Connection {
    stream: TcpStream,
    deadline: Instant,
    /// Received bytes, or the unsent response once `replying`.
    data: Vec<u8>,
    replying: bool,
}

enum Step {
    Wait,
    Finished,
    /// Passed every check; holds bytes received after the request head.
    Upgraded(Vec<u8>),
}

impl Connection {
    fn step(&mut self, gate: &Gate, assets: &Assets, open: bool) -> Step {
        if Instant::now() >= self.deadline {
            return Step::Finished;
        }
        while !self.replying {
            let route = match gate.route(&self.data) {
                Ok(None) => {
                    let mut chunk = [0; 4096];
                    match self.stream.read(&mut chunk) {
                        Ok(0) => return Step::Finished,
                        Ok(size) => self.data.extend_from_slice(&chunk[..size]),
                        Err(error) => return pause(&error),
                    }
                    continue;
                }
                Ok(Some(route)) => Ok(route),
                Err(status) => Err(status),
            };
            self.data = match route {
                Ok(Route::Html) => response(200, "text/html", assets.html),
                Ok(Route::Css) => response(200, "text/css", assets.css),
                Ok(Route::Js) => response(200, "text/javascript", assets.js),
                Ok(Route::Socket(accept, length)) if open => {
                    let reply = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                         Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    // Far below any send buffer, so a fresh socket takes it whole.
                    return match self.stream.write_all(reply.as_bytes()) {
                        Ok(()) => Step::Upgraded(self.data.split_off(length)),
                        Err(_) => Step::Finished,
                    };
                }
                Ok(Route::Socket(..)) => response(409, "text/plain", ""),
                Err(status) => response(status, "text/plain", ""),
            };
            self.replying = true;
        }
        while !self.data.is_empty() {
            match self.stream.write(&self.data) {
                Ok(0) => return Step::Finished,
                Ok(size) => drop(self.data.drain(..size)),
                Err(error) => return pause(&error),
            }
        }
        let _ = self.stream.shutdown(Shutdown::Write);
        Step::Finished
    }
}

fn pause(error: &std::io::Error) -> Step {
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::Interrupted => Step::Wait,
        _ => Step::Finished,
    }
}

/// A listener serving several connections from one thread without blocking.
pub struct Http {
    listener: TcpListener,
    gate: Gate,
    assets: Assets,
    timeout: Duration,
    connections: Vec<Connection>,
}

impl Http {
    pub fn new(listener: TcpListener, gate: Gate, assets: Assets, timeout: Duration) -> Self {
        Self {
            listener,
            gate,
            assets,
            timeout,
            connections: Vec::new(),
        }
    }

    /// Advances every connection. While `open`, returns the first valid WebSocket client
    /// with any bytes that followed its request; otherwise such clients get 409.
    pub fn poll(&mut self, open: bool) -> Option<(TcpStream, Vec<u8>)> {
        if let Some(client) = self.advance(0, open) {
            return Some(client);
        }
        let existing = self.connections.len();
        while self.connections.len() < MAX_CONNECTIONS {
            // Accept errors are transient (aborted client, descriptor limit): retry next time.
            let Ok((stream, _)) = self.listener.accept() else {
                break;
            };
            // Whether the flag is inherited from the listener depends on the platform.
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            let _ = stream.set_nodelay(true);
            self.connections.push(Connection {
                stream,
                deadline: Instant::now() + self.timeout,
                data: Vec::new(),
                replying: false,
            });
        }
        self.advance(existing, open)
    }

    fn advance(&mut self, mut index: usize, open: bool) -> Option<(TcpStream, Vec<u8>)> {
        while index < self.connections.len() {
            match self.connections[index].step(&self.gate, &self.assets, open) {
                Step::Wait => index += 1,
                Step::Finished => drop(self.connections.swap_remove(index)),
                Step::Upgraded(rest) => {
                    return Some((self.connections.swap_remove(index).stream, rest));
                }
            }
        }
        None
    }
}
