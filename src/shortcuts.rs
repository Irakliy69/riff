//! Window shortcuts are matched by physical key so they also work with the
//! Russian keyboard layout. System-wide hotkeys are managed by desktop.rs.
use crate::{Message, Sender, Studio};
use slint::winit_030::{
    EventResult, WinitWindowAccessor,
    winit::{
        event::{ElementState, WindowEvent},
        keyboard::{KeyCode, ModifiersState, PhysicalKey},
    },
};

#[derive(Default, Debug, Clone, Copy)]
struct Context {
    mini: bool,
    editing: bool,
    overlay: bool,
    tab_focus: bool,
}

fn binding(key: KeyCode, mods: ModifiersState, ctx: Context) -> Option<&'static str> {
    use KeyCode::*;
    if key == Escape {
        return Some(if ctx.mini { "mini-close" } else { "dismiss" });
    }
    if ctx.overlay {
        return None;
    }
    let primary = if cfg!(target_os = "macos") {
        ModifiersState::SUPER
    } else {
        ModifiersState::CONTROL
    };
    if mods == primary && !ctx.mini {
        match key {
            KeyK | KeyF => return Some("focus-search"),
            Comma => return Some("settings"),
            _ => {}
        }
    }
    if ctx.editing {
        return None;
    }
    if mods == primary {
        return match key {
            KeyM => Some("mini"),
            KeyJ if !ctx.mini => Some("queue"),
            KeyD if !ctx.mini => Some("dj"),
            KeyS if !ctx.mini => Some("shuffle"),
            KeyL if !ctx.mini => Some("like"),
            Comma => Some("settings"),
            Digit1 if !ctx.mini => Some("home"),
            Digit2 if !ctx.mini => Some("favorites"),
            Digit3 if !ctx.mini => Some("history"),
            Digit4 if !ctx.mini => Some("open-dj"),
            Digit5 if !ctx.mini => Some("queue"),
            ArrowLeft => Some("prev"),
            ArrowRight => Some("next"),
            ArrowUp => Some("volume-up"),
            ArrowDown => Some("volume-down"),
            BracketLeft if !ctx.mini => Some("back-page"),
            BracketRight if !ctx.mini => Some("forward-page"),
            _ => None,
        };
    }
    if mods == primary | ModifiersState::SHIFT && key == KeyM {
        return Some("mute");
    }
    if !ctx.mini && mods == ModifiersState::ALT {
        return match key {
            ArrowLeft => Some("back-page"),
            ArrowRight => Some("forward-page"),
            _ => None,
        };
    }
    // Leave Space and arrows to accessible buttons and sliders after Tab.
    if mods.is_empty() && !ctx.tab_focus {
        return match key {
            Space => Some("play"),
            ArrowLeft => Some("seek-back"),
            ArrowRight => Some("seek-forward"),
            _ => None,
        };
    }
    None
}

pub fn install(window: &slint::Window, tx: &Sender, studio: Option<slint::Weak<Studio>>) {
    let tx = tx.clone();
    let mut mods = ModifiersState::empty();
    let mut ctx = Context {
        mini: studio.is_none(),
        ..Default::default()
    };
    window.on_winit_window_event(move |_, event| {
        match event {
            WindowEvent::ModifiersChanged(value) => mods = value.state(),
            WindowEvent::Focused(false) => mods = ModifiersState::empty(),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => {
                if ctx.tab_focus
                    && let Some(view) = studio.as_ref().and_then(slint::Weak::upgrade)
                {
                    view.invoke_reset_focus();
                }
                ctx.tab_focus = false;
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let PhysicalKey::Code(key) = event.physical_key else {
                    return EventResult::Propagate;
                };
                if let Some(view) = studio.as_ref().and_then(slint::Weak::upgrade) {
                    if view.get_neutral_focus() || ctx.overlay && !view.get_overlay_open() {
                        // Navigation may have destroyed a focused row, button or sheet.
                        ctx.tab_focus = false;
                    }
                    ctx.editing = view.get_search_active();
                    ctx.overlay = view.get_overlay_open();
                }
                if key == KeyCode::Tab {
                    ctx.tab_focus = true;
                } else if key == KeyCode::Escape {
                    ctx.tab_focus = false;
                }
                if let Some(name) = binding(key, mods, ctx) {
                    if matches!(name, "settings" | "focus-search") {
                        ctx.tab_focus = false;
                    }
                    // This batch of OS events may already include typed text.
                    if name == "focus-search"
                        && let Some(view) = studio.as_ref().and_then(slint::Weak::upgrade)
                    {
                        view.invoke_focus_search();
                        return EventResult::PreventDefault;
                    }
                    if !event.repeat
                        || matches!(
                            name,
                            "volume-up" | "volume-down" | "seek-forward" | "seek-back"
                        )
                    {
                        let _ = tx.try_send(Message::Action(name.to_owned()));
                    }
                    return EventResult::PreventDefault;
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyCode::*;

    const MOD: ModifiersState = if cfg!(target_os = "macos") {
        ModifiersState::SUPER
    } else {
        ModifiersState::CONTROL
    };

    #[test]
    fn typing_and_modal_actions_take_priority() {
        let editing = Context {
            editing: true,
            ..Default::default()
        };
        for key in [
            Space, ArrowLeft, ArrowRight, KeyM, KeyL, KeyJ, KeyD, KeyS, Digit1,
        ] {
            assert_eq!(binding(key, ModifiersState::empty(), editing), None);
            assert_eq!(binding(key, MOD, editing), None);
        }
        assert_eq!(binding(KeyK, MOD, editing), Some("focus-search"));
        assert_eq!(binding(KeyS, MOD, Context::default()), Some("shuffle"));
        assert_eq!(binding(KeyD, MOD, Context::default()), Some("dj"));
        let modal = Context {
            overlay: true,
            ..editing
        };
        for key in [KeyK, KeyF, Comma, KeyM, KeyJ] {
            assert_eq!(binding(key, MOD, modal), None);
        }
        assert_eq!(
            binding(Escape, ModifiersState::empty(), modal),
            Some("dismiss")
        );
    }

    #[test]
    fn navigation_media_and_accessibility_do_not_collide() {
        let app = Context::default();
        assert_eq!(
            binding(ArrowLeft, ModifiersState::ALT, app),
            Some("back-page")
        );
        assert_eq!(binding(ArrowLeft, MOD, app), Some("prev"));
        assert_eq!(binding(ArrowLeft, MOD | ModifiersState::ALT, app), None);
        assert_eq!(
            binding(ArrowLeft, ModifiersState::empty(), app),
            Some("seek-back")
        );
        assert_eq!(binding(Space, ModifiersState::empty(), app), Some("play"));
        let tab = Context {
            tab_focus: true,
            ..app
        };
        assert_eq!(binding(Space, ModifiersState::empty(), tab), None);
        assert_eq!(binding(ArrowLeft, ModifiersState::empty(), tab), None);
        let mini = Context { mini: true, ..app };
        assert_eq!(
            binding(Escape, ModifiersState::empty(), mini),
            Some("mini-close")
        );
        assert_eq!(binding(KeyK, MOD, mini), None);
        assert_eq!(binding(KeyJ, MOD, app), Some("queue"));
        assert_eq!(
            binding(KeyM, MOD | ModifiersState::SHIFT, app),
            Some("mute")
        );
    }
}
