//! This process owns exactly one remote webview. Dropping the whole process
//! also releases renderer resources which a JavaScript reload cannot reclaim.
mod audio_test;

use anyhow::{Context, Result};
use riff_protocol::{
    AudioOptions, Command, Control, Event, Launch, MAX_FRAME, Playback, QualityRule, Theme,
    is_player_url, is_resume_url, read_frame, write_frame,
};
use std::io;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod desktop;
#[cfg(target_os = "linux")]
mod linux;

use riff_protocol::player_script as bridge;

fn main() -> Result<()> {
    let browser = match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("--probe-flac") => return audio_test::run(),
        Some("--child") => false,
        Some("--browser") => true,
        _ => anyhow::bail!("Start Riff using the main riff executable."),
    };
    let launch = read_frame::<_, Launch>(&mut io::stdin().lock())?
        .context("missing player configuration")?;
    if browser {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let shutdown = stopped.clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel(24);
        listen(move |command| {
            if command == Command::Quit {
                shutdown.store(true, Ordering::Relaxed);
            }
            sender.send(command).is_ok()
        })?;
        if let Err(failure) = riff_browser::run(launch, receiver, stopped.clone(), emit)
            && !stopped.load(Ordering::Relaxed)
        {
            emit(Event::BrowserFailed(failure));
        }
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    return linux::run(launch);
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    return desktop::run(launch);
}

fn emit(event: Event) {
    // No other stdout output is allowed in the helper.
    let _ = write_frame(&mut io::stdout().lock(), &event);
}

fn listen(deliver: impl Fn(Command) -> bool + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name("riff-control".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok(Some(message)) = read_frame::<_, Command>(&mut input) {
                let quit = message == Command::Quit;
                if !deliver(message) || quit {
                    return;
                }
            }
            // The controller may have been killed. Do not leave an orphaned player.
            deliver(Command::Quit);
        })?;
    Ok(())
}

pub fn profile_dir() -> Result<std::path::PathBuf> {
    let dir = dirs::data_local_dir()
        .context("missing user data directory")?
        .join("riff")
        .join("web");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

fn page(uri: &str) -> Event {
    Event::Page {
        player: is_player_url(uri),
        resume: is_resume_url(uri).then(|| uri.to_owned()),
    }
}

fn control_script(control: Control) -> String {
    // The enum contains only known verbs and integers. Strings from the page
    // and IPC metadata are never interpolated into JavaScript.
    let action = serde_json::to_string(&control).expect("serializable player action");
    format!("window.__riff?.({action})")
}

fn snapshot_script(
    save: bool,
    hidden: bool,
    rule: QualityRule,
    theme: Theme,
    audio: AudioOptions,
) -> String {
    let rule = serde_json::to_string(&rule).expect("serializable quality mode");
    let theme = serde_json::to_string(&theme).unwrap();
    let audio = serde_json::to_string(&audio).unwrap();
    format!("window.__riff?.('snapshot', {save}, {hidden}, {rule}, {theme}, {audio})")
}

fn parse_snapshot(json: &str) -> Option<Playback> {
    if json.len() > MAX_FRAME {
        return None;
    }
    serde_json::from_str::<Playback>(json)
        .ok()
        .map(Playback::sanitized)
}

struct Sampling {
    previous: Option<Instant>,
    pending: bool,
    hidden: bool,
    save: bool,
    rule: QualityRule,
    theme: Theme,
    audio: AudioOptions,
    selection: Option<(u64, Instant)>,
}

impl Sampling {
    fn new(launch: &Launch) -> Self {
        Self {
            previous: None,
            pending: false,
            hidden: launch.hidden,
            save: launch.economy,
            rule: launch.quality,
            theme: launch.theme,
            audio: launch.audio,
            selection: None,
        }
    }

    fn select(&mut self, id: u64) -> Option<String> {
        let url = self.audio.selection_url(id)?;
        self.selection = Some((id, Instant::now()));
        self.refresh();
        Some(url)
    }

    fn on_control(&mut self, action: Control) {
        if action == Control::Pause {
            self.selection = None;
        }
    }

    fn observed(&mut self, info: &Playback) {
        if self.selection.is_some_and(|(id, _)| {
            info.track_id == Some(id)
                && (info.state == riff_protocol::Transport::Playing || info.blocked)
                || info.track_id.is_none() && info.blocked
        }) {
            self.selection = None;
        }
    }

    fn begin(&mut self, now: Instant) -> Option<String> {
        if self
            .selection
            .is_some_and(|(_, at)| now.saturating_duration_since(at) > Duration::from_secs(18))
        {
            self.selection = None;
        }
        let interval = Duration::from_secs(if self.hidden && self.selection.is_none() {
            3
        } else {
            1
        });
        if self.pending
            || self
                .previous
                .is_some_and(|last| now.duration_since(last) < interval)
        {
            return None;
        }
        self.previous = Some(now);
        self.pending = true;
        let snapshot = snapshot_script(self.save, self.hidden, self.rule, self.theme, self.audio);
        Some(if let Some((id, _)) = self.selection {
            format!(
                "{};window.__riff?.({{select:{id}}});{snapshot}",
                self.configure_script()
            )
        } else {
            snapshot
        })
    }

    fn configure_script(&self) -> String {
        let rule = serde_json::to_string(&self.rule).unwrap();
        let theme = serde_json::to_string(&self.theme).unwrap();
        let audio = serde_json::to_string(&self.audio).unwrap();
        format!(
            "window.__riff?.('configure', {}, {}, {rule}, {theme}, {audio})",
            self.save, self.hidden
        )
    }

    fn refresh(&mut self) {
        self.previous = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_eval_in_flight_and_no_catchup_burst() {
        let mut s = Sampling {
            previous: None,
            hidden: true,
            save: true,
            pending: false,
            rule: QualityRule::Strict,
            audio: AudioOptions::default(),
            theme: Theme::Graphite,
            selection: None,
        };
        let start = Instant::now();
        assert!(s.begin(start).is_some());
        assert!(s.begin(start + Duration::from_secs(30)).is_none());
        s.pending = false;
        assert!(s.begin(start + Duration::from_secs(2)).is_none());
        assert!(s.begin(start + Duration::from_secs(3)).is_some());
    }

    #[test]
    fn pause_cancels_pending_selection_before_the_next_sample() {
        let mut state = Sampling::new(&Launch {
            geometry: Default::default(),
            login: false,
            economy: true,
            hidden: true,
            resume: None,
            quality: QualityRule::Strict,
            audio: AudioOptions::default(),
            theme: Theme::Graphite,
        });
        state.select(17).unwrap();
        state.observed(&Playback {
            track_id: Some(12),
            blocked: true,
            ..Default::default()
        });
        assert!(
            state.selection.is_some(),
            "a late block belongs to the old selection"
        );
        state.on_control(Control::Volume(10));
        assert!(state.selection.is_some());
        state.on_control(Control::Pause);
        assert!(!state.begin(Instant::now()).unwrap().contains("select:17"));
        state.audio = AudioOptions {
            current: 17,
            album: 6,
            next: 18,
            ..Default::default()
        };
        assert_eq!(
            state.select(17).unwrap(),
            "https://www.deezer.com/en/album/6"
        );
        assert_eq!(
            state.select(19).unwrap(),
            "https://www.deezer.com/en/track/19"
        );
        state.observed(&Playback {
            track_id: Some(19),
            blocked: true,
            ..Default::default()
        });
        assert!(state.selection.is_none());
    }

    #[test]
    fn script_and_page_boundaries() {
        assert_eq!(
            control_script(Control::Seek(10)),
            r#"window.__riff?.({"seek":10})"#
        );
        assert!(parse_snapshot("{}").is_some());
        assert!(parse_snapshot(r#"{"token":"unexpected"}"#).is_none());
        assert!(parse_snapshot(&" ".repeat(MAX_FRAME + 1)).is_none());
        assert_eq!(
            page(riff_protocol::LOGIN),
            Event::Page {
                player: false,
                resume: None
            }
        );
        assert_eq!(
            page("https://www.deezer.com/en/search/test"),
            Event::Page {
                player: true,
                resume: None
            }
        );
    }
}
