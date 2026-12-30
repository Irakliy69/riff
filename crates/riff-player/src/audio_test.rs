//! Standalone, offline FLAC self-test using the real OS web engine.
//! This process has no Deezer session, never requests audio and never plays sound.
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};

fn document() -> String {
    let encoded = STANDARD.encode(include_bytes!("../assets/probe.flac"));
    let container = STANDARD.encode(include_bytes!("../assets/probe.mp4"));
    include_str!("probe.html")
        .replace("{{FLAC}}", &encoded)
        .replace("{{MP4}}", &container)
}

fn report(title: &str) -> bool {
    if title.len() > 256 || !title.starts_with("RIFF:") {
        return false;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&title[5..])
        && value["exact"].is_boolean()
    {
        println!("{value}");
        return true;
    }
    false
}

#[cfg(target_os = "linux")]
pub(crate) fn run() -> Result<()> {
    use webkit2gtk::{SettingsExt, WebContext, WebContextExt, WebView, WebViewExt};
    gtk::init()?;
    let context = WebContext::new_ephemeral();
    context.set_sandbox_enabled(true);
    let web = WebView::builder().web_context(&context).build();
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    gtk::prelude::ContainerExt::add(&window, &web);
    if let Some(settings) = web.settings() {
        settings.set_enable_mediasource(true);
    }
    web.connect_title_notify(|web| {
        if web.title().is_some_and(|s| report(&s)) {
            gtk::main_quit();
        }
    });
    // An opaque about:blank origin cannot open a MediaSource blob on WebKit.
    // This reserved base URL is never loaded. The HTML and MP4 are inline.
    web.load_html(&document(), Some("https://riff.invalid/"));
    glib::timeout_add_seconds_local_once(12, gtk::main_quit);
    gtk::main();
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn run() -> Result<()> {
    use tao::{
        event::Event,
        event_loop::{ControlFlow, EventLoopBuilder},
        window::WindowBuilder,
    };
    use wry::WebViewBuilder;
    let events = EventLoopBuilder::<()>::with_user_event().build();
    let window = WindowBuilder::new().with_visible(false).build(&events)?;
    let proxy = events.create_proxy();
    let builder = WebViewBuilder::new()
        .with_incognito(true)
        .with_document_title_changed_handler(move |title| {
            if report(&title) {
                let _ = proxy.send_event(());
            }
        });
    #[cfg(windows)]
    let builder = builder.with_html(document());
    let web = builder.build(&window)?;
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSString, NSURL};
        use wry::WebViewExtMacOS;
        // WKWebView also needs a non-opaque origin to resolve the local MSE blob.
        let base = NSURL::URLWithString(&NSString::from_str("https://riff.invalid/"));
        // SAFETY: this WKWebView was created on the same main thread above.
        // Both arguments are valid during the call, the HTML is compiled in,
        // and the reserved base URL is never requested.
        unsafe {
            web.webview().loadHTMLString_baseURL(
                &NSString::from_str(&document()),
                base.as_deref(),
            );
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    events.run(move |event, _, flow| {
        let _keep_alive = (&web, &window);
        *flow = if matches!(event, Event::UserEvent(())) || std::time::Instant::now() >= deadline {
            ControlFlow::Exit
        } else {
            ControlFlow::WaitUntil(deadline)
        }
    })
}
