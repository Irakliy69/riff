use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use semver::Version;

use crate::{CheckOptions, Error, MAX_NOTES_CHARS_LIMIT, MAX_TIMEOUT};

/// Maximum length of a GitHub account/organization name.
const MAX_OWNER_LEN: usize = 39;
/// Maximum length of a GitHub repository name.
const MAX_REPO_NAME_LEN: usize = 100;
/// Maximum length of a release tag or installer filename.
const MAX_IDENTIFIER_LEN: usize = 128;
/// Maximum length of a `User-Agent` header value.
const MAX_USER_AGENT_LEN: usize = 256;

/// Validated GitHub repository identifier (`owner/name`).
///
/// Guarantees that both `owner` and `name` consist strictly of URL-path-safe
/// ASCII characters and cannot introduce path traversal, query injection,
/// percent-encoding ambiguity, or host redirection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Repo {
    owner: String,
    name: String,
}

impl Repo {
    /// Validates and constructs a [`Repo`] from separate `owner` and `name` parts.
    pub fn new(owner: &str, name: &str) -> Result<Self, Error> {
        if !is_valid_owner(owner) || !is_valid_repo_name(name) {
            return Err(Error::InvalidRepo);
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    /// Parses and validates a `"owner/name"` repository slug.
    pub fn parse(slug: &str) -> Result<Self, Error> {
        let Some((owner, name)) = slug.split_once('/') else {
            return Err(Error::InvalidRepo);
        };
        Self::new(owner, name)
    }

    /// Validated GitHub repository owner (user or organization).
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Validated GitHub repository name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Canonical GitHub REST API URL for fetching the latest published release:
    /// `https://api.github.com/repos/{owner}/{name}/releases/latest`.
    #[must_use]
    pub fn api_latest_release_url(&self) -> String {
        format!(
            "https://api.github.com/repos/{}/{}/releases/latest",
            self.owner, self.name
        )
    }

    /// Constructs the canonical HTML release page URL on `github.com` from a validated tag.
    pub(crate) fn canonical_release_tag_url(&self, canonical_tag: &str) -> String {
        debug_assert!(is_safe_tag_segment(canonical_tag));
        format!(
            "https://github.com/{}/{}/releases/tag/{}",
            self.owner, self.name, canonical_tag
        )
    }

    /// Constructs the canonical asset download URL on `github.com` from a validated tag
    /// and a validated asset filename.
    pub(crate) fn canonical_release_asset_url(
        &self,
        canonical_tag: &str,
        validated_asset_name: &str,
    ) -> String {
        debug_assert!(is_safe_tag_segment(canonical_tag));
        debug_assert!(is_valid_asset_filename(validated_asset_name));
        format!(
            "https://github.com/{}/{}/releases/download/{}/{}",
            self.owner, self.name, canonical_tag, validated_asset_name
        )
    }
}

impl fmt::Display for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl FromStr for Repo {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn is_valid_owner(owner: &str) -> bool {
    let bytes = owner.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_OWNER_LEN {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

fn is_valid_repo_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_REPO_NAME_LEN {
        return false;
    }
    if name == "." || name == ".." || name.contains("..") {
        return false;
    }
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".git") {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.'))
}

/// Parses a current application version string into SemVer, allowing an optional
/// leading lowercase `'v'` (e.g. `"0.1.0"` or `"v0.1.0"`).
pub fn parse_version(raw: &str) -> Result<Version, Error> {
    if raw.is_empty() || raw.len() > MAX_IDENTIFIER_LEN {
        return Err(Error::InvalidCurrentVersion);
    }
    let stripped = raw.strip_prefix('v').unwrap_or(raw);
    let version = Version::parse(stripped).map_err(|_| Error::InvalidCurrentVersion)?;
    if version.to_string() != stripped {
        return Err(Error::InvalidCurrentVersion);
    }
    Ok(version)
}

/// Parses and canonicalizes a remote GitHub release `tag_name`.
///
/// Accepts strictly canonical SemVer with or without a single leading lowercase `'v'`
/// (such as `"v0.2.0"` or `"0.2.0"`), returning `(canonical_tag, parsed_version)`
/// where `canonical_tag` is reconstructed directly from the validated `Version`.
pub(crate) fn parse_canonical_release_tag(raw_tag: &str) -> Result<(String, Version), Error> {
    if raw_tag.is_empty() || raw_tag.len() > MAX_IDENTIFIER_LEN {
        return Err(Error::InvalidReleaseTag(bounded_error_snippet(raw_tag)));
    }

    let (has_v_prefix, ver_part) = match raw_tag.strip_prefix('v') {
        Some(rest) => (true, rest),
        None => (false, raw_tag),
    };

    let version = Version::parse(ver_part)
        .map_err(|_| Error::InvalidReleaseTag(bounded_error_snippet(raw_tag)))?;

    let canonical_tag = if has_v_prefix {
        format!("v{version}")
    } else {
        version.to_string()
    };

    if canonical_tag != raw_tag || !is_safe_tag_segment(&canonical_tag) {
        return Err(Error::InvalidReleaseTag(bounded_error_snippet(raw_tag)));
    }

    Ok((canonical_tag, version))
}

fn bounded_error_snippet(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).take(64).collect()
}

fn is_safe_tag_segment(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_IDENTIFIER_LEN
        && !tag.contains("..")
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'-' | b'+'))
}

/// Returns `true` if `candidate` is a stable (non-prerelease) version with strictly
/// higher SemVer 2.0.0 precedence than `current` (ignoring build metadata per SemVer §10).
pub(crate) fn is_newer_stable(candidate: &Version, current: &Version) -> bool {
    if !candidate.pre.is_empty() {
        return false;
    }
    match (candidate.major, candidate.minor, candidate.patch).cmp(&(
        current.major,
        current.minor,
        current.patch,
    )) {
        Ordering::Greater => true,
        Ordering::Less => false,
        // Same major.minor.patch: stable `candidate` is only newer when `current` is a pre-release.
        Ordering::Equal => !current.pre.is_empty(),
    }
}

/// Expands `{version}` inside an installer filename template and validates the
/// resulting filename.
///
/// Only `[A-Za-z0-9._+-]` characters are allowed in the rendered filename (starting
/// and ending with an ASCII alphanumeric character, max 128 bytes, no `..`, no path
/// separators, and no unknown `{...}` placeholders).
pub fn expand_asset_template(template: &str, version: &Version) -> Result<String, Error> {
    if template.is_empty() || template.len() > MAX_IDENTIFIER_LEN {
        return Err(Error::InvalidAssetTemplate);
    }

    let version_str = version.to_string();
    let mut rendered = String::with_capacity(template.len() + version_str.len());
    let mut rest = template;

    while let Some(brace_idx) = rest.find(['{', '}']) {
        let (before, after) = rest.split_at(brace_idx);
        rendered.push_str(before);
        if let Some(remaining) = after.strip_prefix("{version}") {
            rendered.push_str(&version_str);
            rest = remaining;
        } else {
            return Err(Error::InvalidAssetTemplate);
        }
        if rendered.len() > MAX_IDENTIFIER_LEN {
            return Err(Error::InvalidAssetTemplate);
        }
    }
    rendered.push_str(rest);

    if !is_valid_asset_filename(&rendered) {
        return Err(Error::InvalidAssetTemplate);
    }

    Ok(rendered)
}

pub(crate) fn validate_asset_template(template: &str) -> Result<(), Error> {
    let dummy = Version::new(0, 0, 0);
    expand_asset_template(template, &dummy).map(|_| ())
}

pub(crate) fn is_valid_asset_filename(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IDENTIFIER_LEN {
        return false;
    }
    if name.contains("..") {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-' | b'+'))
}

pub(crate) fn validate_options(options: &CheckOptions<'_>) -> Result<(), Error> {
    if !is_valid_user_agent(options.user_agent) {
        return Err(Error::InvalidOptions(
            "user_agent must be 1..=256 visible ASCII bytes without leading/trailing whitespace or control characters",
        ));
    }
    if options.timeout.is_zero() || options.timeout > MAX_TIMEOUT {
        return Err(Error::InvalidOptions(
            "timeout must be non-zero and at most 300 seconds",
        ));
    }
    if options.max_notes_chars > MAX_NOTES_CHARS_LIMIT {
        return Err(Error::InvalidOptions(
            "max_notes_chars exceeds MAX_NOTES_CHARS_LIMIT (16384)",
        ));
    }
    if let Some(template) = options.asset_template {
        validate_asset_template(template)?;
    }
    Ok(())
}

fn is_valid_user_agent(ua: &str) -> bool {
    let bytes = ua.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_USER_AGENT_LEN {
        return false;
    }
    if bytes[0] == b' ' || bytes[bytes.len() - 1] == b' ' {
        return false;
    }
    bytes.iter().all(|b| (0x20..=0x7E).contains(b))
}
