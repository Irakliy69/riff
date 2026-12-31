//! An album is one source at the device format. Pre-opening the next decoder
//! is independent of the UI clock and never happens on the render callback.
use super::is_flac;
use crate::{Message, Sender, dj::Mix};
use anyhow::{Context, Result, ensure};
use async_channel::{Receiver, Sender as Channel, bounded};
use riff_library::Queue;
use riff_protocol::catalog::Track;
use rodio::{
    ChannelCount, Decoder, SampleRate, Source,
    source::{SeekError, UniformSourceIterator},
};
use std::fs::File;
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering},
};
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) struct Format {
    pub channels: ChannelCount,
    pub rate: SampleRate,
}

// A FLAC file has one format throughout. Treat decoder packet boundaries as
// internal so the resampler keeps its fractional phase between FLAC blocks.
struct Flac(Decoder<std::io::BufReader<File>>);

impl Iterator for Flac {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        self.0.next()
    }
}

impl Source for Flac {
    fn channels(&self) -> ChannelCount {
        self.0.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.0.sample_rate()
    }
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn total_duration(&self) -> Option<Duration> {
        self.0.total_duration()
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.0.try_seek(pos)
    }
}

struct Deck {
    audio: Box<dyn Source + Send>,
    frames: u64,
    duration_ms: u32,
    description: String,
}

impl Deck {
    fn open(track: &Track, output: Format) -> Result<Self> {
        let path = track.local.as_deref().context("missing local path")?;
        ensure!(is_flac(path), "not a regular FLAC file");
        let decoder = Flac(Decoder::try_from(File::open(path)?)?);
        ensure!(decoder.0.current_span_len() != Some(0), "empty FLAC");
        let bits = claxon::FlacReader::open_ext(
            path,
            claxon::FlacReaderOptions {
                metadata_only: true,
                read_vorbis_comment: false,
            },
        )
        .ok()
        .map(|reader| reader.streaminfo().bits_per_sample);
        let description = source_description(bits, decoder.sample_rate().get(), output.rate.get());
        let length = decoder.total_duration().unwrap_or_default();
        let frames = (length.as_secs_f64() * f64::from(output.rate.get())).round() as u64;
        let duration_ms = if length.is_zero() {
            track.duration.saturating_mul(1000)
        } else {
            length.as_millis().min(86_400_000) as u32
        };
        let audio: Box<dyn Source + Send> = if decoder.sample_rate() == output.rate {
            Box::new(decoder)
        } else {
            Box::new(super::resample::convert(decoder, output.rate)?)
        };
        // Only channel counts reach Rodio's format adapter. Its linear
        // sample-rate converter would alias high frequencies on downsampling.
        let audio: Box<dyn Source + Send> = if audio.channels() == output.channels {
            audio
        } else {
            Box::new(UniformSourceIterator::new(
                audio,
                output.channels,
                output.rate,
            ))
        };
        Ok(Self {
            audio,
            frames,
            duration_ms,
            description,
        })
    }

    fn read(&mut self, frame: &mut [f32]) -> bool {
        for sample in frame {
            let Some(value) = self.audio.next() else {
                return false;
            };
            *sample = value;
        }
        true
    }
}

fn source_description(bits: Option<u32>, source: u32, target: u32) -> String {
    let khz = |hz: u32| format!("{} кГц", hz as f64 / 1000.0).replace('.', ",");
    let mut label = "Локальный файл".to_string();
    if let Some(bits) = bits {
        label.push_str(&format!(" · {bits} бит"));
    }
    label.push_str(&format!(" · {}", khz(source)));
    if target != source {
        label.push_str(&format!(" → {} на выходе", khz(target)));
    }
    label
}

struct Plan {
    epoch: u64,
    queue: Queue,
    current: Track,
    duration_ms: u32,
    mix: Mix,
}

pub(super) struct Change {
    pub epoch: u64,
    pub queue: Queue,
    pub duration_ms: u32,
    pub skipped: bool,
    pub description: String,
}

struct Switch {
    deck: Deck,
    fade_ms: u32,
}

struct Ready {
    deck: Deck,
    change: Change,
    mix: Duration,
}

#[derive(Default)]
struct Clock {
    epoch: AtomicU64,
    position: AtomicU32,
    rendered: AtomicU64,
    requested_ms: AtomicU64,
    error: AtomicU8,
}

const SEEK_FAILED: u8 = 1;
const SHORT_READ: u8 = 2;

pub(super) struct Pipeline {
    clock: Arc<Clock>,
    output: Format,
    selections: Channel<Switch>,
    selected_epoch: u64,
    pub description: String,
    changes: Receiver<Change>,
    plans: Channel<Plan>,
    ready: Receiver<Ready>,
    pub epoch: u64,
}

impl Pipeline {
    pub fn start(track: &Track, output: Format, tx: Sender) -> Result<(Self, Stream, u32)> {
        let first = Deck::open(track, output)?;
        let duration = first.duration_ms;
        let description = first.description.clone();
        let clock = Arc::new(Clock::default());
        let (plans, requests) = bounded(1);
        let (prepared, ready) = bounded(2);
        let (notifier, changes) = bounded(16);
        let (selections, selected) = bounded(1);
        let render = Stream::new(
            first,
            output,
            clock.clone(),
            ready.clone(),
            notifier,
            tx,
            selected,
        );
        let worker = clock.clone();
        std::thread::Builder::new()
            .name("riff-prefetch".into())
            .spawn(move || {
                while let Ok(plan) = requests.recv_blocking() {
                    prepare(plan, output, &worker, &prepared);
                }
            })?;
        Ok((
            Self {
                clock,
                changes,
                plans,
                ready,
                epoch: 0,
                output,
                selections,
                selected_epoch: 0,
                description,
            },
            render,
            duration,
        ))
    }

    pub fn replan(&mut self, queue: &Queue, current: &Track, duration_ms: u32, mix: Mix) {
        self.epoch = self.epoch.wrapping_add(1);
        self.clock.epoch.store(self.epoch, Ordering::Release);
        // Release a full prefetch buffer even if the device is paused.
        while self.ready.try_recv().is_ok() {}
        let _ = self.plans.force_send(Plan {
            epoch: self.epoch,
            queue: queue.clone(),
            current: current.clone(),
            duration_ms,
            mix,
        });
    }

    pub fn select(
        &mut self,
        track: &Track,
        queue: &Queue,
        mix: Mix,
        paused: bool,
    ) -> Result<Option<u32>> {
        if self.selections.is_closed() {
            return Ok(None);
        }
        let deck = Deck::open(track, self.output)?;
        let duration = deck.duration_ms;
        let fade_ms = if paused {
            0
        } else {
            match mix {
                Mix::Auto(_) => 360,
                Mix::Manual(0) => 0,
                Mix::Manual(_) => 150,
            }
        };
        self.description.clone_from(&deck.description);
        self.clock.requested_ms.store(0, Ordering::Release);
        self.clock.position.store(0, Ordering::Release);
        // A one-item mailbox coalesces rapid skips. If the final frame
        // has already been submitted, the controller starts a new stream.
        if self
            .selections
            .force_send(Switch { deck, fade_ms })
            .is_err()
        {
            return Ok(None);
        }
        self.replan(queue, track, duration, mix);
        self.selected_epoch = self.epoch;
        Ok(Some(duration))
    }

    pub fn changed(&mut self) -> Option<Change> {
        while let Ok(change) = self.changes.try_recv() {
            if change.epoch >= self.selected_epoch {
                self.description.clone_from(&change.description);
                return Some(change);
            }
        }
        None
    }

    pub fn position(&self) -> u32 {
        match self.clock.requested_ms.load(Ordering::Acquire) {
            0 => self.clock.position.load(Ordering::Acquire),
            pending => (pending - 1) as u32,
        }
    }

    pub fn seek(&self, ms: u32) {
        // Coalesce scrubbing and keep the UI responsive even when the OS
        // stops invoking the audio callback (e.g. after unplugging a DAC).
        self.clock
            .requested_ms
            .store(u64::from(ms) + 1, Ordering::Release);
    }

    pub fn heartbeat(&self) -> u64 {
        self.clock.rendered.load(Ordering::Relaxed)
    }

    pub fn error(&self) -> Option<&'static str> {
        match self.clock.error.swap(0, Ordering::AcqRel) {
            SEEK_FAILED => Some("Не удалось перемотать FLAC."),
            SHORT_READ => Some("FLAC закончился раньше времени. Проверьте файл."),
            _ => None,
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.plans.close();
        self.ready.close();
    }
}

fn prepare(mut plan: Plan, output: Format, clock: &Clock, prepared: &Channel<Ready>) {
    let mut skipped = 0;
    while clock.epoch.load(Ordering::Acquire) == plan.epoch && !prepared.is_closed() {
        let Some(next) = plan.queue.step_playable(true, skipped == 0).cloned() else {
            return;
        };
        // A web song remains owned by the service. Hand it back to the
        // controller at EOF, never pass a URL to the local decoder.
        if next.local.is_none() {
            return;
        }
        let Ok(deck) = Deck::open(&next, output) else {
            skipped += 1;
            if skipped >= plan.queue.tracks.len() {
                return;
            }
            continue;
        };
        let mix = plan.mix.overlap(&plan.current, plan.duration_ms, &next);
        plan.duration_ms = deck.duration_ms;
        let change = Change {
            epoch: plan.epoch,
            queue: plan.queue.clone(),
            duration_ms: deck.duration_ms,
            description: deck.description.clone(),
            skipped: skipped != 0,
        };
        if clock.epoch.load(Ordering::Acquire) != plan.epoch
            || prepared.send_blocking(Ready { deck, change, mix }).is_err()
        {
            return;
        }
        plan.current = next;
        skipped = 0;
    }
}

struct Tail {
    deck: Deck,
    length: u64,
}

pub(super) struct Stream {
    output: Format,
    clock: Arc<Clock>,
    ready: Receiver<Ready>,
    changes: Channel<Change>,
    selected: Receiver<Switch>,
    tx: Sender,
    current: Deck,
    next: Option<Ready>,
    tail: Option<Tail>,
    fade: u64,
    played: u64,
    frame: Vec<f32>,
    scratch: Vec<f32>,
    channel: usize,
}

impl Stream {
    fn new(
        first: Deck,
        output: Format,
        clock: Arc<Clock>,
        ready: Receiver<Ready>,
        changes: Channel<Change>,
        tx: Sender,
        selected: Receiver<Switch>,
    ) -> Self {
        let channels = usize::from(output.channels.get());
        Self {
            output,
            clock,
            ready,
            changes,
            tx,
            selected,
            current: first,
            next: None,
            tail: None,
            fade: 0,
            played: 0,
            frame: vec![0.0; channels],
            scratch: vec![0.0; channels],
            channel: channels,
        }
    }

    fn poll(&mut self) {
        let epoch = self.clock.epoch.load(Ordering::Acquire);
        if self.next.as_ref().is_some_and(|n| n.change.epoch == epoch) {
            return;
        }
        self.next = None;
        self.fade = 0;
        while let Ok(next) = self.ready.try_recv() {
            if next.change.epoch == epoch {
                // Both songs must retain a section of their own, even for
                // short clips. An unknown duration falls back to gapless.
                let wanted =
                    (next.mix.as_secs_f64() * f64::from(self.output.rate.get())).round() as u64;
                self.fade = wanted
                    .min(self.current.frames / 2)
                    .min(next.deck.frames / 2);
                self.next = Some(next);
                break;
            }
        }
    }

    fn switch(&mut self, deck: Deck, length: u64) {
        let previous = std::mem::replace(&mut self.current, deck);
        self.tail = (length > 1).then_some(Tail {
            deck: previous,
            length,
        });
        self.played = 0;
        self.next = None;
        self.fade = 0;
        self.clock.position.store(0, Ordering::Release);
    }

    fn take_selection(&mut self) -> bool {
        let Ok(next) = self.selected.try_recv() else {
            return false;
        };
        let frames = u64::from(next.fade_ms) * u64::from(self.output.rate.get()) / 1000;
        let length = frames
            .min(self.current.frames.saturating_sub(self.played))
            .min(next.deck.frames / 2);
        self.switch(next.deck, length);
        true
    }

    fn advance(&mut self, overlap: u64) -> bool {
        if self.take_selection() {
            return true;
        }
        self.poll();
        // An edit can replace the pending mix with a shorter (or gapless)
        // one after the periodic poll. Keep every remaining outgoing frame.
        if overlap > self.fade {
            return false;
        }
        let Some(next) = self.next.take() else {
            if overlap == 0 {
                self.selected.close();
                return self.take_selection();
            }
            return false;
        };
        self.switch(next.deck, self.fade.min(overlap));
        let _ = self.changes.force_send(next.change);
        let _ = self.tx.try_send(Message::LocalChanged);
        true
    }

    fn next_frame(&mut self) -> bool {
        if self.played.is_multiple_of(128) {
            self.take_selection();
            self.clock.rendered.fetch_add(1, Ordering::Relaxed);
            let request = self.clock.requested_ms.load(Ordering::Acquire);
            if request != 0 {
                if self.try_seek(Duration::from_millis(request - 1)).is_err() {
                    self.clock.error.store(SEEK_FAILED, Ordering::Release);
                }
                let _ = self.clock.requested_ms.compare_exchange(
                    request,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            self.poll();
            self.publish_position();
        }
        let remaining = self.current.frames.saturating_sub(self.played);
        if self.tail.is_none() && self.fade > 0 && remaining <= self.fade {
            self.advance(remaining);
        }
        if !self.current.read(&mut self.frame) {
            if self.current.frames.saturating_sub(self.played)
                > u64::from(self.output.rate.get()) / 10
            {
                self.clock.error.store(SHORT_READ, Ordering::Release);
            }
            if !self.advance(0) || !self.current.read(&mut self.frame) {
                return false;
            }
        }
        if let Some(tail) = self.tail.as_mut() {
            if self.played < tail.length && tail.deck.read(&mut self.scratch) {
                let t = self.played as f32 / (tail.length - 1) as f32;
                blend(&mut self.frame, &self.scratch, t);
            } else {
                if tail.length.saturating_sub(self.played) > u64::from(self.output.rate.get()) / 10
                {
                    self.clock.error.store(SHORT_READ, Ordering::Release);
                }
                self.tail = None;
            }
        }
        self.played += 1;
        true
    }

    fn publish_position(&self) {
        let ms = self.played.saturating_mul(1000) / u64::from(self.output.rate.get());
        self.clock
            .position
            .store(ms.min(u64::from(u32::MAX)) as u32, Ordering::Release);
    }
}

// Equal power for uncorrelated tracks. A shared gain for all channels
// catches coincident peaks without changing the stereo image.
fn blend(frame: &mut [f32], outgoing: &[f32], progress: f32) {
    let (a, b) = (progress * std::f32::consts::FRAC_PI_2).sin_cos();
    let mut peak = 1.0_f32;
    for (sample, old) in frame.iter_mut().zip(outgoing) {
        *sample = *sample * a + old * b;
        peak = peak.max(sample.abs());
    }
    if peak > 1.0 {
        for sample in frame {
            *sample /= peak;
        }
    }
}

impl Iterator for Stream {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.channel == self.frame.len() {
            if !self.next_frame() {
                return None;
            }
            self.channel = 0;
        }
        let sample = self.frame[self.channel];
        self.channel += 1;
        Some(sample)
    }
}

impl Source for Stream {
    fn channels(&self) -> ChannelCount {
        self.output.channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.output.rate
    }
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.current.audio.try_seek(pos)?;
        self.played = (pos.as_secs_f64() * f64::from(self.output.rate.get())).round() as u64;
        self.tail = None;
        self.channel = self.frame.len();
        self.publish_position();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    fn format() -> Format {
        Format {
            channels: ChannelCount::new(2).unwrap(),
            rate: SampleRate::new(1000).unwrap(),
        }
    }

    fn deck(frame: [f32; 2], length: usize) -> Deck {
        let data = SamplesBuffer::new(format().channels, format().rate, frame.repeat(length));
        Deck {
            audio: Box::new(data),
            frames: length as u64,
            duration_ms: length as u32,
            description: String::new(),
        }
    }

    fn fixture(first: Deck) -> (Stream, Channel<Ready>, Receiver<Change>) {
        let (prepared, rx) = bounded(4);
        let (notify, changes) = bounded(4);
        let (tx, _) = bounded(4);
        let stream = Stream::new(
            first,
            format(),
            Arc::default(),
            rx,
            notify,
            tx,
            bounded(1).1,
        );
        (stream, prepared, changes)
    }
    fn ready(deck: Deck, ms: u64, epoch: u64) -> Ready {
        Ready {
            change: Change {
                epoch,
                queue: Queue::default(),
                duration_ms: deck.duration_ms,
                skipped: false,
                description: String::new(),
            },
            deck,
            mix: Duration::from_millis(ms),
        }
    }

    #[test]
    fn exact_boundaries_even_for_sub_buffer_clips_and_unknown_lengths() {
        let mut a = deck([0.75, -0.5], 5);
        a.frames = 0;
        let (stream, prepared, changes) = fixture(a);
        prepared
            .send_blocking(ready(deck([-0.25, 0.5], 7), 1000, 0))
            .unwrap();
        prepared
            .send_blocking(ready(deck([0.3, 0.7], 2), 0, 0))
            .unwrap();
        let actual: Vec<_> = stream.collect();
        assert_eq!(
            actual,
            [
                [0.75, -0.5].repeat(5),
                [-0.25, 0.5].repeat(7),
                [0.3, 0.7].repeat(2)
            ]
            .concat()
        );
        assert_eq!(changes.len(), 2);
    }

    #[test]
    fn overlap_preserves_power_and_channels_without_inserting_silence() {
        let (stream, prepared, changes) = fixture(deck([0.75, 0.0], 801));
        prepared
            .send_blocking(ready(deck([0.0, 0.75], 400), 4000, 0))
            .unwrap();
        let data: Vec<_> = stream.collect();
        assert_eq!(data.len(), (801 + 400 - 200) * 2);
        for (i, &pair) in data.as_chunks::<2>().0.iter().enumerate() {
            assert!((pair[0].hypot(pair[1]) - 0.75).abs() < 1e-6);
            if i < 601 {
                assert_eq!(pair, [0.75, 0.0]);
            }
            if i >= 801 {
                assert_eq!(pair, [0.0, 0.75]);
            }
        }
        assert_eq!(changes.len(), 1);
    }

    #[test]
    fn a_reorder_or_delete_invalidates_prepared_tracks_even_when_paused() {
        let (mut stream, prepared, changes) = fixture(deck([0.1, 0.2], 90));
        prepared
            .send_blocking(ready(deck([0.9, 0.8], 5), 10, 0))
            .unwrap();
        assert_eq!(stream.by_ref().take(80).count(), 80);
        stream.clock.epoch.store(1, Ordering::Release);
        prepared
            .send_blocking(ready(deck([0.3, 0.4], 20), 0, 1))
            .unwrap();
        assert_eq!(
            stream.collect::<Vec<_>>(),
            [[0.1, 0.2].repeat(50), [0.3, 0.4].repeat(20)].concat()
        );
        assert_eq!(changes.try_recv().unwrap().epoch, 1);
        assert!(changes.is_empty());
    }

    #[test]
    fn seek_during_a_mix_releases_the_old_deck_and_reports_current_position() {
        let (mut stream, prepared, _) = fixture(deck([0.5, 0.0], 1000));
        prepared
            .send_blocking(ready(deck([0.0, 0.75], 1200), 300, 0))
            .unwrap();
        assert_eq!(stream.by_ref().take(1600).count(), 1600);
        assert!(stream.tail.is_some());
        stream.try_seek(Duration::from_millis(450)).unwrap();
        assert_eq!(stream.clock.position.load(Ordering::Acquire), 450);
        assert!(stream.tail.is_none());
        assert_eq!(stream.take(2).collect::<Vec<_>>(), [0.0, 0.75]);
    }

    #[test]
    fn early_eof_is_reported_without_starving_the_next_track() {
        let mut cut = deck([0.75, 0.2], 32);
        cut.frames = 1800;
        let (mut stream, prepared, _) = fixture(cut);
        prepared
            .send_blocking(ready(deck([0.1, 0.2], 64), 0, 0))
            .unwrap();
        assert_eq!(stream.by_ref().count(), 2 * (32 + 64));
        assert_eq!(stream.clock.error.load(Ordering::Acquire), SHORT_READ);
    }

    #[test]
    fn manual_switch_replaces_prepared_audio_during_playback() {
        let (mut stream, prepared, changes) = fixture(deck([0.75, 0.0], 801));
        let (tx, rx) = bounded(1);
        stream.selected = rx;
        prepared
            .send_blocking(ready(deck([0.75, 0.75], 400), 220, 0))
            .unwrap();
        assert_eq!(stream.by_ref().take(256).count(), 256);
        tx.force_send(Switch {
            deck: deck([0.1, 0.1], 500),
            fade_ms: 100,
        })
        .unwrap();
        tx.force_send(Switch {
            deck: deck([0.0, 0.75], 500),
            fade_ms: 100,
        })
        .unwrap();
        stream.clock.epoch.store(1, Ordering::Release);
        let data = stream.collect::<Vec<_>>();
        assert_eq!(data.len(), 1000);
        for &[l, r] in data.as_chunks::<2>().0 {
            assert!((l.hypot(r) - 0.75).abs() < 1e-5);
        }
        assert_eq!(&data[200..], [0.0, 0.75].repeat(400));
        assert!(changes.is_empty());
        assert!(tx.is_closed());
    }

    #[test]
    fn flac_reference_is_sample_exact_across_the_join_in_the_output_mixer() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("crates/riff-player/assets/probe.flac");
        let track = super::super::metadata(&path).unwrap();
        let output = Format {
            channels: format().channels,
            rate: SampleRate::new(44100).unwrap(),
        };
        let (tx, _) = bounded(1);
        let (send, ready_rx) = bounded(1);
        let (changes, _) = bounded(1);
        let stream = Stream::new(
            Deck::open(&track, output).unwrap(),
            output,
            Arc::default(),
            ready_rx,
            changes,
            tx,
            bounded(1).1,
        );
        send.send_blocking(ready(Deck::open(&track, output).unwrap(), 0, 0))
            .unwrap();
        let (player, source) = rodio::Player::new();
        let (mix, samples) = rodio::mixer::mixer(output.channels, output.rate);
        player.append(stream);
        mix.add(source);
        let reference: Vec<_> = Decoder::try_from(File::open(&path).unwrap())
            .unwrap()
            .collect();
        assert_eq!(
            samples.take(reference.len() * 2).collect::<Vec<_>>(),
            reference.repeat(2)
        );
    }

    #[test]
    fn simultaneous_full_scale_peaks_keep_their_stereo_ratio() {
        let mut frame = [1.0, -0.5];
        blend(&mut frame, &[1.0, -0.5], 0.5);
        assert_eq!(frame, [1.0, -0.5]);
    }
}
