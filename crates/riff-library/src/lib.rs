//! Pure in-memory library, playlist, history, favorites, and playback queue data structures.
//! Contains no network or filesystem I/O; persistence is handled externally via `serde`.

use riff_protocol::catalog::Track;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;

pub const MAX_QUEUE: usize = 500;
pub const MAX_HISTORY: usize = 100;
pub const MAX_PLAYLISTS: usize = 50;
pub const MAX_PLAYLIST_TRACKS: usize = 500;
pub const MAX_FAVORITES: usize = 1000;

const MAX_TEXT_CHARS: usize = 512;
const MAX_COVER_CHARS: usize = 1024;
const MAX_PLAYLIST_NAME_CHARS: usize = 200;
const MAX_LOCAL_PATH_BYTES: usize = 4096;

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Repeat {
    #[default]
    #[serde(alias = "off", alias = "OFF")]
    Off,
    #[serde(alias = "all", alias = "ALL")]
    All,
    #[serde(alias = "one", alias = "ONE")]
    One,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Playlist {
    pub name: String,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Queue {
    pub tracks: Vec<Track>,
    pub cursor: Option<usize>,
    pub shuffle: bool,
    pub repeat: Repeat,

    #[serde(skip)]
    order: Vec<usize>,
    #[serde(skip)]
    order_pos: usize,
    #[serde(skip)]
    trail: VecDeque<usize>,
    #[serde(skip)]
    rng: u64,
}

impl PartialEq for Queue {
    fn eq(&self, other: &Self) -> bool {
        self.tracks == other.tracks
            && self.cursor == other.cursor
            && self.shuffle == other.shuffle
            && self.repeat == other.repeat
    }
}

impl Eq for Queue {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Library {
    pub favorites: Vec<Track>,
    pub history: Vec<Track>,
    pub playlists: Vec<Playlist>,
    pub queue: Queue,
}

impl Library {
    pub fn favorite(&self, track: &Track) -> bool {
        is_valid_track(track) && self.favorites.iter().any(|t| same_track(t, track))
    }

    /// Toggles `track` in `favorites` and returns the new favorite state (`true` if added).
    pub fn toggle_favorite(&mut self, track: &Track) -> bool {
        if !is_valid_track(track) {
            return false;
        }
        let before = self.favorites.len();
        self.favorites.retain(|t| !same_track(t, track));
        if self.favorites.len() != before {
            return false;
        }
        self.favorites.insert(0, clean_track(track));
        self.favorites.truncate(MAX_FAVORITES);
        true
    }

    /// Records `track` at the top of `history`, deduplicating older occurrences.
    pub fn remember(&mut self, track: &Track) {
        if !is_valid_track(track) {
            return;
        }
        self.history.retain(|t| !same_track(t, track));
        self.history.insert(0, clean_track(track));
        self.history.truncate(MAX_HISTORY);
    }

    /// Appends a new playlist with stable index if `name` is non-empty and capacity allows.
    pub fn create_playlist(&mut self, name: &str) -> Option<usize> {
        if self.playlists.len() >= MAX_PLAYLISTS {
            return None;
        }
        let name = clean_playlist_name(name);
        if name.is_empty() {
            return None;
        }
        self.playlists.push(Playlist {
            name,
            tracks: Vec::new(),
        });
        Some(self.playlists.len() - 1)
    }

    pub fn delete_playlist(&mut self, index: usize) -> bool {
        if index >= self.playlists.len() {
            return false;
        }
        self.playlists.remove(index);
        true
    }

    pub fn add_to_playlist(&mut self, index: usize, track: &Track) -> bool {
        if !is_valid_track(track) {
            return false;
        }
        let Some(playlist) = self.playlists.get_mut(index) else {
            return false;
        };
        if playlist.tracks.len() >= MAX_PLAYLIST_TRACKS
            || playlist.tracks.iter().any(|t| same_track(t, track))
        {
            return false;
        }
        playlist.tracks.push(clean_track(track));
        true
    }

    pub fn remove_from_playlist(&mut self, index: usize, row: usize) -> bool {
        let Some(playlist) = self.playlists.get_mut(index) else {
            return false;
        };
        if row >= playlist.tracks.len() {
            return false;
        }
        playlist.tracks.remove(row);
        true
    }

    /// Sanitizes, deduplicates, fixes indices, and enforces all size bounds on deserialized data.
    pub fn normalize(&mut self) {
        normalize_unique_tracks(&mut self.favorites, MAX_FAVORITES);
        normalize_unique_tracks(&mut self.history, MAX_HISTORY);

        let mut clean_playlists = Vec::with_capacity(self.playlists.len().min(MAX_PLAYLISTS));
        for mut pl in std::mem::take(&mut self.playlists) {
            pl.name = clean_playlist_name(&pl.name);
            if pl.name.is_empty() {
                continue;
            }
            normalize_unique_tracks(&mut pl.tracks, MAX_PLAYLIST_TRACKS);
            clean_playlists.push(pl);
            if clean_playlists.len() >= MAX_PLAYLISTS {
                break;
            }
        }
        self.playlists = clean_playlists;
        self.queue.normalize();
    }
}

impl Queue {
    /// Replaces queue tracks (bounded to `MAX_QUEUE`) and selects `index` (clamped to bounds).
    pub fn replace(&mut self, tracks: Vec<Track>, index: usize) {
        let mut clean = Vec::with_capacity(tracks.len().min(MAX_QUEUE));
        let mut before_target = 0usize;
        for (i, track) in tracks.into_iter().enumerate() {
            if is_valid_track(&track) {
                if i < index {
                    before_target += 1;
                }
                clean.push(clean_track(&track));
            }
        }

        if clean.is_empty() {
            self.clear();
            return;
        }

        let target = before_target.min(clean.len() - 1);
        let (window, cursor) = cap_window(clean, target);
        self.tracks = window;
        self.cursor = Some(cursor);
        self.trail.clear();
        if self.shuffle {
            self.rebuild_order(Some(cursor));
        } else {
            self.order.clear();
            self.order_pos = 0;
        }
    }

    pub fn current(&self) -> Option<&Track> {
        self.cursor.and_then(|idx| self.tracks.get(idx))
    }

    /// Manually selects `index` without removing any tracks from the queue.
    pub fn select(&mut self, index: usize) -> Option<&Track> {
        if index >= self.tracks.len() {
            return None;
        }
        let prev = self.cursor.filter(|&c| c < self.tracks.len());
        self.cursor = Some(index);
        if self.shuffle {
            self.sanitize_trail();
            if let Some(c) = prev
                && c != index
            {
                self.push_trail(c);
            }
            self.rebuild_order(Some(index));
        }
        self.tracks.get(index)
    }

    /// Appends `track` to the end of the queue if valid and under `MAX_QUEUE`.
    pub fn enqueue(&mut self, track: &Track) {
        if !is_valid_track(track) || self.tracks.len() >= MAX_QUEUE {
            return;
        }
        let prev_len = self.tracks.len();
        let had_valid_cursor = self.cursor.is_some_and(|c| c < prev_len);
        if self.shuffle && had_valid_cursor {
            self.sync_shuffle();
        }

        let new_idx = prev_len;
        self.tracks.push(clean_track(track));

        if !had_valid_cursor {
            self.cursor = Some(0);
            if self.shuffle {
                self.rebuild_order(Some(0));
            }
        } else if self.shuffle {
            let unplayed_slots = self.order.len().saturating_sub(self.order_pos);
            let offset = self.rand_index(unplayed_slots.max(1));
            let insert_at = (self.order_pos + 1 + offset).min(self.order.len());
            self.order.insert(insert_at, new_idx);
        }
    }

    /// Inserts `track` immediately after the current track (and next in shuffle order), bounded to `MAX_QUEUE`.
    pub fn play_next(&mut self, track: &Track) {
        if !is_valid_track(track) {
            return;
        }
        let clean = clean_track(track);
        if self.tracks.is_empty() {
            self.tracks.push(clean);
            self.cursor = Some(0);
            self.trail.clear();
            if self.shuffle {
                self.order = vec![0];
                self.order_pos = 0;
            }
            return;
        }

        if !self.cursor.is_some_and(|c| c < self.tracks.len()) {
            if self.tracks.len() >= MAX_QUEUE {
                self.remove(MAX_QUEUE - 1);
            }
            self.tracks.insert(0, clean);
            self.cursor = Some(0);
            if self.shuffle {
                self.rebuild_order(Some(0));
            }
            return;
        }

        if self.tracks.len() >= MAX_QUEUE {
            let c = self.cursor.unwrap_or(0);
            if c + 1 < MAX_QUEUE {
                self.remove(MAX_QUEUE - 1);
            } else {
                self.remove(0);
            }
        }

        if self.shuffle {
            self.sync_shuffle();
        }

        let cur = self.cursor.unwrap_or(0);
        let ins = cur + 1;
        self.tracks.insert(ins, clean);

        if self.shuffle {
            for idx in &mut self.order {
                if *idx >= ins {
                    *idx += 1;
                }
            }
            for idx in &mut self.trail {
                if *idx >= ins {
                    *idx += 1;
                }
            }
            let pos = (self.order_pos + 1).min(self.order.len());
            self.order.insert(pos, ins);
        }
    }

    /// Advances to the next track. `Repeat::One` repeats the current track only when `automatic` is `true`.
    /// Returns `None` when no further tracks remain (preserving `cursor` on the last played track).
    pub fn advance(&mut self, automatic: bool) -> Option<&Track> {
        if self.tracks.is_empty() {
            self.clear();
            return None;
        }

        if let Some(c) = self.cursor
            && c >= self.tracks.len()
        {
            self.cursor = Some(self.tracks.len() - 1);
        }

        if automatic && self.repeat == Repeat::One {
            if self.cursor.is_none() {
                if self.shuffle {
                    self.sync_shuffle();
                    let first = self.order[0];
                    self.order_pos = 0;
                    self.cursor = Some(first);
                } else {
                    self.cursor = Some(0);
                }
            }
            return self.current();
        }

        if self.shuffle {
            self.sync_shuffle();
            let Some(cur) = self.cursor else {
                let first = self.order[0];
                self.order_pos = 0;
                self.cursor = Some(first);
                return self.tracks.get(first);
            };

            if self.order_pos + 1 < self.order.len() {
                self.push_trail(cur);
                self.order_pos += 1;
                let next = self.order[self.order_pos];
                self.cursor = Some(next);
                return self.tracks.get(next);
            }

            if self.repeat == Repeat::All {
                if self.tracks.len() > 1 {
                    self.push_trail(cur);
                }
                self.rebuild_order(None);
                if self.order.len() > 1 && self.order[0] == cur {
                    self.order.swap(0, 1);
                }
                let next = self.order[0];
                self.cursor = Some(next);
                return self.tracks.get(next);
            }

            return None;
        }

        let Some(cur) = self.cursor else {
            self.cursor = Some(0);
            return self.tracks.first();
        };

        if cur + 1 < self.tracks.len() {
            self.cursor = Some(cur + 1);
            self.tracks.get(cur + 1)
        } else if self.repeat == Repeat::All {
            self.cursor = Some(0);
            self.tracks.first()
        } else {
            None
        }
    }

    /// Moves to the previous track (using playback back-history when `shuffle` is active).
    pub fn previous(&mut self) -> Option<&Track> {
        if self.tracks.is_empty() {
            self.clear();
            return None;
        }

        if let Some(c) = self.cursor
            && c >= self.tracks.len()
        {
            self.cursor = Some(self.tracks.len() - 1);
        }

        if self.shuffle {
            self.sync_shuffle();
            if self.cursor.is_none() {
                let first = self.order[0];
                self.order_pos = 0;
                self.cursor = Some(first);
                return self.tracks.get(first);
            }

            while let Some(prev) = self.trail.pop_back() {
                if prev < self.tracks.len() && Some(prev) != self.cursor {
                    self.move_in_order_to_current(prev);
                    self.cursor = Some(prev);
                    return self.tracks.get(prev);
                }
            }

            if self.repeat == Repeat::All {
                if self.order_pos > 0 {
                    self.order_pos -= 1;
                } else {
                    self.order_pos = self.order.len() - 1;
                }
                let prev = self.order[self.order_pos];
                self.cursor = Some(prev);
                return self.tracks.get(prev);
            }

            return None;
        }

        let Some(cur) = self.cursor else {
            self.cursor = Some(0);
            return self.tracks.first();
        };

        if cur > 0 {
            self.cursor = Some(cur - 1);
            self.tracks.get(cur - 1)
        } else if self.repeat == Repeat::All {
            let last = self.tracks.len() - 1;
            self.cursor = Some(last);
            self.tracks.get(last)
        } else {
            None
        }
    }

    /// Removes the track at `index`.
    ///
    /// Current-track removal semantics (`cursor == Some(cur)`):
    /// - If the queue becomes empty, `cursor` becomes `None`.
    /// - If `index < cur`, `cursor` shifts to `Some(cur - 1)` so the same track stays current.
    /// - If `index > cur`, `cursor` stays `Some(cur)` on the same track.
    /// - If `index == cur` and tracks remain after `index`, `cursor` stays `Some(index)`
    ///   (selecting the immediately following track that shifted into `index`).
    /// - If `index == cur` and the removed track was the last element, `cursor` clamps to
    ///   `Some(tracks.len() - 1)` (the new last track).
    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.tracks.len() {
            return false;
        }

        if self.shuffle {
            self.sync_shuffle();
        }

        let old_cursor = self.cursor.map(|c| c.min(self.tracks.len() - 1));
        self.tracks.remove(index);

        if self.tracks.is_empty() {
            self.clear();
            return true;
        }

        let new_len = self.tracks.len();
        self.cursor = old_cursor.map(|cur| {
            if index < cur {
                cur - 1
            } else if index > cur {
                cur
            } else {
                cur.min(new_len - 1)
            }
        });

        if self.shuffle {
            let mut removed_before_pos = false;
            let mut i = 0;
            while i < self.order.len() {
                if self.order[i] == index {
                    self.order.remove(i);
                    if i < self.order_pos {
                        removed_before_pos = true;
                    }
                } else {
                    if self.order[i] > index {
                        self.order[i] -= 1;
                    }
                    i += 1;
                }
            }
            if removed_before_pos && self.order_pos > 0 {
                self.order_pos -= 1;
            }
            if self.order_pos >= self.order.len() {
                self.order_pos = self.order.len() - 1;
            }

            let mut cleaned_trail = VecDeque::with_capacity(self.trail.len());
            for item in self.trail.drain(..) {
                if item == index {
                    continue;
                }
                let mapped = if item > index { item - 1 } else { item };
                if cleaned_trail.back().copied() != Some(mapped) {
                    cleaned_trail.push_back(mapped);
                }
            }
            if cleaned_trail.back().copied() == self.cursor {
                cleaned_trail.pop_back();
            }
            self.trail = cleaned_trail;

            if let Some(cur) = self.cursor {
                self.align_order_pos_to(cur);
            }
        }

        true
    }

    pub fn clear(&mut self) {
        self.tracks.clear();
        self.cursor = None;
        self.order.clear();
        self.order_pos = 0;
        self.trail.clear();
    }

    pub fn set_shuffle(&mut self, enabled: bool) {
        if self.shuffle == enabled {
            if enabled {
                self.sync_shuffle();
            }
            return;
        }
        self.shuffle = enabled;
        self.trail.clear();
        if enabled {
            let cur = self.cursor.filter(|&c| c < self.tracks.len());
            self.rebuild_order(cur);
        } else {
            self.order.clear();
            self.order_pos = 0;
        }
    }

    pub fn cycle_repeat(&mut self) {
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
    }

    fn normalize(&mut self) {
        let old_cursor = self.cursor;
        let mut clean = Vec::with_capacity(self.tracks.len().min(MAX_QUEUE));
        let mut before_cursor = 0usize;

        for (i, track) in std::mem::take(&mut self.tracks).into_iter().enumerate() {
            if is_valid_track(&track) {
                if old_cursor.is_some_and(|c| i < c) {
                    before_cursor += 1;
                }
                clean.push(clean_track(&track));
            }
        }

        if clean.is_empty() {
            self.clear();
            return;
        }

        match old_cursor {
            Some(_) => {
                let target = before_cursor.min(clean.len() - 1);
                let (window, cursor) = cap_window(clean, target);
                self.tracks = window;
                self.cursor = Some(cursor);
            }
            None => {
                clean.truncate(MAX_QUEUE);
                self.tracks = clean;
                self.cursor = None;
            }
        }

        if self.shuffle {
            self.sync_shuffle();
        } else {
            self.order.clear();
            self.order_pos = 0;
            self.trail.clear();
        }
    }

    fn sync_shuffle(&mut self) {
        self.sanitize_trail();
        let len = self.tracks.len();
        if len == 0 {
            self.order.clear();
            self.order_pos = 0;
            return;
        }

        let cur = self.cursor.filter(|&c| c < len);
        if !is_valid_permutation(&self.order, len) {
            self.rebuild_order(cur);
            return;
        }

        if self.order_pos >= len {
            self.order_pos = 0;
        }
        if let Some(c) = cur
            && self.order[self.order_pos] != c
        {
            self.align_order_pos_to(c);
        }
    }

    fn sanitize_trail(&mut self) {
        let len = self.tracks.len();
        self.trail.retain(|&idx| idx < len);
        while self.trail.len() > MAX_QUEUE {
            self.trail.pop_front();
        }
    }

    fn push_trail(&mut self, idx: usize) {
        if self.trail.back().copied() == Some(idx) {
            return;
        }
        if self.trail.len() >= MAX_QUEUE {
            self.trail.pop_front();
        }
        self.trail.push_back(idx);
    }

    fn rebuild_order(&mut self, start: Option<usize>) {
        let len = self.tracks.len();
        self.order.clear();
        self.order_pos = 0;
        if len == 0 {
            return;
        }

        self.ensure_seeded();
        self.order.reserve(len);
        if let Some(first) = start.filter(|&s| s < len) {
            self.order.push(first);
            for i in 0..len {
                if i != first {
                    self.order.push(i);
                }
            }
            shuffle_slice(&mut self.rng, &mut self.order[1..]);
        } else {
            self.order.extend(0..len);
            shuffle_slice(&mut self.rng, &mut self.order);
        }
    }

    fn move_in_order_to_current(&mut self, target: usize) {
        if self.order_pos > 0 && self.order[self.order_pos - 1] == target {
            self.order_pos -= 1;
            return;
        }
        if let Some(pos) = self.order.iter().position(|&x| x == target) {
            if pos == self.order_pos {
                return;
            }
            self.order.remove(pos);
            if pos < self.order_pos {
                self.order_pos -= 1;
            }
            self.order.insert(self.order_pos, target);
        }
    }

    fn align_order_pos_to(&mut self, target: usize) {
        if self.order.get(self.order_pos) == Some(&target) {
            return;
        }
        if let Some(pos) = self.order.iter().position(|&x| x == target) {
            self.order.remove(pos);
            if pos < self.order_pos {
                self.order_pos -= 1;
            }
            let ins = self.order_pos.min(self.order.len());
            self.order.insert(ins, target);
            self.order_pos = ins;
        }
    }

    fn ensure_seeded(&mut self) {
        if self.rng != 0 {
            return;
        }
        let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ (self.tracks.len() as u64);
        if let Some(c) = self.cursor {
            seed ^= (c as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
        }
        if let Some(first) = self.tracks.first() {
            seed ^= first.id.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        }
        if let Some(last) = self.tracks.last() {
            seed ^= last.id.rotate_left(17);
        }
        self.rng = if seed == 0 { 1 } else { seed };
    }

    fn rand_index(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        self.ensure_seeded();
        (next_u64(&mut self.rng) % (upper as u64)) as usize
    }
}

fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn shuffle_slice(rng: &mut u64, slice: &mut [usize]) {
    for i in (1..slice.len()).rev() {
        let j = (next_u64(rng) % ((i + 1) as u64)) as usize;
        slice.swap(i, j);
    }
}

fn is_valid_permutation(order: &[usize], len: usize) -> bool {
    if order.len() != len {
        return false;
    }
    let mut seen = [false; MAX_QUEUE];
    if len <= MAX_QUEUE {
        for &idx in order {
            if idx >= len || seen[idx] {
                return false;
            }
            seen[idx] = true;
        }
        true
    } else {
        let mut seen_vec = vec![false; len];
        for &idx in order {
            if idx >= len || seen_vec[idx] {
                return false;
            }
            seen_vec[idx] = true;
        }
        true
    }
}

fn cap_window(mut tracks: Vec<Track>, target: usize) -> (Vec<Track>, usize) {
    if tracks.len() <= MAX_QUEUE {
        return (tracks, target);
    }
    if target < MAX_QUEUE {
        tracks.truncate(MAX_QUEUE);
        (tracks, target)
    } else {
        let start = target + 1 - MAX_QUEUE;
        let window = tracks.into_iter().skip(start).take(MAX_QUEUE).collect();
        (window, target - start)
    }
}

fn has_valid_local(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    !bytes.is_empty() && bytes.len() <= MAX_LOCAL_PATH_BYTES && !bytes.contains(&0)
}

fn local_key(track: &Track) -> Option<&Path> {
    track.local.as_deref().filter(|p| has_valid_local(p))
}

fn is_valid_track(track: &Track) -> bool {
    match track.local.as_deref() {
        Some(path) if path.as_os_str().is_empty() => track.id > 0,
        Some(path) => has_valid_local(path),
        None => track.id > 0,
    }
}

fn same_track(a: &Track, b: &Track) -> bool {
    match (local_key(a), local_key(b)) {
        (Some(pa), Some(pb)) => pa == pb,
        (None, None) => a.id > 0 && a.id == b.id,
        _ => false,
    }
}

fn clean_text(raw: &str, max_chars: usize) -> String {
    let needs_clean = raw
        .chars()
        .take(max_chars + 1)
        .enumerate()
        .any(|(i, c)| i >= max_chars || is_disallowed_char(c));
    if !needs_clean {
        return raw.to_string();
    }
    raw.chars()
        .filter(|&c| !is_disallowed_char(c))
        .take(max_chars)
        .collect()
}

fn is_disallowed_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn clean_playlist_name(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !is_disallowed_char(c))
        .take(MAX_PLAYLIST_NAME_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

fn clean_track(track: &Track) -> Track {
    let local = match track.local.as_ref() {
        Some(p) if p.as_os_str().is_empty() => None,
        Some(p) => Some(p.clone()),
        None => None,
    };
    Track {
        id: track.id,
        title: clean_text(&track.title, MAX_TEXT_CHARS),
        artist: clean_text(&track.artist, MAX_TEXT_CHARS),
        artist_id: track.artist_id,
        album: clean_text(&track.album, MAX_TEXT_CHARS),
        album_id: track.album_id,
        duration: track.duration,
        cover: clean_text(&track.cover, MAX_COVER_CHARS),
        explicit: track.explicit,
        readable: track.readable,
        local,
    }
}

fn normalize_unique_tracks(tracks: &mut Vec<Track>, limit: usize) {
    let mut unique: Vec<Track> = Vec::with_capacity(tracks.len().min(limit));
    for track in std::mem::take(tracks) {
        if !is_valid_track(&track) {
            continue;
        }
        let cleaned = clean_track(&track);
        if unique.iter().any(|existing| same_track(existing, &cleaned)) {
            continue;
        }
        unique.push(cleaned);
        if unique.len() >= limit {
            break;
        }
    }
    *tracks = unique;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn deezer_track(id: u64) -> Track {
        Track {
            id,
            title: format!("Track {id}"),
            artist: format!("Artist {}", id % 7),
            duration: 180 + (id as u32 % 120),
            readable: true,
            ..Default::default()
        }
    }

    fn local_track(path: &str) -> Track {
        Track {
            id: 0,
            title: path.to_string(),
            duration: 240,
            readable: true,
            local: Some(PathBuf::from(path)),
            ..Default::default()
        }
    }

    #[test]
    fn favorites_and_history_dedup_order_and_limits() {
        let mut lib = Library::default();
        let invalid = Track::default();
        assert!(!lib.favorite(&invalid));
        assert!(!lib.toggle_favorite(&invalid));
        lib.remember(&invalid);
        assert!(lib.favorites.is_empty());
        assert!(lib.history.is_empty());

        let d1 = deezer_track(10);
        let mut d1_updated = deezer_track(10);
        d1_updated.title = "Track 10 Remastered".into();

        let l1 = local_track("/music/alpha.flac");
        let l2 = local_track("/music/beta.flac");
        let mut l1_meta = local_track("/music/alpha.flac");
        l1_meta.id = 999;

        assert!(lib.toggle_favorite(&d1));
        assert!(lib.favorite(&d1));
        assert!(lib.favorite(&d1_updated));
        assert!(lib.toggle_favorite(&l1));
        assert!(lib.favorite(&l1_meta));
        assert!(!lib.favorite(&l2));
        // Newest on top: [l1, d1]
        assert_eq!(lib.favorites[0], l1);
        assert_eq!(lib.favorites[1], d1);

        // Toggle off via matching identity
        assert!(!lib.toggle_favorite(&l1_meta));
        assert!(!lib.favorite(&l1));
        assert_eq!(lib.favorites, vec![d1]);
        assert!(!lib.toggle_favorite(&d1_updated));
        assert!(lib.favorites.is_empty());

        // Cap favorites at 1000 with newest first
        for id in 1..=1050 {
            assert!(lib.toggle_favorite(&deezer_track(id)));
        }
        assert_eq!(lib.favorites.len(), MAX_FAVORITES);
        assert_eq!(lib.favorites[0].id, 1050);
        assert_eq!(lib.favorites[MAX_FAVORITES - 1].id, 51);
        assert!(!lib.favorite(&deezer_track(50)));

        // History deduplicates and moves replayed item to top, capped at 100
        lib.remember(&l1);
        lib.remember(&l2);
        lib.remember(&l1_meta);
        assert_eq!(lib.history.len(), 2);
        assert_eq!(
            lib.history[0].local,
            Some(PathBuf::from("/music/alpha.flac"))
        );
        assert_eq!(
            lib.history[1].local,
            Some(PathBuf::from("/music/beta.flac"))
        );

        for id in 1..=120 {
            lib.remember(&deezer_track(id));
        }
        assert_eq!(lib.history.len(), MAX_HISTORY);
        assert_eq!(lib.history[0].id, 120);
        assert_eq!(lib.history[MAX_HISTORY - 1].id, 21);
    }

    #[test]
    fn playlists_stable_indices_dedup_and_limits() {
        let mut lib = Library::default();
        assert_eq!(lib.create_playlist(""), None);
        assert_eq!(lib.create_playlist("   \t\n "), None);

        let p0 = lib.create_playlist("  FLAC Favorites  ").unwrap();
        let p1 = lib.create_playlist("Late Night").unwrap();
        assert_eq!((p0, p1), (0, 1));
        assert_eq!(lib.playlists[0].name, "FLAC Favorites");

        let t1 = deezer_track(1);
        let l1 = local_track("/flac/one.flac");
        let l2 = local_track("/flac/two.flac");

        assert!(lib.add_to_playlist(p0, &t1));
        assert!(lib.add_to_playlist(p0, &l1));
        assert!(lib.add_to_playlist(p0, &l2));
        // Duplicate in same playlist rejected, order unchanged
        assert!(!lib.add_to_playlist(p0, &t1));
        assert!(!lib.add_to_playlist(p0, &local_track("/flac/one.flac")));
        // Allowed in another playlist
        assert!(lib.add_to_playlist(p1, &t1));
        assert!(!lib.add_to_playlist(99, &t1));
        assert!(!lib.add_to_playlist(p0, &Track::default()));

        assert_eq!(lib.playlists[p0].tracks, vec![t1, l1, l2.clone()]);
        assert!(lib.remove_from_playlist(p0, 1));
        assert_eq!(lib.playlists[p0].tracks, vec![deezer_track(1), l2]);
        assert!(!lib.remove_from_playlist(p0, 5));
        assert!(!lib.remove_from_playlist(99, 0));

        // Fill playlist tracks up to MAX_PLAYLIST_TRACKS (500)
        for id in 2..=600 {
            let added = lib.add_to_playlist(p1, &deezer_track(id));
            assert_eq!(added, id <= MAX_PLAYLIST_TRACKS as u64);
        }
        assert_eq!(lib.playlists[p1].tracks.len(), MAX_PLAYLIST_TRACKS);

        // Fill playlists up to MAX_PLAYLISTS (50)
        for i in 2..MAX_PLAYLISTS {
            assert_eq!(lib.create_playlist(&format!("List {i}")), Some(i));
        }
        assert_eq!(lib.create_playlist("Overflow"), None);
        assert!(lib.delete_playlist(0));
        assert!(!lib.delete_playlist(MAX_PLAYLISTS));
        assert_eq!(lib.playlists.len(), MAX_PLAYLISTS - 1);
    }

    #[test]
    fn queue_linear_repeat_modes_and_manual_selection() {
        let mut q = Queue::default();
        assert_eq!(q.current(), None);
        assert_eq!(q.advance(true), None);
        assert_eq!(q.previous(), None);

        let tracks: Vec<Track> = (1..=3).map(deezer_track).collect();
        q.replace(tracks.clone(), 0);
        assert_eq!(q.current(), Some(&tracks[0]));
        assert_eq!(q.previous(), None);
        assert_eq!(q.current(), Some(&tracks[0]));

        // Manual selection never truncates or deletes the queue
        assert_eq!(q.select(2), Some(&tracks[2]));
        assert_eq!(q.tracks.len(), 3);
        assert_eq!(q.select(99), None);
        assert_eq!(q.cursor, Some(2));

        // Repeat::Off stops at end and preserves cursor
        assert_eq!(q.advance(true), None);
        assert_eq!(q.cursor, Some(2));
        assert_eq!(q.previous(), Some(&tracks[1]));
        assert_eq!(q.previous(), Some(&tracks[0]));
        assert_eq!(q.previous(), None);

        // Cycle repeat: Off -> All -> One -> Off
        q.cycle_repeat();
        assert_eq!(q.repeat, Repeat::All);
        assert_eq!(q.previous(), Some(&tracks[2]));
        assert_eq!(q.advance(false), Some(&tracks[0]));

        // Repeat::One repeats ONLY on automatic == true
        q.cycle_repeat();
        assert_eq!(q.repeat, Repeat::One);
        assert_eq!(q.advance(true), Some(&tracks[0]));
        assert_eq!(q.advance(true), Some(&tracks[0]));
        assert_eq!(q.advance(false), Some(&tracks[1]));
        assert_eq!(q.advance(true), Some(&tracks[1]));
        assert_eq!(q.advance(false), Some(&tracks[2]));
        assert_eq!(q.advance(false), None);

        q.cycle_repeat();
        assert_eq!(q.repeat, Repeat::Off);
    }

    #[test]
    fn remove_current_and_neighbor_tracks_deterministic_semantics() {
        let mut q = Queue::default();
        assert!(!q.remove(0));

        // Removing the only track clears cursor to None
        q.replace(vec![deezer_track(1)], 0);
        assert!(q.remove(0));
        assert!(q.tracks.is_empty());
        assert_eq!(q.cursor, None);

        // [1, 2, 3, 4, 5], current = index 2 (track 3)
        q.replace((1..=5).map(deezer_track).collect(), 2);

        // Remove before current (index 0): current track 3 shifts to index 1
        assert!(q.remove(0));
        assert_eq!(q.cursor, Some(1));
        assert_eq!(q.current().map(|t| t.id), Some(3));

        // Remove after current (index 3, track 5): current stays index 1 (track 3)
        assert!(q.remove(3));
        assert_eq!(q.cursor, Some(1));
        assert_eq!(q.current().map(|t| t.id), Some(3));

        // Queue is now [2, 3, 4], cursor = 1 (track 3).
        // Remove current mid-queue: cursor stays 1, selecting next track (track 4).
        assert!(q.remove(1));
        assert_eq!(q.cursor, Some(1));
        assert_eq!(q.current().map(|t| t.id), Some(4));

        // Queue is now [2, 4], cursor = 1 (track 4, the last element).
        // Remove current at tail: cursor clamps to new last index 0 (track 2).
        assert!(q.remove(1));
        assert_eq!(q.cursor, Some(0));
        assert_eq!(q.current().map(|t| t.id), Some(2));
    }

    #[test]
    fn queue_bounds_enqueue_and_play_next() {
        let mut q = Queue::default();
        q.enqueue(&deezer_track(1));
        q.enqueue(&deezer_track(2));
        assert_eq!(q.cursor, Some(0));
        q.play_next(&deezer_track(99));
        assert_eq!(
            q.tracks.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![1, 99, 2]
        );
        assert_eq!(q.advance(false).map(|t| t.id), Some(99));

        // Replace with > MAX_QUEUE items and target past 500 preserves target track
        let oversized: Vec<Track> = (1..=650).map(deezer_track).collect();
        q.replace(oversized, 600);
        assert_eq!(q.tracks.len(), MAX_QUEUE);
        assert_eq!(q.current().map(|t| t.id), Some(601));

        // Enqueue ignored when already at MAX_QUEUE
        q.enqueue(&deezer_track(9999));
        assert_eq!(q.tracks.len(), MAX_QUEUE);
        assert!(!q.tracks.iter().any(|t| t.id == 9999));

        // play_next at tail of full queue still plays next within MAX_QUEUE
        q.select(MAX_QUEUE - 1);
        q.play_next(&deezer_track(7777));
        assert_eq!(q.tracks.len(), MAX_QUEUE);
        assert_eq!(q.advance(false).map(|t| t.id), Some(7777));
    }

    #[test]
    fn shuffle_permutation_history_and_play_next() {
        let mut q = Queue::default();
        let n = 25usize;
        q.replace((1..=n as u64).map(deezer_track).collect(), 3);
        q.set_shuffle(true);

        let mut visited = vec![q.current().unwrap().id];
        for _ in 1..n {
            let next = q.advance(true).expect("must visit all tracks").id;
            assert!(!visited.contains(&next), "duplicate track in shuffle cycle");
            visited.push(next);
        }
        assert_eq!(visited.len(), n);
        // Repeat::Off stops after full shuffled permutation
        assert_eq!(q.advance(true), None);

        // Walk backward through the exact shuffled history
        for expected in visited[..n - 1].iter().rev() {
            assert_eq!(q.previous().map(|t| t.id), Some(*expected));
        }
        assert_eq!(q.previous(), None);

        // play_next while shuffled plays immediately on next advance
        q.play_next(&deezer_track(999));
        assert_eq!(q.advance(false).map(|t| t.id), Some(999));
    }

    #[test]
    fn serde_roundtrip_defaults_and_normalize_corrupted_data() {
        // Empty JSON uses serde defaults cleanly
        let empty: Library = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Library::default());

        // Lowercase repeat alias compatibility
        let q: Queue = serde_json::from_str(r#"{"repeat":"one","shuffle":true}"#).unwrap();
        assert_eq!(q.repeat, Repeat::One);
        assert!(q.shuffle);

        // Construct bloated & corrupted deserialized library
        let mut lib = Library::default();
        lib.favorites.push(Track::default()); // invalid
        lib.favorites.push(deezer_track(5));
        lib.favorites.push(deezer_track(5)); // duplicate
        for id in 10..1200 {
            lib.favorites.push(deezer_track(id));
        }

        for id in 1..=150 {
            lib.history.push(deezer_track(id));
            lib.history.push(deezer_track(id));
        }

        lib.playlists.push(Playlist {
            name: "   \n\t ".into(),
            tracks: vec![deezer_track(1)],
        });
        for i in 0..60 {
            let mut tracks: Vec<Track> = (1..=530).map(deezer_track).collect();
            tracks.insert(0, Track::default());
            tracks.insert(2, deezer_track(1));
            lib.playlists.push(Playlist {
                name: format!("  Playlist {i} "),
                tracks,
            });
        }

        lib.queue.tracks = vec![
            Track::default(),
            local_track("bad\0path.flac"),
            deezer_track(42),
            local_track("/good/song.flac"),
        ];
        lib.queue.cursor = Some(999);
        lib.queue.shuffle = true;

        let raw = serde_json::to_string(&lib).unwrap();
        let mut restored: Library = serde_json::from_str(&raw).unwrap();
        restored.normalize();

        assert_eq!(restored.favorites.len(), MAX_FAVORITES);
        assert_eq!(restored.favorites[0].id, 5);
        assert_eq!(restored.favorites[1].id, 10);

        assert_eq!(restored.history.len(), MAX_HISTORY);
        assert_eq!(restored.playlists.len(), MAX_PLAYLISTS);
        assert_eq!(restored.playlists[0].name, "Playlist 0");
        assert_eq!(restored.playlists[0].tracks.len(), MAX_PLAYLIST_TRACKS);

        assert_eq!(restored.queue.tracks.len(), 2);
        assert_eq!(restored.queue.cursor, Some(1));
        assert_eq!(
            restored.queue.current().and_then(|t| t.local.clone()),
            Some(PathBuf::from("/good/song.flac"))
        );

        // Second roundtrip preserves normalized equality including local paths
        let clean_json = serde_json::to_string(&restored).unwrap();
        let roundtripped: Library = serde_json::from_str(&clean_json).unwrap();
        assert_eq!(roundtripped, restored);

        // Corrupted cursor on empty queue resets to None
        let mut empty_cursor: Library =
            serde_json::from_str(r#"{"queue":{"tracks":[],"cursor":7}}"#).unwrap();
        empty_cursor.normalize();
        assert_eq!(empty_cursor.queue.cursor, None);
    }

    #[test]
    fn ten_thousand_transitions_invariants() {
        let mut q = Queue::default();
        q.replace((1..=40).map(deezer_track).collect(), 0);
        q.set_shuffle(true);
        q.repeat = Repeat::All;

        // First verify 10,000 pure shuffled Repeat::All transitions never repeat back-to-back
        let mut prev_id = q.current().unwrap().id;
        let mut counts = [0usize; 41];
        for _ in 0..10_000 {
            let cur_id = q.advance(true).unwrap().id;
            assert_ne!(cur_id, prev_id, "back-to-back track across shuffle step");
            counts[cur_id as usize] += 1;
            prev_id = cur_id;
        }
        for count in &counts[1..] {
            assert!(*count >= 200, "every track must be visited regularly");
        }

        // Now run 10,000 mixed operations (advance, previous, select, enqueue, play_next, remove, toggles)
        let mut rng = 0x1234_5678_9ABC_DEF0u64;
        for step in 0..10_000u64 {
            let op = next_u64(&mut rng) % 10;
            match op {
                0..=3 => {
                    let _ = q.advance(step % 2 == 0);
                }
                4..=5 => {
                    let _ = q.previous();
                }
                6 => {
                    if !q.tracks.is_empty() {
                        let idx = (next_u64(&mut rng) as usize) % q.tracks.len();
                        assert!(q.select(idx).is_some());
                    }
                }
                7 => {
                    q.enqueue(&deezer_track(1000 + step));
                }
                8 => {
                    q.play_next(&local_track(&format!("/music/step_{step}.flac")));
                }
                _ => {
                    if step % 9 == 0 {
                        q.set_shuffle(!q.shuffle);
                    } else if step % 5 == 0 {
                        q.cycle_repeat();
                    } else if !q.tracks.is_empty() {
                        let idx = (next_u64(&mut rng) as usize) % q.tracks.len();
                        assert!(q.remove(idx));
                    }
                }
            }

            assert!(q.tracks.len() <= MAX_QUEUE);
            if q.tracks.is_empty() {
                assert_eq!(q.cursor, None);
                assert_eq!(q.current(), None);
            } else {
                let c = q.cursor.expect("non-empty queue keeps valid cursor");
                assert!(c < q.tracks.len());
                assert!(q.current().is_some());
                if q.shuffle {
                    assert!(is_valid_permutation(&q.order, q.tracks.len()));
                    assert_eq!(q.order[q.order_pos], c);
                }
            }
        }
    }
}
