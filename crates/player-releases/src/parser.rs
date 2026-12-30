use semver::Version;
use serde::Deserialize;

use crate::notes::sanitize_notes;
use crate::validate::{Repo, expand_asset_template, is_newer_stable, parse_canonical_release_tag};
use crate::{
    DEFAULT_MAX_NOTES_CHARS, Error, MAX_NOTES_CHARS_LIMIT, MAX_RESPONSE_BYTES, ReleaseUpdate,
};

/// Minimal subset of GitHub's `/repos/{owner}/{repo}/releases/latest` JSON schema.
///
/// Security note: URL fields (`html_url`, `url`, `upload_url`, `tarball_url`,
/// `zipball_url`, `assets[].browser_download_url`, etc.) are intentionally omitted
/// so untrusted URLs from the response are never deserialized or used.
#[derive(Debug, Deserialize)]
struct GithubReleasePayload {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Option<Vec<GithubAssetPayload>>,
}

#[derive(Debug, Deserialize)]
struct GithubAssetPayload {
    name: String,
    #[serde(default)]
    state: Option<String>,
}

impl GithubAssetPayload {
    fn is_uploaded(&self) -> bool {
        match self.state.as_deref() {
            None | Some("uploaded") => true,
            Some(_) => false,
        }
    }
}

/// Parses an HTTP response from `GET /repos/{owner}/{repo}/releases/latest`
/// without performing any network I/O, using [`DEFAULT_MAX_NOTES_CHARS`].
///
/// # Behavior
///
/// - `404` -> `Ok(None)` (repository has no published releases).
/// - `403` -> `Err(Error::Forbidden)`.
/// - `429` -> `Err(Error::RateLimited)`.
/// - Any other non-`200` status -> `Err(Error::HttpStatus(status_code))`.
/// - `200` with `body.len() > MAX_RESPONSE_BYTES` (1 MiB) -> `Err(Error::ResponseTooLarge)`.
/// - `200` with `draft: true`, `prerelease: true`, SemVer pre-release tag, or
///   version older than / equal to `current` -> `Ok(None)`.
/// - `200` with newer stable SemVer release -> `Ok(Some(ReleaseUpdate))` containing
///   canonical `release_url` and optional `installer_url` (present only on strict
///   byte-for-byte filename match).
pub fn parse_latest_response(
    repo: &Repo,
    current: &Version,
    status_code: u16,
    body: &[u8],
    asset_template: Option<&str>,
) -> Result<Option<ReleaseUpdate>, Error> {
    parse_latest_response_with_limit(
        repo,
        current,
        status_code,
        body,
        asset_template,
        DEFAULT_MAX_NOTES_CHARS,
    )
}

/// Parses an HTTP response from `GET /repos/{owner}/{repo}/releases/latest`
/// with a custom plain-text notes character limit (`max_notes_chars`).
pub fn parse_latest_response_with_limit(
    repo: &Repo,
    current: &Version,
    status_code: u16,
    body: &[u8],
    asset_template: Option<&str>,
    max_notes_chars: usize,
) -> Result<Option<ReleaseUpdate>, Error> {
    if max_notes_chars > MAX_NOTES_CHARS_LIMIT {
        return Err(Error::InvalidOptions(
            "max_notes_chars exceeds MAX_NOTES_CHARS_LIMIT (16384)",
        ));
    }

    // Validate `asset_template` upfront even on 404/up-to-date responses so caller bugs
    // in template syntax never fail silently until a release is published.
    if let Some(template) = asset_template {
        crate::validate::validate_asset_template(template)?;
    }

    match status_code {
        404 => return Ok(None),
        403 => return Err(Error::Forbidden),
        429 => return Err(Error::RateLimited),
        200 => {}
        other => return Err(Error::HttpStatus(other)),
    }

    if body.len() > MAX_RESPONSE_BYTES {
        return Err(Error::ResponseTooLarge);
    }

    let payload: GithubReleasePayload =
        serde_json::from_slice(body).map_err(|err| Error::InvalidJson(err.to_string()))?;

    if payload.draft || payload.prerelease {
        return Ok(None);
    }

    let (canonical_tag, remote_version) = parse_canonical_release_tag(&payload.tag_name)?;

    if !is_newer_stable(&remote_version, current) {
        return Ok(None);
    }

    let installer_url = match asset_template {
        Some(template) => {
            let expected_name = expand_asset_template(template, &remote_version)?;
            let has_exact_asset = payload
                .assets
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .any(|asset| asset.name == expected_name && asset.is_uploaded());

            if has_exact_asset {
                Some(repo.canonical_release_asset_url(&canonical_tag, &expected_name))
            } else {
                None
            }
        }
        None => None,
    };

    let release_url = repo.canonical_release_tag_url(&canonical_tag);
    let notes = payload
        .body
        .as_deref()
        .map(|raw| sanitize_notes(raw, max_notes_chars))
        .unwrap_or_default();

    Ok(Some(ReleaseUpdate {
        version: remote_version,
        tag: canonical_tag,
        notes,
        release_url,
        installer_url,
    }))
}
