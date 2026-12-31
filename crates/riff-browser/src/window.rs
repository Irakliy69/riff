use crate::{pipe::Pipe, profile::Profile};
use anyhow::{Context, Result, ensure};
use riff_protocol::{Control, Launch, MAX_FRAME, Playback, player_script};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::AtomicBool};

/// Own exactly one new target in the playback browser. Never enumerate
/// tabs, connect to another process, inspect network traffic or attach to
/// a sign-in window. Only allow the fixed player actions and bounded data.
pub(crate) struct Window<'a> {
    pipe: Pipe,
    profile: &'a Profile,
    session: String,
    target: String,
    window: i64,
    pub(crate) minimized: bool,
}

impl<'a> Window<'a> {
    pub(crate) fn new(
        profile: &'a Profile,
        launch: &Launch,
        stopped: Arc<AtomicBool>,
    ) -> Result<Self> {
        let geometry = launch.geometry.bounded();
        let (mut pipe, info) = Pipe::open(
            || profile.player(),
            json!({
                "url":"about:blank", "newWindow":true, "windowState":"minimized",
                "width":geometry.width, "height":geometry.height,
            }),
            stopped,
        )?;
        let target = info["targetId"]
            .as_str()
            .context("missing player target")?
            .to_owned();
        let attached = pipe.request(
            "Target.attachToTarget",
            json!({"targetId":target,"flatten":true}),
            None,
        )?;
        let session = attached["sessionId"]
            .as_str()
            .context("missing player session")?
            .to_owned();
        let info = pipe.request(
            "Browser.getWindowForTarget",
            json!({"targetId":target}),
            None,
        )?;
        let window = info["windowId"].as_i64().context("missing player window")?;
        let mut view = Self {
            pipe,
            profile,
            session,
            target,
            window,
            minimized: true,
        };
        let source = profile.script(player_script(launch.quality, launch.theme));
        view.call("Page.enable", json!({}))?;
        // Chrome may defer loading a new media element when the user
        // minimizes the window in the OS. Keep just this music target
        // active throughout its lifetime, including after a Family switch.
        view.call(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled":true}),
        )?;
        // Install before the player creates its first media element. The
        // script immediately returns in subframes or outside the music site.
        view.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source":source}),
        )?;
        Ok(view)
    }

    pub(crate) fn open_home(&mut self) -> Result<()> {
        self.visit(&self.profile.home())
    }

    fn call(&mut self, method: &'static str, params: Value) -> Result<Value> {
        self.pipe.request(method, params, Some(&self.session))
    }

    fn visit(&mut self, url: &str) -> Result<()> {
        let result = self.call("Page.navigate", json!({"url":url}))?;
        ensure!(
            result.get("errorText").is_none(),
            "could not load the player"
        );
        Ok(())
    }

    pub(crate) fn open_song(&mut self, options: &Launch, song: u64) -> Result<()> {
        let url = options
            .audio
            .selection_url(song)
            .context("invalid song id")?;
        self.visit(&self.profile.address(&url))
    }

    pub(crate) fn show(&mut self, visible: bool) -> Result<()> {
        self.pipe.request(
            "Browser.setWindowBounds",
            json!({
                "windowId":self.window,
                "bounds":{"windowState":if visible {"normal"} else {"minimized"}}
            }),
            None,
        )?;
        if visible {
            self.call("Page.bringToFront", json!({}))?;
        }
        self.minimized = !visible;
        Ok(())
    }

    pub(crate) fn running(&mut self) -> bool {
        self.pipe.running()
    }

    // Only check the host of the one window we just created. Avoid sending
    // controls during navigation or when a login page has taken its place.
    pub(crate) fn page(&mut self) -> Result<Page> {
        let info = self.pipe.request(
            "Target.getTargetInfo",
            json!({"targetId":self.target}),
            None,
        )?;
        let url = info["targetInfo"]["url"].as_str().unwrap_or("");
        Ok(if self.profile.is_player(url) {
            Page::Music
        } else {
            other_page(url)
        })
    }

    fn evaluate(&mut self, script: String) -> Result<Value> {
        // An early navigation can replace the execution context. A later
        // sample will retry it, without replaying the previous command.
        let result = self.call(
            "Runtime.evaluate",
            json!({
                "expression":script, "returnByValue":true, "silent":true,
                "userGesture":false, "timeout":1800,
            }),
        )?;
        Ok(result["result"]["value"].clone())
    }

    pub(crate) fn control(&mut self, control: Control) -> Result<()> {
        let action = serde_json::to_string(&control)?;
        self.evaluate(format!("window.__riff?.({action})"))?;
        Ok(())
    }

    pub(crate) fn sample(
        &mut self,
        settings: &Launch,
        account: Option<Option<u64>>,
        song: Option<u64>,
    ) -> Result<Option<Playback>> {
        let audio = if let Some(id) = account {
            let mut audio = json!(settings.audio);
            audio["profile"] = json!(id);
            audio
        } else {
            json!({"settling":true})
        };
        let args = format!(
            "{},{},{},{},{}",
            settings.economy,
            self.minimized,
            json!(settings.quality),
            json!(settings.theme),
            audio
        );
        let prepare = match (account, song) {
            (Some(_), Some(id)) => format!(
                "window.__riff?.('configure',{args});window.__riff?.({{select:{id}}},{args});"
            ),
            _ => String::new(),
        };
        let raw = self.evaluate(format!("{prepare}window.__riff?.('snapshot',{args})"))?;
        if raw.is_null() || serde_json::to_vec(&raw)?.len() > MAX_FRAME {
            return Ok(None);
        }
        Ok(serde_json::from_value::<Playback>(raw)
            .ok()
            .map(Playback::sanitized))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    Loading,
    Music,
    Login,
    Outside,
}

fn other_page(url: &str) -> Page {
    if riff_protocol::is_sign_in_page(url) {
        Page::Login
    } else if url.is_empty() || url == "about:blank" || riff_protocol::is_internal(url) {
        // A Deezer redirect can temporarily pass through the account host.
        Page::Loading
    } else {
        // Network errors and unrelated pages are not proof of logout.
        Page::Outside
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_deezer_sign_in_page_can_signal_logout() {
        assert_eq!(other_page(riff_protocol::LOGIN), Page::Login);
        assert_eq!(
            other_page("https://account.deezer.com/fr/login"),
            Page::Login
        );
        for url in ["", "about:blank", "https://account.deezer.com/redirect"] {
            assert_eq!(other_page(url), Page::Loading);
        }
        for url in [
            "chrome-error://chromewebdata/",
            "https://account.deezer.com.example.org/en/login/",
            "https://accounts.google.com/",
            "http://account.deezer.com/en/login/",
        ] {
            assert_eq!(other_page(url), Page::Outside);
        }
    }
}
