//! Public catalogue metadata only. Never include a media URL or session token.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Track {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub artist_id: u64,
    pub album: String,
    pub album_id: u64,
    pub duration: u32, // seconds
    pub cover: String,
    pub explicit: bool,
    pub readable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<PathBuf>,
}

impl Track {
    pub fn playable(&self) -> bool {
        self.local.is_some() || (self.id > 0 && self.readable)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Album,
    Playlist,
    Artist,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tile {
    pub kind: Kind,
    pub id: u64,
    pub title: String,
    pub subtitle: String,
    pub cover: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub title: String,
    pub subtitle: String,
    pub cover: String,
    pub tracks: Vec<Track>,
    pub albums: Vec<Tile>,
    pub artists: Vec<Tile>,
    pub playlists: Vec<Tile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Request {
    Home,
    Search(String),
    Detail(Kind, u64),
    Profile(u64),
}
