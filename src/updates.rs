//! Public releases only. Downloads always go through the user's browser.
//! There is no code path that executes a program obtained from a network.
use crate::{Message, Sender};
use player_releases::{CheckOptions, ReleaseUpdate};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPOSITORY: Option<&str> = option_env!("RIFF_UPDATE_REPO");
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const BACKOFF: Duration = Duration::from_secs(30 * 60);

/// A distributed build always follows the repository chosen at build time.
/// Only unbound local builds can opt into a public GitHub repository.
pub fn repository(settings: &crate::settings::Settings) -> Option<&str> {
    REPOSITORY
        .or(settings.update_source.as_deref())
        .filter(|s| player_releases::Repo::parse(s).is_ok())
}

pub fn parse_source(raw: &str) -> Result<Option<String>, player_releases::Error> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let slug = raw.strip_prefix("https://github.com/").unwrap_or(raw);
    let slug = slug.strip_suffix('/').unwrap_or(slug);
    player_releases::Repo::parse(slug)?;
    Ok(Some(slug.to_owned()))
}

pub fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("Riff_{version}_x64_Setup.exe"),
        ("macos", "aarch64") => Some("Riff_{version}_arm64.dmg"),
        ("macos", "x86_64") => Some("Riff_{version}_x64.dmg"),
        ("linux", "x86_64") => {
            let deb = std::env::current_exe()
                .ok()
                .is_some_and(|p| p.starts_with("/usr/lib/riff"));
            Some(if deb {
                "Riff_{version}_amd64.deb"
            } else {
                "Riff_{version}_x86_64.tar.gz"
            })
        }
        _ => None,
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub type Response = Result<Option<ReleaseUpdate>, player_releases::Error>;

pub struct Updater {
    next: Instant,
    pub busy: bool,
    pub manual: bool,
}

impl Updater {
    pub fn new(now: Instant) -> Self {
        Self {
            next: now + Duration::from_secs(3),
            busy: false,
            manual: false,
        }
    }

    pub fn due(&self, now: Instant, enabled: bool) -> bool {
        enabled && !self.busy && now >= self.next
    }

    pub fn check(&mut self, manual: bool, tx: &Sender, settings: &crate::settings::Settings) {
        if self.busy {
            self.manual |= manual;
            return;
        }
        let Some(repo) = repository(settings).map(str::to_owned) else {
            return;
        };
        self.busy = true;
        self.manual = manual;
        let tx = tx.clone();
        let handle = std::thread::Builder::new()
            .name("release-check".into())
            .spawn(move || {
                let result = player_releases::check_with_options(
                    &repo,
                    VERSION,
                    &CheckOptions::new()
                        .with_asset_template(asset_name())
                        .with_user_agent(concat!("Riff-Desktop/", env!("CARGO_PKG_VERSION")))
                        .with_max_notes_chars(1200),
                );
                let _ = tx.send_blocking(Message::Update(result));
            });
        if handle.is_err() {
            self.complete(Instant::now(), false);
        }
    }

    pub fn complete(&mut self, now: Instant, success: bool) {
        self.busy = false;
        self.next = now + if success { INTERVAL } else { BACKOFF };
    }
}

pub fn should_prompt(
    manual: bool,
    enabled: bool,
    skipped: Option<&str>,
    remote: &str,
    snooze: u64,
    now: u64,
) -> bool {
    manual
        || (enabled
            && skipped != Some(remote)
            && (now >= snooze || snooze - now > INTERVAL.as_secs()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use player_releases::{Repo, Version, parse_latest_response};

    #[test]
    fn accepts_only_public_github_paths_and_clear() {
        for input in [" music/riff ", "https://github.com/music/riff/"] {
            assert_eq!(parse_source(input).unwrap().as_deref(), Some("music/riff"));
        }
        assert_eq!(parse_source(" ").unwrap(), None);
        for invalid in [
            "https://github.com.evil/riff",
            "http://github.com/music/riff",
            "music/..",
            "music/riff/releases",
            "music/riff?x",
            "x:y/riff",
        ] {
            assert!(parse_source(invalid).is_err());
        }
    }

    #[test]
    fn distribution_builds_keep_the_compiled_source() {
        let settings = crate::settings::Settings {
            update_source: Some("example/custom".into()),
            ..Default::default()
        };
        assert_eq!(repository(&settings), REPOSITORY.or(Some("example/custom")));
    }

    #[test]
    fn check_is_bounded_and_backoff_is_shorter_than_normal_interval() {
        let start = Instant::now();
        let mut u = Updater::new(start);
        assert!(!u.due(start, true));
        assert!(u.due(start + Duration::from_secs(3), true));
        assert!(!u.due(start + INTERVAL, false));
        u.busy = true;
        assert!(!u.due(start + INTERVAL, true));
        u.complete(start, true);
        assert!(!u.due(start + BACKOFF, true));
        assert!(u.due(start + INTERVAL, true));
        u.complete(start, false);
        assert!(u.due(start + BACKOFF, true));
    }

    #[test]
    fn manual_check_overrides_skip_and_later() {
        assert!(should_prompt(true, false, Some("2.0.0"), "2.0.0", 6000, 0));
        assert!(!should_prompt(false, true, Some("2.0.0"), "2.0.0", 0, 10));
        assert!(should_prompt(false, true, Some("2.0.0"), "2.0.1", 0, 10));
        assert!(!should_prompt(false, true, None, "2.0.1", 1500, 100));
        assert!(should_prompt(false, true, None, "2.0.1", u64::MAX, 0));
    }

    #[test]
    fn actual_packaging_names_and_canonical_downloads() {
        let repo = Repo::parse("test/riff").unwrap();
        let version = Version::parse(VERSION).unwrap();
        for asset in [
            "Riff_{version}_x64_Setup.exe",
            "Riff_{version}_arm64.dmg",
            "Riff_{version}_x64.dmg",
            "Riff_{version}_amd64.deb",
            "Riff_{version}_x86_64.tar.gz",
        ] {
            let name = asset.replace("{version}", "999.4.0");
            let body = serde_json::json!({"tag_name":"v999.4.0","assets":[{
                "name":name, "state":"uploaded","browser_download_url":"https://malicious.test"}]});
            let u = parse_latest_response(
                &repo,
                &version,
                200,
                body.to_string().as_bytes(),
                Some(asset),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                u.installer_url.unwrap(),
                format!("https://github.com/test/riff/releases/download/v999.4.0/{name}")
            );
        }
    }
}
