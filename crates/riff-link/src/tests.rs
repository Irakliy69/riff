use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use tungstenite::client::ClientRequestBuilder;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Error, Message, WebSocket};

use super::{Assets, Incoming, Limits, MAX_MESSAGE, Outgoing, Server};

const ID: &str = "abcdefghijklmnopabcdefghijklmnop";
const ORIGIN: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
const ASSETS: Assets = Assets {
    html: "<!doctype html><title>Привет</title>",
    css: "body{color:#a5f}",
    js: "'use strict';",
};
const WAIT: Duration = Duration::from_secs(10);

/// A running server plus everything needed to talk to it.
struct Rig {
    host: String,
    nonce: String,
    send: Option<Outgoing>,
    events: Receiver<Option<String>>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<std::io::Result<()>>,
}

type Client = WebSocket<TcpStream>;

impl Rig {
    fn start() -> Self {
        Self::with(Limits::default())
    }

    /// The callback reports `Connected` as `None` and asks to finish on the text "quit".
    fn with(limits: Limits) -> Self {
        let mut server = Server::bind(ID).unwrap();
        server.limits = limits;
        let url = server.url();
        let (address, nonce) = url.split_once('#').unwrap();
        let host = address
            .strip_prefix("http://")
            .and_then(|rest| rest.strip_suffix("/riff/connect"))
            .unwrap();
        let (host, nonce) = (host.to_owned(), nonce.to_owned());
        let (send, outgoing) = server.channel(1024);
        let (report, events) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            server.run(ASSETS, outgoing, flag, move |event| {
                let text = match event {
                    Incoming::Connected => None,
                    Incoming::Text(text) => Some(text),
                };
                let more = text.as_deref() != Some("quit");
                report.send(text).unwrap();
                more
            })
        });
        Self {
            host,
            nonce,
            send: Some(send),
            events,
            stop,
            thread,
        }
    }

    fn send(&self, text: impl Into<String>) {
        self.send.as_ref().unwrap().try_send(text.into()).unwrap();
    }

    fn event(&self) -> Option<String> {
        self.events.recv_timeout(WAIT).unwrap()
    }

    fn tcp(&self) -> TcpStream {
        let stream = TcpStream::connect(&self.host).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
    }

    fn raw(&self, request: &str) -> String {
        let mut stream = self.tcp();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }

    fn get(&self, path: &str) -> String {
        self.raw(&format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n",
            self.host
        ))
    }

    fn upgrade(&self, path: &str, headers: &str) -> String {
        self.raw(&format!(
            "GET {path} HTTP/1.1\r\n{headers}Upgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        ))
    }

    fn try_connect(&self) -> Result<Client, ()> {
        let uri = format!("ws://{}/riff/socket/{}", self.host, self.nonce);
        let request = ClientRequestBuilder::new(uri.parse().unwrap()).with_header("Origin", ORIGIN);
        tungstenite::client(request, self.tcp())
            .map(|(client, _)| client)
            .map_err(drop)
    }

    fn connect(&self) -> Client {
        let client = self.try_connect().unwrap();
        assert_eq!(self.event(), None);
        client
    }

    fn finish(self) -> std::io::Result<()> {
        self.finish_within(WAIT)
    }

    fn finish_within(self, timeout: Duration) -> std::io::Result<()> {
        let started = Instant::now();
        while !self.thread.is_finished() {
            assert!(started.elapsed() < timeout, "the server did not stop");
            sleep(Duration::from_millis(5));
        }
        let result = self.thread.join().unwrap();
        assert!(started.elapsed() < timeout, "server shutdown took too long");
        // Windows can retry a refused loopback connection for several seconds.
        // Check the port separately from the time taken by the server to stop.
        let address = self.host.parse().unwrap();
        assert!(
            TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_err(),
            "still listening"
        );
        result
    }

    fn fails_with(self, kind: ErrorKind) {
        let nonce = self.nonce.clone();
        let error = self.finish().unwrap_err();
        assert_eq!(error.kind(), kind);
        assert!(!format!("{error:?}").contains(&nonce));
    }
}

fn status(reply: &str) -> &str {
    reply.split(' ').nth(1).unwrap()
}

fn text(client: &mut Client) -> String {
    match client.read().unwrap() {
        Message::Text(text) => text.as_str().to_owned(),
        other => panic!("unexpected {other:?}"),
    }
}

/// Reads up to the server's close frame and completes the closing handshake.
fn close_code(client: &mut Client) -> CloseCode {
    let code = loop {
        if let Message::Close(frame) = client.read().unwrap() {
            break frame.unwrap().code;
        }
    };
    while client.read().is_ok() {}
    code
}

fn short(handshake: u64, silence: u64) -> Limits {
    Limits {
        handshake: Duration::from_millis(handshake),
        silence: Duration::from_millis(silence),
        ..Limits::default()
    }
}

#[test]
fn binds_loopback_with_a_fresh_nonce() {
    let (one, two) = (Server::bind(ID).unwrap(), Server::bind(ID).unwrap());
    let url = one.url();
    let address = one.listener.local_addr().unwrap();
    assert!(address.ip().is_loopback());
    let nonce = url
        .strip_prefix(&format!(
            "http://127.0.0.1:{}/riff/connect#",
            address.port()
        ))
        .unwrap();
    assert_eq!(nonce.len(), 64);
    assert!(
        nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_ne!(one.nonce, two.nonce);
    assert_eq!(one.limits.handshake, Duration::from_secs(600));
    assert_eq!(one.limits.silence, Duration::from_secs(55));
}

#[test]
fn refuses_malformed_extension_ids() {
    for id in ["", "abc", ORIGIN, &ID.to_uppercase(), &ID.replace('p', "q")] {
        let error = Server::bind(id).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }
}

#[test]
fn serves_only_the_three_static_files() {
    let rig = Rig::start();
    for (path, kind, body) in [
        ("/riff/connect", "text/html", ASSETS.html),
        ("/riff/connect.css", "text/css", ASSETS.css),
        ("/riff/connect.js", "text/javascript", ASSETS.js),
    ] {
        let reply = rig.get(path);
        let (head, got) = reply.split_once("\r\n\r\n").unwrap();
        assert_eq!((status(head), got), ("200", body));
        for line in [
            "Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; \
             img-src 'self' data:; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; \
             form-action 'none'",
            "Cache-Control: no-store",
            "Referrer-Policy: no-referrer",
            "Connection: close",
            &format!("Content-Type: {kind}; charset=utf-8"),
            &format!("Content-Length: {}", body.len()),
        ] {
            assert!(head.lines().any(|got| got == line), "{line} not in {head}");
        }
        assert!(!reply.contains(&rig.nonce));
    }
    for path in [
        "/",
        "/riff/connect/",
        "/riff/connect?x=1",
        "/riff/connect.html",
        "/riff/../riff/connect",
        "/riff/%63onnect",
        "/favicon.ico",
        "http://example.com/",
    ] {
        assert_eq!(status(&rig.get(path)), "404", "{path}");
    }
    rig.stop.store(true, Ordering::Release);
    rig.finish().unwrap();
}

#[test]
fn refuses_malformed_requests() {
    let rig = Rig::start();
    let host = rig.host.clone();
    let port = host.split_once(':').unwrap().1;
    let big = "x".repeat(40 * 1024);
    let many = "A: b\r\n".repeat(80);
    for (request, expected) in [
        ("GET /riff/connect HTTP/1.1\r\n\r\n".into(), "403"),
        (
            format!("GET /riff/connect HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"),
            "403",
        ),
        (
            "GET /riff/connect HTTP/1.1\r\nHost: evil.example\r\n\r\n".into(),
            "403",
        ),
        (
            format!("GET /riff/connect HTTP/1.1\r\nHost: {host}\r\nHost: {host}\r\n\r\n"),
            "403",
        ),
        (
            format!("POST /riff/connect HTTP/1.1\r\nHost: {host}\r\n\r\n"),
            "405",
        ),
        (
            format!("GET /riff/connect HTTP/1.0\r\nHost: {host}\r\n\r\n"),
            "400",
        ),
        (
            format!("GET /riff/connect HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\n\r\n"),
            "400",
        ),
        ("\u{1}\r\n\r\n".into(), "400"),
        (
            format!("GET /riff/connect HTTP/1.1\r\nHost: {host}\r\n{many}\r\n"),
            "431",
        ),
    ] {
        assert_eq!(status(&rig.raw(&request)), expected, "{request}");
    }
    // The server hangs up without reading the rest, so only the absence of a page is certain.
    let mut stream = rig.tcp();
    let _ = stream.write_all(format!("GET /riff/connect HTTP/1.1\r\nCookie: {big}").as_bytes());
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    assert!(reply.is_empty() || reply.starts_with(b"HTTP/1.1 431 "));
    rig.stop.store(true, Ordering::Release);
    rig.finish().unwrap();
}

#[test]
fn socket_needs_host_origin_and_token() {
    let rig = Rig::start();
    let path = format!("/riff/socket/{}", rig.nonce);
    let host = format!("Host: {}\r\n", rig.host);
    let good = format!("{host}Origin: {ORIGIN}\r\n");
    let zeros = format!("/riff/socket/{}", "0".repeat(64));
    let refused = [
        (path.as_str(), host.clone()),
        (&path, format!("{host}Origin: null\r\n")),
        (&path, format!("{host}Origin: http://{}\r\n", rig.host)),
        (&path, format!("{host}Origin: {ORIGIN}/\r\n")),
        (
            &path,
            format!("{host}Origin: {}\r\n", ORIGIN.replace("ab", "ba")),
        ),
        (&path, format!("{good}Origin: {ORIGIN}\r\n")),
        (&path, format!("Host: evil.example\r\nOrigin: {ORIGIN}\r\n")),
        (&zeros, good.clone()),
        ("/riff/socket/", good.clone()),
        (&path[..path.len() - 1], good.clone()),
        (&format!("{path}0"), good.clone()),
        (&format!("{path}?"), good.clone()),
    ];
    for (path, headers) in &refused {
        let reply = rig.upgrade(path, headers);
        assert_eq!(status(&reply), "403", "{path} {headers}");
        assert!(!reply.contains(&rig.nonce));
    }
    // The right credentials without a WebSocket handshake.
    let plain = format!("GET {path} HTTP/1.1\r\n{good}\r\n");
    assert_eq!(status(&rig.raw(&plain)), "400");
    assert!(rig.events.try_recv().is_err());

    // None of the failures used up the single slot.
    let mut client = rig.connect();
    rig.stop.store(true, Ordering::Release);
    assert_eq!(close_code(&mut client), CloseCode::Normal);
    rig.finish().unwrap();
}

#[test]
fn relays_text_both_ways() {
    let rig = Rig::start();
    rig.send("queued before connecting");
    rig.send("второе");
    let mut client = rig.connect();
    assert_eq!(text(&mut client), "queued before connecting");
    assert_eq!(text(&mut client), "второе");

    let largest = "я".repeat(MAX_MESSAGE / 2);
    client.send(Message::text(largest.clone())).unwrap();
    assert_eq!(rig.event().as_deref(), Some(largest.as_str()));
    rig.send(largest.clone());
    assert_eq!(text(&mut client), largest);

    for number in 0..500 {
        client.write(Message::text(format!("in {number}"))).unwrap();
        rig.send(format!("out {number}"));
    }
    client.flush().unwrap();
    for number in 0..500 {
        assert_eq!(rig.event(), Some(format!("in {number}")));
        assert_eq!(text(&mut client), format!("out {number}"));
    }

    client.close(None).unwrap();
    assert!(matches!(client.read(), Ok(Message::Close(_))));
    assert!(matches!(client.read(), Err(Error::ConnectionClosed)));
    rig.finish().unwrap();
}

#[test]
fn delivers_within_100_ms() {
    let rig = Rig::start();
    let mut client = rig.connect();
    let mut check_latency = |direction: &str, mut step: Box<dyn FnMut(&mut Client) + '_>| {
        // Sample several full polling cycles. The original 15 samples could
        // put an entire percentile on one scheduler hiccup on a shared runner.
        let mut times: Vec<_> = (0..50)
            .map(|sample| {
                sleep(Duration::from_millis((sample * 7) % 100));
                let started = Instant::now();
                step(&mut client);
                started.elapsed()
            })
            .collect();
        times.sort();
        let p80 = times[times.len() * 4 / 5 - 1];
        assert!(
            p80 < Duration::from_millis(100),
            "{direction} p80 {p80:?}: {times:?}"
        );
    };
    check_latency(
        "to browser",
        Box::new(|client| {
            rig.send("x");
            assert_eq!(text(client), "x");
        }),
    );
    check_latency(
        "to Riff",
        Box::new(|client| {
            client.send(Message::text("x")).unwrap();
            assert_eq!(rig.event().as_deref(), Some("x"));
        }),
    );
    rig.stop.store(true, Ordering::Release);
    assert_eq!(close_code(&mut client), CloseCode::Normal);
    rig.finish().unwrap();
}

#[test]
fn accepts_a_single_client_and_keeps_the_page_available() {
    let rig = Rig::start();
    let mut client = rig.connect();
    assert!(rig.try_connect().is_err());
    let path = format!("/riff/socket/{}", rig.nonce);
    let headers = format!("Host: {}\r\nOrigin: {ORIGIN}\r\n", rig.host);
    assert_eq!(status(&rig.upgrade(&path, &headers)), "409");
    assert_eq!(status(&rig.get("/riff/connect.js")), "200");
    rig.send("still here");
    assert_eq!(text(&mut client), "still here");
    rig.stop.store(true, Ordering::Release);
    assert_eq!(close_code(&mut client), CloseCode::Normal);
    rig.finish().unwrap();
}

#[test]
fn idle_connections_do_not_block_others() {
    let rig = Rig::with(Limits {
        request: Duration::from_millis(300),
        ..Limits::default()
    });
    let mut idle: Vec<_> = (0..20).map(|_| rig.tcp()).collect();
    idle[0].write_all(b"GET /riff/connect HT").unwrap();
    // Four more than the limit: this one is served once the first ones expire.
    assert_eq!(status(&rig.get("/riff/connect")), "200");
    assert_eq!(idle[0].read(&mut [0; 16]).unwrap(), 0);
    let mut client = rig.connect();
    rig.stop.store(true, Ordering::Release);
    assert_eq!(close_code(&mut client), CloseCode::Normal);
    rig.finish().unwrap();
}

#[test]
fn accepts_a_request_split_into_pieces() {
    let rig = Rig::start();
    let mut stream = rig.tcp();
    for part in ["GET /riff/conn", "ect HTTP/1.1\r\nHo", "st: "] {
        stream.write_all(part.as_bytes()).unwrap();
        sleep(Duration::from_millis(60));
    }
    write!(stream, "{}\r\n\r\n", rig.host).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert_eq!(status(&reply), "200");
    rig.stop.store(true, Ordering::Release);
    rig.finish().unwrap();
}

#[test]
fn gives_up_when_nobody_connects() {
    let started = Instant::now();
    let rig = Rig::with(short(200, 10_000));
    rig.fails_with(ErrorKind::TimedOut);
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[test]
fn silence_ends_the_session_but_heartbeats_keep_it() {
    let rig = Rig::with(short(10_000, 600));
    let mut client = rig.connect();
    for _ in 0..8 {
        sleep(Duration::from_millis(150));
        client.send(Message::text("beat")).unwrap();
        assert_eq!(rig.event().as_deref(), Some("beat"));
    }
    // Outgoing traffic does not count as a sign of life.
    let quiet = Instant::now();
    rig.send("anyone?");
    assert_eq!(close_code(&mut client), CloseCode::Away);
    assert!(quiet.elapsed() >= Duration::from_millis(500));
    rig.fails_with(ErrorKind::TimedOut);
}

#[test]
fn a_client_that_never_reads_is_dropped() {
    let rig = Rig::with(short(10_000, 600));
    let mut client = rig.connect();
    for _ in 0..400 {
        rig.send("x".repeat(MAX_MESSAGE));
    }
    let started = Instant::now();
    while !rig.thread.is_finished() {
        assert!(started.elapsed() < WAIT, "the server did not give up");
        let _ = client.send(Message::text("beat"));
        sleep(Duration::from_millis(50));
    }
    rig.fails_with(ErrorKind::TimedOut);
}

#[test]
fn stops_on_request_before_and_after_connecting() {
    let rig = Rig::start();
    sleep(Duration::from_millis(50));
    rig.stop.store(true, Ordering::Release);
    rig.finish_within(Duration::from_secs(2)).unwrap();

    // Even when the client does not take part in the closing handshake.
    let rig = Rig::start();
    let _client = rig.connect();
    rig.stop.store(true, Ordering::Release);
    rig.finish_within(Duration::from_secs(2)).unwrap();

    // And even if the peer drops its socket right after stop is requested.
    for _ in 0..20 {
        let rig = Rig::start();
        let client = rig.connect();
        rig.stop.store(true, Ordering::Release);
        drop(client);
        rig.finish().unwrap();
    }
}

#[test]
fn stops_when_the_sender_is_dropped() {
    let mut rig = Rig::start();
    rig.send = None;
    rig.finish().unwrap();

    let mut rig = Rig::start();
    let mut client = rig.connect();
    for number in 0..200 {
        rig.send(number.to_string());
    }
    rig.send = None;
    for number in 0..200 {
        assert_eq!(text(&mut client), number.to_string());
    }
    assert_eq!(close_code(&mut client), CloseCode::Normal);
    rig.finish().unwrap();
}

#[test]
fn stops_when_the_callback_declines() {
    let rig = Rig::start();
    let mut client = rig.connect();
    client.send(Message::text("quit")).unwrap();
    client.send(Message::text("ignored")).unwrap();
    assert_eq!(rig.event().as_deref(), Some("quit"));
    assert_eq!(close_code(&mut client), CloseCode::Normal);
    assert!(rig.events.recv_timeout(WAIT).is_err());
    rig.finish().unwrap();
}

#[test]
fn refuses_anything_but_short_text() {
    let too_long = "x".repeat(MAX_MESSAGE + 1);
    for (message, code) in [
        (Message::binary(vec![1, 2, 3]), CloseCode::Unsupported),
        (Message::text(too_long.clone()), CloseCode::Size),
    ] {
        let rig = Rig::start();
        let mut client = rig.connect();
        client.send(message).unwrap();
        assert_eq!(close_code(&mut client), code);
        assert!(rig.events.recv_timeout(WAIT).is_err());
        rig.fails_with(ErrorKind::InvalidData);
    }

    let rig = Rig::start();
    let mut client = rig.connect();
    rig.send(too_long);
    assert_eq!(close_code(&mut client), CloseCode::Error);
    rig.fails_with(ErrorKind::InvalidInput);
}

#[test]
fn reports_a_lost_connection() {
    let rig = Rig::start();
    drop(rig.connect());
    rig.fails_with(ErrorKind::ConnectionReset);
}
