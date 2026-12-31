//! Private transport for the *playback* process. Never used for sign-in.
//! Chromium accepts zero-terminated protocol messages on two inherited pipes.
//! No listening port, discovery endpoint, browser profile lookup or extension.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, PipeReader, PipeWriter, Read, Write};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

const MAX_PACKET: usize = 256 * 1024;
// Cold startup includes OS launch checks and profile initialization.
const FIRST_ATTEMPT: Duration = Duration::from_secs(15);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_TIMEOUT: Duration = Duration::from_secs(8);
const STOP_CHECK: Duration = Duration::from_millis(100);

// Chromium's pipe contract is also used by ChromeDriver, see
// chrome/test/chromedriver/net/pipe_builder.cc.
#[cfg(unix)]
fn spawn(mut command: Command, input: PipeReader, output: PipeWriter) -> io::Result<Child> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    // Duplicate both descriptors first, in case the original pair included
    // fd 3 or 4 in either order. The parent's endpoints remain close-on-exec.
    fn copy(fd: i32) -> io::Result<OwnedFd> {
        // SAFETY: fd is borrowed from a live pipe; fcntl creates a fresh fd.
        let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 5) };
        if new < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful call returned a unique descriptor we own.
        Ok(unsafe { OwnedFd::from_raw_fd(new) })
    }

    let read = copy(input.as_raw_fd())?;
    let write = copy(output.as_raw_fd())?;
    // SAFETY: pre_exec only performs async-signal-safe dup2 and reads errno.
    // The source descriptors are owned by this closure and greater than 4.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(read.as_raw_fd(), 3) < 0 || libc::dup2(write.as_raw_fd(), 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

#[cfg(windows)]
fn spawn(mut command: Command, input: PipeReader, output: PipeWriter) -> io::Result<Child> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    // The dedicated helper has no other concurrent spawns. Only these child
    // endpoints are inheritable, and they close in the helper at return.
    let read = input.as_raw_handle();
    let write = output.as_raw_handle();
    for handle in [read, write] {
        // SAFETY: the pipes own these handles throughout the call and spawn.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    command.arg(format!(
        "--remote-debugging-io-pipes={},{}",
        read as usize as u32, write as usize as u32
    ));
    command.spawn()
}

fn packet(reader: &mut impl BufRead) -> Option<Value> {
    let mut buffer = Vec::new();
    loop {
        let length = reader
            .take((MAX_PACKET + 1) as u64)
            .read_until(0, &mut buffer)
            .ok()?;
        if length > MAX_PACKET {
            // A Page event (e.g. a frame with a data: URL) can be huge.
            // Drain just that packet, without retaining its contents.
            if buffer.last() != Some(&0) {
                reader.skip_until(0).ok()?;
            }
            buffer.clear();
            continue;
        }
        if buffer.pop()? != 0 {
            return None;
        }
        return serde_json::from_slice(&buffer).ok();
    }
}

fn start_player<T>(mut start: impl FnMut(Duration) -> Result<T>) -> Result<T> {
    match start(FIRST_ATTEMPT) {
        Err(e) if e.downcast_ref::<RecvTimeoutError>() == Some(&RecvTimeoutError::Timeout) => {
            // The first Pipe has already dropped and reaped its process.
            // No page has been visited yet. Never replay a player command.
            #[cfg(test)]
            eprintln!("Cold browser did not respond, retrying once: {e}");
            start(STARTUP_TIMEOUT)
        }
        result => result,
    }
}

fn reply(
    output: &Receiver<Value>,
    serial: u64,
    deadline: Instant,
    stopped: &AtomicBool,
) -> Result<Value> {
    loop {
        ensure!(!stopped.load(Ordering::Relaxed), "browser stopped");
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(RecvTimeoutError::Timeout.into());
        }
        let value = match output.recv_timeout(left.min(STOP_CHECK)) {
            Err(RecvTimeoutError::Timeout) => continue,
            result => result?,
        };
        let id = value["id"].as_u64().context("missing reply id")?;
        ensure!((1..=serial).contains(&id), "out-of-order reply");
        // A slow command can finish after the caller has timed out. Its
        // result is stale, but the next reply still belongs to this pipe.
        if id == serial {
            return Ok(value);
        }
    }
}

pub(crate) struct Pipe {
    child: Child,
    input: SyncSender<Vec<u8>>,
    output: Receiver<Value>,
    serial: u64,
    stopped: Arc<AtomicBool>,
}

impl Pipe {
    pub(crate) fn open(
        mut command: impl FnMut() -> Command,
        params: Value,
        stopped: Arc<AtomicBool>,
    ) -> Result<(Self, Value)> {
        start_player(|timeout| {
            ensure!(!stopped.load(Ordering::Relaxed), "browser stopped");
            let mut pipe = Self::launch(command(), stopped.clone())?;
            let deadline = Instant::now() + timeout;
            // Wait for the browser to answer before asking for a window.
            // Both calls share a deadline and use only our own child's pipe.
            pipe.request_until("Browser.getVersion", json!({}), None, deadline)?;
            let target =
                pipe.request_until("Target.createTarget", params.clone(), None, deadline)?;
            Ok((pipe, target))
        })
    }

    fn launch(mut command: Command, stopped: Arc<AtomicBool>) -> Result<Self> {
        let (reader, mut writer) = io::pipe()?;
        let (output, endpoint) = io::pipe()?;
        command.args(["--remote-debugging-pipe", "--no-startup-window"]);
        let (in_tx, in_rx) = sync_channel::<Vec<u8>>(2);
        let (out_tx, out_rx) = sync_channel(4);
        let child = spawn(command, reader, endpoint)?;
        let pipe = Self {
            child,
            input: in_tx,
            output: out_rx,
            serial: 0,
            stopped,
        };
        thread::Builder::new()
            .name("browser-write".into())
            .spawn(move || {
                for frame in in_rx {
                    if writer.write_all(&frame).is_err() {
                        break;
                    }
                }
            })?;
        thread::Builder::new()
            .name("browser-read".into())
            .spawn(move || {
                let mut reader = BufReader::new(output);
                while let Some(value) = packet(&mut reader) {
                    // No event subscription or logging of page data.
                    if value.get("id").is_some() && out_tx.send(value).is_err() {
                        break;
                    }
                }
            })?;
        Ok(pipe)
    }

    fn send(&mut self, method: &'static str, params: Value, session: Option<&str>) -> Result<()> {
        self.serial += 1;
        let mut frame = json!({"method":method, "id":self.serial, "params":params});
        if let Some(id) = session {
            frame["sessionId"] = json!(id);
        }
        let mut bytes = serde_json::to_vec(&frame)?;
        ensure!(bytes.len() < MAX_PACKET, "oversized request");
        bytes.push(0);
        self.input
            .try_send(bytes)
            .map_err(|_| anyhow::anyhow!("browser stopped reading"))
    }

    pub(crate) fn request(
        &mut self,
        method: &'static str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value> {
        self.request_until(method, params, session, Instant::now() + REPLY_TIMEOUT)
    }

    fn request_until(
        &mut self,
        method: &'static str,
        params: Value,
        session: Option<&str>,
        deadline: Instant,
    ) -> Result<Value> {
        self.send(method, params, session)?;
        let mut reply = reply(&self.output, self.serial, deadline, &self.stopped)
            .with_context(|| format!("no browser reply to {method}"))?;
        if reply.get("error").is_some() {
            bail!("browser declined {method}");
        }
        Ok(reply["result"].take())
    }

    pub(crate) fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        if !self.running() {
            return;
        }
        let _ = self.send("Browser.close", json!({}), None);
        let end = Instant::now() + Duration::from_millis(1300);
        while self.running() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        if self.running() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::process::Stdio;

    #[test]
    fn replies_have_a_bounded_frame_and_terminator() {
        let mut wire = Cursor::new(b"{\"id\":1}\0{\"id\":2}\0{\"id\":3}");
        assert_eq!(packet(&mut wire), Some(json!({"id":1})));
        assert_eq!(packet(&mut wire), Some(json!({"id":2})));
        assert_eq!(packet(&mut wire), None);
        let mut oversized = Cursor::new(vec![b'x'; MAX_PACKET * 3]);
        assert_eq!(packet(&mut oversized), None);
        assert_eq!(oversized.position(), (MAX_PACKET * 3) as u64);
    }

    #[test]
    fn an_oversized_event_never_consumes_the_next_reply() {
        for size in [MAX_PACKET, MAX_PACKET + 1, MAX_PACKET * 3] {
            let mut wire = vec![b'x'; size];
            wire.extend_from_slice(b"\0{\"id\":2}\0");
            assert_eq!(packet(&mut Cursor::new(wire)), Some(json!({"id":2})));
        }
    }

    #[test]
    fn only_a_startup_timeout_retries_and_only_once() {
        let mut attempts = Vec::new();
        let result = start_player(|timeout| {
            attempts.push(timeout);
            if attempts.len() == 1 {
                return Err(RecvTimeoutError::Timeout).context("first window");
            }
            Ok(7)
        });
        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts, [FIRST_ATTEMPT, STARTUP_TIMEOUT]);
        for (error, expected) in [
            (RecvTimeoutError::Timeout, 2),
            (RecvTimeoutError::Disconnected, 1),
        ] {
            let mut calls = 0;
            let result: Result<()> = start_player(|_| {
                calls += 1;
                Err(error.into())
            });
            assert!(result.is_err());
            assert_eq!(calls, expected);
        }
    }

    #[test]
    fn late_reply_is_ignored_but_future_reply_is_rejected() {
        let (sender, receiver) = sync_channel(3);
        let stopped = AtomicBool::new(false);
        let deadline = Instant::now() + REPLY_TIMEOUT;
        for id in [1, 2, 4] {
            sender.send(json!({"id":id})).unwrap();
        }
        assert_eq!(reply(&receiver, 2, deadline, &stopped).unwrap()["id"], 2);
        assert!(reply(&receiver, 3, deadline, &stopped).is_err());
    }

    #[test]
    fn cancelling_during_startup_does_not_open_another_browser() {
        let (_sender, receiver) = sync_channel(1);
        let stopped = AtomicBool::new(true);
        let mut calls = 0;
        let result = start_player(|timeout| {
            calls += 1;
            reply(&receiver, 1, Instant::now() + timeout, &stopped)
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    #[ignore = "requires an installed, sandboxed Chromium-based browser"]
    fn playback_uses_only_the_fresh_window() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let short = crate::profile::socket_directory(&std::env::temp_dir()).unwrap();
        let executable = std::env::var_os("CHROMIUM").unwrap();
        let command = |dir: &std::path::Path| {
            let mut command = Command::new(&executable);
            #[cfg(unix)]
            if let Some(short) = &short {
                command.env("TMPDIR", short.path());
            }
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .arg(format!("--user-data-dir={}", dir.display()))
                .args([
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-background-networking",
                    "--disable-background-mode",
                ]);
            command
        };
        // A saved session may be the first application to launch the
        // browser after a reboot. Test cold startup before any warm-up.
        let cold = temp.path().join("cold");
        check_player(|| command(&cold));
        assert!(!cold.join("DevToolsActivePort").exists());
        // Exercise the same close-and-reopen handoff as "I'm signed in".
        // The disposable local site signals when the window is ready.
        let login = temp.path().join("sign in");
        close_login_window(command(&login));
        assert!(!login.join("DevToolsActivePort").exists());
        check_player(|| command(&login));
        assert!(!login.join("DevToolsActivePort").exists());
    }

    fn check_player(command: impl FnMut() -> Command) {
        let start = Instant::now();
        let (mut browser, result) = Pipe::open(
            command,
            json!({"url":"about:blank","newWindow":true,"windowState":"minimized"}),
            Arc::default(),
        )
        .unwrap();
        eprintln!("Dedicated player startup took {:?}", start.elapsed());
        let target = result["targetId"].as_str().unwrap();
        let result = browser
            .request(
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
                None,
            )
            .unwrap();
        let session = result["sessionId"].as_str().unwrap();
        let reply = browser
            .request(
                "Runtime.evaluate",
                json!({"expression":"1+1","returnByValue":true}),
                Some(session),
            )
            .unwrap();
        assert_eq!(reply["result"]["value"], 2);
        let info = browser
            .request(
                "Browser.getWindowForTarget",
                json!({"targetId":target}),
                None,
            )
            .unwrap();
        assert!(info["windowId"].is_number());
    }

    fn close_login_window(mut command: Command) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let mut child = command.arg("--new-window").arg(url).spawn().unwrap();
        let mut deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut connections = 0;
        let mut loaded = false;
        let mut requested = false;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(
                    requested && status.success(),
                    "login window exited {status}"
                );
                break;
            }
            if Instant::now() > deadline {
                crate::login::finish(&mut child);
                panic!(
                    "login window timed out: {connections} connections, loaded = {loaded}, close requested = {requested}"
                );
            }
            if !loaded && let Ok((mut stream, _)) = server.accept() {
                connections += 1;
                // Winsock inherits nonblocking mode from the listener.
                // A just-accepted connection need not have its HTTP bytes yet.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                if matches!(stream.read(&mut [0u8; 1024]), Ok(1..)) {
                    stream
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    loaded = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    ).is_ok();
                }
            }
            if loaded && !requested && crate::login::close(&child) {
                requested = true;
                deadline = Instant::now() + REPLY_TIMEOUT;
            }
            thread::sleep(Duration::from_millis(40));
        }
    }
}
