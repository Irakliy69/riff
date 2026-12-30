//! Lightweight synchronous GitHub Releases update checker.
//!
//! `player-releases` checks whether a newer stable release exists in the official
//! GitHub Releases of a public repository without an authentication token, and
//! builds canonical release/installer URLs strictly from validated components.
//!
//! # Responsibilities & Guarantees
//!
//! - **Single endpoint**: requests only
//!   `https://api.github.com/repos/{owner}/{repo}/releases/latest` over HTTPS
//!   (`rustls`), with `max_redirects = 0`, no authentication headers, validated
//!   `owner/name`, `Accept: application/vnd.github+json`, `User-Agent`, timeout,
//!   and a hard 1 MiB response body limit ([`MAX_RESPONSE_BYTES`]).
//! - **Separate pure parser**: [`parse_latest_response`] and
//!   [`parse_latest_response_with_limit`] process HTTP status codes (`200`,
//!   `404`, `403`, `429`, etc.) and JSON payloads without network I/O.
//! - **Untrusted URLs ignored**: URL fields inside GitHub's JSON response
//!   (`html_url`, `browser_download_url`, `url`, etc.) are never deserialized or
//!   trusted. Canonical `https://github.com/{owner}/{repo}/releases/...` links
//!   are constructed exclusively from validated repository, tag, and expected
//!   installer filename components.
//! - **No side effects**: never downloads or executes installers, spawns no
//!   background schedulers, and contains no UI or async runtime (`tokio`).
//!
//! # Example
//!
//! ```no_run
//! use player_releases::check;
//!
//! // Run on a dedicated worker thread:
//! match check("owner/riff", "0.1.0", Some("Riff_{version}_amd64.deb")) {
//!     Ok(Some(update)) => {
//!         println!("New version {} ({})", update.version, update.release_url);
//!         if let Some(installer) = update.installer_url {
//!             println!("Verified installer URL: {installer}");
//!         }
//!     }
//!     Ok(None) => println!("Up to date (or no stable release published)"),
//!     Err(err) => eprintln!("Release check failed: {err}"),
//! }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod client;
mod notes;
mod parser;
mod validate;

use std::fmt;
use std::time::Duration;

pub use notes::sanitize_notes;
pub use parser::{parse_latest_response, parse_latest_response_with_limit};
pub use semver::Version;
pub use validate::{Repo, expand_asset_template, parse_version};

/// Maximum accepted GitHub API response body size in bytes (1 MiB = 1,048,576 bytes).
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Default total HTTP timeout for [`check`] (10 seconds).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum allowed HTTP timeout in [`CheckOptions`] (300 seconds).
pub const MAX_TIMEOUT: Duration = Duration::from_secs(300);

/// Default character limit for sanitized plain-text release notes.
pub const DEFAULT_MAX_NOTES_CHARS: usize = 2_000;

/// Maximum configurable character limit for sanitized plain-text release notes.
pub const MAX_NOTES_CHARS_LIMIT: usize = 16_384;

/// Default `User-Agent` header value sent to GitHub's REST API.
pub const DEFAULT_USER_AGENT: &str = concat!("player-releases/", env!("CARGO_PKG_VERSION"));

/// `Accept` header sent to GitHub's REST API.
pub const GITHUB_ACCEPT_HEADER: &str = "application/vnd.github+json";

/// Configuration options for [`check_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOptions<'a> {
    /// Expected installer filename template for the current platform, e.g.
    /// `Some("Riff_{version}_amd64.deb")`.
    ///
    /// `{version}` is replaced with the validated SemVer string without a leading `v`
    /// (for example, `"0.2.0"`). When `None`, `installer_url` in [`ReleaseUpdate`]
    /// will always be `None`.
    pub asset_template: Option<&'a str>,
    /// `User-Agent` header sent to `api.github.com` (required by GitHub REST API).
    pub user_agent: &'a str,
    /// Total end-to-end timeout for the HTTP request and body read.
    pub timeout: Duration,
    /// Maximum length of [`ReleaseUpdate::notes`] in Unicode scalar values (`char`s).
    pub max_notes_chars: usize,
}

impl Default for CheckOptions<'static> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> CheckOptions<'a> {
    /// Creates options with [`DEFAULT_USER_AGENT`], [`DEFAULT_TIMEOUT`],
    /// [`DEFAULT_MAX_NOTES_CHARS`], and no installer template (`None`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            asset_template: None,
            user_agent: DEFAULT_USER_AGENT,
            timeout: DEFAULT_TIMEOUT,
            max_notes_chars: DEFAULT_MAX_NOTES_CHARS,
        }
    }

    /// Sets the expected platform installer filename template (with optional `{version}`).
    #[must_use]
    pub const fn with_asset_template(mut self, asset_template: Option<&'a str>) -> Self {
        self.asset_template = asset_template;
        self
    }

    /// Sets a custom `User-Agent` header value.
    #[must_use]
    pub const fn with_user_agent(mut self, user_agent: &'a str) -> Self {
        self.user_agent = user_agent;
        self
    }

    /// Sets the end-to-end HTTP request timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the maximum character count for sanitized plain-text release notes.
    #[must_use]
    pub const fn with_max_notes_chars(mut self, max_notes_chars: usize) -> Self {
        self.max_notes_chars = max_notes_chars;
        self
    }
}

/// Information about a newer stable release available on GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseUpdate {
    /// Parsed semantic version of the release (without any leading `v`).
    pub version: Version,
    /// Validated canonical Git tag of the release (e.g. `"v0.2.0"` or `"0.2.0"`).
    pub tag: String,
    /// Sanitized, bounded plain-text release notes.
    pub notes: String,
    /// Canonical release page URL constructed from validated components:
    /// `https://github.com/{owner}/{repo}/releases/tag/{tag}`.
    pub release_url: String,
    /// Canonical installer download URL constructed from validated components:
    /// `https://github.com/{owner}/{repo}/releases/download/{tag}/{asset_name}`.
    ///
    /// Populated (`Some`) **only** when `asset_template` was provided and the
    /// release contains an uploaded asset whose `name` matches the expanded
    /// expected filename byte-for-byte.
    pub installer_url: Option<String>,
}

/// Errors returned by release checking and parsing routines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Repository slug is not a valid `owner/name` identifier.
    InvalidRepo,
    /// Current application version string is not valid SemVer.
    InvalidCurrentVersion,
    /// Installer filename template is empty, contains disallowed characters/paths,
    /// or uses an unsupported `{...}` placeholder.
    InvalidAssetTemplate,
    /// One of the [`CheckOptions`] parameters (`user_agent`, `timeout`, or `max_notes_chars`)
    /// failed validation.
    InvalidOptions(&'static str),
    /// GitHub API returned `403 Forbidden` (access denied or unauthenticated rate limit).
    Forbidden,
    /// GitHub API returned `429 Too Many Requests` (rate limit exceeded).
    RateLimited,
    /// GitHub API returned an unexpected HTTP status code (other than `200`, `404`, `403`, `429`).
    HttpStatus(u16),
    /// Response body exceeded [`MAX_RESPONSE_BYTES`] (1 MiB).
    ResponseTooLarge,
    /// Network operation timed out.
    Timeout,
    /// Transport, DNS, TLS, or HTTP protocol error.
    Network(String),
    /// Response body was not valid UTF-8 JSON matching the expected GitHub Release object.
    InvalidJson(String),
    /// Published release `tag_name` was not canonical SemVer (with optional `v` prefix).
    InvalidReleaseTag(String),
}

impl Error {
    /// Returns `true` when the error corresponds to GitHub rate limiting or
    /// forbidden access (`403` or `429`).
    #[must_use]
    pub const fn is_rate_limited(&self) -> bool {
        matches!(self, Self::Forbidden | Self::RateLimited)
    }

    /// Returns the associated HTTP status code, if this error originated from an HTTP status.
    #[must_use]
    pub const fn http_status(&self) -> Option<u16> {
        match self {
            Self::Forbidden => Some(403),
            Self::RateLimited => Some(429),
            Self::HttpStatus(code) => Some(*code),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRepo => {
                f.write_str("invalid GitHub repository identifier (expected 'owner/name')")
            }
            Self::InvalidCurrentVersion => {
                f.write_str("invalid current version (expected valid SemVer)")
            }
            Self::InvalidAssetTemplate => f.write_str(
                "invalid installer filename template (only safe filename characters and '{version}' are allowed)",
            ),
            Self::InvalidOptions(msg) => write!(f, "invalid check options: {msg}"),
            Self::Forbidden => {
                f.write_str("GitHub API returned HTTP 403 Forbidden (rate limit or access denied)")
            }
            Self::RateLimited => {
                f.write_str("GitHub API returned HTTP 429 Too Many Requests (rate limited)")
            }
            Self::HttpStatus(code) => write!(f, "unexpected HTTP status from GitHub API: {code}"),
            Self::ResponseTooLarge => write!(
                f,
                "GitHub API response exceeded {} bytes limit",
                MAX_RESPONSE_BYTES
            ),
            Self::Timeout => f.write_str("GitHub release check timed out"),
            Self::Network(msg) => write!(f, "network error while checking releases: {msg}"),
            Self::InvalidJson(msg) => write!(f, "invalid GitHub release JSON response: {msg}"),
            Self::InvalidReleaseTag(tag) => {
                write!(f, "invalid SemVer tag in GitHub release: '{tag}'")
            }
        }
    }
}

impl std::error::Error for Error {}

/// Synchronously checks GitHub Releases for a newer stable release of `repo`.
///
/// Designed to be invoked from a worker thread. Uses [`DEFAULT_TIMEOUT`] (10s),
/// [`DEFAULT_USER_AGENT`], `Accept: application/vnd.github+json`, `rustls` HTTPS,
/// no authentication token, no redirects, and a 1 MiB response body limit.
///
/// # Parameters
///
/// - `repo`: Public GitHub repository slug in `"owner/name"` form.
/// - `current`: Current running SemVer version (e.g. `"0.1.0"` or `"v0.1.0"`).
/// - `asset_template`: Optional expected installer filename for the current OS/arch,
///   supporting `{version}` substitution (e.g. `Some("Riff_{version}_amd64.deb")`).
///
/// # Returns
///
/// - `Ok(Some(ReleaseUpdate))` if a non-draft, non-prerelease version strictly newer
///   than `current` is available.
/// - `Ok(None)` if the repository has no releases (`404`), or the latest release is
///   older, equal, a draft, or a pre-release.
/// - `Err(Error)` on validation failure, `403`/`429` rate limits, unexpected HTTP status,
///   response larger than 1 MiB, malformed JSON/tag, or transport timeout/failure.
pub fn check(
    repo: &str,
    current: &str,
    asset_template: Option<&str>,
) -> Result<Option<ReleaseUpdate>, Error> {
    let options = CheckOptions::new().with_asset_template(asset_template);
    check_with_options(repo, current, &options)
}

/// Synchronously checks GitHub Releases for a newer stable release using custom [`CheckOptions`].
pub fn check_with_options(
    repo: &str,
    current: &str,
    options: &CheckOptions<'_>,
) -> Result<Option<ReleaseUpdate>, Error> {
    let repo = Repo::parse(repo)?;
    let current = parse_version(current)?;
    validate::validate_options(options)?;
    client::fetch_latest_release(&repo, &current, options)
}
