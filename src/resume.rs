//! Restore only a track that the official player has actually restored.
//! Account pages, different tracks and expired requests never start playback.
use riff_protocol::{Playback, Transport};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Resume {
    title: String,
    artist: String,
    position: u32,
    requested: bool,
    until: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Wait,
    Play,
    Seek(u32),
    Finish,
}

impl Resume {
    pub fn new(info: &Playback, now: Instant) -> Option<Self> {
        (!info.title.is_empty()).then(|| Self {
            title: info.title.clone(),
            artist: info.artist.clone(),
            position: info.position,
            requested: false,
            until: now + Duration::from_secs(30),
        })
    }

    pub fn expired(&self, now: Instant) -> bool {
        now >= self.until
    }

    pub fn advance(&mut self, info: &Playback, now: Instant) -> Step {
        if self.expired(now) || info.blocked {
            return Step::Finish;
        }
        if info.title.is_empty()
            || info.state == Transport::Unknown
            || (!self.artist.is_empty() && info.artist.is_empty())
        {
            return Step::Wait;
        }
        if self.title != info.title || self.artist != info.artist {
            return Step::Finish;
        }
        if info.state == Transport::Paused {
            if self.requested {
                return Step::Wait;
            }
            self.requested = true;
            return Step::Play;
        }
        if self.position.abs_diff(info.position) < 2000 {
            return Step::Finish;
        }
        if !info.seekable || info.duration == 0 {
            return Step::Wait;
        }
        if self.position >= info.duration {
            return Step::Finish;
        }
        Step::Seek(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn paused() -> Playback {
        Playback {
            title: "A".into(),
            artist: "B".into(),
            position: 30_000,
            duration: 90_000,
            state: Transport::Paused,
            ..Default::default()
        }
    }
    #[test]
    fn waits_for_metadata_and_the_playing_stream_before_seeking() {
        let start = Instant::now();
        let mut r = Resume::new(&paused(), start).unwrap();
        let mut s = Playback {
            title: "A".into(),
            ..Default::default()
        };
        assert_eq!(r.advance(&s, start), Step::Wait);
        s.artist = "B".into();
        assert_eq!(r.advance(&s, start), Step::Wait);
        s.state = Transport::Paused;
        assert_eq!(r.advance(&s, start), Step::Play);
        assert_eq!(r.advance(&s, start), Step::Wait);
        s.state = Transport::Playing;
        assert_eq!(r.advance(&s, start), Step::Wait);
        s.duration = 90_000;
        s.seekable = true;
        assert_eq!(r.advance(&s, start), Step::Seek(30_000));
        s.position = 30_850;
        assert_eq!(r.advance(&s, start), Step::Finish);
    }
    #[test]
    fn no_resume_after_track_change_block_or_deadline() {
        let start = Instant::now();
        let mut r = Resume::new(&paused(), start).unwrap();
        assert_eq!(
            r.advance(
                &Playback {
                    artist: "C".into(),
                    ..paused()
                },
                start
            ),
            Step::Finish
        );
        assert_eq!(
            r.advance(
                &Playback {
                    blocked: true,
                    ..paused()
                },
                start
            ),
            Step::Finish
        );
        assert_eq!(
            r.advance(&paused(), start + Duration::from_secs(30)),
            Step::Finish
        );
        assert!(Resume::new(&Playback::default(), start).is_none());
    }
}
