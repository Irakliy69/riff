//! The API's JSON, reduced to the fields we use. Every value is untrusted.
use crate::Error;
use riff_protocol::{
    catalog::{Kind, Page, Tile, Track},
    is_cover_url,
};
use serde::{Deserialize, de::IgnoredAny};

const MAX_TEXT: usize = 240;

/// Tracks, albums, artists, playlists, users and the lists that hold them share
/// field names, so one shape covers every endpoint. `preview`, `link`, `next`
/// and the rest are deliberately absent.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Raw {
    pub id: u64,
    title: Option<String>,
    name: Option<String>,
    duration: Option<u32>,
    #[serde(deserialize_with = "number")]
    pub bpm: Option<f32>,
    readable: Option<bool>,
    explicit_lyrics: Option<bool>,
    pub public: Option<bool>,
    cover_medium: Option<String>,
    cover_big: Option<String>,
    picture_medium: Option<String>,
    picture_big: Option<String>,
    artist: Option<Box<Raw>>,
    album: Option<Box<Raw>>,
    creator: Option<Box<Raw>>,
    user: Option<Box<Raw>>,
    pub data: Vec<Entry>,
    #[serde(deserialize_with = "nested")]
    pub tracks: Vec<Entry>,
    #[serde(deserialize_with = "nested")]
    pub albums: Vec<Entry>,
    #[serde(deserialize_with = "nested")]
    pub artists: Vec<Entry>,
    #[serde(deserialize_with = "nested")]
    pub playlists: Vec<Entry>,
    error: Option<Failure>,
}

/// One odd entry (such as a personal upload with a negative id) is skipped
/// without losing the list around it.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum Entry {
    Known(Box<Raw>),
    Unknown(IgnoredAny),
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Failure {
    code: i64,
}

fn nested<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<Entry>, D::Error> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct List {
        data: Vec<Entry>,
    }
    Ok(Option::<List>::deserialize(input)?.unwrap_or_default().data)
}

/// An optional extra: anything but a number is ignored, so it cannot invalidate
/// the entry around it.
fn number<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<f32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Number(f32),
        Other(IgnoredAny),
    }
    Ok(match Value::deserialize(input)? {
        Value::Number(value) => Some(value),
        Value::Other(_) => None,
    })
}

/// Drop control and bidirectional override characters and bound the length.
pub(crate) fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(MAX_TEXT)
        .collect::<String>()
        .trim()
        .to_string()
}

impl Raw {
    /// Deezer reports most failures as HTTP 200 with an `error` object.
    pub fn parse(body: &[u8]) -> Result<Self, Error> {
        let raw: Self = serde_json::from_slice(body).map_err(|_| Error::Malformed)?;
        match raw.error.as_ref().map(|e| e.code) {
            None => Ok(raw),
            Some(4) => Err(Error::RateLimited),
            Some(200 | 300) => Err(Error::Private),
            Some(800) => Err(Error::NotFound),
            Some(code) => Err(Error::Api(code)),
        }
    }

    fn label(&self) -> String {
        clean(
            self.title
                .as_deref()
                .or(self.name.as_deref())
                .unwrap_or_default(),
        )
    }

    fn art(&self, large: bool) -> String {
        let medium = [&self.cover_medium, &self.picture_medium];
        let big = [&self.cover_big, &self.picture_big];
        let order = if large { [big, medium] } else { [medium, big] };
        order
            .into_iter()
            .flatten()
            .flatten()
            // An empty hash ("/cover//250x250") is Deezer's blank placeholder.
            .find(|url| is_cover_url(url) && !url["https://".len()..].contains("//"))
            .cloned()
            .unwrap_or_default()
    }

    /// `album` stands in for the album when the track is listed inside it.
    pub fn track(&self, album: &Raw) -> Option<Track> {
        let title = self.label();
        if self.id == 0 || title.is_empty() {
            return None;
        }
        let artist = self.artist.as_deref().or(album.artist.as_deref());
        let own = self.album.as_deref().unwrap_or(album);
        let cover = own.art(false);
        Some(Track {
            id: self.id,
            title,
            artist: artist.map(Raw::label).unwrap_or_default(),
            artist_id: artist.map_or(0, |a| a.id),
            album: own.label(),
            album_id: own.id,
            duration: self.duration.unwrap_or(0),
            cover: if cover.is_empty() {
                album.art(false)
            } else {
                cover
            },
            explicit: self.explicit_lyrics.unwrap_or(false),
            // Charts omit the flag; only an explicit "false" means unavailable.
            readable: self.readable.unwrap_or(true),
            local: None,
        })
    }

    fn subtitle(&self, kind: Kind) -> Option<String> {
        match kind {
            Kind::Artist => return Some("Исполнитель".into()),
            Kind::Album => self.artist.as_deref(),
            Kind::Playlist => self.creator.as_deref().or(self.user.as_deref()),
        }
        .map(Raw::label)
    }

    pub fn page(&self, kind: Kind) -> Result<Page, Error> {
        let title = self.label();
        if self.id == 0 || title.is_empty() {
            return Err(Error::Malformed);
        }
        Ok(Page {
            title,
            subtitle: self.subtitle(kind).unwrap_or_default(),
            cover: self.art(true),
            ..Page::default()
        })
    }
}

fn entries(list: &[Entry]) -> impl Iterator<Item = &Raw> {
    list.iter().filter_map(|entry| match entry {
        Entry::Known(raw) => Some(&**raw),
        Entry::Unknown(_) => None,
    })
}

pub(crate) fn ids(list: &[Entry]) -> impl Iterator<Item = u64> {
    entries(list).map(|raw| raw.id).filter(|id| *id != 0)
}

pub(crate) fn tracks(list: &[Entry], album: &Raw, limit: usize) -> Vec<Track> {
    entries(list)
        .filter_map(|raw| raw.track(album))
        .take(limit)
        .collect()
}

/// `owner` names the tiles that do not carry their own artist or creator.
pub(crate) fn tiles(list: &[Entry], kind: Kind, owner: &Raw, limit: usize) -> Vec<Tile> {
    entries(list)
        .filter(|raw| raw.id != 0 && raw.public != Some(false))
        .map(|raw| Tile {
            kind,
            id: raw.id,
            title: raw.label(),
            subtitle: raw.subtitle(kind).unwrap_or_else(|| owner.label()),
            cover: raw.art(false),
        })
        .filter(|tile| !tile.title.is_empty())
        .take(limit)
        .collect()
}
