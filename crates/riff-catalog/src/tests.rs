use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::Instant,
};

const ART: &str = "https://cdn-images.dzcdn.net/images/cover/ab";

fn art(size: u32) -> String {
    format!("{ART}/{size}x{size}-000000-80-0-0.jpg")
}

fn song(id: i64) -> Value {
    json!({
        "id": id, "title": format!("Song {id}"), "duration": 200, "explicit_lyrics": true,
        "preview": "https://cdnt-preview.dzcdn.net/secret.mp3",
        "artist": {"id": 7, "name": "Band"},
        "album": {"id": 9, "title": "Record", "cover_medium": art(250), "cover_big": art(500)},
    })
}

fn ok(body: Value) -> Vec<u8> {
    reply("200 OK", &body.to_string())
}

fn reply(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Answer exactly these requests in order and return their request lines.
fn serve(replies: Vec<Vec<u8>>, delay: Duration) -> (Client, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || {
        let answer = |reply: Vec<u8>| {
            // A client whose deadline expired can stop between requests.
            // Never wait indefinitely for that missing request in join().
            let started = Instant::now();
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            started.elapsed() < Duration::from_secs(5),
                            "missing request"
                        );
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(e) => panic!("catalogue fixture accept: {e}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut head = vec![];
            for line in BufReader::new(&stream).lines() {
                match line.unwrap() {
                    line if line.is_empty() => break,
                    line => head.push(line),
                }
            }
            thread::sleep(delay);
            let _ = (&stream).write_all(&reply);
            let all = head.join("\n").to_lowercase();
            assert!(!all.contains("cookie:") && !all.contains("authorization:"));
            head.swap_remove(0)
        };
        replies.into_iter().map(answer).collect()
    });
    let client = Client::new(&base, false, Duration::from_secs(5));
    (client, server)
}

fn run(request: Request, replies: Vec<Vec<u8>>) -> (Result<Page, Error>, Vec<String>) {
    let (client, server) = serve(replies, Duration::ZERO);
    let page = page(&client, &request);
    (page, server.join().unwrap())
}

#[test]
fn home_maps_every_row_and_drops_media() {
    let (page, seen) = run(
        Request::Home,
        vec![ok(json!({
            "tracks": {"data": [song(1)]},
            "albums": {"data": [{"id": 2, "title": "LP", "cover_medium": art(250), "artist": {"id": 7, "name": "Band"}}]},
            "artists": {"data": [{"id": 7, "name": "Band", "picture_medium": art(250)}]},
            "playlists": {"data": [{"id": 4, "title": "Mix", "user": {"id": 5, "name": "Editor"}}]},
            "podcasts": {"data": [{"id": 6}]},
        }))],
    );
    let page = page.unwrap();
    assert_eq!(seen, ["GET /chart?limit=30 HTTP/1.1"]);
    assert_eq!(
        page.tracks,
        [Track {
            id: 1,
            title: "Song 1".into(),
            artist: "Band".into(),
            artist_id: 7,
            album: "Record".into(),
            album_id: 9,
            duration: 200,
            cover: art(250),
            explicit: true,
            readable: true,
            local: None,
        }]
    );
    let tile = |t: &riff_protocol::catalog::Tile| (t.kind, t.id, t.subtitle.clone());
    assert_eq!(tile(&page.albums[0]), (Kind::Album, 2, "Band".into()));
    assert_eq!(
        tile(&page.artists[0]),
        (Kind::Artist, 7, "Исполнитель".into())
    );
    assert_eq!(
        tile(&page.playlists[0]),
        (Kind::Playlist, 4, "Editor".into())
    );
    assert!(!serde_json::to_string(&page).unwrap().contains("preview"));
}

#[test]
fn superseded_search_stops_before_requesting_optional_rows() {
    let (api, requests) = serve(vec![ok(json!({"data": [song(1)]}))], Duration::ZERO);
    let partial = search(&api, "one", || false, |_| panic!("obsolete results")).unwrap();
    assert_eq!(partial.tracks.len(), 1);
    assert_eq!(requests.join().unwrap().len(), 1);
    assert!(load_current(&Request::Search("old".into()), || false).is_none());
}

#[test]
fn tracks_arrive_before_the_optional_requests_can_block() {
    let (api, requests) = serve(vec![ok(json!({"data": [song(2)]}))], Duration::ZERO);
    let current = std::cell::Cell::new(true);
    let page = search(
        &api,
        "two",
        || current.get(),
        |first| {
            assert_eq!(first.title, "two");
            assert_eq!(first.tracks[0].id, 2);
            assert!(first.albums.is_empty());
            current.set(false); // The user goes straight to the first song.
        },
    )
    .unwrap();
    assert!(!current.get());
    assert_eq!(page.tracks.len(), 1);
    assert_eq!(requests.join().unwrap().len(), 1);
}

#[test]
fn search_encodes_text_and_survives_missing_tiles() {
    let (page, seen) = run(
        Request::Search("  a&limit=1#/ я ".into()),
        vec![
            ok(json!({"data": [song(1)], "next": "http://127.0.0.1:1/evil"})),
            reply("500 Oops", ""),
            ok(json!({"data": [{"id": 7, "name": "Band"}]})),
            ok(json!({"error": {"code": 4}})),
        ],
    );
    let page = page.unwrap();
    assert_eq!(page.title, "a&limit=1#/ я");
    assert_eq!(
        (page.tracks.len(), page.albums.len(), page.artists.len()),
        (1, 0, 1)
    );
    let query = "q=a%26limit%3D1%23%2F+%D1%8F";
    assert_eq!(
        seen,
        [
            format!("GET /search?{query}&limit=50 HTTP/1.1"),
            format!("GET /search/album?{query}&limit=20 HTTP/1.1"),
            format!("GET /search/artist?{query}&limit=20 HTTP/1.1"),
            format!("GET /search/playlist?{query}&limit=20 HTTP/1.1"),
        ]
    );
}

#[test]
fn album_tracks_inherit_its_details() {
    let (page, seen) = run(
        Request::Detail(Kind::Album, 9),
        vec![ok(json!({
            "id": 9, "title": "Record", "cover_medium": art(250), "cover_big": art(500),
            "artist": {"id": 7, "name": "Band"},
            "tracks": {"data": [{"id": 1, "title": "One", "duration": 3, "readable": false}]},
        }))],
    );
    let page = page.unwrap();
    assert_eq!(seen, ["GET /album/9?limit=100 HTTP/1.1"]);
    assert_eq!(
        (&*page.title, &*page.subtitle, page.cover),
        ("Record", "Band", art(500))
    );
    let track = &page.tracks[0];
    assert_eq!((track.album_id, track.artist_id), (9, 7));
    assert_eq!((&track.cover, track.readable), (&art(250), false));
}

#[test]
fn artist_has_top_tracks_and_albums() {
    let (page, seen) = run(
        Request::Detail(Kind::Artist, 7),
        vec![
            ok(json!({"id": 7, "name": "Band", "picture_big": art(500)})),
            ok(json!({"data": [song(1), song(2)]})),
            ok(json!({"data": [{"id": 9, "title": "Record"}]})),
        ],
    );
    let page = page.unwrap();
    assert_eq!((page.tracks.len(), page.cover), (2, art(500)));
    assert_eq!(page.albums[0].subtitle, "Band");
    assert_eq!(seen[1], "GET /artist/7/top?limit=50 HTTP/1.1");
    assert_eq!(seen[2], "GET /artist/7/albums?limit=100 HTTP/1.1");
}

#[test]
fn playlists_are_bounded_and_respect_privacy() {
    let list = |public: bool| {
        let songs: Vec<_> = (1..=400).map(song).collect();
        ok(
            json!({"id": 4, "title": "Mix", "public": public, "creator": {"id": 5, "name": "Me"}, "tracks": {"data": songs}}),
        )
    };
    let request = || Request::Detail(Kind::Playlist, 4);
    let page = run(request(), vec![list(true)]).0.unwrap();
    assert_eq!((page.tracks.len(), &*page.subtitle), (100, "Me"));
    assert_eq!(run(request(), vec![list(false)]).0, Err(Error::Private));
}

#[test]
fn profile_shows_only_open_sections() {
    let user = || ok(json!({"id": 5, "name": "Me"}));
    let closed = || ok(json!({"error": {"type": "OAuthException", "code": 200}}));
    let lists = ok(json!({"data": [
        {"id": 1, "title": "Open", "public": true},
        {"id": 2, "title": "Closed", "public": false},
    ]}));
    let (page, seen) = run(Request::Profile(5), vec![user(), lists, closed()]);
    let page = page.unwrap();
    assert_eq!((page.playlists.len(), page.tracks.len()), (1, 0));
    assert_eq!(page.playlists[0].subtitle, "Me");
    assert_eq!(seen[1], "GET /user/5/playlists?limit=100 HTTP/1.1");
    assert_eq!(seen[2], "GET /user/5/tracks?limit=100 HTTP/1.1");

    let all_closed = vec![user(), closed(), closed()];
    assert_eq!(run(Request::Profile(5), all_closed).0, Err(Error::Private));
    // A broken connection must not look like an empty profile.
    let broken = vec![user(), reply("502 Bad", "")];
    assert_eq!(run(Request::Profile(5), broken).0, Err(Error::Http(502)));
}

#[test]
fn single_track() {
    let (client, server) = serve(vec![ok(song(3))], Duration::ZERO);
    assert_eq!(one_track(&client, 3).unwrap().title, "Song 3");
    assert_eq!(server.join().unwrap(), ["GET /track/3 HTTP/1.1"]);
}

#[test]
fn odd_values_are_skipped_or_cleaned() {
    let raw = Raw::parse(
        json!({"data": [
            song(-5), null, "x", {"id": 1}, {"id": 2, "title": "\n"},
            {"id": 3, "title": "a\u{202e}\n", "duration": null, "artist": null,
             "album": {"id": 9, "title": "я".repeat(900), "cover_medium": "https://evil.example/images/a.jpg",
                       "cover_big": format!("{}//250x250.jpg", ART.trim_end_matches("/ab"))}},
        ]})
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let tracks = wire::tracks(&raw.data, &Raw::default(), 10);
    assert_eq!(tracks.len(), 1);
    assert_eq!((tracks[0].id, &*tracks[0].title), (3, "a"));
    assert_eq!(tracks[0].album.chars().count(), 240);
    assert_eq!(tracks[0].cover, "");
}

#[test]
fn invalid_input_never_reaches_the_network() {
    let client = Client::new("http://127.0.0.1:9", false, BUDGET);
    for request in [
        Request::Search(" \n".into()),
        Request::Search("я".repeat(MAX_QUERY + 1)),
        Request::Detail(Kind::Album, 0),
        Request::Profile(0),
    ] {
        assert_eq!(page(&client, &request), Err(Error::InvalidRequest));
    }
    assert_eq!(one_track(&client, 0), Err(Error::InvalidRequest));
}

#[test]
fn failures_are_distinguished() {
    let code = |code: i64| ok(json!({"error": {"code": code}}));
    let redirect =
        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n";
    let huge = " ".repeat(http::MAX_BODY as usize + 1);
    for (reply, expected) in [
        (code(800), Error::NotFound),
        (code(4), Error::RateLimited),
        (code(200), Error::Private),
        (code(700), Error::Api(700)),
        (redirect.to_vec(), Error::Http(302)),
        (reply("404 Not Found", ""), Error::NotFound),
        (reply("429 Slow", ""), Error::RateLimited),
        (reply("200 OK", "<html>"), Error::Malformed),
        (reply("200 OK", "{}"), Error::Malformed),
        (reply("200 OK", &huge), Error::TooLarge),
    ] {
        assert_eq!(run(Request::Home, vec![reply]).0, Err(expected));
    }
}

#[test]
fn https_only_in_production() {
    let client = Client::new("http://127.0.0.1:9", true, BUDGET);
    assert!(matches!(
        page(&client, &Request::Home),
        Err(Error::Network(_))
    ));
}

#[test]
fn one_deadline_covers_all_requests() {
    let replies = vec![ok(json!({"id": 7, "name": "Band"})); 2];
    let (client, server) = serve(replies, Duration::from_millis(400));
    let client = client.capped(Duration::from_millis(650));
    assert_eq!(
        page(&client, &Request::Detail(Kind::Artist, 7)),
        Err(Error::Timeout)
    );
    // Both requests must start, but only one 400 ms reply fits in 650 ms.
    // A fresh budget per request would reach the third endpoint instead.
    let seen = server.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].starts_with("GET /artist/7/top?"));
}

fn dj(replies: Vec<Vec<u8>>) -> (DjCatalog, JoinHandle<Vec<String>>) {
    let (client, server) = serve(replies, Duration::ZERO);
    (DjCatalog::with(client), server)
}

fn found(tracks: &[Track]) -> Vec<u64> {
    tracks.iter().map(|track| track.id).collect()
}

#[test]
fn tempo_is_optional_and_plausible() {
    for (bpm, expected) in [
        (json!(128.5), Some(128.5)),
        (json!(55), Some(55.0)),
        (json!(210), Some(210.0)),
        (json!(0), None),
        (json!(54.9), None),
        (json!(210.1), None),
        (json!(-120), None),
        (json!(1e300), None),
        (json!(null), None),
        (json!("120"), None),
        (json!({"value": 120}), None),
    ] {
        let body = json!({"id": 3, "bpm": bpm, "gain": "loud"});
        let (dj, server) = dj(vec![ok(body)]);
        assert_eq!(dj.tempo(3), Ok(expected), "{bpm}");
        assert_eq!(server.join().unwrap(), ["GET /track/3 HTTP/1.1"]);
    }
    let (dj, server) = dj(vec![ok(song(3)), ok(json!({"id": 4, "bpm": 120}))]);
    assert_eq!(dj.tempo(3), Ok(None));
    assert_eq!(dj.tempo(3), Err(Error::Malformed));
    assert_eq!(dj.tempo(0), Err(Error::InvalidRequest));
    server.join().unwrap();
}

#[test]
fn odd_tempo_does_not_lose_the_track() {
    let mut odd = song(1);
    odd["bpm"] = json!("fast");
    let body = json!({"data": [odd]}).to_string();
    let raw = Raw::parse(body.as_bytes()).unwrap();
    assert_eq!(wire::tracks(&raw.data, &Raw::default(), 10).len(), 1);
}

#[test]
fn discovery_uses_two_related_artists_and_filters_tracks() {
    let (mut closed, mut nameless) = (song(3), song(4));
    closed["readable"] = json!(false);
    nameless["artist"] = json!({"id": 0, "name": "?"});
    let related = [7, 0, 8, 8, 9, 10].map(|id| json!({"id": id}));
    let more = [2, 5, 6, 11, 12, 13].map(song);
    let (dj, server) = dj(vec![
        ok(json!({"data": related})),
        ok(json!({"data": [song(1), song(2), closed, nameless, song(-5)]})),
        ok(json!({"data": more})),
    ]);
    let tracks = dj.discover(7, &[1], || true);
    assert_eq!(found(&tracks), [2, 5, 6, 11, 12]);
    assert_eq!(
        server.join().unwrap(),
        [
            "GET /artist/7/related?limit=5 HTTP/1.1",
            "GET /artist/8/top?limit=5 HTTP/1.1",
            "GET /artist/9/top?limit=5 HTTP/1.1",
        ]
    );
}

#[test]
fn discovery_falls_back_to_the_seed_artist() {
    let (dj, server) = dj(vec![
        ok(json!({"data": []})),
        ok(json!({"data": [song(1)]})),
    ]);
    assert_eq!(found(&dj.discover(7, &[], || true)), [1]);
    let seen = server.join().unwrap();
    assert_eq!(seen[1], "GET /artist/7/top?limit=5 HTTP/1.1");
}

#[test]
fn discovery_stops_on_failure() {
    let related = || ok(json!({"data": [{"id": 8}, {"id": 9}]}));
    let limited = || ok(json!({"error": {"code": 4}}));
    let top = ok(json!({"data": [song(1)]}));
    for (replies, expected) in [
        (vec![limited()], vec![]),
        (vec![related(), limited()], vec![]),
        (vec![related(), top, limited()], vec![1]),
    ] {
        let count = replies.len();
        let (dj, server) = dj(replies);
        assert_eq!(found(&dj.discover(7, &[], || true)), expected);
        assert_eq!(server.join().unwrap().len(), count);
    }
    let offline = DjCatalog::with(Client::new("http://127.0.0.1:9", false, BUDGET));
    assert!(offline.discover(7, &[], || true).is_empty());
    assert!(offline.discover(0, &[], || true).is_empty());
}

#[test]
fn superseded_discovery_stops_between_requests() {
    for requests in 0..=3 {
        let mut replies = vec![
            ok(json!({"data": [{"id": 8}, {"id": 9}]})),
            ok(json!({"data": [song(1)]})),
            ok(json!({"data": [song(2)]})),
        ];
        replies.truncate(requests);
        let (dj, server) = dj(replies);
        let checks = std::cell::Cell::new(0);
        let current = || checks.replace(checks.get() + 1) < requests;
        assert!(dj.discover(7, &[], current).is_empty());
        assert_eq!(server.join().unwrap().len(), requests);
    }
}

#[test]
fn dj_calls_share_one_deadline() {
    let (client, server) = serve(vec![ok(song(3)); 2], Duration::from_millis(400));
    let dj = DjCatalog::with(client.capped(Duration::from_millis(650)));
    assert_eq!(dj.tempo(3), Ok(None));
    assert_eq!(dj.tempo(3), Err(Error::Timeout));
    server.join().unwrap();
}
