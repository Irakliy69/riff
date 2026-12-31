// One local Riff instance, one explicitly approved Deezer tab. No webRequest,
// cookies, downloads, general tab enumeration, history, debugger or storage.
"use strict";
const LOGIN = "https://account.deezer.com/en/login/";
const HOME = "https://www.deezer.com/en/";
const PLAYER = new Set(["https://www.deezer.com","https://deezer.com"]);
const QUALITIES = new Set(["service", "standard", "high", "flac"]);
const ORIGIN = chrome.runtime.getURL("");
const SETTLE = 2000;         // an account must stay the same this long within one document
const TRACK_WINDOW = 18000;  // Riff itself gives up on a requested track after 22 seconds
const CONNECT_TIMEOUT = 10000;
let live = null;

function isPlayer(url) {
  try { return PLAYER.has(new URL(url).origin); }
  catch { return false; }
}

chrome.runtime.onMessageExternal.addListener((message,sender,reply) => {
  let url;
  try { url = new URL(sender.url); } catch { return; }
  if (!sender.tab || sender.frameId !== 0 || url.hostname !== "127.0.0.1" ||
      url.protocol !== "http:" || url.pathname !== "/riff/connect" ||
      Number(url.port) < 1024 || url.username || url.password || url.search ||
      !["connect", "connect-v2", "connect-v3", "connect-v4"].includes(message?.type) ||
      typeof message.token !== "string" || !/^[a-f0-9]{64}$/.test(message.token)) return;
  // A local site can request confirmation. Only an explicit click on our own
  // extension page below is allowed to create the connection.
  reply({accepted:true});
  chrome.tabs.update(sender.tab.id,{url: ORIGIN+"pair.html#"+url.port+"/"+message.token}).catch(()=>{});
});

chrome.runtime.onMessage.addListener((message,sender,reply) => {
  if (sender.id !== chrome.runtime.id || !sender.tab || sender.frameId !== 0) return;
  if (message?.type === "document" && isPlayer(sender.url) && live?.tab === sender.tab.id) {
    replaced(live);
    install(live);
    return;
  }
  // Chrome may retain the original document fragment in MessageSender.url
  // after history.replaceState. Match the exact trusted extension document.
  if (message?.type !== "approved" || sender.url?.split("#",1)[0] !== ORIGIN+"pair.html") return;
  const {port,token} = message;
  if (!Number.isInteger(port) || port < 1024 || port > 65535 ||
      typeof token !== "string" || !/^[a-f0-9]{64}$/.test(token)) return;
  start(sender.tab.id,port,token,reply,message.existing === true);
  return true;
});

function send(s,payload) {
  if (s !== live || s.ws.readyState !== WebSocket.OPEN) return false;
  const text = JSON.stringify(payload);
  if (text.length > 16000) return false;
  s.ws.send(text);
  return true;
}

// Anything still in flight for the previous document is stale from here on.
function replaced(s) {
  clearTimeout(s.nearEnd);
  clearTimeout(s.retry);
  s.attempts = 0;
  s.quickChecks = 0;
  s.epoch++;
  s.installed = false;
  s.seen = null;
}

async function navigate(s,url) {
  const installed = s.installed;
  replaced(s);
  const epoch = s.epoch;
  try { await chrome.tabs.update(s.tab,{url}); }
  catch (error) {
    if (s.epoch === epoch) s.installed = installed; // The old page is still there.
    throw error;
  }
}

// Wait for a new sign-in. Riff is brought back once when it is confirmed.
function awaitSignIn(s) {
  s.account = null;
  s.seen = null;
  s.ready = false;
  s.track = null;
  s.returning = true;
}

const settled = s => !!s.seen && Date.now()-s.seen.since >= SETTLE;

// Riff reacts to signed_in immediately, so report only an account that has
// settled. Redirects, a Family profile chooser and a half-rendered page report
// nothing, which the native side already treats as "unknown".
function identify(s,signedIn,profile) {
  const wasReady = s.ready;
  s.ready = false;
  if (typeof signedIn !== "boolean") { s.seen = null; return {}; }
  const key = signedIn ? "in:"+(profile ?? "") : "out";
  if (s.seen?.key !== key) s.seen = {key,since:Date.now()};
  if (!signedIn) {
    // A login button can flash while a signed-in page is still rendering.
    if (s.account && !settled(s)) return {};
    if (s.account) awaitSignIn(s);
    return {signed_in:false};
  }
  // The chooser can close before the page replaces the old profile ID.
  // After any ambiguous frame, require a stable account again, even if its
  // first value equals the previous one. A missing ID can also be permanent.
  if (!wasReady || !s.account || profile !== s.account.profile) {
    if (!settled(s)) return {};
    s.account = {profile};
  }
  s.ready = true;
  return s.account.profile === null ? {signed_in:true} : {signed_in:true,profile_id:s.account.profile};
}

// Never navigate away from a sign-in page or a profile chooser. Without the
// tabs permission any page outside the player simply has no visible URL.
async function canOpenTrack(s, replacingTrack) {
  if (!s.account || !s.ready) return false;
  if (s.installed) return true;
  if (!replacingTrack) return false;
  const tab = await chrome.tabs.get(s.tab);
  return isPlayer(tab.url);
}

async function openTrack(s,track) {
  if (s !== live || s.track !== track || track.opened) return;
  track.opened = true;
  const album = s.audio?.current === track.id && s.audio.album;
  const path = album ? "album/"+album : "track/"+track.id;
  await navigate(s,"https://www.deezer.com/en/"+path);
}

async function invoke(s,command) {
  if (s !== live || !s.installed) return null;
  try {
    const [frame] = await chrome.scripting.executeScript({
      target:{tabId:s.tab}, world:"MAIN",
      func:(cmd,save,mode,theme,audio) => {
        if (window !== window.top || !["https://www.deezer.com","https://deezer.com"].includes(location.origin)) return null;
        return window.__riff?.(cmd,save,false,mode,theme,audio) ?? null;
      },
      args:[command,s.save,s.mode,s.theme,!s.audio || !s.account ? null :
        s.ready ? {...s.audio,profile:s.account.profile} : {settling:true,profile:s.account.profile}],
    });
    return frame?.result;
  } catch { return null; }
}

async function install(s) {
  if (s !== live) return;
  // The document can be replaced while the previous one is being prepared.
  if (s.installing) { s.again = true; return; }
  s.installing = true;
  try {
    do {
      s.again = false;
      await prepare(s);
    } while (s.again && s === live);
  } finally { s.installing = false; }
}

async function prepare(s) {
  const epoch = s.epoch;
  try {
    const tab = await chrome.tabs.get(s.tab);
    if (s !== live || s.epoch !== epoch || !isPlayer(tab.url)) return;
    await chrome.scripting.executeScript({
      target:{tabId:s.tab},world:"MAIN",files:["player.js"],injectImmediately:true
    });
    if (s !== live || s.epoch !== epoch) return;
    s.installed = true;
    await invoke(s,"configure");
    await sample(s);
  } catch {
    if (s !== live || s.epoch !== epoch) return;
    s.installed = false;
    // A renderer swap can reject injection even after a "complete" event.
    // Retry only this document in the approved tab, with a bounded delay.
    clearTimeout(s.retry);
    if (++s.attempts <= 3) s.retry = setTimeout(() => {
      if (s.epoch === epoch && !s.installed) install(s);
    }, 1000 * s.attempts);
  }
}

async function sample(s) {
  if (s !== live || s.pending || !s.installed) return;
  s.pending = true;
  const epoch = s.epoch;
  try {
    const raw = await invoke(s,"snapshot");
    if (s !== live || s.epoch !== epoch || !raw || typeof raw !== "object") return;
    const data = {};
    for (const key of ["title","artist","album"]) data[key] = typeof raw[key] === "string" ? raw[key].slice(0,240) : "";
    for (const key of ["duration","position","volume","track_id"])
      if (Number.isSafeInteger(raw[key]) && raw[key]>=0) data[key] = raw[key];
    for (const key of ["favorite","seekable","blocked","ended"])
      if (typeof raw[key] === "boolean") data[key] = raw[key];
    if (typeof raw.cover === "string" && raw.cover.length <= 512 && /^https:\/\/(?:cdn-images|e-cdns-images-\d{1,2})\.dzcdn\.net\/images\/[^?#]+$/.test(raw.cover))
      data.cover = raw.cover;
    if (["playing","paused","unknown"].includes(raw.state)) data.state = raw.state;
    if (["flac","mp3","aac","opus","other","unknown"].includes(raw.format)) data.format = raw.format;
    // Older Riff builds reject unknown fields and never send Audio.
    if (s.audio) {
      if (Number.isSafeInteger(raw.handoff_from) && raw.handoff_from>0) data.handoff_from = raw.handoff_from;
      if (QUALITIES.has(raw.preferred)) data.preferred = raw.preferred;
      if (["idle","pending","matched","unavailable","manual"].includes(raw.quality_status))
        data.quality_status = raw.quality_status;
    }
    const profile = Number.isSafeInteger(raw.profile_id) && raw.profile_id>0 ? raw.profile_id : null;
    Object.assign(data,identify(s,raw.signed_in,profile));
    if (s.track && (Date.now() >= s.track.until || s.ready && s.track.opened &&
        (data.track_id === s.track.id && (data.blocked || data.state === "playing") ||
         data.blocked && !data.track_id))) s.track = null;
    // The snapshot goes first: Riff must know about the account before it returns.
    if (send(s,{Snapshot:data}) && s.ready && s.returning && send(s,"Focus")) s.returning = false;
    // Keep idle polling at 1 Hz. Only the end of a Riff-owned track benefits
    // from quicker acknowledgement. Bound retries even if the player stalls.
    clearTimeout(s.nearEnd);
    if (s.ready && s.audio?.current && data.track_id === s.audio.current &&
        data.state === "playing" && !data.ended && data.duration > 0 &&
        data.duration - data.position <= 2100) {
      if ((s.quickChecks ?? 0) < 14) {
        s.quickChecks = (s.quickChecks ?? 0) + 1;
        s.nearEnd = setTimeout(() => sample(s), 180);
      }
    } else s.quickChecks = 0;
    const track = s.track;
    if (!track || !s.ready) return;
    if (track.opened) await invoke(s,{select:track.id});
    else if (settled(s)) await openTrack(s,track);
  } catch { /* The tab is navigating or gone. Its own events decide what is next. */ }
  finally { s.pending = false; }
}

function stop(s) {
  if (live !== s) return;
  clearInterval(s.timer);
  clearTimeout(s.nearEnd);
  clearTimeout(s.retry);
  // Release the theme and quality rules on disconnect. The tab stays open.
  if (s.installed) invoke(s,"disconnect");
  live = null;
  s.ws.close();
  chrome.action.setBadgeText({text:""}).catch(()=>{});
}

async function show(s) {
  const tab = await chrome.tabs.update(s.tab,{active:true});
  if (s === live) await chrome.windows.update(tab.windowId,{focused:true});
}

// Only an explicit request in Riff can leave a stalled sign-in page. Google
// may have finished in a different window. Open the service in the original
// tab, without looking at any other tab or accessing browser credentials.
async function checkLogin(s) {
  if (s.ready || s.checking) return;
  s.checking = true;
  const epoch = s.epoch;
  try {
    const tab = await chrome.tabs.get(s.tab);
    if (s !== live || s.epoch !== epoch || s.ready) return;
    if (isPlayer(tab.url)) {
      if (!s.installed) await install(s);
      const state = await invoke(s,"snapshot");
      if (s !== live || s.epoch !== epoch || s.ready) return;
      // An unknown state can be a Family chooser. Never navigate over it.
      if (state?.signed_in !== false) {
        await show(s);
        return;
      }
    }
    await navigate(s,HOME);
    if (s === live && !s.ready) await show(s);
  } finally { s.checking = false; }
}

async function command(s,body) {
  if (s !== live || typeof body !== "string" || body.length>1024) return;
  let cmd;
  try {cmd = JSON.parse(body);} catch {return;}
  if (cmd === "Quit") {stop(s);return;}
  if (cmd === "Show") {
    await show(s);
  } else if (cmd === "CheckLogin") {
    await checkLogin(s);
  } else if (cmd === "Login") {
    awaitSignIn(s);
    await navigate(s,LOGIN);
  } else if (Number.isSafeInteger(cmd?.Track) && cmd.Track>0) {
    // Held until the account is ready. sample() opens it or lets it expire.
    const replacingTrack = s.track?.opened;
    const track = s.track = {id:cmd.Track,until:Date.now()+TRACK_WINDOW,opened:false};
    if (await canOpenTrack(s,replacingTrack)) await openTrack(s,track);
  } else if (cmd?.Control !== undefined) {
    const c=cmd.Control;
    // A sleep timer or the system Pause button can fire before this tab
    // finishes navigating. Do not retry the old request on the next sample.
    if (c === "pause") s.track = null;
    const allowed=["play","pause","toggle","previous","next","lyrics","favorite"];
    if (allowed.includes(c)) await invoke(s,c);
    else if (Number.isInteger(c?.seek) && c.seek>=0 && c.seek<=86400000) await invoke(s,{seek:c.seek});
    else if (Number.isInteger(c?.volume) && c.volume>=0 && c.volume<=100) await invoke(s,{volume:c.volume});
  } else {
    if (["strict","known","observe"].includes(cmd?.Quality)) s.mode = cmd.Quality;
    if (QUALITIES.has(cmd?.Audio?.quality)) {
      const {quality, current, next, album, title_key, fade_ms, intro_ms, start_volume} = cmd.Audio;
      const bounded = (x, max) => Number.isSafeInteger(x) && x >= 0 && x <= max;
      s.audio = {
        quality,
        quality_request: bounded(cmd.Audio.quality_request, 0xffffffff) ? cmd.Audio.quality_request : 0,
        current: bounded(current, Number.MAX_SAFE_INTEGER) ? current : 0,
        album: bounded(album, Number.MAX_SAFE_INTEGER) ? album : 0,
        title_key: bounded(title_key, 0xffffffff) ? title_key : null,
        next: bounded(next, Number.MAX_SAFE_INTEGER) ? next : 0,
        fade_ms: bounded(fade_ms, 6000) ? fade_ms : 0,
        intro_ms: bounded(intro_ms, 6000) ? intro_ms : 0,
        start_volume: bounded(start_volume,100) ? start_volume : null,
      };
    }
    if (["graphite","covers","spotify"].includes(cmd?.Theme)) s.theme = cmd.Theme;
    if (typeof cmd?.Economy === "boolean") s.save = cmd.Economy;
    await invoke(s,"configure");
  }
}

function start(tab,port,token,reply,existing) {
  const ws = new WebSocket("ws://127.0.0.1:"+port+"/riff/socket/"+token);
  const s = {tab,ws,mode:"observe",theme:"graphite",audio:null,save:true,installed:false,epoch:0};
  awaitSignIn(s);
  let connected=false;
  const timeout = setTimeout(()=>ws.close(),CONNECT_TIMEOUT);
  ws.onopen = async () => {
    clearTimeout(timeout);
    // An expired request must not break a working link, so replace it only now.
    if (live) stop(live);
    live = s;
    connected=true;
    reply({ok:true});
    chrome.action.setBadgeText({text:"ON",tabId:tab}).catch(()=>{});
    let ticks = 0;
    s.timer = setInterval(()=>{
      if (++ticks % 15 === 0) send(s,"Heartbeat");
      if (s.installed) sample(s);
    },1000);
    try { await navigate(s,existing ? HOME : LOGIN); }
    catch { stop(s); }
  };
  ws.onmessage=e=>command(s,e.data).catch(()=>{});
  ws.onclose=()=>{
    clearTimeout(timeout);
    if (!connected) reply({ok:false});
    stop(s);
  };
  ws.onerror=()=>ws.close();
}

chrome.tabs.onUpdated.addListener((id,change,tab)=>{
  if (live?.tab !== id) return;
  // Same-document URL updates are common during sign-in. The top-level
  // ready.js message invalidates a real replacement on a player origin.
  if (change.status === "loading" && !isPlayer(tab.url)) {
    replaced(live);
  }
  if (change.status === "complete" && !isPlayer(tab.url) && live.account) {
    // A loading tab can temporarily have no visible URL even during a
    // normal navigation. Clear the account only after leaving the site.
    awaitSignIn(live);
    send(live, {Snapshot:{signed_in:false}});
  }
  if (change.status === "complete" && isPlayer(tab.url)) install(live);
});
chrome.tabs.onRemoved.addListener(id=>{ if (live?.tab === id) stop(live); });
chrome.action.onClicked.addListener(tab=>{
  if (live?.tab === tab.id && live.installed) send(live,"Focus");
});
