//! Windows and macOS use the web runtime supplied by the operating system.
use super::*;
use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use riff_protocol::{
    Geometry, PERSISTED_AUTH_COOKIES, Transport, autolog_url, diag_log, external_link,
    is_identity_provider, is_internal, parse_arl, redact_url_for_log,
};
use std::sync::Arc;
use tao::{
    dpi::LogicalSize,
    event::{Event as NativeEvent, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Window, WindowBuilder},
};
use wry::{
    NewWindowResponse, PageLoadEvent, PermissionResponse, WebContext, WebView, WebViewBuilder,
};

#[derive(Debug)]
enum Message {
    Command(Command),
    Menu(String),
    Navigate(String),
    Authenticate(String),
    Load(bool),
    Sample(u64, Playback, bool),
}

fn menu(window: &Window, proxy: EventLoopProxy<Message>) -> Result<Menu> {
    let item = |id: &str, title: &str| MenuItem::with_id(id, title, true, None);
    let riff = Submenu::with_items(
        "Riff",
        true,
        &[
            &item("mini", "Мини-плеер"),
            &item("audio", "Звук и FLAC"),
            &item("theme", "Оформление"),
            &item("settings", "Настройки"),
            &item("browser", "Вход в Deezer"),
            &PredefinedMenuItem::separator(),
            &item("exit", "Выйти из Riff"),
        ],
    )?;
    let edit = Submenu::with_items(
        "Правка",
        true,
        &[
            &PredefinedMenuItem::undo(Some("Отменить")),
            &PredefinedMenuItem::cut(Some("Вырезать")),
            &PredefinedMenuItem::copy(Some("Копировать")),
            &PredefinedMenuItem::paste(Some("Вставить")),
            &PredefinedMenuItem::select_all(Some("Выделить всё")),
        ],
    )?;
    let nav = Submenu::with_items(
        "Плеер",
        true,
        &[
            &item("back", "Назад"),
            &item("forward", "Вперёд"),
            &item("reload", "Обновить страницу"),
            &PredefinedMenuItem::separator(),
            &item("play", "Пуск / пауза"),
            &item("prev", "Предыдущий трек"),
            &item("next", "Следующий трек"),
            &item("like", "Мне нравится"),
            &item("lyrics", "Текст песни"),
        ],
    )?;
    let menu = Menu::with_items(&[&riff, &edit, &nav])?;
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        // SAFETY: this live Tao window and the menu share the UI thread.
        unsafe {
            menu.init_for_hwnd(window.hwnd())?;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = window;
        menu.init_for_nsapp();
    }
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = proxy.send_event(Message::Menu(event.id.0));
    })));
    Ok(menu)
}

fn create_webview(
    window: &Window,
    context: &mut WebContext,
    launch: &Launch,
    proxy: EventLoopProxy<Message>,
) -> Result<WebView> {
    let nav = proxy.clone();
    let auth_nav = proxy.clone();
    let deep_nav = proxy.clone();
    let owned_initial = launch.initial_url();
    let initial_url = if launch.arl.is_some() {
        "about:blank"
    } else {
        owned_initial.as_str()
    };
    let builder = WebViewBuilder::new_with_web_context(context)
        .with_url(initial_url)
        .with_background_color((24, 22, 33, 255))
        .with_autoplay(true)
        .with_devtools(false)
        .with_permission_handler(|_| PermissionResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_initialization_script_for_main_only(bridge(launch.quality, launch.theme), true)
        .with_navigation_handler(move |url| {
            if url
                .get(..9)
                .is_some_and(|p| p.eq_ignore_ascii_case("deezer://"))
            {
                if let Some(arl) = parse_arl(&url) {
                    let _ = auth_nav.send_event(Message::Authenticate(arl));
                } else if let Some(rest) = url.get(9..) {
                    let target = format!("https://{rest}");
                    if is_internal(&target) {
                        let _ = deep_nav.send_event(Message::Navigate(target));
                    }
                }
                return false;
            }
            if is_internal(&url) || url == "about:blank" {
                return true;
            }
            diag_log(
                "player",
                &format!("blocked_navigation uri={}", redact_url_for_log(&url)),
            );
            // Wry does not expose a trusted user-gesture flag here. Do not let
            // redirects open arbitrary browser tabs.
            if is_identity_provider(&url) {
                emit(Event::Browser);
            }
            false
        })
        .with_new_window_req_handler(move |url, _| {
            if url
                .get(..9)
                .is_some_and(|p| p.eq_ignore_ascii_case("deezer://"))
            {
                if let Some(arl) = parse_arl(&url) {
                    let _ = nav.send_event(Message::Authenticate(arl));
                } else if let Some(rest) = url.get(9..) {
                    let target = format!("https://{rest}");
                    if is_internal(&target) {
                        let _ = nav.send_event(Message::Navigate(target));
                    }
                }
            } else if is_internal(&url) {
                let _ = nav.send_event(Message::Navigate(url));
            } else if is_identity_provider(&url) {
                emit(Event::Browser);
            } else if external_link(&url).is_some() {
                emit(Event::External(url));
            }
            NewWindowResponse::Deny
        })
        .with_on_page_load_handler(move |status, url| {
            let finished = matches!(status, PageLoadEvent::Finished);
            diag_log(
                "player",
                &format!(
                    "load {} -> {}",
                    if finished { "done" } else { "start" },
                    redact_url_for_log(&url)
                ),
            );
            emit(page(&url));
            let _ = proxy.send_event(Message::Load(finished));
        });
    #[cfg(target_os = "windows")]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_browser_accelerator_keys(false)
    };
    Ok(builder.build(window)?)
}

fn clear_cookies(web: &WebView) {
    if let Ok(cookies) = web.cookies() {
        for cookie in cookies {
            let _ = web.delete_cookie(&cookie);
        }
    }
}

fn apply_arl(web: &WebView, arl: &str) {
    clear_cookies(web);
    let cookie = wry::cookie::Cookie::build(("arl", arl))
        .domain(".deezer.com")
        .path("/")
        .secure(true)
        .http_only(true)
        .build();
    let _ = web.set_cookie(&cookie);
    diag_log(
        "player",
        &format!("apply_arl len={} -> autolog_url", arl.len()),
    );
}

fn persist_auth_cookies(web: &WebView, last_arl: &mut Option<String>) {
    let Ok(cookies) = web.cookies() else {
        return;
    };
    let expires =
        wry::cookie::time::OffsetDateTime::now_utc() + wry::cookie::time::Duration::days(180);
    let mut has_jwt = false;
    let mut has_arl = false;
    for cookie in cookies {
        let Some(domain) = cookie.domain() else {
            continue;
        };
        if domain != "deezer.com" && !domain.ends_with(".deezer.com") {
            continue;
        }
        let name = cookie.name();
        if matches!(name, "jwt" | "jwt-Deezer") {
            has_jwt = true;
        }
        if name == "arl" {
            has_arl = true;
            if !cookie.value().is_empty() {
                *last_arl = Some(cookie.value().to_owned());
            }
        }
        if PERSISTED_AUTH_COOKIES.contains(&name)
            && cookie.expires_datetime().is_none()
            && cookie.max_age().is_none()
        {
            let mut builder = wry::cookie::Cookie::build((name, cookie.value()))
                .domain(domain)
                .path(cookie.path().unwrap_or("/"))
                .expires(expires);
            if let Some(secure) = cookie.secure() {
                builder = builder.secure(secure);
            }
            if let Some(http_only) = cookie.http_only() {
                builder = builder.http_only(http_only);
            }
            if let Some(same_site) = cookie.same_site() {
                builder = builder.same_site(same_site);
            }
            let _ = web.set_cookie(&builder.build());
        }
    }
    if has_jwt
        && !has_arl
        && let Some(arl) = last_arl.as_deref()
    {
        let restored = wry::cookie::Cookie::build(("arl", arl))
            .domain(".deezer.com")
            .path("/")
            .secure(true)
            .http_only(true)
            .expires(expires)
            .build();
        let _ = web.set_cookie(&restored);
    }
}

fn control(web: &WebView, action: Control) {
    if web.url().is_ok_and(|s| is_player_url(&s)) {
        let _ = web.evaluate_script(&control_script(action));
    }
}

fn evaluate(
    web: &WebView,
    script: &str,
    proxy: EventLoopProxy<Message>,
    generation: u64,
    hibernate: bool,
) -> bool {
    web.evaluate_script_with_callback(script, move |raw| {
        let info = parse_snapshot(&raw).unwrap_or_default();
        let _ = proxy.send_event(Message::Sample(generation, info, hibernate));
    })
    .is_ok()
}

pub(super) fn run(launch: Launch) -> Result<()> {
    let event_loop = EventLoopBuilder::<Message>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let mut geometry = launch.geometry.bounded();
    let window = WindowBuilder::new()
        .with_title("Riff · Deezer")
        .with_min_inner_size(LogicalSize::new(720, 480))
        .with_inner_size(LogicalSize::new(geometry.width, geometry.height))
        .with_visible(!launch.hidden)
        .with_maximized(geometry.maximized)
        .build(&event_loop)?;
    let menu = menu(&window, proxy.clone())?;
    let mut context = WebContext::new(Some(profile_dir()?));
    let mut last_arl = launch.arl.as_deref().and_then(parse_arl);
    let web = create_webview(&window, &mut context, &launch, proxy.clone())?;
    if let Some(arl) = last_arl.as_deref() {
        apply_arl(&web, arl);
        let _ = web.load_url(&launch.initial_url());
    }
    let input = proxy.clone();
    listen(move |command| input.send_event(Message::Command(command)).is_ok())?;

    let mut state = Sampling::new(&launch);
    let mut loaded = false;
    let mut generation = 0u64;
    let mut last_page = None;
    let mut next = Instant::now();
    emit(Event::Ready);
    event_loop.run(move |event, _, flow| {
        // Keep the menu and the web context alive for the life of this window.
        let _keep_alive = (&menu, &context);
        match event {
            NativeEvent::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                emit(Event::Geometry(geometry));
                emit(Event::Close);
            }
            NativeEvent::WindowEvent {
                event: WindowEvent::Resized(size),
                ..
            } => {
                let size = size.to_logical::<u32>(window.scale_factor());
                geometry.maximized = window.is_maximized();
                if !geometry.maximized
                    && !window.is_minimized()
                    && size.width >= 720
                    && size.height >= 480
                {
                    geometry = Geometry {
                        width: size.width,
                        height: size.height,
                        maximized: false,
                    }
                    .bounded();
                }
            }
            NativeEvent::UserEvent(Message::Command(command)) => {
                match command {
                    Command::Show => {
                        state.hidden = false;
                        window.set_visible(true);
                        window.set_minimized(false);
                        window.set_focus();
                        let _ = web.set_visible(true);
                        let _ = web.focus();
                    }
                    Command::Hide => {
                        emit(Event::Geometry(geometry));
                        state.hidden = true;
                        window.set_visible(false);
                        let _ = web.set_visible(false);
                    }
                    Command::Control(action) => control(&web, action),
                    Command::Track(id) => {
                        if let Some(url) = state.select(id) {
                            let _ = web.load_url(&url);
                        }
                    }
                    Command::Login => {
                        state.selection = None;
                        let _ = web.load_url(riff_protocol::LOGIN);
                    }
                    Command::Authenticate(raw) => {
                        if let Some(arl) = parse_arl(&raw) {
                            state.selection = None;
                            last_arl = Some(arl.clone());
                            apply_arl(&web, &arl);
                            let _ = web.load_url(&autolog_url(&arl));
                        }
                    }
                    Command::Logout => {
                        state.selection = None;
                        last_arl = None;
                        clear_cookies(&web);
                        let _ = web.clear_all_browsing_data();
                        let _ = web.load_url("about:blank");
                    }
                    Command::Economy(on) => state.save = on,
                    Command::Quality(rule) => state.rule = rule,
                    Command::Theme(theme) => state.theme = theme,
                    Command::Hibernate => {
                        if state.hidden && loaded && web.url().is_ok_and(|s| is_player_url(&s)) {
                            evaluate(
                                &web,
                                &snapshot_script(true, true, state.rule, state.theme),
                                proxy.clone(),
                                generation,
                                true,
                            );
                        }
                    }
                    Command::Quit => {
                        emit(Event::Geometry(geometry));
                        *flow = ControlFlow::Exit;
                        return;
                    }
                }
                if web.url().is_ok_and(|s| is_player_url(&s)) {
                    let _ = web.evaluate_script(&state.configure_script());
                }
                state.refresh();
            }
            NativeEvent::UserEvent(Message::Menu(id)) => match id.as_str() {
                "mini" => emit(Event::Mini),
                "audio" => emit(Event::Sound),
                "theme" => emit(Event::Appearance),
                "settings" => emit(Event::Settings),
                "browser" => emit(Event::Browser),
                "exit" => emit(Event::Exit),
                "back" => {
                    let _ = web.go_back();
                }
                "forward" => {
                    let _ = web.go_forward();
                }
                "reload" => {
                    let _ = web.reload();
                }
                "play" => control(&web, Control::Toggle),
                "prev" => control(&web, Control::Previous),
                "next" => control(&web, Control::Next),
                "like" => control(&web, Control::Favorite),
                "lyrics" => control(&web, Control::Lyrics),
                _ => {}
            },
            NativeEvent::UserEvent(Message::Navigate(url)) => {
                let _ = web.load_url(&url);
            }
            NativeEvent::UserEvent(Message::Authenticate(arl)) => {
                state.selection = None;
                last_arl = Some(arl.clone());
                apply_arl(&web, &arl);
                let _ = web.load_url(&autolog_url(&arl));
            }
            NativeEvent::UserEvent(Message::Load(complete)) => {
                loaded = complete;
                generation = generation.wrapping_add(1);
                state.pending = false;
                if web.url().is_ok_and(|s| is_player_url(&s)) {
                    if complete {
                        persist_auth_cookies(&web, &mut last_arl);
                    }
                    let _ = web.evaluate_script(&state.configure_script());
                }
                state.refresh();
            }
            NativeEvent::UserEvent(Message::Sample(id, info, hibernate)) if id == generation => {
                if !hibernate {
                    state.pending = false;
                }
                if loaded && web.url().is_ok_and(|s| is_player_url(&s)) {
                    if info.blocked
                        || state.selection.is_some_and(|(id, _)| {
                            info.track_id == Some(id) && info.state == Transport::Playing
                        })
                    {
                        state.selection = None;
                    }
                    if hibernate && state.hidden && info.state == Transport::Paused {
                        emit(Event::Geometry(geometry));
                        emit(Event::Hibernating);
                        *flow = ControlFlow::Exit;
                        return;
                    }
                    emit(Event::Snapshot(info));
                }
            }
            NativeEvent::MainEventsCleared if next <= Instant::now() => {
                let now = Instant::now();
                next = now + Duration::from_secs(1);
                if loaded && let Ok(url) = web.url() {
                    let current = page(&url);
                    if last_page.as_ref() != Some(&current) {
                        emit(current.clone());
                        last_page = Some(current);
                    }
                    if is_player_url(&url)
                        && let Some(script) = state.begin(now)
                        && !evaluate(&web, &script, proxy.clone(), generation, false)
                    {
                        state.pending = false;
                    }
                }
            }
            _ => {}
        }
        *flow = ControlFlow::WaitUntil(next);
    })
}
