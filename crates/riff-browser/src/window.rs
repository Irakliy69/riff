use crate::{pipe::Pipe, profile::Profile};
use anyhow::{Context, Result, ensure};
use riff_protocol::{Control, Launch, MAX_FRAME, Playback, player_script};
use serde_json::{Value, json};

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
    pub(crate) fn new(profile: &'a Profile, launch: &Launch) -> Result<Self> {
        let mut pipe = Pipe::launch(profile.player())?;
        let geometry = launch.geometry.bounded();
        let info = pipe.request(
            "Target.createTarget",
            json!({
                "url":"about:blank", "newWindow":true, "windowState":"minimized",
                "width":geometry.width, "height":geometry.height,
            }),
            None,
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
        // Install before the player creates its first media element. The
        // script immediately returns in subframes or outside the music site.
        view.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source":source}),
        )?;
        view.visit(&profile.home())?;
        Ok(view)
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
        // Chrome defers loading a new media element in a minimized tab
        // until its document becomes active. Keep just the music target
        // active without raising the OS window over Riff. The independent
        // sign-in process never receives these commands.
        self.call(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled":!visible}),
        )?;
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
        if url.is_empty() || url == "about:blank" {
            return Ok(Page::Loading);
        }
        Ok(if self.profile.is_player(url) {
            Page::Music
        } else {
            Page::Outside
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
    Outside,
}
