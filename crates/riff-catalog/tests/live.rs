//! Reads real public charts and search. Run with
//! `cargo test -p riff-catalog -- --ignored --nocapture`.
use riff_catalog::{DjCatalog, Error, load, track};
use riff_protocol::{
    catalog::{Kind, Page, Request},
    is_cover_url,
};
use std::time::Instant;

fn fetch(request: Request) -> Page {
    let start = Instant::now();
    let page = load(&request).unwrap();
    println!(
        "{request:?}: {} tracks, {} albums, {} artists, {} playlists in {:?}",
        page.tracks.len(),
        page.albums.len(),
        page.artists.len(),
        page.playlists.len(),
        start.elapsed()
    );
    for track in &page.tracks {
        assert!(track.id > 0 && track.duration > 0 && !track.title.is_empty());
        assert!(track.artist_id > 0 && track.album_id > 0 && !track.artist.is_empty());
        assert!(track.cover.is_empty() || is_cover_url(&track.cover));
    }
    page
}

#[test]
#[ignore = "needs the public metadata API"]
fn public_dj_metadata() {
    let catalogue = DjCatalog::new();
    let seed = 3135556;
    let bpm = catalogue.tempo(seed).unwrap();
    assert!(bpm.is_none_or(|value| (55.0..=210.0).contains(&value)));
    let options = catalogue.discover(27, &[seed], || true);
    assert!(!options.is_empty() && options.len() <= 10);
    assert!(
        options
            .iter()
            .all(|song| song.id != seed && song.id > 0 && song.readable && song.local.is_none())
    );
    assert_eq!(
        options
            .iter()
            .map(|song| song.id)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        options.len()
    );
    println!(
        "DJ metadata: {} candidates, tempo for seed {bpm:?}",
        options.len()
    );
}

#[test]
#[ignore = "needs the network"]
fn public_catalogue() {
    let home = fetch(Request::Home);
    assert!(home.tracks.len() >= 20);
    assert!(!home.albums.is_empty() && !home.artists.is_empty() && !home.playlists.is_empty());

    let found = fetch(Request::Search("focus".into()));
    assert!(found.tracks.len() >= 20);
    assert!(!found.albums.is_empty() && !found.artists.is_empty() && !found.playlists.is_empty());

    for tile in [&home.albums[0], &home.artists[0], &home.playlists[0]] {
        let page = fetch(Request::Detail(tile.kind, tile.id));
        assert_eq!(page.title, tile.title);
        assert!(!page.tracks.is_empty() && is_cover_url(&page.cover));
        assert_eq!(tile.kind == Kind::Artist, !page.albums.is_empty());
    }

    let first = &home.tracks[0];
    assert_eq!(track(first.id).unwrap().title, first.title);
    assert_eq!(track(1), Err(Error::NotFound));
}
