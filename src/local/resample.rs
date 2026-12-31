use anyhow::ensure;
use audioadapter_buffers::direct::InterleavedSlice;
use rodio::{ChannelCount, SampleRate, Source, source::SeekError};
use rubato::{Async, FixedAsync, Indexing, Resampler, SincInterpolationParameters};
use std::time::Duration;

const BLOCK: usize = 1024;
/// FLAC carries at most eight channels.
const MAX_CHANNELS: u16 = 8;
/// Covers every real pair of rates and keeps the output buffer small.
const MAX_RATIO: f64 = 256.0;

/// Converts `input` to the `target` rate. The output starts with the first input frame and
/// lasts exactly `input frames * target / source` frames, rounded to nearest.
pub(super) fn convert<S: Source + Send + 'static>(
    input: S,
    target: SampleRate,
) -> anyhow::Result<impl Source + Send + 'static> {
    let (channels, source) = (input.channels(), input.sample_rate());
    ensure!(
        channels.get() <= MAX_CHANNELS,
        "cannot resample {channels} channels"
    );
    let ratio = f64::from(target.get()) / f64::from(source.get());
    ensure!(
        (1.0 / MAX_RATIO..=MAX_RATIO).contains(&ratio),
        "cannot resample from {source} Hz to {target} Hz"
    );
    let resampler = Async::<f32>::new_sinc(
        ratio,
        1.0,
        &SincInterpolationParameters::default(),
        BLOCK,
        usize::from(channels.get()),
        FixedAsync::Input,
    )?;
    let width = usize::from(channels.get());
    Ok(Resampled {
        pending: vec![0.0; resampler.input_frames_max() * width],
        ready: vec![0.0; resampler.output_frames_max() * width],
        position: 0,
        end: 0,
        skip: leading_frames(&resampler),
        read: 0,
        written: 0,
        ended: false,
        input,
        resampler,
        channels,
        source,
        target,
    })
}

/// Output frames that precede the first input frame. The resampler steps before it produces
/// a frame, so the filter peak is one frame earlier than the delay it reports.
fn leading_frames(resampler: &Async<f32>) -> usize {
    resampler.output_delay().saturating_sub(1)
}

struct Resampled<S> {
    input: S,
    resampler: Async<f32>,
    channels: ChannelCount,
    source: SampleRate,
    target: SampleRate,
    pending: Vec<f32>,
    ready: Vec<f32>,
    /// Unread samples are `ready[position..end]`.
    position: usize,
    end: usize,
    /// Leading output frames still to drop.
    skip: usize,
    /// Frames taken from the input and handed out since the start or the last seek.
    read: u64,
    written: u64,
    ended: bool,
}

impl<S: Source> Resampled<S> {
    fn width(&self) -> usize {
        usize::from(self.channels.get())
    }

    /// Output frames owed for everything read so far.
    fn expected(&self) -> u64 {
        let (source, target) = (u128::from(self.source.get()), u128::from(self.target.get()));
        ((u128::from(self.read) * target + source / 2) / source) as u64
    }

    /// Fills `pending` and returns its whole frames. A cut-off last frame is dropped.
    fn read_block(&mut self) -> usize {
        let mut filled = 0;
        while !self.ended && filled < self.pending.len() {
            match self.input.next() {
                Some(sample) => {
                    self.pending[filled] = sample;
                    filled += 1;
                }
                None => self.ended = true,
            }
        }
        let frames = filled / self.width();
        self.read += frames as u64;
        frames
    }

    /// Resamples `frames` of `pending`, padded with silence to a full block.
    fn process(&mut self, frames: usize) -> Option<usize> {
        let width = self.width();
        let block = self.pending.len() / width;
        let capacity = self.ready.len() / width;
        let input = InterleavedSlice::new(&self.pending[..], width, block).ok()?;
        let mut output = InterleavedSlice::new_mut(&mut self.ready[..], width, capacity).ok()?;
        let indexing = Indexing {
            partial_len: (frames < block).then_some(frames),
            ..Default::default()
        };
        let (_, produced) = self
            .resampler
            .process_into_buffer(&input, &mut output, Some(&indexing))
            .ok()?;
        Some(produced)
    }

    /// Makes at least one more frame ready, or returns `None` at the end.
    fn refill(&mut self) -> Option<()> {
        loop {
            let frames = self.read_block();
            if self.ended && self.written >= self.expected() {
                return None;
            }
            let Some(produced) = self.process(frames) else {
                // Owe nothing more, so the source stays ended until the next seek.
                self.ended = true;
                self.read = 0;
                return None;
            };
            let skipped = self.skip.min(produced);
            self.skip -= skipped;
            let mut kept = produced - skipped;
            // Before the end the filter always lags behind `expected`, so only the tail is cut.
            if self.ended {
                let owed = self.expected() - self.written;
                kept = kept.min(usize::try_from(owed).unwrap_or(usize::MAX));
            }
            if kept > 0 {
                self.written += kept as u64;
                self.position = skipped * self.width();
                self.end = self.position + kept * self.width();
                return Some(());
            }
        }
    }
}

impl<S: Source> Iterator for Resampled<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.position == self.end {
            self.refill()?;
        }
        let sample = self.ready[self.position];
        self.position += 1;
        // The filter can overshoot on material that is already at full scale.
        Some(sample.clamp(-1.0, 1.0))
    }
}

impl<S: Source> Source for Resampled<S> {
    fn channels(&self) -> ChannelCount {
        self.channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.target
    }
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn total_duration(&self) -> Option<Duration> {
        self.input.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.input.try_seek(pos)?;
        self.resampler.reset();
        self.skip = leading_frames(&self.resampler);
        self.position = 0;
        self.end = 0;
        self.read = 0;
        self.written = 0;
        self.ended = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;
    use std::f64::consts::TAU;

    /// A source whose reported duration is not to be trusted.
    struct Reported(SamplesBuffer, Option<Duration>);

    impl Iterator for Reported {
        type Item = f32;
        fn next(&mut self) -> Option<f32> {
            self.0.next()
        }
    }

    impl Source for Reported {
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
            self.1
        }
        fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
            self.0.try_seek(pos)
        }
    }

    fn rate(hz: u32) -> SampleRate {
        SampleRate::new(hz).unwrap()
    }

    fn buffer(channels: u16, hz: u32, data: Vec<f32>) -> SamplesBuffer {
        SamplesBuffer::new(ChannelCount::new(channels).unwrap(), rate(hz), data)
    }

    fn resample(channels: u16, from: u32, to: u32, data: Vec<f32>) -> Vec<f32> {
        convert(buffer(channels, from, data), rate(to))
            .unwrap()
            .collect()
    }

    fn sine(hz: f64, from: u32, frames: usize, level: f64) -> Vec<f32> {
        (0..frames)
            .map(|n| (level * (TAU * hz * n as f64 / f64::from(from)).sin()) as f32)
            .collect()
    }

    fn stereo(left: &[f32], right: &[f32]) -> Vec<f32> {
        left.iter().zip(right).flat_map(|(l, r)| [*l, *r]).collect()
    }

    fn channel(data: &[f32], index: usize) -> Vec<f32> {
        data.iter().skip(index).step_by(2).copied().collect()
    }

    fn loudest(data: &[f32]) -> usize {
        (0..data.len())
            .max_by(|a, b| data[*a].abs().total_cmp(&data[*b].abs()))
            .unwrap()
    }

    #[test]
    fn output_length_is_the_rounded_ratio_for_whole_and_partial_blocks() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 44_100),
            (44_100, 96_000),
            (192_000, 48_000),
            (8_000, 48_000),
        ] {
            for frames in [0, 1, 2, 127, 1023, 1024, 1025, 2047, 2048, 5001] {
                let expected = (frames * to as usize + from as usize / 2) / from as usize;
                for channels in [1, 2] {
                    let width = usize::from(channels);
                    let output = resample(channels, from, to, vec![0.25; frames * width]);
                    assert_eq!(
                        output.len(),
                        expected * width,
                        "{from} -> {to}, {frames} frames, {channels} channels"
                    );
                }
            }
        }
    }

    #[test]
    fn first_and_last_input_frames_keep_their_place() {
        for frame in [0, 10, 1023, 1024, 1499] {
            let mut data = vec![0.0; 1500];
            data[frame] = 0.9;
            let output = resample(1, 48_000, 96_000, data);
            assert_eq!(output.len(), 3000);
            assert_eq!(loudest(&output), frame * 2);
        }
    }

    #[test]
    fn reported_duration_does_not_affect_the_output() {
        let data = sine(440.0, 44_100, 3000, 0.5);
        let expected = resample(1, 44_100, 48_000, data.clone());
        for duration in [None, Some(Duration::from_millis(1))] {
            let source = Reported(buffer(1, 44_100, data.clone()), duration);
            let mut output = convert(source, rate(48_000)).unwrap();
            assert_eq!(output.total_duration(), duration);
            assert_eq!(output.by_ref().collect::<Vec<_>>(), expected);
            assert_eq!(output.next(), None);
            assert_eq!(output.next(), None);
        }
    }

    #[test]
    fn stereo_channels_stay_separate_and_in_order() {
        let tone = sine(1000.0, 44_100, 5000, 0.5);
        let mono = resample(1, 44_100, 48_000, tone.clone());

        let opposite: Vec<f32> = tone.iter().map(|sample| -sample).collect();
        let output = resample(2, 44_100, 48_000, stereo(&tone, &opposite));
        for (frame, expected) in output.as_chunks::<2>().0.iter().zip(&mono) {
            assert!((frame[0] - expected).abs() < 1e-5);
            assert!((frame[1] + expected).abs() < 1e-5);
        }

        let output = resample(2, 44_100, 48_000, stereo(&tone, &[0.0; 5000]));
        assert!(channel(&output, 0).iter().any(|sample| sample.abs() > 0.4));
        assert!(channel(&output, 1).iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn seek_matches_a_fresh_conversion_from_that_frame() {
        let left = sine(700.0, 44_100, 22_050, 0.5);
        let right = sine(1900.0, 44_100, 22_050, 0.3);
        let data = stereo(&left, &right);
        let expected = resample(2, 44_100, 48_000, data[11_025 * 2..].to_vec());
        let mut output = convert(buffer(2, 44_100, data), rate(48_000)).unwrap();

        // Leave in the middle of a block and of a frame, then once more after the end.
        assert_eq!(output.by_ref().take(3001).count(), 3001);
        for _ in 0..2 {
            output.try_seek(Duration::from_millis(250)).unwrap();
            assert_eq!(output.by_ref().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn passband_tones_keep_level_and_time() {
        for (from, to) in [(44_100, 48_000), (96_000, 44_100)] {
            for hz in [1000.0, 15_000.0] {
                let output = resample(1, from, to, sine(hz, from, from as usize / 2, 0.5));
                // A tenth of a second holds whole periods, so the two sums are orthogonal.
                let step = TAU * hz / f64::from(to);
                let range = 2000..2000 + to as usize / 10;
                let scale = 2.0 / range.len() as f64;
                let (mut sin, mut cos) = (0.0, 0.0);
                for n in range.clone() {
                    let (s, c) = (step * n as f64).sin_cos();
                    sin += scale * f64::from(output[n]) * s;
                    cos += scale * f64::from(output[n]) * c;
                }
                let level = sin.hypot(cos);
                assert!(
                    (level - 0.5).abs() < 5e-4,
                    "{from} -> {to}, {hz} Hz: {level}"
                );
                let delay = (-cos).atan2(sin) / step;
                assert!(
                    (-0.05..1.0).contains(&delay),
                    "{from} -> {to}, {hz} Hz: late by {delay} frames"
                );
                for n in range {
                    let (s, c) = (step * n as f64).sin_cos();
                    assert!((f64::from(output[n]) - sin * s - cos * c).abs() < 1e-4);
                }
            }
        }
    }

    #[test]
    fn downsampling_removes_tones_above_the_new_nyquist() {
        let output = resample(1, 96_000, 44_100, sine(30_000.0, 96_000, 48_000, 0.8));
        let middle = &output[1000..output.len() - 1000];
        assert!(middle.iter().all(|sample| sample.abs() < 1e-4));
    }

    #[test]
    fn overshoot_is_clamped_to_full_scale() {
        let square = (0..4000)
            .map(|n| if n / 50 % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let output = resample(1, 44_100, 48_000, square);
        assert!(output.iter().all(|sample| sample.abs() <= 1.0));
        assert!(output.contains(&1.0) && output.contains(&-1.0));
    }

    #[test]
    fn extreme_formats_are_rejected() {
        assert!(convert(buffer(1, 1, vec![0.0; 4]), rate(48_000)).is_err());
        assert!(convert(buffer(1, u32::MAX, vec![0.0; 4]), rate(8000)).is_err());
        assert!(convert(buffer(9, 44_100, vec![0.0; 9]), rate(48_000)).is_err());
    }
}
