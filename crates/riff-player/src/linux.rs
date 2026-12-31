use super::*;
use glib::Propagation;
use gtk::{gdk, prelude::*};
use javascriptcore::ValueExt;
use riff_protocol::{
    Geometry, PERSISTED_AUTH_COOKIES, Transport, autolog_url, diag_log, external_link,
    is_identity_provider, is_internal, parse_arl, redact_url_for_log,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use webkit2gtk::SettingsExt as _;
use webkit2gtk::*;

pub(super) fn run(launch: Launch) -> Result<()> {
    glib::set_prgname(Some("riff"));
    glib::set_application_name("Riff");
    gtk::init().context("GTK initialization failed")?;
    let (tx, rx) = async_channel::bounded(12);
    let web = build_view(launch.economy, launch.quality, launch.theme, tx.clone())?;
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    let initial = launch.geometry.bounded();
    window.set_title("Riff — Deezer");
    window.set_default_size(initial.width as i32, initial.height as i32);
    window.set_position(gtk::WindowPosition::Center);
    window.set_size_request(720, 480);
    if initial.maximized {
        window.maximize();
    }
    let icon = gtk::gdk_pixbuf::PixbufLoader::new();
    icon.set_size(96, 96);
    if icon
        .write(include_bytes!("../../../ui/assets/riff.svg"))
        .is_ok()
        && icon.close().is_ok()
    {
        window.set_icon(icon.pixbuf().as_ref());
    }
    let last_arl = Rc::new(RefCell::new(launch.arl.as_deref().and_then(parse_arl)));
    let (bar, badge) = toolbar(&web, last_arl.clone());
    set_theme(&bar, launch.theme);
    window.set_titlebar(Some(&bar));
    window.add(&web);

    let initial_arl = last_arl.borrow().clone();
    let initial_url = launch.initial_url();
    let state = Rc::new(RefCell::new(Sampling::new(&launch)));
    let geometry = Rc::new(Cell::new(initial));
    observe(&window, &web, &bar, geometry.clone());
    wire_loop(
        &window,
        &web,
        &bar,
        badge,
        state,
        geometry.clone(),
        (tx, rx),
        initial_arl.clone(),
        initial_url.clone(),
        last_arl,
    )?;
    if !launch.hidden {
        window.show_all();
        web.grab_focus();
    }
    if initial_arl.is_none() {
        web.load_uri(&initial_url);
    }
    emit(Event::Ready);
    gtk::main();
    emit(Event::Geometry(geometry.get()));
    Ok(())
}

fn install_bridge(content: &UserContentManager, rule: QualityRule, theme: Theme) {
    content.remove_all_scripts();
    content.add_script(&UserScript::new(
        &bridge(rule, theme),
        UserContentInjectedFrames::TopFrame,
        UserScriptInjectionTime::Start,
        &["https://www.deezer.com/*", "https://deezer.com/*"],
        &[],
    ));
}

fn build_view(
    economy: bool,
    rule: QualityRule,
    theme: Theme,
    commands: async_channel::Sender<Command>,
) -> Result<WebView> {
    let dir = profile_dir()?;
    let cache = dirs::cache_dir()
        .context("missing user cache directory")?
        .join("riff/web");
    std::fs::create_dir_all(&cache)?;
    let data = WebsiteDataManager::builder()
        .base_data_directory(dir.to_string_lossy())
        .base_cache_directory(cache.to_string_lossy())
        .build();
    data.set_persistent_credential_storage_enabled(false);
    let mut pressure = MemoryPressureSettings::new();
    pressure.set_memory_limit(448);
    pressure.set_strict_threshold(0.8);
    pressure.set_conservative_threshold(0.55);
    pressure.set_poll_interval(15.0);
    // Let WebKit trim on pressure. Never introduce a forced kill during a song.
    pressure.set_kill_threshold(0.0);
    let context = WebContext::builder()
        .website_data_manager(&data)
        .memory_pressure_settings(&pressure)
        .build();
    context.set_sandbox_enabled(true);
    context.set_cache_model(CacheModel::DocumentViewer);
    context.connect_download_started(|_, download| download.cancel());
    if let Some(cookies) = context.cookie_manager() {
        let path = dir.join("cookies.sqlite");
        cookies.set_persistent_storage(
            path.to_str().context("non-Unicode profile path")?,
            CookiePersistentStorage::Sqlite,
        );
    }
    let content = UserContentManager::new();
    install_bridge(&content, rule, theme);
    let web = WebView::builder()
        .web_context(&context)
        .user_content_manager(&content)
        .build();
    let settings = WebViewExt::settings(&web).context("missing WebKit settings")?;
    settings.set_enable_developer_extras(false);
    settings.set_enable_webrtc(false);
    settings.set_enable_media_stream(false);
    settings.set_enable_mediasource(true);
    // Clicks in the native track list are forwarded as DOM button actions.
    settings.set_media_playback_requires_user_gesture(false);
    settings.set_enable_page_cache(false);
    settings.set_enable_webgl(!economy);
    if economy {
        settings.set_hardware_acceleration_policy(HardwareAccelerationPolicy::Never);
    }
    settings.set_javascript_can_open_windows_automatically(false);
    settings.set_allow_file_access_from_file_urls(false);
    settings.set_allow_universal_access_from_file_urls(false);
    web.set_background_color(&gdk::RGBA::new(0.07, 0.06, 0.09, 1.0));
    web.connect_permission_request(|_, permission| {
        permission.deny();
        true
    });
    // Keep only the response MIME class. No request URLs or audio bytes cross
    // the boundary. A prefetched response is not proof of the active codec.
    web.connect_resource_load_started(|web, resource, _| {
        if !web.uri().is_some_and(|uri| is_player_url(&uri)) {
            return;
        }
        resource.connect_response_notify(|r| {
            let Some(response) = r.response() else { return };
            if !matches!(response.status_code(), 200 | 206) {
                return;
            }
            if let Some(mime) = response.mime_type() {
                let kind = riff_protocol::Format::from_mime(&mime);
                if kind != riff_protocol::Format::Unknown {
                    emit(Event::AudioResponse(kind));
                }
            }
        });
    });
    web.connect_decide_policy(move |web, decision, kind| decide(web, decision, kind, &commands));
    web.connect_create(|_, _| None);
    Ok(web)
}

async fn clear_cookies(view: &WebView) {
    let Some(cookies) = view.web_context().and_then(|c| c.cookie_manager()) else {
        return;
    };
    for uri in ["https://www.deezer.com/", "https://account.deezer.com/"] {
        if let Ok(list) = cookies.cookies_future(uri).await {
            for mut cookie in list {
                let _ = cookies.delete_cookie_future(&mut cookie).await;
            }
        }
    }
}

async fn apply_arl(view: &WebView, arl: &str, last_arl: &RefCell<Option<String>>) {
    *last_arl.borrow_mut() = Some(arl.to_owned());
    clear_cookies(view).await;
    let Some(cookies) = view.web_context().and_then(|c| c.cookie_manager()) else {
        return;
    };
    let mut cookie = soup::Cookie::new("arl", arl, ".deezer.com", "/", -1);
    cookie.set_secure(true);
    cookie.set_http_only(true);
    let _ = cookies.add_cookie_future(&mut cookie).await;
    diag_log(
        "player",
        &format!("apply_arl len={} -> autolog_url", arl.len()),
    );
}

async fn persist_auth_cookies(view: &WebView, last_arl: &RefCell<Option<String>>) {
    let Some(cookies) = view.web_context().and_then(|c| c.cookie_manager()) else {
        return;
    };
    let mut has_jwt = false;
    let mut has_arl = false;
    let mut seen = Vec::new();
    for uri in ["https://www.deezer.com/", "https://account.deezer.com/"] {
        let Ok(list) = cookies.cookies_future(uri).await else {
            continue;
        };
        for mut cookie in list {
            let Some(name) = cookie.name() else { continue };
            let name_str = name.as_str();
            if matches!(name_str, "jwt" | "jwt-Deezer") {
                has_jwt = true;
            }
            if name_str == "arl" {
                has_arl = true;
                if let Some(val) = cookie.value()
                    && !val.is_empty()
                {
                    *last_arl.borrow_mut() = Some(val.to_string());
                }
            }
            if PERSISTED_AUTH_COOKIES.contains(&name_str) {
                if !seen.iter().any(|s: &String| s == name_str) {
                    seen.push(name_str.to_owned());
                }
                if cookie.expires().is_none() {
                    cookie.set_max_age(180 * 24 * 3600);
                    let _ = cookies.add_cookie_future(&mut cookie).await;
                }
            }
        }
    }
    let saved = if has_jwt && !has_arl {
        last_arl.borrow().clone()
    } else {
        None
    };
    if let Some(arl) = saved {
        let mut cookie = soup::Cookie::new("arl", &arl, ".deezer.com", "/", 180 * 24 * 3600);
        cookie.set_secure(true);
        cookie.set_http_only(true);
        let _ = cookies.add_cookie_future(&mut cookie).await;
        seen.push("arl(restored)".into());
    }
    diag_log(
        "player",
        &format!("player_loaded auth_cookies={seen:?} jwt={has_jwt}"),
    );
}

fn decide(
    web: &WebView,
    decision: &PolicyDecision,
    kind: PolicyDecisionType,
    commands: &async_channel::Sender<Command>,
) -> bool {
    if kind == PolicyDecisionType::Response {
        return false;
    }
    let Some(action) = decision
        .downcast_ref::<NavigationPolicyDecision>()
        .and_then(|d| d.navigation_action())
    else {
        return false;
    };
    let Some(raw) = action.request().and_then(|request| request.uri()) else {
        decision.ignore();
        return true;
    };
    let url = raw.as_str();
    if url
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("deezer://"))
    {
        decision.ignore();
        if let Some(arl) = parse_arl(url) {
            let _ = commands.try_send(Command::Authenticate(arl));
        } else if let Some(rest) = url.get(9..) {
            let target = format!("https://{rest}");
            if is_internal(&target) {
                web.load_uri(&target);
            }
        }
        return true;
    }
    if kind == PolicyDecisionType::NavigationAction && (is_internal(url) || url == "about:blank") {
        return false;
    }
    decision.ignore();
    diag_log(
        "player",
        &format!("blocked_navigation uri={}", redact_url_for_log(url)),
    );
    if is_identity_provider(url) {
        emit(Event::Browser);
    } else if action.is_user_gesture() {
        if is_internal(url) {
            web.load_uri(url);
        } else if action.navigation_type() == NavigationType::LinkClicked
            && let Some(target) = external_link(url)
        {
            emit(Event::External(target.into()));
        }
    }
    true
}

fn set_theme(bar: &gtk::HeaderBar, theme: Theme) {
    let style = bar.style_context();
    match theme {
        Theme::Graphite => style.remove_class("covers"),
        Theme::Covers => style.add_class("covers"),
    }
}

fn toolbar(web: &WebView, last_arl: Rc<RefCell<Option<String>>>) -> (gtk::HeaderBar, gtk::Button) {
    let bar = gtk::HeaderBar::new();
    bar.set_show_close_button(true);
    bar.set_title(Some("Riff"));
    bar.set_widget_name("riff-bar");
    bar.set_spacing(3);
    let provider = gtk::CssProvider::new();
    if let Err(e) = provider.load_from_data(b"
        #riff-bar { background: #121214; color: #fafafa; border: 0; box-shadow: none; padding: 3px 9px; }
        #riff-bar.covers { background: #222224; }
        #riff-bar button { border: none; color: #fafafa; background: transparent; box-shadow: none;
            text-shadow: none; min-height: 28px; min-width: 20px; padding: 3px 8px; border-radius: 7px; }
        #riff-bar button:disabled { color: #93939b; opacity: 0.46; }
        #riff-bar button:hover { background: #343439; }
        #riff-bar button:active { background: #44444b; }
        #riff-bar button:focus { outline-color: #c893ff; }
        #riff-bar .subtitle { color: #c9c9d0; font-size: 11px; }
        #riff-bar .title { color: white; font-size: 14px; font-weight: 700; }
        #riff-bar button.audio { color: #d3aaff; font-size: 12px; font-weight: 700; }
        #riff-bar.covers button.audio { color: #ff8296; }
        #riff-bar.covers button:hover { background: #414145; }
    ") { eprintln!("Riff toolbar: {e}"); }
    if let Some(screen) = gdk::Screen::default() {
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    let add = |svg: &str, hint: &str, end: bool| {
        let button = gtk::Button::new();
        button.set_tooltip_text(Some(hint));
        let icon = gtk::gdk_pixbuf::PixbufLoader::new();
        icon.set_size(18, 18);
        let svg = svg.replace("currentColor", "#f0eff3");
        if icon.write(svg.as_bytes()).is_ok() && icon.close().is_ok() {
            let image = gtk::Image::from_pixbuf(icon.pixbuf().as_ref());
            button.set_image(Some(&image));
            button.set_always_show_image(true);
        } else {
            button.set_label(hint);
        }
        if end {
            bar.pack_end(&button);
        } else {
            bar.pack_start(&button);
        }
        button
    };
    macro_rules! icon {
        ($name:literal) => {
            include_str!(concat!("../../../ui/assets/", $name, ".svg"))
        };
    }
    let back = add(icon!("left"), "Назад  Alt+←", false);
    let forward = add(icon!("right"), "Вперёд  Alt+→", false);
    let reload = add(icon!("reload"), "Обновить страницу  Ctrl+R", false);
    let browser = add(icon!("profile"), "Вход в Deezer", false);
    let menu = add(icon!("settings"), "Настройки Riff  Ctrl+,", true);
    let mini = add(icon!("mini"), "Мини-плеер  Ctrl+M", true);
    let lyrics = add(icon!("lyrics"), "Текст песни в Deezer", true);
    let badge = gtk::Button::with_label("Звук");
    badge.set_tooltip_text(Some("Формат источника и таймер сна"));
    badge.style_context().add_class("audio");
    bar.pack_end(&badge);
    badge.connect_clicked(|_| emit(Event::Sound));
    let connect = |btn: &gtk::Button, handler: fn(&WebView)| {
        let weak = web.downgrade();
        btn.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade() {
                handler(&w);
            }
        });
    };
    connect(&back, |w| w.go_back());
    connect(&forward, |w| w.go_forward());
    connect(&reload, |w| w.reload());
    connect(&lyrics, |w| control(w, Control::Lyrics));
    browser.connect_clicked(|_| emit(Event::Browser));
    menu.connect_clicked(|_| emit(Event::Settings));
    mini.connect_clicked(|_| emit(Event::Mini));
    back.set_sensitive(false);
    forward.set_sensitive(false);
    let status = badge.downgrade();
    web.connect_load_changed(move |web, event| {
        back.set_sensitive(web.can_go_back());
        forward.set_sensitive(web.can_go_forward());
        let signed_area = web.uri().is_some_and(|s| is_player_url(&s));
        mini.set_sensitive(signed_area);
        lyrics.set_sensitive(signed_area);
        if !signed_area && let Some(status) = status.upgrade() {
            status.set_label("Звук");
        }
        if event == LoadEvent::Finished && signed_area {
            let view = web.clone();
            let remembered = last_arl.clone();
            glib::MainContext::default().spawn_local(async move {
                persist_auth_cookies(&view, &remembered).await;
            });
        }
    });
    (bar, badge)
}

fn observe(
    window: &gtk::Window,
    web: &WebView,
    bar: &gtk::HeaderBar,
    geometry: Rc<Cell<Geometry>>,
) {
    let title = bar.downgrade();
    web.connect_uri_notify(move |web| {
        let uri = web.uri().unwrap_or_default();
        diag_log("player", &format!("uri -> {}", redact_url_for_log(&uri)));
        if let Some(bar) = title.upgrade() {
            let host = url::Url::parse(&uri)
                .ok()
                .filter(|_| is_internal(&uri))
                .and_then(|url| url.host_str().map(str::to_owned));
            bar.set_subtitle(host.as_deref());
        }
        emit(page(&uri));
    });
    web.connect_web_process_terminated(|_, _| {
        emit(Event::Crashed);
        gtk::main_quit();
    });
    web.connect_load_failed(|_, _, _, err| {
        if err.matches(NetworkError::Cancelled)
            || err.matches(PolicyError::FrameLoadInterruptedByPolicyChange)
        {
            return true;
        }
        emit(Event::Failed);
        false
    });
    let weak = web.downgrade();
    window.connect_key_press_event(move |_, key| {
        use gdk::keys::constants as keys;
        let Some(web) = weak.upgrade() else {
            return Propagation::Proceed;
        };
        let held = key.state();
        let ctrl = held.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = held.contains(gdk::ModifierType::MOD1_MASK);
        match key.keyval() {
            keys::m if ctrl => emit(Event::Mini),
            keys::comma if ctrl => emit(Event::Settings),
            keys::r if ctrl => web.reload(),
            keys::F5 => web.reload(),
            keys::Left if alt => web.go_back(),
            keys::Right if alt => web.go_forward(),
            _ => return Propagation::Proceed,
        }
        Propagation::Stop
    });
    let last = geometry.clone();
    window.connect_size_allocate(move |window, _| {
        let (width, height) = window.size();
        let mut current = last.get();
        current.maximized = window.is_maximized();
        if !current.maximized && width >= 720 && height >= 480 {
            current.width = width as u32;
            current.height = height as u32;
        }
        last.set(current.bounded());
    });
    window.connect_delete_event(move |_, _| {
        emit(Event::Geometry(geometry.get()));
        emit(Event::Close);
        Propagation::Stop
    });
}

fn control(web: &WebView, action: Control) {
    if web.uri().is_some_and(|uri| is_player_url(&uri)) {
        web.evaluate_javascript(
            &control_script(action),
            None,
            None,
            gio::Cancellable::NONE,
            |_| {},
        );
    }
}

fn sample(web: &WebView, script: &str, callback: impl FnOnce(Playback) + 'static) {
    let weak = web.downgrade();
    web.evaluate_javascript(script, None, None, gio::Cancellable::NONE, move |result| {
        let mut info = result
            .ok()
            .and_then(|v| v.to_json(0))
            .and_then(|s| parse_snapshot(&s))
            .unwrap_or_default();
        if let Some(web) = weak.upgrade() {
            if !web.uri().is_some_and(|uri| is_player_url(&uri)) {
                info = Playback::default();
            } else if !info.blocked && info.state == Transport::Unknown && web.is_playing_audio() {
                info.state = Transport::Playing;
            }
        }
        callback(info);
    });
}

#[allow(clippy::too_many_arguments)]
fn wire_loop(
    window: &gtk::Window,
    web: &WebView,
    bar: &gtk::HeaderBar,
    badge: gtk::Button,
    state: Rc<RefCell<Sampling>>,
    geometry: Rc<Cell<Geometry>>,
    channel: (
        async_channel::Sender<Command>,
        async_channel::Receiver<Command>,
    ),
    initial_arl: Option<String>,
    initial_url: String,
    last_arl: Rc<RefCell<Option<String>>>,
) -> Result<()> {
    let (tx, rx) = channel;
    listen(move |command| tx.send_blocking(command).is_ok())?;
    let w = window.clone();
    let view = web.clone();
    let header = bar.clone();
    let s = state.clone();
    glib::MainContext::default().spawn_local(async move {
        if let Some(arl) = initial_arl {
            apply_arl(&view, &arl, &last_arl).await;
            view.load_uri(&initial_url);
        }
        while let Ok(command) = rx.recv().await {
            let update_bridge = matches!(command, Command::Quality(_) | Command::Theme(_));
            match command {
                Command::Show => {
                    s.borrow_mut().hidden = false;
                    w.show_all();
                    w.deiconify();
                    w.present();
                    view.grab_focus();
                }
                Command::Hide => {
                    emit(Event::Geometry(geometry.get()));
                    s.borrow_mut().hidden = true;
                    w.hide();
                }
                Command::Economy(on) => {
                    s.borrow_mut().save = on;
                    if let Some(settings) = WebViewExt::settings(&view) {
                        settings.set_enable_webgl(!on);
                    }
                }
                Command::Control(action) => control(&view, action),
                Command::Track(id) => {
                    if let Some(url) = s.borrow_mut().select(id) {
                        view.load_uri(&url);
                    }
                }
                Command::Login => {
                    s.borrow_mut().selection = None;
                    view.load_uri(riff_protocol::LOGIN);
                }
                Command::Authenticate(raw) => {
                    if let Some(arl) = parse_arl(&raw) {
                        s.borrow_mut().selection = None;
                        apply_arl(&view, &arl, &last_arl).await;
                        view.load_uri(&autolog_url(&arl));
                    }
                }
                Command::Logout => {
                    s.borrow_mut().selection = None;
                    *last_arl.borrow_mut() = None;
                    clear_cookies(&view).await;
                    view.load_uri("about:blank");
                }
                Command::Quality(rule) => {
                    s.borrow_mut().rule = rule;
                }
                Command::Theme(theme) => {
                    s.borrow_mut().theme = theme;
                    set_theme(&header, theme);
                }
                Command::Hibernate => {
                    if s.borrow().hidden && view.uri().is_some_and(|uri| is_player_url(&uri)) {
                        let s2 = s.clone();
                        sample(
                            &view,
                            &snapshot_script(true, true, s.borrow().rule, s.borrow().theme),
                            move |info| {
                                if s2.borrow().hidden && info.state == Transport::Paused {
                                    emit(Event::Hibernating);
                                    gtk::main_quit();
                                }
                            },
                        );
                    }
                }
                Command::Quit => {
                    gtk::main_quit();
                    break;
                }
            }
            if update_bridge && let Some(content) = view.user_content_manager() {
                install_bridge(&content, s.borrow().rule, s.borrow().theme);
            }
            if view.uri().is_some_and(|uri| is_player_url(&uri)) {
                view.evaluate_javascript(
                    &s.borrow().configure_script(),
                    None,
                    None,
                    gio::Cancellable::NONE,
                    |_| {},
                );
            }
            s.borrow_mut().refresh();
        }
    });
    let weak = web.downgrade();
    glib::timeout_add_local(Duration::from_secs(1), move || {
        let Some(web) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if web.uri().is_some_and(|uri| is_player_url(&uri)) && !web.is_loading() {
            let script = state.borrow_mut().begin(Instant::now());
            if let Some(script) = script {
                let state = state.clone();
                let badge = badge.clone();
                sample(&web, &script, move |info| {
                    state.borrow_mut().pending = false;
                    if info.blocked
                        || state.borrow().selection.is_some_and(|(id, _)| {
                            info.track_id == Some(id) && info.state == Transport::Playing
                        })
                    {
                        state.borrow_mut().selection = None;
                    }
                    let text = if info.format == riff_protocol::Format::Unknown {
                        "Звук"
                    } else {
                        info.format.name()
                    };
                    if badge.label().as_deref() != Some(text) {
                        badge.set_label(text);
                    }
                    emit(Event::Snapshot(info));
                });
            }
        }
        glib::ControlFlow::Continue
    });
    Ok(())
}
