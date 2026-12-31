//! Ordering for Smart Shuffle: a random permutation that keeps the same song, primary artist
//! and album apart. Every upcoming row is still played exactly once per cycle.

use crate::{next_u64, shuffle_slice};
use riff_protocol::catalog::Track;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::path::Path;

// Each level outweighs any difference between two candidates on the levels below it.
const SONG: i64 = 1_000_000;
const ARTIST: i64 = 10_000;
const RECENT_SONG: i64 = 2_000;
const ALBUM: i64 = 100;

const MAX_INSERT_PROBES: usize = 32;

// Compared after `fold`, so lowercase and with `е` instead of `ё`.
const NOT_AN_ARTIST: &[&str] = &[
    "локальный файл",
    "неизвестный исполнитель",
    "неизвестный артист",
    "неизвестный",
    "неизвестно",
    "разные исполнители",
    "разные артисты",
    "сборник",
    "unknown artist",
    "unknown",
    "various artists",
    "various",
    "va",
    "n/a",
];
const NOT_AN_ALBUM: &[&str] = &[
    "локальный файл",
    "неизвестный альбом",
    "неизвестный",
    "неизвестно",
    "без альбома",
    "без названия",
    "unknown album",
    "unknown",
    "untitled",
    "n/a",
];

/// A nonzero seed from the operating system's randomness, by way of `RandomState`.
pub(crate) fn entropy() -> u64 {
    RandomState::new().build_hasher().finish().max(1)
}

/// Reorders `upcoming` rows in place. `history` holds the rows heard before them, oldest first,
/// ending with the current one.
pub(crate) fn arrange(tracks: &[Track], history: &[usize], upcoming: &mut [usize], rng: &mut u64) {
    let keys = identify(tracks);
    // Unavailable rows are skipped during playback, so they cannot separate two songs.
    let (mut pool, skipped): (Vec<usize>, Vec<usize>) = upcoming
        .iter()
        .copied()
        .partition(|&row| tracks[row].playable());
    shuffle_slice(rng, &mut pool);
    pool = spread(&pool, |row| (0, keys[row].song), rng);
    pool = spread(&pool, |row| keys[row].cluster(), rng);

    let mut songs = Remaining::new(pool.iter().map(|&row| Some(keys[row].song)));
    let mut artists = Remaining::new(pool.iter().map(|&row| keys[row].artist));
    let mut albums = Remaining::new(pool.iter().map(|&row| keys[row].album));

    let mut copies = vec![0usize; keys.len()];
    for (key, track) in keys.iter().zip(tracks) {
        copies[key.song] += usize::from(track.playable());
    }
    // Half of an even gap between copies. Asking for more would pile them up at the end.
    let half_cycle = copies.iter().sum::<usize>() / 2;
    let recent_window = |song: usize| half_cycle / copies[song].max(1);

    let mut clock = 0usize;
    let mut last_heard: Vec<Option<usize>> = vec![None; keys.len()];
    let mut last: Option<Key> = None;
    for &row in history.iter().filter(|&&row| tracks[row].playable()) {
        clock += 1;
        last_heard[keys[row].song] = Some(clock);
        last = Some(keys[row]);
    }

    let mut result = Vec::with_capacity(upcoming.len());
    while !pool.is_empty() {
        clock += 1;
        let left = pool.len();
        let leaders = (songs.leader(), artists.leader(), albums.leader());
        let cost = |row: usize| {
            let key = keys[row];
            let recent =
                last_heard[key.song].is_some_and(|at| clock - at <= recent_window(key.song));
            SONG * songs.cost(Some(key.song), last.map(|k| k.song), leaders.0, left)
                + ARTIST * artists.cost(key.artist, last.and_then(|k| k.artist), leaders.1, left)
                + ALBUM * albums.cost(key.album, last.and_then(|k| k.album), leaders.2, left)
                + RECENT_SONG * i64::from(recent)
        };
        // `min_by_key` keeps the first of equals, which is the randomly spread order.
        let pick = (0..left).min_by_key(|&i| cost(pool[i])).unwrap_or(0);
        let row = pool.remove(pick);
        let key = keys[row];
        songs.take(Some(key.song));
        artists.take(key.artist);
        albums.take(key.album);
        last_heard[key.song] = Some(clock);
        last = Some(key);
        result.push(row);
    }
    for row in skipped {
        let at = below(rng, result.len() + 1);
        result.insert(at, row);
    }
    upcoming.copy_from_slice(&result);
}

/// Picks where the new `row` goes in `order`, somewhere after `current`, without disturbing
/// the rows already scheduled. The slot right after `current` may belong to an explicit
/// "play next", so it is used only when there is no other.
pub(crate) fn insertion_slot(
    tracks: &[Track],
    order: &[usize],
    current: usize,
    row: usize,
    rng: &mut u64,
) -> usize {
    let end = order.len();
    let first = (current + 2).min(end);
    let slots = end - first + 1;
    let start = below(rng, slots);
    if !tracks[row].playable() {
        return first + start;
    }

    let keys = identify(tracks);
    let clash = |a: Option<usize>, b: Option<usize>| match (a, b) {
        (Some(a), Some(b)) => keys[a].clash(&keys[b]),
        _ => 0,
    };
    let playable = |&row: &usize| tracks[row].playable();
    let window = end / 4;
    let stride = (slots / MAX_INSERT_PROBES).max(1);
    let mut best = (i64::MAX, first + start);
    for probe in 0..slots.min(MAX_INSERT_PROBES) {
        let slot = first + (start + probe * stride) % slots;
        let before = order[..slot].iter().copied().rfind(playable);
        let after = order[slot..].iter().copied().find(playable);
        let near = &order[slot.saturating_sub(window)..(slot + window).min(end)];
        let repeated = near.iter().any(|&i| keys[i].song == keys[row].song);
        // Splitting up an existing pair is worth as much as avoiding a new one.
        let cost =
            RECENT_SONG * i64::from(repeated) + clash(before, Some(row)) + clash(Some(row), after)
                - clash(before, after);
        if cost < best.0 {
            best = (cost, slot);
        }
        if cost <= 0 {
            break;
        }
    }
    best.1
}

#[derive(Debug, Copy, Clone)]
struct Key {
    song: usize,
    artist: Option<usize>,
    album: Option<usize>,
}

impl Key {
    /// The most telling group of the row, used to spread it over the whole cycle.
    fn cluster(&self) -> (u8, usize) {
        match (self.artist, self.album) {
            (Some(artist), _) => (0, artist),
            (None, Some(album)) => (1, album),
            (None, None) => (2, self.song),
        }
    }

    fn clash(&self, other: &Key) -> i64 {
        let same = |a: Option<usize>, b| i64::from(a.is_some() && a == b);
        SONG * i64::from(self.song == other.song)
            + ARTIST * same(self.artist, other.artist)
            + ALBUM * same(self.album, other.album)
    }
}

/// Rows of each group that are still to be placed.
struct Remaining(Vec<usize>);

impl Remaining {
    fn new(groups: impl Iterator<Item = Option<usize>>) -> Self {
        let mut counts = Vec::new();
        for group in groups.flatten() {
            if group >= counts.len() {
                counts.resize(group + 1, 0);
            }
            counts[group] += 1;
        }
        Self(counts)
    }

    fn take(&mut self, group: Option<usize>) {
        if let Some(group) = group {
            self.0[group] -= 1;
        }
    }

    fn leader(&self) -> (usize, i64) {
        let max = self.0.iter().enumerate().max_by_key(|&(_, &count)| count);
        max.map_or((usize::MAX, 0), |(group, &count)| (group, count as i64))
    }

    /// Neighbouring pairs of one group caused by placing `group` now, counting those that
    /// become unavoidable later: a group holding more than half of the `left` rows must
    /// alternate from here on. Among equals, postpone the pair.
    fn cost(
        &self,
        group: Option<usize>,
        last: Option<usize>,
        leader: (usize, i64),
        left: usize,
    ) -> i64 {
        let left = left as i64;
        let now = i64::from(group.is_some() && group == last);
        let own = group.map_or(0, |g| 2 * self.0[g] as i64 - left - 1);
        let other = if group == Some(leader.0) {
            0
        } else {
            2 * leader.1 - left
        };
        8 * (now + own.max(other).max(0)) + now
    }
}

/// Splits the cycle into equal parts for each group and puts one of its rows at a random point
/// of every part, keeping the relative order inside the group.
fn spread(rows: &[usize], key: impl Fn(usize) -> (u8, usize), rng: &mut u64) -> Vec<usize> {
    let mut groups: BTreeMap<(u8, usize), Vec<usize>> = BTreeMap::new();
    for &row in rows {
        groups.entry(key(row)).or_default().push(row);
    }
    let mut placed = Vec::with_capacity(rows.len());
    for group in groups.into_values() {
        let len = group.len() as f64;
        for (i, row) in group.into_iter().enumerate() {
            let jitter = (next_u64(rng) >> 11) as f64 / (1u64 << 53) as f64;
            placed.push(((i as f64 + jitter) / len, row));
        }
    }
    placed.sort_by(|a, b| a.0.total_cmp(&b.0));
    placed.into_iter().map(|(_, row)| row).collect()
}

fn below(rng: &mut u64, upper: usize) -> usize {
    (next_u64(rng) % upper.max(1) as u64) as usize
}

/// Assigns small group numbers, comparable only within one call. Song numbers stay below the
/// number of tracks.
fn identify(tracks: &[Track]) -> Vec<Key> {
    let mut songs = Groups::default();
    let mut artists = Groups::default();
    let mut albums = Groups::default();
    tracks
        .iter()
        .map(|track| {
            let credits = fold(&track.artist);
            let name = primary(&credits);
            let artist = if is_placeholder(name, NOT_AN_ARTIST) {
                None
            } else {
                artists.find([id(track.artist_id), named(name)])
            };
            let name = fold(&track.album);
            let album = if is_placeholder(&name, NOT_AN_ALBUM) {
                None
            } else {
                // Different artists share titles such as "Greatest Hits", so trust the id.
                albums.find([id(track.album_id).or_else(|| named(&name)), None])
            };
            // A single, its album version and a local copy are the same song.
            let title = artist
                .map(|artist| (artist, fold(&track.title)))
                .filter(|(_, title)| !title.is_empty())
                .map(|(artist, title)| Alias::Title(artist, title));
            let row = match track.local.as_deref() {
                Some(path) => Some(Alias::File(path)),
                None => id(track.id),
            };
            let song = songs.find([row, title]).unwrap_or_else(|| songs.fresh());
            Key {
                song,
                artist,
                album,
            }
        })
        .collect()
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Alias<'a> {
    Id(u64),
    Name(String),
    Title(usize, String),
    File(&'a Path),
}

fn id<'a>(id: u64) -> Option<Alias<'a>> {
    (id > 0).then_some(Alias::Id(id))
}

fn named<'a>(folded: &str) -> Option<Alias<'a>> {
    (!folded.is_empty()).then(|| Alias::Name(folded.to_owned()))
}

#[derive(Default)]
struct Groups<'a> {
    aliases: HashMap<Alias<'a>, usize>,
    len: usize,
}

impl<'a> Groups<'a> {
    fn fresh(&mut self) -> usize {
        self.len += 1;
        self.len - 1
    }

    /// The group known by any of the aliases, or a new one. `None` without aliases.
    fn find(&mut self, aliases: [Option<Alias<'a>>; 2]) -> Option<usize> {
        if aliases.iter().all(Option::is_none) {
            return None;
        }
        let known = aliases.iter().flatten().find_map(|a| self.aliases.get(a));
        let group = match known {
            Some(&group) => group,
            None => self.fresh(),
        };
        for alias in aliases.into_iter().flatten() {
            self.aliases.entry(alias).or_insert(group);
        }
        Some(group)
    }
}

fn is_placeholder(folded: &str, placeholders: &[&str]) -> bool {
    let bare = folded.trim_matches(|c: char| !c.is_alphanumeric());
    // The album shown for untagged files is their format, such as "24 бит / 96.0 кГц".
    let format = bare.ends_with(" кгц") && bare.contains(" бит / ");
    format || placeholders.contains(&bare)
}

/// Lowercases, collapses whitespace and evens out the usual spellings of `ё` and `й`.
fn fold(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut gap = false;
    for c in raw.chars().flat_map(char::to_lowercase) {
        match c {
            c if c.is_whitespace() => gap = true,
            '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}' => {}
            // Decomposed letters, as written by macOS.
            '\u{306}' if out.ends_with('и') => {
                out.pop();
                out.push('й');
            }
            '\u{308}' if out.ends_with('е') => {}
            c => {
                if gap && !out.is_empty() {
                    out.push(' ');
                }
                gap = false;
                out.push(if c == 'ё' { 'е' } else { c });
            }
        }
    }
    out
}

/// The first of the credited artists in an already folded name.
fn primary(folded: &str) -> &str {
    const SEPARATORS: &[&str] = &[
        ", ",
        ";",
        " / ",
        " feat.",
        " feat ",
        " ft.",
        " ft ",
        " featuring ",
        " (feat",
        " (ft",
        " [feat",
        " [ft",
        " при участии ",
    ];
    let end = SEPARATORS.iter().filter_map(|s| folded.find(s)).min();
    let head = folded[..end.unwrap_or(folded.len())].trim_end();
    if head.is_empty() { folded } else { head }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Anchor, MAX_QUEUE, Queue, Repeat, is_valid_permutation};
    use std::path::PathBuf;

    const SEEDS: std::ops::RangeInclusive<u64> = 1..=200;

    fn song(id: u64, artist: &str) -> Track {
        Track {
            id,
            title: format!("Song {id}"),
            artist: artist.into(),
            readable: true,
            ..Track::default()
        }
    }

    fn local(path: &str, artist: &str, album: &str) -> Track {
        Track {
            title: path.into(),
            artist: artist.into(),
            album: album.into(),
            readable: true,
            local: Some(PathBuf::from(path)),
            ..Track::default()
        }
    }

    /// One song per letter, by the artist of that name.
    fn by(artists: &str) -> Vec<Track> {
        let songs = artists.chars().zip(1..);
        songs.map(|(a, id)| song(id, &a.to_string())).collect()
    }

    fn smart(tracks: Vec<Track>, index: usize, seed: u64) -> Queue {
        let mut q = Queue {
            smart_rng: seed,
            ..Queue::default()
        };
        q.replace(tracks, index);
        q.set_smart(true);
        q
    }

    /// The current song and everything after it.
    fn drain(q: &mut Queue) -> Vec<Track> {
        let mut played = vec![q.current().unwrap().clone()];
        while let Some(track) = q.advance(true) {
            played.push(track.clone());
        }
        played
    }

    fn ids(tracks: &[Track]) -> Vec<u64> {
        tracks.iter().map(|t| t.id).collect()
    }

    fn sorted(mut ids: Vec<u64>) -> Vec<u64> {
        ids.sort_unstable();
        ids
    }

    fn artist_pairs(tracks: &[Track]) -> usize {
        let keys = identify(tracks);
        let same = |w: &&[Key]| w[0].artist.is_some() && w[0].artist == w[1].artist;
        keys.windows(2).filter(same).count()
    }

    fn album_pairs(tracks: &[Track]) -> usize {
        let keys = identify(tracks);
        assert!(keys.iter().all(|k| k.album.is_some()));
        keys.windows(2).filter(|w| w[0].album == w[1].album).count()
    }

    #[test]
    fn artists_never_meet_while_that_is_possible() {
        // The second list only works if `a` takes every other place from the start.
        for artists in ["aaaabbbbccccdddd", "baaaaaaaabcdefgh", "ab", "aab"] {
            for seed in SEEDS {
                let tracks = by(artists);
                let played = drain(&mut smart(tracks.clone(), 0, seed));
                assert_eq!(sorted(ids(&played)), ids(&tracks));
                assert_eq!(played[0].id, 1, "the current song stays");
                assert_eq!(artist_pairs(&played), 0, "{artists} {seed}");
            }
        }
    }

    #[test]
    fn a_dominant_artist_gets_the_fewest_possible_pairs() {
        for seed in SEEDS {
            // Two others can split eight songs into three runs.
            let played = drain(&mut smart(by("aaaaaaaabc"), 0, seed));
            assert_eq!(sorted(ids(&played)), (1..=10).collect::<Vec<_>>());
            assert_eq!(artist_pairs(&played), 5);
            let played = drain(&mut smart(by("aaaa"), 2, seed));
            assert_eq!(sorted(ids(&played)), vec![1, 2, 3, 4]);
        }
    }

    #[test]
    fn albums_of_different_or_unknown_artists_are_separated() {
        for seed in SEEDS {
            let mut tracks = by("abcdefgh");
            for (track, i) in tracks.iter_mut().zip(0..) {
                track.album_id = 1 + i / 4;
            }
            let played = drain(&mut smart(tracks, 0, seed));
            assert_eq!(album_pairs(&played), 0);

            let tracks = (0..8)
                .map(|i| {
                    let album = if i < 4 {
                        "Группа крови"
                    } else {
                        "Чёрный альбом"
                    };
                    local(&format!("/{i}.flac"), "Локальный файл", album)
                })
                .collect();
            let played = drain(&mut smart(tracks, 0, seed));
            assert_eq!(played.len(), 8);
            assert_eq!(album_pairs(&played), 0);
        }
    }

    #[test]
    fn copies_of_a_song_are_kept_apart() {
        for seed in SEEDS {
            let mut tracks = by("abcdefghijkl");
            tracks.push(tracks[3].clone());
            tracks.push(tracks[3].clone());
            // Another release and a local file of song 1.
            tracks.push(Track {
                id: 900,
                ..tracks[0].clone()
            });
            tracks.push(Track {
                title: " song  1".into(),
                ..local("/copy.flac", "A", "")
            });
            let played = drain(&mut smart(tracks, 6, seed));
            assert_eq!(played.len(), 16);
            let keys = identify(&played);
            assert_eq!(keys.iter().filter(|k| k.song == keys[0].song).count(), 1);
            for (i, key) in keys.iter().enumerate() {
                let between = keys[i + 1..].iter().position(|k| k.song == key.song);
                assert!(between.is_none_or(|n| n >= 2), "{seed}: {:?}", ids(&played));
            }
        }
    }

    #[test]
    fn names_are_compared_as_people_read_them() {
        let same = |a: &str, b: &str| {
            let keys = identify(&[song(1, a), song(2, b)]);
            keys[0].artist.is_some() && keys[0].artist == keys[1].artist
        };
        assert!(same("Кино", "  КИНО "));
        assert!(same("Земфира", "земфира feat. Кто-то"));
        assert!(same("Пётр  Налич", "петр\u{a0}налич"));
        assert!(same("Чай\u{200b}", "Чаи\u{306}"));
        assert!(same("Queen", "Queen; David Bowie"));
        assert!(!same("Кино", "Алиса"));
        assert!(!same("Simon & Garfunkel", "Simon"));
        for placeholder in [
            "",
            "Локальный файл",
            " ЛОКАЛЬНЫЙ  файл",
            "Неизвестный исполнитель",
            "<Unknown>",
            "Various Artists",
        ] {
            assert!(!same(placeholder, placeholder), "{placeholder}");
        }

        // The id joins different spellings, and stands in for a missing name.
        let with_id = |name: &str| Track {
            artist_id: 7,
            ..song(1, name)
        };
        let keys = identify(&[with_id("Кино"), with_id("Kino"), with_id("")]);
        assert!(keys.iter().all(|k| k.artist == Some(0)));

        let format = "24 бит / 96.0 кГц";
        let keys = identify(&[
            local("/a.flac", "Локальный файл", format),
            local("/b.flac", "Локальный файл", format),
        ]);
        assert!(keys.iter().all(|k| k.artist.is_none() && k.album.is_none()));
        assert_ne!(keys[0].song, keys[1].song);
    }

    #[test]
    fn every_cycle_is_complete_and_the_seam_is_smooth() {
        for artists in ["aabbccddee", "ab", "abc", "aaaab", "aaa"] {
            for seed in 1..=50 {
                let len = artists.len();
                let mut q = smart(by(artists), 0, seed);
                q.repeat = Repeat::All;
                let mut played = vec![q.current().unwrap().clone()];
                for _ in 1..len * 6 {
                    played.push(q.advance(true).unwrap().clone());
                }
                for cycle in played.chunks(len) {
                    assert_eq!(sorted(ids(cycle)), (1..=len as u64).collect::<Vec<_>>());
                }
                assert!(played.windows(2).all(|w| w[0].id != w[1].id));
                if artists == "aabbccddee" {
                    assert_eq!(artist_pairs(&played), 0);
                }
            }
        }
    }

    #[test]
    fn exhausted_cycle_stops_and_walks_back_exactly() {
        let mut q = smart(by("aabbccdd"), 3, 5);
        let played = drain(&mut q);
        assert_eq!(q.advance(true), None);
        assert_eq!(q.advance(false), None);
        assert_eq!(q.current(), played.last());
        for expected in played[..7].iter().rev() {
            assert_eq!(q.previous(), Some(expected));
        }
        assert_eq!(
            drain(&mut q),
            played,
            "going forward again repeats the path"
        );

        // Repeated steps back and forth do not disturb the plan either.
        let mut q = smart(by("aabbccdd"), 3, 5);
        for i in 1..8 {
            assert_eq!(q.advance(false), Some(&played[i]));
            assert_eq!(q.previous(), Some(&played[i - 1]));
            assert_eq!(q.advance(false), Some(&played[i]));
        }
        q.repeat = Repeat::One;
        assert_eq!(q.advance(true), Some(&played[7]));
        assert_eq!(q.advance(false), None);
    }

    #[test]
    fn explicit_next_wins_over_smart_order() {
        for seed in SEEDS {
            let mut q = smart(by("aaabbbccc"), 0, seed);
            q.advance(true);
            let plan: Vec<u64> = q.order[2..].iter().map(|&i| q.tracks[i].id).collect();
            let artist = q.current().unwrap().artist.clone();
            let is_same = |t: &Track| t.artist == artist && plan.contains(&t.id);
            let index = q.tracks.iter().position(is_same).unwrap();
            let chosen = q.tracks[index].id;
            assert!(q.move_next(index));
            // Later additions do not push it back.
            for id in 100..105 {
                q.enqueue(&song(id, "z"));
            }
            assert_eq!(q.advance(true).unwrap().id, chosen);

            q.play_next(&song(200, &artist));
            q.enqueue(&song(201, "y"));
            assert_eq!(q.advance(false).unwrap().id, 200);
            let rest = ids(&drain(&mut q)[1..]);
            let old: Vec<u64> = rest.iter().copied().filter(|&id| id < 100).collect();
            let expected: Vec<u64> = plan.into_iter().filter(|&id| id != chosen).collect();
            assert_eq!(old, expected, "the rest keeps its order");
            assert_eq!(rest.len(), old.len() + 6);
        }
    }

    #[test]
    fn moving_and_removing_keep_the_planned_sequence() {
        for seed in SEEDS {
            let mut q = smart(by("aabbccdd"), 2, seed);
            q.advance(true);
            q.advance(true);
            let plan: Vec<u64> = q.order.iter().map(|&i| q.tracks[i].id).collect();
            assert!(q.move_track(0, 7));
            assert!(q.move_track(5, 1));
            assert_eq!(q.current().unwrap().id, plan[2]);

            let row = |q: &Queue, id| q.tracks.iter().position(|t| t.id == id).unwrap();
            let index = row(&q, plan[4]);
            assert!(q.remove(index));
            // The playing row leaves a gap; its successor is still only next.
            let index = row(&q, plan[2]);
            assert!(q.remove(index));
            assert_eq!(q.anchor, Anchor::Next);
            q.set_shuffle(true);
            assert_eq!(q.anchor, Anchor::Next);
            assert_eq!(q.clone().previous().unwrap().id, plan[1]);
            let mut toggled = q.clone();
            for id in [plan[3], plan[5], plan[6], plan[7]] {
                assert_eq!(q.advance(true).unwrap().id, id);
            }
            assert_eq!(q.advance(true), None);

            // Changing the mode inside the gap replaces only what follows it.
            toggled.set_smart(false);
            assert_eq!(toggled.selected_index(), None);
            assert_eq!(toggled.advance(true).unwrap().id, plan[3]);
            let rest = sorted(ids(&drain(&mut toggled)[1..]));
            assert_eq!(rest, sorted(plan[5..].to_vec()));
        }
    }

    #[test]
    fn unavailable_rows_do_not_count_as_separators() {
        for seed in SEEDS {
            let mut tracks = by("aaabbbccxxxx");
            for track in &mut tracks[8..] {
                track.readable = false;
            }
            let mut q = smart(tracks, 0, seed);
            q.repeat = Repeat::All;
            let mut played = vec![q.current().unwrap().clone()];
            for _ in 1..24 {
                played.push(q.step_playable(true, true).unwrap().clone());
            }
            for cycle in played.chunks(8) {
                assert_eq!(sorted(ids(cycle)), (1..=8).collect::<Vec<_>>());
            }
            assert_eq!(artist_pairs(&played), 0);

            // A failed skip restores everything, including the random state.
            for track in &mut q.tracks {
                track.readable = false;
            }
            let before = q.clone();
            assert_eq!(q.step_playable(true, false), None);
            assert_eq!(q.order, before.order);
            assert_eq!(q.smart_rng, before.smart_rng);
        }
    }

    #[test]
    fn enqueue_finds_a_fitting_place() {
        for seed in SEEDS {
            let mut q = smart(by("abcdefgh"), 0, seed);
            q.enqueue(&song(50, "c"));
            q.enqueue(&song(51, "d"));
            assert!(is_valid_permutation(&q.order, 10));
            assert_eq!(artist_pairs(&drain(&mut q)), 0);
        }
    }

    #[test]
    fn modes_depend_on_each_other_as_the_controls_do() {
        let mut q = Queue::default();
        q.replace(by("aabbccdd"), 1);
        q.set_smart(true);
        assert!(q.smart && q.shuffle);
        let order = q.order.clone();
        q.set_shuffle(true);
        q.set_smart(true);
        assert!(q.smart);
        assert_eq!(q.order, order, "repeated requests change nothing");

        let current = q.advance(true).unwrap().id;
        let first = q.order[0];
        q.set_smart(false);
        assert!(!q.smart && q.shuffle);
        assert_eq!(q.current().unwrap().id, current);
        assert_eq!(q.order[0], first, "played rows are not played again");
        assert_eq!(q.clone().previous().unwrap().id, 2);
        assert!(is_valid_permutation(&q.order, 8));

        q.set_smart(true);
        q.set_shuffle(false);
        assert!(!q.smart && !q.shuffle);
        q.select(0);
        assert_eq!(ids(&drain(&mut q)), (1..=8).collect::<Vec<_>>());
        q.set_shuffle(true);
        assert!(!q.smart);
        q.set_shuffle(false);
        q.set_smart(false);
        assert!(!q.shuffle);
    }

    #[test]
    fn smart_survives_replacement_and_saving() {
        let mut q = smart(by("aabb"), 0, 1);
        q.replace(by("aaabbbccc"), 4);
        assert!(q.smart && q.shuffle);
        assert_eq!(q.current().unwrap().id, 5);
        assert_eq!(artist_pairs(&drain(&mut q.clone())), 0);

        let raw = serde_json::to_string(&q).unwrap();
        let mut restored: Queue = serde_json::from_str(&raw).unwrap();
        restored.normalize();
        assert_eq!(restored, q);
        assert!(restored.smart);
        assert_eq!(artist_pairs(&drain(&mut restored)), 0);
        let mut plain = q.clone();
        plain.smart = false;
        assert_ne!(plain, q, "a changed mode has to be saved");

        q.replace(Vec::new(), 0);
        assert!(q.smart && q.shuffle);
        let old: Queue = serde_json::from_str(r#"{"shuffle":true}"#).unwrap();
        assert!(!old.smart);
        let mut broken: Queue = serde_json::from_str(r#"{"smart":true}"#).unwrap();
        broken.normalize();
        assert!(!broken.smart);
    }

    #[test]
    fn ordinary_shuffle_is_not_affected() {
        let mut plain = Queue::default();
        plain.replace(by("aabbccddeeff"), 0);
        let mut after = plain.clone();
        after.set_smart(true);
        after.set_shuffle(false);
        plain.set_shuffle(true);
        after.set_shuffle(true);
        assert_eq!(plain.order, after.order);
    }

    #[test]
    fn orders_vary_and_every_song_can_come_first() {
        let mut first = [0usize; 9];
        for seed in 1..=2000 {
            let q = smart(by("abcdefgh"), 0, seed);
            first[q.tracks[q.order[1]].id as usize] += 1;
        }
        // 2000 / 7 is about 286.
        let even = first[2..].iter().all(|n| (200..400).contains(n));
        assert!(even, "{first:?}");
        let seeds: Vec<u64> = (0..8).map(|_| entropy()).collect();
        assert!(seeds.iter().any(|&s| s != seeds[0]));
    }

    #[test]
    fn a_full_queue_is_arranged_without_pairs() {
        let tracks: Vec<Track> = (1..=MAX_QUEUE as u64)
            .map(|id| song(id, &format!("Artist {}", id * id % 13)))
            .collect();
        let mut q = smart(tracks, 250, 9);
        let played = drain(&mut q);
        assert_eq!(sorted(ids(&played)), (1..=500).collect::<Vec<_>>());
        assert_eq!(artist_pairs(&played), 0);
    }
}
