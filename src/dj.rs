//! A DJ set is temporary. Analysis only sees files selected in Riff. Web
//! songs are ranked from library metadata, then played by the service.
use crate::{
    Message, Sender,
    dj_analysis::{self, Features},
};
use riff_library::{Library, MAX_QUEUE, Queue, Repeat};
use riff_protocol::catalog::Track;
use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

#[derive(Clone, Debug, Default)]
pub struct Analysis {
    local: HashMap<PathBuf, Features>,
    tempos: HashMap<u64, f32>,
}

impl Analysis {
    fn bpm(&self, track: &Track) -> Option<f32> {
        match track.local.as_ref() {
            Some(path) => self.local.get(path)?.bpm,
            None => self.tempos.get(&track.id).copied(),
        }
    }
}
const CANDIDATES: usize = 36;
const SET_SIZE: usize = 24;

#[derive(Clone, Debug)]
pub enum Mix {
    Manual(u8),
    Auto(Arc<Analysis>),
}

impl Mix {
    pub fn description(&self, track: &Track) -> String {
        if let Self::Auto(data) = self
            && let Some(bpm) = data.bpm(track)
        {
            return format!("{bpm:.0} BPM · Автосведение");
        }
        if track.local.is_some() {
            "Автосведение"
        } else {
            "Автоподбор · Плавные переходы"
        }
        .into()
    }

    /// One official web player can shape each end of a transition but
    /// cannot overlap independent sources. Keep both halves symmetric.
    pub fn web_fade(&self, from: &Track, to: &Track) -> u16 {
        if from.local.is_some() || to.local.is_some() || same(from, to) {
            return 0;
        }
        let total = match self {
            Self::Manual(seconds) => f32::from((*seconds).min(12)),
            Self::Auto(data) => match (data.bpm(from), data.bpm(to)) {
                (Some(a), Some(b)) => {
                    let beats = if tempo_delta(a, b) < 0.06 { 8.0 } else { 4.0 };
                    (beats * 60.0 / a).clamp(1.5, 6.0)
                }
                _ if from.album_id != 0 && from.album_id == to.album_id => 1.5,
                _ => 3.0,
            },
        };
        (total * 500.0).round() as u16
    }

    pub fn overlap(&self, current: &Track, duration_ms: u32, next: &Track) -> Duration {
        let (Some(a), Some(b)) = (&current.local, &next.local) else {
            return Duration::ZERO;
        };
        if a == b {
            return Duration::ZERO;
        }
        match self {
            Self::Manual(seconds) => Duration::from_secs(u64::from((*seconds).min(12))),
            Self::Auto(data) => {
                let ms = duration_ms as f32 * 0.001;
                let seconds = match (data.local.get(a), data.local.get(b)) {
                    (Some(a), Some(b)) => overlap(*a, *b, ms),
                    _ => 4.0,
                };
                Duration::from_secs_f32(seconds)
            }
        }
    }
}

// Use longer blends for close tempos, short transitions for contrasting
// rhythms. Snap the incoming grid to an outgoing beat without changing
// playback speed or pitch. No beat information means a simple crossfade.
fn overlap(a: Features, b: Features, duration: f32) -> f32 {
    let (Some(bpm), Some(next)) = (a.bpm, b.bpm) else {
        return 4.0;
    };
    let beat = 60.0 / bpm;
    let difference = (bpm - next).abs() / bpm;
    let beats = if difference <= 0.045 && (a.energy - b.energy).abs() < 0.28 {
        16.0
    } else if difference <= 0.13 {
        8.0
    } else {
        4.0
    };
    let wanted = (beats * beat).clamp(2.0, 10.0);
    if let (Some(from), Some(to)) = (a.beat_offset, b.beat_offset) {
        let start = duration - wanted;
        let phase = from - to;
        let aligned = phase + ((start - phase) / beat).round() * beat;
        return (duration - aligned).clamp(1.5, 11.0);
    }
    wanted
}

struct Candidate {
    track: Track,
    priority: f32,
    artist: String,
    album: String,
}

// Two tracks sometimes have the same pulse written in half or double time.
fn tempo_delta(a: f32, b: f32) -> f32 {
    let ratio = b / a;
    [ratio, ratio * 2.0, ratio * 0.5]
        .into_iter()
        .map(|r| (r - 1.0).abs())
        .fold(f32::INFINITY, f32::min)
}

fn name(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('ё', "е")
}

fn candidate(track: Track, priority: f32) -> Candidate {
    let mut artist = name(&track.artist);
    if artist == "локальный файл" {
        artist.clear();
    }
    let mut album = name(&track.album);
    if album.contains("бит /") && album.ends_with("кгц") {
        album.clear();
    }
    Candidate {
        track,
        priority,
        artist,
        album,
    }
}

pub fn same(a: &Track, b: &Track) -> bool {
    if a.local.is_some() || b.local.is_some() {
        a.local == b.local
    } else {
        a.id == b.id
    }
}

fn identity(track: &Track) -> (Option<&Path>, u64) {
    (
        track.local.as_deref(),
        if track.local.is_some() { 0 } else { track.id },
    )
}

// Use only material the listener has saved, imported or already played.
// The queue inserts these candidates sparsely, separately from DJ mode.
pub fn suggestions(library: &Library, files: &[Track]) -> Vec<Track> {
    let queue = &library.queue;
    let Some(seed) = queue.current() else {
        return Vec::new();
    };
    if !queue.smart || queue.tracks.len() >= riff_library::MAX_QUEUE {
        return Vec::new();
    }
    let mut ids: HashSet<_> = queue.tracks.iter().map(identity).collect();
    let artists: HashSet<_> = queue.tracks.iter().map(|t| name(&t.artist)).collect();
    let fresh: HashSet<_> = library.history.iter().take(10).map(identity).collect();
    let favorites: HashSet<_> = library.favorites.iter().map(identity).collect();
    let random = RandomState::new();
    let mut pool = Vec::new();
    for track in library
        .favorites
        .iter()
        .chain(files)
        .chain(library.playlists.iter().flat_map(|list| &list.tracks))
        .chain(&library.history)
    {
        let id = identity(track);
        if !track.playable() || track.local.is_some() != seed.local.is_some() || !ids.insert(id) {
            continue;
        }
        let mut affinity = random.hash_one(id) as f32 / u64::MAX as f32;
        if favorites.contains(&id) {
            affinity += 0.6;
        }
        let artist = name(&track.artist);
        if !artist.is_empty() && artist != "локальный файл" && artists.contains(&artist)
        {
            affinity += 1.0;
        }
        if fresh.contains(&id) {
            affinity -= 1.5;
        }
        pool.push((affinity, track));
    }
    pool.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    pool.into_iter()
        .take(18)
        .map(|(_, track)| track.clone())
        .collect()
}

pub struct Request {
    first: Candidate,
    pinned: Option<Candidate>,
    candidates: Vec<Candidate>,
}

impl Request {
    pub fn new(seed: &Track, page: &[Track], files: &[Track], lib: &Library) -> Self {
        let rng = RandomState::new();
        let local = seed.local.is_some();
        let mut ids = HashSet::new();
        let mut songs = HashSet::new();
        let mut pool = Vec::new();
        let favorite: HashSet<_> = lib.favorites.iter().map(identity).collect();
        let on_page: HashSet<_> = page.iter().map(identity).collect();
        let recent: HashSet<_> = lib.history.iter().take(8).map(identity).collect();
        songs.insert((name(&seed.artist), name(&seed.title)));
        let pinned = lib
            .queue
            .pinned_next()
            .filter(|t| t.playable() && t.local.is_some() == local && !same(t, seed));
        let tracks = page
            .iter()
            .chain(&lib.queue.tracks)
            .chain(&lib.favorites)
            .chain(files)
            .chain(lib.playlists.iter().flat_map(|list| &list.tracks))
            .chain(&lib.history);
        for track in tracks {
            if !track.playable()
                || track.local.is_some() != local
                || same(seed, track)
                || pinned.is_some_and(|p| same(p, track))
                || !ids.insert((track.id, track.local.as_ref()))
            {
                continue;
            }
            let artist = name(&track.artist);
            let title = name(&track.title);
            if !artist.is_empty()
                && artist != "локальный файл"
                && !title.is_empty()
                && !songs.insert((artist, title))
            {
                continue;
            }
            let jitter = rng.hash_one((&track.local, track.id)) as f32 / u64::MAX as f32;
            let mut priority = jitter * 0.48;
            if recent.contains(&identity(track)) {
                priority += 0.85;
            }
            if favorite.contains(&identity(track)) {
                priority -= 0.2;
            }
            if on_page.contains(&identity(track)) {
                priority -= 0.16;
            }
            pool.push((priority, track));
        }
        pool.sort_by(|a, b| a.0.total_cmp(&b.0));
        Self {
            first: candidate(seed.clone(), 0.0),
            pinned: pinned.map(|t| candidate(t.clone(), 0.0)),
            candidates: pool
                .into_iter()
                .take(CANDIDATES)
                .map(|(score, t)| candidate(t.clone(), score))
                .collect(),
        }
    }

    pub fn has_next(&self) -> bool {
        self.pinned.is_some() || !self.candidates.is_empty() || self.can_discover()
    }

    fn can_discover(&self) -> bool {
        self.first.track.local.is_none() && self.first.track.artist_id > 0
    }

    fn add_discoveries(&mut self, found: Vec<Track>) {
        let mut names: HashSet<_> = std::iter::once(&self.first)
            .chain(self.pinned.iter())
            .chain(&self.candidates)
            .map(|c| (c.artist.clone(), name(&c.track.title)))
            .collect();
        let rng = RandomState::new();
        for track in found {
            if track.local.is_some()
                || !track.playable()
                || track.id == self.first.track.id
                || self.pinned.as_ref().is_some_and(|p| same(&p.track, &track))
                || self.candidates.iter().any(|c| same(&c.track, &track))
                || !names.insert((name(&track.artist), name(&track.title)))
            {
                continue;
            }
            let jitter = rng.hash_one(track.id) as f32 / u64::MAX as f32;
            self.candidates.push(candidate(track, 0.12 + jitter * 0.27));
        }
    }

    fn enrich(
        &mut self,
        known: &mut HashMap<u64, Option<f32>>,
        data: &mut Analysis,
        current: impl Fn() -> bool,
    ) {
        if self.first.track.local.is_some() || !current() {
            return;
        }
        let api = riff_catalog::DjCatalog::new();
        // A sparse queue can start from just one song. For a full library,
        // spend the network budget on tempo instead of more candidates.
        if self.can_discover() && self.candidates.len() < SET_SIZE {
            let ids = std::iter::once(&self.first)
                .chain(self.pinned.iter())
                .chain(&self.candidates)
                .map(|c| c.track.id)
                .collect::<Vec<_>>();
            self.add_discoveries(api.discover(self.first.track.artist_id, &ids, &current));
        }
        if known.len() >= 512 {
            known.clear();
        }
        let mut remaining = 6;
        for song in std::iter::once(&self.first)
            .chain(self.pinned.iter())
            .chain(&self.candidates)
        {
            if !current() {
                return;
            }
            let id = song.track.id;
            if remaining > 0
                && let std::collections::hash_map::Entry::Vacant(slot) = known.entry(id)
            {
                match api.tempo(id) {
                    Ok(value) => {
                        slot.insert(value);
                        remaining -= 1;
                    }
                    Err(_) => remaining = 0,
                }
            }
            if let Some(Some(bpm)) = known.get(&id) {
                data.tempos.insert(id, *bpm);
            }
        }
    }

    fn arrange(mut self, data: Analysis) -> Set {
        let mut order = vec![self.first];
        if let Some(pinned) = self.pinned {
            order.push(pinned);
        }
        while order.len() < SET_SIZE && !self.candidates.is_empty() {
            let scored = self.candidates.iter().map(|t| score(t, &order, &data));
            let (index, _) = scored
                .enumerate()
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap();
            order.push(self.candidates.swap_remove(index));
        }
        Set {
            tracks: order.into_iter().map(|c| c.track).collect(),
            mix: Mix::Auto(Arc::new(data)),
        }
    }
}

fn score(song: &Candidate, order: &[Candidate], data: &Analysis) -> f32 {
    let last = order.last().unwrap();
    let mut cost = song.priority;
    if !song.artist.is_empty()
        && let Some(i) = order
            .iter()
            .rev()
            .take(4)
            .position(|s| song.artist == s.artist)
    {
        cost += [4.0, 1.15, 0.55, 0.24][i];
    }
    if !song.album.is_empty() && song.album == last.album {
        cost += 1.0;
    }
    let features = |t: &Candidate| t.track.local.as_ref().and_then(|path| data.local.get(path));
    if let (Some(a), Some(b)) = (features(last), features(song)) {
        cost += match (a.bpm, b.bpm) {
            (Some(from), Some(to)) => ((from - to).abs() / from * 6.0).min(2.1),
            _ => 0.55,
        };
        // Build and release energy in small steps over a run of eight songs.
        let step = if (order.len() - 1) % 8 < 4 {
            0.06
        } else {
            -0.06
        };
        cost += (a.energy + step - b.energy).abs() * 2.8;
    } else if let Some(a) = data.bpm(&last.track) {
        cost += data
            .bpm(&song.track)
            .map_or(0.52, |b| (tempo_delta(a, b) * 5.5).min(1.75));
    } else if last.track.duration > 0 && song.track.duration > 0 {
        cost += last.track.duration.abs_diff(song.track.duration).min(240) as f32 / 800.0;
    }
    cost
}

pub struct Set {
    pub tracks: Vec<Track>,
    pub mix: Mix,
}

/// Keep the user's queue separate for the whole session. A continuation
/// appends music without taking ownership of playback or moving the cursor.
pub struct Session {
    pub original: Queue,
    pub mix: Mix,
    requested: Option<u64>,
}

impl Session {
    pub fn new(original: Queue, mix: Mix) -> Self {
        Self {
            original,
            mix,
            requested: None,
        }
    }

    fn tail(queue: &Queue) -> Option<&Track> {
        if queue.shuffle
            || queue.repeat != Repeat::Off
            || queue.tracks.len() >= MAX_QUEUE
            || queue.tracks.len().saturating_sub(queue.selected_index()?) > 3
        {
            return None;
        }
        queue
            .tracks
            .last()
            .filter(|t| t.local.is_none() && t.playable() && t.artist_id > 0)
    }

    pub fn continuation(&mut self, queue: &Queue) -> Option<Track> {
        let last = Self::tail(queue)?;
        if self.requested == Some(last.id) {
            return None;
        }
        self.requested = Some(last.id);
        Some(last.clone())
    }

    pub fn append(&mut self, queue: &mut Queue, set: Set) -> bool {
        let Some(last) = Self::tail(queue) else {
            return false;
        };
        if self.requested != Some(last.id)
            || !set.tracks.first().is_some_and(|song| same(last, song))
        {
            return false;
        }
        let len = queue.tracks.len();
        let mut ids: HashSet<_> = queue.tracks.iter().map(|track| track.id).collect();
        let label = |t: &Track| (name(&t.artist), name(&t.title));
        let mut titles: HashSet<_> = queue.tracks.iter().map(label).collect();
        for track in set.tracks.into_iter().skip(1) {
            if queue.tracks.len() >= MAX_QUEUE {
                break;
            }
            if track.local.is_none()
                && track.playable()
                && ids.insert(track.id)
                && titles.insert(label(&track))
            {
                queue.enqueue(&track);
            }
        }
        if queue.tracks.len() == len {
            return false;
        }
        if let (Mix::Auto(data), Mix::Auto(next)) = (&mut self.mix, set.mix) {
            Arc::make_mut(data)
                .tempos
                .extend(next.tempos.iter().filter(|(id, _)| ids.contains(*id)));
        }
        true
    }
}

pub enum Event {
    Progress(u64, usize, usize),
    Ready(u64, Set),
    More(u64, Set),
    Suggestions(u64, u64, Vec<Track>),
}

enum Work {
    Mix(Box<Request>),
    Continue(Box<Track>),
    Discover { seed: u64, artist: u64 },
}

pub struct Worker {
    generation: Arc<AtomicU64>,
    app: Sender,
    jobs: Option<async_channel::Sender<(u64, Work)>>,
}

#[derive(Default)]
struct Cache(HashMap<PathBuf, (SystemTime, u64, Features)>);

impl Cache {
    fn get(&mut self, path: &Path) -> Option<Features> {
        let info = path.metadata().ok().filter(|m| m.is_file())?;
        let modified = info.modified().ok();
        if let Some((time, len, result)) = self.0.get(path)
            && Some(*time) == modified
            && info.len() == *len
        {
            return Some(*result);
        }
        let result = dj_analysis::analyze(path)?;
        if let Some(time) = modified {
            if self.0.len() >= 500 {
                self.0.clear();
            }
            self.0.insert(path.into(), (time, info.len(), result));
        }
        Some(result)
    }
}

impl Worker {
    pub fn new(app: &Sender) -> Self {
        Self {
            generation: Arc::default(),
            app: app.clone(),
            jobs: None,
        }
    }

    pub fn cancel(&self) -> u64 {
        self.generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    pub fn current(&self, token: u64) -> bool {
        self.generation.load(Ordering::Acquire) == token
    }

    pub fn start(&mut self, request: Request) -> anyhow::Result<()> {
        self.submit(Work::Mix(Box::new(request)))
    }

    pub fn more(&mut self, last: Track) {
        let _ = self.submit(Work::Continue(Box::new(last)));
    }

    pub fn suggest(&mut self, seed: u64, artist: u64) {
        if seed > 0 && artist > 0 {
            let _ = self.submit(Work::Discover { seed, artist });
        }
    }

    fn submit(&mut self, request: Work) -> anyhow::Result<()> {
        let generation = self.cancel();
        if self.jobs.as_ref().is_none_or(|sender| sender.is_closed()) {
            let (tx, rx) = async_channel::bounded::<(u64, Work)>(1);
            let app = self.app.clone();
            let latest = self.generation.clone();
            std::thread::Builder::new()
                .name("riff-dj".into())
                .spawn(move || {
                    let mut cache = Cache::default();
                    let mut tempos = HashMap::new();
                    let mut recent = HashMap::<u64, Vec<Track>>::new();
                    'jobs: while let Ok((id, job)) = rx.recv_blocking() {
                        let current = || latest.load(Ordering::Acquire) == id;
                        if !current() {
                            continue;
                        }
                        let continuing = matches!(job, Work::Continue(_));
                        let mut request = match job {
                            Work::Mix(request) => *request,
                            Work::Continue(last) => {
                                Request::new(&last, &[], &[], &Library::default())
                            }
                            Work::Discover { seed, artist } => {
                                let found = if let Some(tracks) = recent.get(&artist) {
                                    tracks.clone()
                                } else {
                                    let found = riff_catalog::DjCatalog::new().discover(
                                        artist,
                                        &[],
                                        current,
                                    );
                                    if !found.is_empty() {
                                        if recent.len() >= 32 {
                                            recent.clear();
                                        }
                                        recent.insert(artist, found.clone());
                                    }
                                    found
                                };
                                if current() && !found.is_empty() {
                                    let _ = app.send_blocking(Message::Dj(Event::Suggestions(
                                        id, seed, found,
                                    )));
                                }
                                continue;
                            }
                        };
                        let mut data = Analysis::default();
                        if request.first.track.local.is_some() {
                            let total = 1
                                + request.candidates.len()
                                + usize::from(request.pinned.is_some());
                            let tracks = std::iter::once(&request.first)
                                .chain(request.pinned.iter())
                                .chain(&request.candidates);
                            for (i, song) in tracks.enumerate() {
                                if latest.load(Ordering::Acquire) != id {
                                    continue 'jobs;
                                }
                                let Some(path) = &song.track.local else {
                                    continue;
                                };
                                let _ =
                                    app.try_send(Message::Dj(Event::Progress(id, i + 1, total)));
                                if let Some(features) = cache.get(path) {
                                    data.local.insert(path.clone(), features);
                                }
                            }
                            let available = |c: &Candidate| {
                                c.track
                                    .local
                                    .as_ref()
                                    .is_some_and(|path| data.local.contains_key(path))
                            };
                            request.candidates.retain(available);
                            request.pinned = request.pinned.filter(available);
                            if !available(&request.first) {
                                request.candidates.clear();
                                request.pinned = None;
                            }
                        } else {
                            request.enrich(&mut tempos, &mut data, || {
                                latest.load(Ordering::Acquire) == id
                            });
                        }
                        if latest.load(Ordering::Acquire) == id {
                            let set = request.arrange(data);
                            let event = if continuing {
                                Event::More(id, set)
                            } else {
                                Event::Ready(id, set)
                            };
                            let _ = app.send_blocking(Message::Dj(event));
                        }
                    }
                })?;
            self.jobs = Some(tx);
        }
        self.jobs
            .as_ref()
            .unwrap()
            .force_send((generation, request))
            .map_err(|_| anyhow::anyhow!("DJ worker disconnected"))?;
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn web(id: u64, artist: &str) -> Track {
        Track {
            id,
            title: format!("Track {id}"),
            artist: artist.into(),
            duration: 180,
            readable: true,
            ..Default::default()
        }
    }

    fn file(id: u64, artist: &str) -> Track {
        let path = std::env::temp_dir().join(format!("dj-test-{id}.flac"));
        Track {
            id: 0,
            local: Some(path),
            ..web(id, artist)
        }
    }

    fn features(bpm: f32, energy: f32, phase: f32) -> Features {
        Features {
            bpm: Some(bpm),
            energy,
            beat_offset: Some(phase),
        }
    }

    #[test]
    fn web_mix_uses_public_tempo_and_accepts_only_unique_playable_discoveries() {
        let seed = Track {
            artist_id: 11,
            ..web(1, "A")
        };
        let near = web(2, "B");
        let distant = web(3, "C");
        let mut req = Request::new(&seed, &[], &[], &Library::default());
        assert!(req.has_next());
        req.add_discoveries(vec![
            near.clone(),
            distant.clone(),
            seed.clone(),
            near.clone(),
            Track {
                id: 23,
                ..near.clone()
            },
            file(4, "Q"),
            Track {
                readable: false,
                ..web(4, "D")
            },
        ]);
        let mut data = Analysis::default();
        data.tempos.extend([(1, 120.0), (2, 121.0), (3, 85.0)]);
        let set = req.arrange(data);
        assert_eq!(set.tracks, [seed.clone(), near.clone(), distant.clone()]);
        assert_eq!(set.mix.web_fade(&seed, &near), 2000);
        assert_eq!(set.mix.web_fade(&seed, &distant), 1000);
        assert_eq!(set.mix.web_fade(&seed, &seed), 0);
        assert_eq!(Mix::Manual(0).web_fade(&seed, &near), 0);
        assert_eq!(Mix::Manual(8).web_fade(&seed, &near), 4000);
        assert_eq!(Mix::Manual(255).web_fade(&seed, &near), 6000);
        assert_eq!(tempo_delta(70.0, 140.0), 0.0);
        assert_eq!(tempo_delta(120.0, 60.0), 0.0);
    }

    #[test]
    fn extending_an_active_mix_keeps_the_playing_row_and_original_queue() {
        let mut original = Queue::default();
        original.replace(vec![web(9, "Saved")], 0);
        let mut session = Session::new(original, Mix::Auto(Arc::default()));
        let mut queue = Queue::default();
        let tail = Track {
            artist_id: 7,
            ..web(4, "D")
        };
        queue.replace(vec![web(1, "A"), web(2, "B"), web(3, "C"), tail.clone()], 0);
        assert!(session.continuation(&queue).is_none());
        queue.advance(true);
        assert_eq!(session.continuation(&queue), Some(tail.clone()));
        assert!(session.continuation(&queue).is_none());
        let mut data = Analysis::default();
        data.tempos.extend([(4, 120.0), (5, 121.0)]);
        let next = web(5, "E");
        let set = Set {
            tracks: vec![
                tail.clone(),
                web(1, "A"),
                Track {
                    id: 8,
                    ..web(3, "c")
                },
                file(6, "Local"),
                next.clone(),
                next.clone(),
            ],
            mix: Mix::Auto(Arc::new(data)),
        };
        assert!(session.append(&mut queue, set));
        assert_eq!(queue.cursor, Some(1));
        assert_eq!(queue.current(), Some(&web(2, "B")));
        assert_eq!(queue.tracks.len(), 5);
        assert_eq!(queue.tracks.last(), Some(&next));
        assert_eq!(session.mix.web_fade(&tail, &next), 2000);
        assert_eq!(session.original.tracks, [web(9, "Saved")]);
    }

    #[test]
    fn a_late_continuation_cannot_override_the_users_new_tail_or_repeat() {
        let tail = Track {
            artist_id: 7,
            ..web(4, "D")
        };
        let mut queue = Queue::default();
        queue.replace(vec![web(3, "C"), tail.clone()], 0);
        let mut session = Session::new(Queue::default(), Mix::Auto(Arc::default()));
        assert_eq!(session.continuation(&queue), Some(tail.clone()));
        let answer = || Set {
            tracks: vec![tail.clone(), web(5, "E")],
            mix: Mix::Auto(Arc::default()),
        };
        for repeat in [Repeat::One, Repeat::All] {
            queue.repeat = repeat;
            assert!(!session.append(&mut queue, answer()));
            assert_eq!(queue.tracks.len(), 2);
        }
        queue.repeat = Repeat::Off;
        queue.enqueue(&Track {
            artist_id: 20,
            ..web(6, "F")
        });
        assert!(!session.append(&mut queue, answer()));
        assert_eq!(session.continuation(&queue).unwrap().id, 6);
        queue.replace(vec![file(1, "A"), file(2, "B")], 0);
        assert!(session.continuation(&queue).is_none());
    }

    #[test]
    fn auto_snaps_to_beats_and_shortens_the_blend_when_tempos_diverge() {
        let a = features(120.0, 0.6, 0.15);
        let b = features(122.0, 0.55, 0.05);
        let c = features(86.0, 0.2, 0.1);
        let duration = 183.37;
        let length = overlap(a, b, duration);
        let beat = (duration - length + 0.05 - 0.15) / 0.5;
        assert!((beat.round() - beat).abs() < 0.001);
        assert!((7.74..8.26).contains(&length));
        assert!(overlap(a, c, duration) < 3.0);
        assert_eq!(overlap(Features { bpm: None, ..a }, b, duration), 4.0);
    }

    #[test]
    fn gapless_and_repeat_preserve_files_without_a_blend() {
        let a = file(1, "A");
        let b = file(2, "A");
        assert!(Mix::Manual(0).overlap(&a, 180000, &b).is_zero());
        assert!(Mix::Manual(6).overlap(&a, 180000, &a).is_zero());
        assert_eq!(Mix::Manual(255).overlap(&a, 180000, &b).as_secs(), 12);
        assert!(
            Mix::Auto(Arc::default())
                .overlap(&a, 180000, &web(1, "Z"))
                .is_zero()
        );
    }

    #[test]
    fn similar_tempo_and_energy_win_among_unique_local_tracks() {
        let seed = file(1, "A");
        let near = file(2, "B");
        let distant = file(3, "C");
        let same_artist = file(4, "a ");
        let mut data = Analysis::default();
        for (song, bpm, energy) in [
            (&seed, 120.0, 0.5),
            (&near, 121.0, 0.55),
            (&distant, 80.0, 0.1),
            (&same_artist, 120.0, 0.5),
        ] {
            data.local
                .insert(song.local.clone().unwrap(), features(bpm, energy, 0.1));
        }
        let files = vec![
            distant,
            same_artist,
            near.clone(),
            near.clone(),
            seed.clone(),
        ];
        let set = Request::new(&seed, &[web(5, "D")], &files, &Library::default()).arrange(data);
        assert_eq!(set.tracks.len(), 4);
        assert_eq!(set.tracks[0], seed);
        assert_eq!(set.tracks[1], near);
        assert!(set.tracks.iter().all(|song| song.local.is_some()));
    }

    #[test]
    fn pinned_request_precedes_ranked_tracks_and_unreadable_songs_are_omitted() {
        let seed = web(1, "A");
        let pin = web(2, "A");
        let other = web(3, "B");
        let mut queue = Queue::default();
        queue.replace(vec![seed.clone(), other.clone()], 0);
        queue.play_next(&pin);
        let mut library = Library {
            queue,
            ..Default::default()
        };
        library
            .favorites
            .extend([other.clone(), pin.clone(), file(7, "Local")]);
        let bad = Track {
            readable: false,
            ..web(4, "X")
        };
        let request = Request::new(&seed, &[bad], &[], &library);
        let set = request.arrange(Analysis::default());
        assert_eq!(set.tracks, [seed, pin, other]);
    }

    #[test]
    fn a_set_is_bounded_and_does_not_repeat_recent_songs_if_possible() {
        let page: Vec<_> = (1..=500)
            .map(|id| web(id, &format!("Artist {id}")))
            .collect();
        let library = Library {
            history: page[1..7].to_vec(),
            ..Default::default()
        };
        let request = Request::new(&page[0], &page, &[], &library);
        assert_eq!(request.candidates.len(), CANDIDATES);
        let set = request.arrange(Analysis::default());
        assert_eq!(set.tracks.len(), SET_SIZE);
        assert!(!set.tracks.iter().any(|song| library.history.contains(song)));
    }
}
