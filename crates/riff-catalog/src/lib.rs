//! Public catalogue metadata from `https://api.deezer.com`: identifiers, names,
//! durations and vetted artwork addresses. No account, token, cookie, audio or
//! preview is ever requested, and preview links are dropped while parsing.
//!
//! Calls block for at most [`BUDGET`], so run them on a worker thread.

mod dj;
mod http;
mod wire;

#[cfg(test)]
mod tests;

pub use dj::DjCatalog;
use http::Client;
use riff_protocol::catalog::{Kind, Page, Request, Track};
use std::{fmt, time::Duration};
use wire::Raw;

const API: &str = "https://api.deezer.com";
/// Shared by every request behind one call, not granted to each of them.
const BUDGET: Duration = Duration::from_secs(12);
/// Search tiles are a bonus: they must not hold back tracks already received.
const EXTRAS: Duration = Duration::from_secs(4);

const CHART: usize = 30;
const FOUND_TRACKS: usize = 50;
const FOUND_TILES: usize = 20;
const TOP: usize = 50;
const FULL: usize = 100;
const MAX_QUERY: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Empty or oversized search text, or a zero identifier.
    InvalidRequest,
    NotFound,
    /// The owner keeps this page closed; it is not retried any other way.
    Private,
    RateLimited,
    Timeout,
    TooLarge,
    Http(u16),
    Api(i64),
    Network(String),
    Malformed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest => f.write_str("Некорректный запрос к каталогу"),
            Self::NotFound => f.write_str("В каталоге Deezer ничего не найдено"),
            Self::Private => f.write_str("Эта страница закрыта владельцем"),
            Self::RateLimited => f.write_str("Слишком много запросов, повторите чуть позже"),
            Self::Timeout => f.write_str("Каталог Deezer не ответил вовремя"),
            Self::TooLarge => f.write_str("Ответ каталога слишком большой"),
            Self::Http(code) => write!(f, "Каталог Deezer вернул HTTP {code}"),
            Self::Api(code) => write!(f, "Каталог Deezer вернул ошибку {code}"),
            Self::Network(reason) => write!(f, "Нет связи с каталогом Deezer: {reason}"),
            Self::Malformed => f.write_str("Каталог Deezer вернул непонятный ответ"),
        }
    }
}

impl std::error::Error for Error {}

pub fn load(request: &Request) -> Result<Page, Error> {
    page(&Client::new(API, true, BUDGET), request)
}

/// Skip obsolete searches between the track request and each optional row.
/// A superseded response must not enter the caller's page cache.
pub fn load_current(request: &Request, current: impl Fn() -> bool) -> Option<Result<Page, Error>> {
    load_progressive(request, current, |_| {})
}

/// Search can show tracks as soon as the first response arrives. The caller
/// caches only the final page, once the optional sections have been fetched.
pub fn load_progressive(
    request: &Request,
    current: impl Fn() -> bool,
    on_tracks: impl FnOnce(&Page),
) -> Option<Result<Page, Error>> {
    if !current() {
        return None;
    }
    let result = match request {
        Request::Search(text) => search(&Client::new(API, true, BUDGET), text, &current, on_tracks),
        _ => load(request),
    };
    current().then_some(result)
}

pub fn track(id: u64) -> Result<Track, Error> {
    one_track(&Client::new(API, true, BUDGET), id)
}

fn one_track(api: &Client, id: u64) -> Result<Track, Error> {
    let raw = api.get(&["track", &known(id)?], &[])?;
    raw.track(&Raw::default()).ok_or(Error::NotFound)
}

fn page(api: &Client, request: &Request) -> Result<Page, Error> {
    match request {
        Request::Home => home(api),
        Request::Search(text) => search(api, text, || true, |_| {}),
        Request::Detail(Kind::Album, id) => album(api, &known(*id)?),
        Request::Detail(Kind::Artist, id) => artist(api, &known(*id)?),
        Request::Detail(Kind::Playlist, id) => playlist(api, &known(*id)?),
        Request::Profile(id) => profile(api, &known(*id)?),
    }
}

fn known(id: u64) -> Result<String, Error> {
    if id == 0 {
        return Err(Error::InvalidRequest);
    }
    Ok(id.to_string())
}

fn home(api: &Client) -> Result<Page, Error> {
    let raw = api.get(&["chart"], &[("limit", &CHART.to_string())])?;
    let page = Page {
        title: "Главная".into(),
        subtitle: "Популярное в Deezer".into(),
        tracks: wire::tracks(&raw.tracks, &Raw::default(), CHART),
        albums: wire::tiles(&raw.albums, Kind::Album, &raw, CHART),
        artists: wire::tiles(&raw.artists, Kind::Artist, &raw, CHART),
        playlists: wire::tiles(&raw.playlists, Kind::Playlist, &raw, CHART),
        ..Page::default()
    };
    // The chart is never empty, so an empty one is an unrecognised answer.
    if page.tracks.is_empty() {
        return Err(Error::Malformed);
    }
    Ok(page)
}

/// Tracks are required; the tile rows are left empty if they fail or are slow.
fn search(
    api: &Client,
    text: &str,
    current: impl Fn() -> bool,
    on_tracks: impl FnOnce(&Page),
) -> Result<Page, Error> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > MAX_QUERY {
        return Err(Error::InvalidRequest);
    }
    let raw = api.get(
        &["search"],
        &[("q", text), ("limit", &FOUND_TRACKS.to_string())],
    )?;
    let page = Page {
        title: wire::clean(text),
        subtitle: "Результаты поиска".into(),
        tracks: wire::tracks(&raw.data, &Raw::default(), FOUND_TRACKS),
        ..Default::default()
    };
    if !page.tracks.is_empty() && current() {
        on_tracks(&page);
    }
    let extras = api.capped(EXTRAS);
    let tiles = |path, kind| {
        if !current() {
            return Vec::new();
        }
        extras
            .get(
                &["search", path],
                &[("q", text), ("limit", &FOUND_TILES.to_string())],
            )
            .map(|raw| wire::tiles(&raw.data, kind, &Raw::default(), FOUND_TILES))
            .unwrap_or_default()
    };
    Ok(Page {
        albums: tiles("album", Kind::Album),
        artists: tiles("artist", Kind::Artist),
        playlists: tiles("playlist", Kind::Playlist),
        ..page
    })
}

fn album(api: &Client, id: &str) -> Result<Page, Error> {
    let raw = api.get(&["album", id], &[("limit", &FULL.to_string())])?;
    let mut page = raw.page(Kind::Album)?;
    page.tracks = wire::tracks(&raw.tracks, &raw, FULL);
    Ok(page)
}

fn playlist(api: &Client, id: &str) -> Result<Page, Error> {
    let raw = api.get(&["playlist", id], &[("limit", &FULL.to_string())])?;
    if raw.public == Some(false) {
        return Err(Error::Private);
    }
    let mut page = raw.page(Kind::Playlist)?;
    page.tracks = wire::tracks(&raw.tracks, &Raw::default(), FULL);
    Ok(page)
}

fn artist(api: &Client, id: &str) -> Result<Page, Error> {
    let raw = api.get(&["artist", id], &[])?;
    let mut page = raw.page(Kind::Artist)?;
    let top = api.get(&["artist", id, "top"], &[("limit", &TOP.to_string())])?;
    let albums = api.get(&["artist", id, "albums"], &[("limit", &FULL.to_string())])?;
    page.tracks = wire::tracks(&top.data, &Raw::default(), TOP);
    // Discography entries omit the artist, which is the page itself.
    page.albums = wire::tiles(&albums.data, Kind::Album, &raw, FULL);
    Ok(page)
}

/// Only what the owner left public. A closed section is an empty list; if both
/// are closed the caller learns that instead of seeing a blank profile.
fn profile(api: &Client, id: &str) -> Result<Page, Error> {
    let raw = api.get(&["user", id], &[])?;
    let mut page = raw.page(Kind::Playlist)?;
    page.subtitle = "Профиль Deezer".into();
    let section = |name| match api.get(&["user", id, name], &[("limit", &FULL.to_string())]) {
        Ok(raw) => Ok(Some(raw)),
        Err(Error::Private | Error::NotFound) => Ok(None),
        Err(error) => Err(error),
    };
    let (playlists, tracks) = (section("playlists")?, section("tracks")?);
    if playlists.is_none() && tracks.is_none() {
        return Err(Error::Private);
    }
    if let Some(list) = playlists {
        page.playlists = wire::tiles(&list.data, Kind::Playlist, &raw, FULL);
    }
    if let Some(list) = tracks {
        page.tracks = wire::tracks(&list.data, &Raw::default(), FULL);
    }
    Ok(page)
}
