// Linux integration test. Isolate X11, D-Bus, the app profile and the browser.
// Real Riff and Riff Link, synthetic account/profile pages and digital silence.
// No login data, audio service or private browser session is needed.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(import.meta.url);
if (process.argv[2] !== "--inside-xvfb") {
  const binary = resolve(process.argv[2] || "target/debug/riff");
  const run = spawnSync("xvfb-run", ["-a", "-s", "-screen 0 1440x900x24 -nolisten tcp",
    "dbus-run-session", "--", process.execPath, script, "--inside-xvfb", binary],
    { stdio: "inherit", timeout: 90000 });
  process.exit(run.status ?? 1);
}

const { chromium } = createRequire(import.meta.url)("playwright-core");
const workspace = await mkdtemp(join(tmpdir(), "riff-browser-"));
const env = { ...process.env, HOME: workspace, PATH: workspace + ":" + process.env.PATH,
  XDG_CONFIG_HOME: join(workspace, "config"), XDG_DATA_HOME: join(workspace, "data"),
  XDG_CACHE_HOME: join(workspace, "cache"), XDG_RUNTIME_DIR: join(workspace, "run"),
  SLINT_BACKEND: "winit-software", LANG: "C.UTF-8" };
delete env.WAYLAND_DISPLAY;
const config = join(env.XDG_CONFIG_HOME, "riff");
const data = join(env.XDG_DATA_HOME, "riff");
const ext = join(data, "Riff Link");
const xdo = (...args) => execFileSync("xdotool", args, { env, encoding: "utf8", stdio: ["ignore","pipe","ignore"] }).trim();
const active = () => xdo("getactivewindow", "getwindowname");

async function until(description, check) {
  const deadline = Date.now() + 12000;
  while (Date.now() < deadline) {
    try { if (await check()) return; } catch { /* Window or file not ready. */ }
    await delay(80);
  }
  throw new Error("Timeout waiting for " + description);
}

function track(id) {
  return { id, title: "Test " + id, artist: "Riff", artist_id: 0, album: "",
    album_id: id === 11 ? 0 : 50, cover: "", duration: 12, explicit: false, readable: true };
}

const song = (id, flac) => `<!doctype html><title>Test player</title>
  ${Number(id) === 12 ? [10,12,14].map(n=>'<meta property="music:song" content="https://www.deezer.com/en/track/'+n+'">').join("") : ""}
  <script>
    window.dataLayer = [{ deezer_user_id: 42 }];
    window.dzPlayer = { getCurrentSong: () => ({ SNG_ID: ${id}, SNG_TITLE: "Test ${id}", ART_NAME:"Riff", DURATION:12 }) };
  </script>
  <button data-testid="audio_settings_button" aria-expanded="false"
     onclick="const m=document.querySelector('[data-testid=audio_settings_menu]'); m.hidden=!m.hidden; this.setAttribute('aria-expanded',!m.hidden)">Audio</button>
  <div data-testid="audio_settings_menu" hidden>
    <fieldset role="radiogroup">
      <legend data-testid="audio_setting_title">Audio quality</legend>
      <label><input type="radio" name="quality" value="standard" checked>Standard</label>
      <label><input type="radio" name="quality" value="high">High Quality</label>
      <label><input type="radio" name="quality" value="lossless">High Fidelity</label>
    </fieldset>
  </div>
  <audio muted><source type="audio/flac" src="data:audio/flac;base64,${flac}"></audio>
  <main>
    ${Number(id) === 12 ? '<button data-testid="album-play_small-button" onclick="window.wrongSelection=true">Listen</button><div role="row" aria-rowindex="2"><h2 data-testid="title">2. Test 12</h2>' : ""}
    <button ${Number(id) === 12 ? 'aria-label="Play Test 12 by Riff"' : 'data-testid="track_mix-play-button"'}
        onclick="window.qualityAtPlay=document.querySelector('input:checked').value; document.querySelector('audio').play()">Listen</button>
    ${Number(id) === 12 ? "</div>" : ""}
    <button data-testid="player-favorite" aria-pressed="false" onclick="this.setAttribute('aria-pressed','true')">Like</button>
  </main>`;

let app, wm, browser;
try {
  for (const dir of [config, data, env.XDG_RUNTIME_DIR]) await mkdir(dir, { mode: 0o700, recursive: true });
  await writeFile(join(config, "settings.json"), JSON.stringify({
    theme: "spotify", check_updates: false, start_queue: true, preferred: "flac", minimize_on_close: false,
    quality: "strict", crossfade:4,
  }));
  const library = join(data, "music.json");
  const history = async () => JSON.parse(await readFile(library, "utf8")).library.history;
  await writeFile(library, JSON.stringify({library:{history:[],queue:{tracks:[track(11),track(12),track(14)],cursor:0}}}));
  // Capture the one-time address without putting it into command logs.
  await writeFile(join(workspace,"xdg-open"), '#!/bin/sh\numask 077\nprintf "%s" "$1" > "$HOME/address"\n', {mode:0o700});
  wm = spawn("openbox", ["--sm-disable"], { env, stdio: "ignore" });
  await until("window manager", () => xdo("get_desktop") === "0");
  app = spawn(process.argv[3], [], { env, stdio: ["ignore", "ignore", "inherit"] });
  await until("Riff", () => active() === "Riff");
  xdo("key", "ctrl+shift+m", "space"); // Mute before sign-in, even on a new document.
  await delay(350);
  // Tab must stay within the login sheet. Its first two controls are Close
  // and Continue in the browser, even when the sidebar was visible before.
  xdo("key", "Tab", "Tab", "Return");
  const address = () => readFile(join(workspace,"address"),"utf8");
  await until("Riff Link", async () => /^http:\/\/127\.0\.0\.1:\d+\/riff\/connect#[0-9a-f]{64}$/.test(await address()));
  const sample = join(workspace, "silence.flac");
  execFileSync("flac", ["--silent","--force-raw-format","--endian=little","--channels=2",
    "--bps=16","--sample-rate=44100","--sign=signed","-o",sample,"-"], { input: Buffer.alloc(44100 * 4 * 12) });
  const silence = (await readFile(sample)).toString("base64");
  browser = await chromium.launchPersistentContext(join(workspace,"chrome"), {
    env, headless: false, executablePath: process.env.CHROMIUM, chromiumSandbox: true,
    args: ["--disable-extensions-except=" + ext, "--load-extension=" + ext, "--no-default-browser-check",
      "--mute-audio", "--disable-background-networking", "--autoplay-policy=no-user-gesture-required"],
  });
  const page = browser.pages()[0];
  page.setDefaultTimeout(11000);
  await browser.route("**/*", route => {
    const url = new URL(route.request().url());
    const html = body => route.fulfill({ contentType:"text/html", body });
    if (url.hostname === "127.0.0.1" || url.protocol === "chrome-extension:") return route.continue();
    if (url.origin === "https://account.deezer.com") {
      return html('<title>Test login</title><a href="https://www.deezer.com/en/">Continue</a>');
    }
    if (url.origin === "https://www.deezer.com") {
      if (url.pathname === "/en/album/50") return html(song(12,silence));
      const match = url.pathname.match(/^\/en\/track\/(11|12)$/);
      if (match) return html(song(match[1], silence));
      return html(`<title>Test Family</title><script>window.dataLayer=[{deezer_user_id:21}]</script>
        <button data-testid="profile-selector" onclick="window.dataLayer.push({deezer_user_id:42});this.remove()">Choose</button>`);
    }
    return route.abort();
  });
  await page.goto(await address(), { waitUntil:"commit" }).catch(()=>{});
  await page.waitForURL(/chrome-extension:.*\/pair\.html/);
  await page.click("#confirm");
  await page.waitForURL("https://account.deezer.com/**");
  assert.equal(await page.evaluate(() => typeof window.__riff), "undefined");
  await page.click("a");
  console.log("Connected. Waiting for the player script.");
  await page.waitForFunction(() => typeof window.__riff === "function");
  await delay(3200); // Longer than the stable-account interval.
  assert.equal(page.url(), "https://www.deezer.com/en/");
  assert.notEqual(active(), "Riff");
  assert.deepEqual(await history(), []);
  console.log("Choosing the test profile.");
  await page.click("button");
  await page.waitForURL("**/track/11");
  await until("automatic focus return", () => active() === "Riff");
  await until("first track acknowledged", async () => (await history())[0]?.id === 11);
  await page.waitForFunction(() => document.querySelector("audio").volume === 0);
  const state = await page.evaluate(() => window.__riff("snapshot"));
  assert.equal(state.profile_id, 42);
  assert.equal(state.preferred, "flac");
  assert.equal(state.quality_status, "matched");
  assert.equal(await page.evaluate(() => window.qualityAtPlay), "lossless");
  assert.equal(await page.locator('[data-testid="audio_settings_button"]').getAttribute("aria-expanded"), "false");
  assert.equal(state.format, "flac");
  assert.equal(state.state, "playing");
  assert.equal(state.blocked, false);
  assert.equal(await page.evaluate(() => document.documentElement.dataset.riff), "spotify");
  console.log("Testing pause.");
  xdo("key", "space");
  await page.waitForFunction(() => document.querySelector("audio").paused);
  console.log("Changing quality in Riff without resuming or relabeling the active source.");
  const win = xdo("getactivewindow");
  const width = Number(xdo("getwindowgeometry","--shell",win).match(/WIDTH=(\d+)/)[1]);
  const click = (x,y) => xdo("mousemove","--window",win,String(x),String(y),"click","1");
  click(width - Math.round(Math.min(32, width * .025)) - 145,36);
  await delay(350);
  for (const [x,expected,kind] of [[607,"standard","standard"],[796,"high","high"],[987,"flac","lossless"]]) {
    click(x,248);
    await until("save "+expected, async () => JSON.parse(await readFile(join(config,"settings.json"),"utf8")).preferred === expected);
    await page.waitForFunction(({expected,kind}) => {
      const state = window.__riff("snapshot");
      return state.preferred === expected && state.quality_status === "matched" &&
        state.format === "flac" && document.querySelector("audio").paused &&
        document.querySelector("input:checked").value === kind;
    }, {expected,kind});
  }
  // The service can change the setting outside Riff. A fresh click on
  // the active segment should retry it without touching the transport.
  await page.evaluate(() => { document.querySelector('input[value="standard"]').checked = true; });
  click(987,248);
  await page.waitForFunction(() => document.querySelector("input:checked").value === "lossless" &&
    document.querySelector("audio").paused);
  xdo("key", "Escape");
  await delay(300);
  console.log("Testing resume.");
  xdo("key", "space");
  await page.waitForFunction(() => !document.querySelector("audio").paused);
  console.log("Testing automatic queue advancement.");
  await page.evaluate(() => { document.querySelector("audio").currentTime = 11.6; });
  await page.waitForURL("**/album/50");
  await until("queue advanced once", async () => (await history())[0]?.id === 12);
  assert.equal(await page.evaluate(() => window.qualityAtPlay), "lossless");
  assert.equal(await page.evaluate(() => !!window.wrongSelection),false);
  assert.deepEqual((await history()).map(t=>t.id), [12, 11]);
  await page.waitForFunction(() => document.querySelector("audio").volume === 0);
  console.log("Testing a prepared same-document transition, volume envelope and no second play.");
  xdo("key", "ctrl+shift+m");
  await page.waitForFunction(() => document.querySelector("audio").volume > 0.97);
  const levels = await page.evaluate(async () => {
    const audio = document.querySelector("audio");
    audio.muted = false;
    window.dzPlayer.getNextSong = () => ({ SNG_ID:14 });
    const initial = window.__riff("snapshot");
    const samples = [];
    audio.addEventListener("timeupdate", () => {
      if (audio.currentTime >= 10.1 || window.continued) samples.push([!!window.continued, audio.currentTime, audio.volume]);
    });
    audio.addEventListener("ended", () => {
      window.continued = true;
      window.dzPlayer.getCurrentSong = () => ({ SNG_ID:14,SNG_TITLE:"Test 14",ART_NAME:"Riff",DURATION:12 });
      window.dzPlayer.getNextSong = () => null;
      audio.currentTime = 0;
      audio.play();
    }, {once:true});
    audio.currentTime = 9.7;
    const deadline = performance.now() + 8500;
    while ((!window.continued || audio.currentTime < 2.2) && performance.now()<deadline) {
      await new Promise(resolve => setTimeout(resolve,80));
    }
    return { before:initial.volume, after:window.__riff("snapshot").volume, samples };
  });
  assert.equal(levels.before,100);
  assert.equal(levels.after,100);
  for (const part of [false,true]) assert.ok(levels.samples.some(([second,,v])=>second===part && v>0.1 && v<0.92),JSON.stringify(levels));
  await until("prepared track acknowledged",async () => (await history())[0]?.id === 14);
  assert.equal(page.url(), "https://www.deezer.com/en/album/50");
  assert.equal(await page.evaluate(() => document.querySelector("audio").paused),false);
  console.log("Testing a track selected outside Riff.");
  await page.evaluate(() => {
    window.samples = 0;
    window.dzPlayer.getCurrentSong = () => {
      window.samples++;
      return { SNG_ID: 13, SNG_TITLE: "Test 13", ART_NAME: "Riff", DURATION: 12 };
    };
  });
  await page.waitForFunction(() => window.samples >= 2);
  xdo("key", "ctrl+l");
  await page.waitForSelector('[data-testid="player-favorite"][aria-pressed="true"]');
  assert.deepEqual((await history()).map(t=>t.id), [14, 12, 11]);
  console.log("Testing FLAC in fragmented MP4 and strict handling of an untyped source.");
  const mp4 = await readFile(new URL("../crates/riff-player/assets/probe.mp4", import.meta.url));
  const reports = await page.evaluate(async ({ fragment, silence }) => {
    const bytes = text => Uint8Array.from(atob(text), ch => ch.charCodeAt(0));
    const audio = document.querySelector("audio");
    audio.muted = true;
    audio.pause();
    audio.replaceChildren();
    const play = source => new Promise((resolve, reject) => {
      const url = URL.createObjectURL(source);
      const timer = setTimeout(() => reject(new Error("No playing event")), 5000);
      audio.onplaying = () => {
        clearTimeout(timer);
        const { format, blocked, state } = window.__riff("snapshot");
        resolve({ format, blocked, state, paused: audio.paused });
        audio.pause();
        URL.revokeObjectURL(url);
      };
      audio.onerror = () => reject(new Error("Cannot load audio fixture"));
      audio.src = url;
      audio.play().catch(e => { if (!audio.paused) reject(e); });
    });
    const media = new MediaSource();
    media.onsourceopen = () => {
      const mime = ['audio/mp4; codecs="fLaC"', 'audio/mp4; codecs="flac"']
        .find(type => MediaSource.isTypeSupported(type));
      const buffer = media.addSourceBuffer(mime);
      buffer.onupdateend = () => media.endOfStream();
      buffer.appendBuffer(bytes(fragment));
    };
    const flac = await play(media);
    // Same decoder, but no declaration of the format. Strict mode must
    // stop this new source and never reuse the previous source's format.
    const untyped = await play(new Blob([bytes(silence)]));
    return { flac, untyped };
  }, { fragment: mp4.toString("base64"), silence });
  assert.deepEqual(reports.flac, { format:"flac", blocked:false, state:"playing", paused:false });
  assert.deepEqual(reports.untyped, { format:"unknown", blocked:true, state:"paused", paused:true });
  console.log("Checking the saved preference on a different Family profile.");
  await page.evaluate(() => {
    window.dataLayer.push({ deezer_user_id: 57 });
    document.querySelector('input[value="standard"]').checked = true;
  });
  await page.waitForFunction(() => document.querySelector("input:checked").value === "lossless");
  assert.equal(await page.evaluate(() => window.__riff("snapshot").profile_id),57);
  console.log("Recovering a separate-window login from the native account sheet.");
  await page.goto("https://account.deezer.com/en/login/");
  await delay(800);
  const other = await browser.newPage();
  await other.goto("https://www.deezer.com/en/");
  await other.click("button");
  assert.equal(await other.evaluate(() => typeof window.__riff), "undefined");
  assert.equal(page.url(), "https://account.deezer.com/en/login/");
  const height = Number(xdo("getwindowgeometry","--shell",win).match(/HEIGHT=(\d+)/)[1]);
  xdo("windowactivate","--sync",win);
  click(width-85,36);
  await delay(400);
  click(Math.floor(width/2),Math.floor(height/2)+50);
  await page.waitForURL("https://www.deezer.com/en/");
  await page.waitForFunction(() => typeof window.__riff === "function");
  await delay(2600);
  assert.notEqual(active(),"Riff");
  assert.equal(await page.evaluate(() => window.__riff("snapshot").signed_in),null);
  await page.click("button");
  await until("focus after a separate-window login", () => active() === "Riff");
  assert.equal(await page.evaluate(() => window.__riff("snapshot").profile_id),42);
  assert.equal(await other.evaluate(() => typeof window.__riff), "undefined");
  assert.deepEqual((await history()).map(t=>t.id), [14,12,11]);
  console.log("Riff Link passed: pairing, profile switch, focus, login recovery, sound quality, FLAC, MP4, strict mode, volume, pause/resume, queue and favorites.");
} catch (error) {
  // A failed navigation can include the one-use URL in a Playwright diagnostic.
  console.error(error.stack.replace(/[0-9a-f]{64}/gi, "[redacted]"));
  process.exitCode = 1;
} finally {
  await browser?.close();
  app?.kill();
  wm?.kill();
  await rm(workspace, { recursive:true, force:true, maxRetries:3 });
}
