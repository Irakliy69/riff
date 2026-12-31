//! One-shot loopback channel between Riff and its companion browser extension.
//!
//! [`Server`] listens on an ephemeral `127.0.0.1` port, serves one static pairing page
//! and accepts exactly one WebSocket: from `chrome-extension://<id>`, carrying the random
//! nonce from the page URL. After that it only relays text. It never interprets messages,
//! never makes outgoing connections and stops listening as soon as [`Server::run`] returns.
//!
//! The nonce travels in the URL fragment, which browsers do not send over HTTP, so the
//! extension has to read it from the page address. No error returned here contains it.

mod http;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, ErrorKind, Read as _};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use http::{Gate, Http};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tungstenite::{Error, Message, WebSocket};

/// Largest text message accepted in either direction, in bytes.
pub const MAX_MESSAGE: usize = 64 * 1024;

/// How often sockets and the stop flag are polled. Outgoing messages wake the loop at once.
const TICK: Duration = Duration::from_millis(40);
/// Upper bound for the closing handshake, and so for the delay of `run` after a stop.
const CLOSE_GRACE: Duration = Duration::from_millis(500);
/// Messages handled per direction before the other one gets its turn.
const BURST: usize = 64;

/// The static pairing page, served byte for byte.
#[derive(Clone, Copy)]
pub struct Assets {
    pub html: &'static str,
    pub css: &'static str,
    pub js: &'static str,
}

/// What the extension side did.
pub enum Incoming {
    /// The extension passed every check. Sent once, before any text.
    Connected,
    /// One text message, heartbeats included.
    Text(String),
}

#[derive(Clone, Copy)]
struct Limits {
    handshake: Duration,
    silence: Duration,
    request: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10 * 60),
            silence: Duration::from_secs(55),
            request: Duration::from_secs(5),
        }
    }
}

/// A bound listener that has not accepted its extension yet.
pub struct Server {
    listener: TcpListener,
    gate: Gate,
    nonce: String,
    limits: Limits,
}

impl Server {
    /// Binds an ephemeral port on `127.0.0.1` and draws a fresh nonce.
    ///
    /// `extension_id` is the bare 32-letter id; anything else is `InvalidInput`.
    pub fn bind(extension_id: &str) -> io::Result<Self> {
        if extension_id.len() != 32 || !extension_id.bytes().all(|b| matches!(b, b'a'..=b'p')) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid extension id",
            ));
        }
        let mut random = [0u8; 32];
        getrandom::fill(&mut random)
            .map_err(|_| io::Error::other("system random source is unavailable"))?;
        let mut nonce = String::with_capacity(64);
        for byte in random {
            let _ = write!(nonce, "{byte:02x}");
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let gate = Gate {
            host: listener.local_addr()?.to_string(),
            origin: format!("chrome-extension://{extension_id}"),
            socket_path: format!("{}{nonce}", http::SOCKET_PREFIX),
        };
        Ok(Self {
            listener,
            gate,
            nonce,
            limits: Limits::default(),
        })
    }

    /// The pairing page address. It contains the nonce, so do not log it.
    pub fn url(&self) -> String {
        format!("http://{}{}#{}", self.gate.host, http::PAGE, self.nonce)
    }

    /// Serves the page, waits for the extension and relays text until the session ends.
    ///
    /// Blocks, so call it from a dedicated thread; `incoming` runs on that thread too.
    /// Messages queued before the extension connects are delivered right after it does.
    ///
    /// Returns `Ok(())` when `stop` is set, `incoming` returns `false`, the sender is dropped
    /// (messages already queued on a live connection are flushed first) or the extension
    /// closes the socket. Otherwise the error kind tells why it ended:
    /// * `TimedOut`: nobody connected in 10 minutes, or the extension was silent, or did not
    ///   drain its socket, for 55 seconds;
    /// * `ConnectionReset`: the connection dropped without a closing handshake;
    /// * `InvalidData`: the extension broke the protocol (binary, not UTF-8, over 64 KiB);
    /// * `InvalidInput`: an outgoing message is over 64 KiB.
    pub fn run(
        self,
        assets: Assets,
        outgoing: Receiver<String>,
        stop: Arc<AtomicBool>,
        mut incoming: impl FnMut(Incoming) -> bool,
    ) -> io::Result<()> {
        let limits = self.limits;
        let mut http = Http::new(self.listener, self.gate, assets, limits.request);
        let mut queue = VecDeque::new();
        let started = Instant::now();
        let (stream, early) = loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(client) = http.poll(true) {
                break client;
            }
            if started.elapsed() >= limits.handshake {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "the browser extension did not connect in time",
                ));
            }
            if !wait(&outgoing, &mut queue) {
                return Ok(());
            }
        };

        let config = WebSocketConfig::default()
            .read_buffer_size(16 * 1024)
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let mut socket = WebSocket::from_partially_read(stream, early, Role::Server, Some(config));
        let (code, result) = if !stop.load(Ordering::Acquire) && incoming(Incoming::Connected) {
            relay(
                &mut socket,
                &mut http,
                queue,
                &outgoing,
                &stop,
                limits.silence,
                incoming,
            )
        } else {
            (CloseCode::Normal, Ok(()))
        };
        drop(http);
        close(socket, code);
        result
    }
}

/// Moves queued messages out of the channel, sleeping up to one tick when it is empty.
/// Returns `false` once the sender is gone.
fn wait(outgoing: &Receiver<String>, queue: &mut VecDeque<String>) -> bool {
    // Apply backpressure to the bounded sender while waiting for the browser
    // or for a slow socket. Never accumulate an unbounded second outbox.
    if queue.len() >= BURST {
        sleep(TICK);
        return true;
    }
    match outgoing.recv_timeout(TICK) {
        Ok(message) => {
            queue.push_back(message);
            let remaining = BURST - queue.len();
            queue.extend(outgoing.try_iter().take(remaining));
            true
        }
        Err(RecvTimeoutError::Timeout) => true,
        Err(RecvTimeoutError::Disconnected) => false,
    }
}

fn relay(
    socket: &mut WebSocket<TcpStream>,
    http: &mut Http,
    mut queue: VecDeque<String>,
    outgoing: &Receiver<String>,
    stop: &AtomicBool,
    silence: Duration,
    mut incoming: impl FnMut(Incoming) -> bool,
) -> (CloseCode, io::Result<()>) {
    let done = (CloseCode::Normal, Ok(()));
    let mut heard = Instant::now();
    let mut drained = Instant::now();
    let mut sender_alive = true;
    loop {
        if stop.load(Ordering::Acquire) {
            return done;
        }
        // The page may still be loading its script and style.
        http.poll(false);

        let mut unflushed = false;
        for _ in 0..BURST {
            match socket.flush() {
                Ok(()) => {
                    drained = Instant::now();
                    unflushed = false;
                }
                Err(error) if would_block(&error) => break,
                Err(error) => return failure(error, stop),
            }
            let Some(text) = queue.pop_front() else {
                if sender_alive {
                    break;
                }
                return done;
            };
            if text.len() > MAX_MESSAGE {
                let error = io::Error::new(ErrorKind::InvalidInput, "outgoing message too long");
                return (CloseCode::Error, Err(error));
            }
            // On `WouldBlock` the frame stays buffered and the next flush resumes it.
            match socket.write(Message::text(text)) {
                Ok(()) => unflushed = true,
                Err(error) if would_block(&error) => break,
                Err(error) => return failure(error, stop),
            }
        }
        if unflushed {
            match socket.flush() {
                Ok(()) => drained = Instant::now(),
                Err(error) if would_block(&error) => {}
                Err(error) => return failure(error, stop),
            }
        }

        for _ in 0..BURST {
            match socket.read() {
                Ok(Message::Text(text)) => {
                    heard = Instant::now();
                    if !incoming(Incoming::Text(text.as_str().to_owned()))
                        || stop.load(Ordering::Acquire)
                    {
                        return done;
                    }
                }
                Ok(Message::Close(_)) => return done,
                Ok(Message::Binary(_)) => {
                    let error = io::Error::new(ErrorKind::InvalidData, "binary message refused");
                    return (CloseCode::Unsupported, Err(error));
                }
                // Browser scripts cannot send pings, so these do not count as a heartbeat.
                Ok(_) => {}
                Err(error) if would_block(&error) => break,
                Err(error) => return failure(error, stop),
            }
        }

        if heard.elapsed() >= silence || drained.elapsed() >= silence {
            if stop.load(Ordering::Acquire) {
                return done;
            }
            let error = io::Error::new(
                ErrorKind::TimedOut,
                "the browser extension stopped responding",
            );
            return (CloseCode::Away, Err(error));
        }
        if sender_alive {
            sender_alive = wait(outgoing, &mut queue);
        } else {
            sleep(TICK);
        }
    }
}

fn would_block(error: &Error) -> bool {
    matches!(error, Error::Io(error) if error.kind() == ErrorKind::WouldBlock)
}

/// Maps a socket error to a close code and a message without any peer-supplied text.
fn failure(error: Error, stop: &AtomicBool) -> (CloseCode, io::Result<()>) {
    use tungstenite::error::ProtocolError::ResetWithoutClosingHandshake;
    let (code, kind, text) = match error {
        Error::ConnectionClosed | Error::AlreadyClosed => return (CloseCode::Normal, Ok(())),
        Error::Io(_) | Error::Protocol(ResetWithoutClosingHandshake) => {
            if stop.load(Ordering::Acquire) {
                return (CloseCode::Normal, Ok(()));
            }
            (
                CloseCode::Away,
                ErrorKind::ConnectionReset,
                "the browser extension disconnected",
            )
        }
        Error::Capacity(_) => (
            CloseCode::Size,
            ErrorKind::InvalidData,
            "incoming message too long",
        ),
        Error::Utf8(_) => (
            CloseCode::Invalid,
            ErrorKind::InvalidData,
            "incoming message is not UTF-8",
        ),
        _ => (
            CloseCode::Protocol,
            ErrorKind::InvalidData,
            "invalid WebSocket traffic",
        ),
    };
    (code, Err(io::Error::new(kind, text)))
}

/// Sends the close frame, then drains what is still in flight: closing a socket with unread
/// data resets it and the browser could lose the close code.
fn close(mut socket: WebSocket<TcpStream>, code: CloseCode) {
    let deadline = Instant::now() + CLOSE_GRACE;
    let pause = Duration::from_millis(5);
    let mut sent = socket.close(Some(CloseFrame {
        code,
        reason: "".into(),
    }));
    while matches!(&sent, Err(error) if would_block(error)) && Instant::now() < deadline {
        sleep(pause);
        sent = socket.flush();
    }
    let _ = socket.get_mut().shutdown(Shutdown::Write);
    if !matches!(
        code,
        CloseCode::Size | CloseCode::Invalid | CloseCode::Protocol
    ) {
        while socket.can_read() && Instant::now() < deadline {
            match socket.read() {
                Ok(_) => {}
                Err(error) if would_block(&error) => sleep(pause),
                Err(Error::ConnectionClosed | Error::AlreadyClosed) => return,
                Err(_) => break,
            }
        }
        if !socket.can_read() {
            return;
        }
    }
    let stream = socket.get_mut();
    let mut sink = [0; 4096];
    while Instant::now() < deadline {
        match stream.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => sleep(pause),
            Err(_) => break,
        }
    }
}
