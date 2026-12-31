//! Native collection, navigation and queue. Nothing in this module can see the
//! webview profile. A song is either a selected local file or a Deezer ID.
use crate::{
    ReleaseCard, Sender, Song, Studio,
    catalog::{Catalog, ResultEvent, Slot},
    settings::atomic_write,
};
use anyhow::Result;
use riff_library::{Library, Repeat};
use riff_protocol::catalog::{Kind, Page, Request, Tile, Track};
use serde::{Deserialize, Serialize};
use slint::{Color, Image, Model, ModelRc, SharedString, VecModel};
use std::collections::{VecDeque, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::PathBuf;
use std::rc::Rc;

const ROWS: usize = 20;
const CARDS: usize = 8;
const HISTORY: usize = 18;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Route {
    Online(Request),
    Favorites,
    Recent,
    Queue,
    Files,
    Playlist(usize),
}

impl Route {
    fn index(&self) -> i32 {
        match self {
            Self::Online(Request::Home) => 0,
            Self::Online(Request::Search(_)) => 1,
            Self::Favorites => 2,
            Self::Recent => 3,
            Self::Queue => 4,
            Self::Playlist(_) => 5,
            Self::Files => 6,
            Self::Online(Request::Detail(..)) => 7,
            Self::Online(Request::Profile(_)) => 8,
        }
    }
}

// History holds offsets, never artwork or duplicate copies of a catalogue page.
// Apply them only after the matching response has populated the view.
#[derive(Clone, Debug)]
struct Visit {
    route: Route,
    offset: usize,
    shelf: usize,
    feature: usize,
    kind: Kind,
    scroll: f32,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Collection {
    library: Library,
    files: Vec<Track>,
}

impl Collection {
    fn path() -> Option<PathBuf> {
        Some(dirs::data_local_dir()?.join("riff/music.json"))
    }
    fn read() -> Result<Self> {
        let Some(path) = Self::path().filter(|p| p.exists()) else {
            return Ok(Self::default());
        };
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(20 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= 20 * 1024 * 1024, "oversized music library");
        let mut data: Self = serde_json::from_slice(&bytes)?;
        data.library.normalize();
        data.files.retain(|t| {
            t.local.as_deref().is_some_and(|p| {
                p.is_absolute()
                    && p.extension()
                        .is_some_and(|s| s.eq_ignore_ascii_case("flac"))
            })
        });
        data.files.truncate(500);
        Ok(data)
    }

    fn save(&self) -> Result<()> {
        let Some(path) = Self::path() else {
            anyhow::bail!("missing music directory")
        };
        std::fs::create_dir_all(path.parent().unwrap())?;
        let bytes = serde_json::to_vec(self)?;
        anyhow::ensure!(bytes.len() <= 20 * 1024 * 1024, "oversized music library");
        atomic_write(&path, &bytes)
    }
}

pub enum Input {
    Item(String, i32),
    Query(String),
    NewList(String, i32),
    Imported(Vec<Track>),
}

pub enum Effect {
    None,
    Play(Track),
    Notice(&'static str),
    Login,
    Pick,
}

pub struct Music {
    view: Studio,
    catalog: Catalog,
    store: Collection,
    dirty: bool,
    can_write: bool,
    route: Route,
    back: VecDeque<Visit>,
    forward: Vec<Visit>,
    restore: Option<Visit>,
    revision: u64,
    page: Page,
    rows: Rc<VecModel<Song>>,
    cards: Rc<VecModel<ReleaseCard>>,
    offset: usize,
    shelf: usize,
    feature: usize,
    kind: Kind,
    failed: bool,
    pub profile: Option<u64>,
    pub playing: Option<Track>,
}

fn key(track: &Track) -> String {
    if let Some(path) = &track.local {
        let mut h = DefaultHasher::new();
        path.hash(&mut h);
        format!("file-{:x}", h.finish())
    } else {
        format!("deezer-{}", track.id)
    }
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    Rc::new(VecModel::from(items)).into()
}

impl Music {
    pub fn new(view: Studio, tx: &Sender) -> Result<Self> {
        let catalog = Catalog::new(tx)?;
        let saved = Collection::read();
        let can_write = saved.is_ok();
        let store = saved.unwrap_or_default();
        let rows = Rc::new(VecModel::default());
        let cards = Rc::new(VecModel::default());
        view.set_rows(rows.clone().into());
        view.set_cards(cards.clone().into());
        view.set_account("Войти".into());
        view.set_can_scan(true);
        view.set_volume(1.0);
        let music = Self {
            view,
            catalog,
            store,
            dirty: false,
            can_write,
            route: Route::Online(Request::Home),
            back: VecDeque::new(),
            forward: Vec::new(),
            restore: None,
            revision: 0,
            page: Page::default(),
            rows,
            cards,
            offset: 0,
            shelf: 0,
            feature: 0,
            kind: Kind::Album,
            failed: false,
            profile: None,
            playing: None,
        };
        music.lists();
        music.refresh_queue();
        Ok(music)
    }

    pub fn opened(&self) -> bool {
        self.revision > 0
    }
    pub fn start(&mut self, files: bool) {
        if files {
            self.route = Route::Files;
        }
        self.load();
        if !self.can_write {
            self.view.set_status(
                "Не удалось прочитать медиатеку. Сохранение отключено, чтобы не потерять данные."
                    .into(),
            );
        }
    }

    pub fn flush(&mut self) -> bool {
        if !self.dirty || !self.can_write {
            return true;
        }
        if self.store.save().is_err() {
            return false;
        }
        self.dirty = false;
        true
    }

    fn lists(&self) {
        self.view.set_lists(model(
            self.store
                .library
                .playlists
                .iter()
                .map(|p| p.name.as_str().into())
                .collect::<Vec<SharedString>>(),
        ));
    }

    pub fn action(&mut self, name: &str) -> Effect {
        match name {
            "home" => self.go(Route::Online(Request::Home)),
            "favorites" => self.go(Route::Favorites),
            "history" => self.go(Route::Recent),
            "queue" => self.go(Route::Queue),
            "files" => self.go(Route::Files),
            "profile-lists" => {
                let Some(id) = self.profile else {
                    return Effect::Login;
                };
                self.go(Route::Online(Request::Profile(id)));
            }
            "pick-files" => return Effect::Pick,
            "empty" if self.failed => self.load(),
            "empty" if self.route == Route::Files => return Effect::Pick,
            "empty" => self.go(Route::Online(Request::Home)),
            "back-page" => {
                if let Some(visit) = self.back.pop_back() {
                    self.forward.push(self.visit());
                    self.restore(visit);
                }
            }
            "forward-page" => {
                if let Some(visit) = self.forward.pop() {
                    self.back.push_back(self.visit());
                    self.restore(visit);
                }
            }
            "hero" => return self.select(self.feature),
            "hero-like" => return self.like_row(self.feature),
            "hero-back" | "hero-forward" if !self.page.tracks.is_empty() => {
                let len = self.page.tracks.len().min(12);
                self.feature = (self.feature + if name == "hero-back" { len - 1 } else { 1 }) % len;
                self.render_feature();
            }
            "delete" => match self.route {
                Route::Playlist(i) => {
                    self.store.library.delete_playlist(i);
                    self.dirty = true;
                    self.lists();
                    self.back.retain(|v| !matches!(v.route, Route::Playlist(_)));
                    self.forward.clear();
                    self.route = Route::Online(Request::Home);
                    self.load();
                }
                Route::Queue => {
                    self.store.library.queue.clear();
                    self.dirty = true;
                    self.refresh_queue();
                    self.load();
                }
                _ => {}
            },
            "repeat" => {
                self.store.library.queue.cycle_repeat();
                self.dirty = true;
                self.refresh_queue();
            }
            "shuffle" => {
                let q = &mut self.store.library.queue;
                q.set_shuffle(!q.shuffle);
                self.dirty = true;
                self.refresh_queue();
            }
            "like" => {
                let Some(track) = self.playing.clone() else {
                    return Effect::None;
                };
                return self.like(&track);
            }
            _ => {}
        }
        Effect::None
    }

    fn go(&mut self, route: Route) {
        if self.route != route {
            // Typed refinements are one search in the Back stack.
            if !matches!(
                (&self.route, &route),
                (
                    Route::Online(Request::Search(_)),
                    Route::Online(Request::Search(_))
                )
            ) {
                if self.back.len() >= HISTORY {
                    self.back.pop_front();
                }
                self.back.push_back(self.visit());
            }
            self.route = route;
            self.forward.clear();
        }
        self.load();
    }

    fn visit(&self) -> Visit {
        self.restore.clone().unwrap_or_else(|| Visit {
            route: self.route.clone(),
            offset: self.offset,
            shelf: self.shelf,
            feature: self.feature,
            kind: self.kind,
            scroll: self.view.get_scroll_value(),
        })
    }

    fn restore(&mut self, visit: Visit) {
        self.route = visit.route.clone();
        self.load_page(Some(visit));
    }

    fn refresh(&mut self) {
        self.restore(self.visit());
    }

    fn load(&mut self) {
        self.load_page(None);
    }

    fn load_page(&mut self, restore: Option<Visit>) {
        self.restore = restore;
        self.view.invoke_dismiss();
        self.view.invoke_scroll_top();
        self.revision = self.revision.wrapping_add(1);
        self.catalog.reset(self.revision);
        self.feature = 0;
        self.shelf = 0;
        self.offset = 0;
        self.failed = false;
        self.view.set_can_back(!self.back.is_empty());
        self.view.set_can_forward(!self.forward.is_empty());
        self.view.set_nav(self.route.index());
        self.view.set_active_list(-1);
        if let Route::Online(Request::Search(ref q)) = self.route {
            if self.view.get_query().trim() != q {
                self.view.set_query(q.as_str().into());
            }
        } else {
            self.view.set_query("".into());
        }
        self.view.set_empty_action("К музыке".into());
        self.view.set_has_feature(false);
        self.view.set_section("".into());
        self.view.set_total_rows(0);
        self.view.set_heading("".into());
        self.view.set_subtitle("".into());
        self.view.set_busy(false);
        self.rows.set_vec(Vec::new());
        self.cards.set_vec(Vec::new());
        self.page = Page::default();
        let lib = &self.store.library;
        let (title, empty, tracks) = match &self.route {
            Route::Online(query) => {
                self.view.set_busy(true);
                self.catalog.load(self.revision, query.clone());
                return;
            }
            Route::Favorites => (
                "Любимые треки",
                "Нажмите на сердце рядом с треком, чтобы добавить его сюда.",
                &lib.favorites,
            ),
            Route::Recent => (
                "История",
                "Здесь появятся треки, которые вы слушали в Riff.",
                &lib.history,
            ),
            Route::Queue => (
                "Очередь",
                "Начните слушать музыку или добавьте треки в очередь.",
                &lib.queue.tracks,
            ),
            Route::Files => {
                self.view.set_empty_action("Выбрать файлы".into());
                (
                    "Мои FLAC",
                    "Выберите FLAC-файлы с компьютера. Riff воспроизводит их без входа в Deezer.",
                    &self.store.files,
                )
            }
            Route::Playlist(i) => {
                let Some(pl) = lib.playlists.get(*i) else {
                    self.go(Route::Online(Request::Home));
                    return;
                };
                self.view.set_active_list(*i as i32);
                (
                    pl.name.as_str(),
                    "Откройте меню трека и выберите «Добавить в плейлист».",
                    &pl.tracks,
                )
            }
        };
        self.view.set_empty_text(empty.into());
        self.page.title = title.to_string();
        self.page.tracks = tracks.clone();
        self.page.subtitle = format!("Треков в Riff — {}", tracks.len());
        self.render();
    }

    pub fn loaded(&mut self, result: ResultEvent) {
        match result {
            ResultEvent::Page(revision, result) if self.revision == revision => {
                self.view.set_busy(false);
                match *result {
                    Ok(page) => {
                        self.kind = if !page.albums.is_empty() {
                            Kind::Album
                        } else if !page.playlists.is_empty() {
                            Kind::Playlist
                        } else {
                            Kind::Artist
                        };
                        self.page = page;
                        self.view.set_empty_text(
                            "Ничего не найдено. Попробуйте другое название.".into(),
                        );
                        self.render();
                    }
                    Err(e) => {
                        self.failed = true;
                        self.restore = None;
                        self.view.set_heading("Каталог Deezer".into());
                        let label=match e {
                            riff_catalog::Error::Network(_) =>"Не удалось подключиться к Deezer. Проверьте сеть или откройте «Мои FLAC».".to_string(),
                            _=>e.to_string(),
                        };
                        self.view.set_empty_text(label.into());
                        self.view.set_empty_action("Повторить".into());
                    }
                }
            }
            ResultEvent::Image(pic) if pic.revision == self.revision => match pic.slot {
                Slot::Feature if pic.address == self.feature_art() => {
                    self.view.set_featured_tint(pic.tint());
                    self.view.set_featured_cover(pic.image());
                }
                Slot::Card(i)
                    if self
                        .tiles()
                        .get(self.shelf + i)
                        .is_some_and(|t| t.cover == pic.address) =>
                {
                    if let Some(mut item) = self.cards.row_data(i) {
                        item.art = pic.image();
                        self.cards.set_row_data(i, item);
                    }
                }
                Slot::Row(i)
                    if self
                        .page
                        .tracks
                        .get(self.offset + i)
                        .is_some_and(|t| t.cover == pic.address) =>
                {
                    if let Some(mut item) = self.rows.row_data(i) {
                        item.image = pic.image();
                        self.rows.set_row_data(i, item);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn render(&mut self) {
        let restore = self.restore.take();
        if let Some(visit) = &restore {
            let last = self.page.tracks.len().saturating_sub(1);
            self.offset = visit.offset.min(last / ROWS * ROWS);
            self.feature = visit.feature.min(last);
            let fallback = self.kind;
            self.kind = visit.kind;
            if self.tiles().is_empty() {
                self.kind = fallback;
            }
            self.shelf = visit.shelf.min(self.tiles().len().saturating_sub(1));
        }
        self.view.set_heading(self.page.title.as_str().into());
        self.view.set_subtitle(self.page.subtitle.as_str().into());
        self.view.set_section(
            match &self.route {
                Route::Online(Request::Home) => "Популярные треки",
                Route::Online(Request::Profile(_)) => "Открытые треки",
                Route::Online(_) if !self.page.tracks.is_empty() => "Треки",
                _ => "",
            }
            .into(),
        );
        self.render_feature();
        self.render_cards();
        self.render_rows();
        if let Some(visit) = restore {
            self.view.invoke_restore_scroll(visit.scroll);
        }
    }

    fn feature_art(&self) -> &str {
        if self.route == Route::Online(Request::Home) {
            self.page
                .tracks
                .get(self.feature)
                .map(|t| t.cover.as_str())
                .unwrap_or_default()
        } else {
            &self.page.cover
        }
    }

    fn render_feature(&self) {
        let (label, title, artist) = match &self.route {
            Route::Online(Request::Home) => {
                let Some(t) = self.page.tracks.get(self.feature) else {
                    return;
                };
                ("В чарте Deezer", t.title.as_str(), t.artist.as_str())
            }
            Route::Online(Request::Detail(kind, _)) => {
                let label = match kind {
                    Kind::Album => "Альбом",
                    Kind::Artist => "Исполнитель",
                    Kind::Playlist => "Плейлист",
                };
                (label, self.page.title.as_str(), self.page.subtitle.as_str())
            }
            _ => {
                self.view.set_has_feature(false);
                return;
            }
        };
        self.view.set_has_feature(true);
        self.view.set_featured_label(label.into());
        self.view.set_featured_title(title.into());
        self.view.set_featured_artist(artist.into());
        self.view.set_featured_cover(Image::default());
        self.view.set_featured_tint(if self.view.get_covers() {
            Color::from_rgb_u8(89, 37, 48)
        } else {
            Color::from_rgb_u8(65, 35, 102)
        });
        self.view.set_featured_like(
            self.page
                .tracks
                .get(self.feature)
                .is_some_and(|t| self.store.library.favorite(t)),
        );
        self.catalog.picture(Slot::Feature, self.feature_art());
    }

    fn tiles(&self) -> &[Tile] {
        match self.kind {
            Kind::Album => &self.page.albums,
            Kind::Artist => &self.page.artists,
            Kind::Playlist => &self.page.playlists,
        }
    }

    fn render_cards(&self) {
        let cards = self.tiles();
        self.view.set_card_mode(match self.kind {
            Kind::Album => 0,
            Kind::Playlist => 1,
            Kind::Artist => 2,
        });
        self.view.set_card_offset(self.shelf as i32);
        self.view.set_total_cards(cards.len() as i32);
        self.cards.set_vec(
            cards
                .iter()
                .skip(self.shelf)
                .take(CARDS)
                .enumerate()
                .map(|(i, c)| {
                    self.catalog.picture(Slot::Card(i), &c.cover);
                    ReleaseCard {
                        title: c.title.as_str().into(),
                        subtitle: c.subtitle.as_str().into(),
                        art: Image::default(),
                        artist: c.kind == Kind::Artist,
                    }
                })
                .collect::<Vec<_>>(),
        );
    }

    fn render_rows(&self) {
        let tracks = &self.page.tracks;
        self.view.set_page_offset(self.offset as i32);
        self.view.set_total_rows(tracks.len() as i32);
        self.rows.set_vec(
            tracks
                .iter()
                .skip(self.offset)
                .take(ROWS)
                .enumerate()
                .map(|(i, t)| {
                    self.catalog.picture(Slot::Row(i), &t.cover);
                    Song {
                        key: key(t).into(),
                        title: t.title.as_str().into(),
                        artist: t.artist.as_str().into(),
                        album: t.album.as_str().into(),
                        length: crate::views::stamp(t.duration.saturating_mul(1000)).into(),
                        image: Image::default(),
                        explicit: t.explicit,
                        liked: self.store.library.favorite(t),
                        available: t.artist_id > 0 || t.album_id > 0,
                        local: t.local.is_some(),
                    }
                })
                .collect::<Vec<_>>(),
        );
    }

    pub fn receive(&mut self, input: Input) -> Effect {
        match input {
            Input::Query(q) => {
                let text = q.trim();
                if text.is_empty() {
                    if matches!(self.route, Route::Online(Request::Search(_))) {
                        if let Some(visit) = self.back.pop_back() {
                            self.restore(visit);
                        } else {
                            self.route = Route::Online(Request::Home);
                            self.load();
                        }
                    }
                    return Effect::None;
                }
                if text.chars().count() > 200 {
                    return Effect::Notice("Поисковый запрос слишком длинный.");
                }
                let route = Route::Online(Request::Search(text.to_owned()));
                if self.route != route || self.failed {
                    self.go(route);
                }
            }
            Input::NewList(name, row) => {
                if name.trim().is_empty() || name.trim().chars().count() > 60 {
                    self.view
                        .set_list_error("Название должно содержать от 1 до 60 символов.".into());
                    return Effect::None;
                }
                let Some(i) = self.store.library.create_playlist(&name) else {
                    self.view
                        .set_list_error("Не удалось создать плейлист.".into());
                    return Effect::None;
                };
                if row >= 0
                    && let Some(t) = self.page.tracks.get(self.offset + row as usize)
                {
                    self.store.library.add_to_playlist(i, t);
                }
                self.dirty = true;
                self.view.invoke_dismiss();
                self.lists();
                self.go(Route::Playlist(i));
            }
            Input::Imported(tracks) => {
                self.view.set_can_scan(true);
                let mut count = 0;
                for track in tracks {
                    if self.store.files.len() >= 500 {
                        break;
                    }
                    if self.store.files.iter().any(|t| t.local == track.local) {
                        continue;
                    }
                    self.store.files.push(track);
                    count += 1;
                }
                if count == 0 {
                    return Effect::Notice("Нет новых FLAC-файлов. Проверьте формат и дубликаты.");
                }
                self.dirty = true;
                self.go(Route::Files);
            }
            Input::Item(action, index) => return self.item(&action, index),
        }
        Effect::None
    }

    fn item(&mut self, action: &str, index: i32) -> Effect {
        let i = index.max(0) as usize;
        let absolute = self.offset + i;
        match action {
            "play" => return self.select(absolute),
            "favorite" => return self.like_row(absolute),
            "section" => {
                let kind = match i {
                    1 => Kind::Playlist,
                    2 => Kind::Artist,
                    _ => Kind::Album,
                };
                let old = self.kind;
                self.kind = kind;
                if self.tiles().is_empty() {
                    self.kind = old;
                    return Effect::Notice("В этом разделе пока ничего нет.");
                }
                self.shelf = 0;
                self.render_cards();
            }
            "shelf" => {
                self.shelf = self
                    .shelf
                    .saturating_add_signed(index as isize)
                    .min(self.tiles().len().saturating_sub(1));
                self.render_cards();
            }
            "rows" => {
                self.offset = self
                    .offset
                    .saturating_add_signed((index as isize) * ROWS as isize)
                    .min(self.page.tracks.len().saturating_sub(1));
                self.render_rows();
                self.view.invoke_scroll_rows();
            }
            "card" => {
                if let Some(card) = self.tiles().get(self.shelf + i) {
                    self.go(Route::Online(Request::Detail(card.kind, card.id)));
                }
            }
            "list" => {
                if i < self.store.library.playlists.len() {
                    self.go(Route::Playlist(i));
                }
            }
            "add-list" => {
                let row = self.view.get_menu_row();
                self.view.invoke_dismiss();
                if row >= 0
                    && let Some(t) = self.page.tracks.get(self.offset + row as usize)
                {
                    if self.store.library.add_to_playlist(i, t) {
                        self.dirty = true;
                        return Effect::Notice("Трек добавлен в плейлист.");
                    }
                    return Effect::Notice("Трек уже есть в плейлисте или список заполнен.");
                }
            }
            "remove" => {
                match self.route {
                    Route::Queue => {
                        self.store.library.queue.remove(absolute);
                    }
                    Route::Files if absolute < self.store.files.len() => {
                        self.store.files.remove(absolute);
                    }
                    Route::Playlist(p) => {
                        self.store.library.remove_from_playlist(p, absolute);
                    }
                    _ => return Effect::None,
                }
                self.dirty = true;
                self.refresh_queue();
                self.refresh();
            }
            "next-up" | "enqueue" => {
                if let Some(t) = self.page.tracks.get(absolute) {
                    if self.store.library.queue.tracks.len() >= riff_library::MAX_QUEUE {
                        return Effect::Notice("Очередь заполнена. Максимум 500 треков.");
                    }
                    if action == "next-up" {
                        self.store.library.queue.play_next(t);
                    } else {
                        self.store.library.queue.enqueue(t);
                    }
                    self.dirty = true;
                    self.refresh_queue();
                    if self.route == Route::Queue {
                        self.refresh();
                    }
                    return Effect::Notice(if action == "next-up" {
                        "Этот трек будет следующим."
                    } else {
                        "Трек добавлен в очередь."
                    });
                }
            }
            "artist" | "album" => {
                if let Some(t) = self.page.tracks.get(absolute) {
                    let (kind, id) = if action == "artist" {
                        (Kind::Artist, t.artist_id)
                    } else {
                        (Kind::Album, t.album_id)
                    };
                    if id > 0 {
                        self.go(Route::Online(Request::Detail(kind, id)));
                    } else {
                        return Effect::Notice("Раздел недоступен для этого трека.");
                    }
                }
            }
            _ => {}
        }
        Effect::None
    }

    fn select(&mut self, index: usize) -> Effect {
        let Some(track) = self.page.tracks.get(index) else {
            return Effect::None;
        };
        if !track.readable && track.local.is_none() {
            return Effect::Notice("Трек недоступен в этом регионе.");
        }
        if self.route == Route::Queue {
            self.store.library.queue.select(index);
        } else {
            self.store
                .library
                .queue
                .replace(self.page.tracks.clone(), index);
        }
        self.refresh_queue();
        self.dirty = true;
        self.current().map_or(Effect::None, Effect::Play)
    }

    pub fn first(&mut self) -> Effect {
        if let Some(track) = self.current() {
            return Effect::Play(track);
        }
        self.select(self.feature)
    }

    pub fn current(&self) -> Option<Track> {
        self.store.library.queue.current().cloned()
    }

    pub fn step(&mut self, forward: bool, automatic: bool) -> Option<Track> {
        let q = &mut self.store.library.queue;
        if q.tracks.is_empty() {
            return None;
        }
        let track = if forward {
            q.advance(automatic)
        } else {
            q.previous()
        }
        .cloned();
        if track.is_some() {
            self.dirty = true;
        }
        track
    }

    pub fn has_queue(&self) -> bool {
        !self.store.library.queue.tracks.is_empty()
    }

    pub fn mark_playing(&mut self, track: Track) {
        self.store.library.remember(&track);
        self.view.set_current_key(key(&track).into());
        self.view.set_local(track.local.is_some());
        self.view.set_favorite(self.store.library.favorite(&track));
        self.playing = Some(track);
        self.dirty = true;
        if self.route == Route::Recent {
            self.refresh();
        }
    }

    fn like_row(&mut self, index: usize) -> Effect {
        let Some(track) = self.page.tracks.get(index).cloned() else {
            return Effect::None;
        };
        self.like(&track)
    }

    fn like(&mut self, track: &Track) -> Effect {
        let liked = self.store.library.toggle_favorite(track);
        self.dirty = true;
        if self.route == Route::Favorites {
            self.refresh();
        } else {
            let target = key(track);
            for i in 0..self.rows.row_count() {
                if let Some(mut row) = self.rows.row_data(i)
                    && row.key.as_str() == target
                {
                    row.liked = liked;
                    self.rows.set_row_data(i, row);
                }
            }
            if self
                .page
                .tracks
                .get(self.feature)
                .is_some_and(|t| key(t) == target)
            {
                self.view.set_featured_like(liked);
            }
        }
        if self.playing.as_ref().is_some_and(|t| key(t) == key(track)) {
            self.view.set_favorite(liked);
        }
        Effect::Notice(if liked {
            "Трек добавлен в любимые Riff."
        } else {
            "Трек убран из любимых Riff."
        })
    }

    fn refresh_queue(&self) {
        let q = &self.store.library.queue;
        self.view.set_queued(!q.tracks.is_empty());
        self.view.set_shuffle(q.shuffle);
        self.view.set_repeat_mode(match q.repeat {
            Repeat::Off => 0,
            Repeat::All => 1,
            Repeat::One => 2,
        });
    }
}
