#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod artwork;
mod browser;
mod catalog;
mod controller;
mod desktop;
mod dj;
mod dj_analysis;
mod engine;
mod local;
mod music;
mod resume;
mod settings;
mod shortcuts;
mod updates;
mod views;

use anyhow::Result;
use riff_protocol::{AudioReport, Control, Event};
use std::time::Duration;

slint::include_modules!();

type Sender = async_channel::Sender<Message>;

enum Message {
    Action(String),
    Choice(String),
    Timer(i32),
    Seek(f32),
    Control(Control),
    Media(playwire::Event),
    Player(u64, Event),
    Ended(u64),
    LocalChanged,
    LocalProgress,
    Dj(dj::Event),
    Tick,
    Memory(Option<player_memory::TreeSnapshot>),
    Update(updates::Response),
    UpdateSource(String),
    Probe(Option<AudioReport>),
    Cover(u64, std::path::PathBuf),
    Catalog(catalog::ResultEvent),
    Music(music::Input),
    Volume(f32),
    PickerClosed,
    LinkReady(u64),
    LinkFocus(u64),
}

fn main() -> Result<()> {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--version" | "-V") => {
            println!(
                "Riff {} ({})",
                updates::VERSION,
                updates::REPOSITORY.unwrap_or("local")
            );
            return Ok(());
        }
        Some("--probe-flac") => {
            let result = engine::probe_flac()?;
            println!("{}", serde_json::to_string(&result)?);
            anyhow::ensure!(
                result.passes(),
                "FLAC reference or MSE compatibility check failed"
            );
            return Ok(());
        }
        Some("--export-link") => {
            println!("{}", browser::export()?.display());
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!(
                "Riff {}   --tray | --player | --settings | --check-updates | --probe-flac | --export-link | --version",
                updates::VERSION
            );
            return Ok(());
        }
        _ => {}
    }
    let Some(profile) = settings::Profile::open()? else {
        return Ok(());
    };
    let (tx, rx) = async_channel::bounded(48);
    let mut app = controller::Controller::new(profile, tx.clone())?;
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(1),
        move || {
            let _ = tx.try_send(Message::Tick);
        },
    );
    let _task = slint::spawn_local(async move {
        app.start(arg.as_deref());
        while let Ok(message) = rx.recv().await {
            if !app.handle(message) {
                break;
            }
        }
        rx.close();
        app.shutdown();
        let _ = slint::quit_event_loop();
    })?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}
