use crate::{
    Dialog, Message, Mini, Panel, Sender, Studio, Tray, desktop, music::Input, settings::Settings,
    updates,
};
use player_memory::TreeSnapshot;
use player_releases::ReleaseUpdate;
use riff_protocol::{ChoiceStatus, Format, Playback, QualityRule, StreamQuality, Transport};
use slint::{CloseRequestResponse, ComponentHandle, PlatformError, winit_030::WinitWindowAccessor};

#[derive(Debug)]
pub enum Prompt {
    Release(ReleaseUpdate),
    Browser,
    Link(url::Url),
}

pub struct Views {
    pub studio: Studio,
    pub mini: Mini,
    pub tray: Option<Tray>,
    pub prompt: Option<Prompt>,
    search_delay: std::rc::Rc<slint::Timer>,
}

fn action(tx: &Sender) -> impl Fn(slint::SharedString) + 'static {
    let tx = tx.clone();
    move |name| {
        let _ = tx.try_send(Message::Action(name.to_string()));
    }
}

fn on_close(tx: &Sender, name: &'static str) -> impl Fn() -> CloseRequestResponse + 'static {
    let tx = tx.clone();
    move || {
        let _ = tx.try_send(Message::Action(name.into()));
        CloseRequestResponse::KeepWindowShown
    }
}

pub fn present(window: &slint::Window) {
    if let Err(e) = window.show() {
        eprintln!("Не удалось открыть окно Riff ({e})");
        return;
    }
    window.set_minimized(false);
    window.with_winit_window(|native| native.focus_window());
}

pub(crate) fn stamp(ms: u32) -> String {
    let sec = ms / 1000;
    if sec >= 3600 {
        format!("{}:{:02}:{:02}", sec / 3600, (sec / 60) % 60, sec % 60)
    } else {
        format!("{}:{:02}", sec / 60, sec % 60)
    }
}

impl Views {
    pub fn new(tx: &Sender) -> Result<Self, PlatformError> {
        let studio = Studio::new()?;
        let panel = studio.global::<Panel>();
        let mini = Mini::new()?;
        let dialog = studio.global::<Dialog>();
        let tray = if desktop::tray_available() {
            Tray::new().ok().filter(|tray| tray.show().is_ok())
        } else {
            None
        };
        panel.set_tray(tray.is_some());
        panel.set_modifier(
            if cfg!(target_os = "macos") {
                "⌘"
            } else {
                "Ctrl"
            }
            .into(),
        );
        panel.set_version(updates::VERSION.into());
        panel.set_source_fixed(updates::REPOSITORY.is_some());
        panel.set_shortcuts_supported(desktop::shortcuts_supported());
        let send = tx.clone();
        studio.on_repository(move |source| {
            let _ = send.try_send(Message::UpdateSource(source.to_string()));
        });
        panel.set_audio_info("Проверка FLAC в MP4 на тестовом сигнале без вывода звука.".into());
        panel.set_format(Format::Unknown.name().into());
        panel.set_response("Включите трек для определения формата.".into());
        panel.set_memory("Замер…".into());
        panel.on_action(action(tx));
        studio.on_action(action(tx));
        let send = tx.clone();
        studio.on_item(move |cmd, index| {
            let _ = send.try_send(Message::Music(Input::Item(cmd.to_string(), index)));
        });
        let send = tx.clone();
        let search_delay = std::rc::Rc::new(slint::Timer::default());
        let delay = search_delay.clone();
        let weak = studio.as_weak();
        studio.on_typing(move |query| {
            delay.stop();
            if query.trim().is_empty() {
                let _ = send.try_send(Message::Music(Input::Query(String::new())));
                return;
            }
            let send = send.clone();
            let weak = weak.clone();
            let local = weak
                .upgrade()
                .is_some_and(|view| view.get_nav() == 5 && !view.get_global_search());
            delay.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(if local { 80 } else { 300 }),
                move || {
                    if let Some(view) = weak.upgrade()
                        && view.get_query() == query
                        && view.global::<Panel>().get_page() < 0
                        && !view.get_overlay_open()
                        && view.window().is_visible()
                    {
                        let _ = send.try_send(Message::Music(Input::Query(query.to_string())));
                    }
                },
            );
        });
        let send = tx.clone();
        let delay = search_delay.clone();
        studio.on_search(move |query| {
            delay.stop();
            let _ = send.try_send(Message::Music(Input::Query(query.to_string())));
        });
        let send = tx.clone();
        studio.on_playlist(move |name, index| {
            let _ = send.try_send(Message::Music(Input::NewList(name.to_string(), index)));
        });
        let send = tx.clone();
        studio.on_position(move |pos| {
            let _ = send.try_send(Message::Seek(pos));
        });
        let send = tx.clone();
        studio.on_loudness(move |v| {
            let _ = send.try_send(Message::Volume(v));
        });
        studio
            .window()
            .on_close_requested(on_close(tx, "studio-close"));
        crate::shortcuts::install(studio.window(), tx, Some(studio.as_weak()));
        crate::shortcuts::install(mini.window(), tx, None);
        mini.on_action(action(tx));
        if let Some(tray) = &tray {
            tray.on_action(action(tx));
        }
        let weak = mini.as_weak();
        mini.on_drag(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
            }
        });
        let send = tx.clone();
        mini.on_seek(move |pos| {
            let _ = send.try_send(Message::Seek(pos));
        });
        let send = tx.clone();
        panel.on_sleep_timer(move |minutes| {
            let _ = send.try_send(Message::Timer(minutes));
        });
        let send = tx.clone();
        dialog.on_choice(move |item| {
            let _ = send.try_send(Message::Choice(item.to_string()));
        });
        mini.window().on_close_requested(on_close(tx, "mini-close"));

        Ok(Self {
            studio,
            mini,
            tray,
            prompt: None,
            search_delay,
        })
    }

    pub fn panel(&self) -> Panel<'_> {
        self.studio.global::<Panel>()
    }
    pub fn dialog(&self) -> Dialog<'_> {
        self.studio.global::<Dialog>()
    }
    pub fn settings(&self, s: &Settings) {
        let theme = match s.theme {
            riff_protocol::Theme::Graphite => 0,
            riff_protocol::Theme::Covers => 1,
            riff_protocol::Theme::Spotify => 2,
        };
        self.studio.set_theme(theme);
        self.studio.set_reduced_motion(s.reduced_motion);
        self.mini.set_theme(theme);
        self.mini.set_reduced_motion(s.reduced_motion);
        self.panel().set_pin_mini(s.pin_mini);
        self.mini.set_pinned(s.pin_mini);
        self.panel().set_to_tray(s.minimize_on_close);
        self.panel().set_start_queue(s.start_queue);
        self.panel().set_start_hidden(s.start_hidden);
        self.panel().set_notifications(s.notifications);
        self.panel().set_crossfade(i32::from(s.crossfade));
        self.panel().set_recommendations(s.recommendations);
        self.panel().set_economy(s.economy);
        self.panel().set_hotkeys(s.shortcuts);
        self.panel().set_returning(s.returning);
        self.panel().set_browser_saved(s.browser_session);
        self.panel().set_check_updates(s.check_updates);
        let source = updates::repository(s);
        let name = source.unwrap_or_default();
        if self.panel().get_update_status().is_empty()
            || self.panel().get_update_source().as_str() != name
        {
            self.panel().set_update_source(name.into());
            self.panel().set_updates_enabled(source.is_some());
            self.panel().set_update_status(
                if source.is_some() {
                    "Стабильный канал GitHub Releases"
                } else {
                    "Источник обновлений не выбран."
                }
                .into(),
            );
        }
        self.panel().set_quality(match s.quality {
            QualityRule::Strict => 0,
            QualityRule::Known => 1,
            QualityRule::Observe => 2,
        });
        self.panel().set_preferred(match s.preferred {
            StreamQuality::Service => 0,
            StreamQuality::Standard => 1,
            StreamQuality::High => 2,
            StreamQuality::Flac => 3,
        });
    }

    pub fn quality_status(&self, status: ChoiceStatus) {
        let text = match status {
            ChoiceStatus::Idle => "",
            ChoiceStatus::Pending => "Проверяем настройки Deezer…",
            ChoiceStatus::Matched => {
                "Выбрано в Deezer. Качество может измениться со следующего трека."
            }
            ChoiceStatus::Unavailable => "Этот вариант недоступен для текущего профиля Deezer.",
            ChoiceStatus::Manual => "Нажмите на качество ещё раз или проверьте его в Deezer.",
        };
        self.panel().set_quality_status(text.into());
    }

    /// Cancel an unsubmitted edit when changing views. The text must still
    /// describe the page that is restored on return.
    pub fn cancel_search(&self) {
        self.search_delay.stop();
        self.studio.invoke_leave_search();
        self.studio.set_global_search(false);
        self.studio.set_query(if self.panel().get_page() > 0 {
            "".into()
        } else {
            self.studio.get_page_query()
        });
    }

    pub fn page(&self, page: i32) {
        self.cancel_search();
        self.studio.invoke_dismiss();
        // The account sheet overlays the current tab, preserving its scroll
        // position and focus context through a browser round trip.
        self.panel().set_account_open(page == 0);
        if page != 0 {
            self.panel().set_page(page);
            self.studio.set_query("".into());
        }
        let _ = self.mini.hide();
        present(self.studio.window());
    }

    pub fn running(&self, active: bool) {
        self.panel().set_running(active);
        self.panel().set_loading(false);
        if let Some(tray) = &self.tray {
            tray.set_running(active);
        }
    }

    pub fn show_mini(&self) {
        self.cancel_search();
        self.studio.invoke_dismiss();
        let _ = self.studio.hide();
        self.panel().set_account_open(false);
        self.panel().set_page(-1);
        present(self.mini.window());
    }

    pub fn hide(&self) {
        self.cancel_search();
        let _ = self.studio.hide();
        self.panel().set_account_open(false);
        self.panel().set_page(-1);
        let _ = self.mini.hide();
    }

    pub fn progress(&self, position: u32, duration: u32) {
        let fraction = position as f32 / duration.max(1) as f32;
        let elapsed: slint::SharedString = stamp(position).into();
        if self.studio.window().is_visible() {
            self.studio.set_elapsed(elapsed.clone());
            self.studio.set_progress(fraction);
        }
        if self.mini.window().is_visible() {
            self.mini.set_elapsed(elapsed);
            self.mini.set_progress(fraction);
        }
    }

    pub fn playback(&self, info: &Playback) {
        let playing = info.state == Transport::Playing;
        self.studio.set_playing(playing);
        self.studio.set_track_title(info.title.as_str().into());
        self.studio.set_track_artist(info.artist.as_str().into());
        self.studio
            .set_track_format(if info.format == Format::Unknown {
                "".into()
            } else {
                info.format.name().into()
            });
        self.studio.set_elapsed(stamp(info.position).into());
        self.studio.set_total(if info.duration == 0 {
            "".into()
        } else {
            stamp(info.duration).into()
        });
        self.studio.set_seekable(info.seekable);
        self.studio
            .set_duration_seconds(info.duration as f32 / 1000.0);
        self.studio
            .set_progress(info.position as f32 / info.duration.max(1) as f32);
        if let Some(volume) = info.volume {
            self.studio.set_volume(f32::from(volume) / 100.0);
        }
        self.mini.set_track(info.title.as_str().into());
        self.mini.set_artist(info.artist.as_str().into());
        self.mini.set_playing(playing);
        self.mini.set_seekable(info.seekable);
        self.mini.set_favorite(info.favorite.unwrap_or(false));
        self.studio.set_favorite(info.favorite.unwrap_or(false));
        self.mini.set_format(if info.title.is_empty() {
            "".into()
        } else {
            info.format.name().into()
        });
        self.mini.set_lossless(info.format == Format::Flac);
        self.mini
            .set_duration_seconds(info.duration as f32 / 1000.0);
        self.mini.set_elapsed(stamp(info.position).into());
        self.mini.set_total(if info.duration == 0 {
            "".into()
        } else {
            stamp(info.duration).into()
        });
        self.mini
            .set_progress(info.position as f32 / info.duration.max(1) as f32);
        self.panel().set_format(info.format.name().into());
        if let Some(tray) = &self.tray {
            tray.set_playing(playing);
            let name = match (info.artist.is_empty(), info.title.is_empty()) {
                (_, true) => String::new(),
                (true, false) => info.title.clone(),
                (false, false) => format!("{} — {}", info.artist, info.title),
            };
            tray.set_track(name.into());
        }
    }

    pub fn memory(&self, snap: Option<&TreeSnapshot>, unloads: u32) {
        let Some(s) = snap else {
            self.panel().set_memory("Нет данных".into());
            self.panel()
                .set_process_info("Системный счётчик недоступен.".into());
            self.panel().set_memory_info("".into());
            return;
        };
        let mib = |x: u64| x / (1 << 20);
        let metric = if cfg!(target_os = "linux") {
            "PSS + SwapPSS"
        } else if cfg!(windows) {
            "Private commit"
        } else {
            "Physical footprint"
        };
        let prefix = if s.is_partial() { "≈ " } else { "" };
        self.panel()
            .set_memory(format!("{prefix}{} МиБ", mib(s.footprint_bytes)).into());
        self.panel().set_process_info(
            format!(
                "{metric}   ·   Процессов {}   ·   Выгрузок {unloads}",
                s.processes.len()
            )
            .into(),
        );
        let mut detail = vec![];
        if let Some(uss) = s.unique_bytes {
            detail.push(format!("USS {} МиБ", mib(uss)));
        }
        if let Some(gpu) = s.gpu {
            detail.push(format!(
                "GPU от {} МиБ отдельно",
                mib(gpu.exclusive_bytes.saturating_add(gpu.shared_bytes))
            ));
        }
        if detail.is_empty() {
            detail.push("Обновляется каждые 30 секунд".into());
        }
        self.panel().set_memory_info(detail.join("   ·   ").into());
    }

    pub fn ask(&mut self, prompt: Prompt) {
        let (heading, body, accept, cancel) = match &prompt {
            Prompt::Release(update) => {
                let source = update.release_url
                    .strip_prefix("https://github.com/")
                    .and_then(|path| path.split_once("/releases/"))
                    .map_or("GitHub", |(repo, _)| repo);
                let notes = if update.notes.is_empty() {
                    "Описание изменений доступно на странице релиза."
                } else {
                    &update.notes
                };
                let accept = if update.installer_url.is_some() {
                    "Скачать обновление"
                } else {
                    "Открыть GitHub"
                };
                (
                    format!("Новая версия Riff {}", update.version),
                    format!("Установлена {} · {source}\n\n{notes}", updates::VERSION),
                    accept,
                    "Позже",
                )
            }
            Prompt::Browser => (
                "Вход в обычном браузере".to_string(),
                "Войдите в Deezer через Google в отдельном окне браузера. Выберите профиль и закройте окно, чтобы вернуться в Riff.".to_string(),
                "Открыть браузер",
                "Отмена",
            ),
            Prompt::Link(url) => (
                "Внешняя ссылка".to_string(),
                format!("Открыть сайт {} в системном браузере?", url.domain().unwrap_or_default()),
                "Открыть",
                "Отмена",
            ),
        };
        self.dialog()
            .set_update(matches!(prompt, Prompt::Release(_)));
        self.dialog().set_has_installer(
            matches!(&prompt, Prompt::Release(update) if update.installer_url.is_some()),
        );
        self.cancel_search();
        self.studio.invoke_dismiss();
        self.dialog().set_heading(heading.into());
        self.dialog().set_body(body.into());
        self.dialog().set_accept(accept.into());
        self.dialog().set_cancel(cancel.into());
        self.prompt = Some(prompt);
        self.dialog().set_opened(true);
        let _ = self.mini.hide();
        present(self.studio.window());
    }

    pub fn take_prompt(&mut self) -> Option<Prompt> {
        self.dialog().set_opened(false);
        self.prompt.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_positions_without_hour_wrap() {
        assert_eq!(stamp(65000), "1:05");
        assert_eq!(stamp(3659000), "1:00:59");
    }
}
