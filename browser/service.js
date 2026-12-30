// One local Riff instance, one explicitly approved Deezer tab. No webRequest,
// cookies, downloads, general tab enumeration, history, debugger or storage.
"use strict";
const LOGIN = "https://account.deezer.com/en/login/";
const PLAYER = new Set(["https://www.deezer.com","https://deezer.com"]);
const ORIGIN = chrome.runtime.getURL("");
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
      message?.type !== "connect" || !/^[a-f0-9]{64}$/.test(message.token)) return;
  // A local site can request confirmation. Only an explicit click on our own
  // extension page below is allowed to create the connection.
  reply({accepted:true});
  chrome.tabs.update(sender.tab.id,{url: ORIGIN+"pair.html#"+url.port+"/"+message.token}).catch(()=>{});
});

chrome.runtime.onMessage.addListener((message,sender,reply) => {
  if (sender.id !== chrome.runtime.id || !sender.tab || sender.frameId !== 0) return;
  if (message?.type === "document" && isPlayer(sender.url) && live?.tab === sender.tab.id) {
    install(live);
    return;
  }
  // Chrome may retain the original document fragment in MessageSender.url
  // after history.replaceState. Match the exact trusted extension document.
  if (message?.type !== "approved" || sender.url.split("#",1)[0] !== ORIGIN+"pair.html") return;
  const {port,token} = message;
  if (!Number.isInteger(port) || port < 1024 || port > 65535 || !/^[a-f0-9]{64}$/.test(token)) return;
  start(sender.tab.id,port,token,reply);
  return true;
});

function send(s,payload) {
  if (s !== live || s.ws.readyState !== WebSocket.OPEN) return;
  const text = JSON.stringify(payload);
  if (text.length <= 16000) s.ws.send(text);
}

async function invoke(s,command) {
  if (s !== live || !s.installed) return null;
  try {
    const [frame] = await chrome.scripting.executeScript({
      target:{tabId:s.tab}, world:"MAIN",
      func:(cmd,save,mode,theme) => {
        if (window !== window.top || !["https://www.deezer.com","https://deezer.com"].includes(location.origin)) return null;
        return window.__riff?.(cmd,save,false,mode,theme) ?? null;
      },
      args:[command,s.save,s.mode,s.theme],
    });
    return frame?.result;
  } catch { return null; }
}

async function install(s) {
  if (s !== live || s.installing) return;
  s.installing = true;
  try {
    const tab = await chrome.tabs.get(s.tab);
    if (!isPlayer(tab.url) || live !== s) return;
    await chrome.scripting.executeScript({
      target:{tabId:s.tab},world:"MAIN",files:["player.js"],injectImmediately:true
    });
    s.installed = true;
    await invoke(s,"configure");
    await sample(s);
  } catch { s.installed = false; }
  finally { s.installing = false; }
}

async function sample(s) {
  if (s !== live || s.pending || !s.installed) return;
  s.pending = true;
  try {
    if (s.track && Date.now() < s.until) await invoke(s,{select:s.track});
    else s.track = null;
    const raw = await invoke(s,"snapshot");
    if (s !== live || !raw || typeof raw !== "object") return;
    const data = {};
    for (const key of ["title","artist","album"]) data[key] = typeof raw[key] === "string" ? raw[key].slice(0,240) : "";
    for (const key of ["duration","position","volume","track_id","profile_id"])
      if (Number.isSafeInteger(raw[key]) && raw[key]>=0) data[key] = raw[key];
    for (const key of ["favorite","seekable","blocked","signed_in","ended"])
      if (typeof raw[key] === "boolean") data[key] = raw[key];
    if (typeof raw.cover === "string" && raw.cover.length <= 512 && /^https:\/\/(?:cdn-images|e-cdns-images-\d{1,2})\.dzcdn\.net\/images\/[^?#]+$/.test(raw.cover))
      data.cover = raw.cover;
    if (["playing","paused","unknown"].includes(raw.state)) data.state = raw.state;
    if (["flac","mp3","aac","opus","other","unknown"].includes(raw.format)) data.format = raw.format;
    if (data.blocked || (data.track_id === s.track && data.state === "playing")) s.track = null;
    send(s,{Snapshot:data});
  } finally { s.pending = false; }
}

function stop(s) {
  if (live !== s) return;
  clearInterval(s.timer);
  // Release the theme and quality rules on disconnect. The tab stays open.
  if (s.installed) invoke(s,"disconnect");
  live = null;
  s.ws.close();
  chrome.action.setBadgeText({text:""}).catch(()=>{});
}

async function command(s,body) {
  if (s !== live || typeof body !== "string" || body.length>1024) return;
  let cmd;
  try {cmd = JSON.parse(body);} catch {return;}
  if (cmd === "Quit") {stop(s);return;}
  if (cmd === "Show") {
    const tab = await chrome.tabs.update(s.tab,{active:true});
    await chrome.windows.update(tab.windowId,{focused:true});
  } else if (cmd === "Login") {
    await chrome.tabs.update(s.tab,{url:LOGIN});
  } else if (Number.isSafeInteger(cmd?.Track) && cmd.Track>0) {
    s.track=cmd.Track;
    s.until=Date.now()+18000;
    s.installed=false;
    await chrome.tabs.update(s.tab,{url:"https://www.deezer.com/en/track/"+cmd.Track});
  } else if (cmd?.Control !== undefined) {
    const c=cmd.Control;
    const allowed=["play","pause","toggle","previous","next","lyrics","favorite"];
    if (allowed.includes(c)) await invoke(s,c);
    else if (Number.isInteger(c?.seek) && c.seek>=0 && c.seek<=86400000) await invoke(s,{seek:c.seek});
    else if (Number.isInteger(c?.volume) && c.volume>=0 && c.volume<=100) await invoke(s,{volume:c.volume});
  } else {
    if (["strict","known","observe"].includes(cmd?.Quality)) s.mode = cmd.Quality;
    if (["graphite","covers"].includes(cmd?.Theme)) s.theme = cmd.Theme;
    if (typeof cmd?.Economy === "boolean") s.save = cmd.Economy;
    await invoke(s,"configure");
  }
}

function start(tab,port,token,reply) {
  if (live) stop(live);
  const ws = new WebSocket("ws://127.0.0.1:"+port+"/riff/socket/"+token);
  const s = live = {tab,ws,mode:"strict",theme:"graphite",save:true,installed:false};
  let connected=false;
  ws.onopen = async () => {
    if (live !== s) {ws.close();return;}
    connected=true;
    reply({ok:true});
    chrome.action.setBadgeText({text:"ON",tabId:tab}).catch(()=>{});
    let ticks = 0;
    s.timer = setInterval(()=>{
      if (++ticks % 15 === 0) send(s,"Heartbeat");
      if (s.installed) sample(s);
    },1000);
    try { await chrome.tabs.update(tab,{url:LOGIN}); }
    catch { stop(s); }
  };
  ws.onmessage=e=>command(s,e.data).catch(()=>{});
  ws.onclose=()=>{ if (!connected) reply({ok:false}); stop(s); };
  ws.onerror=()=>ws.close();
}

chrome.tabs.onUpdated.addListener((id,change,tab)=>{
  if (live?.tab !== id) return;
  if (change.status === "loading") live.installed=false;
  if (change.status === "complete" && isPlayer(tab.url)) install(live);
});
chrome.tabs.onRemoved.addListener(id=>{ if (live?.tab === id) stop(live); });
chrome.action.onClicked.addListener(tab=>{
  if (live?.tab === tab.id && live.installed) send(live,"Focus");
});
