//! Riff Link only connects a browser tab with the native player.
//! Login stays on Deezer. This module never accepts auth tokens or cookies.
use crate::{Message, Sender, engine::PlayerEngine, settings::atomic_write};
use anyhow::{Context, Result};
use riff_link::{Assets, Incoming, Outgoing, Server};
use riff_protocol::{Command, Event, Playback, QualityRule, Theme};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const EXTENSION: &str = "bpaebpngddpfjelfoaongfojhoeiofbm";
const PAGE: Assets = Assets {
    html: include_str!("../browser/connect.html"),
    css: include_str!("../browser/connect.css"),
    js: include_str!("../browser/connect.js"),
};

pub fn extension_path() -> Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("missing local data folder")?
        .join("riff/Riff Link"))
}

/// Only write the extension package. The browser always controls installation.
pub fn export() -> Result<PathBuf> {
    let dir = extension_path()?;
    std::fs::create_dir_all(&dir)?;
    anyhow::ensure!(
        !dir.symlink_metadata()?.file_type().is_symlink(),
        "unexpected extension folder symlink"
    );
    let script = riff_protocol::player_script(QualityRule::Observe, Theme::Graphite);
    let files: [(&str, &[u8]); 8] = [
        ("service.js", include_bytes!("../browser/service.js")),
        ("player.js", script.as_bytes()),
        ("ready.js", include_bytes!("../browser/ready.js")),
        ("pair.html", include_bytes!("../browser/pair.html")),
        ("pair.js", include_bytes!("../browser/pair.js")),
        ("connect.css", include_bytes!("../browser/connect.css")),
        ("icon.png", include_bytes!("../ui/assets/tray.png")),
        ("manifest.json", include_bytes!("../browser/manifest.json")),
    ];
    for (name, data) in files {
        let path = dir.join(name);
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == data.len() as u64)
            && std::fs::read(&path).ok().as_deref() == Some(data)
        {
            continue;
        }
        atomic_write(&path, data)?;
    }
    Ok(dir)
}

#[derive(Deserialize)]
enum FromExtension {
    Heartbeat,
    Focus,
    Snapshot(Playback),
}

pub struct Browser {
    id: u64,
    write: Outgoing,
    stop: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
}

impl Browser {
    pub fn start(id: u64, tx: Sender) -> Result<Self> {
        export()?;
        let server = Server::bind(EXTENSION)?;
        let url = server.url();
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = stop.clone();
        let connected = Arc::new(AtomicBool::new(false));
        let online = connected.clone();
        let (write, rx) = server.channel(16);
        std::thread::Builder::new()
            .name("riff-link".into())
            .spawn(move || {
                let _ = server.run(PAGE, rx, shutdown, |incoming| {
                    let event = match incoming {
                        Incoming::Connected => {
                            online.store(true, Ordering::Release);
                            Message::LinkReady(id)
                        }
                        Incoming::Text(data) => {
                            match serde_json::from_str::<FromExtension>(&data) {
                                Ok(FromExtension::Heartbeat) => return true,
                                Ok(FromExtension::Focus) => Message::LinkFocus(id),
                                Ok(FromExtension::Snapshot(info)) => {
                                    Message::Player(id, Event::Snapshot(info.sanitized()))
                                }
                                Err(_) => return false,
                            }
                        }
                    };
                    tx.send_blocking(event).is_ok()
                });
                let _ = tx.send_blocking(Message::Ended(id));
            })?;
        let session = Self {
            id,
            write,
            stop,
            connected,
        };
        // Only open one tab, even if a pending track or a second click asks
        // the player to show itself again before the extension is ready.
        open::that_detached(url).map_err(|_| anyhow::anyhow!("could not open default browser"))?;
        Ok(session)
    }
}

impl PlayerEngine for Browser {
    fn send(&self, command: Command) -> bool {
        if !self.connected.load(Ordering::Acquire) {
            return false;
        }
        let Ok(line) = serde_json::to_string(&command) else {
            return false;
        };
        self.write.try_send(line).is_ok()
    }
    fn generation(&self) -> u64 {
        self.id
    }
    fn browser(&self) -> bool {
        true
    }
    fn check_login(&self) -> bool {
        self.connected.load(Ordering::Acquire)
            && self.write.try_send(r#""CheckLogin""#.into()).is_ok()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_status_and_bounded_metadata_are_accepted() {
        for raw in [
            r#""Quit""#,
            r#"{"External":"https://attacker.invalid/"}"#,
            r#"{"Snapshot":{"token":"blocked"}}"#,
        ] {
            assert!(serde_json::from_str::<FromExtension>(raw).is_err());
        }
        assert!(
            serde_json::from_str::<FromExtension>(
                r#"{"Snapshot":{"state":"paused","format":"flac"}}"#
            )
            .is_ok()
        );
    }
    #[test]
    fn static_page_has_the_packaged_identity() {
        assert!(PAGE.js.contains(EXTENSION));
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../browser/manifest.json")).unwrap();
        assert_eq!(manifest["permissions"], serde_json::json!(["scripting"]));
        assert_eq!(
            manifest["host_permissions"],
            serde_json::json!(["https://www.deezer.com/*", "https://deezer.com/*"])
        );
    }
}
