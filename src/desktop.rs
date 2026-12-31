use crate::{Message, Sender};
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use playwire::{Capabilities, Event, MediaControls, PlaybackState, PlayerConfig, Repeat, Track};
use riff_library::Repeat as QueueRepeat;
use riff_protocol::{Control, Playback, Transport};
use std::time::Duration;

#[cfg(target_os = "linux")]
pub fn tray_available() -> bool {
    fn check() -> zbus::Result<bool> {
        let connection = zbus::blocking::Connection::session()?;
        let dbus = zbus::blocking::Proxy::new(
            &connection,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )?;
        dbus.call("NameHasOwner", &("org.kde.StatusNotifierWatcher",))
    }
    check().unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
pub fn tray_available() -> bool {
    true
}

pub fn shortcuts_supported() -> bool {
    !cfg!(target_os = "linux")
        || (std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none())
}

fn keymap() -> [(HotKey, &'static str); 5] {
    [
        (Code::KeyP, "play"),
        (Code::ArrowLeft, "prev"),
        (Code::ArrowRight, "next"),
        (Code::KeyM, "mini"),
        (Code::KeyD, "show"),
    ]
    .map(|(key, action)| {
        (
            HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), key),
            action,
        )
    })
}

pub struct Shortcuts {
    manager: Option<GlobalHotKeyManager>,
    enabled: bool,
}

impl Shortcuts {
    pub fn new(tx: Sender) -> Self {
        let keys = keymap();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state == HotKeyState::Pressed
                && let Some((_, action)) = keys.iter().find(|(hotkey, _)| hotkey.id() == event.id)
            {
                let _ = tx.try_send(Message::Action((*action).into()));
            }
        }));
        Self {
            manager: None,
            enabled: false,
        }
    }

    pub fn enable(&mut self, enable: bool) -> bool {
        if self.enabled == enable {
            return true;
        }
        if !shortcuts_supported() {
            return false;
        }
        if self.manager.is_none() {
            self.manager = GlobalHotKeyManager::new().ok();
        }
        let Some(manager) = &self.manager else {
            return false;
        };
        let keys = keymap().map(|(hotkey, _)| hotkey);
        if enable {
            for (i, key) in keys.iter().enumerate() {
                if manager.register(*key).is_err() {
                    let _ = manager.unregister_all(&keys[..i]);
                    return false;
                }
            }
        } else if manager.unregister_all(&keys).is_err() {
            return false;
        }
        self.enabled = enable;
        true
    }
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        self.enable(false);
    }
}

pub fn media_controls(_window: &slint::Window, tx: Sender) -> Option<MediaControls> {
    let config = PlayerConfig {
        bus_name: "riff".into(),
        desktop_entry: "riff".into(),
        supported_uri_schemes: Vec::new(),
        ..PlayerConfig::new("Riff")
    };
    #[cfg(windows)]
    let config = {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let raw = _window.window_handle().window_handle().ok()?.as_raw();
        let RawWindowHandle::Win32(win) = raw else {
            return None;
        };
        config.hwnd(win.hwnd.get() as u64)
    };
    MediaControls::new(config, move |event| {
        // Only transport and window controls are exposed to the desktop.
        if !matches!(event, Event::OpenUri(_) | Event::GoTo(_)) {
            let _ = tx.try_send(Message::Media(event));
        }
    })
    .ok()
}

pub fn media_action(event: Event, info: &Playback) -> Option<Message> {
    let command = match event {
        Event::Raise => return Some(Message::Action("show".into())),
        Event::Quit => return Some(Message::Action("exit".into())),
        Event::Pause | Event::Stop => Control::Pause,
        Event::PlayPause => Control::Toggle,
        Event::Play => Control::Play,
        Event::Previous => Control::Previous,
        Event::Next => Control::Next,
        Event::SeekTo(position) if info.seekable => {
            Control::Seek(position.as_millis().min(u128::from(info.duration)) as u32)
        }
        Event::SeekBy(seconds) if info.seekable && seconds.is_finite() => {
            let pos = f64::from(info.position) + seconds * 1000.0;
            Control::Seek(pos.round().clamp(0.0, f64::from(info.duration)) as u32)
        }
        Event::SetVolume(value) if value.is_finite() => {
            return Some(Message::Volume(value.clamp(0.0, 1.0) as f32));
        }
        _ => return None,
    };
    Some(Message::Control(command))
}

pub fn queue_repeat(mode: Repeat) -> QueueRepeat {
    match mode {
        Repeat::Off => QueueRepeat::Off,
        Repeat::One => QueueRepeat::One,
        Repeat::All => QueueRepeat::All,
    }
}

pub fn publish(
    media: &mut MediaControls,
    info: &Playback,
    id: u64,
    cover: Option<&str>,
    queue: &riff_library::Queue,
) {
    let track = (!info.title.is_empty()).then(|| Track {
        id: format!("riff_{id}"),
        title: info.title.clone(),
        artists: if info.artist.is_empty() {
            Vec::new()
        } else {
            vec![info.artist.clone()]
        },
        album: info.album.clone(),
        artwork_url: cover.unwrap_or_default().into(),
        ..Default::default()
    });
    let _ = media.set_state(&PlaybackState {
        track,
        playing: info.state == Transport::Playing,
        position: Duration::from_millis(info.position.into()),
        duration: (info.duration > 0).then(|| Duration::from_millis(info.duration.into())),
        volume: f64::from(info.volume.unwrap_or(100)) / 100.0,
        shuffle: queue.shuffle,
        repeat: match queue.repeat {
            QueueRepeat::Off => Repeat::Off,
            QueueRepeat::One => Repeat::One,
            QueueRepeat::All => Repeat::All,
        },
        capabilities: Capabilities {
            can_seek: info.seekable,
            ..Default::default()
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_seek_and_no_arbitrary_navigation() {
        let mut info = Playback::default();
        assert!(media_action(Event::OpenUri("file:///bad".into()), &info).is_none());
        assert!(media_action(Event::SeekBy(10.0), &info).is_none());
        assert!(media_action(Event::SetVolume(f64::NAN), &info).is_none());
        info.position = 8_000;
        info.duration = 15_000;
        info.seekable = true;
        assert!(matches!(
            media_action(Event::SeekBy(10.0), &info),
            Some(Message::Control(Control::Seek(15_000)))
        ));
        assert!(matches!(
            media_action(Event::SeekBy(-f64::MAX), &info),
            Some(Message::Control(Control::Seek(0)))
        ));
    }
}
