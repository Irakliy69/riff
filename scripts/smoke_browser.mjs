// Linux integration test. Isolate X11, D-Bus, the app profile and the browser.
// Real Riff + installed Chrome, synthetic pages and digital silence. Build
// the workspace with --features ui-test. Production builds ignore the fixture.
// No login data, audio service or private browser session is needed.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { createServer } from "node:http";
import { once } from "node:events";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(import.meta.url);
if (process.argv[2] !== "--inside-xvfb") {
  const binary = resolve(process.argv[2] || "target/debug/riff");
  // Give this disposable desktop its own session bus without activation
  // of a host keyring service or portal outside the temporary home.
  const dir = await mkdtemp(join(tmpdir(),"riff-test-desktop-"));
  const bus = join(dir,"session.conf");
  await writeFile(bus, '<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>' +
    '<policy context="default"><allow send_destination="*"/><allow receive_sender="*"/>' +
    '<allow own="*"/></policy></busconfig>');
  const run = spawnSync("xvfb-run", ["-a", "-s", "-screen 0 1440x900x24 -nolisten tcp",
    "dbus-run-session", "--config-file="+bus, "--", process.execPath, script, "--inside-xvfb", binary],
    { stdio: "inherit", timeout: 135000 });
  await rm(dir,{recursive:true,force:true});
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
env.RIFF_TEST_BROWSER = process.env.CHROMIUM || chromium.executablePath();
const xdo = (...args) => execFileSync("xdotool", args, { env, timeout: 5000, encoding: "utf8", stdio: ["ignore","pipe","ignore"] }).trim();
const active = () => xdo("getactivewindow", "getwindowname");

async function until(description, check) {
  const deadline = Date.now() + 16000;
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
  ${Number(id) === 12 ? [10,12,14].map(n=>'<meta property="music:song" content="http://127.0.0.1:'+env.RIFF_TEST_PORT+'/en/track/'+n+'">').join("") : ""}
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
  <div role="main">
    ${Number(id) === 12 ? '<button data-testid="album-play_small-button" onclick="window.wrongSelection=true">Listen</button><div role="row" aria-rowindex="2"><h2 data-testid="title">2. Test 12</h2>' : `
      <ul><li><ul role="group"><li><button data-testid="track_mix-play-button" onclick="window.wrongSelection=true">Other track</button></li></ul></li></ul>
      <section><ul role="group"><li>`}
    <button ${Number(id) === 12 ? 'aria-label="Play Test 12 by Riff"' : 'data-testid="track_mix-play-button"'}
        onclick="window.playClicks=(window.playClicks||0)+1; window.qualityAtPlay=document.querySelector('input:checked').value; document.querySelector('audio').play()"><span data-testid="PlayFilledIcon"></span>Listen</button>
    ${Number(id) === 12 ? "</div>" : '</li><li><button data-testid="song-favorite-button" onclick="window.wrongSelection=true">Add</button></li></ul></section>'}
  </div>
  <div data-testid="miniplayer_container">
    <button data-testid="add_to_favorite_button_off" aria-pressed="false" onclick="this.setAttribute('aria-pressed','true')">Like</button>
  </div>`;

async function transition() {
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
}
async function codecProbe(fragment, silence) {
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
}

// The fixture server coordinates only the local test pages. The ordinary
// sign-in browser has no debugger or extension. It writes one synthetic
// profile choice through normal web storage, just as a site would.
function fixture(name, fragment, silence) {
  const post = (kind,data) => fetch("/report", {
    method:"POST",body:JSON.stringify({kind,data}),keepalive:true,
  });
  const selected = () => document.querySelector("input:checked")?.value;
  const audio = document.querySelector("audio");
  const sound = () => document.querySelector('[data-testid="audio_settings_button"]');
  const stream = new EventSource("/commands");
  stream.onopen = () => post("ready",{name, bridge:typeof window.__riff, automated:navigator.webdriver});
  stream.onmessage = async event => {
    try {
      const action = JSON.parse(event.data);
      switch (action) {
        case "choose": document.querySelector("button").click(); break;
        case "reset": document.querySelector('input[value="standard"]').checked = true; break;
        case "end": audio.currentTime=11.6; post("seeked",audio.currentTime); break;
        case "transition": await post("levels",await transition()); break;
        case "external":
          window.samples=0;
          window.dzPlayer.getCurrentSong = () => {
            window.samples++;
            return { SNG_ID:13, SNG_TITLE:"Test 13", ART_NAME:"Riff", DURATION:12 };
          };
          break;
        case "codec": await post("reports",await codecProbe(fragment,silence)); break;
        case "switch":
          window.dataLayer.push({deezer_user_id:57});
          document.querySelector('input[value="standard"]').checked=true;
          break;
        case "state": await post("snapshot",window.__riff("snapshot")); break;
        case "offline": location.assign("/unavailable"); break;
        case "expire":
          localStorage.removeItem("fixture");
          await post("expired",true);
          break;
      }
    } catch (error) { await post("error",String(error)); }
  };
  if (name === "sign-in") {
    document.querySelector("button").onclick = () => {
      localStorage.setItem("fixture","pending");
      post("approved",true);
    };
  } else if (name === "home") {
    const member = localStorage.getItem("fixture");
    window.dataLayer = [{deezer_user_id:member === "42" ? 42 : 21}];
    const button=document.querySelector("button");
    if (member === "42") button.remove();
    else if (member === "pending") button.onclick=()=>{
      window.dataLayer.push({deezer_user_id:42});
      localStorage.setItem("fixture","42");
      button.remove();
    };
    else button.dataset.testid="login-button";
  } else {
    let last = "";
    setInterval(() => {
      const data = {name, paused:audio.paused, volume:audio.volume, current:selected(),
        second:Math.floor(audio.currentTime), duration:audio.duration, ready:audio.readyState, hidden:document.hidden,
        mediaError:audio.error?.code, ended:audio.ended,
        open:sound().getAttribute("aria-expanded")==="true", initial:window.qualityAtPlay,
        wrong:!!window.wrongSelection, theme:document.documentElement.dataset.riff,
        favorite:document.querySelector('[data-testid="add_to_favorite_button_off"]').getAttribute("aria-pressed"),
        clicks:window.playClicks || 0,
        external:window.samples>=2};
      const next = JSON.stringify(data);
      if (next !== last) { last=next; post("status",data); }
    },100);
  }
}

let app, wm, server, endpoint;
const result = {};
const visits = [];
function send(action) {
  assert.ok(endpoint && !endpoint.destroyed);
  endpoint.write("data: "+JSON.stringify(action)+"\n\n");
}

function focusedApp() {
  const win = xdo("getactivewindow");
  return xdo("getwindowname",win)==="Riff" && xdo("getwindowpid",win)===String(app.pid);
}

async function stop() {
  assert.equal(app.exitCode,null,"Riff exited before shutdown");
  assert.equal(app.signalCode,null,"Riff stopped before shutdown");
  // Openbox may still be unmapping Chrome when the site disconnects.
  // Wait for this instance to regain focus instead of scanning all X11
  // windows, which can disappear partway through xdotool search.
  await until("focus on the current Riff process before exit",focusedApp);
  const exit = once(app, "exit");
  xdo("key","Escape","Escape","alt+F4");
  const timer = setTimeout(()=>app.kill(),7000);
  const [code] = await exit;
  clearTimeout(timer);
  assert.equal(code,0);
}

try {
  for (const dir of [config, data, env.XDG_RUNTIME_DIR]) await mkdir(dir, { mode: 0o700, recursive: true });
  await writeFile(join(config, "settings.json"), JSON.stringify({
    theme: "spotify", check_updates: false, start_queue: true, preferred: "flac", minimize_on_close: false,
    quality: "strict", crossfade:4,
  }));
  const library = join(data, "music.json");
  const history = async () => JSON.parse(await readFile(library, "utf8")).library.history;
  await writeFile(library, JSON.stringify({library:{history:[],queue:{tracks:[track(11),track(12),track(14)],cursor:0}}}));

  const sample = join(workspace, "silence.flac");
  execFileSync("flac", ["--silent","--force-raw-format","--endian=little","--channels=2",
    "--bps=16","--sample-rate=44100","--sign=signed","-o",sample,"-"], { input: Buffer.alloc(44100 * 4 * 12) });
  const silence = (await readFile(sample)).toString("base64");

  const fragment = (await readFile(new URL("../crates/riff-player/assets/probe.mp4", import.meta.url))).toString("base64");
  server = createServer((req,res)=>{
    const {pathname} = new URL(req.url,"http://127.0.0.1");
    res.setHeader("Cache-Control","no-store");
    if (pathname === "/commands") {
      res.writeHead(200,{"Content-Type":"text/event-stream"});
      res.write(": connected\n\n");
      endpoint=res;
      return;
    }
    if (pathname === "/report" && req.method==="POST") {
      let body="";
      req.setEncoding("utf8");
      req.on("data",part=>{body+=part; if(body.length>65536)req.destroy();});
      req.on("end",()=>{
        const {kind,data}=JSON.parse(body);
        if (kind==="ready") visits.push(data.name);
        result[kind]=data;
        res.end("OK");
      });
      return;
    }
    const page=(name,body)=>{
      res.writeHead(200,{"Content-Type":"text/html; charset=utf-8"});
      res.end(body+"<script>"+transition+"\n"+codecProbe+"\n("+fixture+")("+
        [name,fragment,silence].map(s=>JSON.stringify(s)).join(",")+");</script>");
    };
    if(pathname==="/sign-in")return page("sign-in",'<title>Riff Test Sign In</title><button>Continue</button>');
    if(pathname==="/unavailable") {
      result.offline = true;
      res.writeHead(503,{"Content-Type":"text/html"});
      res.end("<title>Unavailable</title>");
      return;
    }
    if(pathname==="/en/")return page("home",'<title>Riff Test Family</title><button data-testid="profile-selector">Choose</button>');
    if(pathname==="/en/track/11")return page("first",song(11,silence));
    if(pathname==="/en/track/14")return page("last",song(14,silence));
    if(pathname==="/en/album/50")return page("album",song(12,silence));
    res.writeHead(404);res.end();
  });
  await new Promise(resolve=>server.listen(0,"127.0.0.1",resolve));
  env.RIFF_TEST_PORT=String(server.address().port);
  env.SLINT_SCALE_FACTOR="1";
  wm = spawn("openbox",["--sm-disable"],{env,stdio:"ignore"});
  await until("window manager",()=>xdo("get_desktop")==="0");
  const launch = async () => {
    app = spawn(process.argv[3],[],{env,stdio:["ignore","ignore","inherit"]});
    await until("Riff",focusedApp);
    await delay(450);
    return xdo("getactivewindow");
  };
  const saved = async () => JSON.parse(await readFile(join(config,"settings.json"),"utf8"));
  const win=await launch();
  const width=Number(xdo("getwindowgeometry","--shell",win).match(/WIDTH=(\d+)/)[1]);
  const height=Number(xdo("getwindowgeometry","--shell",win).match(/HEIGHT=(\d+)/)[1]);
  const click=(x,y)=>xdo("mousemove","--window",win,String(x),String(y),"click","1");
  xdo("key","ctrl+shift+m","space");
  await delay(400);
  xdo("key","Tab","Tab","Return");
  console.log("Waiting for uninstrumented browser login.");
  await until("sign-in",()=>result.ready?.name==="sign-in" && active().includes("Riff Test Sign In"));
  assert.deepEqual(result.ready,{name:"sign-in",bridge:"undefined",automated:false});
  assert.deepEqual(await history(),[]);
  send("choose");
  await until("synthetic login",()=>result.approved);
  console.log("Finishing login from Riff without closing the browser manually.");
  xdo("windowactivate","--sync",win);
  click(Math.round(width/2),Math.round(height/2)+30);
  await until("separate browser player",()=>result.ready?.name==="home");
  assert.equal(result.ready.bridge,"function");
  await delay(3000);
  assert.deepEqual(visits,["sign-in","home"]);
  assert.deepEqual(await history(),[]);
  assert.notEqual(active(),"Riff");
  console.log("Selecting the Family member before starting any track.");
  send("choose");
  await until("automatic focus return",()=>active()==="Riff");
  await until("first track acknowledged",async ()=>(await history())[0]?.id===11);
  await until("confirmed volume and sound",()=>result.status?.volume===0 && !result.status.paused && !result.status.open);
  assert.equal(result.status.initial,"lossless");
  assert.equal(result.status.clicks,1);
  assert.equal(result.status.wrong,false);
  assert.equal(result.status.theme,"spotify");
  assert.equal((await saved()).browser_session,true);
  send("state");
  await until("first snapshot",()=>result.snapshot?.track_id===11);
  assert.equal(result.snapshot.profile_id,42);
  assert.equal(result.snapshot.format,"flac");
  assert.ok(result.status.ready>=2);
  assert.equal(result.snapshot.quality_status,"matched");
  assert.equal(result.snapshot.blocked,false);
  console.log("Selecting standard, high and lossless without resuming the paused stream.");
  xdo("key","space");
  await until("pause",()=>result.status.paused);
  console.log("Restoring the Deezer window and minimizing it in the window manager.");
  click(width-Math.round(Math.min(32,width*.025))-57,36);
  await delay(400);
  click(Math.round(width/2),Math.round(height/2)+54);
  await until("restored browser",()=>active().includes("Test player"));
  const musicWindow = xdo("getactivewindow");
  xdo("windowminimize", musicWindow);
  await until("Riff after minimizing",()=>active()==="Riff");
  xdo("key","Escape");
  await delay(300);
  click(width-Math.round(Math.min(32,width*.025))-145,36);
  await delay(450);
  for(const [x,expected,kind] of [[607,"standard","standard"],[796,"high","high"],[987,"flac","lossless"]]) {
    click(x,248);
    await until("save "+expected,async ()=>(await saved()).preferred===expected);
    await until("choose "+kind,()=>result.status.current===kind && !result.status.open && result.status.paused);
    result.snapshot=null;
    send("state");
    await until("matched "+kind,()=>result.snapshot?.quality_status==="matched" && result.snapshot.preferred===expected);
    assert.equal(result.snapshot.format,"flac");
  }
  send("reset");
  await until("external setting",()=>result.status.current==="standard");
  click(987,248);
  await until("explicit retry",()=>result.status.current==="lossless" && !result.status.open);
  xdo("key","Escape");
  await delay(300);
  xdo("key","space");
  await until("resume",()=>!result.status.paused);
  send("end");
  await until("automatic queue",async ()=>(await history())[0]?.id===12);
  await until("album track",()=>result.status.name==="album" && !result.status.paused && result.status.volume===0);
  assert.equal(result.status.initial,"lossless");
  assert.equal(result.status.wrong,false);
  assert.deepEqual((await history()).map(t=>t.id),[12,11]);
  xdo("key","ctrl+shift+m");
  await until("unmute",()=>result.status.volume>0.97);
  console.log("Checking the prepared transition and its volume envelope.");
  send("transition");
  await until("transition",()=>result.levels);
  const levels=result.levels;
  assert.equal(levels.before,100);
  assert.equal(levels.after,100);
  for(const part of [false,true]) assert.ok(levels.samples.some(([second,,v])=>second===part && v>0.1 && v<0.92),JSON.stringify(levels));
  await until("prepared track",async ()=>(await history())[0]?.id===14);
  assert.deepEqual(visits,["sign-in","home","first","album"]);
  send("external");
  await until("external track",()=>result.status.external);
  xdo("key","ctrl+l");
  await until("favorite",()=>result.status.favorite==="true");
  assert.deepEqual((await history()).map(t=>t.id),[14,12,11]);
  send("codec");
  await until("codec reports",()=>result.reports);
  assert.deepEqual(result.reports.flac,{format:"flac",blocked:false,state:"playing",paused:false});
  assert.deepEqual(result.reports.untyped,{format:"unknown",blocked:true,state:"paused",paused:true});
  send("switch");
  await until("new Family profile",()=>result.status.current==="standard");
  await until("saved quality on changed profile",()=>result.status.current==="lossless" && !result.status.open);
  send("state");
  await until("changed profile",()=>result.snapshot?.profile_id===57);
  console.log("Losing the music page must not invalidate a saved login.");
  assert.ok(xdo("getwindowname", musicWindow).includes("Test player"));
  send("offline");
  await until("unavailable page",()=>result.offline);
  await until("closed player after navigation error",()=>{
    try { xdo("getwindowname",musicWindow); return false; } catch { return true; }
  });
  assert.equal((await saved()).browser_session,true);
  console.log("Restarting Riff with the same profile. No sign-in page should appear.");
  await stop();
  result.status=null;
  await launch();
  xdo("key","space");
  await until("session restored",()=>visits.filter(n=>n==="home").length===2);
  await until("playback after restart",()=>visits.length>5 && result.status?.ready>=2 && !result.status.paused);
  assert.equal(visits.filter(n=>n==="sign-in").length,1);
  assert.equal(result.status.initial,"lossless");
  console.log("Expiring the synthetic session and checking a single new login.");
  send("expire");
  await until("expired fixture",()=>result.expired);
  await stop();
  await launch();
  xdo("key","space");
  await until("fresh sign-in",()=>visits.filter(n=>n==="sign-in").length===2 && active().includes("Riff Test Sign In"));
  assert.deepEqual(result.ready,{name:"sign-in",bridge:"undefined",automated:false});
  assert.equal((await saved()).browser_session,false);
  xdo("key","ctrl+w");
  await until("guest page",()=>visits.filter(n=>n==="home").length===4);
  await delay(3500);
  assert.equal(active(),"Riff");
  assert.equal(visits.filter(n=>n==="sign-in").length,2);
  assert.equal((await saved()).browser_session,false);
  assert.equal(result.error,undefined);
  await stop();
  console.log("Passed: extension-free login, Family, focus, resume, quality, FLAC in MP4, strict mode, queue, favorites and transitions.");
} catch(error) {
  console.error(error.stack, { visits, result });
  process.exitCode=1;
} finally {
  if(app && app.exitCode===null)app.kill();
  if(server){ server.closeAllConnections();server.close(); }
  wm?.kill();
  await rm(workspace,{recursive:true,force:true,maxRetries:5});
}
