//! Pure in-memory library, playlist, history, favorites, and playback queue data structures.
//! Contains no network or filesystem I/O; persistence is handled externally via `serde`.

use riff_protocol::catalog::Track;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;

mod smart;

pub const MAX_QUEUE: usize = 500;
pub const MAX_HISTORY: usize = 100;
pub const MAX_PLAYLISTS: usize = 50;
pub const MAX_PLAYLIST_TRACKS: usize = 500;
pub const MAX_FAVORITES: usize = 1000;

/// Upcoming Smart Shuffle recommendations at any one time.
const MAX_SUGGESTIONS: usize = 6;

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
    /// Shuffle that keeps the same song, artist and album apart. Implies `shuffle`.
    pub smart: bool,
    pub repeat: Repeat,

    #[serde(skip)]
    anchor: Anchor,
    #[serde(skip)]
    order: Vec<usize>,
    #[serde(skip)]
    order_pos: usize,
    #[serde(skip)]
    trail: VecDeque<usize>,
    #[serde(skip)]
    rng: u64,
    #[serde(skip)]
    smart_rng: u64,
    /// Row of the last explicit "play next" that has not started yet.
    #[serde(skip)]
    pinned: Option<usize>,
    /// Rows inserted by `add_suggestions` that the user has not made their own.
    #[serde(skip)]
    suggestions: Vec<usize>,
}

// Audio can outlive its row. In that case the cursor denotes one of the
// neighbours of the gap, never a second copy of the playing song.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
enum Anchor {
    #[default]
    Current,
    Next,
    Previous,
}

impl PartialEq for Queue {
    fn eq(&self, other: &Self) -> bool {
        self.tracks == other.tracks
            && self.cursor == other.cursor
            && self.shuffle == other.shuffle
            && self.smart == other.smart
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
        self.anchor = Anchor::Current;
        self.pinned = None;
        self.suggestions.clear();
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

    pub fn selected_index(&self) -> Option<usize> {
        self.cursor.filter(|_| self.anchor == Anchor::Current)
    }

    /// The track last chosen with `play_next` or `move_next`, until it starts or the choice is
    /// dropped. It survives changes of the shuffle mode, but is not saved.
    pub fn pinned_next(&self) -> Option<&Track> {
        self.tracks.get(self.pinned?)
    }

    /// Resume at the cursor without reshuffling the remaining tracks.
    pub fn resume(&mut self) -> Option<&Track> {
        self.anchor = Anchor::Current;
        if self.pinned == self.cursor {
            self.pinned = None;
        }
        self.current()
    }

    /// Skip unavailable rows in either direction. A failed skip must leave
    /// both the visible cursor and the shuffle history where they were.
    pub fn step_playable(&mut self, forward: bool, automatic: bool) -> Option<&Track> {
        if self.tracks.iter().all(Track::playable) {
            return if forward {
                self.advance(automatic)
            } else {
                self.previous()
            };
        }
        let before = (
            self.cursor,
            self.anchor,
            self.order_pos,
            self.order.clone(),
            self.trail.clone(),
            self.rng,
            self.smart_rng,
            self.pinned,
        );
        // Repeat-all can reshuffle at the boundary, so also allow a full
        // pass through the new order. Never retry repeat-one on a skipped row.
        for attempt in 0..self.tracks.len() * 2 {
            let candidate = if forward {
                self.advance(automatic && attempt == 0)
            } else {
                self.previous()
            };
            let Some(track) = candidate else { break };
            if track.playable() {
                if self.shuffle && attempt > 0 {
                    self.trail.retain(|&i| self.tracks[i].playable());
                }
                return self.current();
            }
        }
        (
            self.cursor,
            self.anchor,
            self.order_pos,
            self.order,
            self.trail,
            self.rng,
            self.smart_rng,
            self.pinned,
        ) = before;
        None
    }

    /// Manually selects `index` without removing any tracks from the queue.
    pub fn select(&mut self, index: usize) -> Option<&Track> {
        if index >= self.tracks.len() {
            return None;
        }
        let prev = self.selected_index().filter(|&c| c < self.tracks.len());
        self.cursor = Some(index);
        self.anchor = Anchor::Current;
        self.pinned = None;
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

    /// Mixes up to 6 of `tracks`, best first, into the upcoming Smart Shuffle order. They must be
    /// playable, new to the queue, and local or online like the current track.
    ///
    /// The rows are temporary: `clear_suggestions` takes them out again, while moving one or
    /// choosing it as "play next" makes it an ordinary row.
    pub fn add_suggestions(&mut self, tracks: &[Track]) {
        let Some(current) = self.selected_index().filter(|&c| c < self.tracks.len()) else {
            return;
        };
        if !self.smart || !self.shuffle || self.tracks.len() >= MAX_QUEUE {
            return;
        }
        self.sync_shuffle();
        self.ensure_smart_seeded();

        let local = local_key(&self.tracks[current]).is_some();
        let mut candidates: Vec<Track> = Vec::new();
        for track in tracks.iter().filter(|t| is_valid_track(t)).map(clean_track) {
            let mut known = self.tracks.iter().chain(&candidates);
            if track.playable()
                && local_key(&track).is_some() == local
                && !known.any(|t| same_song(t, &track))
            {
                candidates.push(track);
            }
        }

        // Continue behind "play next" and the recommendations that are still to come.
        let mut base = self.order_pos;
        let mut upcoming = 0;
        for pos in self.order_pos + 1..self.order.len() {
            if self.is_suggestion(self.order[pos]) {
                base = pos;
                upcoming += 1;
            } else if self.pinned == Some(self.order[pos]) {
                base = base.max(pos - 1);
            }
        }
        let mut first = upcoming == 0;
        while upcoming < MAX_SUGGESTIONS && self.tracks.len() < MAX_QUEUE && !candidates.is_empty()
        {
            // Behind the third, fourth or fifth row, or behind the last one if a short remainder
            // has no recommendation yet.
            let mut slots: Vec<usize> = (base + 1..self.order.len())
                .filter(|&pos| self.tracks[self.order[pos]].playable())
                .map(|pos| pos + 1)
                .take(5)
                .collect();
            let too_close = if first {
                slots.len().saturating_sub(1).min(2)
            } else {
                slots.len().min(2)
            };
            slots.drain(..too_close);
            if slots.is_empty() {
                break;
            }
            let turn = (next_u64(&mut self.smart_rng) % slots.len() as u64) as usize;
            slots.rotate_left(turn);

            let playable = |row: &usize| self.tracks[*row].playable();
            let fits = |track: &Track, slot: usize| {
                let before = self.order[..slot].iter().copied().rfind(playable);
                let after = self.order[slot..].iter().copied().find(playable);
                let mut neighbours = before.into_iter().chain(after);
                !neighbours.any(|row| same_artist(&self.tracks[row], track))
            };
            let (pick, slot) = candidates
                .iter()
                .enumerate()
                .find_map(|(i, track)| {
                    let slot = slots.iter().copied().find(|&slot| fits(track, slot))?;
                    Some((i, slot))
                })
                .unwrap_or((0, slots[0]));

            let row = self.tracks.len();
            self.tracks.push(candidates.remove(pick));
            self.suggestions.push(row);
            self.order.insert(slot, row);
            base = slot;
            upcoming += 1;
            first = false;
        }
    }

    pub fn is_suggestion(&self, index: usize) -> bool {
        self.suggestions.contains(&index)
    }

    pub fn has_suggestions(&self) -> bool {
        !self.suggestions.is_empty()
    }

    /// Removes the rows added by `add_suggestions`. If one of them is playing, the queue goes on
    /// from the gap it leaves, as after `remove`.
    pub fn clear_suggestions(&mut self) {
        let mut rows = std::mem::take(&mut self.suggestions);
        rows.sort_unstable();
        for row in rows.into_iter().rev() {
            self.remove(row);
        }
    }

    /// In a full queue, gives up a recommendation so that the user's own row fits.
    fn make_room(&mut self) {
        if self.tracks.len() < MAX_QUEUE {
            return;
        }
        let rows = self.suggestions.iter().copied();
        if let Some(row) = rows.max_by_key(|&row| (self.cursor != Some(row), row)) {
            self.remove(row);
        }
    }

    /// Points the queue at `playing`, which became audible while the queue was being edited, so
    /// that it is neither skipped nor repeated. Without such a row nothing changes.
    pub fn sync_playing(&mut self, playing: &Track) {
        let is_playing = |track: &Track| same_track(track, playing);
        let selected = self.selected_index().and_then(|row| self.tracks.get(row));
        if selected.is_some_and(is_playing) {
            return;
        }
        let mut next = self.clone();
        // Not `automatic`: repeat-one would stay on the current row, which is already ruled out.
        if next.step_playable(true, false).is_some_and(is_playing) {
            *self = next;
            return;
        }
        // Of several copies, prefer one that is still ahead in the list.
        let len = self.tracks.len();
        let from = self.cursor.unwrap_or(0).min(len);
        let found = (from..len)
            .chain(0..from)
            .find(|&row| is_playing(&self.tracks[row]));
        if let Some(row) = found {
            let pinned = self.pinned.filter(|&pinned| pinned != row);
            self.select(row);
            self.pinned = pinned;
            self.restore_pinned();
        }
    }

    /// Reattaches a queue that was set aside for a DJ set while `playing` is still audible. If
    /// the queue does not contain it, the next step resumes the row the queue was left at.
    pub fn restore_after_dj(&mut self, playing: &Track) {
        if self.tracks.iter().any(|track| same_track(track, playing)) {
            self.sync_playing(playing);
        } else if self.cursor.is_some() || self.tracks.is_empty() {
            self.anchor = Anchor::Next;
        }
    }

    /// Appends `track` to the end of the queue if valid and under `MAX_QUEUE`.
    pub fn enqueue(&mut self, track: &Track) {
        if !is_valid_track(track) {
            return;
        }
        self.make_room();
        if self.tracks.len() >= MAX_QUEUE {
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
            self.restore_pinned();
        } else if self.shuffle && self.smart {
            self.ensure_smart_seeded();
            let slot = smart::insertion_slot(
                &self.tracks,
                &self.order,
                self.order_pos,
                new_idx,
                &mut self.smart_rng,
            );
            self.order.insert(slot, new_idx);
        } else if self.shuffle {
            let mut first = self.order_pos + 1;
            // Stay behind an explicit "play next".
            if self.pinned.is_some() && self.order.get(first).copied() == self.pinned {
                first += 1;
            }
            let slots = (self.order.len() + 1).saturating_sub(first);
            let insert_at = (first + self.rand_index(slots)).min(self.order.len());
            self.order.insert(insert_at, new_idx);
        }
    }

    /// Inserts `track` immediately after the current track (and next in shuffle order), bounded to `MAX_QUEUE`.
    pub fn play_next(&mut self, track: &Track) {
        if !is_valid_track(track) {
            return;
        }
        self.make_room();
        let clean = clean_track(track);
        if self.tracks.is_empty() {
            self.tracks.push(clean);
            self.cursor = Some(0);
            self.trail.clear();
            if self.shuffle {
                self.order = vec![0];
                self.order_pos = 0;
            }
            // Next only if the audio of a cleared queue still plays, otherwise already current.
            self.pinned = (self.anchor == Anchor::Next).then_some(0);
            return;
        }

        if !self.cursor.is_some_and(|c| c < self.tracks.len()) {
            if self.tracks.len() >= MAX_QUEUE {
                self.remove(MAX_QUEUE - 1);
            }
            self.tracks.insert(0, clean);
            for row in &mut self.suggestions {
                *row += 1;
            }
            self.cursor = Some(0);
            if self.shuffle {
                self.rebuild_order(Some(0));
            }
            self.pinned = (self.anchor == Anchor::Next).then_some(0);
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
        let offset = usize::from(self.anchor != Anchor::Next);
        let ins = cur + offset;
        self.tracks.insert(ins, clean);
        self.pinned = Some(ins);
        for row in &mut self.suggestions {
            *row += usize::from(*row >= ins);
        }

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
            let pos = (self.order_pos + offset).min(self.order.len());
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

        if self.anchor == Anchor::Next {
            return self.resume();
        }
        if automatic && self.repeat == Repeat::One && self.anchor == Anchor::Current {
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
            return self.resume();
        }

        if self.shuffle {
            self.sync_shuffle();
            let Some(cur) = self.cursor else {
                let first = self.order[0];
                self.order_pos = 0;
                self.cursor = Some(first);
                return self.resume();
            };

            if self.order_pos + 1 < self.order.len() {
                if self.anchor == Anchor::Current {
                    self.push_trail(cur);
                }
                self.order_pos += 1;
                let next = self.order[self.order_pos];
                self.cursor = Some(next);
                return self.resume();
            }

            if self.repeat == Repeat::All {
                if self.tracks.len() > 1 && self.anchor == Anchor::Current {
                    self.push_trail(cur);
                }
                self.rebuild_order(None);
                if self.order.len() > 1 && self.order[0] == cur {
                    self.order.swap(0, 1);
                }
                let next = self.order[0];
                self.cursor = Some(next);
                return self.resume();
            }

            return None;
        }

        let Some(cur) = self.cursor else {
            self.cursor = Some(0);
            return self.resume();
        };

        if cur + 1 < self.tracks.len() {
            self.cursor = Some(cur + 1);
            self.resume()
        } else if self.repeat == Repeat::All {
            self.cursor = Some(0);
            self.resume()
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

        if self.anchor == Anchor::Previous {
            return self.resume();
        }

        if self.shuffle {
            self.sync_shuffle();
            if self.cursor.is_none() {
                let first = self.order[0];
                self.order_pos = 0;
                self.cursor = Some(first);
                return self.resume();
            }

            while let Some(prev) = self.trail.pop_back() {
                if prev < self.tracks.len() && Some(prev) != self.cursor {
                    self.move_in_order_to_current(prev);
                    self.cursor = Some(prev);
                    return self.resume();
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
                return self.resume();
            }

            return None;
        }

        let Some(cur) = self.cursor else {
            self.cursor = Some(0);
            return self.resume();
        };

        if cur > 0 {
            self.cursor = Some(cur - 1);
            self.resume()
        } else if self.repeat == Repeat::All {
            let last = self.tracks.len() - 1;
            self.cursor = Some(last);
            self.resume()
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
    /// - When the playing row disappears, keep the next track in playback order
    ///   (including shuffle), or the previous one at the end of the queue.
    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.tracks.len() {
            return false;
        }

        if self.shuffle {
            self.sync_shuffle();
        }

        let old_cursor = self.cursor.map(|c| c.min(self.tracks.len() - 1));
        self.tracks.remove(index);
        self.pinned = self
            .pinned
            .filter(|&row| row != index)
            .map(|row| row - usize::from(index < row));
        self.suggestions.retain(|&row| row != index);
        for row in &mut self.suggestions {
            *row -= usize::from(index < *row);
        }

        if self.tracks.is_empty() {
            self.clear();
            return true;
        }

        let new_len = self.tracks.len();
        if old_cursor == Some(index) {
            let pos = if self.shuffle { self.order_pos } else { index };
            self.anchor = if pos < new_len {
                Anchor::Next
            } else {
                Anchor::Previous
            };
        }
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
            if old_cursor == Some(index) {
                self.cursor = Some(self.order[self.order_pos]);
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

    /// Moves the existing track at `from` so that it ends up at index `to`.
    ///
    /// The current track, the upcoming shuffle order and the shuffle back-history all keep
    /// referring to the same queue entries, even when the queue contains duplicate tracks.
    /// Returns `false` (leaving the queue untouched) if either index is out of bounds.
    pub fn move_track(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tracks.len() || to >= self.tracks.len() {
            return false;
        }

        let track = self.tracks.remove(from);
        self.tracks.insert(to, track);
        if self.pinned == Some(from) && from != to {
            self.pinned = None;
        }
        if from != to {
            self.suggestions.retain(|&row| row != from);
        }

        let indices = self
            .cursor
            .iter_mut()
            .chain(&mut self.pinned)
            .chain(&mut self.suggestions)
            .chain(&mut self.order)
            .chain(&mut self.trail);
        for idx in indices {
            *idx = index_after_move(*idx, from, to);
        }
        true
    }

    /// Moves the existing track at `index` immediately after the current track (and next in
    /// shuffle order), without adding or dropping any tracks.
    ///
    /// If there is no current track, the entry moves to the front so that the next `advance`
    /// starts with it. Returns `false` (leaving the queue untouched) if `index` is out of bounds
    /// or already current.
    pub fn move_next(&mut self, index: usize) -> bool {
        let len = self.tracks.len();
        let current = self.cursor.filter(|&c| c < len);
        if current == Some(index) && self.anchor != Anchor::Current {
            self.anchor = Anchor::Next;
            self.pinned = Some(index);
            self.suggestions.retain(|&row| row != index);
            return true;
        }
        if index >= len || current == Some(index) {
            return false;
        }

        self.cursor = current;
        if self.shuffle {
            self.sync_shuffle();
        }

        let to = match current {
            Some(cur) if self.anchor == Anchor::Next => cur - usize::from(index < cur),
            // Taking out an earlier entry shifts the current track down by one.
            Some(cur) if index < cur => cur,
            Some(cur) => cur + 1,
            None => 0,
        };
        self.move_track(index, to);
        self.pinned = Some(to);
        self.suggestions.retain(|&row| row != to);

        if self.shuffle {
            self.schedule_next_in_order(to);
        }
        if self.anchor == Anchor::Next {
            self.cursor = Some(to);
        }
        true
    }

    /// Absolute rows in the order they are played: the whole shuffle cycle including the played
    /// and current rows, or the list order without (a usable) shuffle.
    pub fn playback_rows(&self) -> Vec<usize> {
        if self.shuffle && is_valid_permutation(&self.order, self.tracks.len()) {
            self.order.clone()
        } else {
            (0..self.tracks.len()).collect()
        }
    }

    /// Moves an entry between two positions of `playback_rows`.
    ///
    /// With shuffle only the playback order changes. As in `move_track`, the cursor stays on its
    /// row, also when that is a neighbour of a gap. A moved suggestion becomes an ordinary row,
    /// and "play next" is dropped if the entry passes it or ends up in front of it. Returns
    /// `false` (leaving the queue untouched) for invalid positions or an inconsistent queue.
    pub fn move_in_playback(&mut self, from: usize, to: usize) -> bool {
        if !self.shuffle {
            return self.move_track(from, to);
        }
        let len = self.tracks.len();
        if from >= len || to >= len || !is_valid_permutation(&self.order, len) {
            return false;
        }
        let position = |row: usize| self.order.iter().position(|&r| r == row);
        let current = self.cursor.map(position);
        if current == Some(None) {
            return false;
        }
        if from == to {
            return true;
        }

        let current = current.flatten();
        let moved_current = current.map(|pos| index_after_move(pos, from, to));
        let keeps_pinned = self.pinned.and_then(position).is_some_and(|pin| {
            // The cursor moves back when an entry lands between it and the pinned row.
            index_after_move(pin, from, to) == pin
                && (current.is_some_and(|pos| pos > pin) || moved_current >= current)
        });
        if !keeps_pinned {
            self.pinned = None;
        }
        let row = self.order.remove(from);
        self.order.insert(to, row);
        self.order_pos = moved_current.unwrap_or(0);
        self.suggestions.retain(|&r| r != row);
        true
    }

    /// Selects the entry at `pos` of `playback_rows`. Unlike `select`, this keeps the shuffle
    /// order, so that playback goes on with the rows displayed after it.
    pub fn select_in_playback(&mut self, pos: usize) -> Option<&Track> {
        let len = self.tracks.len();
        if !self.shuffle || !is_valid_permutation(&self.order, len) {
            return self.select(pos);
        }
        let row = *self.order.get(pos)?;
        let previous = self.selected_index().filter(|&c| c < len);
        if previous != Some(row) {
            self.sanitize_trail();
            if let Some(previous) = previous {
                self.push_trail(previous);
            }
            let next = self.order.get(pos + 1).copied();
            self.pinned = self.pinned.filter(|&pinned| next == Some(pinned));
        }
        self.cursor = Some(row);
        self.order_pos = pos;
        self.resume()
    }

    /// Makes the explicit "play next" follow the current track again after a new order.
    fn restore_pinned(&mut self) {
        if let Some(row) = self.pinned
            && !self.move_next(row)
        {
            self.pinned = None;
        }
    }

    /// Destination of "play next" in the displayed list.
    pub fn next_slot(&self) -> usize {
        self.cursor
            .map_or(0, |i| i + usize::from(self.anchor != Anchor::Next))
    }

    pub fn clear(&mut self) {
        if self.cursor.is_some() {
            self.anchor = Anchor::Next;
        }
        self.tracks.clear();
        self.cursor = None;
        self.pinned = None;
        self.suggestions.clear();
        self.order.clear();
        self.order_pos = 0;
        self.trail.clear();
    }

    /// Turning shuffle off also turns off `smart`; turning it on keeps `smart` as it is.
    pub fn set_shuffle(&mut self, enabled: bool) {
        if !enabled {
            self.clear_suggestions();
        }
        self.smart &= enabled;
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
        self.restore_pinned();
    }

    /// Turning `smart` on also turns on shuffle; turning it off leaves ordinary shuffle.
    /// Tracks already played in this cycle stay played, only the upcoming ones are reordered.
    pub fn set_smart(&mut self, enabled: bool) {
        if !enabled {
            self.clear_suggestions();
        }
        if !self.shuffle {
            self.smart = enabled;
            if enabled {
                self.set_shuffle(true);
            }
            return;
        }
        self.sync_shuffle();
        if self.smart == enabled {
            return;
        }
        self.smart = enabled;
        let current = self.cursor.filter(|&c| c < self.tracks.len());
        self.shuffle_upcoming(current.map_or(0, |_| self.order_pos + 1));
        self.restore_pinned();
    }

    pub fn cycle_repeat(&mut self) {
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
    }

    fn normalize(&mut self) {
        self.clear_suggestions();
        self.smart &= self.shuffle;
        let old_cursor = self.cursor;
        let old_len = self.tracks.len();
        let mut clean = Vec::with_capacity(old_len.min(MAX_QUEUE));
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
        if self.tracks.len() != old_len {
            // Rows were dropped, so the index may mean another track.
            self.pinned = None;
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

        self.order.reserve(len);
        if let Some(first) = start.filter(|&s| s < len) {
            self.order.push(first);
            for i in 0..len {
                if i != first {
                    self.order.push(i);
                }
            }
            self.shuffle_upcoming(1);
        } else {
            self.order.extend(0..len);
            self.shuffle_upcoming(0);
        }
    }

    /// Shuffles `order[from..]` in the active mode.
    fn shuffle_upcoming(&mut self, from: usize) {
        // `tracks` is public, so its bound is not guaranteed here.
        if !self.smart || self.tracks.len() > MAX_QUEUE {
            self.ensure_seeded();
            if let Some(upcoming) = self.order.get_mut(from..) {
                shuffle_slice(&mut self.rng, upcoming);
            }
            return;
        }
        self.ensure_smart_seeded();
        let mut history: Vec<usize> = self.trail.iter().copied().collect();
        history.extend(self.cursor.filter(|c| self.trail.back() != Some(c)));
        history.retain(|&row| row < self.tracks.len());
        if let Some(upcoming) = self.order.get_mut(from..) {
            smart::arrange(&self.tracks, &history, upcoming, &mut self.smart_rng);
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

    /// Places `target` right after the current track in a synced shuffle order, or first if
    /// there is no current track.
    fn schedule_next_in_order(&mut self, target: usize) {
        self.order.retain(|&idx| idx != target);
        // Removing `target` may have shifted the current track, so locate it again.
        let current_pos = self
            .cursor
            .and_then(|cur| self.order.iter().position(|&idx| idx == cur));
        self.order_pos = current_pos.unwrap_or(0);
        let next_pos = current_pos.map_or(0, |pos| pos + usize::from(self.anchor != Anchor::Next));
        self.order.insert(next_pos, target);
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

    fn ensure_smart_seeded(&mut self) {
        if self.smart_rng == 0 {
            self.smart_rng = smart::entropy();
        }
    }

    fn rand_index(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        self.ensure_seeded();
        (next_u64(&mut self.rng) % (upper as u64)) as usize
    }
}

/// Returns where the entry at `idx` ends up once the entry at `from` has been moved to `to`.
fn index_after_move(idx: usize, from: usize, to: usize) -> usize {
    if idx == from {
        to
    } else if from < idx && idx <= to {
        idx - 1
    } else if to <= idx && idx < from {
        idx + 1
    } else {
        idx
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

fn same_text(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && a.to_lowercase() == b.to_lowercase()
}

fn same_artist(a: &Track, b: &Track) -> bool {
    (a.artist_id > 0 && a.artist_id == b.artist_id) || same_text(&a.artist, &b.artist)
}

/// Also recognizes another release of the same recording.
fn same_song(a: &Track, b: &Track) -> bool {
    same_track(a, b) || (same_text(&a.title, &b.title) && same_artist(a, b))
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

    fn queue_of(ids: &[u64], index: usize) -> Queue {
        let mut q = Queue::default();
        q.replace(ids.iter().copied().map(deezer_track).collect(), index);
        q
    }

    fn ids(q: &Queue) -> Vec<u64> {
        q.tracks.iter().map(|t| t.id).collect()
    }

    #[test]
    fn removal_follows_playback_order_and_consumes_the_successor_only_once() {
        let mut q = queue_of(&[1, 2, 3], 2);
        q.set_shuffle(true);
        q.order = vec![2, 0, 1];
        assert!(q.remove(2));
        assert_eq!(q.selected_index(), None);
        assert_eq!(q.advance(true).unwrap().id, 1);
        assert_eq!(q.advance(true).unwrap().id, 2);
        assert_eq!(q.advance(true), None);
        assert_eq!(q.previous().unwrap().id, 1);
    }

    #[test]
    fn play_next_fills_a_removed_row_before_the_old_successor() {
        for shuffle in [false, true] {
            let mut base = queue_of(&[1, 2, 3, 4], 1);
            if shuffle {
                base.set_shuffle(true);
                base.order = vec![1, 2, 3, 0];
            }
            assert!(base.remove(1));
            let mut inserted = base.clone();
            inserted.play_next(&deezer_track(5));
            assert_eq!(inserted.advance(false).unwrap().id, 5);
            assert_eq!(inserted.advance(true).unwrap().id, 3);
            for index in [0, 2] {
                let mut moved = base.clone();
                let chosen = moved.tracks[index].id;
                assert!(moved.move_next(index));
                assert_eq!(moved.tracks[moved.next_slot()].id, chosen);
                assert_eq!(moved.advance(false).unwrap().id, chosen);
                assert_eq!(moved.advance(true).unwrap().id, 3);
            }
        }
    }

    #[test]
    fn removing_duplicates_and_the_last_track_never_marks_a_neighbour_playing() {
        let mut q = queue_of(&[1, 1, 2], 0);
        q.remove(0);
        assert_eq!(q.selected_index(), None);
        q.remove(0);
        assert_eq!(q.advance(true).unwrap().id, 2);
        q.remove(0);
        q.enqueue(&deezer_track(7));
        assert_eq!(q.advance(true).unwrap().id, 7);
        q.enqueue(&deezer_track(8));
        q.advance(true);
        q.remove(1);
        assert_eq!(q.selected_index(), None);
        assert!(q.advance(true).is_none());
        assert_eq!(q.clone().previous().unwrap().id, 7);
        q.enqueue(&deezer_track(9));
        assert_eq!(q.advance(true).unwrap().id, 9);
    }

    #[test]
    fn unavailable_rows_are_skipped_without_losing_the_last_playable_position() {
        for shuffle in [false, true] {
            let mut q = queue_of(&[1, 2, 3, 4], 0);
            q.tracks[1].readable = false;
            q.tracks[3].readable = false;
            if shuffle {
                q.set_shuffle(true);
                q.order = vec![0, 1, 2, 3];
            }
            assert_eq!(q.step_playable(true, true).unwrap().id, 3);
            assert_eq!(q.step_playable(true, false), None);
            assert_eq!(q.current().unwrap().id, 3);
            assert_eq!(q.step_playable(false, false).unwrap().id, 1);
            q.repeat = Repeat::All;
            for track in &mut q.tracks {
                track.readable = false;
            }
            let order = q.order.clone();
            assert_eq!(q.step_playable(true, true), None);
            assert_eq!(q.current().unwrap().id, 1);
            assert_eq!(q.order, order);
        }
    }

    /// Asserts that `op` is rejected without changing any state, including shuffle internals.
    fn assert_rejected(q: &mut Queue, op: impl FnOnce(&mut Queue) -> bool) {
        let before = q.clone();
        assert!(!op(q));
        assert_eq!(*q, before);
        assert_eq!(q.order, before.order);
        assert_eq!(q.order_pos, before.order_pos);
        assert_eq!(q.trail, before.trail);
    }

    #[test]
    fn move_track_preserves_entry_identity_with_duplicates() {
        const IDS: [u64; 6] = [1, 2, 1, 1, 2, 3];

        for shuffle in [false, true] {
            for from in 0..IDS.len() {
                for to in 0..IDS.len() {
                    let mut q = queue_of(&IDS, 2);
                    q.set_shuffle(shuffle);
                    for _ in 0..3 {
                        assert!(q.advance(false).is_some());
                    }
                    let before = q.clone();

                    assert!(q.move_track(from, to));

                    // `entries[i]` is the original index of the entry now at index `i`
                    let mut entries: Vec<usize> = (0..IDS.len()).collect();
                    let moved = entries.remove(from);
                    entries.insert(to, moved);

                    let expected_ids: Vec<u64> = entries.iter().map(|&e| IDS[e]).collect();
                    assert_eq!(ids(&q), expected_ids);
                    assert_eq!(q.cursor.map(|c| entries[c]), before.cursor);
                    assert_eq!(q.shuffle, shuffle);
                    assert_eq!(q.order_pos, before.order_pos);
                    let order: Vec<usize> = q.order.iter().map(|&i| entries[i]).collect();
                    assert_eq!(order, before.order);
                    let trail: VecDeque<usize> = q.trail.iter().map(|&i| entries[i]).collect();
                    assert_eq!(trail, before.trail);
                }
            }
        }
    }

    #[test]
    fn move_track_keeps_shuffled_playback_sequence() {
        let mut q = queue_of(&[1, 2, 3, 4, 5, 6, 7, 8], 0);
        q.set_shuffle(true);
        for _ in 0..4 {
            assert!(q.advance(false).is_some());
        }

        let mut moved = q.clone();
        assert!(moved.move_track(0, 7));
        assert!(moved.move_track(5, 1));
        let current = moved.cursor.unwrap();
        assert!(moved.move_track(current, 3));

        // Walk back to the start of the history, then forward to the end of the order
        let walk = |q: &mut Queue| {
            let mut played = vec![q.current().unwrap().id];
            while let Some(track) = q.previous() {
                played.push(track.id);
            }
            while let Some(track) = q.advance(false) {
                played.push(track.id);
            }
            played
        };
        assert_eq!(walk(&mut moved), walk(&mut q));
    }

    #[test]
    fn move_operations_reject_invalid_indices() {
        let mut empty = Queue::default();
        assert_rejected(&mut empty, |q| q.move_track(0, 0));
        assert_rejected(&mut empty, |q| q.move_next(0));

        for shuffle in [false, true] {
            let mut q = queue_of(&[1, 2, 2, 3], 1);
            q.set_shuffle(shuffle);
            assert!(q.advance(false).is_some());
            let current = q.cursor.unwrap();

            assert_rejected(&mut q, |q| q.move_track(4, 0));
            assert_rejected(&mut q, |q| q.move_track(0, 4));
            assert_rejected(&mut q, |q| q.move_track(usize::MAX, usize::MAX));
            assert_rejected(&mut q, |q| q.move_next(4));
            assert_rejected(&mut q, |q| q.move_next(usize::MAX));
            assert_rejected(&mut q, |q| q.move_next(current));
        }
    }

    #[test]
    fn move_next_linear_places_entry_after_current() {
        // (index, resulting ids, resulting cursor) while track 3 at index 2 is current
        let cases: [(usize, [u64; 5], usize); 4] = [
            (0, [2, 3, 1, 4, 5], 1),
            (1, [1, 3, 2, 4, 5], 1),
            (3, [1, 2, 3, 4, 5], 2),
            (4, [1, 2, 3, 5, 4], 2),
        ];
        for (index, expected, cursor) in cases {
            let mut q = queue_of(&[1, 2, 3, 4, 5], 2);
            assert!(q.move_next(index));
            assert_eq!(ids(&q), expected);
            assert_eq!(q.cursor, Some(cursor));
            let next = expected[cursor + 1];
            assert_eq!(q.advance(false).map(|t| t.id), Some(next));
            assert_eq!(q.previous().map(|t| t.id), Some(3));
        }

        // A duplicate of the current track is a separate entry and can be scheduled
        let mut q = queue_of(&[1, 2, 1], 0);
        assert!(q.move_next(2));
        assert_eq!(ids(&q), vec![1, 1, 2]);
        assert_eq!(q.cursor, Some(0));
    }

    #[test]
    fn move_next_shuffle_schedules_upcoming_and_played_tracks() {
        let all: Vec<u64> = (1..=10).collect();
        let mut base = queue_of(&all, 4);
        base.set_shuffle(true);
        let mut history = vec![base.current().unwrap().id];
        for _ in 0..4 {
            history.push(base.advance(false).unwrap().id);
        }
        let current = base.current().unwrap().id;
        let upcoming: Vec<u64> = base.order[base.order_pos + 1..]
            .iter()
            .map(|&i| base.tracks[i].id)
            .collect();

        for target in all.into_iter().filter(|&id| id != current) {
            let mut q = base.clone();
            let index = q.tracks.iter().position(|t| t.id == target).unwrap();
            assert!(q.move_next(index));
            assert_eq!(q.current().map(|t| t.id), Some(current));
            assert_eq!(q.tracks[q.cursor.unwrap() + 1].id, target);

            // The target plays next, and going back walks the untouched history
            let mut back = q.clone();
            assert_eq!(back.advance(false).map(|t| t.id), Some(target));
            for expected in history.iter().rev() {
                assert_eq!(back.previous().map(|t| t.id), Some(*expected));
            }
            assert_eq!(back.previous(), None);

            // Remaining upcoming tracks keep their relative order and play exactly once
            let mut expected = vec![target];
            expected.extend(upcoming.iter().copied().filter(|&id| id != target));
            let mut played = Vec::new();
            while let Some(track) = q.advance(false) {
                played.push(track.id);
            }
            assert_eq!(played, expected);
        }
    }

    #[test]
    fn move_next_at_capacity_keeps_every_track() {
        let all: Vec<u64> = (1..=MAX_QUEUE as u64).collect();
        for shuffle in [false, true] {
            for (current, index) in [(0, MAX_QUEUE - 1), (MAX_QUEUE - 1, 0)] {
                let mut q = queue_of(&all, current);
                q.set_shuffle(shuffle);
                assert!(q.move_next(index));

                assert_eq!(q.current().map(|t| t.id), Some(all[current]));
                let mut sorted = ids(&q);
                sorted.sort_unstable();
                assert_eq!(sorted, all);
                if shuffle {
                    assert!(is_valid_permutation(&q.order, MAX_QUEUE));
                }
                assert_eq!(q.advance(false).map(|t| t.id), Some(all[index]));
            }
        }
    }

    #[test]
    fn move_next_without_current_or_shuffle_order() {
        // With no current track (or a stale cursor) the entry becomes the first to play
        for shuffle in [false, true] {
            for cursor in [None, Some(99)] {
                let mut q = queue_of(&[1, 2, 3], 0);
                q.set_shuffle(shuffle);
                q.cursor = cursor;
                assert!(q.move_next(2));
                assert_eq!(ids(&q), vec![3, 1, 2]);
                assert_eq!(q.current(), None);
                assert_eq!(q.advance(false).map(|t| t.id), Some(3));
            }
        }

        // Shuffle order is not serialized, so a restored queue has to rebuild it first
        let mut saved = queue_of(&[1, 2, 3, 4], 1);
        saved.set_shuffle(true);
        let raw = serde_json::to_string(&saved).unwrap();
        let mut q: Queue = serde_json::from_str(&raw).unwrap();
        assert!(q.move_next(3));
        assert_eq!(ids(&q), vec![1, 2, 4, 3]);
        assert_eq!(q.advance(false).map(|t| t.id), Some(4));
        assert_eq!(q.previous().map(|t| t.id), Some(2));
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

    fn pinned_id(q: &Queue) -> Option<u64> {
        q.pinned_next().map(|t| t.id)
    }

    fn row_of(q: &Queue, id: u64) -> usize {
        q.tracks.iter().position(|t| t.id == id).unwrap()
    }

    fn seeded(len: u64, index: usize, seed: u64) -> Queue {
        let mut q = queue_of(&(1..=len).collect::<Vec<_>>(), index);
        q.rng = seed;
        q.smart_rng = seed;
        q
    }

    /// Off, random, smart, random, smart, off, smart, off.
    const SWITCHES: [fn(&mut Queue); 8] = [
        |q| q.set_shuffle(false),
        |q| q.set_shuffle(true),
        |q| q.set_smart(true),
        |q| q.set_smart(false),
        |q| q.set_smart(true),
        |q| q.set_shuffle(false),
        |q| q.set_smart(true),
        |q| q.set_shuffle(false),
    ];

    #[test]
    fn play_next_survives_mode_switches_and_queue_edits() {
        for seed in 1..=8 {
            for existing in [false, true] {
                for start in 0..SWITCHES.len() {
                    let mut q = seeded(12, 5, seed);
                    for switch in &SWITCHES[..=start] {
                        switch(&mut q);
                    }
                    let chosen = if existing { 11 } else { 900 };
                    if existing {
                        assert!(q.move_next(row_of(&q, chosen)));
                    } else {
                        q.play_next(&deezer_track(chosen));
                    }
                    for (step, switch) in SWITCHES.iter().cycle().skip(start).take(9).enumerate() {
                        q.enqueue(&deezer_track(100 + step as u64));
                        assert_eq!(q.clone().advance(false).unwrap().id, chosen);
                        if step < 4 {
                            assert!(q.remove(row_of(&q, 1 + step as u64)));
                        }
                        switch(&mut q);
                        assert_eq!(q.selected_index(), q.cursor);
                        assert_eq!(q.current().unwrap().id, 6);
                        assert_eq!(pinned_id(&q), Some(chosen));
                        assert_eq!(q.clone().advance(true).unwrap().id, chosen);
                        assert_eq!(q.tracks[q.next_slot()].id, chosen);
                    }
                    let len = q.tracks.len();
                    let mut rest = vec![q.current().unwrap().id];
                    while let Some(track) = q.advance(true) {
                        rest.push(track.id);
                    }
                    rest.sort_unstable();
                    rest.dedup();
                    assert!(rest.len() <= len && rest.contains(&chosen));
                    assert_eq!(q.pinned_next(), None, "it has been played");
                }
            }
        }
    }

    #[test]
    fn play_next_in_the_gap_survives_mode_switches() {
        for seed in 1..=8 {
            for index in [0, 3, 5] {
                for start in 0..SWITCHES.len() {
                    for existing in [false, true] {
                        let mut q = seeded(6, index, seed);
                        for switch in &SWITCHES[..=start] {
                            switch(&mut q);
                        }
                        assert!(q.remove(index));
                        assert_ne!(q.anchor, Anchor::Current);
                        let chosen = if existing { q.tracks[1].id } else { 900 };
                        if existing {
                            assert!(q.move_next(1));
                        } else {
                            q.play_next(&deezer_track(chosen));
                        }
                        for switch in SWITCHES.iter().cycle().skip(start).take(9) {
                            switch(&mut q);
                            assert_eq!(q.selected_index(), None, "the gap stays");
                            assert_eq!(pinned_id(&q), Some(chosen));
                            let mut next = q.clone();
                            assert_eq!(next.advance(true).unwrap().id, chosen);
                            assert_eq!(next.pinned_next(), None);
                        }
                    }
                }
            }
        }

        // A cleared queue whose audio still plays: the only row is next, not current.
        let mut q = queue_of(&[1], 0);
        assert!(q.remove(0));
        q.play_next(&deezer_track(2));
        q.enqueue(&deezer_track(3));
        q.set_smart(true);
        assert_eq!(pinned_id(&q), Some(2));
        assert_eq!(q.advance(true).unwrap().id, 2);
        assert_eq!(q.pinned_next(), None);
    }

    #[test]
    fn play_next_is_forgotten_when_it_no_longer_applies() {
        for mode in &SWITCHES[..3] {
            let mut pinned = seeded(8, 2, 7);
            mode(&mut pinned);
            assert!(pinned.move_next(6));
            assert_eq!(pinned_id(&pinned), Some(7));
            let row = row_of(&pinned, 7);
            let forgets = |act: &dyn Fn(&mut Queue)| {
                let mut q = pinned.clone();
                act(&mut q);
                assert_eq!(q.pinned_next(), None);
                q.set_shuffle(!q.shuffle);
                assert_eq!(q.pinned_next(), None);
            };
            forgets(&|q| assert!(q.advance(true).is_some()));
            forgets(&|q| assert!(q.step_playable(true, false).is_some()));
            forgets(&|q| assert!(q.remove(row)));
            forgets(&|q| assert!(q.move_track(row, 7)));
            forgets(&|q| assert!(q.select(0).is_some()));
            forgets(&|q| assert!(q.select(row).is_some()));
            forgets(&|q| q.replace(vec![deezer_track(7), deezer_track(1)], 0));
            forgets(&|q| q.clear());

            let mut q = pinned.clone();
            assert_eq!(q.select(99), None);
            assert!(!q.move_track(row, 99) && !q.remove(99) && !q.move_next(99));
            assert!(q.move_track(row, row) && q.move_track(0, 1));
            q.normalize();
            assert_eq!(pinned_id(&q), Some(7), "nothing happened to that track");
            q.play_next(&deezer_track(50));
            assert_eq!(pinned_id(&q), Some(50), "the last request wins");

            // Going back does not start it, and a failed skip changes nothing.
            let mut q = pinned.clone();
            q.previous();
            assert_eq!(pinned_id(&q), Some(7));
            for track in &mut q.tracks {
                track.readable = false;
            }
            assert_eq!(q.step_playable(true, false), None);
            assert_eq!(pinned_id(&q), Some(7));

            // `tracks` is public, so the row may be gone.
            q.tracks.truncate(1);
            q.set_shuffle(!q.shuffle);
            q.set_smart(!q.smart);
            assert!(q.advance(true).is_none() || q.cursor == Some(0));

            let raw = serde_json::to_string(&pinned).unwrap();
            assert!(!raw.contains("pinned"));
            let restored: Queue = serde_json::from_str(&raw).unwrap();
            assert_eq!(restored, pinned);
            assert_eq!(restored.pinned_next(), None);
        }

        let mut q = Queue::default();
        q.play_next(&deezer_track(1));
        assert_eq!(q.selected_index(), Some(0));
        assert_eq!(q.pinned_next(), None, "it is already current");
    }

    #[test]
    fn enqueue_without_play_next_uses_every_upcoming_slot_as_before() {
        for seed in 1..=200 {
            let mut q = seeded(9, 0, seed);
            q.set_shuffle(true);
            q.advance(true);
            let mut rng = q.rng;
            let slots = q.order.len() - q.order_pos;
            let offset = (next_u64(&mut rng) % slots as u64) as usize;
            let mut expected = q.order.clone();
            expected.insert(q.order_pos + 1 + offset, 9);
            q.enqueue(&deezer_track(50));
            assert_eq!((q.order, q.rng), (expected, rng));
        }
    }

    #[test]
    fn play_next_matches_a_simple_model_under_random_edits() {
        let mut rng = 0x0DD_BA11u64;
        let mut q = seeded(30, 0, 3);
        let mut expected = None;
        for step in 0..3_000u64 {
            let len = q.tracks.len();
            let row = (next_u64(&mut rng) % len.max(1) as u64) as usize;
            let id = 1000 + step;
            let mut switched = false;
            match next_u64(&mut rng) % 16 {
                0..=2 => drop(q.advance(step % 2 == 0).cloned()),
                3 => drop(q.previous().cloned()),
                4 => {
                    if q.select(row).is_some() {
                        expected = None;
                    }
                }
                5..=6 => q.enqueue(&deezer_track(id)),
                7 => {
                    q.play_next(&deezer_track(id));
                    expected = Some(id);
                }
                8 => {
                    let id = q.tracks.get(row).map(|t| t.id);
                    if q.move_next(row) {
                        expected = id;
                    }
                }
                9 => {
                    let to = (next_u64(&mut rng) % len.max(1) as u64) as usize;
                    let id = q.tracks.get(row).map(|t| t.id);
                    if q.move_track(row, to) && row != to && id == expected {
                        expected = None;
                    }
                }
                10..=11 => {
                    let id = q.tracks.get(row).map(|t| t.id);
                    if q.remove(row) && id == expected {
                        expected = None;
                    }
                }
                12 => q.cycle_repeat(),
                13 => {
                    q.set_shuffle(!q.shuffle);
                    switched = true;
                }
                _ => {
                    q.set_smart(!q.smart);
                    switched = q.shuffle;
                }
            }
            let playing = q.selected_index().map(|i| q.tracks[i].id);
            if playing == expected {
                expected = None;
            }
            assert_eq!(pinned_id(&q), expected, "step {step}");
            if switched && expected.is_some() {
                assert_eq!(q.clone().advance(false).map(|t| t.id), expected);
            }
            assert!(q.cursor.is_none_or(|c| c < q.tracks.len()));
            if q.shuffle && !q.tracks.is_empty() {
                assert!(is_valid_permutation(&q.order, q.tracks.len()));
                assert_eq!(Some(q.order[q.order_pos]), q.cursor);
            }
        }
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

    fn solo(id: u64) -> Track {
        Track {
            artist: format!("Solo {id}"),
            ..deezer_track(id)
        }
    }

    fn picks(range: std::ops::Range<u64>) -> Vec<Track> {
        range.map(solo).collect()
    }

    /// A Smart Shuffle queue of `len` rows by different artists, playing the first.
    fn smart_queue(len: u64, seed: u64) -> Queue {
        let mut q = Queue::default();
        q.replace(picks(1..len + 1), 0);
        q.smart_rng = seed;
        q.set_smart(true);
        q
    }

    fn suggested(q: &Queue) -> Vec<u64> {
        let rows = (0..q.tracks.len()).filter(|&row| q.is_suggestion(row));
        rows.map(|row| q.tracks[row].id).collect()
    }

    #[test]
    fn suggestions_are_spaced_and_clear_restores_the_queue() {
        for seed in 1..=50 {
            for len in 1..=40 {
                let mut q = smart_queue(len, seed);
                let before = q.clone();
                q.add_suggestions(&picks(1000..1020));
                let positions: Vec<usize> = (0..q.order.len())
                    .filter(|&pos| q.is_suggestion(q.order[pos]))
                    .collect();
                let rest = len - 1;
                assert_eq!(positions.is_empty(), rest == 0);
                assert_eq!(q.has_suggestions(), rest > 0);
                assert!(positions.len() <= MAX_SUGGESTIONS);
                assert!(len < 40 || positions.len() == MAX_SUGGESTIONS);
                let mut last = 0;
                for (i, &pos) in positions.iter().enumerate() {
                    let gap = (pos - last - 1) as u64;
                    assert!((3..=5).contains(&gap) || (i == 0 && gap == rest));
                    last = pos;
                }
                assert!(is_valid_permutation(&q.order, q.tracks.len()));
                assert_eq!(q.tracks[..len as usize], before.tracks[..]);
                q.clear_suggestions();
                assert!(!q.has_suggestions());
                assert_eq!((&q, &q.order), (&before, &before.order));
            }
        }
    }

    #[test]
    fn suggestions_need_smart_shuffle_and_a_current_row() {
        let picks = picks(1000..1010);
        let mut plain = queue_of(&[1, 2, 3], 0);
        plain.add_suggestions(&picks);
        plain.set_shuffle(true);
        plain.add_suggestions(&picks);
        assert_eq!(ids(&plain), [1, 2, 3]);

        let mut gap = smart_queue(5, 1);
        gap.remove(0);
        gap.add_suggestions(&picks);
        assert_eq!(gap.tracks.len(), 4);

        let mut empty = Queue::default();
        empty.set_smart(true);
        empty.add_suggestions(&picks);
        assert!(empty.tracks.is_empty());

        let mut played = smart_queue(5, 1);
        while played.advance(true).is_some() {}
        played.add_suggestions(&picks);
        assert_eq!(played.tracks.len(), 5);

        let mut full = smart_queue(MAX_QUEUE as u64 - 2, 1);
        full.add_suggestions(&picks);
        full.add_suggestions(&picks);
        assert_eq!((full.tracks.len(), full.suggestions.len()), (MAX_QUEUE, 2));
    }

    #[test]
    fn suggestions_are_new_playable_and_from_the_same_source() {
        let mut q = smart_queue(30, 1);
        let unreadable = Track {
            readable: false,
            ..solo(1001)
        };
        let other_release = Track {
            id: 1002,
            ..q.tracks[4].clone()
        };
        let mut offered = vec![
            Track::default(),
            unreadable,
            other_release,
            local_track("/a.flac"),
            solo(3),
            solo(1003),
            solo(1003),
        ];
        q.add_suggestions(&offered);
        assert_eq!(suggested(&q), [1003]);
        offered.push(solo(1004));
        q.add_suggestions(&offered);
        assert_eq!(suggested(&q), [1003, 1004]);

        q.replace((0..9).map(|i| local_track(&format!("/{i}"))).collect(), 0);
        assert!(!q.has_suggestions());
        q.add_suggestions(&[solo(1), local_track("/1"), local_track("/new")]);
        assert_eq!(q.suggestions, [9]);
        assert_eq!(q.tracks[9], local_track("/new"));
    }

    #[test]
    fn suggestions_avoid_neighbours_by_the_same_artist() {
        for seed in 1..=50 {
            let mut q = smart_queue(30, seed);
            for track in &mut q.tracks {
                track.artist = format!("Artist {}", track.id % 3);
            }
            let mut offered = picks(1000..1040);
            for track in &mut offered {
                track.artist = format!("ARTIST {}", track.id % 4);
            }
            q.add_suggestions(&offered);
            assert_eq!(q.suggestions.len(), MAX_SUGGESTIONS);
            for pair in q.order.windows(2) {
                if q.is_suggestion(pair[0]) || q.is_suggestion(pair[1]) {
                    assert!(!same_artist(&q.tracks[pair[0]], &q.tracks[pair[1]]));
                }
            }
        }
        // Unavoidable, but still better than nothing.
        let mut q = smart_queue(10, 1);
        for track in &mut q.tracks {
            track.artist = "Solo 1000".into();
        }
        q.add_suggestions(&[solo(1000)]);
        assert_eq!(suggested(&q), [1000]);
    }

    #[test]
    fn suggestions_stay_behind_play_next() {
        for seed in 1..=50 {
            for len in 1..=8 {
                let mut q = smart_queue(len, seed);
                q.play_next(&solo(900));
                q.add_suggestions(&picks(1000..1010));
                assert!(q.has_suggestions());
                assert_eq!(q.clone().advance(true).unwrap().id, 900);
                q.play_next(&solo(901));
                assert!(suggested(&q).iter().all(|&id| id >= 1000));
                q.clear_suggestions();
                assert_eq!(pinned_id(&q), Some(901));
                assert_eq!(q.tracks.len() as u64, len + 2);
                assert_eq!(q.advance(true).unwrap().id, 901);
                assert_eq!(q.advance(true).unwrap().id, 900);
            }
        }
    }

    #[test]
    fn moving_or_choosing_a_suggestion_keeps_it() {
        let mut q = smart_queue(20, 1);
        q.add_suggestions(&picks(1000..1003));
        assert_eq!(suggested(&q), [1000, 1001, 1002]);
        assert!(q.move_track(20, 20));
        assert!(q.is_suggestion(20), "staying put is no choice");
        assert!(q.move_track(20, 3));
        assert_eq!(suggested(&q), [1001, 1002]);
        assert!(q.move_next(row_of(&q, 1001)));
        assert_eq!(suggested(&q), [1002]);
        // In the gap, the row the cursor points at can be chosen as well.
        let row = row_of(&q, 1002);
        q.select(row);
        assert!(q.is_suggestion(row));
        q.anchor = Anchor::Next;
        assert!(q.move_next(row));
        assert!(!q.has_suggestions());
        q.clear_suggestions();
        assert_eq!(q.tracks.len(), 23);
    }

    #[test]
    fn clearing_the_playing_suggestion_continues_with_its_successor() {
        const OFF: [fn(&mut Queue); 3] = [
            |q| q.clear_suggestions(),
            |q| q.set_smart(false),
            |q| q.set_shuffle(false),
        ];
        for off in OFF {
            let mut q = smart_queue(12, 1);
            q.add_suggestions(&picks(1000..1003));
            while !q.is_suggestion(q.cursor.unwrap()) {
                q.advance(true).unwrap();
            }
            let next = q.clone().advance(true).unwrap().id;
            off(&mut q);
            assert!(!q.has_suggestions());
            assert_eq!(ids(&q), (1..=12).collect::<Vec<_>>());
            assert_eq!(q.selected_index(), None);
            assert_eq!(q.advance(true).unwrap().id, next);
        }
        // Nothing follows it.
        let mut q = smart_queue(2, 1);
        q.add_suggestions(&picks(1000..1003));
        q.advance(true);
        assert_eq!(q.advance(true).unwrap().id, 1000);
        q.clear_suggestions();
        assert_eq!(q.advance(true), None);
        assert_eq!(q.previous().unwrap().id, 2);
    }

    #[test]
    fn suggestions_give_way_to_user_rows_and_are_not_saved() {
        for next in [false, true] {
            let mut q = smart_queue(MAX_QUEUE as u64 - 2, 1);
            q.add_suggestions(&picks(1000..1003));
            for id in 2000..2002 {
                if next {
                    q.play_next(&solo(id));
                } else {
                    q.enqueue(&solo(id));
                }
            }
            assert!(!q.has_suggestions());
            assert_eq!(q.tracks.len(), MAX_QUEUE);
            let ids = ids(&q);
            assert!((1..MAX_QUEUE as u64 - 1).all(|id| ids.contains(&id)));
        }

        let mut q = smart_queue(10, 1);
        q.add_suggestions(&picks(1000..1003));
        let mut lib = Library {
            queue: q.clone(),
            ..Library::default()
        };
        lib.normalize();
        assert_eq!(lib.queue.tracks.len(), 10);
        let mut saved = q.clone();
        saved.clear_suggestions();
        let saved = serde_json::to_string(&saved).unwrap();
        assert!(!saved.contains("suggestions") && !saved.contains("Solo 1000"));
        q.clear();
        assert!(!q.has_suggestions());
    }

    #[test]
    fn suggestions_follow_their_rows_under_random_edits() {
        let mut rng = 0x5EEDu64;
        let mut q = smart_queue(30, 3);
        let mut mine = ids(&q);
        for step in 0..5_000u64 {
            let len = q.tracks.len().max(1) as u64;
            let op = next_u64(&mut rng) % 14;
            let row = (next_u64(&mut rng) % len) as usize;
            let to = (next_u64(&mut rng) % len) as usize;
            let id = q.tracks.get(row).map(|t| t.id);
            let new = 10_000 + step;
            match op {
                0..=2 => drop(q.advance(true).cloned()),
                3 => drop(q.previous().cloned()),
                4 => drop(q.select(row).cloned()),
                5 => {
                    q.enqueue(&solo(new));
                    mine.push(new);
                }
                6 => {
                    q.play_next(&solo(new));
                    mine.push(new);
                }
                7 => {
                    if q.move_next(row) {
                        mine.extend(id);
                    }
                }
                8 => {
                    if q.move_track(row, to) && row != to {
                        mine.extend(id);
                    }
                }
                9 | 10 => {
                    if q.remove(row) {
                        mine.retain(|&m| Some(m) != id);
                    }
                }
                11 if step % 5 == 0 => q.set_smart(!q.smart),
                12 if step % 7 == 0 => q.set_shuffle(!q.shuffle),
                _ => {
                    let first = 100_000 + step * 10;
                    q.add_suggestions(&picks(first..first + 10));
                }
            }
            mine.sort_unstable();
            mine.dedup();
            for (row, track) in q.tracks.iter().enumerate() {
                assert_eq!(q.is_suggestion(row), !mine.contains(&track.id), "{step}");
            }
            let mut cleared = q.clone();
            cleared.clear_suggestions();
            assert_eq!(pinned_id(&cleared), pinned_id(&q));
            let mut left = ids(&cleared);
            left.sort_unstable();
            assert_eq!(left, mine);
            assert!(cleared.cursor.is_none_or(|c| c < cleared.tracks.len()));
            if cleared.shuffle && !cleared.tracks.is_empty() {
                assert!(is_valid_permutation(&cleared.order, cleared.tracks.len()));
            }
        }
    }

    #[test]
    fn sync_playing_steps_or_selects_without_repeating() {
        let mut q = queue_of(&[2, 1, 2, 3], 1);
        q.sync_playing(&deezer_track(1));
        assert_eq!(q.selected_index(), Some(1));
        q.sync_playing(&deezer_track(99));
        assert_eq!(q.selected_index(), Some(1));
        q.sync_playing(&deezer_track(2));
        assert_eq!(q.selected_index(), Some(2), "the next copy, not the first");
        assert_eq!(q.advance(true).unwrap().id, 3);

        // The new "play next" came too late for the track that has already started.
        const MODES: [fn(&mut Queue); 3] = [|_| {}, |q| q.set_shuffle(true), |q| q.set_smart(true)];
        for mode in MODES {
            for repeat in [Repeat::Off, Repeat::All, Repeat::One] {
                let mut q = queue_of(&[1, 2, 3, 4, 5], 0);
                q.repeat = repeat;
                mode(&mut q);
                let playing = q.clone().advance(false).unwrap().clone();
                q.play_next(&deezer_track(50));
                q.sync_playing(&playing);
                assert_eq!(q.current(), Some(&playing));
                assert_eq!(pinned_id(&q), Some(50));
                assert_eq!(q.advance(false).unwrap().id, 50);

                q.play_next(&deezer_track(60));
                q.sync_playing(&deezer_track(60));
                assert_eq!((q.current().unwrap().id, pinned_id(&q)), (60, None));
            }
        }

        // The started row is the one that the gap points at.
        let mut q = queue_of(&[1, 2, 3], 0);
        q.remove(0);
        q.sync_playing(&deezer_track(2));
        assert_eq!(q.selected_index(), Some(0));
        assert_eq!(q.advance(true).unwrap().id, 3);

        let mut empty = Queue::default();
        empty.sync_playing(&deezer_track(1));
        assert_eq!(empty, Queue::default());
    }

    #[test]
    fn queue_resumes_after_dj() {
        let mut q = queue_of(&[1, 2, 3], 1);
        q.play_next(&deezer_track(50));
        q.set_smart(true);
        let mut found = q.clone();
        found.restore_after_dj(&deezer_track(50));
        assert_eq!((found.current().unwrap().id, pinned_id(&found)), (50, None));
        let mut same = q.clone();
        same.restore_after_dj(&deezer_track(2));
        assert_eq!(same.advance(true).unwrap().id, 50);

        q.restore_after_dj(&deezer_track(99));
        assert_eq!((q.selected_index(), pinned_id(&q)), (None, Some(50)));
        assert_eq!(q.advance(true).unwrap().id, 2);
        assert_eq!(q.advance(true).unwrap().id, 50);

        // Rows added to an empty queue wait for the audible track to end.
        let mut empty = Queue::default();
        empty.restore_after_dj(&deezer_track(99));
        empty.enqueue(&deezer_track(1));
        assert_eq!(empty.selected_index(), None);
        assert_eq!(empty.advance(true).unwrap().id, 1);

        // Nothing has been chosen in this queue yet.
        let mut unset = queue_of(&[1, 2], 0);
        unset.cursor = None;
        unset.restore_after_dj(&deezer_track(99));
        assert_eq!(unset.advance(true).unwrap().id, 1);
    }

    /// Rows 0..5 with ids 1..=5, played as 3, 1, 5, 2, 4 and standing at `pos`.
    fn shuffled(pos: usize) -> Queue {
        let mut q = queue_of(&[1, 2, 3, 4, 5], 0);
        q.shuffle = true;
        q.order = vec![2, 0, 4, 1, 3];
        q.order_pos = pos;
        q.cursor = Some(q.order[pos]);
        q
    }

    fn playback_ids(q: &Queue) -> Vec<u64> {
        let rows = q.playback_rows();
        rows.into_iter().map(|row| q.tracks[row].id).collect()
    }

    #[test]
    fn playback_rows_show_the_whole_cycle() {
        let mut q = smart_queue(12, 5);
        q.play_next(&solo(3));
        q.add_suggestions(&picks(1000..1003));
        q.advance(true);
        let before = (q.rng, q.smart_rng, q.order.clone());
        assert_eq!(q.playback_rows(), q.order);
        assert_eq!((q.rng, q.smart_rng, q.order.clone()), before);
        let shown = playback_ids(&q);
        for id in &shown[q.order_pos + 1..] {
            assert_eq!(q.advance(true).unwrap().id, *id);
        }
        q.set_shuffle(false);
        assert_eq!(q.playback_rows(), (0..q.tracks.len()).collect::<Vec<_>>());
    }

    #[test]
    fn move_in_playback_changes_only_the_shuffle_order() {
        for smart in [false, true] {
            for (pos, from, to) in (0..125).map(|i| (i / 25, i / 5 % 5, i % 5)) {
                let mut q = shuffled(pos);
                q.smart = smart;
                q.trail = [1, 3].into();
                let before = q.clone();
                let mut expected = q.playback_rows();
                let row = expected.remove(from);
                expected.insert(to, row);

                assert!(q.move_in_playback(from, to));
                assert_eq!(q.playback_rows(), expected);
                assert_eq!((&q, &q.trail), (&before, &before.trail));
                assert_eq!(Some(q.order[q.order_pos]), q.cursor);
                let next = expected.get(q.order_pos + 1).copied();
                q.advance(true);
                assert_eq!(q.cursor, next.or(before.cursor));
            }
        }

        let mut linear = queue_of(&[1, 2, 3], 0);
        assert!(linear.move_in_playback(2, 0));
        assert_eq!((ids(&linear), linear.cursor), (vec![3, 1, 2], Some(1)));
    }

    #[test]
    fn step_playable_follows_a_move_in_playback() {
        let mut q = shuffled(1);
        q.tracks[1].readable = false;
        assert!(q.move_in_playback(3, 2));
        assert!(q.move_in_playback(4, 3));
        assert_eq!(playback_ids(&q), [3, 1, 2, 4, 5]);
        assert_eq!(q.step_playable(true, true).unwrap().id, 4);
        assert_eq!(q.step_playable(true, true).unwrap().id, 5);
        assert_eq!(q.step_playable(true, true), None);
        assert_eq!(q.step_playable(false, false).unwrap().id, 4);
        assert_eq!(q.step_playable(false, false).unwrap().id, 1);
    }

    #[test]
    fn select_in_playback_continues_with_the_displayed_rows() {
        for (pos, target, next) in [(0, 2, 2), (3, 1, 5)] {
            let mut q = shuffled(pos);
            let (from, rows, rng) = (q.current().unwrap().id, q.playback_rows(), q.rng);
            let clicked = q.select_in_playback(target).unwrap().id;
            assert_eq!(clicked, playback_ids(&q)[target]);
            assert_eq!((q.playback_rows(), q.rng), (rows, rng));

            let mut back = q.clone();
            assert_eq!(back.previous().unwrap().id, from);
            assert_eq!(back.advance(true).unwrap().id, clicked);

            assert_eq!(q.advance(true).unwrap().id, next);
            assert_eq!(q.previous().unwrap().id, clicked);
            assert_eq!(q.previous().unwrap().id, from);
        }

        let mut q = shuffled(1);
        assert!(q.select_in_playback(1).is_some());
        assert!(q.trail.is_empty(), "already playing");

        let mut linear = queue_of(&[1, 2, 3], 0);
        assert_eq!(linear.select_in_playback(1).unwrap().id, 2);
        assert_eq!(linear.advance(true).unwrap().id, 3);
    }

    #[test]
    fn playback_edits_keep_play_next_only_while_it_is_next() {
        // 3, [1], 5 (pinned), 2, 4
        let mut pinned = shuffled(1);
        pinned.pinned = Some(4);
        for (from, to, kept) in [
            (3, 4, true),
            (2, 2, true),
            (2, 3, false),
            (4, 2, false),
            (0, 4, false),
            (0, 1, false),
            (1, 0, false),
            (1, 3, false),
        ] {
            let mut q = pinned.clone();
            assert!(q.move_in_playback(from, to));
            assert_eq!(q.pinned.is_some(), kept, "{from} -> {to}");
            assert!(!kept || q.advance(true).unwrap().id == 5);
        }
        for (pos, kept) in [(0, false), (1, true), (2, false), (3, false)] {
            let mut q = pinned.clone();
            assert!(q.select_in_playback(pos).is_some());
            assert_eq!(q.pinned.is_some(), kept, "{pos}");
        }

        // After a step back the pinned row is still ahead, but not adjacent.
        let mut q = shuffled(0);
        q.pinned = Some(4);
        assert!(q.move_in_playback(1, 0));
        assert_eq!((q.pinned, q.order_pos), (Some(4), 1));
    }

    #[test]
    fn playback_edits_around_a_gap() {
        // The playing 1 disappears, leaving 3, gap, 5, 2, 4.
        let mut gap = shuffled(1);
        assert!(gap.remove(0));
        assert_eq!(playback_ids(&gap), [3, 5, 2, 4]);
        assert_eq!(gap.anchor, Anchor::Next);
        gap.pinned = gap.cursor;
        let mut q = gap.clone();
        assert!(q.move_in_playback(3, 2));
        assert_eq!((pinned_id(&q), q.selected_index()), (Some(5), None));
        assert_eq!(q.advance(true).unwrap().id, 5);
        assert_eq!(q.advance(true).unwrap().id, 4);

        let mut q = gap.clone();
        assert!(q.move_in_playback(1, 2));
        assert_eq!((q.pinned, q.anchor), (None, Anchor::Next));
        assert_eq!(q.advance(true).unwrap().id, 5, "the cursor keeps its row");

        assert_eq!(gap.select_in_playback(1).unwrap().id, 5);
        assert_eq!((gap.selected_index(), gap.pinned), (gap.cursor, None));
        assert!(gap.trail.is_empty());

        let mut end = shuffled(4);
        assert!(end.remove(3));
        assert_eq!(end.anchor, Anchor::Previous);
        assert!(end.move_in_playback(0, 1));
        assert_eq!(end.clone().advance(true), None);
        assert_eq!(end.previous().unwrap().id, 2);
    }

    #[test]
    fn moving_a_suggestion_in_playback_keeps_it() {
        let mut q = smart_queue(20, 1);
        q.add_suggestions(&picks(1000..1002));
        let pos = q.order.iter().position(|&row| row == 20).unwrap();
        assert!(q.select_in_playback(pos).is_some());
        assert!(q.move_in_playback(pos, pos));
        assert_eq!(suggested(&q), [1000, 1001], "no choice yet");
        assert!(q.move_in_playback(pos, pos - 1));
        assert_eq!(suggested(&q), [1001]);
        q.clear_suggestions();
        assert_eq!((q.tracks.len(), q.current().unwrap().id), (21, 1000));
    }

    #[test]
    fn playback_edits_tell_duplicates_apart() {
        let mut q = shuffled(1);
        q.tracks.fill(deezer_track(7));
        assert!(q.move_in_playback(4, 2));
        assert_eq!(q.playback_rows(), [2, 0, 3, 4, 1]);
        assert!(q.select_in_playback(3).is_some());
        assert_eq!(q.cursor, Some(4));
        q.advance(true);
        assert_eq!(q.cursor, Some(1));
        q.previous();
        assert_eq!(q.cursor, Some(4));
        q.previous();
        assert_eq!(q.cursor, Some(0));
    }

    #[test]
    fn playback_edits_survive_invalid_input() {
        let state = |q: &Queue| format!("{q:?}");
        for shuffle in [false, true] {
            let mut empty = Queue {
                shuffle,
                ..Queue::default()
            };
            assert!(empty.playback_rows().is_empty());
            assert!(!empty.move_in_playback(0, 0));
            assert_eq!(empty.select_in_playback(0), None);

            let mut q = shuffled(1);
            q.shuffle = shuffle;
            let before = state(&q);
            for (from, to) in [(5, 0), (0, 5), (usize::MAX, usize::MAX)] {
                assert!(!q.move_in_playback(from, to));
                assert_eq!(q.select_in_playback(from.max(to)), None);
            }
            assert_eq!(state(&q), before);
        }

        for order in [vec![], vec![0], vec![0, 0, 1, 2, 3], vec![9, 0, 1, 2, 3]] {
            let mut q = shuffled(1);
            q.order = order;
            q.order_pos = 77;
            let before = state(&q);
            assert_eq!(q.playback_rows(), [0, 1, 2, 3, 4]);
            assert!(!q.move_in_playback(0, 1));
            assert_eq!(state(&q), before);
            assert_eq!(q.select_in_playback(3).unwrap().id, 4);
            assert!(is_valid_permutation(&q.order, 5));
        }

        let mut q = shuffled(1);
        q.cursor = Some(99);
        let before = state(&q);
        assert!(!q.move_in_playback(0, 1));
        assert_eq!(state(&q), before);
        assert_eq!(q.select_in_playback(2).unwrap().id, 5);
        assert!(q.trail.is_empty());

        // The public cursor was changed without updating the order.
        let mut q = shuffled(1);
        q.cursor = Some(3);
        q.order_pos = 77;
        assert!(q.move_in_playback(4, 0));
        assert_eq!((q.cursor, q.order_pos), (Some(3), 0));

        // Nothing has been chosen yet.
        let mut q = shuffled(0);
        q.cursor = None;
        assert!(q.move_in_playback(4, 0));
        assert_eq!(q.advance(true).unwrap().id, 4);
    }
}
