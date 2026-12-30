use crate::{Message, Sender};
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use riff_protocol::{Control, Playback, Transport};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};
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
    #[cfg(windows)]
    let hwnd = {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let raw = _window.window_handle().window_handle().ok()?.as_raw();
        let RawWindowHandle::Win32(win) = raw else {
            return None;
        };
        Some(win.hwnd.get() as *mut std::ffi::c_void)
    };
    #[cfg(not(windows))]
    let hwnd = None;
    let mut media = MediaControls::new(PlatformConfig {
        display_name: "Riff",
        dbus_name: "riff",
        hwnd,
    })
    .ok()?;
    media
        .attach(move |event| {
            // Never subscribe to the physical media keys twice. MPRIS, SMTC or
            // MPRemoteCommandCenter is the only media key owner in the application.
            if !matches!(event, MediaControlEvent::OpenUri(_)) {
                let _ = tx.try_send(Message::Media(event));
            }
        })
        .ok()?;
    Some(media)
}

pub fn media_action(event: MediaControlEvent, info: &Playback) -> Option<Message> {
    use MediaControlEvent as E;
    let jump = |direction, duration: Duration| {
        let by = duration.as_millis().min(u32::MAX as u128) as u32;
        let pos = match direction {
            SeekDirection::Forward => info.position.saturating_add(by),
            SeekDirection::Backward => info.position.saturating_sub(by),
        };
        Control::Seek(pos.min(info.duration))
    };
    let command = match event {
        E::Raise => return Some(Message::Action("show".into())),
        E::Quit => return Some(Message::Action("exit".into())),
        E::Pause | E::Stop => Control::Pause,
        E::Toggle => Control::Toggle,
        E::Play => Control::Play,
        E::Previous => Control::Previous,
        E::Next => Control::Next,
        E::SetPosition(MediaPosition(position)) if info.seekable => {
            Control::Seek(position.as_millis().min(info.duration as u128) as u32)
        }
        E::Seek(direction) if info.seekable => jump(direction, Duration::from_secs(10)),
        E::SeekBy(direction, duration) if info.seekable => jump(direction, duration),
        E::SetVolume(value) if value.is_finite() => {
            Control::Volume((value.clamp(0.0, 1.0) * 100.0).round() as u8)
        }
        _ => return None,
    };
    Some(Message::Control(command))
}

pub fn publish(media: &mut MediaControls, info: &Playback, metadata: bool, cover: Option<&str>) {
    if metadata {
        let _ = media.set_metadata(MediaMetadata {
            title: Some(if info.title.is_empty() {
                "Riff"
            } else {
                &info.title
            }),
            album: (!info.album.is_empty()).then_some(&info.album),
            artist: (!info.artist.is_empty()).then_some(&info.artist),
            duration: (info.duration > 0).then(|| Duration::from_millis(info.duration.into())),
            cover_url: cover,
        });
    }
    let progress = Some(MediaPosition(Duration::from_millis(info.position.into())));
    let _ = media.set_playback(match info.state {
        Transport::Playing => MediaPlayback::Playing { progress },
        Transport::Paused => MediaPlayback::Paused { progress },
        Transport::Unknown => MediaPlayback::Stopped,
    });
    #[cfg(target_os = "linux")]
    if let Some(volume) = info.volume {
        let _ = media.set_volume(f64::from(volume) / 100.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_seek_and_no_arbitrary_navigation() {
        let mut info = Playback::default();
        assert!(media_action(MediaControlEvent::OpenUri("file:///bad".into()), &info).is_none());
        assert!(media_action(MediaControlEvent::Seek(SeekDirection::Forward), &info).is_none());
        info.position = 8_000;
        info.duration = 15_000;
        info.seekable = true;
        assert!(matches!(
            media_action(MediaControlEvent::Seek(SeekDirection::Forward), &info),
            Some(Message::Control(Control::Seek(15_000)))
        ));
        assert!(matches!(
            media_action(
                MediaControlEvent::SeekBy(SeekDirection::Backward, Duration::MAX),
                &info
            ),
            Some(Message::Control(Control::Seek(0)))
        ));
    }
}
