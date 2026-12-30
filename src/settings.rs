use anyhow::{Context, Result};
use riff_protocol::{Geometry, QualityRule, Theme};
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
    pub start_player: bool,
    pub returning: bool,
    pub economy: bool,
    pub shortcuts: bool,
    pub notifications: bool,
    pub quality: QualityRule,
    pub theme: Theme,
    pub pin_mini: bool,
    pub reduced_motion: bool,
    pub check_updates: bool,
    pub skip_version: Option<String>,
    pub remind_after: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            geometry: Geometry::default(),
            minimize_on_close: true,
            start_hidden: false,
            start_player: false,
            returning: false,
            economy: true,
            shortcuts: false,
            notifications: false,
            quality: QualityRule::Strict,
            theme: Theme::Graphite,
            pin_mini: true,
            reduced_motion: false,
            check_updates: true,
            skip_version: None,
            remind_after: 0,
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
        let mut config: Settings = serde_json::from_slice(&bytes)?;
        config.geometry = config.geometry.bounded();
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
    fn read_new_and_old_settings_without_tokens_or_history() {
        let dir = tempfile::tempdir().unwrap();
        let p = Profile::acquire(dir.path().into()).unwrap().unwrap();
        let mut s = p.load().unwrap();
        assert_eq!(s.quality, QualityRule::Strict);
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
