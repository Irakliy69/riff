//! Browser-backed Deezer playback without an extension.
//!
//! The helper first opens an ordinary full browser for the user's login. Only
//! after that browser exits may a second, player-only process start with the
//! same dedicated profile. Riff never receives a password or a login URL.
mod discovery;
mod login;
mod pipe;
mod profile;
mod state;
mod window;

use profile::Profile;
use riff_protocol::{BrowserFailure, Command, Event, Launch, Playback, Transport};
use state::{Action, Identity, State};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};
use window::{Page, Window};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(35);

/// The two processes never coexist. This prevents a second start from
/// silently forwarding the playback command to the sign-in process.
fn sign_in(
    profile: &Profile,
    state: &mut State,
    commands: &Receiver<Command>,
    emit: fn(Event),
) -> Result<bool, BrowserFailure> {
    let mut child = profile
        .sign_in()
        .spawn()
        .map_err(|_| BrowserFailure::Unavailable)?;
    let start = Instant::now();
    let mut closing_until = None;
    let mut confirm_until = None;
    emit(Event::SigningIn);
    loop {
        if let Some(status) = child.try_wait().map_err(|_| BrowserFailure::Unavailable)? {
            if !status.success() {
                return Err(BrowserFailure::Unavailable);
            }
            return Ok(true);
        }
        let stop = match commands.recv_timeout(Duration::from_millis(180)) {
            Ok(Command::ConfirmLogin) => {
                if closing_until.is_none() {
                    confirm_until = Some(Instant::now() + Duration::from_secs(3));
                }
                false
            }
            Ok(command) => state.command(command, Instant::now()) == Action::Finish,
            Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        };
        // A window can still be opening on Windows. Do not send a second
        // signal automatically after delivery. A prompt might have kept
        // the window open, so allow the user to confirm again afterwards.
        if let Some(deadline) = confirm_until {
            if login::close(&child) {
                closing_until = Some(Instant::now() + Duration::from_secs(5));
                confirm_until = None;
            } else if Instant::now() >= deadline {
                confirm_until = None;
                emit(Event::SigningIn);
            }
        }
        if closing_until.is_some_and(|deadline| Instant::now() >= deadline) {
            closing_until = None;
            emit(Event::SigningIn);
        }
        if stop || start.elapsed() > LOGIN_TIMEOUT {
            if closing_until.is_none() {
                login::close(&child);
            }
            login::finish(&mut child);
            return if stop {
                Ok(false)
            } else {
                Err(BrowserFailure::TimedOut)
            };
        }
    }
}

pub fn run(
    launch: Launch,
    commands: Receiver<Command>,
    stopped: Arc<AtomicBool>,
    emit: fn(Event),
) -> Result<(), BrowserFailure> {
    #[cfg(windows)]
    profile::isolate_control_pipes().map_err(|_| BrowserFailure::Unavailable)?;
    let profile = Profile::open()?;
    let mut state = State::new(launch);
    if state.settings.login && !sign_in(&profile, &mut state, &commands, emit)? {
        return Ok(());
    }
    emit(Event::CheckingAccount);
    let mut window =
        Window::new(&profile, &state.settings, stopped).map_err(|_| BrowserFailure::Unavailable)?;
    window
        .open_home()
        .map_err(|_| BrowserFailure::PageUnavailable)?;
    emit(Event::Ready);
    let mut service = Service::new();
    loop {
        if !window.running() {
            emit(Event::Close);
            return Ok(());
        }
        let delay = service.next.saturating_duration_since(Instant::now());
        match commands.recv_timeout(delay) {
            Ok(command) => {
                match state.command(command, Instant::now()) {
                    Action::Finish => return Ok(()),
                    Action::Show(visible) => {
                        let _ = window.show(visible);
                    }
                    Action::Control(action) => {
                        if matches!(window.page(), Ok(Page::Music)) {
                            let _ = window.control(action);
                        }
                    }
                    Action::None => (),
                }
                service.next = Instant::now();
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => match service.poll(&mut state, &mut window, emit) {
                Ok(()) => (),
                Err(BrowserFailure::Unavailable) if !window.running() => {
                    emit(Event::Close);
                    return Ok(());
                }
                Err(failure) => return Err(failure),
            },
        }
    }
}

struct Service {
    next: Instant,
    last_good: Instant,
    choosing: bool,
    connected: bool,
    near_end: u8,
}

impl Service {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            next: now,
            last_good: now,
            choosing: false,
            connected: false,
            near_end: 0,
        }
    }

    fn poll(
        &mut self,
        state: &mut State,
        window: &mut Window,
        emit: fn(Event),
    ) -> Result<(), BrowserFailure> {
        let now = Instant::now();
        if now.duration_since(self.last_good) > CHECK_TIMEOUT {
            return Err(BrowserFailure::TimedOut);
        }
        self.next = now + Duration::from_millis(420);
        let id = state.requested(now);
        let mut info = match window.page().map_err(|_| BrowserFailure::Unavailable)? {
            Page::Loading => return Ok(()),
            Page::Outside => return Err(BrowserFailure::PageUnavailable),
            // Debounce redirects as well as a guest marker on a music page.
            // Never evaluate player code on an account page.
            Page::Login => Playback {
                signed_in: Some(false),
                ..Default::default()
            },
            Page::Music => {
                let Ok(Some(info)) = window.sample(&state.settings, state.account.profile(), id)
                else {
                    // The execution context can disappear during a page replacement.
                    return Ok(());
                };
                info
            }
        };
        let account = state.account.observe(&mut info, now);
        if info.choosing {
            self.last_good = now;
            if !self.choosing {
                self.choosing = true;
                emit(Event::ChooseProfile);
                let _ = window.show(true);
            }
            return Ok(());
        }
        match account {
            None => {
                // A slow consent screen may need a click in the browser.
                if !self.connected
                    && window.minimized
                    && now.duration_since(self.last_good) > Duration::from_secs(6)
                {
                    let _ = window.show(true);
                }
                return Ok(());
            }
            Some(Identity::Guest) => return Err(BrowserFailure::SignedOut),
            Some(Identity::User(_)) => (),
        }
        self.last_good = now;
        if !self.connected || self.choosing {
            self.connected = true;
            self.choosing = false;
            let _ = window.show(false);
        }
        state.acknowledged(&info);
        if let Some(song) = state.open() {
            window
                .open_song(&state.settings, song)
                .map_err(|_| BrowserFailure::PageUnavailable)?;
            return Ok(());
        }
        self.next = now + self.interval(&info, id.is_some(), state.settings.audio.current);
        emit(Event::Snapshot(info));
        Ok(())
    }

    fn interval(&mut self, data: &Playback, starting: bool, current: u64) -> Duration {
        if data.state == Transport::Playing
            && current > 0
            && data.track_id == Some(current)
            && !data.ended
            && data.duration > 0
            && data.duration.saturating_sub(data.position) <= 2100
        {
            if self.near_end < 14 {
                self.near_end += 1;
                return Duration::from_millis(180);
            }
        } else {
            self.near_end = 0;
        }
        if starting {
            Duration::from_millis(360)
        } else {
            Duration::from_secs(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fast_polling_is_limited_to_the_boundary_of_an_owned_song() {
        let mut service = Service::new();
        let data = Playback {
            state: Transport::Playing,
            track_id: Some(9),
            duration: 40_000,
            position: 39_000,
            ..Default::default()
        };
        assert_eq!(service.interval(&data, false, 8), Duration::from_secs(1));
        for _ in 0..14 {
            assert_eq!(
                service.interval(&data, false, 9),
                Duration::from_millis(180)
            );
        }
        assert_eq!(service.interval(&data, false, 9), Duration::from_secs(1));
    }
}
