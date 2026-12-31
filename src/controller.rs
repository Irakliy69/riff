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
use riff_protocol::{Command, Control, Event, Launch, Playback, QualityRule, Transport};
use slint::ComponentHandle;
use std::time::{Duration, Instant};

const MEMORY_PERIOD: Duration = Duration::from_secs(30);
const STALE: Duration = Duration::from_secs(12);

pub struct Controller {
    tx: Sender,
    ui: Views,
    music: Music,
    local: Option<LocalPlayer>,
    service_view: bool,
    pending_track: Option<Track>,
    requested_at: Option<Instant>,
    last_volume: u8,
    login_pending: bool,
    auth_attempt: Option<Instant>,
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
    cover: Option<String>,
    cover_id: u64,
    artwork: Artwork,
    media: Option<souvlaki::MediaControls>,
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
    pending_sound: Option<riff_protocol::Format>,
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
        let music = Music::new(ui.studio.clone_strong(), &tx)?;
        let artwork = Artwork::new(tx.clone())?;
        let mut result = Self {
            tx,
            ui,
            music,
            local: None,
            service_view: false,
            pending_track: None,
            requested_at: None,
            last_volume: 100,
            login_pending: false,
            auth_attempt: None,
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
            cover: None,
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
            pending_sound: None,
            quit: false,
        };
        if keys_failed {
            result.issue("Глобальные клавиши заняты или недоступны.");
        }
        Ok(result)
    }

    pub fn start(&mut self, arg: Option<&str>) {
        if let Some(arl) = arg.and_then(riff_protocol::parse_arl) {
            self.studio();
            self.authenticate(&arl);
            return;
        }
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
        match message {
            Message::Tick => self.tick(Instant::now()),
            Message::Auth(raw) => self.authenticate(&raw),
            Message::Music(input) => {
                self.ui.panel().set_page(-1);
                let effect = self.music.receive(input);
                self.effect(effect);
            }
            Message::Catalog(result) => self.music.loaded(result),
            Message::Volume(level) => self.volume((level.clamp(0.0, 1.0) * 100.0).round() as u8),
            Message::PickerClosed => self.ui.studio.set_can_scan(true),
            Message::Action(action) => self.action(&action),
            Message::Choice(choice) => self.answer(&choice),
            Message::Control(control) => self.control(control),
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
            Message::Cover(id, path) if self.cover_id == id => {
                if let Ok(image) = slint::Image::load_from_path(&path) {
                    self.ui.studio.set_track_art(image.clone());
                    self.ui.mini.set_cover(image);
                    self.cover = url::Url::from_file_path(path).ok().map(String::from);
                    if let Some(media) = &mut self.media {
                        desktop::publish(media, &self.playback, true, self.cover.as_deref());
                    }
                }
            }
            Message::Cover(..) => {}
        }
        !self.quit
    }

    fn active(&self, id: u64) -> bool {
        self.session.as_ref().is_some_and(|p| p.generation() == id)
    }

    fn set_connected(&mut self, connected: bool) {
        self.ui.studio.set_connected(connected);
        self.ui.panel().set_connected(connected);
        self.ui.studio.set_account(
            if connected {
                "Профиль"
            } else {
                "Войти"
            }
            .into(),
        );
        if !connected {
            self.music.profile = None;
        }
    }

    fn save(&mut self) {
        self.ui.settings(&self.config);
        if self.profile.save(&self.config).is_err() {
            self.issue("Не удалось сохранить настройки Riff.");
        }
    }

    fn issue(&mut self, text: &str) {
        self.ui.studio.set_status(text.into());
        self.issue_until = Some(Instant::now() + Duration::from_secs(8));
    }

    fn command(&self, message: Command) -> bool {
        self.session.as_ref().is_some_and(|p| p.send(message))
    }

    fn open_player(&mut self, login: bool) {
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
        self.launch_with_arl(login, hidden, None);
    }

    fn launch_with_arl(&mut self, login: bool, hidden: bool, arl: Option<String>) {
        if self.ui.panel().get_probing() {
            self.issue("Дождитесь окончания проверки FLAC.");
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let launch = Launch {
            geometry: self.config.geometry,
            login,
            economy: self.config.economy,
            hidden,
            resume: self.resume.clone(),
            arl,
            quality: self.config.quality,
            theme: self.config.theme,
        };
        match Session::spawn(&launch, self.generation, self.tx.clone()) {
            Ok(session) => {
                self.session = Some(session);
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
                self.auth_attempt = None;
                self.ui.panel().set_loading(false);
                self.ui.page(0);
                self.issue("Не удалось запустить riff-player. Проверьте комплектность установки.");
            }
        }
    }

    fn hide_player(&mut self) {
        if self.command(Command::Hide) {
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
                self.ui.studio.set_status("".into());
            }
            "dismiss" if self.ui.prompt.is_some() => self.answer("cancel"),
            "dismiss" if self.ui.panel().get_page() >= 0 => self.action("close"),
            "dismiss" => {
                self.ui.studio.invoke_dismiss();
                self.ui.studio.set_status("".into());
            }
            "focus-search" => {
                self.ui.panel().set_page(-1);
                self.ui.studio.invoke_focus_search();
            }
            "back-page" if self.ui.panel().get_page() > 0 => self.action("back"),
            "studio-close" => self.close(),
            "home" | "favorites" | "history" | "files" | "profile-lists" | "queue"
            | "pick-files" | "empty" | "back-page" | "forward-page" | "hero" | "hero-like"
            | "hero-back" | "hero-forward" | "delete" | "repeat" | "shuffle" => {
                self.ui.panel().set_page(-1);
                let effect = self.music.action(action);
                self.effect(effect);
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
            "open-web" => {
                self.ui.panel().set_page(-1);
                self.open_player(false);
            }
            "open" | "login" => {
                self.auth_attempt = None;
                self.ui.panel().set_linking(false);
                self.ui.panel().set_link_info("".into());
                self.login_pending = true;
                self.open_player(!self.config.returning);
            }
            "show" => self.show(),
            "close" | "back" if !self.service_view => {
                self.ui.panel().set_page(-1);
                if !self.ui.mini.window().is_visible() {
                    self.studio();
                }
            }
            "close" if self.session.is_some() => {
                self.ui.panel().set_page(-1);
                if !self.full_visible && !self.ui.mini.window().is_visible() {
                    self.show();
                }
            }
            "close" => self.close(),
            "settings" => self.preferences(1),
            "appearance" => self.preferences(4),
            "sound" => self.preferences(2),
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
            "cancel-login" => {
                self.login_pending = false;
                self.auth_attempt = None;
                self.ui.panel().set_linking(false);
                self.ui.panel().set_loading(false);
                self.ui.panel().set_link_info("".into());
                if !self.ui.studio.get_connected() {
                    self.ui.studio.set_account("Войти".into());
                    if !self.full_visible {
                        self.session.take();
                        self.ui.running(self.local.is_some());
                    }
                }
            }
            "logout" => self.logout(),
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
            "play" => self.control(match self.playback.state {
                Transport::Playing => Control::Pause,
                Transport::Paused => Control::Play,
                Transport::Unknown => Control::Toggle,
            }),
            "prev" => self.control(Control::Previous),
            "next" => self.control(Control::Next),
            "like" if self.music.playing.is_some() => {
                let effect = self.music.action("like");
                self.effect(effect);
            }
            "like" => self.control(Control::Favorite),
            "lyrics" => {
                self.open_player(false);
                self.control(Control::Lyrics);
            }
            "probe" if self.session.is_none() && !self.ui.panel().get_probing() => {
                self.ui.panel().set_probing(true);
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(Message::Probe(engine::probe_flac().ok()));
                });
            }
            "cancel-prompt" => self.answer("cancel"),
            "check" if updates::configured() => {
                if let Some(update) = self.pending_update.take() {
                    self.ask(Prompt::Release(update));
                } else {
                    self.updater.check(true, &self.tx);
                    self.ui.panel().set_checking(self.updater.busy);
                }
            }
            _ => self.change_setting(action),
        }
    }

    fn change_setting(&mut self, action: &str) {
        match action {
            "auto" | "start-hidden" | "start-home" => {
                self.config.start_player = action == "auto";
                self.config.start_hidden = action == "start-hidden";
            }
            "graphite" | "covers" => {
                self.config.theme = if action == "covers" {
                    riff_protocol::Theme::Covers
                } else {
                    riff_protocol::Theme::Graphite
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
            "updates" => self.config.check_updates = !self.config.check_updates,
            "strict" | "known" | "observe" => {
                self.config.quality = match action {
                    "strict" => QualityRule::Strict,
                    "known" => QualityRule::Known,
                    _ => QualityRule::Observe,
                };
                self.command(Command::Quality(self.config.quality));
            }
            _ => return,
        }
        self.save();
    }

    fn control(&mut self, control: Control) {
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
                && (self.session.is_none() || self.playback.title.is_empty())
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
            self.launch(!self.config.returning, hidden);
        }
    }

    fn player_event(&mut self, event: Event) {
        match event {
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
            Event::Close if !self.service_view => {
                self.hide_player();
                self.login_pending = false;
                self.pending_track = None;
                self.requested_at = None;
                if !self.player_page {
                    self.session.take();
                    self.ui.running(self.local.is_some());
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
                if !self.service_view && self.full_visible {
                    self.hide_player();
                }
                self.browser_login();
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
            Event::Page {
                player,
                resume,
                login_form,
                account_prompt,
            } => {
                self.player_page = player;
                self.last_sample = None;
                self.resume = resume.filter(|s| riff_protocol::is_resume_url(s));
                if self.auth_attempt.is_some() {
                    if login_form {
                        riff_protocol::diag_log(
                            "app",
                            "autolog redirected to login_form (token rejected)",
                        );
                        self.auth_attempt = None;
                        self.login_pending = false;
                        self.session.take();
                        self.ui.running(self.local.is_some());
                        self.ui.panel().set_loading(false);
                        self.ui.panel().set_link_info(
                            "Ссылка для входа устарела или токен ARL недействителен. Войдите в браузере заново."
                                .into(),
                        );
                        if !self.service_view {
                            self.ui.page(0);
                        }
                        self.watch();
                        return;
                    } else if account_prompt {
                        riff_protocol::diag_log(
                            "app",
                            "autolog reached account_prompt (showing window for profile/consent)",
                        );
                        self.auth_attempt = None;
                        self.ui.panel().set_loading(false);
                        self.ui.panel().set_link_info(
                            "Выберите свой профиль в открывшемся окне Deezer.".into(),
                        );
                        if !self.full_visible {
                            self.open_player(false);
                        }
                        self.watch();
                        return;
                    }
                }
                if !player {
                    if self.auth_attempt.is_none() {
                        self.set_connected(false);
                    }
                    self.pending_resume = None;
                    if self.local.is_none() {
                        self.apply_playback(Playback::default());
                    }
                    self.ui
                        .panel()
                        .set_response("Включите трек для определения формата.".into());
                    if !self.full_visible
                        && self.login_pending
                        && self.auth_attempt.is_none()
                        && !self.ui.panel().get_linking()
                    {
                        self.open_player(true);
                    }
                }
                if !player && self.config.returning && self.auth_attempt.is_none() {
                    self.config.returning = false;
                    self.save();
                }
                self.watch();
            }
            Event::Snapshot(info) => {
                if !self.player_page {
                    return;
                }
                let changed = self.playback.state != info.state;
                self.last_sample = Some(Instant::now());
                if !self.service_view && self.service_snapshot(&info) {
                    return;
                }
                if self.service_view && info.signed_in == Some(true) {
                    self.auth_attempt = None;
                    self.login_pending = false;
                    self.set_connected(true);
                    if !self.config.returning {
                        self.config.returning = true;
                        self.save();
                    }
                }
                self.apply_playback(info.sanitized());
                if changed {
                    self.watch();
                }
            }
            Event::AudioResponse(kind) => {
                if self.player_page {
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
                self.ui.page(0);
                self.issue("Deezer не загрузился. Проверьте сеть и обновите страницу плеера.");
            }
            Event::Crashed => {} // The helper exits, then Ended handles the restart once.
        }
    }

    fn apply_playback(&mut self, info: Playback) {
        let changed = !self.playback.same_track(&info);
        let art_changed = changed || self.playback.cover != info.cover;
        if art_changed {
            self.cover_id = self.cover_id.wrapping_add(1);
            self.cover = None;
            self.ui.studio.set_track_art(slint::Image::default());
            self.ui.mini.set_cover(slint::Image::default());
            self.artwork.update(
                self.cover_id,
                &info,
                changed
                    && self.config.notifications
                    && info.state == Transport::Playing
                    && !info.blocked,
            );
        }
        if let Some(media) = &mut self.media
            && self.playback != info
        {
            desktop::publish(
                media,
                &info,
                art_changed || self.playback.duration != info.duration,
                self.cover.as_deref(),
            );
        }
        if info.blocked && !self.playback.blocked {
            self.ask(Prompt::Sound(info.format));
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
        }
        self.playback = info;
    }

    fn ended(&mut self) {
        self.session.take();
        self.auth_attempt = None;
        self.ui.running(false);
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
            self.ui.hide();
            self.ui.page(0);
            self.issue("Окно плеера закрылось. Проверьте системный WebView или откройте Deezer в браузере.");
        }
    }

    fn tick(&mut self, now: Instant) {
        if !self.music.flush() {
            self.issue("Не удалось сохранить медиатеку Riff.");
        }
        if let Some(player) = &self.local {
            let finished = player.finished();
            let info = player.snapshot();
            self.apply_playback(info);
            if finished {
                self.local = None;
                if let Some(track) = self.music.step(true, true) {
                    self.play_track(track);
                }
            }
        }
        if self
            .requested_at
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(22))
        {
            self.requested_at = None;
            self.pending_track = None;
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
            if let Some(arl) = self.profile.take_auth() {
                riff_protocol::diag_log(
                    "app",
                    &format!("incoming_auth wakeup received len={}", arl.len()),
                );
                if !self.service_view {
                    present(self.ui.studio.window());
                }
                self.authenticate(&arl);
            } else {
                self.show();
            }
        }
        if self
            .auth_attempt
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(40))
        {
            riff_protocol::diag_log("app", "auth_attempt timed out after 40s");
            self.auth_attempt = None;
            self.ui.panel().set_loading(false);
            self.ui.panel().set_link_info(
                "Deezer не ответил вовремя. Проверьте соединение с сетью и попробуйте снова."
                    .into(),
            );
        }
        if self.issue_until.is_some_and(|t| now >= t) {
            self.issue_until = None;
            self.ui.studio.set_status("".into());
        }
        if self.session.is_some()
            && !self.ready
            && now.duration_since(self.startup) > Duration::from_secs(30)
        {
            self.session.take();
            self.auth_attempt = None;
            self.ui.running(false);
            self.ui.page(0);
            self.issue("Запуск плеера занял слишком много времени. Проверьте системный WebView.");
        }
        self.sleep_timer(now);
        if self
            .updater
            .due(now, updates::configured() && self.config.check_updates)
        {
            self.updater.check(false, &self.tx);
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
        } else if let Prompt::Sound(format) = prompt {
            self.pending_sound = Some(format);
        }
    }

    fn answer(&mut self, choice: &str) {
        match self.ui.take_prompt() {
            Some(Prompt::Link(url)) if choice == "accept" => {
                let _ = open::that_detached(url.as_str());
            }
            Some(Prompt::Sound(_)) if choice == "accept" => self.ui.page(2),
            Some(Prompt::Release(update)) => {
                #[cfg(feature = "ui-test")]
                if update
                    .release_url
                    .starts_with("https://github.com/riff-test/")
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
        if let Some(format) = self.pending_sound.take() {
            self.ask(Prompt::Sound(format));
        } else if let Some(update) = self.pending_update.take() {
            self.ask(Prompt::Release(update));
        }
    }

    fn release(&mut self, result: updates::Response) {
        self.updater.complete(Instant::now(), result.is_ok());
        self.ui.panel().set_checking(false);
        let status = match result {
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
                    self.ask(Prompt::Release(update));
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
        let fixture = serde_json::json!({
            "tag_name":"v9.0.0",
            "body":"Улучшили управление из мини-плеера и проверку формата аудио.\n\nДобавили отчёт о памяти и сохранение размеров окна.",
            "assets":[{"name":updates::asset_name().unwrap_or("").replace("{version}", "9.0.0"),"state":"uploaded"}]
        });
        self.updater.manual = true;
        self.release(parse_latest_response(
            &Repo::parse("riff-test/offline").unwrap(),
            &Version::parse(updates::VERSION).unwrap(),
            200,
            &serde_json::to_vec(&fixture).unwrap(),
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
        self.ui.panel().set_page(-1);
        if !self.music.opened() {
            self.music.start(self.config.start_player);
        }
        present(self.ui.studio.window());
        self.watch();
    }

    fn preferences(&mut self, page: i32) {
        if self.full_visible {
            self.hide_player();
        }
        self.ui.page(page);
    }

    fn account(&mut self) {
        if !self.login_pending && !self.ui.studio.get_connected() {
            self.ui.panel().set_linking(false);
            self.ui.panel().set_link_info("".into());
        }
        self.ui.page(0);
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
            Effect::Login => self.account(),
            Effect::Pick => {
                if !self.ui.studio.get_can_scan() {
                    return;
                }
                self.ui.studio.set_can_scan(false);
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let files = rfd::FileDialog::new()
                        .set_title("Добавить FLAC в Riff")
                        .add_filter("FLAC", &["flac", "FLAC"])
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
        self.pending_resume = None;
        self.pending_track = None;
        self.requested_at = None;
        if track.local.is_some() {
            if self.session.is_some() {
                self.command(Command::Control(Control::Pause));
            }
            self.local.take();
            match LocalPlayer::start(&track, (self.ui.studio.get_volume() * 100.0).round() as u8) {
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
                    self.issue("Не удалось воспроизвести FLAC. Проверьте файл и устройство вывода.")
                }
            }
            return;
        }
        if !track.readable || track.id == 0 {
            self.issue("Этот трек недоступен.");
            return;
        }
        self.local.take();
        self.pending_track = Some(track);
        if self.session.is_some() && self.ui.studio.get_connected() && self.player_page {
            self.request_track();
        } else {
            self.login_pending = true;
            if self.session.is_some() {
                self.open_player(true);
            } else if self.config.returning {
                self.launch(false, true);
                self.issue("Проверяем сессию Deezer…");
            } else {
                self.ui.page(0);
            }
        }
    }

    fn request_track(&mut self) {
        if let Some(track) = &self.pending_track {
            let id = track.id;
            let name = track.title.clone();
            if self.command(Command::Track(id)) {
                self.requested_at = Some(Instant::now());
                self.issue(&format!("Открываем «{name}» в Deezer…"));
            }
        }
    }

    fn service_snapshot(&mut self, info: &Playback) -> bool {
        if let Some(true) = info.signed_in {
            if !self.ui.studio.get_connected() || self.login_pending {
                riff_protocol::diag_log(
                    "app",
                    &format!("signed_in confirmed profile_id={:?}", info.profile_id),
                );
            }
            self.auth_attempt = None;
            self.set_connected(true);
            self.music.profile = info.profile_id;
            self.ui.panel().set_loading(false);
            self.ui.panel().set_linking(false);
            self.ui.panel().set_link_info("".into());
            if !self.config.returning {
                self.config.returning = true;
                self.save();
            }
            if self.login_pending {
                self.login_pending = false;
                self.studio();
                if self.pending_track.is_some() {
                    self.request_track();
                } else {
                    self.issue("Вход в Deezer выполнен.");
                }
            }
        } else if info.choose_profile && self.login_pending {
            self.auth_attempt = None;
            self.ui.panel().set_loading(false);
            self.ui
                .panel()
                .set_link_info("Выберите свой профиль на экране Deezer.".into());
            if !self.full_visible {
                self.open_player(false);
            }
            return true;
        } else if info.signed_in == Some(false) {
            if self.ui.studio.get_connected() {
                self.set_connected(false);
                if self.config.returning {
                    self.config.returning = false;
                    self.save();
                }
            }
            if self.auth_attempt.take().is_some() {
                riff_protocol::diag_log(
                    "app",
                    "player snapshot reported signed_in=false during auth_attempt",
                );
                self.login_pending = false;
                self.session.take();
                self.ui.running(self.local.is_some());
                self.ui.panel().set_loading(false);
                self.ui.panel().set_link_info(
                    "Ссылка для входа устарела или токен ARL недействителен. Войдите в браузере заново."
                        .into(),
                );
                self.ui.page(0);
                return true;
            }
            if self.login_pending && !self.full_visible {
                self.login_pending = false;
                if self.config.returning {
                    self.config.returning = false;
                    self.save();
                }
                self.session.take();
                self.ui.running(self.local.is_some());
                self.ui.panel().set_loading(false);
                self.ui
                    .panel()
                    .set_link_info("Сессия Deezer истекла. Войдите снова через браузер.".into());
                self.ui.page(0);
                return true;
            }
        }
        if self.local.is_some() {
            if info.state == Transport::Playing {
                self.command(Command::Control(Control::Pause));
            }
            return true;
        }
        if let Some(track) = self.pending_track.as_ref() {
            let matches = info.track_id == Some(track.id)
                || (!info.title.is_empty()
                    && track.title.eq_ignore_ascii_case(&info.title)
                    && track.artist.eq_ignore_ascii_case(&info.artist));
            if matches && info.state == Transport::Playing && !info.blocked {
                let t = self.pending_track.take().unwrap();
                self.music.mark_playing(t);
                self.requested_at = None;
                self.action("clear");
                self.command(Command::Control(Control::Volume(
                    (self.ui.studio.get_volume() * 100.0) as u8,
                )));
            } else if info.blocked {
                self.pending_track = None;
                self.requested_at = None;
            }
        }
        if info.ended
            && !self.playback.ended
            && self.pending_track.is_none()
            && let Some(track) = self.music.step(true, true)
        {
            self.play_track(track);
            return true;
        }
        false
    }

    fn authenticate(&mut self, raw: &str) {
        let Some(arl) = riff_protocol::parse_arl(raw) else {
            riff_protocol::diag_log(
                "app",
                &format!(
                    "authenticate rejected unparseable input len={}",
                    raw.trim().len()
                ),
            );
            self.ui.panel().set_link_info(
                "Скопируйте адрес кнопки «Открыть приложение» (deezer://autolog/…) или cookie arl и нажмите «Вставить»."
                    .into(),
            );
            if self.ui.panel().get_page() != 0 {
                self.ui.page(0);
            }
            return;
        };
        if self.ui.panel().get_probing() {
            self.issue("Дождитесь окончания проверки FLAC.");
            return;
        }
        riff_protocol::diag_log(
            "app",
            &format!(
                "authenticate started len={} session_alive={}",
                arl.len(),
                self.session.is_some() && !self.hibernating
            ),
        );
        self.login_pending = true;
        self.auth_attempt = Some(Instant::now());
        self.ui.panel().set_linking(true);
        self.ui.panel().set_loading(true);
        self.ui
            .panel()
            .set_link_info("Подключаем аккаунт Deezer…".into());
        self.ui.studio.set_account("Вход…".into());
        if !self.service_view && self.ui.panel().get_page() != 0 {
            self.ui.page(0);
        }
        if self.session.is_some()
            && !self.hibernating
            && self.command(Command::Authenticate(arl.clone()))
        {
            self.player_page = false;
            self.last_sample = None;
        } else {
            self.session.take();
            self.launch_with_arl(false, !self.service_view, Some(arl));
        }
    }

    fn browser_login(&mut self) {
        match crate::browser::open_login() {
            Ok(()) => {
                self.login_pending = true;
                self.auth_attempt = None;
                self.ui.panel().set_loading(false);
                self.ui.panel().set_linking(true);
                self.ui.panel().set_link_info(
                    "Войдите через Google, Apple или почту в открывшемся браузере и нажмите «Открыть приложение»."
                        .into(),
                );
                if !self.ui.studio.get_connected() {
                    self.ui.studio.set_account("Вход…".into());
                }
                if !self.service_view {
                    self.ui.page(0);
                }
            }
            Err(_) => {
                self.ui.panel().set_link_info(
                    "Не удалось запустить браузер по умолчанию. Откройте Deezer вручную или вставьте токен ARL."
                        .into(),
                );
                self.ui.page(0);
            }
        }
    }

    fn logout(&mut self) {
        let _ = self.command(Command::Logout);
        self.session.take();
        crate::browser::clear_web_profile();
        self.player_page = false;
        self.full_visible = false;
        self.hibernating = false;
        self.login_pending = false;
        self.auth_attempt = None;
        self.ready = false;
        self.resume = None;
        self.pending_resume = None;
        self.pending_track = None;
        self.requested_at = None;
        self.last_sample = None;
        self.media.take();
        self.set_connected(false);
        if self.config.returning {
            self.config.returning = false;
            self.save();
        }
        self.ui.panel().set_linking(false);
        self.ui.panel().set_loading(false);
        self.ui.panel().set_link_info("".into());
        self.ui.panel().set_page(-1);
        self.ui.running(self.local.is_some());
        if self.local.is_none() {
            self.apply_playback(Playback::default());
        }
        self.issue("Вы вышли из аккаунта Deezer.");
    }
}
