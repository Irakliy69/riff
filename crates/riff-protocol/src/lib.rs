//! Local, bounded messages between the desktop controller and its web player.
//! The web page has no IPC endpoint. Only native code writes these messages.

pub mod catalog;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, BufRead, Read, Write};
use url::Url;

/// The engine and the optional browser companion use the same local, versioned script.
pub fn player_script(rule: QualityRule, theme: Theme) -> String {
    let rule = serde_json::to_string(&rule).expect("serializable quality mode");
    include_str!("../../riff-player/src/player.js")
        .replace(
            "/* QUALITY_GUARD */",
            include_str!("../../riff-player/src/quality.js"),
        )
        .replace(
            "/* THEME_STYLES */",
            include_str!("../../riff-player/src/themes.css"),
        )
        .replace(
            "/* INITIAL_THEME */",
            &serde_json::to_string(&theme).unwrap(),
        )
        .replace(
            "createQualityGuard(\"strict\",",
            &format!("createQualityGuard({rule},"),
        )
}

pub const MAX_FRAME: usize = 64 * 1024;
pub const HOME: &str = "https://www.deezer.com/en/";
pub const LOGIN: &str = "https://account.deezer.com/en/login/";
pub const DESKTOP_LOGIN: &str = "https://account.deezer.com/en/login/?source=electron&redirect_uri=https://www.deezer.com/desktop/login/electron/callback?source=electron";
pub const MAX_MEDIA_MS: u32 = 24 * 60 * 60 * 1000;
pub const PERSISTED_AUTH_COOKIES: &[&str] = &[
    "arl",
    "jwt",
    "jwt-Deezer",
    "refresh-token",
    "refresh-token-Deezer",
    "account_id",
    "familyUserId",
];

pub fn autolog_url(arl: &str) -> String {
    format!("https://account.deezer.com/autolog/?arl={arl}&appName=deezer&path=%2F")
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

impl Default for Geometry {
    fn default() -> Self {
        Self {
            width: 1180,
            height: 780,
            maximized: false,
        }
    }
}

impl Geometry {
    pub fn bounded(self) -> Self {
        Self {
            width: self.width.clamp(720, 7680),
            height: self.height.clamp(480, 4320),
            ..self
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Graphite,
    Covers,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Launch {
    pub geometry: Geometry,
    pub login: bool,
    pub economy: bool,
    pub hidden: bool,
    pub resume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arl: Option<String>,
    #[serde(default)]
    pub quality: QualityRule,
    #[serde(default)]
    pub theme: Theme,
}

impl Launch {
    pub fn initial_url(&self) -> String {
        if let Some(arl) = self.arl.as_deref().and_then(parse_arl) {
            autolog_url(&arl)
        } else if self.login {
            LOGIN.to_owned()
        } else {
            self.resume
                .as_deref()
                .filter(|s| is_resume_url(s))
                .unwrap_or(HOME)
                .to_owned()
        }
    }
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Unknown,
    Playing,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum QualityRule {
    #[default]
    Strict,
    Known,
    Observe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Flac,
    Mp3,
    Aac,
    Opus,
    Other,
    #[default]
    Unknown,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Self::Flac => "FLAC",
            Self::Mp3 => "MP3",
            Self::Aac => "AAC",
            Self::Opus => "Opus",
            Self::Other => "Другой формат",
            Self::Unknown => "Не определён",
        }
    }

    pub fn from_mime(mime: &str) -> Self {
        match mime
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "audio/flac" | "audio/x-flac" => Self::Flac,
            "audio/mpeg" | "audio/mp3" => Self::Mp3,
            "audio/aac" | "audio/aacp" => Self::Aac,
            "audio/opus" => Self::Opus,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioReport {
    pub exact: bool,
    pub channels: u8,
    pub rate: u32,
    pub samples: u32,
    pub html: bool,
    pub mse_flac: bool,
    pub mse_mp4: bool,
    pub buffered: bool,
    pub ready: bool,
}

impl AudioReport {
    pub fn passes(&self) -> bool {
        self.exact
            && self.samples == 8192
            && self.channels == 2
            && self.rate == 44100
            && self.html
            && self.mse_mp4
            && self.buffered
            && self.ready
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Playback {
    pub track_id: Option<u64>,
    pub profile_id: Option<u64>,
    pub signed_in: Option<bool>,
    pub choose_profile: bool,
    pub ended: bool,
    pub state: Transport,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: Option<String>,
    pub position: u32,
    pub duration: u32,
    pub volume: Option<u8>,
    pub favorite: Option<bool>,
    pub seekable: bool,
    pub format: Format,
    pub blocked: bool,
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(240)
        .collect::<String>()
        .trim()
        .to_string()
}

impl Playback {
    /// Treat everything derived from the document as untrusted, including artwork URLs.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.title = clean(&self.title);
        self.artist = clean(&self.artist);
        self.album = clean(&self.album);
        self.cover = self.cover.filter(|s| is_cover_url(s));
        self.duration = self.duration.min(MAX_MEDIA_MS);
        self.position = self.position.min(if self.duration > 0 {
            self.duration
        } else {
            MAX_MEDIA_MS
        });
        self.volume = self.volume.filter(|v| *v <= 100);
        self.seekable &= self.duration > 0;
        if self.title.is_empty() && self.state == Transport::Paused {
            self.state = Transport::Unknown;
        }
        self
    }

    pub fn same_track(&self, other: &Self) -> bool {
        self.title == other.title && self.artist == other.artist && self.album == other.album
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Control {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Favorite,
    Lyrics,
    Seek(u32),
    Volume(u8),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Command {
    Show,
    Hide,
    Quit,
    Hibernate,
    Economy(bool),
    Quality(QualityRule),
    Theme(Theme),
    Track(u64),
    Login,
    Authenticate(String),
    Logout,
    Control(Control),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Event {
    Ready,
    Close,
    Settings,
    Appearance,
    Sound,
    Mini,
    Browser,
    External(String),
    Exit,
    Geometry(Geometry),
    Snapshot(Playback),
    AudioResponse(Format),
    Page {
        player: bool,
        resume: Option<String>,
        #[serde(default)]
        login_form: bool,
        #[serde(default)]
        account_prompt: bool,
    },
    Failed,
    Crashed,
    Hibernating,
}

pub fn write_frame<W: Write, T: Serialize>(out: &mut W, value: &T) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "oversized player message",
        ));
    }
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    out.flush()
}

/// Never use unbounded read_line on a pipe. A malformed message ends the session.
pub fn read_frame<R: BufRead, T: DeserializeOwned>(input: &mut R) -> io::Result<Option<T>> {
    let mut buf = Vec::with_capacity(256);
    let len = input
        .take((MAX_FRAME + 1) as u64)
        .read_until(b'\n', &mut buf)?;
    if len == 0 {
        return Ok(None);
    }
    if buf.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid player frame",
        ));
    }
    serde_json::from_slice(&buf).map(Some).map_err(Into::into)
}

fn https(raw: &str) -> Option<Url> {
    if raw.len() > 8192 || raw.chars().any(|c| c.is_control() || c == '\\') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.domain().is_some())
    .then_some(url)
}

pub fn is_player_url(raw: &str) -> bool {
    https(raw).is_some_and(|url| {
        matches!(url.domain(), Some("www.deezer.com" | "deezer.com"))
            && !url.path().starts_with("/autolog/")
            && url.path() != "/autolog"
    })
}

fn is_account_segment(path: &str, target: &str) -> bool {
    let trimmed = path.trim_matches('/');
    trimmed == target || trimmed.ends_with(&format!("/{target}"))
}

pub fn is_account_login_url(raw: &str) -> bool {
    https(raw).is_some_and(|url| {
        url.domain() == Some("account.deezer.com")
            && (is_account_segment(url.path(), "login") || is_account_segment(url.path(), "signup"))
    })
}

pub fn is_account_prompt_url(raw: &str) -> bool {
    https(raw).is_some_and(|url| {
        if url.domain() != Some("account.deezer.com") {
            return false;
        }
        let path = url.path();
        !is_account_segment(path, "autolog")
            && !path.contains("/autolog/")
            && !is_account_segment(path, "login")
            && !is_account_segment(path, "signup")
    })
}

pub fn redact_url_for_log(raw: &str) -> String {
    if raw == "about:blank" {
        return "about:blank".into();
    }
    let Ok(url) = Url::parse(raw) else {
        return "<invalid-url>".into();
    };
    let host = url.host_str().unwrap_or("");
    let path = if url.path().contains("autolog") {
        "/autolog/[redacted]"
    } else {
        url.path()
    };
    format!("{}://{host}{path}", url.scheme())
}

/// Append a bounded, privacy-safe diagnostic line to `~/.cache/riff/riff.log` (never log tokens).
pub fn diag_log(scope: &str, message: &str) {
    use std::fs::{self, OpenOptions};
    let Some(dir) = dirs::cache_dir().map(|d| d.join("riff")) else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("riff.log");
    if fs::metadata(&path).is_ok_and(|m| m.len() > 128 * 1024) {
        let _ = fs::rename(&path, dir.join("riff.prev.log"));
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut file) = options.open(&path) else {
        return;
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let clean: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect();
    let _ = writeln!(file, "{ts} [{scope}] {clean}");
}

pub fn is_internal(raw: &str) -> bool {
    https(raw).is_some_and(|url| {
        matches!(
            url.domain(),
            Some("www.deezer.com" | "deezer.com" | "account.deezer.com" | "connect.deezer.com")
        )
    })
}

fn is_valid_token(s: &str) -> bool {
    ((32..=512).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        || ((64..=512).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
}

/// Extract a validated Deezer session token from an official `deezer://autolog/<token>`
/// callback URL, an `arl=<token>` cookie snippet, or a raw ARL cookie string.
pub fn parse_arl(raw: &str) -> Option<String> {
    if raw.len() > 2048 {
        return None;
    }
    let trimmed = raw.trim().trim_matches(['"', '\'']).trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if let Ok(url) = Url::parse(trimmed)
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
    {
        let token = match (url.scheme(), url.host_str()) {
            ("deezer", Some("autolog")) => Some(url.path().trim_matches('/')),
            ("deezer" | "https", Some("www.deezer.com" | "deezer.com")) => url
                .path()
                .strip_prefix("/autolog/")
                .map(|rest| rest.trim_matches('/')),
            _ => None,
        };
        return token
            .filter(|s| !s.contains('/') && is_valid_token(s))
            .map(str::to_owned);
    }
    if let Some(rest) = trimmed
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("arl="))
        .and_then(|_| trimmed.get(4..))
    {
        let value = rest
            .split([';', ' ', '\t'])
            .next()
            .unwrap_or_default()
            .trim_matches(['"', '\'']);
        return is_valid_token(value).then(|| value.to_owned());
    }
    is_valid_token(trimmed).then(|| trimmed.to_owned())
}

/// Authentication links are never exported from the webview. A browser login
/// starts at a fixed public URL with the browser's own cookies and OAuth state.
pub fn is_identity_provider(raw: &str) -> bool {
    https(raw).is_some_and(|url| {
        matches!(
            url.domain(),
            Some(
                "accounts.google.com"
                    | "appleid.apple.com"
                    | "www.facebook.com"
                    | "m.facebook.com"
                    | "facebook.com"
                    | "login.live.com"
            )
        )
    })
}

/// Only send deliberate clicks on normal HTTPS links to the system browser.
pub fn external_link(raw: &str) -> Option<Url> {
    let url = https(raw)?;
    if is_internal(raw) || is_identity_provider(raw) || url.domain()?.ends_with(".deezer.com") {
        return None;
    }
    if url.query_pairs().any(|(key, _)| {
        matches!(
            key.to_ascii_lowercase().as_str(),
            "state" | "code" | "token" | "access_token" | "id_token" | "redirect_uri" | "session"
        )
    }) {
        return None;
    }
    if url.fragment().is_some() {
        return None;
    }
    Some(url)
}

pub fn is_cover_url(raw: &str) -> bool {
    if raw.len() > 512 {
        return false;
    }
    https(raw).is_some_and(|url| {
        let host = url.domain().unwrap_or_default();
        let path = url.path();
        let Some(cdn) = host.strip_suffix(".dzcdn.net") else {
            return false;
        };
        (cdn == "cdn-images"
            || cdn.strip_prefix("e-cdns-images-").is_some_and(|n| {
                !n.is_empty() && n.len() <= 2 && n.bytes().all(|b| b.is_ascii_digit())
            }))
            && path.starts_with("/images/")
            && (path.ends_with(".jpg") || path.ends_with(".webp") || path.ends_with(".png"))
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

/// Remember only a normal catalogue page, in RAM. Never retain search terms,
/// account/profile pages, authentication redirects or fragments.
pub fn is_resume_url(raw: &str) -> bool {
    if raw.len() > 256 || !is_player_url(raw) {
        return false;
    }
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    let mut parts = url.path().trim_matches('/').split('/').peekable();
    if parts
        .peek()
        .is_some_and(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_lowercase()))
    {
        parts.next();
    }
    match parts.next() {
        Some("" | "home" | "music" | "explore" | "favorites") | None => parts.next().is_none(),
        Some("album" | "playlist" | "track" | "artist" | "show" | "episode") => {
            parts.next().is_some_and(|v| {
                !v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit())
            }) && parts.next().is_none()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn restrict_navigation() {
        assert!(is_internal(LOGIN));
        assert!(is_internal(DESKTOP_LOGIN));
        assert!(is_internal(&autolog_url(
            "0123456789abcdef0123456789abcdef"
        )));
        assert!(is_internal("https://connect.deezer.com/oauth/auth.php"));
        assert!(is_player_url(HOME));
        assert!(!is_player_url(
            "https://www.deezer.com/autolog/0123456789abcdef0123456789abcdef"
        ));
        assert!(is_account_login_url(LOGIN));
        assert!(is_account_login_url(
            "https://account.deezer.com/en-us/login/?redirect_uri=%2F"
        ));
        assert!(!is_account_login_url(&autolog_url(
            "0123456789abcdef0123456789abcdef"
        )));
        assert!(!is_account_prompt_url(&autolog_url(
            "0123456789abcdef0123456789abcdef"
        )));
        assert!(!is_account_prompt_url(LOGIN));
        assert!(is_account_prompt_url(
            "https://account.deezer.com/en/profile"
        ));
        assert!(!is_player_url(LOGIN));
        for uri in [
            "https://www.deezer.com.example.org",
            "https://www.deezer.com@attacker.com",
            "https://evil@www.deezer.com",
            "https://www.deezer.com:444",
            "file:///etc/passwd",
            "http://www.deezer.com",
            "https://www.deezer.com./",
            "javascript:alert(1)",
            "https://support.deezer.com/",
            "https://deezer.com\\@untrusted.org/",
        ] {
            assert!(!is_internal(uri), "{uri}");
        }
        assert!(external_link("https://example.org/help").is_some());
        assert!(external_link("https://example.org/login?code=private").is_none());
        assert!(external_link("https://accounts.google.com/").is_none());
        assert!(external_link("https://www.deezer.com/en/").is_none());
        assert!(external_link("mailto:x@example.com").is_none());
        assert!(external_link("https://127.0.0.1").is_none());
    }

    #[test]
    fn resume_only_public_catalogue() {
        for s in [
            HOME,
            "https://www.deezer.com/us/album/3",
            "https://deezer.com/playlist/489",
        ] {
            assert!(is_resume_url(s));
        }
        for s in [
            LOGIN,
            "https://www.deezer.com/en/login",
            "https://www.deezer.com/en/album/3#abc",
            "https://www.deezer.com/en/search/xxx",
            "https://www.deezer.com/track/1?token=abc",
            "https://www.deezer.com/profile/4",
            "https://example.org/track/7",
        ] {
            assert!(!is_resume_url(s));
        }
    }

    #[test]
    fn bound_artwork_and_metadata() {
        assert!(is_cover_url(
            "https://cdn-images.dzcdn.net/images/cover/abc/250x250.jpg"
        ));
        assert!(is_cover_url(
            "https://e-cdns-images-8.dzcdn.net/images/cover/aa/test.png"
        ));
        assert!(!is_cover_url(
            "https://untrusted.dzcdn.net/images/cover/abc/test.png"
        ));
        assert!(!is_cover_url(
            "https://cdn-images.dzcdn.net/images/cover/abc/test.jpg?x=y"
        ));
        let p = Playback {
            title: format!("a\n\u{202e}{}", "я".repeat(900)),
            cover: Some("file:///bad".into()),
            duration: 100,
            position: 102,
            volume: Some(200),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(p.title.chars().count(), 240);
        assert!(p.title.starts_with("aя"));
        assert_eq!(p.position, 100);
        assert_eq!(p.volume, None);
        assert_eq!(p.cover, None);
    }

    #[test]
    fn bounded_ipc_and_end_of_file() {
        let mut buf = vec![];
        write_frame(&mut buf, &Command::Control(Control::Pause)).unwrap();
        write_frame(&mut buf, &Command::Show).unwrap();
        let mut input = Cursor::new(buf);
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Some(Command::Control(Control::Pause))
        );
        assert_eq!(read_frame(&mut input).unwrap(), Some(Command::Show));
        assert_eq!(read_frame::<_, Command>(&mut input).unwrap(), None);
        assert!(read_frame::<_, Command>(&mut &b"\"Show\""[..]).is_err());
        let mut input = Cursor::new(vec![b'x'; MAX_FRAME * 10]);
        assert!(read_frame::<_, Command>(&mut input).is_err());
        assert_eq!(input.position(), (MAX_FRAME + 1) as u64);
        assert!(write_frame(&mut vec![], &"x".repeat(MAX_FRAME)).is_err());
    }

    #[test]
    fn parse_autolog_links_and_arl_tokens() {
        let hex192 = "a9f0".repeat(48);
        assert_eq!(parse_arl(&hex192).as_deref(), Some(hex192.as_str()));
        assert_eq!(
            parse_arl(&format!("  \"{hex192}\" \n")).as_deref(),
            Some(hex192.as_str())
        );
        assert_eq!(
            parse_arl(&format!("arl={hex192}; Domain=.deezer.com; Path=/")).as_deref(),
            Some(hex192.as_str())
        );
        let short = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_arl(&format!("deezer://autolog/{short}?source=electron")).as_deref(),
            Some(short)
        );
        assert_eq!(parse_arl(short).as_deref(), Some(short));
        assert_eq!(
            parse_arl(&format!("deezer://www.deezer.com/autolog/{hex192}/")).as_deref(),
            Some(hex192.as_str())
        );
        assert_eq!(
            parse_arl(&format!("https://www.deezer.com/autolog/{hex192}")).as_deref(),
            Some(hex192.as_str())
        );
        for bad in [
            "",
            "hello world",
            "deezer://autolog/short",
            "deezer://autolog/0123456789abcdef0123456789abcdef/extra",
            "https://attacker.invalid/autolog/0123456789abcdef0123456789abcdef",
            "http://www.deezer.com/autolog/0123456789abcdef0123456789abcdef",
            "https://www.deezer.com/en/track/12345678",
        ] {
            assert_eq!(parse_arl(bad), None, "{bad}");
        }
    }
}
