//! Local playback is opt-in. Files never leave the device and are never passed
//! to the remote webview. No scan of the user's folders on startup.
#[cfg(target_os = "macos")]
use anyhow::Context;
use anyhow::{Result, ensure};
#[cfg(target_os = "macos")]
use coreaudio::audio_unit::AudioUnit as Output;
use riff_protocol::{Control, Format, Playback, Transport, catalog::Track};
#[cfg(not(target_os = "macos"))]
use rodio::MixerDeviceSink as Output;
use rodio::{Player, mixer::Mixer};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod resample;
mod stream;

use crate::{Sender, dj::Mix};
use riff_library::Queue;
use stream::Pipeline;

pub fn import(paths: Vec<PathBuf>) -> Vec<Track> {
    paths
        .into_iter()
        .take(500)
        .filter_map(|path| metadata(&path).ok())
        .collect()
}

fn is_flac(path: &Path) -> bool {
    path.is_absolute()
        && path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("flac"))
        && path.is_file()
}

// Used only for an automatic handoff not already covered by prefetch.
// Check the source independently of hardware so a missing device never
// causes the controller to skip every track in a queue.
pub fn decodable(path: &Path) -> bool {
    use rodio::Source;
    is_flac(path)
        && std::fs::File::open(path)
            .ok()
            .and_then(|f| rodio::Decoder::try_from(f).ok())
            .is_some_and(|decoder| decoder.current_span_len() != Some(0))
}

fn metadata(path: &Path) -> Result<Track> {
    ensure!(is_flac(path), "not a FLAC file");
    let reader = claxon::FlacReader::open_ext(
        path,
        claxon::FlacReaderOptions {
            metadata_only: true,
            read_vorbis_comment: true,
        },
    )?;
    let info = reader.streaminfo();
    ensure!(info.sample_rate > 0, "invalid sample rate");
    let tag = |name: &str, fallback: &str| {
        reader
            .get_tag(name)
            .next()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(fallback)
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect::<String>()
    };
    Ok(Track {
        id: 0,
        local: Some(path.to_path_buf()),
        title: tag(
            "title",
            &path.file_stem().unwrap_or_default().to_string_lossy(),
        ),
        artist: tag("artist", "Локальный файл"),
        album: tag(
            "album",
            &format!(
                "{} бит / {:.1} кГц",
                info.bits_per_sample,
                info.sample_rate as f64 / 1000.0
            ),
        ),
        duration: info
            .samples
            .unwrap_or(0)
            .div_ceil(u64::from(info.sample_rate))
            .min(86_400) as u32,
        readable: true,
        ..Track::default()
    })
}

pub struct LocalPlayer {
    player: Player,
    pipeline: Pipeline,
    _device: Output,
    track: Track,
    duration: u32,
    revision: u64,
    _timer: slint::Timer,
    last_render: (u64, Instant),
}

#[cfg(not(target_os = "macos"))]
fn open_output() -> Result<(Output, Mixer, stream::Format)> {
    #[cfg(target_os = "linux")]
    let mut device = open_linux_output()?;
    #[cfg(not(target_os = "linux"))]
    let mut device = rodio::DeviceSinkBuilder::open_default_sink()?;
    device.log_on_drop(false);
    let mixer = device.mixer().clone();
    let format = stream::Format {
        channels: device.config().channel_count(),
        rate: device.config().sample_rate(),
    };
    Ok((device, mixer, format))
}

#[cfg(target_os = "linux")]
fn open_linux_output() -> Result<Output> {
    use cpal::traits::{DeviceTrait, HostTrait};
    use rodio::DeviceSinkBuilder;

    // Pulse negotiates a double buffer. Allow a full render period for a
    // busy desktop to schedule both the client and the sound server.
    let host = cpal::default_host();
    if host.id() == cpal::HostId::PulseAudio
        && let Some(device) = host.default_output_device()
        && let Ok(config) = device.default_output_config()
        && let Ok(builder) = DeviceSinkBuilder::from_device(device)
        && let Ok(output) = builder
            .with_buffer_size(cpal::BufferSize::Fixed(config.sample_rate() / 11))
            .open_stream()
    {
        return Ok(output);
    }
    Ok(DeviceSinkBuilder::open_default_sink()?)
}

// Use only the default output unit on macOS. No recording, process taps or
// changes to the hardware format are needed for playing local files.
#[cfg(target_os = "macos")]
fn open_output() -> Result<(Output, Mixer, stream::Format)> {
    use coreaudio::audio_unit::{
        IOType,
        macos_helpers::get_default_device_id,
        render_callback::{Args, data::NonInterleaved},
    };
    use rodio::{ChannelCount, SampleRate};

    get_default_device_id(false)
        .filter(|id| *id != 0)
        .context("no default audio output")?;
    let mut device = Output::new(IOType::DefaultOutput)?;
    let format = device.output_stream_format()?;
    let channels = ChannelCount::try_from(u16::try_from(format.channels)?)?;
    let rate = SampleRate::try_from(format.sample_rate.round() as u32)?;
    let (mixer, mut samples) = rodio::mixer::mixer(channels, rate);
    // Core Audio validates the format at registration. Rodio supplies
    // interleaved frames, the default macOS unit has a buffer per channel.
    device.set_render_callback(move |mut args: Args<NonInterleaved<f32>>| {
        for frame in 0..args.num_frames {
            for channel in args.data.channels_mut() {
                channel[frame] = samples.next().unwrap_or(0.0);
            }
        }
        Ok(())
    })?;
    device.start()?;
    Ok((device, mixer, stream::Format { channels, rate }))
}

impl LocalPlayer {
    pub fn start(
        track: &Track,
        volume: u8,
        tx: Sender,
        queue: &Queue,
        revision: u64,
        mix: Mix,
    ) -> Result<Self> {
        let (device, mixer, output) = open_output()?;
        let (player, source) = Player::new();
        let (mut pipeline, audio, duration) = Pipeline::start(track, output, tx.clone())?;
        pipeline.replan(queue, track, duration, mix);
        player.set_volume(f32::from(volume.min(100)) / 100.0);
        player.append(audio);
        // Player::empty() describes submission to the OS, not the DAC.
        // Keep the output alive to drain the final buffer. This guard runs
        // once after the continuous stream, never between album tracks.
        player.append(rodio::source::Zero::new_samples(
            output.channels,
            output.rate,
            (output.rate.get() as usize / 4) * usize::from(output.channels.get()),
        ));
        // The mixer queries channel count and sample rate on add. Connect
        // only after the queue contains a source with the device format.
        mixer.add(source);
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(125),
            move || {
                let _ = tx.try_send(crate::Message::LocalProgress);
            },
        );
        Ok(Self {
            player,
            pipeline,
            _device: device,
            track: track.clone(),
            duration,
            revision,
            _timer: timer,
            last_render: (0, Instant::now()),
        })
    }

    pub fn sync(&mut self, queue: &Queue, revision: u64, mix: Mix) {
        if self.revision != revision {
            self.revision = revision;
            self.pipeline.replan(queue, &self.track, self.duration, mix);
        }
    }

    pub fn select(
        &mut self,
        track: &Track,
        queue: &Queue,
        revision: u64,
        mix: Mix,
    ) -> Result<bool> {
        let Some(duration) = self
            .pipeline
            .select(track, queue, mix, self.player.is_paused())?
        else {
            return Ok(false);
        };
        self.track.clone_from(track);
        self.duration = duration;
        self.revision = revision;
        self.player.play();
        Ok(true)
    }

    pub fn source_description(&self) -> &str {
        &self.pipeline.description
    }

    pub fn transition(&mut self) -> Option<(Track, Option<Queue>, bool)> {
        let change = self.pipeline.changed()?;
        self.duration = change.duration_ms;
        self.track = change.queue.current()?.clone();
        // A queue edit can race the first frame of a new song. Report the
        // audible song, but never undo a more recent user edit.
        let queue = (change.epoch == self.pipeline.epoch).then_some(change.queue);
        Some((self.track.clone(), queue, change.skipped))
    }

    pub fn handle(&self, control: Control) {
        match control {
            Control::Play => self.player.play(),
            Control::Pause => self.player.pause(),
            Control::Toggle if self.player.is_paused() => self.player.play(),
            Control::Toggle => self.player.pause(),
            Control::Volume(v) => self.player.set_volume(f32::from(v.min(100)) / 100.0),
            Control::Seek(ms) => {
                self.pipeline.seek(ms.min(self.duration));
            }
            _ => {}
        }
    }

    pub fn stalled(&mut self, now: Instant) -> bool {
        let beat = self.pipeline.heartbeat();
        if beat != self.last_render.0 || self.player.is_paused() || self.finished() {
            self.last_render = (beat, now);
        }
        now.saturating_duration_since(self.last_render.1) >= Duration::from_secs(4)
    }

    pub fn error(&self) -> Option<&'static str> {
        self.pipeline.error()
    }

    pub fn position(&self) -> u32 {
        if self.duration == 0 {
            self.pipeline.position()
        } else {
            self.pipeline.position().min(self.duration)
        }
    }

    pub fn finished(&self) -> bool {
        self.player.empty()
    }

    pub fn snapshot(&self) -> Playback {
        Playback {
            state: if self.player.is_paused() || self.finished() {
                Transport::Paused
            } else {
                Transport::Playing
            },
            title: self.track.title.clone(),
            artist: self.track.artist.clone(),
            album: self.track.album.clone(),
            position: self.position(),
            duration: self.duration,
            seekable: self.duration > 0,
            format: Format::Flac,
            volume: Some((self.player.volume() * 100.0).round() as u8),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::Decoder;
    use std::fs::File;
    fn probe() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/riff-player/assets/probe.flac")
    }
    #[test]
    fn only_user_selected_regular_flac_files_are_imported() {
        let tracks = import(vec![
            probe(),
            PathBuf::from("nonexistent.flac"),
            probe().with_extension("mp4"),
        ]);
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].local.is_some());
        assert_eq!(tracks[0].duration, 1);
        assert_eq!(tracks[0].title, "probe");
    }
    #[test]
    fn native_decoder_preserves_all_16_bit_pcm_values() {
        let samples: Vec<_> = Decoder::try_from(File::open(probe()).unwrap())
            .unwrap()
            .collect();
        assert_eq!(samples.len(), 8192);
        for (i, s) in samples.iter().enumerate() {
            let want = match i {
                0 => 1,
                224 => -32768,
                225 => 32767,
                4100 => 1234,
                6553 => -2717,
                8191 => -1,
                _ => 0,
            };
            assert_eq!(s * 32768.0, want as f32, "sample {i}");
        }
    }
}
