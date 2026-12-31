use riff_protocol::{Command, Control, Launch, Playback, Transport};
use std::time::{Duration, Instant};

const STABLE: Duration = Duration::from_secs(2);
const SONG_TIMEOUT: Duration = Duration::from_secs(18);
const JS_MAX: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Identity {
    Guest,
    User(Option<u64>),
}

#[derive(Default)]
pub(crate) struct Account {
    candidate: Option<(Identity, Instant)>,
    confirmed: Option<Identity>,
}

impl Account {
    pub(crate) fn profile(&self) -> Option<Option<u64>> {
        match self.confirmed {
            Some(Identity::User(id)) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn observe(&mut self, data: &mut Playback, now: Instant) -> Option<Identity> {
        // A popup can still show the owner before the Family member has
        // been chosen. Do not send that ID or apply its sound preferences.
        let current = match (data.choosing, data.signed_in, data.profile_id) {
            (false, Some(true), id @ (None | Some(1..=JS_MAX))) => Some(Identity::User(id)),
            (false, Some(false), _) => Some(Identity::Guest),
            _ => None,
        };
        data.signed_in = None;
        data.profile_id = None;
        if current != self.candidate.map(|(id, _)| id) {
            self.candidate = current.map(|id| (id, now));
            self.confirmed = None;
        }
        let (id, since) = self.candidate?;
        if now.saturating_duration_since(since) < STABLE {
            return None;
        }
        self.confirmed = Some(id);
        match id {
            Identity::Guest => data.signed_in = Some(false),
            Identity::User(profile) => {
                data.signed_in = Some(true);
                data.profile_id = profile;
            }
        }
        Some(id)
    }
}

struct Song {
    id: u64,
    started: Instant,
    opened: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Show(bool),
    Control(Control),
    Finish,
    None,
}

pub(crate) struct State {
    pub(crate) settings: Launch,
    pub(crate) account: Account,
    song: Option<Song>,
}

impl State {
    pub(crate) fn new(settings: Launch) -> Self {
        Self {
            settings,
            account: Account::default(),
            song: None,
        }
    }

    pub(crate) fn command(&mut self, command: Command, now: Instant) -> Action {
        match command {
            Command::Quit | Command::Hibernate => return Action::Finish,
            Command::Show => return Action::Show(true),
            Command::Hide => return Action::Show(false),
            Command::Control(c) => {
                if c == Control::Pause {
                    self.song = None;
                }
                if c == Control::Pause || self.account.profile().is_some() {
                    return Action::Control(c);
                }
            }
            Command::Track(id @ 1..=JS_MAX) => {
                self.song = Some(Song {
                    id,
                    started: now,
                    opened: false,
                });
            }
            Command::Quality(rule) => self.settings.quality = rule,
            Command::Audio(audio) => self.settings.audio = audio,
            Command::Theme(theme) => self.settings.theme = theme,
            Command::Economy(on) => self.settings.economy = on,
            // A new sign-in always requires a clean handoff, outside this player.
            Command::Track(_) | Command::Login | Command::ConfirmLogin => (),
        }
        Action::None
    }

    pub(crate) fn requested(&mut self, now: Instant) -> Option<u64> {
        if self
            .song
            .as_ref()
            .is_some_and(|s| now.saturating_duration_since(s.started) >= SONG_TIMEOUT)
        {
            self.song = None;
        }
        self.song.as_ref().filter(|s| s.opened).map(|s| s.id)
    }

    // One navigation per explicit selection. Never displace the chooser.
    pub(crate) fn open(&mut self) -> Option<u64> {
        self.account.profile()?;
        let song = self.song.as_mut().filter(|s| !s.opened)?;
        song.opened = true;
        Some(song.id)
    }

    pub(crate) fn acknowledged(&mut self, data: &Playback) {
        if self.song.as_ref().is_some_and(|s| {
            s.opened
                && data.signed_in == Some(true)
                && (data.track_id == Some(s.id)
                    && (data.state == Transport::Playing || data.blocked)
                    || data.track_id.is_none() && data.blocked)
        }) {
            self.song = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_protocol::{AudioOptions, StreamQuality};
    fn state() -> State {
        State::new(Launch {
            geometry: Default::default(),
            login: false,
            economy: true,
            hidden: true,
            resume: None,
            quality: Default::default(),
            theme: Default::default(),
            audio: Default::default(),
        })
    }

    fn logged(id: u64) -> Playback {
        Playback {
            signed_in: Some(true),
            profile_id: Some(id),
            ..Default::default()
        }
    }

    fn user(account: &mut Account, id: u64, now: Instant) {
        assert_eq!(account.observe(&mut logged(id), now), None);
        assert_eq!(
            account.observe(&mut logged(id), now + STABLE),
            Some(Identity::User(Some(id)))
        );
    }

    #[test]
    fn chooser_and_stale_owner_never_pass_a_profile_or_trigger_a_song() {
        let start = Instant::now();
        let mut s = state();
        s.command(Command::Track(10), start);
        let mut owner = logged(11);
        owner.choosing = true;
        s.account.observe(&mut owner, start);
        assert_eq!((owner.profile_id, owner.signed_in), (None, None));
        assert_eq!(s.open(), None);
        s.account.observe(&mut logged(11), start + STABLE);
        assert_eq!(s.open(), None);
        user(&mut s.account, 22, start + STABLE * 2);
        assert_eq!(s.account.profile(), Some(Some(22)));
        assert_eq!(s.open(), Some(10));
        assert_eq!(s.open(), None);
    }

    #[test]
    fn transient_sign_out_and_profile_change_require_fresh_confirmation() {
        let mut account = Account::default();
        let t = Instant::now();
        user(&mut account, 11, t);
        let guest = || Playback {
            signed_in: Some(false),
            ..Default::default()
        };
        assert_eq!(account.observe(&mut guest(), t + STABLE * 2), None);
        assert_eq!(account.profile(), None);
        user(&mut account, 11, t + STABLE * 3);
        user(&mut account, 77, t + STABLE * 5);
        assert_eq!(account.observe(&mut guest(), t + STABLE * 7), None);
        assert_eq!(
            account.observe(&mut guest(), t + STABLE * 8),
            Some(Identity::Guest)
        );
    }

    #[test]
    fn unknown_and_invalid_ids_do_not_replace_a_confirmed_member() {
        let mut account = Account::default();
        let t = Instant::now();
        user(&mut account, 7, t);
        for id in [0, JS_MAX + 1] {
            let mut snapshot = logged(id);
            account.observe(&mut snapshot, t + STABLE * 2);
            assert_eq!(snapshot.profile_id, None);
            assert_eq!(account.profile(), None);
        }
        let mut anonymous = Playback {
            signed_in: Some(true),
            ..Default::default()
        };
        account.observe(&mut anonymous.clone(), t + STABLE * 3);
        account.observe(&mut anonymous, t + STABLE * 4);
        assert_eq!(account.profile(), Some(None));
        assert_eq!(anonymous.profile_id, None);
    }

    #[test]
    fn pause_and_expiration_cancel_deferred_track_even_when_loading() {
        let mut state = state();
        let now = Instant::now();
        state.command(Command::Track(9), now);
        assert_eq!(
            state.command(Command::Control(Control::Pause), now),
            Action::Control(Control::Pause)
        );
        user(&mut state.account, 1, now);
        assert_eq!(state.open(), None);
        state.command(Command::Track(10), now);
        assert_eq!(state.requested(now + SONG_TIMEOUT), None);
        assert_eq!(state.open(), None);
        state.command(Command::Track(11), now);
        assert_eq!(state.open(), Some(11));
        state.command(Command::Control(Control::Pause), now);
        assert_eq!(state.requested(now), None);
    }

    #[test]
    fn latest_song_wins_and_only_its_acknowledgement_completes_it() {
        let mut state = state();
        let now = Instant::now();
        user(&mut state.account, 1, now);
        for id in [9, 10, JS_MAX + 1, 0] {
            state.command(Command::Track(id), now);
        }
        assert_eq!(state.open(), Some(10));
        assert_eq!(state.requested(now), Some(10));
        let mut info = logged(1);
        info.track_id = Some(9);
        info.blocked = true;
        state.acknowledged(&info);
        assert_eq!(state.requested(now), Some(10));
        info.track_id = Some(10);
        state.acknowledged(&info);
        assert_eq!(state.requested(now), None);
    }

    #[test]
    fn preference_changes_do_not_cancel_a_selection() {
        let mut state = state();
        let now = Instant::now();
        state.command(Command::Track(3), now);
        let options = AudioOptions {
            quality: StreamQuality::High,
            quality_request: 3,
            ..Default::default()
        };
        state.command(Command::Audio(options), now);
        assert_eq!(state.settings.audio, options);
        user(&mut state.account, 2, now);
        assert_eq!(state.open(), Some(3));
    }
}
