//! Native collection, navigation and queue. Nothing in this module can see the
//! webview profile. A song is either a selected local file or a Deezer ID.
use crate::{
    ReleaseCard, Sender, Song, Studio,
    catalog::{Catalog, ResultEvent, Slot},
    dj::{self, Mix, Worker, same as same_track},
    settings::atomic_write,
};
use anyhow::Result;
use riff_library::{Library, Queue, Repeat};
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
    Playlist(usize),
    InPlaylist(usize, String),
}

impl Route {
    fn index(&self) -> i32 {
        match self {
            Self::Online(Request::Home) => 0,
            Self::Online(Request::Search(_)) => 1,
            Self::Favorites => 2,
            Self::Recent => 3,
            Self::Queue => 4,
            Self::Playlist(_) | Self::InPlaylist(..) => 5,
            Self::Online(Request::Detail(..)) => 7,
            Self::Online(Request::Profile(_)) => 8,
        }
    }

    fn playlist(&self) -> Option<usize> {
        match self {
            Self::Playlist(i) | Self::InPlaylist(i, _) => Some(*i),
            _ => None,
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
    tracks_first: bool,
    scroll: f32,
}

// Unlike the view, an open OS file picker can outlive a navigation or deletion.
// Follow the list by index as long as it exists, even for duplicate names.
fn after_deletion(index: usize, removed: usize) -> Option<usize> {
    (index != removed).then(|| index - usize::from(index > removed))
}

fn prune_history(history: &mut VecDeque<Visit>, removed: usize) {
    for i in (0..history.len()).rev() {
        if let Route::Playlist(index) | Route::InPlaylist(index, _) = &mut history[i].route {
            let Some(new) = after_deletion(*index, removed) else {
                history.remove(i);
                continue;
            };
            *index = new;
        }
        // Keep the most recent scroll position when a removed visit had
        // been the only thing separating two visits to the same page.
        if history
            .get(i + 1)
            .is_some_and(|v| v.route == history[i].route)
        {
            history.remove(i);
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Collection {
    library: Library,
    // Only populated when upgrading profiles that had a separate file list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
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
        data.migrate_files();
        Ok(data)
    }

    fn migrate_files(&mut self) {
        if self.files.is_empty() {
            return;
        }
        if let Some(i) = self.library.create_playlist("С компьютера") {
            for track in std::mem::take(&mut self.files) {
                self.library.add_to_playlist(i, &track);
            }
        }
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
    Resume,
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
    pub queue_revision: u64,
    picker: Worker,
    import_into: Option<usize>,
    recommendations: bool,
    // Keep the user's queue and its shuffle history intact during a DJ set.
    dj: Option<dj::Session>,
    page: Page,
    rows: Rc<VecModel<Song>>,
    cards: Rc<VecModel<ReleaseCard>>,
    offset: usize,
    shelf: usize,
    feature: usize,
    kind: Kind,
    tracks_first: bool,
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
    pub fn new(view: Studio, tx: &Sender, recommendations: bool) -> Result<Self> {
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
        let mut music = Self {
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
            queue_revision: 0,
            picker: Worker::new(tx),
            import_into: None,
            recommendations,
            dj: None,
            page: Page::default(),
            rows,
            cards,
            offset: 0,
            shelf: 0,
            feature: 0,
            kind: Kind::Album,
            tracks_first: true,
            failed: false,
            profile: None,
            playing: None,
        };
        music.lists();
        music.add_suggestions();
        music.refresh_queue();
        Ok(music)
    }

    pub fn opened(&self) -> bool {
        self.revision > 0
    }
    pub fn start(&mut self, queue: bool) {
        if queue {
            self.route = Route::Queue;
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
        let original = self
            .dj
            .as_ref()
            .map_or_else(|| self.queue(), |session| &session.original);
        let mut persistent =
            (self.dj.is_some() || original.has_suggestions()).then(|| original.clone());
        if let Some(queue) = &mut persistent {
            queue.clear_suggestions();
            std::mem::swap(queue, &mut self.store.library.queue);
        }
        let result = self.store.save();
        if let Some(queue) = &mut persistent {
            std::mem::swap(queue, &mut self.store.library.queue);
        }
        if result.is_err() {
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
            "current-row" => {
                if self.route != Route::Queue {
                    self.go(Route::Queue);
                }
                if let Some(i) = visible_position(self.queue(), self.queue().cursor) {
                    self.reveal(i);
                }
            }
            "open-dj" if self.dj.is_some() || self.view.get_dj_busy() => self.go(Route::Queue),
            "open-dj" => return self.start_dj(),
            "profile-lists" => {
                let Some(id) = self.profile else {
                    return Effect::Login;
                };
                self.go(Route::Online(Request::Profile(id)));
            }
            "pick-files" => {
                if self.view.get_can_scan()
                    && let Some(i) = self.route.playlist()
                    && i < self.store.library.playlists.len()
                {
                    self.view.set_can_scan(false);
                    self.import_into = Some(i);
                    return Effect::Pick;
                }
            }
            "dj" if self.view.get_dj_busy() => self.cancel_pick(),
            "dj" if self.dj.is_some() => self.stop_dj(),
            "dj" | "dj-again" => return self.start_dj(),
            "empty" if self.failed => self.load(),
            "empty" if matches!(self.route, Route::InPlaylist(..)) => {
                return self.receive(Input::Query(String::new()));
            }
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
                Route::Playlist(i) | Route::InPlaylist(i, _) => {
                    self.store.library.delete_playlist(i);
                    self.dirty = true;
                    self.lists();
                    self.import_into = self.import_into.and_then(|index| after_deletion(index, i));
                    prune_history(&mut self.back, i);
                    self.forward.clear();
                    if let Some(visit) = self.back.pop_back() {
                        self.restore(visit);
                    } else {
                        self.route = Route::Online(Request::Home);
                        self.load();
                    }
                }
                Route::Queue => {
                    if self.dj.is_some() {
                        self.stop_dj();
                    } else {
                        self.store.library.queue.clear();
                    }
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
            "shuffle" | "order" | "random" | "smart" => {
                self.stop_dj();
                let q = &mut self.store.library.queue;
                let was_smart = q.smart;
                let mode = match name {
                    "shuffle" if !q.shuffle => "random",
                    "shuffle" if !q.smart => "smart",
                    "shuffle" => "order",
                    _ => name,
                };
                match mode {
                    "smart" => q.set_smart(true),
                    "random" => {
                        q.set_smart(false);
                        q.set_shuffle(true);
                    }
                    _ => q.set_shuffle(false),
                }
                if !was_smart {
                    self.add_suggestions();
                }
                self.dirty = true;
                self.refresh_queue();
                if self.route == Route::Queue {
                    self.refresh();
                }
                if self.route != Route::Queue && name == "shuffle" {
                    return Effect::Notice(match mode {
                        "smart" => "Умное перемешивание",
                        "random" => "Случайный порядок",
                        _ => "По порядку",
                    });
                }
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

    pub fn set_profile(&mut self, profile: Option<u64>) {
        if self.profile == profile {
            return;
        }
        self.profile = profile;
        let keep = |visit: &Visit| !matches!(visit.route, Route::Online(Request::Profile(_)));
        self.back.retain(keep);
        self.forward.retain(keep);
        self.view.set_can_back(!self.back.is_empty());
        self.view.set_can_forward(!self.forward.is_empty());
        if matches!(self.route, Route::Online(Request::Profile(_))) {
            self.route = Route::Online(profile.map(Request::Profile).unwrap_or(Request::Home));
            self.load();
        }
    }

    fn go(&mut self, route: Route) {
        if self.route != route {
            // Typed refinements are one search in the Back stack.
            if !matches!(
                (&self.route, &route),
                (
                    Route::Online(Request::Search(_)),
                    Route::Online(Request::Search(_))
                ) | (Route::InPlaylist(..), Route::InPlaylist(..))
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
            tracks_first: self.tracks_first,
            scroll: self.view.get_scroll_value(),
        })
    }

    fn restore(&mut self, visit: Visit) {
        self.route = visit.route.clone();
        self.load_page(Some(visit));
    }

    fn refresh(&mut self) {
        // Playback can update these lists during an edit or while the user
        // has a menu open. Refresh only the rows, keeping the menu on its song.
        match self.route {
            Route::Recent => return self.refresh_tracks(self.store.library.history.clone()),
            Route::Queue => return self.refresh_tracks(visible_tracks(self.queue())),
            Route::Favorites => return self.refresh_tracks(self.store.library.favorites.clone()),
            _ => {}
        }
        self.restore(self.visit());
    }

    fn refresh_tracks(&mut self, tracks: Vec<Track>) {
        if let Ok(row) = usize::try_from(self.view.get_menu_row()) {
            let old = self.offset + row;
            if let Some(index) = remap_row(&self.page.tracks, old, &tracks) {
                self.offset = index / ROWS * ROWS;
                self.view.set_menu_row((index % ROWS) as i32);
            } else {
                self.view.invoke_dismiss();
            }
        }
        self.offset = self
            .offset
            .min(tracks.len().saturating_sub(1) / ROWS * ROWS);
        self.page.subtitle = track_count(tracks.len());
        self.page.tracks = tracks;
        self.view.set_subtitle(self.page.subtitle.as_str().into());
        self.render_rows();
    }

    fn load(&mut self) {
        self.load_page(None);
    }

    fn load_page(&mut self, restore: Option<Visit>) {
        self.view.set_global_search(false);
        self.tracks_first = restore.as_ref().is_none_or(|visit| visit.tracks_first);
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
        let query = match &self.route {
            Route::Online(Request::Search(q)) | Route::InPlaylist(_, q) => q.as_str(),
            _ => "",
        };
        self.view.set_page_query(query.into());
        if self.view.get_query().trim() != query {
            self.view.set_query(query.into());
        }
        self.view.set_empty_action("К музыке".into());
        self.view.set_has_feature(false);
        self.view.set_section("".into());
        self.view.set_total_rows(0);
        self.view.set_total_cards(0);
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
            Route::Playlist(i) | Route::InPlaylist(i, _) => {
                let Some(pl) = lib.playlists.get(*i) else {
                    self.go(Route::Online(Request::Home));
                    return;
                };
                self.view.set_active_list(*i as i32);
                if let Route::InPlaylist(_, query) = &self.route {
                    self.view.set_empty_action("Сбросить поиск".into());
                    self.view
                        .set_empty_text("В этом плейлисте ничего не найдено.".into());
                    self.page.title.clone_from(&pl.name);
                    self.page.tracks = matching_tracks(&pl.tracks, query);
                    self.page.subtitle = track_count(self.page.tracks.len());
                    self.render();
                    return;
                }
                (
                    pl.name.as_str(),
                    "Откройте меню трека и выберите «Добавить в плейлист».",
                    &pl.tracks,
                )
            }
        };
        self.view.set_empty_text(empty.into());
        self.page.title = title.to_string();
        self.page.tracks = if self.route == Route::Queue {
            visible_tracks(&lib.queue)
        } else {
            tracks.clone()
        };
        self.page.subtitle = track_count(tracks.len());
        self.render();
    }

    pub fn loaded(&mut self, result: ResultEvent) {
        match result {
            ResultEvent::Tracks(revision, page)
                if self.revision == revision && self.restore.is_none() =>
            {
                self.view.set_busy(false);
                self.page = *page;
                self.render();
            }
            ResultEvent::Page(revision, result) if self.revision == revision => {
                let tracks_visible = self.searching() && !self.view.get_busy();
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
                        // Keep the focused row, scroll position and loaded covers
                        // when the rest of the same search becomes available.
                        if tracks_visible {
                            self.render_cards();
                        } else {
                            self.render();
                        }
                    }
                    Err(e) => {
                        self.failed = true;
                        self.restore = None;
                        self.view.set_heading("Каталог Deezer".into());
                        let label = match e {
                            riff_catalog::Error::Network(_) => {
                                "Нет связи с Deezer. Проверьте подключение к интернету.".to_owned()
                            }
                            _ => e.to_string(),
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
                    if self.page.tracks.get(self.offset + i).is_some_and(|t| {
                        if t.local.is_some() {
                            key(t) == pic.address
                        } else {
                            t.cover == pic.address
                        }
                    }) =>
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
        self.view.set_featured_tint(Color::from_rgb_u8(65, 35, 102));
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

    fn searching(&self) -> bool {
        matches!(self.route, Route::Online(Request::Search(_)))
    }

    fn search_grid(&self) -> bool {
        self.searching()
            && (!self.tracks_first || self.page.tracks.is_empty())
            && !self.tiles().is_empty()
    }

    fn render_cards(&self) {
        let cards = self.tiles();
        self.view.set_has_albums(!self.page.albums.is_empty());
        self.view.set_has_playlists(!self.page.playlists.is_empty());
        self.view.set_has_artists(!self.page.artists.is_empty());
        self.view.set_card_offset(self.shelf as i32);
        self.view.set_total_cards(cards.len() as i32);
        // Only fetch artwork for the visible search tab. Home uses a single shelf.
        if self.searching() && !self.search_grid() {
            self.view.set_card_mode(-1);
            self.cards.set_vec(Vec::new());
            return;
        }
        self.view.set_card_mode(match self.kind {
            Kind::Album => 0,
            Kind::Playlist => 1,
            Kind::Artist => 2,
        });
        self.cards.set_vec(
            cards
                .iter()
                .skip(self.shelf)
                .take(if self.searching() { cards.len() } else { CARDS })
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
        let sequence = (self.route == Route::Queue).then(|| self.queue().playback_rows());
        self.view.set_page_offset(self.offset as i32);
        self.view.set_total_rows(tracks.len() as i32);
        if self.search_grid() {
            self.rows.set_vec(Vec::new());
            return;
        }
        self.rows.set_vec(
            tracks
                .iter()
                .skip(self.offset)
                .take(ROWS)
                .enumerate()
                .map(|(i, t)| {
                    if let Some(path) = t.local.as_deref() {
                        self.catalog.local_picture(i, key(t), path);
                    } else {
                        self.catalog.picture(Slot::Row(i), &t.cover);
                    }
                    Song {
                        suggested: sequence
                            .as_ref()
                            .and_then(|rows| rows.get(self.offset + i))
                            .is_some_and(|&index| self.queue().is_suggestion(index)),
                        key: key(t).into(),
                        title: t.title.as_str().into(),
                        artist: t.artist.as_str().into(),
                        album: t.album.as_str().into(),
                        length: crate::views::stamp(t.duration.saturating_mul(1000)).into(),
                        image: Image::default(),
                        explicit: t.explicit,
                        liked: self.store.library.favorite(t),
                        has_artist: t.artist_id > 0,
                        has_album: t.album_id > 0,
                        available: t.playable(),
                        local: t.local.is_some(),
                    }
                })
                .collect::<Vec<_>>(),
        );
    }

    pub fn cancel_import(&mut self) {
        self.import_into = None;
        self.view.set_can_scan(true);
    }

    pub fn receive(&mut self, input: Input) -> Effect {
        match input {
            Input::Query(q) => {
                let text = q.trim();
                if text.is_empty() {
                    if self.view.get_global_search() {
                        self.view.set_global_search(false);
                        self.view.set_query(self.view.get_page_query());
                        return Effect::None;
                    }
                    if !self.view.get_query().is_empty() {
                        self.view.set_query("".into());
                    }
                    if matches!(
                        self.route,
                        Route::Online(Request::Search(_)) | Route::InPlaylist(..)
                    ) {
                        self.forward.clear();
                        if let Some(visit) = self.back.pop_back() {
                            self.restore(visit);
                        } else {
                            self.route = self
                                .route
                                .playlist()
                                .map_or(Route::Online(Request::Home), Route::Playlist);
                            self.load();
                        }
                    }
                    return Effect::None;
                }
                if text.chars().count() > 200 {
                    return Effect::Notice("Поисковый запрос слишком длинный.");
                }
                let route = if !self.view.get_global_search()
                    && let Some(i) = self.route.playlist()
                {
                    Route::InPlaylist(i, text.to_owned())
                } else {
                    Route::Online(Request::Search(text.to_owned()))
                };
                if self.route != route || self.failed {
                    self.go(route);
                }
            }
            Input::NewList(name, row) => {
                if name.trim().is_empty() || name.trim().chars().count() > 60 {
                    self.view
                        .set_form_error("Название должно содержать от 1 до 60 символов.".into());
                    return Effect::None;
                }
                let Some(i) = self.store.library.create_playlist(&name) else {
                    self.view
                        .set_form_error("Не удалось создать плейлист.".into());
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
                let Some(i) = self.import_into.take() else {
                    return Effect::Notice("Плейлист удалён. Треки не добавлены.");
                };
                let mut count = 0;
                for track in tracks {
                    if self.store.library.add_to_playlist(i, &track) {
                        count += 1;
                    }
                }
                if count == 0 {
                    return Effect::Notice("Нет новых треков. Проверьте формат и дубликаты.");
                }
                self.dirty = true;
                if self.route.playlist() == Some(i) {
                    let list = &self.store.library.playlists[i].tracks;
                    let rows = match &self.route {
                        Route::InPlaylist(_, query) => matching_tracks(list, query),
                        _ => list.clone(),
                    };
                    self.refresh_tracks(rows);
                }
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
            "tracks" if self.searching() => {
                self.tracks_first = true;
                self.render_cards();
                self.render_rows();
                self.view.invoke_scroll_top();
            }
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
                self.tracks_first = false;
                self.render_cards();
                if self.searching() {
                    self.render_rows();
                    self.view.invoke_scroll_top();
                }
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
            "queue-up" | "queue-down" | "next-up" if self.route == Route::Queue => {
                let queue = &mut self.store.library.queue;
                let to = match action {
                    "next-up" => {
                        let Some(&row) = queue.playback_rows().get(absolute) else {
                            return Effect::None;
                        };
                        if !queue.move_next(row) {
                            return Effect::None;
                        }
                        visible_position(queue, Some(queue.next_slot())).unwrap_or(absolute)
                    }
                    _ => {
                        let to = absolute.saturating_add_signed(if action == "queue-up" {
                            -1
                        } else {
                            1
                        });
                        if to == absolute || !queue.move_in_playback(absolute, to) {
                            return Effect::None;
                        }
                        to
                    }
                };
                self.dirty = true;
                self.refresh_queue();
                self.page.tracks = visible_tracks(self.queue());
                self.reveal(to);
                if action == "next-up" {
                    return Effect::Notice("Следующий в очереди");
                }
            }
            "remove" => {
                match self.route {
                    Route::Queue => {
                        let q = &mut self.store.library.queue;
                        let Some(&row) = q.playback_rows().get(absolute) else {
                            return Effect::None;
                        };
                        if !q.remove(row) {
                            return Effect::None;
                        }
                    }
                    Route::InPlaylist(p, _) => {
                        if let Some(track) = self.page.tracks.get(absolute)
                            && let Some(list) = self.store.library.playlists.get(p)
                            && let Some(index) =
                                list.tracks.iter().position(|t| same_track(t, track))
                        {
                            self.store.library.remove_from_playlist(p, index);
                        }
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
                    if self.store.library.queue.tracks.len() >= riff_library::MAX_QUEUE
                        && !self.queue().has_suggestions()
                    {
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
                        "Следующий в очереди"
                    } else {
                        "Добавлено в очередь"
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

    fn reveal(&mut self, index: usize) {
        self.offset = index / ROWS * ROWS;
        self.render_rows();
        self.view.invoke_reveal_row((index % ROWS) as i32);
    }

    fn select(&mut self, index: usize) -> Effect {
        let Some(track) = self.page.tracks.get(index) else {
            return Effect::None;
        };
        if !track.playable() {
            return Effect::Notice("Трек недоступен в этом регионе.");
        }
        if self.route == Route::Queue {
            if self.store.library.queue.select_in_playback(index).is_none() {
                return Effect::None;
            }
        } else {
            self.stop_dj();
            self.store
                .library
                .queue
                .replace(self.page.tracks.clone(), index);
            self.add_suggestions();
        }
        self.refresh_queue();
        self.dirty = true;
        self.current().map_or(Effect::None, Effect::Play)
    }

    pub fn first(&mut self) -> Effect {
        if let Some(track) = self.store.library.queue.resume() {
            if track.playable() {
                return Effect::Play(track.clone());
            }
            return self
                .step(true, false)
                .map_or(Effect::Notice("Нет доступных треков."), Effect::Play);
        }
        self.select(self.feature)
    }

    pub fn current(&self) -> Option<Track> {
        self.store.library.queue.current().cloned()
    }

    pub fn step(&mut self, forward: bool, automatic: bool) -> Option<Track> {
        let track = self
            .store
            .library
            .queue
            .step_playable(forward, automatic)
            .cloned();
        if track.is_some() {
            self.dirty = true;
            self.refresh_queue();
        }
        track
    }

    pub fn auto_next(&mut self) -> (Option<Track>, bool) {
        let result = automatic(&mut self.store.library.queue);
        if result.0.is_some() {
            self.dirty = true;
            self.refresh_queue();
        }
        result
    }

    /// Validate the queue again at the actual boundary so a browser event
    /// cannot overwrite a user's last-second change of the next song.
    pub fn adopt_next(&mut self, id: u64) -> Option<Track> {
        let mut queue = self.queue().clone();
        let track = queue.step_playable(true, true)?.clone();
        if track.local.is_some() || track.id != id {
            return None;
        }
        self.store.library.queue = queue;
        self.dirty = true;
        self.refresh_queue();
        Some(track)
    }

    pub fn queue(&self) -> &riff_library::Queue {
        &self.store.library.queue
    }

    pub fn mix(&self, seconds: u8) -> crate::dj::Mix {
        self.dj
            .as_ref()
            .map_or(Mix::Manual(seconds), |session| session.mix.clone())
    }

    fn add_suggestions(&mut self) {
        if self.recommendations && self.queue().smart && !self.queue().has_suggestions() {
            let picks = dj::suggestions(&self.store.library, &self.store.files);
            self.store.library.queue.add_suggestions(&picks);
            if self.queue().tracks.len() < riff_library::MAX_QUEUE
                && let Some(t) = self.queue().current().filter(|t| t.local.is_none())
            {
                self.picker.suggest(t.id, t.artist_id);
            }
        }
    }

    pub fn recommendations(&mut self, enabled: bool) {
        self.recommendations = enabled;
        if !enabled {
            if let Some(session) = &mut self.dj {
                session.original.clear_suggestions();
            }
            self.store.library.queue.clear_suggestions();
        } else {
            self.add_suggestions();
        }
        self.refresh_queue();
        if self.route == Route::Queue {
            self.refresh();
        }
    }

    fn start_dj(&mut self) -> Effect {
        let seed = self
            .playing
            .as_ref()
            .or_else(|| self.queue().current())
            .filter(|t| t.playable())
            .or_else(|| self.page.tracks.iter().find(|t| t.playable()))
            .or_else(|| self.store.files.first())
            .or_else(|| {
                self.store
                    .library
                    .favorites
                    .iter()
                    .chain(&self.store.library.history)
                    .chain(self.store.library.playlists.iter().flat_map(|p| &p.tracks))
                    .find(|t| t.playable())
            });
        let Some(seed) = seed else {
            return Effect::Notice("Для DJ добавьте хотя бы два трека.");
        };
        let request = dj::Request::new(
            seed,
            &self.page.tracks,
            &self.store.files,
            &self.store.library,
        );
        if !request.has_next() {
            return Effect::Notice("Для DJ нужны два разных трека из одного источника.");
        }
        if self.picker.start(request).is_err() {
            return Effect::Notice("Не удалось запустить подбор DJ.");
        }
        self.view.set_dj_busy(true);
        self.view.set_dj_progress("Подбор…".into());
        if self.route != Route::Queue {
            self.go(Route::Queue);
        }
        Effect::None
    }

    pub fn cancel_pick(&self) {
        if self.view.get_dj_busy() {
            self.picker.cancel();
            self.view.set_dj_busy(false);
            self.view.set_dj_progress("".into());
        }
    }

    fn stop_dj(&mut self) {
        self.cancel_pick();
        if let Some(session) = self.dj.take() {
            self.picker.cancel();
            let mut saved = session.original;
            if let Some(playing) = self.playing.as_ref() {
                saved.restore_after_dj(playing);
            }
            self.store.library.queue = saved;
            self.add_suggestions();
            self.refresh_queue();
            self.dirty = true;
            if self.route == Route::Queue {
                self.load();
            }
        }
    }

    pub fn dj_event(&mut self, event: dj::Event, active: bool) -> Effect {
        match event {
            dj::Event::More(id, set) if self.picker.current(id) && self.recommendations => {
                let queue = &mut self.store.library.queue;
                if let Some(session) = &mut self.dj
                    && session.append(queue, set)
                {
                    if self.route == Route::Queue {
                        self.refresh();
                    }
                    self.refresh_queue();
                }
            }
            dj::Event::Suggestions(id, seed, tracks)
                if self.picker.current(id)
                    && self.dj.is_none()
                    && self.recommendations
                    && self.queue().smart
                    && self
                        .queue()
                        .current()
                        .is_some_and(|t| t.id == seed && t.local.is_none())
                    && !self.view.get_overlay_open() =>
            {
                let old = self.queue().tracks.len();
                self.store.library.queue.add_suggestions(&tracks);
                if self.queue().tracks.len() != old {
                    self.refresh_queue();
                    if self.route == Route::Queue {
                        self.refresh();
                    }
                }
            }
            dj::Event::Progress(id, done, count) if self.picker.current(id) => {
                self.view
                    .set_dj_progress(format!("{done} / {count}").into());
            }
            dj::Event::Ready(id, set) if self.picker.current(id) => {
                self.cancel_pick();
                if set.tracks.len() < 2 {
                    return Effect::Notice(
                        "DJ не нашёл два доступных трека. Попробуйте другую подборку.",
                    );
                }
                let mut queue = Queue::default();
                queue.replace(set.tracks, 0);
                let Some(track) = queue.current().cloned() else {
                    return Effect::None;
                };
                let original = self
                    .dj
                    .take()
                    .map(|session| session.original)
                    .unwrap_or_else(|| std::mem::take(&mut self.store.library.queue));
                self.dj = Some(dj::Session::new(original, set.mix));
                self.store.library.queue = queue;
                self.refresh_queue();
                if self.route == Route::Queue {
                    self.go(Route::Queue);
                }
                return if active && self.playing.as_ref().is_some_and(|t| same_track(t, &track)) {
                    Effect::Resume
                } else {
                    Effect::Play(track)
                };
            }
            _ => {}
        }
        Effect::None
    }

    pub fn set_modes(&mut self, shuffle: bool, repeat: Repeat) {
        if shuffle {
            self.stop_dj();
        }
        let q = &mut self.store.library.queue;
        if q.shuffle != shuffle || q.repeat != repeat {
            q.set_shuffle(shuffle);
            q.repeat = repeat;
            self.refresh_queue();
            self.dirty = true;
            if self.route == Route::Queue {
                self.refresh();
            }
        }
    }

    pub fn has_queue(&self) -> bool {
        !self.store.library.queue.tracks.is_empty()
    }

    pub fn playing_favorite(&self) -> Option<bool> {
        self.playing
            .as_ref()
            .map(|track| self.store.library.favorite(track))
    }

    pub fn forget_playing(&mut self) {
        self.playing = None;
        self.view.set_current_key("".into());
        self.view.set_local(false);
        self.view.set_favorite(false);
        self.refresh_queue();
    }

    pub fn mark_playing(&mut self, track: Track) {
        self.store.library.remember(&track);
        self.view.set_current_key(key(&track).into());
        self.view.set_local(track.local.is_some());
        self.view.set_favorite(self.store.library.favorite(&track));
        self.playing = Some(track);
        self.show_queue();
        self.plan_more();
        self.dirty = true;
        if self.route == Route::Recent
            || self.route == Route::Queue
                && self.queue().shuffle
                && !self
                    .queue()
                    .playback_rows()
                    .iter()
                    .map(|&i| &self.queue().tracks[i])
                    .eq(self.page.tracks.iter())
        {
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
            "Добавлено в любимые"
        } else {
            "Убрано из любимых"
        })
    }

    pub fn transitioned(&mut self, track: Track, queue: Option<riff_library::Queue>) {
        let picking = self.view.get_dj_busy();
        self.cancel_pick();
        if let Some(queue) = queue {
            self.store.library.queue = queue;
        } else {
            self.store.library.queue.sync_playing(&track);
            self.queue_revision = self.queue_revision.wrapping_add(1);
        }
        self.mark_playing(track);
        if picking {
            self.start_dj();
        }
    }

    fn refresh_queue(&mut self) {
        self.cancel_pick();
        self.queue_revision = self.queue_revision.wrapping_add(1);
        self.show_queue();
        self.plan_more();
    }

    fn plan_more(&mut self) {
        let queue = &self.store.library.queue;
        if self.recommendations
            && !self.view.get_dj_busy()
            && let Some(session) = &mut self.dj
            && let Some((current, playing)) = queue.current().zip(self.playing.as_ref())
            && same_track(current, playing)
            && let Some(seed) = session.continuation(queue)
        {
            self.picker.more(seed);
        }
    }

    fn show_queue(&self) {
        let q = &self.store.library.queue;
        let current = q.selected_index().filter(|_| {
            self.playing
                .as_ref()
                .zip(q.current())
                .is_some_and(|(playing, queued)| key(playing) == key(queued))
        });
        self.view
            .set_queue_cursor(visible_position(q, current).map_or(-1, |i| i as i32));
        self.view.set_queue_size(q.tracks.len() as i32);
        self.view.set_queued(!q.tracks.is_empty());
        self.view.set_shuffle(q.shuffle);
        self.view.set_smart(q.smart);
        self.view
            .set_recommended(current.is_some_and(|i| q.is_suggestion(i)));
        let preview = if q.shuffle {
            q.clone()
                .step_playable(true, true)
                .map(|track| track.title.clone())
        } else {
            None
        };
        self.view.set_following(preview.unwrap_or_default().into());
        self.view.set_dj(self.dj.is_some());
        self.view.set_dj_info(
            self.dj
                .as_ref()
                .and_then(|session| q.current().map(|track| session.mix.description(track)))
                .unwrap_or_default()
                .into(),
        );
        self.view.set_repeat_mode(match q.repeat {
            Repeat::Off => 0,
            Repeat::All => 1,
            Repeat::One => 2,
        });
    }
}

fn visible_position(queue: &Queue, row: Option<usize>) -> Option<usize> {
    let row = row?;
    queue.playback_rows().iter().position(|&i| i == row)
}

fn remap_row(old: &[Track], row: usize, updated: &[Track]) -> Option<usize> {
    let active = old.get(row)?;
    updated
        .iter()
        .enumerate()
        .filter(|(_, track)| same_track(active, track))
        .map(|(index, _)| index)
        .min_by_key(|index| index.abs_diff(row))
}

fn visible_tracks(queue: &Queue) -> Vec<Track> {
    queue
        .playback_rows()
        .into_iter()
        .map(|i| queue.tracks[i].clone())
        .collect()
}

fn matching_tracks(files: &[Track], query: &str) -> Vec<Track> {
    let fold = |text: &str| text.to_lowercase().replace('ё', "е");
    let terms = fold(query);
    files
        .iter()
        .filter(|t| {
            let text = fold(&format!("{} {} {}", t.artist, t.title, t.album));
            terms.split_whitespace().all(|term| text.contains(term))
        })
        .cloned()
        .collect()
}

fn automatic(queue: &mut Queue) -> (Option<Track>, bool) {
    let mut skipped = false;
    let mut planned = queue.clone();
    for _ in 0..queue.tracks.len() {
        let Some(track) = planned.step_playable(true, !skipped) else {
            break;
        };
        if track.local.as_deref().is_none_or(crate::local::decodable) {
            let track = track.clone();
            *queue = planned;
            return (Some(track), skipped);
        }
        skipped = true;
    }
    (None, skipped)
}

fn track_count(count: usize) -> String {
    let noun = match (count % 100, count % 10) {
        (11..=14, _) => "треков",
        (_, 1) => "трек",
        (_, 2..=4) => "трека",
        _ => "треков",
    };
    format!("{count} {noun}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_list_keeps_the_latest_visit_and_reindexes_a_pending_import() {
        let visit = |route, offset| Visit {
            route,
            offset,
            shelf: 0,
            feature: 0,
            kind: Kind::Album,
            tracks_first: true,
            scroll: offset as f32,
        };
        let mut history = VecDeque::from([
            visit(Route::Online(Request::Home), 0),
            visit(Route::Playlist(3), 0),
            visit(Route::InPlaylist(1, "one".into()), 20),
            visit(Route::Playlist(3), 40),
            visit(Route::InPlaylist(3, "two".into()), 0),
        ]);
        prune_history(&mut history, 1);
        assert_eq!(history.len(), 3);
        assert_eq!(history[1].route, Route::Playlist(2));
        assert_eq!(history[1].offset, 40);
        assert_eq!(history[2].route, Route::InPlaylist(2, "two".into()));
        assert_eq!(after_deletion(0, 1), Some(0));
        assert_eq!(after_deletion(1, 1), None);
        assert_eq!(after_deletion(3, 1), Some(2));
    }

    #[test]
    fn a_menu_follows_the_nearest_matching_song_when_recent_tracks_change() {
        let songs = |ids: &[u64]| {
            ids.iter()
                .map(|&id| Track {
                    id,
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        };
        let before = songs(&[1, 2, 3, 4]);
        assert_eq!(remap_row(&before, 2, &songs(&[5, 1, 2, 3, 4])), Some(3));
        assert_eq!(remap_row(&before, 2, &songs(&[3, 2, 1, 3])), Some(3));
        assert_eq!(remap_row(&before, 2, &songs(&[1, 2, 4])), None);
        assert_eq!(remap_row(&before, 5, &before), None);
    }

    #[test]
    fn local_search_is_case_insensitive_across_fields_and_words() {
        let files = vec![
            Track {
                artist: "Алёна".into(),
                title: "Сон".into(),
                album: "Утро".into(),
                ..Default::default()
            },
            Track::default(),
        ];
        assert_eq!(matching_tracks(&files, "СОН  утРО алеНА"), files[..1]);
        assert!(matching_tracks(&files, "утро ночь").is_empty());
    }

    #[test]
    fn visible_smart_queue_agrees_with_navigation_and_reordering() {
        let mut q = Queue::default();
        let track = |id| Track {
            id,
            title: format!("Track {id}"),
            artist: format!("Artist {}", id % 3),
            readable: true,
            ..Default::default()
        };
        q.replace((1..=16).map(track).collect(), 6);
        q.set_smart(true);
        q.add_suggestions(&[track(58), track(59)]);
        assert!(q.has_suggestions());
        assert_eq!(visible_position(&q, q.cursor), Some(0));
        let current = visible_tracks(&q);
        assert_eq!(current[0].id, 7);
        assert!(q.move_in_playback(3, 1));
        assert_eq!(visible_tracks(&q)[1].id, current[3].id);
        let visible = visible_tracks(&q);
        let clicked = visible[2].id;
        assert_eq!(q.select_in_playback(2).unwrap().id, clicked);
        assert_eq!(q.step_playable(true, true).unwrap().id, visible[3].id);
        let chosen = visible_tracks(&q)[9].id;
        assert!(q.move_next(q.playback_rows()[9]));
        assert_eq!(
            visible_tracks(&q)[visible_position(&q, Some(q.next_slot())).unwrap()].id,
            chosen
        );
        assert_eq!(q.step_playable(true, true).unwrap().id, chosen);
        let removed = visible_tracks(&q)[7].id;
        assert!(q.remove(q.playback_rows()[7]));
        assert!(!visible_tracks(&q).iter().any(|t| t.id == removed));
    }

    #[test]
    fn old_files_become_one_regular_playlist_without_losing_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let track = Track {
            title: "Тест".into(),
            local: Some(dir.path().join("test.flac")),
            ..Default::default()
        };
        let mut data = Collection {
            files: vec![track.clone(), track.clone()],
            ..Default::default()
        };
        data.library.queue.replace(vec![track.clone()], 0);
        data.migrate_files();
        data.migrate_files();
        assert_eq!(data.library.playlists.len(), 1);
        assert_eq!(data.library.playlists[0].name, "С компьютера");
        assert_eq!(
            data.library.playlists[0].tracks,
            std::slice::from_ref(&track)
        );
        assert_eq!(data.library.queue.current(), Some(&track));
        assert!(serde_json::to_value(&data).unwrap().get("files").is_none());
        while data.library.create_playlist("Список").is_some() {}
        data.files.push(track.clone());
        data.migrate_files();
        assert_eq!(data.files, [track]);
        data.library.delete_playlist(1);
        data.migrate_files();
        assert!(data.files.is_empty());
    }

    #[test]
    fn automatic_handoff_skips_a_missing_file_and_preserves_a_failed_cursor() {
        let mut q = Queue::default();
        let dir = tempfile::tempdir().unwrap();
        let missing = Track {
            title: "Missing".into(),
            local: Some(dir.path().join("missing.flac")),
            ..Default::default()
        };
        let web = |id| Track {
            id,
            title: format!("Track {id}"),
            readable: true,
            ..Default::default()
        };
        q.replace(vec![web(1), missing.clone(), web(2)], 0);
        assert_eq!(automatic(&mut q), (Some(web(2)), true));
        assert_eq!(q.cursor, Some(2));
        q.replace(vec![web(1), missing], 0);
        assert_eq!(automatic(&mut q), (None, true));
        assert_eq!(q.cursor, Some(0));
    }

    #[test]
    fn russian_track_count() {
        for (n, expected) in [
            (0, "0 треков"),
            (1, "1 трек"),
            (2, "2 трека"),
            (11, "11 треков"),
            (112, "112 треков"),
            (121, "121 трек"),
        ] {
            assert_eq!(track_count(n), expected);
        }
    }
}
