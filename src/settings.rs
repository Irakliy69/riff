use anyhow::{Context, Result};
use riff_protocol::{Geometry, QualityRule, StreamQuality, Theme};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    pub geometry: Geometry,
    pub minimize_on_close: bool,
    pub start_hidden: bool,
    #[serde(alias = "start_player")]
    pub start_queue: bool,
    pub returning: bool,
    // The browser keeps its own session. Remember only which player to open.
    pub browser_session: bool,
    pub economy: bool,
    pub shortcuts: bool,
    pub notifications: bool,
    pub quality: QualityRule,
    pub preferred: StreamQuality,
    pub crossfade: u8,
    pub recommendations: bool,
    pub theme: Theme,
    pub pin_mini: bool,
    pub reduced_motion: bool,
    pub check_updates: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_source: Option<String>,
    pub skip_version: Option<String>,
    pub remind_after: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            geometry: Geometry::default(),
            minimize_on_close: true,
            start_hidden: false,
            start_queue: false,
            returning: false,
            browser_session: false,
            economy: true,
            shortcuts: false,
            notifications: false,
            quality: QualityRule::Observe,
            preferred: StreamQuality::Service,
            crossfade: 0,
            recommendations: true,
            theme: Theme::Graphite,
            pin_mini: true,
            reduced_motion: false,
            check_updates: true,
            update_source: None,
            skip_version: None,
            remind_after: 0,
        }
    }
}

impl Settings {
    pub fn effective_quality(&self) -> QualityRule {
        if self.preferred == StreamQuality::Flac {
            self.quality
        } else {
            QualityRule::Observe
        }
    }
}

pub struct Profile {
    dir: PathBuf,
    // OS locks are released even if the application is killed.
    _lock: File,
}

impl Profile {
    pub fn open() -> Result<Option<Self>> {
        let dir = dirs::config_dir()
            .context("missing configuration directory")?
            .join("riff");
        Self::acquire(dir)
    }

    fn acquire(dir: PathBuf) -> Result<Option<Self>> {
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(dir.join("instance.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self { dir, _lock: lock })),
            Err(TryLockError::WouldBlock) => {
                // A fixed empty directory is a coalesced wake-up, never a command
                // containing an arbitrary path or URL from a second process.
                if let Err(e) = fs::create_dir(dir.join("activate"))
                    && e.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(e.into());
                }
                Ok(None)
            }
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn take_wakeup(&self) -> bool {
        fs::remove_dir(self.dir.join("activate")).is_ok()
    }

    fn path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    pub fn load(&self) -> Result<Settings> {
        let path = self.path();
        if !path.try_exists()? {
            return Ok(Settings::default());
        }
        let mut bytes = vec![];
        File::open(path)?.take(65_537).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= 65_536, "configuration too large");
        let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
        // A merged profile can carry both the legacy alias and the new key.
        // Prefer the current setting without losing the rest of the profile.
        if let Some(fields) = value.as_object_mut()
            && fields.contains_key("start_queue")
        {
            fields.remove("start_player");
        }
        // Versions before 0.3 offered only a FLAC guard. Keep that choice
        // for existing profiles, and leave the site alone on a fresh install.
        let guarded = value.get("preferred").is_none() && value.get("quality").is_some();
        let mut config: Settings = serde_json::from_value(value)?;
        if guarded && config.quality != QualityRule::Observe {
            config.preferred = StreamQuality::Flac;
        }
        config.geometry = config.geometry.bounded();
        config.crossfade = config.crossfade.min(12);
        config.update_source = config
            .update_source
            .filter(|s| player_releases::Repo::parse(s).is_ok());
        config.skip_version = config.skip_version.filter(|s| s.len() <= 128);
        Ok(config)
    }

    pub fn save(&self, config: &Settings) -> Result<()> {
        atomic_write(&self.path(), &serde_json::to_vec_pretty(config)?)
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_data()?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_instance_only_and_wakes_coalesce() {
        let dir = tempfile::tempdir().unwrap();
        let acquire = || Profile::acquire(dir.path().into()).unwrap();
        let first = acquire().unwrap();
        for _ in 0..10 {
            assert!(acquire().is_none());
        }
        assert!(first.take_wakeup());
        assert!(!first.take_wakeup());
        drop(first);
        assert!(acquire().is_some());
    }

    #[test]
    fn existing_layouts_and_new_names_round_trip() {
        for (name, theme) in [
            ("graphite", Theme::Graphite),
            ("deezer", Theme::Graphite),
            ("covers", Theme::Covers),
            ("apple", Theme::Covers),
            ("spotify", Theme::Spotify),
        ] {
            let settings: Settings =
                serde_json::from_value(serde_json::json!({"theme":name})).unwrap();
            assert_eq!(settings.theme, theme);
            assert_eq!(
                serde_json::from_slice::<Settings>(&serde_json::to_vec(&settings).unwrap())
                    .unwrap(),
                settings
            );
        }
    }

    #[test]
    fn merged_profile_keeps_theme_quality_and_current_start_page() {
        let dir = tempfile::tempdir().unwrap();
        let p = Profile::acquire(dir.path().into()).unwrap().unwrap();
        let merged = serde_json::json!({
            "start_player": true, "start_queue": false, "theme": "spotify", "preferred": "flac"
        });
        fs::write(p.path(), merged.to_string()).unwrap();
        let settings = p.load().unwrap();
        assert_eq!(settings.theme, Theme::Spotify);
        assert_eq!(settings.preferred, StreamQuality::Flac);
        assert!(!settings.start_queue);
        p.save(&settings).unwrap();
        assert!(
            !fs::read_to_string(p.path())
                .unwrap()
                .contains("start_player")
        );
    }

    #[test]
    fn quality_upgrade_and_non_flac_sources() {
        let dir = tempfile::tempdir().unwrap();
        let p = Profile::acquire(dir.path().into()).unwrap().unwrap();
        assert_eq!(p.load().unwrap().effective_quality(), QualityRule::Observe);
        for rule in [
            QualityRule::Strict,
            QualityRule::Known,
            QualityRule::Observe,
        ] {
            let old = serde_json::json!({"quality":rule,"start_player":true});
            fs::write(p.path(), old.to_string()).unwrap();
            let mut s = p.load().unwrap();
            assert!(s.start_queue);
            assert_eq!(s.effective_quality(), rule);
            for kind in [
                StreamQuality::Service,
                StreamQuality::Standard,
                StreamQuality::High,
            ] {
                s.preferred = kind;
                p.save(&s).unwrap();
                let saved = p.load().unwrap();
                assert_eq!(saved.preferred, kind);
                assert_eq!(saved.effective_quality(), QualityRule::Observe);
                assert_eq!(saved.quality, rule);
            }
        }
    }
    #[test]
    fn read_new_and_old_settings_without_tokens_or_history() {
        let dir = tempfile::tempdir().unwrap();
        let p = Profile::acquire(dir.path().into()).unwrap().unwrap();
        let mut s = p.load().unwrap();
        assert_eq!(s.quality, QualityRule::Observe);
        s.start_hidden = true;
        p.save(&s).unwrap();
        assert_eq!(p.load().unwrap(), s);
        fs::write(
            p.path(),
            r#"{"unknown":true,"geometry":{"width":10,"height":12000,"maximized":false}}"#,
        )
        .unwrap();
        let upgraded = p.load().unwrap();
        assert_eq!(upgraded.geometry.width, 720);
        assert_eq!(upgraded.geometry.height, 4320);
        assert!(upgraded.check_updates);
        p.save(&upgraded).unwrap();
        assert!(!fs::read_to_string(p.path()).unwrap().contains("unknown"));
        fs::write(p.path(), vec![b' '; 65537]).unwrap();
        assert!(p.load().is_err());
    }
}
