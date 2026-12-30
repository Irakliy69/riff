//! Local playback is opt-in. Files never leave the device and are never passed
//! to the remote webview. No scan of the user's folders on startup.
use anyhow::{Context, Result, ensure};
use riff_protocol::{Control, Format, Playback, Transport, catalog::Track};
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};
use std::{
    fs::File,
    path::{Path, PathBuf},
    time::Duration,
};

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
    _device: MixerDeviceSink,
    track: Track,
    duration: u32,
}

impl LocalPlayer {
    pub fn start(track: &Track, volume: u8) -> Result<Self> {
        let path = track.local.as_deref().context("missing local path")?;
        ensure!(is_flac(path), "not a regular FLAC file");
        let decoder = Decoder::try_from(File::open(path)?)?;
        let duration = decoder
            .total_duration()
            .map(|t| t.as_millis().min(86_400_000) as u32)
            .unwrap_or_else(|| track.duration.saturating_mul(1000));
        let mut device = DeviceSinkBuilder::open_default_sink()?;
        device.log_on_drop(false);
        let player = Player::connect_new(device.mixer());
        player.set_volume(f32::from(volume.min(100)) / 100.0);
        player.append(decoder);
        Ok(Self {
            player,
            _device: device,
            track: track.clone(),
            duration,
        })
    }

    pub fn handle(&self, control: Control) {
        match control {
            Control::Play => self.player.play(),
            Control::Pause => self.player.pause(),
            Control::Toggle if self.player.is_paused() => self.player.play(),
            Control::Toggle => self.player.pause(),
            Control::Volume(v) => self.player.set_volume(f32::from(v.min(100)) / 100.0),
            Control::Seek(ms) => {
                let _ = self
                    .player
                    .try_seek(Duration::from_millis(ms.min(self.duration).into()));
            }
            _ => {}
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
            position: self.player.get_pos().as_millis().min(self.duration as u128) as u32,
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
