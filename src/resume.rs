//! Restore only a track that the official player has actually restored.
//! Account pages, different tracks and expired requests never start playback.
use riff_protocol::{Playback, Transport};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Resume {
    track_id: Option<u64>,
    profile_id: Option<u64>,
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
            track_id: info.track_id,
            profile_id: info.profile_id,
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
        if self.expired(now) || info.blocked || info.ended || info.signed_in == Some(false) {
            return Step::Finish;
        }
        for (expected, actual) in [
            (self.profile_id, info.profile_id),
            (self.track_id, info.track_id),
        ] {
            if let Some(expected) = expected {
                match actual {
                    None => return Step::Wait,
                    Some(id) if id != expected => return Step::Finish,
                    _ => {}
                }
            }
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
    fn returning_from_sleep_does_not_start_a_different_family_profile_or_song() {
        let now = Instant::now();
        let song = Playback {
            profile_id: Some(5),
            track_id: Some(7),
            ..paused()
        };
        let mut resume = Resume::new(&song, now).unwrap();
        assert_eq!(resume.advance(&paused(), now), Step::Wait);
        for other in [
            Playback {
                profile_id: Some(4),
                ..song.clone()
            },
            Playback {
                track_id: Some(8),
                ..song.clone()
            },
            Playback {
                signed_in: Some(false),
                ..song.clone()
            },
            Playback {
                ended: true,
                ..song.clone()
            },
        ] {
            assert_eq!(resume.advance(&other, now), Step::Finish);
        }
        assert_eq!(resume.advance(&song, now), Step::Play);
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
