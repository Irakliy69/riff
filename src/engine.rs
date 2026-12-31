use crate::{Message, Sender};
use anyhow::{Context, Result};
use riff_protocol::{AudioReport, Command, Control, Launch, read_frame, write_frame};
use std::{
    collections::VecDeque,
    io::{BufReader, Read},
    process::{Child, Command as Process, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

fn helper() -> Result<Process> {
    let this = std::env::current_exe()?;
    let folder = this.parent().context("missing executable directory")?;
    let path = folder.join(if cfg!(windows) {
        "riff-player.exe"
    } else {
        "riff-player"
    });
    anyhow::ensure!(path.is_file(), "missing riff-player");
    let mut process = Process::new(path);
    process
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    process.env("MALLOC_ARENA_MAX", "2");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The helper uses ordinary inherited stdin/stdout pipes and has its own GUI.
        process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    Ok(process)
}

pub trait PlayerEngine {
    fn send(&self, command: Command) -> bool;
    fn generation(&self) -> u64;
    fn browser(&self) -> bool {
        false
    }
    /// Ask the approved browser tab to pick up a login completed elsewhere.
    fn check_login(&self) -> bool {
        false
    }
}

pub struct Session {
    child: Child,
    wake: Option<SyncSender<()>>,
    commands: Arc<Mutex<Outbox>>,
    id: u64,
}

/// Keep the latest value of each slider and setting. Consecutive clicks on
/// next/previous are discrete events, but cannot crowd out hide or shutdown.
#[derive(Default)]
struct Outbox(VecDeque<Command>);

impl Outbox {
    const LIMIT: usize = 16;

    fn key(command: &Command) -> Option<u8> {
        match command {
            Command::Show | Command::Hide => Some(0),
            Command::Theme(_) => Some(1),
            Command::Economy(_) => Some(2),
            Command::Quality(_) => Some(3),
            Command::Audio(_) => Some(9),
            Command::Control(Control::Seek(_)) => Some(4),
            Command::Control(Control::Volume(_)) => Some(5),
            Command::Hibernate => Some(6),
            Command::Track(_) | Command::Login => Some(8),
            Command::Control(Control::Pause | Control::Play) => Some(7),
            _ => None,
        }
    }

    fn push(&mut self, command: Command) -> bool {
        if command == Command::Quit {
            self.0.clear();
        } else if let Some(key) = Self::key(&command) {
            self.0.retain(|c| Self::key(c) != Some(key));
            if matches!(command, Command::Show | Command::Control(Control::Play)) {
                self.0.retain(|c| *c != Command::Hibernate);
            }
            if command == Command::Control(Control::Pause) {
                self.0.retain(|c| !matches!(c, Command::Track(_)));
            }
            if self.0.len() >= Self::LIMIT
                && let Some(i) = self.0.iter().position(|c| Self::key(c).is_none())
            {
                self.0.remove(i);
            }
        }
        if self.0.len() == Self::LIMIT {
            return false;
        }
        self.0.push_back(command);
        true
    }
}

impl Session {
    pub fn spawn(launch: &Launch, id: u64, tx: Sender) -> Result<Self> {
        let child = helper()?.arg("--child").spawn()?;
        let mut session = Self {
            child,
            wake: None,
            commands: Arc::default(),
            id,
        };
        let mut input = session.child.stdin.take().context("missing stdin")?;
        write_frame(&mut input, launch)?;
        let mut output = BufReader::new(session.child.stdout.take().context("missing stdout")?);
        let (wake, rx) = sync_channel(1);
        session.wake = Some(wake);
        let commands = session.commands.clone();
        thread::Builder::new()
            .name("player-write".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    loop {
                        let next = commands.lock().unwrap().0.pop_front();
                        let Some(command) = next else { break };
                        if write_frame(&mut input, &command).is_err() || command == Command::Quit {
                            return;
                        }
                    }
                }
            })?;
        thread::Builder::new()
            .name("player-read".into())
            .spawn(move || {
                while let Ok(Some(event)) = read_frame(&mut output) {
                    if tx.send_blocking(Message::Player(id, event)).is_err() {
                        return;
                    }
                }
                let _ = tx.send_blocking(Message::Ended(id));
            })?;
        Ok(session)
    }
}

impl PlayerEngine for Session {
    fn send(&self, command: Command) -> bool {
        let Some(wake) = &self.wake else { return false };
        if !self.commands.lock().unwrap().push(command) {
            return false;
        }
        matches!(wake.try_send(()), Ok(()) | Err(TrySendError::Full(_)))
    }
    fn generation(&self) -> u64 {
        self.id
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing the write end also requests a clean shutdown if a queue was full.
        self.send(Command::Quit);
        self.wake.take();
        finish(&mut self.child, Duration::from_secs(2));
    }
}

fn finish(child: &mut Child, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

pub fn probe_flac() -> Result<AudioReport> {
    let mut child = helper()?.arg("--probe-flac").stdin(Stdio::null()).spawn()?;
    anyhow::ensure!(
        finish(&mut child, Duration::from_secs(18)),
        "FLAC self-test failed to start"
    );
    let mut text = String::new();
    child
        .stdout
        .take()
        .context("missing probe result")?
        .take(2048)
        .read_to_string(&mut text)?;
    serde_json::from_str(text.trim()).context("no valid result from FLAC self-test")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pause_drops_only_unstarted_tracks_and_does_not_cancel_login() {
        let mut queue = Outbox::default();
        queue.push(Command::Track(17));
        queue.push(Command::Control(Control::Pause));
        assert_eq!(queue.0, [Command::Control(Control::Pause)]);
        queue.push(Command::Login);
        queue.push(Command::Control(Control::Pause));
        assert_eq!(queue.0, [Command::Login, Command::Control(Control::Pause)]);
    }

    #[test]
    fn sliders_and_transport_cannot_starve_settings_or_shutdown() {
        let mut queue = Outbox::default();
        for i in 0..10_000 {
            queue.push(Command::Control(Control::Next));
            assert!(queue.push(Command::Control(Control::Seek(i))));
            assert!(queue.push(Command::Control(Control::Volume((i % 100) as u8))));
            assert!(queue.0.len() <= Outbox::LIMIT);
        }
        assert!(queue.push(Command::Quality(riff_protocol::QualityRule::Strict)));
        assert!(queue.push(Command::Hide));
        assert!(queue.push(Command::Hibernate));
        assert!(queue.push(Command::Show));
        assert!(queue.0.contains(&Command::Control(Control::Seek(9999))));
        assert!(
            queue
                .0
                .contains(&Command::Quality(riff_protocol::QualityRule::Strict))
        );
        assert!(!queue.0.contains(&Command::Hibernate));
        assert!(!queue.0.contains(&Command::Hide));
        assert!(queue.push(Command::Quit));
        assert_eq!(queue.0, [Command::Quit]);
    }
}
