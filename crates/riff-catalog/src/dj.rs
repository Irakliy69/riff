//! Tempo and neighbouring tracks for the DJ, from the same public metadata.

use crate::{API, Error, http::Client, known, wire};
use riff_protocol::catalog::Track;
use std::{ops::RangeInclusive, time::Duration};

/// Starts with the instance and is shared by all of its calls.
const BUDGET: Duration = Duration::from_millis(2500);
const TEMPO: RangeInclusive<f32> = 55.0..=210.0;
const ARTISTS: usize = 2;
const TRACKS: usize = 5;
/// Spare entries, in case the first related artists are unusable.
const RELATED: usize = 5;

/// Create one for each decision: once its deadline passes, every call times out.
pub struct DjCatalog {
    api: Client,
}

impl Default for DjCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl DjCatalog {
    pub fn new() -> Self {
        Self::with(Client::new(API, true, BUDGET))
    }

    pub(crate) fn with(api: Client) -> Self {
        Self { api }
    }

    /// `None` when Deezer does not know the tempo or reports an implausible one.
    pub fn tempo(&self, id: u64) -> Result<Option<f32>, Error> {
        let raw = self.api.get(&["track", &known(id)?], &[])?;
        if raw.id != id {
            return Err(Error::Malformed);
        }
        Ok(raw.bpm.filter(|bpm| TEMPO.contains(bpm)))
    }

    /// Top tracks of up to two related artists, or of `artist` if none are known.
    /// A failure ends the search with what was already found; a superseded
    /// search returns nothing.
    pub fn discover(&self, artist: u64, exclude: &[u64], current: impl Fn() -> bool) -> Vec<Track> {
        let mut found: Vec<Track> = Vec::new();
        if artist == 0 || !current() {
            return found;
        }
        let list = |id: u64, name, limit: usize| {
            self.api.get(
                &["artist", &id.to_string(), name],
                &[("limit", &limit.to_string())],
            )
        };
        let Ok(related) = list(artist, "related", RELATED) else {
            return found;
        };
        let mut artists: Vec<u64> = Vec::new();
        for id in wire::ids(&related.data) {
            if id != artist && !artists.contains(&id) && artists.len() < ARTISTS {
                artists.push(id);
            }
        }
        if artists.is_empty() {
            artists.push(artist);
        }
        for id in artists {
            if !current() {
                return Vec::new();
            }
            let Ok(top) = list(id, "top", TRACKS) else {
                break;
            };
            for track in wire::tracks(&top.data, &wire::Raw::default(), TRACKS) {
                if track.readable
                    && track.artist_id != 0
                    && !exclude.contains(&track.id)
                    && found.iter().all(|other| other.id != track.id)
                {
                    found.push(track);
                }
            }
        }
        if current() { found } else { Vec::new() }
    }
}
