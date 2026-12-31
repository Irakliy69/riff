use crate::{
    Message, Sender,
    artwork::Artwork,
    desktop::{self, Shortcuts},
    engine::{self, Session},
    local::{self, LocalPlayer},
    music::{Effect, Input, Music},
    resume::{Resume, Step},
    settings::{Profile, Settings},
    updates::{self, Updater},
    views::{Prompt, Views, present},
};
use anyhow::Result;
use player_memory::{Action as MemoryAction, Observation, SnapshotOptions, Watchdog};
use riff_protocol::catalog::Track;
use riff_protocol::{
    AudioOptions, BrowserFailure, ChoiceStatus, Command, Control, Event, Format, Launch, Playback,
    QualityRule, StreamQuality, Transport,
};
use slint::ComponentHandle;
use std::time::{Duration, Instant};

const MEMORY_PERIOD: Duration = Duration::from_secs(30);
const STALE: Duration = Duration::from_secs(12);

// Some web engines report audible output even when no HTML media element
// is visible to the page. A playback hint alone never confirms FLAC.
#[derive(Default)]
struct SourceGuard {
    unknown_since: Option<Instant>,
}

impl SourceGuard {
    fn accepted(rule: QualityRule, format: Format) -> bool {
        rule == QualityRule::Observe
            || format == Format::Flac
            || rule == QualityRule::Known && format == Format::Unknown
    }

    fn pause(&mut self, now: Instant, rule: QualityRule, info: &mut Playback) -> bool {
        let accepted = Self::accepted(rule, info.format);
        if accepted {
            // A late sample from the previous quality setting is not a
            // rejection under the current rule.
            info.blocked = false;
        }
        if info.state != Transport::Playing || accepted {
            self.unknown_since = None;
            return false;
        }
        if !info.blocked && info.format == Format::Unknown {
            let first = *self.unknown_since.get_or_insert(now);
            if now.saturating_duration_since(first) < Duration::from_millis(3500) {
                return false;
            }
        }
        info.blocked = true;
        info.state = Transport::Paused;
        true
    }
}

pub struct Controller {
    tx: Sender,
    ui: Views,
    music: Music,
    retry_save: Option<Instant>,
    local: Option<LocalPlayer>,
    output_retry: Option<Instant>,
    service_view: bool,
    pending_track: Option<Track>,
    requested_at: Option<Instant>,
    last_volume: u8,
    login_pending: bool,
    profile: Profile,
    config: Settings,
    session: Option<Session>,
    generation: u64,
    full_visible: bool,
    player_page: bool,
    ready: bool,
    origin: Instant,
    startup: Instant,
    last_restart: Option<Instant>,
    hibernating: bool,
    resume: Option<String>,
    pending_resume: Option<Resume>,
    unload_requested: Option<Instant>,
    playback: Playback,
    last_sample: Option<Instant>,
    guard: SourceGuard,
    audio_sent: Option<(u64, u64, AudioOptions)>,
    quality_request: u32,
    intro_ms: u16,
    cover: Option<String>,
    cover_local: Option<std::path::PathBuf>,
    cover_id: u64,
    artwork: Artwork,
    media: Option<playwire::MediaControls>,
    shortcuts: Shortcuts,
    deadline: Option<Instant>,
    issue_until: Option<Instant>,
    watchdog: Watchdog,
    memory_busy: bool,
    previous_bytes: Option<u64>,
    next_memory: Instant,
    unloads: u32,
    updater: Updater,
    pending_update: Option<player_releases::ReleaseUpdate>,
    quit: bool,
}

impl Controller {
    pub fn new(profile: Profile, tx: Sender) -> Result<Self> {
        let now = Instant::now();
        let mut config = profile.load().unwrap_or_default();
        let mut shortcuts = Shortcuts::new(tx.clone());
        let keys_failed = config.shortcuts && !shortcuts.enable(true);
        if keys_failed {
            config.shortcuts = false;
        }
        let ui = Views::new(&tx)?;
        ui.settings(&config);
        let music = Music::new(ui.studio.clone_strong(), &tx, config.recommendations)?;
        let artwork = Artwork::new(tx.clone())?;
        let mut result = Self {
            tx,
            ui,
            music,
            retry_save: None,
            local: None,
            output_retry: None,
            service_view: false,
            pending_track: None,
            requested_at: None,
            last_volume: 100,
            login_pending: false,
            profile,
            config,
            shortcuts,
            artwork,
            session: None,
            generation: 0,
            player_page: false,
            full_visible: false,
            ready: false,
            origin: now,
            startup: now,
            last_restart: None,
            hibernating: false,
            resume: None,
            pending_resume: None,
            unload_requested: None,
            playback: Playback::default(),
            last_sample: None,
            guard: SourceGuard::default(),
            audio_sent: None,
            quality_request: 0,
            intro_ms: 0,
            cover: None,
            cover_local: None,
            cover_id: 0,
            media: None,
            deadline: None,
            issue_until: None,
            watchdog: Watchdog::default(),
            memory_busy: false,
            previous_bytes: None,
            next_memory: now,
            unloads: 0,
            updater: Updater::new(now),
            pending_update: None,
            quit: false,
        };
        if keys_failed {
            result.issue("Глобальные клавиши заняты или недоступны.");
        }
        Ok(result)
    }

    pub fn start(&mut self, arg: Option<&str>) {
        match arg {
            Some("--settings") => self.ui.page(1),
            Some("--check-updates") => {
                self.ui.page(3);
                self.action("check");
            }
            Some("--player") => {
                self.service_view = true;
                self.open_player(false);
            }
            #[cfg(feature = "ui-test")]
            Some("--preview-update") => self.preview_update(),
            #[cfg(feature = "ui-test")]
            Some("--preview-mini") => self.preview_mini(),
            _ if (arg == Some("--tray") || self.config.start_hidden) && self.ui.tray.is_some() => {}
            _ => self.studio(),
        }
    }

    pub fn handle(&mut self, message: Message) -> bool {
        self.local_changes();
        match message {
            Message::LocalChanged => {}
            Message::LocalProgress => self.local_progress(),
            Message::Dj(event) => {
                let active = self.local.is_some() || self.session.is_some() && !self.playback.ended;
                let effect = self.music.dj_event(event, active);
                self.effect(effect);
                self.publish_media();
            }
            Message::Tick => self.tick(Instant::now()),
            Message::Music(result @ Input::Imported(_)) => {
                let effect = self.music.receive(result);
                self.effect(effect);
            }
            Message::Music(input) => {
                if let Input::Query(query) = &input {
                    // Ignore a queued debounce callback after navigation or a newer edit.
                    if self.ui.studio.get_query().trim() != query.trim()
                        || self.ui.studio.get_overlay_open()
                        || self.ui.panel().get_page() >= 0
                        || !self.ui.studio.window().is_visible()
                    {
                        return true;
                    }
                    if query.trim().is_empty() && !self.music.opened() {
                        self.music.start(self.config.start_queue);
                    }
                } else {
                    self.ui.cancel_search();
                }
                self.ui.panel().set_page(-1);
                let effect = self.music.receive(input);
                self.effect(effect);
                self.ui.mini.set_favorite(self.ui.studio.get_favorite());
            }
            Message::Catalog(result) => self.music.loaded(result),
            Message::Volume(level) => self.volume((level.clamp(0.0, 1.0) * 100.0).round() as u8),
            Message::PickerClosed => self.music.cancel_import(),
            Message::Action(action) => self.action(&action),
            Message::Choice(choice) => self.answer(&choice),
            Message::Control(control) => self.control(control),
            Message::Media(playwire::Event::SetShuffle(on)) if !self.service_view => {
                self.music.set_modes(on, self.music.queue().repeat);
                self.publish_media();
            }
            Message::Media(playwire::Event::SetRepeat(mode)) if !self.service_view => {
                self.music
                    .set_modes(self.music.queue().shuffle, desktop::queue_repeat(mode));
                self.publish_media();
            }
            Message::Media(event) => {
                if let Some(message) = desktop::media_action(event, &self.playback) {
                    return self.handle(message);
                }
            }
            Message::Seek(fraction) => {
                if self.playback.seekable && fraction.is_finite() {
                    let ms = (self.playback.duration as f32 * fraction.clamp(0.0, 1.0)) as u32;
                    self.control(Control::Seek(ms));
                }
            }
            Message::Timer(minutes) => {
                self.deadline = if matches!(minutes, 15 | 30 | 45 | 60)
                    && (self.session.is_some() || self.local.is_some())
                {
                    Some(Instant::now() + Duration::from_secs(minutes as u64 * 60))
                } else {
                    None
                };
                self.sleep_timer(Instant::now());
            }
            Message::Player(id, event) if self.active(id) => self.player_event(event),
            Message::Ended(id) if self.active(id) => self.ended(),
            Message::Player(..) | Message::Ended(_) => {} // Stale event after a restart.
            Message::Memory(snapshot) => {
                self.memory_busy = false;
                self.previous_bytes = snapshot.as_ref().map(|s| s.footprint_bytes);
                self.ui.memory(snapshot.as_ref(), self.unloads);
                self.watch();
            }
            Message::Probe(report) => {
                self.ui.panel().set_probing(false);
                let text = match report {
                    Some(r) if r.passes() => {
                        "Совпали все 8 192 отсчёта. Поток FLAC в MP4 готов к воспроизведению."
                    }
                    Some(r) if r.exact => {
                        "Декодер работает. Поддержку потока FLAC в MP4 подтвердить не удалось."
                    }
                    Some(_) => "Декодер не прошёл тест. Проверьте кодеки системы.",
                    None => "Не удалось запустить проверку декодера.",
                };
                self.ui.panel().set_audio_info(text.into());
            }
            Message::Update(result) => self.release(result),
            Message::UpdateSource(input) => self.set_update_source(&input),
            Message::Cover(id, path) if self.cover_id == id => {
                if let Ok(image) = slint::Image::load_from_path(&path) {
                    self.ui.studio.set_track_art(image.clone());
                    self.ui.mini.set_cover(image);
                    self.cover = url::Url::from_file_path(path).ok().map(String::from);
                    self.publish_media();
                }
            }
            Message::Cover(..) => {}
        }
        if let Some(player) = &mut self.local {
            player.sync(
                self.music.queue(),
                self.music.queue_revision,
                self.music.mix(self.config.crossfade),
            );
        }
        self.sync_audio();
        self.ui
            .studio
            .set_pending(self.pending_track.is_some() && self.requested_at.is_some());
        if self.quit || !self.can_notify(&self.playback) {
            self.artwork.cancel_notification();
        }
        !self.quit
    }

    fn local_changes(&mut self) {
        if let Some(message) = self.local.as_ref().and_then(LocalPlayer::error) {
            self.issue(message);
        }
        while let Some((track, queue, skipped)) =
            self.local.as_mut().and_then(LocalPlayer::transition)
        {
            self.music.transitioned(track, queue);
            if let Some(player) = &self.local {
                self.apply_playback(player.snapshot());
            }
            if skipped {
                self.issue("Пропущен недоступный трек.");
            }
        }
    }

    fn local_progress(&mut self) {
        let Some(player) = &self.local else { return };
        if !player.finished() {
            if self.playback.state == Transport::Playing && self.playback.duration > 0 {
                self.ui.progress(player.position(), self.playback.duration);
            }
            return;
        }
        // The source is now drained. Deliver any boundary notification that
        // raced this timer before deciding what should follow the last file.
        self.local_changes();
        let Some(player) = self.local.take() else {
            return;
        };
        let mut info = player.snapshot();
        info.seekable = false;
        if info.duration.saturating_sub(info.position) < 100 {
            info.position = info.duration;
        }
        info.ended = true;
        drop(player);
        self.apply_playback(info);
        if !self.auto_next() {
            self.ui.running(self.session.is_some());
        }
    }

    fn auto_next(&mut self) -> bool {
        let (next, skipped) = self.music.auto_next();
        if skipped {
            self.issue("Пропущен недоступный трек.");
        }
        if let Some(track) = next {
            let intro = self
                .audio_sent
                .filter(|(_, _, p)| track.local.is_none() && p.next == track.id)
                .map_or(0, |(_, _, p)| p.fade_ms);
            self.play_transition(track, intro);
            true
        } else {
            false
        }
    }

    fn recover_output(&mut self, now: Instant) {
        let Some(player) = self.local.take() else {
            return;
        };
        let mut last = player.snapshot();
        drop(player);
        if let Some(track) = self.music.playing.clone()
            && self
                .output_retry
                .is_none_or(|time| now.saturating_duration_since(time) > Duration::from_secs(30))
        {
            self.output_retry = Some(now);
            self.play_track(track);
            if self.local.is_some() {
                self.control(Control::Seek(last.position));
                return;
            }
        }
        last.state = Transport::Paused;
        last.seekable = false;
        self.ui.running(self.session.is_some());
        self.apply_playback(last);
        self.issue("Устройство вывода недоступно. Подключите его и нажмите «Слушать».");
    }

    fn active(&self, id: u64) -> bool {
        self.session.as_ref().is_some_and(|p| p.generation() == id)
    }

    fn browser_engine(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.browser())
    }

    fn save(&mut self) {
        self.ui.settings(&self.config);
        if self.profile.save(&self.config).is_err() {
            self.issue("Не удалось сохранить настройки Riff.");
        }
    }

    fn issue(&mut self, text: &str) {
        self.notice(text, "");
    }

    fn notice(&mut self, text: &str, action: &str) {
        let duration = if !action.is_empty() || text.chars().count() > 50 {
            6
        } else {
            3
        };
        self.ui.studio.set_status_action(action.into());
        self.ui.studio.set_status(text.into());
        if self.ui.mini.window().is_visible() {
            self.ui.mini.set_status(text.into());
        }
        self.issue_until = Some(Instant::now() + Duration::from_secs(duration));
    }

    fn command(&self, message: Command) -> bool {
        self.session.as_ref().is_some_and(|p| p.send(message))
    }

    fn audio_options(&self) -> AudioOptions {
        let mut options = AudioOptions {
            quality: self.config.preferred,
            quality_request: self.quality_request,
            ..Default::default()
        };
        let Some(track) = self
            .pending_track
            .as_ref()
            .or(self.music.playing.as_ref())
            .filter(|t| t.local.is_none() && !self.service_view && self.local.is_none())
        else {
            return options;
        };
        options.current = track.id;
        options.intro_ms = self.intro_ms;
        options.start_volume = self
            .pending_track
            .as_ref()
            .map(|_| (self.ui.studio.get_volume() * 100.0).round() as u8);
        if let Some((_, rev, last)) = self.audio_sent
            && rev == self.music.queue_revision
            && track.id == last.current
        {
            options.next = last.next;
            options.fade_ms = last.fade_ms;
            options.album = last.album;
        } else if let Some(next) = self.music.queue().clone().step_playable(true, true)
            && next.local.is_none()
            && next.id != track.id
        {
            options.next = next.id;
            if track.album_id == next.album_id && !self.music.queue().shuffle {
                options.album = track.album_id;
            }
            options.fade_ms = self.music.mix(self.config.crossfade).web_fade(track, next);
        }
        if options.album != 0 {
            options.title_key = AudioOptions::title_key(&track.title);
        }
        options
    }

    fn sync_audio(&mut self) {
        if self.session.is_none() {
            self.audio_sent = None;
            return;
        }
        if !self.ready {
            return;
        }
        let options = self.audio_options();
        let pair = (self.generation, self.music.queue_revision, options);
        if self.audio_sent != Some(pair) && self.command(Command::Audio(options)) {
            self.audio_sent = Some(pair);
        }
    }

    fn open_player(&mut self, login: bool) {
        if self.browser_engine() {
            if self.ready {
                self.command(Command::Show);
            } else {
                self.ui.page(0);
            }
            return;
        }
        self.ui.panel().set_link_info("".into());
        if self.session.is_some() {
            if self.hibernating || self.command(Command::Show) {
                self.full_visible = true;
                self.ui.hide();
                self.watch();
            }
            return;
        }
        self.launch(login, false);
    }

    fn launch(&mut self, login: bool, hidden: bool) {
        self.generation = self.generation.wrapping_add(1);
        let launch = Launch {
            geometry: self.config.geometry,
            login,
            economy: self.config.economy,
            hidden,
            resume: self.resume.clone(),
            quality: self.config.effective_quality(),
            audio: self.audio_options(),
            theme: self.config.theme,
        };
        match Session::spawn(&launch, self.generation, self.tx.clone(), false) {
            Ok(session) => {
                self.session = Some(session);
                self.audio_sent = Some((self.generation, self.music.queue_revision, launch.audio));
                self.ui.panel().set_loading(true);
                self.full_visible = !hidden;
                self.player_page = false;
                self.ready = false;
                self.hibernating = false;
                self.unload_requested = None;
                self.last_sample = None;
                self.startup = Instant::now();
                self.next_memory = self.startup + Duration::from_secs(5);
                self.watch();
            }
            Err(_) => {
                self.player_failed(
                    "Не удалось запустить riff-player. Проверьте комплектность установки.",
                );
            }
        }
    }

    fn hide_player(&mut self) {
        if !self.browser_engine() && self.command(Command::Hide) {
            self.full_visible = false;
            self.watch();
        }
    }

    fn show(&mut self) {
        if self.ui.prompt.is_some() {
            present(self.ui.studio.window());
        } else if self.full_visible {
            self.open_player(false);
        } else if self.ui.studio.window().is_visible() {
            present(self.ui.studio.window());
        } else if !self.service_view {
            self.studio();
        } else if self.session.is_some() || self.hibernating {
            self.open_player(false);
        } else {
            self.ui.page(0);
        }
    }

    fn mini(&mut self) {
        if !self.service_view {
            if self.ui.mini.window().is_visible() {
                self.studio();
            } else {
                self.hide_player();
                self.ui.show_mini();
                self.watch();
            }
            return;
        }
        if self.session.is_some() && !self.player_page {
            self.open_player(true);
            return;
        }
        if self.session.is_none() {
            if self.hibernating {
                self.launch(false, true);
                if self.session.is_some() {
                    self.ui.show_mini();
                }
            } else {
                self.open_player(!self.config.returning);
            }
            return;
        }
        if self.ui.mini.window().is_visible() {
            self.open_player(false);
        } else {
            self.hide_player();
            self.ui.show_mini();
            self.watch();
        }
    }

    fn close(&mut self) {
        if self.config.minimize_on_close && self.ui.tray.is_some() {
            self.ui.hide();
            self.hide_player();
        } else {
            self.quit = true;
        }
    }

    fn action(&mut self, action: &str) {
        match action {
            "exit" => self.quit = true,
            "clear" => {
                self.issue_until = None;
                self.ui.studio.set_status("".into());
                self.ui.mini.set_status("".into());
                self.ui.studio.set_status_action("".into());
            }
            "dismiss" if self.ui.prompt.is_some() => self.answer("cancel"),
            "dismiss" if self.ui.studio.get_modal() > 0 => self.ui.studio.invoke_dismiss(),
            "dismiss" if self.ui.panel().get_account_open() || self.ui.panel().get_page() > 0 => {
                self.action("close")
            }
            "dismiss" if self.ui.studio.get_search_active() => {
                self.ui.cancel_search();
                self.ui.studio.set_query("".into());
                let effect = self.music.receive(Input::Query(String::new()));
                self.effect(effect);
            }
            "dismiss" => self.action("clear"),
            "focus-search" if !self.ui.studio.get_overlay_open() => {
                self.studio();
                self.ui.studio.invoke_focus_search();
            }
            "volume-up" | "volume-down" => {
                let current = (self.ui.studio.get_volume() * 100.0).round() as u8;
                self.volume(if action == "volume-up" {
                    current.saturating_add(5).min(100)
                } else {
                    current.saturating_sub(5)
                });
            }
            "seek-forward" | "seek-back" if self.playback.seekable => {
                let position = if action == "seek-forward" {
                    self.playback
                        .position
                        .saturating_add(5000)
                        .min(self.playback.duration)
                } else {
                    self.playback.position.saturating_sub(5000)
                };
                self.control(Control::Seek(position));
            }
            "back-page" if self.ui.panel().get_page() > 0 => self.action("back"),
            "forward-page" if self.ui.panel().get_page() > 0 => {}
            "studio-close" => self.close(),
            "home" | "favorites" | "history" | "open-dj" | "profile-lists" | "queue"
            | "pick-files" | "empty" | "back-page" | "forward-page" | "hero" | "hero-like"
            | "hero-back" | "hero-forward" | "delete" | "repeat" | "shuffle" | "current-row"
            | "smart" | "order" | "random" | "dj" | "dj-again" => {
                let mode = matches!(action, "repeat" | "shuffle" | "smart" | "order" | "random");
                if !mode {
                    self.ui.cancel_search();
                    self.ui.panel().set_page(-1);
                }
                let effect = self.music.action(action);
                self.effect(effect);
                if mode || matches!(action, "dj" | "dj-again") {
                    self.publish_media();
                }
            }
            "account" => self.account(),
            "mute" => {
                let value = if self.ui.studio.get_volume() > 0.0 {
                    0
                } else {
                    self.last_volume.max(1)
                };
                self.volume(value);
            }
            "open" if self.ui.mini.window().is_visible() && !self.service_view => self.studio(),
            "open" | "login" => {
                if self.browser_engine() {
                    self.unlink();
                }
                self.login_pending = true;
                self.open_player(!self.config.returning);
            }
            "show" => self.show(),
            "close" | "back" if !self.service_view => {
                if self.ui.panel().get_account_open() {
                    self.ui.panel().set_account_open(false);
                    if self.session.is_none() {
                        self.login_pending = false;
                        self.pending_track = None;
                        self.ui.panel().set_link_info("".into());
                    }
                    if self.ui.panel().get_page() > 0 {
                        return;
                    }
                }
                self.ui.panel().set_page(-1);
                self.ui.cancel_search();
                if !self.ui.mini.window().is_visible() {
                    self.studio();
                }
            }
            "close" if self.session.is_some() => {
                self.ui.panel().set_account_open(false);
                self.ui.panel().set_page(-1);
                if !self.full_visible && !self.ui.mini.window().is_visible() {
                    self.show();
                }
            }
            "close" => self.close(),
            "settings" => self.preferences(1),
            "appearance" => self.preferences(4),
            "shortcuts" => self.preferences(5),
            "sound" => {
                self.action("clear");
                self.preferences(2);
            }
            "about" => {
                self.preferences(3);
                self.measure();
            }
            "back" => {
                if self.session.is_some() {
                    self.open_player(false);
                } else {
                    self.ui.page(0);
                }
            }
            "browser" => self.browser_login(),
            "confirm-login" => {
                if self.browser_engine()
                    && self.login_pending
                    && self.ui.panel().get_signing_in()
                    && self.command(Command::ConfirmLogin)
                {
                    self.ui.panel().set_signing_in(false);
                    self.ui.panel().set_link_info(
                        "Закрываем окно входа. Если браузер ждёт подтверждения, закройте окно вручную.".into(),
                    );
                }
            }
            "unlink" => {
                let pending = self.login_pending;
                self.unlink();
                if !pending && self.config.browser_session {
                    self.config.browser_session = false;
                    self.save();
                }
            }
            "mini" => self.mini(),
            "mini-close" => {
                if !self.service_view {
                    self.studio();
                } else if self.ui.tray.is_some() && self.config.minimize_on_close {
                    self.ui.hide();
                    self.watch();
                } else {
                    self.open_player(false);
                }
            }
            // The browser may not have sent a fresh snapshot after the last
            // click. Let the active engine toggle its actual playback state.
            "play" => self.control(Control::Toggle),
            "prev" => self.control(Control::Previous),
            "next" => self.control(Control::Next),
            "like" if self.music.playing.is_some() => {
                let effect = self.music.action("like");
                self.effect(effect);
                self.ui.mini.set_favorite(self.ui.studio.get_favorite());
            }
            "like" => self.control(Control::Favorite),
            "lyrics" if self.local.is_some() => self.issue("Тексты доступны для треков Deezer."),
            "lyrics" => {
                self.open_player(false);
                self.control(Control::Lyrics);
            }
            // The decoder test has its own ephemeral process, no profile
            // and no sound output. It does not replace the music session.
            "probe" if !self.ui.panel().get_probing() => {
                self.ui.panel().set_probing(true);
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(Message::Probe(engine::probe_flac().ok()));
                });
            }
            "cancel-prompt" => self.answer("cancel"),
            "source" if updates::REPOSITORY.is_none() && !self.updater.busy => {
                self.ui.studio.invoke_edit_repository();
            }
            "check" if updates::repository(&self.config).is_some() => {
                self.action("clear");
                if let Some(update) = self.pending_update.take() {
                    self.ask(Prompt::Release(update));
                } else {
                    self.updater.check(true, &self.tx, &self.config);
                    self.ui.panel().set_checking(self.updater.busy);
                }
            }
            _ => self.change_setting(action),
        }
    }

    fn change_setting(&mut self, action: &str) {
        match action {
            "start-queue" | "start-hidden" | "start-home" => {
                self.config.start_queue = action == "start-queue";
                self.config.start_hidden = action == "start-hidden";
            }
            "graphite" | "covers" | "spotify" => {
                self.config.theme = match action {
                    "covers" => riff_protocol::Theme::Covers,
                    "spotify" => riff_protocol::Theme::Spotify,
                    _ => riff_protocol::Theme::Graphite,
                };
                self.command(Command::Theme(self.config.theme));
            }
            "pin" => self.config.pin_mini = !self.config.pin_mini,
            "motion" => self.config.reduced_motion = !self.config.reduced_motion,
            "to-tray" => self.config.minimize_on_close = !self.config.minimize_on_close,
            "economy" => {
                self.config.economy = !self.config.economy;
                self.command(Command::Economy(self.config.economy));
                self.watch();
            }
            "keys" => {
                let on = !self.config.shortcuts;
                if self.shortcuts.enable(on) {
                    self.config.shortcuts = on;
                } else {
                    self.issue("Не удалось назначить клавиши. Возможно, сочетание уже занято.");
                }
            }
            "notify" => self.config.notifications = !self.config.notifications,
            "recommendations" => {
                self.config.recommendations = !self.config.recommendations;
                self.music.recommendations(self.config.recommendations);
            }
            "gapless" | "fade" | "fade-less" | "fade-more" => {
                self.config.crossfade = match action {
                    "gapless" => 0,
                    "fade" if self.config.crossfade == 0 => 5,
                    "fade-less" => self.config.crossfade.saturating_sub(1),
                    "fade-more" => self.config.crossfade.saturating_add(1).min(12),
                    _ => return,
                };
                self.music.queue_revision = self.music.queue_revision.wrapping_add(1);
            }
            "updates" => self.config.check_updates = !self.config.check_updates,
            "stream-service" | "stream-standard" | "stream-high" | "stream-flac" => {
                self.quality_request = self.quality_request.wrapping_add(1);
                self.config.preferred = match action {
                    "stream-standard" => StreamQuality::Standard,
                    "stream-high" => StreamQuality::High,
                    "stream-flac" => StreamQuality::Flac,
                    _ => StreamQuality::Service,
                };
                self.guard = SourceGuard::default();
                self.ui.quality_status(ChoiceStatus::Idle);
                self.command(Command::Quality(self.config.effective_quality()));
            }
            "strict" | "known" | "observe" => {
                self.guard = SourceGuard::default();
                self.config.quality = match action {
                    "strict" => QualityRule::Strict,
                    "known" => QualityRule::Known,
                    _ => QualityRule::Observe,
                };
                self.command(Command::Quality(self.config.effective_quality()));
            }
            _ => return,
        }
        self.save();
    }

    fn control(&mut self, control: Control) {
        let control = if self.pending_track.is_some() && control == Control::Toggle {
            Control::Pause
        } else {
            control
        };
        if matches!(
            control,
            Control::Pause | Control::Toggle | Control::Next | Control::Previous
        ) {
            self.music.cancel_pick();
        }
        if control == Control::Pause && self.pending_track.take().is_some() {
            self.requested_at = None;
            self.action("clear");
            self.command(Command::Control(Control::Pause));
            return;
        }
        if !self.service_view {
            if matches!(control, Control::Next | Control::Previous) && self.music.has_queue() {
                if let Some(track) = self.music.step(control == Control::Next, false) {
                    self.play_track(track);
                } else {
                    self.issue("Других треков в очереди нет.");
                }
                return;
            }
            if let Some(player) = &self.local {
                player.handle(control);
                self.apply_playback(player.snapshot());
                return;
            }
            if matches!(control, Control::Play | Control::Toggle)
                && !self.hibernating
                && (self.session.is_none()
                    || self.playback.title.is_empty()
                    || self.music.has_queue()
                        && (self.playback.ended
                            || self.music.playing.is_none()
                                && self.playback.state != Transport::Playing)
                    || self.ui.studio.get_local())
            {
                let effect = self.music.first();
                self.effect(effect);
                return;
            }
        }
        let play = matches!(control, Control::Play | Control::Toggle);
        if play && (self.hibernating || self.unload_requested.is_some()) {
            self.pending_resume = Resume::new(&self.playback, Instant::now());
        } else if matches!(
            control,
            Control::Next | Control::Previous | Control::Pause | Control::Seek(_)
        ) {
            self.pending_resume = None;
        }
        if self.session.is_some() {
            if !self.player_page && play {
                self.open_player(true);
            } else if !self.hibernating {
                self.command(Command::Control(control));
            }
        } else if play {
            let hidden = self.pending_resume.is_some() && self.ui.tray.is_some();
            if self.config.browser_session {
                self.browser_login();
            } else {
                self.launch(!self.config.returning, hidden);
            }
        }
    }

    fn player_event(&mut self, event: Event) {
        match event {
            Event::SigningIn => {
                self.ui.panel().set_signing_in(true);
                self.ui.panel().set_link_info(
                    "Войдите на сайте Deezer и выберите профиль. Затем нажмите «Я вошёл» или закройте окно входа.".into(),
                );
            }
            Event::CheckingAccount => {
                self.ui.panel().set_signing_in(false);
                self.ui
                    .panel()
                    .set_link_info("Проверяем вход в Deezer…".into());
            }
            Event::ChooseProfile => {
                self.login_pending = true;
                self.ui.panel().set_linked(false);
                self.ui.panel().set_linking(true);
                self.ui
                    .panel()
                    .set_link_info("Выберите свой профиль Family в окне Deezer.".into());
            }
            Event::BrowserFailed(problem) => self.browser_failed(problem),
            Event::Ready if self.browser_engine() => {
                self.ready = true;
                self.player_page = true;
                self.ui.panel().set_link_ready(true);
                self.command(Command::Quality(self.config.effective_quality()));
                self.command(Command::Theme(self.config.theme));
                self.command(Command::Economy(self.config.economy));
            }
            Event::Ready => {
                self.ready = true;
                self.ui.running(true);
                if self.media.is_none() {
                    self.media = desktop::media_controls(self.ui.studio.window(), self.tx.clone());
                }
                if self.full_visible {
                    self.ui.hide();
                }
            }
            Event::Close if self.browser_engine() => {
                self.unlink();
                self.issue("Окно Deezer закрыто. Включите трек, чтобы продолжить.");
            }
            Event::Close if !self.service_view => {
                self.hide_player();
                self.login_pending = false;
                self.pending_track = None;
                self.requested_at = None;
                if !self.player_page {
                    self.disconnect_engine();
                }
                self.studio();
            }
            Event::Close => self.close(),
            Event::Exit => self.quit = true,
            Event::Settings => self.preferences(1),
            Event::Appearance => self.preferences(4),
            Event::Sound => self.preferences(2),
            Event::Mini => self.mini(),
            Event::Browser => {
                if self.ui.prompt.is_none() && self.full_visible && !self.player_page {
                    // The embedded sign-in page can show a popup-blocked
                    // error as soon as it hands the provider over to Riff.
                    self.hide_player();
                }
                self.ask(Prompt::Browser);
            }
            Event::External(raw) => {
                if let Some(url) = riff_protocol::external_link(&raw) {
                    self.ask(Prompt::Link(url));
                }
            }
            Event::Geometry(g) => {
                if self.config.geometry != g.bounded() {
                    self.config.geometry = g.bounded();
                    self.save();
                }
            }
            Event::Page { player, resume } => {
                self.player_page = player;
                self.last_sample = None;
                self.guard = SourceGuard::default();
                self.resume = resume.filter(|s| riff_protocol::is_resume_url(s));
                if !player {
                    self.music.set_profile(None);
                    self.ui.studio.set_connected(false);
                    self.ui.studio.set_account("Войти".into());
                    self.pending_resume = None;
                    if self.local.is_none() {
                        self.music.forget_playing();
                        self.apply_playback(Playback::default());
                    }
                    if !self.full_visible && self.login_pending {
                        self.open_player(true);
                    }
                }
                if !player && self.config.returning {
                    self.config.returning = false;
                    self.save();
                }
                self.watch();
            }
            Event::Snapshot(mut info) => {
                if !self.player_page {
                    return;
                }
                let now = Instant::now();
                let status =
                    if info.signed_in == Some(true) && info.preferred == self.config.preferred {
                        info.quality_status
                    } else {
                        ChoiceStatus::Idle
                    };
                self.ui.quality_status(status);
                let stale = self.requested_at.is_some()
                    && self
                        .pending_track
                        .as_ref()
                        .is_some_and(|t| info.track_id.is_some_and(|id| id != t.id));
                if !stale
                    && self
                        .guard
                        .pause(now, self.config.effective_quality(), &mut info)
                {
                    self.command(Command::Control(Control::Pause));
                }
                let changed = self.playback.state != info.state;
                self.last_sample = Some(now);
                if !self.service_view && self.service_snapshot(&mut info) {
                    return;
                }
                self.apply_playback(info.sanitized());
                if changed {
                    self.watch();
                }
            }
            Event::AudioResponse(kind) => {
                if self.player_page && !self.ui.studio.get_local() && !self.playback.blocked {
                    self.ui.panel().set_response(
                        format!(
                            "Последний аудиоответ — {}. Возможна предзагрузка.",
                            kind.name()
                        )
                        .into(),
                    );
                }
            }
            Event::Hibernating => {
                self.hibernating = true;
                self.unloads = self.unloads.saturating_add(1);
            }
            Event::Failed => {
                self.hide_player();
                self.ui.panel().set_link_info(
                    "Deezer не загрузился. Проверьте сеть или откройте Deezer в браузере.".into(),
                );
                self.ui.page(0);
            }
            Event::Crashed => {} // The helper exits, then Ended handles the restart once.
        }
    }

    fn can_notify(&self, info: &Playback) -> bool {
        self.config.notifications
            && info.state == Transport::Playing
            && !info.blocked
            && !self.full_visible
            && !self.ui.studio.window().is_visible()
            && !self.ui.mini.window().is_visible()
    }

    fn apply_playback(&mut self, mut info: Playback) {
        if let Some(track) = self.music.playing.as_ref() {
            fill_catalog_metadata(&mut info, track);
        }
        if let Some(volume) = info.volume.filter(|v| *v > 0) {
            self.last_volume = volume;
        }
        if let Some(favorite) = self.music.playing_favorite() {
            info.favorite = Some(favorite);
        }
        let local = self
            .music
            .playing
            .as_ref()
            .and_then(|track| track.local.as_ref())
            .filter(|_| self.local.is_some() || info.ended);
        let changed = !self.playback.same_track(&info) || self.cover_local.as_ref() != local;
        let art_changed = changed || self.playback.cover != info.cover;
        if art_changed {
            self.cover_local = local.cloned();
            self.cover_id = self.cover_id.wrapping_add(1);
            // A higher-resolution copy can arrive with the first playback
            // snapshot. Keep the known cover visible until it is replaced.
            if changed || info.cover.is_none() {
                self.cover = None;
                self.ui.studio.set_track_art(slint::Image::default());
                self.ui.mini.set_cover(slint::Image::default());
            }
            self.artwork.update(
                self.cover_id,
                &info,
                changed && self.can_notify(&info),
                self.cover_local.clone(),
            );
        }
        if info.blocked && (changed || !self.playback.blocked) {
            let reason = match info.format {
                riff_protocol::Format::Unknown => "FLAC не подтверждён".to_owned(),
                format => format!("Получен {}", format.name()),
            };
            self.notice(&format!("{reason} · Пауза"), "sound");
            self.ui
                .panel()
                .set_response(format!("{reason}. Проверьте качество звука в Deezer.").into());
        } else if !info.blocked
            && (changed
                || self.playback.format != info.format
                || self.playback.state != Transport::Playing && info.state == Transport::Playing)
        {
            let description = if let Some(local) = &self.local {
                local.source_description()
            } else if self.ui.studio.get_local() {
                "Файл с этого компьютера."
            } else if info.title.is_empty() {
                "Включите трек для определения формата."
            } else if info.format == riff_protocol::Format::Unknown {
                "Плеер ещё не сообщил формат источника."
            } else if self.browser_engine() {
                "По данным активного источника в браузере."
            } else {
                "По данным встроенного плеера Deezer."
            };
            self.ui.panel().set_response(description.into());
        }
        if let Some(resume) = self.pending_resume.as_mut() {
            match resume.advance(&info, Instant::now()) {
                Step::Wait => {}
                Step::Finish => self.pending_resume = None,
                Step::Play => {
                    self.command(Command::Control(Control::Play));
                }
                Step::Seek(ms) => {
                    self.command(Command::Control(Control::Seek(ms)));
                    self.pending_resume = None;
                }
            }
        }
        if self.playback != info {
            self.ui.playback(&info);
            self.playback = info;
            self.publish_media();
        }
    }

    fn publish_media(&mut self) {
        if let Some(media) = &mut self.media {
            desktop::publish(
                media,
                &self.playback,
                self.cover_id,
                self.cover.as_deref(),
                self.music.queue(),
            );
        }
    }

    fn ended(&mut self) {
        self.ui.quality_status(ChoiceStatus::Idle);
        if self.browser_engine() {
            self.unlink();
            self.issue("Окно Deezer закрылось. Попробуйте открыть его снова.");
            return;
        }
        self.session.take();
        self.ui.running(self.local.is_some());
        self.last_sample = None;
        self.next_memory = Instant::now();
        if self.hibernating {
            if self.full_visible {
                self.open_player(false);
            } else if self.pending_resume.is_some() {
                self.launch(false, true);
            }
            return;
        }
        let was_hidden = !self.full_visible;
        self.full_visible = false;
        if self.local.is_some() {
            // The helper was idle while the local file was playing. Keep its
            // audio device, media session and current window intact.
            self.disconnect_engine();
            if !was_hidden {
                self.studio();
            }
            return;
        }
        self.media.take();
        let now = Instant::now();
        if self.ready
            && self.player_page
            && self
                .last_restart
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(600))
        {
            self.last_restart = Some(now);
            self.launch(false, was_hidden);
        } else {
            self.player_failed("Окно плеера закрылось. Проверьте системный WebView или откройте Deezer в браузере.");
        }
    }

    fn tick(&mut self, now: Instant) {
        if self.retry_save.is_none_or(|retry| now >= retry) {
            if self.music.flush() {
                self.retry_save = None;
            } else {
                if self.retry_save.is_none() {
                    self.issue("Не удалось сохранить медиатеку. Повторим через 15 секунд.");
                }
                self.retry_save = Some(now + Duration::from_secs(15));
            }
        }
        if let Some(player) = &mut self.local {
            if player.stalled(now) {
                self.recover_output(now);
            } else if player.finished() {
                self.local_progress();
            } else {
                let info = player.snapshot();
                self.apply_playback(info);
            }
        }
        if self
            .requested_at
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(22))
        {
            self.requested_at = None;
            self.pending_track = None;
            self.command(Command::Control(Control::Pause));
            self.issue(
                "Deezer не подтвердил запуск. Откройте профиль и проверьте вход и качество звука.",
            );
        }
        if self
            .unload_requested
            .is_some_and(|at| now.saturating_duration_since(at) >= STALE)
        {
            self.unload_requested = None;
        }
        if self.pending_resume.as_ref().is_some_and(|r| r.expired(now)) {
            self.pending_resume = None;
            if !self.full_visible && self.session.is_some() {
                self.open_player(false);
            }
        }
        if self.profile.take_wakeup() {
            self.show();
        }
        if self.issue_until.is_some_and(|t| now >= t) {
            self.action("clear");
        }
        if self.session.is_some()
            && !self.browser_engine()
            && !self.ready
            && now.duration_since(self.startup) > Duration::from_secs(30)
        {
            self.player_failed(
                "Запуск плеера занял слишком много времени. Проверьте системный WebView.",
            );
        }
        self.sleep_timer(now);
        if self.updater.due(
            now,
            self.config.check_updates
                && self.ui.panel().get_updates_enabled()
                && !self.ui.studio.get_overlay_open(),
        ) {
            self.updater.check(false, &self.tx, &self.config);
            self.ui.panel().set_checking(self.updater.busy);
        }
        if now >= self.next_memory
            && (self.session.is_some()
                || (self.ui.panel().get_page() >= 0 && self.ui.studio.window().is_visible())
                    && self.ui.panel().get_page() == 3)
        {
            self.measure();
        }
        if self
            .last_sample
            .is_some_and(|t| now.saturating_duration_since(t) > STALE)
        {
            self.last_sample = None;
            self.watch();
        }
    }

    fn sleep_timer(&mut self, now: Instant) {
        let text = match self.deadline {
            Some(end) if now >= end => {
                self.deadline = None;
                self.control(Control::Pause);
                String::new()
            }
            Some(end) => format!(
                "Осталось {} мин",
                end.duration_since(now).as_secs().div_ceil(60).max(1)
            ),
            None => String::new(),
        };
        if self.ui.panel().get_timer().as_str() != text {
            self.ui.panel().set_timer(text.into());
        }
    }

    fn measure(&mut self) {
        if self.memory_busy {
            return;
        }
        self.memory_busy = true;
        self.next_memory = Instant::now() + MEMORY_PERIOD;
        let tx = self.tx.clone();
        let gpu = self.ui.panel().get_page() == 3
            && (self.ui.panel().get_page() >= 0 && self.ui.studio.window().is_visible());
        std::thread::spawn(move || {
            let snap = player_memory::snapshot(
                std::process::id(),
                &SnapshotOptions {
                    related_pids: &[],
                    gpu,
                },
            )
            .ok();
            let _ = tx.send_blocking(Message::Memory(snap));
        });
    }

    fn watch(&mut self) {
        if self.browser_engine() {
            return;
        }
        let known = self.last_sample.is_some_and(|at| at.elapsed() <= STALE);
        let state = match (known, self.playback.state) {
            (true, Transport::Playing) => player_memory::Playback::Playing,
            (true, Transport::Paused) => player_memory::Playback::Paused,
            _ => player_memory::Playback::Unknown,
        };
        let decision = self.watchdog.tick(&Observation {
            now: self.origin.elapsed(),
            visible: !self.config.economy
                || self.full_visible
                || self.ui.mini.window().is_visible()
                || (self.ui.panel().get_page() >= 0 && self.ui.studio.window().is_visible())
                || self.session.is_none(),
            playback: state,
            sign_in_active: !self.player_page,
            memory_bytes: self.previous_bytes,
        });
        if matches!(decision, MemoryAction::AllowUnload(_)) && self.command(Command::Hibernate) {
            self.unload_requested = Some(Instant::now());
        }
    }

    fn ask(&mut self, prompt: Prompt) {
        if self.ui.prompt.is_none() {
            self.ui.ask(prompt);
        } else if let Prompt::Release(update) = prompt {
            self.pending_update = Some(update);
        }
    }

    fn answer(&mut self, choice: &str) {
        match self.ui.take_prompt() {
            Some(Prompt::Browser) if choice == "accept" => {
                self.browser_login();
            }
            Some(Prompt::Browser)
                if !self.player_page
                    && !self.full_visible
                    && self.session.is_some()
                    && !self.browser_engine() =>
            {
                // Return to a usable Deezer form after cancelling the handoff.
                self.command(Command::Login);
                self.open_player(true);
            }
            Some(Prompt::Link(url)) if choice == "accept" => {
                let _ = open::that_detached(url.as_str());
            }
            Some(Prompt::Release(update)) => {
                #[cfg(feature = "ui-test")]
                if update
                    .release_url
                    .starts_with("https://github.com/riff-test/offline/releases/")
                {
                    return;
                }
                match choice {
                    "skip" => self.config.skip_version = Some(update.version.to_string()),
                    "release" | "accept" => {
                        let target = if choice == "release" {
                            &update.release_url
                        } else {
                            update.installer_url.as_ref().unwrap_or(&update.release_url)
                        };
                        if open::that_detached(target).is_err() {
                            self.ui.page(3);
                            self.issue("Не удалось открыть страницу загрузки.");
                        }
                    }
                    _ => self.config.remind_after = updates::now_secs().saturating_add(6 * 3600),
                }
                self.save();
            }
            _ => {}
        }
        if let Some(update) = &self.pending_update {
            self.notice(&format!("Доступна Riff {}", update.version), "check");
        }
    }

    fn set_update_source(&mut self, input: &str) {
        if updates::REPOSITORY.is_some() || self.updater.busy {
            return;
        }
        let Ok(source) = updates::parse_source(input) else {
            self.ui
                .studio
                .set_form_error("Укажите владельца и репозиторий GitHub.".into());
            return;
        };
        if self.config.update_source != source {
            let mut settings = self.config.clone();
            settings.update_source = source;
            settings.skip_version = None;
            settings.remind_after = 0;
            if self.profile.save(&settings).is_err() {
                self.ui
                    .studio
                    .set_form_error("Не удалось сохранить настройки.".into());
                return;
            }
            self.config = settings;
            self.pending_update = None;
            self.ui.settings(&self.config);
        }
        self.ui.studio.invoke_dismiss();
        if self.config.update_source.is_some() {
            self.action("check");
        }
    }

    fn release(&mut self, result: updates::Response) {
        self.updater.complete(Instant::now(), result.is_ok());
        self.ui.panel().set_checking(false);
        self.pending_update = None;
        let status = match result {
            Ok(Some(update)) if updates::REPOSITORY.is_none() && update.installer_url.is_none() => {
                "В релизе нет установщика Riff для этой системы.".into()
            }
            Ok(Some(update)) => {
                let version = update.version.to_string();
                if updates::should_prompt(
                    self.updater.manual,
                    self.config.check_updates,
                    self.config.skip_version.as_deref(),
                    &version,
                    self.config.remind_after,
                    updates::now_secs(),
                ) {
                    if self.updater.manual {
                        self.ask(Prompt::Release(update));
                    } else {
                        self.pending_update = Some(update);
                        self.notice(&format!("Доступна Riff {version}"), "check");
                    }
                }
                format!("Доступна версия {version}")
            }
            Ok(None) => "Новых стабильных версий нет.".into(),
            Err(player_releases::Error::Forbidden | player_releases::Error::RateLimited) => {
                "GitHub ограничил запросы. Повторим позже.".into()
            }
            Err(_) => "Не удалось проверить версию. Повторим позже.".into(),
        };
        self.ui.panel().set_update_status(status.into());
    }

    pub fn shutdown(&mut self) {
        let _ = self.music.flush();
        self.local.take();
        if let Some(tray) = &self.ui.tray {
            let _ = tray.hide();
        }
        self.ui.hide();
        self.ui.take_prompt();
        self.session.take();
        self.media.take();
    }
}

#[cfg(feature = "ui-test")]
impl Controller {
    fn preview_update(&mut self) {
        use player_releases::{Repo, Version, parse_latest_response};
        self.ui.page(3);
        let current = Version::parse(updates::VERSION).unwrap();
        let next = Version::new(current.major, current.minor + 1, 0);
        let fixture = include_str!("../tests/data/upgrade.json")
            .replace("{version}", &next.to_string())
            .replace("test/riff", "riff-test/offline");
        self.updater.manual = true;
        self.release(parse_latest_response(
            &Repo::parse("riff-test/offline").unwrap(),
            &current,
            200,
            fixture.as_bytes(),
            updates::asset_name(),
        ));
    }

    fn preview_mini(&mut self) {
        self.apply_playback(Playback {
            title: "Тестовый сигнал".into(),
            artist: "Riff".into(),
            state: Transport::Paused,
            format: riff_protocol::Format::Flac,
            position: 91000,
            duration: 217000,
            seekable: true,
            ..Default::default()
        });
        self.ui.show_mini();
    }
}

impl Controller {
    fn studio(&mut self) {
        if self.full_visible {
            self.hide_player();
        }
        let _ = self.ui.mini.hide();
        self.ui.panel().set_account_open(false);
        self.ui.panel().set_page(-1);
        if !self.music.opened() {
            self.music.start(self.config.start_queue);
        }
        present(self.ui.studio.window());
        self.watch();
    }

    fn preferences(&mut self, page: i32) {
        self.action("clear");
        if self.full_visible {
            self.hide_player();
        }
        self.ui.page(page);
    }

    fn account(&mut self) {
        if self.session.is_some() && self.ui.studio.get_connected() && !self.browser_engine() {
            self.open_player(!self.config.returning);
        } else {
            self.ui.page(0);
        }
    }

    fn volume(&mut self, value: u8) {
        if value > 0 {
            self.last_volume = value;
        }
        self.ui.studio.set_volume(f32::from(value) / 100.0);
        self.control(Control::Volume(value));
    }

    fn effect(&mut self, effect: Effect) {
        match effect {
            Effect::None => {}
            Effect::Notice(text) => self.issue(text),
            Effect::Play(track) => self.play_track(track),
            Effect::Resume => self.control(Control::Play),
            Effect::Login => self.account(),
            Effect::Pick => {
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let files = rfd::FileDialog::new()
                        .set_title("Добавить в плейлист")
                        .add_filter("Аудиофайлы", &["flac", "FLAC"])
                        .pick_files();
                    let message = match files {
                        Some(paths) => Message::Music(Input::Imported(local::import(paths))),
                        None => Message::PickerClosed,
                    };
                    let _ = tx.send_blocking(message);
                });
            }
        }
    }

    fn play_track(&mut self, track: Track) {
        self.play_transition(track, 0);
    }

    fn play_transition(&mut self, track: Track, intro_ms: u16) {
        self.intro_ms = intro_ms;
        self.pending_resume = None;
        self.pending_track = None;
        self.requested_at = None;
        if track.local.is_some() {
            if self.session.is_some() {
                self.command(Command::Control(Control::Pause));
            }
            if let Some(player) = &mut self.local
                && player
                    .select(
                        &track,
                        self.music.queue(),
                        self.music.queue_revision,
                        self.music.mix(self.config.crossfade),
                    )
                    .unwrap_or(false)
            {
                let info = player.snapshot();
                self.music.mark_playing(track);
                self.apply_playback(info);
                return;
            }
            self.local.take();
            match LocalPlayer::start(
                &track,
                (self.ui.studio.get_volume() * 100.0).round() as u8,
                self.tx.clone(),
                self.music.queue(),
                self.music.queue_revision,
                self.music.mix(self.config.crossfade),
            ) {
                Ok(player) => {
                    if self.media.is_none() {
                        self.media =
                            desktop::media_controls(self.ui.studio.window(), self.tx.clone());
                    }
                    let mut info = player.snapshot();
                    self.local = Some(player);
                    self.ui.running(true);
                    self.music.mark_playing(track);
                    info.favorite = Some(self.ui.studio.get_favorite());
                    self.apply_playback(info);
                }
                Err(_) => {
                    self.music.forget_playing();
                    self.ui.running(self.session.is_some());
                    self.apply_playback(Playback::default());
                    self.issue("Не удалось открыть трек. Проверьте файл и устройство вывода.")
                }
            }
            return;
        }
        if !track.readable || track.id == 0 {
            self.issue("Этот трек недоступен.");
            return;
        }
        if self.local.take().is_some() {
            self.music.forget_playing();
            self.ui.running(self.session.is_some());
            self.apply_playback(Playback::default());
        }
        self.pending_track = Some(track);
        if self.session.is_some() && self.ui.studio.get_connected() && self.player_page {
            self.request_track();
        } else {
            self.login_pending = true;
            if self.session.is_some() {
                self.open_player(true);
            } else if self.config.browser_session {
                self.browser_login();
            } else if self.config.returning {
                self.launch(false, true);
                self.issue("Проверяем сессию Deezer…");
            } else {
                self.ui.page(0);
            }
        }
    }

    fn request_track(&mut self) {
        self.sync_audio();
        if let Some(track) = &self.pending_track {
            let id = track.id;
            if self.command(Command::Track(id)) {
                let mut pending = Playback {
                    track_id: Some(id),
                    state: Transport::Paused,
                    ..Default::default()
                };
                fill_catalog_metadata(&mut pending, track);
                self.requested_at = Some(Instant::now());
                self.guard = SourceGuard::default();
                self.music.forget_playing();
                self.apply_playback(pending);
            } else {
                self.pending_track = None;
                self.issue("Плеер Deezer не ответил. Выберите трек ещё раз.");
            }
        }
    }

    fn service_snapshot(&mut self, info: &mut Playback) -> bool {
        if let Some(local) = &self.local
            && info.state == Transport::Playing
        {
            if local.snapshot().state == Transport::Playing
                || self.login_pending
                || info.signed_in != Some(true)
            {
                self.command(Command::Control(Control::Pause));
            } else {
                // A manual selection in the signed-in player can take over
                // from a paused local album.
                self.local.take();
                self.music.forget_playing();
            }
        }
        if let Some(true) = info.signed_in {
            self.ui.studio.set_connected(true);
            self.ui.studio.set_account("Профиль".into());
            if self.browser_engine()
                && (self.login_pending || self.music.profile != info.profile_id)
            {
                let profile = info
                    .profile_id
                    .map_or_else(String::new, |id| format!("Профиль №{id}. "));
                self.ui.panel().set_link_info(
                    format!(
                        "{profile}Для смены профиля Family или выхода из аккаунта откройте Deezer."
                    )
                    .into(),
                );
            }
            self.music.set_profile(info.profile_id);
            let browser = self.browser_engine();
            if self.config.browser_session != browser || !browser && !self.config.returning {
                self.config.browser_session = browser;
                if !browser {
                    self.config.returning = true;
                }
                self.save();
            }
            if self.login_pending {
                self.login_pending = false;
                if self.browser_engine() {
                    if self.media.is_none() {
                        self.media =
                            desktop::media_controls(self.ui.studio.window(), self.tx.clone());
                    }
                    self.ui.panel().set_linking(false);
                    self.ui.panel().set_linked(true);
                    self.ui.running(true);
                    self.ui.panel().set_account_open(false);
                    if self.ui.panel().get_page() > 0 {
                        present(self.ui.studio.window());
                    } else {
                        self.studio();
                    }
                } else {
                    self.studio();
                }
                if self.pending_track.is_some() {
                    self.request_track();
                } else {
                    self.issue("Вход в Deezer выполнен.");
                }
            }
        } else if info.signed_in == Some(false) && self.ui.studio.get_connected() {
            self.ui.studio.set_connected(false);
            self.ui.studio.set_account("Войти".into());
            self.ui.panel().set_linked(false);
            self.ui.panel().set_linking(false);
            self.ui.panel().set_link_info("".into());
            self.login_pending = false;
            if self.config.returning || self.config.browser_session {
                self.config.returning = false;
                self.config.browser_session = false;
                self.save();
            }
            self.pending_track = None;
            self.requested_at = None;
            self.pending_resume = None;
            self.music.set_profile(None);
            if self.local.is_none() {
                self.music.forget_playing();
                self.apply_playback(Playback::default());
            }
            return true;
        } else if info.signed_in == Some(false) && self.login_pending && !self.full_visible {
            self.command(Command::Login);
            self.open_player(true);
            return true;
        }
        if self.browser_engine() && self.login_pending {
            return true;
        }
        if self.local.is_some() {
            return true;
        }
        if let Some(track) = self.pending_track.as_ref() {
            let matches = matches_track(track, info);
            if matches
                && info.state == Transport::Playing
                && !info.blocked
                && !info.ended
                && SourceGuard::accepted(self.config.effective_quality(), info.format)
            {
                let t = self.pending_track.take().unwrap();
                self.music.mark_playing(t);
                self.requested_at = None;
                self.action("clear");
                let volume = (self.ui.studio.get_volume() * 100.0).round() as u8;
                if self.command(Command::Control(Control::Volume(volume))) {
                    info.volume = Some(volume);
                }
            } else if info.blocked && (matches || info.track_id.is_none()) {
                self.pending_track = None;
                self.requested_at = None;
            } else {
                // The old document and the new player's empty first frame can
                // both arrive here. Neither should reset volume or selection.
                return true;
            }
        }
        // Native continuation is possible when Deezer has already prepared
        // exactly our next song. Advance the queue without a second Play.
        if info.signed_in.is_none() && info.handoff_from.is_some() {
            // A transient Family chooser must neither advance nor detach
            // the queue before the player confirms the active profile.
            return true;
        }
        if let Some((generation, revision, plan)) = self.audio_sent
            && generation == self.generation
            && revision == self.music.queue_revision
            && self
                .music
                .playing
                .as_ref()
                .is_some_and(|t| t.local.is_none() && t.id == plan.current)
            && confirmed_handoff(plan, info)
        {
            if !info.blocked && !SourceGuard::accepted(self.config.effective_quality(), info.format)
            {
                return true;
            }
            if let Some(t) = self.music.adopt_next(plan.next) {
                self.intro_ms = plan.fade_ms;
                if info.blocked {
                    self.music.forget_playing();
                } else {
                    self.music.mark_playing(t);
                }
            }
        }
        if info.ended
            && !self.playback.ended
            && self
                .music
                .playing
                .as_ref()
                .is_some_and(|track| track.local.is_none())
        {
            // The service may already have started (or blocked) another
            // song. A latched end still belongs to the Riff selection.
            self.command(Command::Control(Control::Pause));
            let mut last = self.playback.clone();
            last.ended = true;
            last.state = Transport::Paused;
            last.position = last.duration;
            last.seekable = false;
            self.apply_playback(last);
            self.auto_next();
            return true;
        }
        // A user can also choose a track in the browser. Do not let a stale
        // Riff selection own that track's heart button or advance its queue.
        if let Some(track) = &self.music.playing {
            if track.local.is_some() && info.state != Transport::Playing {
                return true;
            }
            if (info.track_id.is_some() || !info.title.is_empty()) && !matches_track(track, info) {
                self.music.forget_playing();
            }
        }
        false
    }

    fn browser_login(&mut self) {
        if self.browser_engine() {
            self.open_player(true);
            return;
        }
        let restore = self.config.browser_session;
        let launch = Launch {
            geometry: self.config.geometry,
            login: !restore,
            economy: self.config.economy,
            hidden: true,
            resume: None,
            quality: self.config.effective_quality(),
            audio: self.audio_options(),
            theme: self.config.theme,
        };
        self.generation = self.generation.wrapping_add(1);
        let Ok(browser) = Session::spawn(&launch, self.generation, self.tx.clone(), true) else {
            self.player_failed("Не удалось запустить плеер. Проверьте установку Riff.");
            return;
        };
        self.service_view = false;
        if self.local.is_none() {
            self.music.forget_playing();
            self.ui.running(false);
            self.apply_playback(Playback::default());
        }
        self.session = Some(browser);
        self.audio_sent = None;
        self.ui.studio.set_connected(false);
        self.ui.studio.set_account("Вход…".into());
        self.music.set_profile(None);
        self.login_pending = true;
        self.hibernating = false;
        self.ready = false;
        self.player_page = false;
        self.full_visible = false;
        self.requested_at = None;
        self.last_sample = None;
        self.pending_resume = None;
        self.ui.panel().set_loading(false);
        self.ui.panel().set_linked(false);
        self.ui.panel().set_link_ready(false);
        self.ui.panel().set_signing_in(false);
        self.ui.panel().set_linking(true);
        self.ui.panel().set_link_info(
            if restore {
                "Проверяем вход в Deezer…"
            } else {
                "Открываем окно входа…"
            }
            .into(),
        );
        if !restore || self.pending_track.is_none() {
            self.ui.panel().set_account_open(true);
        } else {
            self.issue("Подключаем Deezer…");
        }
    }

    fn browser_failed(&mut self, problem: BrowserFailure) {
        let resume = self.config.browser_session && self.login_pending;
        if problem == BrowserFailure::SignedOut {
            self.config.browser_session = false;
            self.save();
            if resume {
                // A stored session has expired. Keep the requested song and
                // offer the normal browser sign-in once, without a retry loop.
                self.session.take();
                self.browser_login();
                return;
            }
        }
        self.player_failed(match problem {
            BrowserFailure::Missing => {
                "Для входа через Google нужен Chrome, Edge или Chromium. Можно войти по почте."
            }
            BrowserFailure::Busy => "Закройте предыдущее окно входа Deezer и повторите попытку.",
            BrowserFailure::SignedOut => {
                "Deezer не подтвердил вход. Войдите и дождитесь появления своего профиля."
            }
            BrowserFailure::PageUnavailable => {
                "Не удалось загрузить Deezer. Проверьте подключение и повторите попытку."
            }
            BrowserFailure::Unavailable => {
                "Не удалось открыть плеер. Обновите Chrome или Edge либо войдите по почте."
            }
            BrowserFailure::TimedOut => {
                "Deezer не ответил. Проверьте подключение и повторите вход."
            }
        });
    }

    fn unlink(&mut self) {
        if !self.browser_engine() {
            return;
        }
        self.disconnect_engine();
        self.ui.panel().set_account_open(false);
    }

    fn player_failed(&mut self, reason: &str) {
        self.disconnect_engine();
        if self.local.is_some() {
            self.issue(reason);
        } else {
            self.ui.panel().set_link_info(reason.into());
            self.ui.page(0);
        }
    }

    fn disconnect_engine(&mut self) {
        self.ui.quality_status(ChoiceStatus::Idle);
        self.session.take();
        self.player_page = false;
        self.full_visible = false;
        self.login_pending = false;
        self.ready = false;
        self.requested_at = None;
        self.pending_track = None;
        self.pending_resume = None;
        self.hibernating = false;
        self.unload_requested = None;
        self.last_sample = None;
        self.music.set_profile(None);
        self.ui.panel().set_linked(false);
        self.ui.panel().set_linking(false);
        self.ui.panel().set_link_ready(false);
        self.ui.panel().set_signing_in(false);
        self.ui.panel().set_link_info("".into());
        self.ui.studio.set_account("Войти".into());
        self.ui.studio.set_connected(false);
        self.ui.running(self.local.is_some());
        if self.local.is_none() {
            self.music.forget_playing();
            self.apply_playback(Playback::default());
            self.media.take();
        }
    }
}

fn confirmed_handoff(plan: AudioOptions, info: &Playback) -> bool {
    plan.current > 0
        && plan.next > 0
        && plan.current != plan.next
        && info.handoff_from == Some(plan.current)
        && info.track_id == Some(plan.next)
        && info.signed_in == Some(true)
        && !info.ended
        && (matches!(info.state, Transport::Playing | Transport::Paused) || info.blocked)
}

fn matches_track(track: &Track, info: &Playback) -> bool {
    if let Some(id) = info.track_id {
        return track.id == id;
    }
    !info.title.is_empty()
        && track.title.to_lowercase() == info.title.to_lowercase()
        && track.artist.to_lowercase() == info.artist.to_lowercase()
}

// Fill in only the public metadata of the exact catalogue selection.
// The site may update its media session a few seconds after playback starts.
fn fill_catalog_metadata(info: &mut Playback, track: &Track) {
    if track.local.is_some() || track.id == 0 || !matches_track(track, info) {
        return;
    }
    if info.title.is_empty() {
        info.title.clone_from(&track.title);
    }
    if info.artist.is_empty() {
        info.artist.clone_from(&track.artist);
    }
    if info.album.is_empty() {
        info.album.clone_from(&track.album);
    }
    if info.cover.is_none() && riff_protocol::is_cover_url(&track.cover) {
        info.cover = Some(track.cover.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_song_and_late_snapshots_use_the_selected_catalog_cover() {
        let track = Track {
            id: 8,
            title: "Test".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            cover: "https://cdn-images.dzcdn.net/images/cover/ab/250x250.jpg".into(),
            ..Default::default()
        };
        let mut info = Playback {
            track_id: Some(8),
            ..Default::default()
        };
        fill_catalog_metadata(&mut info, &track);
        assert_eq!(info.cover.as_deref(), Some(track.cover.as_str()));
        assert_eq!(info.title, track.title);
        assert_eq!(info.artist, track.artist);
        assert_eq!(info.album, track.album);
        assert_eq!(info.state, Transport::Unknown);
        info.track_id = None;
        info.cover = None;
        fill_catalog_metadata(&mut info, &track);
        assert_eq!(info.cover.as_deref(), Some(track.cover.as_str()));
        let better = "https://cdn-images.dzcdn.net/images/cover/ab/500x500.png";
        info.cover = Some(better.into());
        fill_catalog_metadata(&mut info, &track);
        assert_eq!(info.cover.as_deref(), Some(better));
        info.cover = None;
        info.track_id = Some(9);
        fill_catalog_metadata(&mut info, &track);
        assert_eq!(info.cover, None);
        info.track_id = Some(8);
        fill_catalog_metadata(
            &mut info,
            &Track {
                cover: "file:///test.png".into(),
                ..track
            },
        );
        assert_eq!(info.cover, None);
    }
    #[test]
    fn album_title_matches_utf16_in_the_web_player() {
        assert_eq!(AudioOptions::title_key("  Трек 🎧 "), Some(493471912));
        assert_eq!(AudioOptions::title_key("Second"), Some(2472554644));
        assert_eq!(AudioOptions::title_key(" "), None);
    }

    #[test]
    fn handoff_requires_a_confirmed_service_pair_and_a_stable_profile() {
        let plan = AudioOptions {
            current: 7,
            next: 8,
            ..Default::default()
        };
        let ok = Playback {
            track_id: Some(8),
            handoff_from: Some(7),
            state: Transport::Playing,
            signed_in: Some(true),
            ..Default::default()
        };
        assert!(confirmed_handoff(plan, &ok));
        assert!(confirmed_handoff(
            plan,
            &Playback {
                state: Transport::Paused,
                ..ok.clone()
            }
        ));
        for invalid in [
            Playback {
                signed_in: None,
                ..ok.clone()
            },
            Playback {
                track_id: Some(9),
                ..ok.clone()
            },
            Playback {
                handoff_from: None,
                ..ok.clone()
            },
            Playback {
                handoff_from: Some(4),
                ..ok.clone()
            },
            Playback {
                ended: true,
                ..ok.clone()
            },
            Playback {
                state: Transport::Unknown,
                ..ok.clone()
            },
        ] {
            assert!(!confirmed_handoff(plan, &invalid));
        }
        assert!(!confirmed_handoff(AudioOptions::default(), &ok));
    }
    #[test]
    fn a_stale_block_cannot_pause_an_allowed_format() {
        for (rule, format) in [
            (QualityRule::Observe, Format::Mp3),
            (QualityRule::Known, Format::Unknown),
            (QualityRule::Strict, Format::Flac),
        ] {
            let mut info = Playback {
                state: Transport::Playing,
                blocked: true,
                format,
                ..Default::default()
            };
            assert!(!SourceGuard::default().pause(Instant::now(), rule, &mut info));
            assert!(!info.blocked);
            assert_eq!(info.state, Transport::Playing);
        }
    }

    #[test]
    fn a_host_playback_hint_never_counts_as_verified_flac() {
        let mut guard = SourceGuard::default();
        let at = Instant::now();
        let mut info = Playback {
            state: Transport::Playing,
            ..Default::default()
        };
        assert!(!SourceGuard::accepted(QualityRule::Strict, Format::Unknown));
        assert!(!guard.pause(at, QualityRule::Strict, &mut info));
        assert!(!guard.pause(at + Duration::from_secs(3), QualityRule::Strict, &mut info));
        assert!(guard.pause(
            at + Duration::from_millis(3500),
            QualityRule::Strict,
            &mut info
        ));
        assert_eq!(info.state, Transport::Paused);
        assert!(info.blocked);
        info.state = Transport::Playing;
        info.blocked = false;
        info.format = Format::Flac;
        assert!(!guard.pause(at + Duration::from_secs(5), QualityRule::Strict, &mut info));
        info.format = Format::Unknown;
        assert!(!guard.pause(at + Duration::from_secs(6), QualityRule::Strict, &mut info));
    }

    #[test]
    fn known_rejects_lossy_output_but_allows_unknown_and_observe() {
        for (rule, format, blocked) in [
            (QualityRule::Known, Format::Unknown, false),
            (QualityRule::Known, Format::Mp3, true),
            (QualityRule::Strict, Format::Aac, true),
            (QualityRule::Strict, Format::Flac, false),
            (QualityRule::Observe, Format::Aac, false),
        ] {
            let mut info = Playback {
                state: Transport::Playing,
                format,
                ..Default::default()
            };
            assert_eq!(
                SourceGuard::default().pause(Instant::now(), rule, &mut info),
                blocked
            );
            assert_eq!(info.blocked, blocked);
        }
    }
    #[test]
    fn only_fall_back_to_metadata_when_the_service_omits_the_track_id() {
        let track = Track {
            id: 1,
            title: "Музыка".into(),
            artist: "Артист".into(),
            ..Default::default()
        };
        let mut info = Playback {
            title: "МУЗЫКА".into(),
            artist: "артист".into(),
            ..Default::default()
        };
        assert!(matches_track(&track, &info));
        info.track_id = Some(2);
        assert!(!matches_track(&track, &info));
        info.track_id = Some(1);
        assert!(matches_track(&track, &info));
    }
}
