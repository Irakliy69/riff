import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const guard = readFileSync(new URL("../crates/riff-player/src/quality.js", import.meta.url), "utf8");
const code = readFileSync(new URL("../crates/riff-player/src/player.js", import.meta.url), "utf8")
  .replace("/* TRANSITION */", () => readFileSync(new URL("../crates/riff-player/src/transition.js", import.meta.url), "utf8"))
  .replace("/* QUALITY_SELECTOR */", () => readFileSync(new URL("../crates/riff-player/src/quality-selector.js", import.meta.url), "utf8"))
  .replace("/* QUALITY_GUARD */", () => guard);

function page({ origin = "https://www.deezer.com", frame = false, globals = {}, listen } = {}) {
  const elements = new Map();
  const audio = [];
  const nodes = [];
  const keys = {}; // The handlers that the browser itself calls for media keys.
  const session = {
    playbackState: "none", setActionHandler(name, handler) { keys[name] = handler; }, setPositionState() {},
  };
  const context = {
    document: {
      querySelector: (selector) => elements.get(selector) || null,
      querySelectorAll: (selector) => selector === "audio" ? audio : [],
      getElementById: (id) => nodes.find(x => x.id === id),
      createElement: () => ({ remove() { nodes.splice(nodes.indexOf(this), 1); } }),
      head: { appendChild(x) { nodes.push(x); } },
      addEventListener: listen,
    },
    location: { origin }, navigator: { mediaSession: session }, performance, URL: class extends URL {},
    ...globals,
  };
  context.window = context;
  context.top = frame ? {} : context;
  runInNewContext(code, context);
  const run = context.__riff && ((cmd, save, hidden, mode = "observe") => context.__riff(cmd, save, hidden, mode));
  return { context, session, keys, audio, nodes, elements, run };
}

test("no scripting on the sign-in domain or in subframes", () => {
  for (const origin of ["https://account.deezer.com", "https://www.deezer.com.evil", "http://www.deezer.com"]) {
    assert.equal(page({origin}).run, undefined);
  }
  assert.equal(page({ frame:true }).run, undefined);
});

test("unknown state is distinct from a positive pause", () => {
  const { run, session } = page();
  assert.equal(run("snapshot").state, "unknown");
  session.playbackState = "paused";
  assert.equal(run("snapshot").state, "paused");
});

test("one current action and one style across 10,000 updates", () => {
  const { run, session, nodes, context } = page();
  let called = -1;
  for (let i=0; i<10_000; i++) {
    session.setActionHandler("nexttrack", () => { called = i; });
    session.metadata = { title: "title" + i, artist: "artist", album: "album" };
    assert.equal(run("snapshot", true, i % 2).title, "title" + i);
  }
  runInNewContext(code, context);
  assert.equal(nodes.length, 1);
  run("next");
  assert.equal(called, 9999);
  session.setActionHandler("nexttrack", null);
  called = -1;
  run("next");
  assert.equal(called, -1);
  run("snapshot", false, false);
  assert.equal(nodes.length, 0);
});

test("media actions, progress and current cover without reading credentials", () => {
  const { run, session } = page();
  let seek, toggled = 0;
  session.setActionHandler("play", () => { toggled++; });
  session.setActionHandler("pause", () => { toggled--; });
  session.setActionHandler("seekto", (event) => { seek=event.seekTime; });
  session.setPositionState({ duration: 180, position: 13.45 });
  session.metadata = { title: "abc", artwork: [{src:"https://cdn-images.dzcdn.net/images/cover/id/250.jpg"}] };
  session.playbackState = "paused";
  run("pause");
  assert.equal(toggled,0);
  run("toggle");
  assert.equal(toggled,1);
  run({seek: 5000});
  assert.equal(seek, 5);
  const snapshot = run("snapshot");
  assert.equal(snapshot.duration,180000);
  assert.equal(snapshot.position,13450);
  assert.equal(snapshot.seekable,true);
  assert.equal(snapshot.cover,session.metadata.artwork[0].src);
  session.playbackState = "playing";
  run("toggle");
  assert.equal(toggled,0);
});

test("HTML audio is usable without Media Session, playback wins over a stale pause", () => {
  const { run, session, audio } = page();
  session.playbackState="paused";
  audio.push({ currentTime: 50, duration: 100, readyState: 4, paused:false, ended:false, seekable:{length:1},
    volume:0.5, pause() { this.paused=true; } });
  assert.equal(run("snapshot").state,"playing");
  run("pause");
  run({seek: 44000});
  run({volume: 60});
  assert.equal(run("snapshot").state,"paused");
  assert.equal(run("snapshot").position,44000);
  assert.equal(run("snapshot").volume,60);
});

test("a deferred background load is not playback until the first audio frame arrives", () => {
  const {audio,run,session}=page();
  session.playbackState="playing";
  const node={currentSrc:"https://cdn.dzcdn.net/sample.flac",currentTime:0,paused:false,ended:false};
  audio.push(node);
  for (const ready of [0,1,2,4]) {
    node.readyState=ready;
    assert.equal(run("snapshot").state,ready<2?"unknown":"playing");
  }
});

test("strict mode refuses MP3 and unverified sources and accepts current FLAC only", () => {
  const { audio, run } = page();
  const element = {readyState:4, ended:false, pause() { this.paused = true; }};
  audio.push(element);
  for (const [file,kind,blocked] of [
    ["17.flac","flac",false],["18.mp3?name=.flac","mp3",true],["19","unknown",true],
    ["20.flac?x=mp3","flac",false],["21.aac","aac",true],
  ]) {
    element.paused = false;
    element.currentSrc = "https://example.dzcdn.net/media/" + file;
    const info = run("snapshot", true, false, "strict");
    assert.equal(info.format,kind);
    assert.equal(info.blocked,blocked);
    assert.equal(element.paused,blocked);
    assert.equal(JSON.stringify(info).includes(file),false);
  }
  element.currentSrc="https://unrelated.example/test.flac";
  element.paused=false;
  assert.equal(run("snapshot",true,false,"known").blocked,false);
  assert.equal(run("snapshot",true,false,"strict").blocked,true);
});

test("MSE maps codec to the correct audio element and notices changeType", () => {
  class SourceBuffer { changeType() {} }
  class MediaSource {
    sourceBuffers = [];
    addSourceBuffer() {
      const buf = new SourceBuffer();
      this.sourceBuffers.push(buf);
      return buf;
    }
  }
  let created=0;
  const context = {
    WeakRef, SourceBuffer, MediaSource,
    URL: { createObjectURL() { return "blob:test/" + created++; } },
  };
  context.URL = class { static createObjectURL() { return "blob:test/" + created++; } };
  const quality = runInNewContext(guard + '\ncreateQualityGuard("strict");', context);
  const a = new MediaSource(), b = new MediaSource();
  const node = { currentSrc:context.URL.createObjectURL(a),paused:false,ended:false,readyState:4,pause(){this.paused=true;} };
  const buf = a.addSourceBuffer('audio/mp4; codecs="fLaC"');
  context.URL.createObjectURL(b);
  b.addSourceBuffer("audio/mpeg");
  assert.equal(quality.inspect(node, "playing", () => {}).format, "flac");
  assert.equal(node.paused,false);
  buf.changeType('audio/mp4; codecs="mp4a.40.2"');
  assert.equal(quality.inspect(node, "playing", () => {}).format, "aac");
  assert.equal(node.paused,true);
});

test("strict mode waits for startup and then pauses a genuinely unidentifiable stream", () => {
  let now = 0, paused = 0;
  const detector = runInNewContext(guard + '\ncreateQualityGuard("strict");',
    {performance:{now: () => now}});
  const snap = () => detector.inspect(null, "playing", () => { paused++; });
  assert.equal(snap().blocked,false);
  now = 3100;
  assert.equal(snap().blocked,false);
  now = 3600;
  assert.equal(snap().blocked,true);
  assert.equal(paused,1);
});

test("prefetching cannot evict active FLAC and a stale block is cleared", () => {
  let serial = 0;
  const ctx = { URL:class { static createObjectURL(){ return "blob:test/" + serial++; }}, performance };
  const quality = runInNewContext(guard + '\ncreateQualityGuard("strict");', ctx);
  const a = { currentSrc:ctx.URL.createObjectURL({type:"audio/flac"}), readyState:4, paused:false,
    ended:false, pause(){this.paused=true;} };
  const inspect=()=>quality.inspect(a,"playing",()=>{});
  assert.equal(inspect().format,"flac");
  for(let i=0;i<1000;i++) ctx.URL.createObjectURL({type:"audio/mpeg"});
  assert.equal(inspect().format,"flac");
  assert.equal(a.paused,false);
  a.currentSrc=ctx.URL.createObjectURL({type:'audio/webm; codecs="vorbis"'});
  assert.equal(inspect().blocked,true);
  assert.equal(a.paused,true);
  a.currentSrc=ctx.URL.createObjectURL({type:'audio/webm; codecs="flac"'});
  a.paused=false;
  assert.equal(inspect().blocked,false);
});

test("active FLAC is not inferred from a title, media settings, or mixed codecs", () => {
  const { audio, session, run } = page();
  session.metadata = {title:"FLAC",artist:"High Fidelity"};
  const a = {currentSrc:"blob:untyped",readyState:4, paused:false, ended:false, pause(){this.paused=true;},
    querySelectorAll:() => [{src:"blob:untyped", type:'audio/mp4; codecs="flac, mp4a.40.2"'}]};
  audio.push(a);
  const snapshot = run("snapshot",true,false,"strict");
  assert.equal(snapshot.format,"unknown");
  assert.equal(snapshot.blocked,true);
  assert.equal(snapshot.state,"paused");
});

test("infinite element duration uses the Media Session duration and finite seek range", () => {
  const { audio, session, run } = page();
  audio.push({ duration:Infinity,currentTime:1, paused:true,ended:false,readyState:3,
    seekable:{length:1,end:()=>65} });
  session.setPositionState({duration:185,position:1});
  assert.equal(run("snapshot").duration,185000);
  assert.equal(run("snapshot").seekable,true);
  run({seek:67000});
  assert.equal(audio[0].currentTime,65);
});

test("a catalogue button cannot hijack playback", () => {
  const { run, context }=page();
  let invoked=false;
  context.document.querySelector = s => s.includes('[data-testid="play_button"]') ?
    {closest:() => ({getAttribute(){return null;},click(){invoked=true;}})} : null;
  run("play");
  assert.equal(invoked,false);
});

const CHOOSER = '[data-testid="profile-selector"],.modal-profiles,[data-testid="choose-profile"]';
const LOGIN_LINK = 'a[href*="account.deezer.com/"][href*="/login"],[data-testid="login-button"]';
const MENU = '[data-testid="user-menu"],[data-testid="profile-button"],.sidebar-user .avatar';
const identity = run => {
  const { signed_in, profile_id } = run("snapshot");
  return [signed_in, profile_id];
};

test("sign-in needs an account, not just a page or a visitor ID", () => {
  const { run, context, elements } = page();
  assert.deepEqual(identity(run), [null, null]);
  elements.set(LOGIN_LINK, {});
  assert.deepEqual(identity(run), [false, null]);
  elements.set(MENU, {});
  assert.deepEqual(identity(run), [false, null]);
  elements.delete(LOGIN_LINK);
  assert.deepEqual(identity(run), [true, null]);
  context.USER = { USER_ID: 0 };
  assert.deepEqual(identity(run), [null, null]);
  context.USER = { USER_ID: "42" };
  assert.deepEqual(identity(run), [true, 42]);
});

test("current Deezer pages report the last public profile marker without USER", () => {
  const {context,elements,run} = page();
  context.dataLayer = [{deezer_user_id:42}, {event:"load"}];
  assert.deepEqual(identity(run),[true,42]);
  elements.set(CHOOSER,{});
  context.dataLayer.push({deezer_user_id:"75"});
  assert.deepEqual(identity(run),[null,null]);
  elements.delete(CHOOSER);
  assert.deepEqual(identity(run),[true,75]);
  elements.set('a[href$="/login"],a[href$="/login/"],a[href*="/login?"],[data-testid="signup-button"]',{});
  assert.deepEqual(identity(run),[false,null]);
  elements.clear();
  elements.set(MENU,{});
  for (const id of [0,"0",null,"",false,true,"0xa5","1e5","-17","2.1",1.3,{},[15],Number.MAX_SAFE_INTEGER+1]) {
    context.dataLayer.push({deezer_user_id:id});
    assert.deepEqual(identity(run),[null,null]);
  }
  context.dataLayer = [{deezer_user_id:75},...Array(128).fill(null)];
  elements.clear();
  assert.deepEqual(identity(run),[null,null]);
});

test("an explicit guest marker settles only after loading and outside the chooser", () => {
  const {context,elements,run} = page();
  context.dataLayer = [{deezer_user_id:"0"}];
  context.document.readyState = "loading";
  assert.deepEqual(identity(run),[null,null]);
  context.document.readyState = "complete";
  assert.deepEqual(identity(run),[false,null]);
  elements.set(CHOOSER,{});
  assert.deepEqual(identity(run),[null,null]);
  elements.delete(CHOOSER);
  elements.set(MENU,{});
  assert.deepEqual(identity(run),[null,null]);
  elements.clear();
  context.dataLayer.push({deezer_user_id:"unknown"});
  assert.deepEqual(identity(run),[null,null]);
  context.dataLayer.push({deezer_user_id:75});
  assert.deepEqual(identity(run),[true,75]);
});

test("a long-running page keeps its observed member without an unbounded scan", () => {
  const {context,elements,run} = page();
  const layer = context.dataLayer = [{deezer_user_id:75}];
  assert.deepEqual(identity(run),[true,75]);
  for (let batch=0; batch<20; batch++) {
    layer.push(...Array(100).fill(null));
    assert.deepEqual(identity(run),[true,75]);
  }
  layer.push({deezer_user_id:42});
  assert.deepEqual(identity(run),[true,42]);
  layer.push(...Array(128).fill(null));
  assert.deepEqual(identity(run),[true,42]);
  elements.set(CHOOSER,{});
  assert.deepEqual(identity(run),[null,null]);
  elements.delete(CHOOSER);
  assert.deepEqual(identity(run),[null,null]);
  layer.push({deezer_user_id:84});
  assert.deepEqual(identity(run),[true,84]);
  layer.push({deezer_user_id:0},...Array(128).fill(null));
  assert.deepEqual(identity(run),[null,null]);
  layer.push({deezer_user_id:47});
  assert.deepEqual(identity(run),[true,47]);
  context.dataLayer = [...layer,...Array(128).fill(null)];
  assert.deepEqual(identity(run),[null,null]);
});

test("a fresh personal link overrides a stale page marker but a visitor has no profile", () => {
  const {context,elements,run} = page();
  const link = '.sidebar-user a[href*="/profile/"],[data-testid="user-menu"] a[href*="/profile/"],a[data-testid="profile-link"]';
  context.dataLayer = [{deezer_user_id:0}];
  elements.set(link,{getAttribute:()=>"/en/profile/55"});
  assert.deepEqual(identity(run),[true,55]);
  context.dataLayer.push({deezer_user_id:12});
  assert.deepEqual(identity(run),[true,55]);
  elements.delete(link);
  assert.deepEqual(identity(run),[true,55]);
  context.dataLayer.push({deezer_user_id:0});
  assert.deepEqual(identity(run),[null,null]);
  context.dataLayer.push({deezer_user_id:39});
  context.USER = { USER_ID:0 };
  assert.deepEqual(identity(run),[null,null]);
  context.USER = { USER_ID:42 };
  assert.deepEqual(identity(run),[true,42]);
});

test("the Family chooser hides the account until a profile is chosen", () => {
  const { run, context, elements } = page();
  context.USER = { USER_ID: 42 };
  elements.set(CHOOSER, {});
  elements.set(LOGIN_LINK, {});
  assert.deepEqual(identity(run), [null, null]);
  elements.set(CHOOSER, { checkVisibility: () => true });
  assert.deepEqual(identity(run), [null, null]);
  elements.set(CHOOSER, { checkVisibility: () => false });
  assert.deepEqual(identity(run), [false,null]);
  elements.delete(LOGIN_LINK);
  assert.deepEqual(identity(run), [true, 42]);
  elements.delete(CHOOSER);
  context.USER = { USER_ID: 43 };
  assert.deepEqual(identity(run), [true, 43]);
});

test("a requested song is clicked once and never behind the Family chooser", () => {
  const { run, context, elements } = page();
  let clicks = 0;
  const target = { getAttribute: () => null, click() { clicks++; } };
  const row = { querySelector: () => ({ closest: () => target }) };
  elements.set('main a[href$="/track/7"],.datagrid a[href$="/track/7"]', { closest: () => row });
  run({ select: 7 });
  assert.equal(clicks, 0);
  context.USER = { USER_ID: 42 };
  elements.set(CHOOSER, {});
  run({ select: 7 });
  assert.equal(clicks, 0);
  elements.delete(CHOOSER);
  run({ select: 8 });
  assert.equal(clicks, 0);
  run({ select: 7 });
  run({ select: 7 });
  assert.equal(clicks, 1);
});

// A page whose engine has real media elements, so the script can follow a
// detached new Audio() and the events of elements in the document.
function mediaPage() {
  const captured = new Map();
  class HTMLMediaElement {
    paused = true; ended = false; readyState = 0; currentTime = 0; duration = 100;
    currentSrc = ""; volume = 1; error = null; clicks = 0; listeners = new Map();
    constructor(tagName = "AUDIO", inDocument = false) { this.tagName = tagName; this.inDocument = inDocument; }
    addEventListener(name, listener, capture) {
      const known = this.listeners.get(name) || [];
      this.listeners.set(name, capture ? [listener, ...known] : [...known, listener]);
    }
    removeEventListener(name, listener) {
      this.listeners.set(name,(this.listeners.get(name) || []).filter(item => item !== listener));
    }
    fire(name) {
      if (this.inDocument) for (const listener of captured.get(name) || []) listener({target:this});
      for (const listener of this.listeners.get(name) || []) listener({target:this});
    }
    get src() { return this.currentSrc; }
    set src(value) { this.currentSrc = value; this.ended = false; this.currentTime = 0; this.readyState = 4; }
    play() { this.paused = false; this.ended = false; return Promise.resolve(); }
    pause() { this.paused = true; }
    start() { this.play(); this.fire("playing"); }
    finish() { this.currentTime = this.duration; this.paused = true; this.ended = true; this.fire("ended"); }
  }
  const made = page({ globals: { HTMLMediaElement, setTimeout: () => 1, clearTimeout() {} }, listen(name, listener) {
    captured.set(name, [...captured.get(name) || [], listener]);
  } });
  const create = (inDocument, file = "1.flac", tag) => {
    const element = new HTMLMediaElement(tag, inDocument);
    element.src = "https://example.dzcdn.net/media/" + file;
    if (inDocument && element.tagName === "AUDIO") made.audio.push(element);
    return element;
  };
  // Every play button for the song counts its clicks.
  const song = id => {
    const target = { clicks: 0, getAttribute: () => null, click() { this.clicks++; } };
    const row = { querySelector: () => ({ closest: () => target }) };
    made.elements.set(`main a[href$="/track/${id}"],.datagrid a[href$="/track/${id}"]`, { closest: () => row });
    return target;
  };
  const press = (name, isTrusted = true) => { for (const listener of captured.get(name) || []) listener({isTrusted}); };
  return { ...made, create, song, press };
}

// Song 7 was requested by Riff and one snapshot saw it playing.
function requested(setup) {
  const made = mediaPage();
  const service = { id: 7, now: 0 };
  made.context.performance = { now: () => service.now };
  made.context.USER = { USER_ID: 42 };
  made.context.dzPlayer = { getCurrentSong: () => ({ SNG_ID: service.id }) };
  const target = made.song(7), a = made.create(false);
  setup?.(a, made, service);
  made.run({ select: 7 });
  a.start();
  const snap = (mode = "strict") => made.run("snapshot", true, false, mode);
  assert.deepEqual([snap().ended, snap().state], [false, "playing"]);
  const autoplay = (element, id = 8) => { service.id = id; element.start(); };
  return { ...made, service, target, a, snap, autoplay };
}

for (const inDocument of [true, false]) {
  const kind = inDocument ? "document" : "detached";
  test(`the end of ${kind} audio is reported until it plays again`, () => {
    const { run, create } = mediaPage();
    const a = create(inDocument);
    a.start();
    assert.equal(run("snapshot").ended, false);
    a.pause();
    assert.deepEqual([run("snapshot").ended, run("snapshot").state], [false, "paused"]);
    run("play");
    assert.deepEqual([run("snapshot").ended, run("snapshot").state], [false, "playing"]);
    for (let i = 0; i < 2; i++) {
      a.finish();
      assert.deepEqual([run("snapshot").ended, run("snapshot").state], [true, "paused"]);
      run("play");
      a.fire("playing");
      assert.deepEqual([run("snapshot").ended, run("snapshot").state], [false, "playing"]);
    }
  });

  test(`a preloaded song does not hide the end of ${kind} audio`, () => {
    const { run, create } = mediaPage();
    const a = create(inDocument), next = create(true, "2.flac");
    a.start();
    assert.equal(run("snapshot").ended, false);
    a.finish();
    assert.equal(run("snapshot").ended, true);
    next.start();
    assert.deepEqual([run("snapshot").ended, run("snapshot").state], [false, "playing"]);
  });
}

test("idle audio and an unrelated video never end a song", () => {
  const { run, create } = mediaPage();
  const idle = create(true), video = create(true, "clip.mp4", "VIDEO");
  idle.finish();
  video.muted = true;
  video.start();
  video.finish();
  assert.equal(run("snapshot").ended, false);
  const a = create(false, "2.flac");
  a.start();
  idle.finish();
  video.finish();
  assert.equal(run("snapshot").ended, false);
  a.pause();
  assert.equal(run("snapshot").ended, false);
});

test("a starting song clears the end and a failed one does not", () => {
  const { run, create } = mediaPage();
  const a = create(false), next = create(false, "2.flac");
  a.start();
  a.finish();
  next.play();
  assert.equal(run("snapshot").ended, false);
  next.pause();
  assert.equal(run("snapshot").ended, true);
  next.play();
  next.error = {};
  assert.equal(run("snapshot").ended, true);
});

test("a stale Media Session after the end is neither playback nor a quality block", () => {
  const { run, create, context, session } = mediaPage();
  let now = 0;
  context.performance = { now: () => now };
  const a = create(false);
  a.start();
  session.playbackState = "playing";
  assert.equal(run("snapshot", true, false, "strict").format, "flac");
  a.finish();
  for (now = 0; now < 10_000; now += 1000) {
    const info = run("snapshot", true, false, "strict");
    assert.deepEqual([info.ended, info.state, info.blocked], [true, "paused", false]);
  }
  // Deezer itself reports sound that no known element makes.
  context.dzPlayer = { isPlaying: () => true };
  assert.equal(run("snapshot", true, false, "strict").blocked, false);
  now += 3600;
  assert.equal(run("snapshot", true, false, "strict").blocked, true);
});

test("the same song can be requested again after its end, with one click", () => {
  const { run, create, context, song } = mediaPage();
  context.USER = { USER_ID: 42 };
  context.dzPlayer = { getCurrentSong: () => ({ SNG_ID: 7 }) };
  const target = song(7), a = create(false);
  run({ select: 7 });
  a.start();
  run({ select: 7 });
  assert.equal(target.clicks, 1);
  a.finish();
  for (let i = 0; i < 3; i++) {
    run({ select: 7 });
    run("snapshot");
  }
  assert.equal(target.clicks, 2);
});

test("the end of a requested song is reported once when Deezer continues first", () => {
  const { run, create, context, song } = mediaPage();
  let current = 7;
  context.USER = { USER_ID: 42 };
  context.dzPlayer = { getCurrentSong: () => ({ SNG_ID: current }) };
  song(7);
  const a = create(false);
  const continues = () => {
    a.finish();
    current = 8;
    a.src = "https://example.dzcdn.net/media/2.flac";
    a.start();
  };
  run({ select: 7 });
  a.start();
  assert.equal(run("snapshot").ended, false);
  continues();
  assert.deepEqual([run("snapshot").ended, run("snapshot").ended], [true, false]);
  // Songs that Deezer chose by itself are not a request from Riff.
  continues();
  assert.equal(run("snapshot").ended, false);
  // A newer request replaces the end.
  current = 7;
  run({ select: 7 });
  assert.equal(run("snapshot").ended, false);
  continues();
  run("pause");
  assert.equal(run("snapshot").ended, false);
});

for (const file of ["2.flac", "2.mp3"]) {
  test(`autoplay of ${file} after a requested song is held and hides nothing`, () => {
    const { create, a, snap, autoplay, service } = requested();
    const next = create(false, file);
    a.finish();
    for (let i = 0; i < 3; i++) {
      autoplay(next, 8 + i);
      assert.equal(next.paused, true);
    }
    // The end arrives without a quality block, which would cancel the queue.
    for (let i = 0; i < 5; i++, service.now += 1000) {
      const info = snap();
      assert.deepEqual([info.ended, info.blocked, info.state], [true, false, "paused"]);
      autoplay(next);
      assert.equal(next.paused, true);
    }
  });
}

test("the site's own end listener may replace the source or start another element at once", () => {
  for (const replace of [
    a => { a.src = "https://example.dzcdn.net/media/2.mp3"; return a; },
    (a, create) => create(false, "2.mp3"),
  ]) {
    let next;
    const { a, snap } = requested((a, { create }, service) => a.addEventListener("ended", () => {
      next = replace(a, create);
      service.id = 8;
      next.start();
    }));
    a.finish();
    assert.equal(next.paused, true);
    const info = snap();
    assert.deepEqual([info.ended, info.blocked], [true, false]);
  }
});

test("a source replaced or a song started before the end event keeps the end", () => {
  const first = requested();
  Object.assign(first.a, { paused: true, ended: true });
  first.a.src = "https://example.dzcdn.net/media/2.flac";
  first.autoplay(first.a);
  assert.equal(first.a.paused, true);
  assert.deepEqual([first.snap().ended, first.snap().ended], [true, false]);

  const second = requested(), next = second.create(false, "2.flac");
  next.play();
  second.a.finish();
  assert.equal(next.paused, true);
  next.fire("playing");
  assert.equal(second.snap().ended, true);
});

test("a reported end does not return when later playback fails", () => {
  const { create, a, snap, press } = requested();
  const next = create(false, "2.flac");
  a.finish();
  assert.equal(snap().ended, true);
  press("pointerdown");
  next.play();
  assert.equal(snap().ended, false);
  next.pause();
  assert.deepEqual([snap().ended, snap().ended], [false, false]);
});

test("the user, a media key, Riff or time can release the hold; the page itself cannot", () => {
  for (const [free, let_go] of [
    [false, ({ press }) => press("pointerdown", false)],
    [false, ({ run }) => run("pause")],
    [false, ({ run }) => run({ select: 99 })],
    [true, ({ press }) => press("pointerdown")],
    [true, ({ press }) => press("keydown")],
    [true, ({ run }) => run("play")],
    [true, ({ run }) => run("next")],
    [true, ({ keys }) => keys.nexttrack({ action: "nexttrack" })],
    [true, ({ service }) => { service.now += 30_000; }],
    [true, ({ run }) => run("disconnect")],
  ]) {
    const made = requested((a, { session }) => session.setActionHandler("nexttrack", () => {}));
    const { create, a, autoplay } = made;
    a.finish();
    let_go(made);
    const next = create(false, "2.flac");
    autoplay(next);
    assert.equal(next.paused, !free, let_go.toString());
  }
});

test("pausing after the end cancels its report but autoplay stays held", () => {
  const { create, a, run, snap, autoplay } = requested();
  a.finish();
  a.src = "https://example.dzcdn.net/media/2.flac";
  run("pause");
  autoplay(a);
  assert.equal(a.paused, true);
  assert.equal(snap().ended, false);
  const next = create(false, "3.flac");
  autoplay(next, 9);
  assert.equal(next.paused, true);
});

test("songs the user or Deezer chose are never held after their end", () => {
  // Never requested, requested but not seen playing, and replaced by the user.
  const plain = mediaPage();
  const own = plain.create(false), following = plain.create(false, "2.flac");
  own.start();
  plain.run("snapshot");
  own.finish();
  following.start();
  assert.equal(following.paused, false);

  const unseen = mediaPage();
  unseen.context.USER = { USER_ID: 42 };
  unseen.context.dzPlayer = { getCurrentSong: () => ({ SNG_ID: 5 }) };
  unseen.song(7);
  const old = unseen.create(false), after = unseen.create(false, "2.flac");
  old.start();
  unseen.run({ select: 7 });
  unseen.run("snapshot");
  old.finish();
  after.start();
  assert.equal(after.paused, false);

  for (const seen of [true, false]) {
    const { a, snap, autoplay, create } = requested();
    a.src = "https://example.dzcdn.net/media/2.flac";
    autoplay(a);
    if (seen) assert.equal(snap().state, "playing");
    a.finish();
    const next = create(false, "3.flac");
    autoplay(next, 9);
    assert.equal(next.paused, false);
    assert.equal(snap().ended, false);
  }
});

test("a requested song that strict mode blocked is not owned", () => {
  const { run, create, context, song } = mediaPage();
  context.USER = { USER_ID: 42 };
  context.dzPlayer = { getCurrentSong: () => ({ SNG_ID: 7 }) };
  song(7);
  const a = create(false, "1.mp3"), next = create(false, "2.flac");
  run({ select: 7 });
  a.start();
  a.paused = false;
  assert.deepEqual([run("snapshot", true, false, "strict").blocked, a.paused], [true, true]);
  a.finish();
  next.start();
  assert.equal(next.paused, false);
});

test("a held song that Deezer still shows as playing is paused through its own control", () => {
  let pauses = 0, playing = false;
  const { a, create, context, session, snap, autoplay } = requested();
  context.dzPlayer.isPlaying = () => playing;
  session.setActionHandler("pause", () => { pauses++; playing = false; });
  const next = create(false, "2.mp3");
  a.finish();
  playing = true;
  autoplay(next);
  const info = snap();
  assert.deepEqual([info.ended, info.state, info.blocked, pauses], [true, "paused", false, 1]);
  snap();
  assert.equal(pauses, 1);
});

test("disconnect pauses only the song Riff requested and clears its ownership", () => {
  const riff = requested();
  riff.session.setActionHandler("pause", () => { throw new Error("broken"); });
  riff.run("disconnect");
  assert.equal(riff.a.paused, true);
  // The same tab now belongs to the user.
  riff.a.start();
  riff.run("disconnect");
  assert.equal(riff.a.paused, false);
  riff.a.finish();
  const next = riff.create(false, "2.flac");
  riff.autoplay(next);
  assert.equal(next.paused, false);

  // Requested and already audible, but no snapshot has seen it yet.
  const early = mediaPage();
  early.context.USER = { USER_ID: 42 };
  early.context.dzPlayer = { getCurrentSong: () => ({ SNG_ID: 7 }) };
  early.song(7);
  const b = early.create(false);
  early.run({ select: 7 });
  b.start();
  early.run("disconnect");
  assert.equal(b.paused, true);

  // The user moved on to another song, or Riff never requested any.
  const moved = requested();
  moved.a.src = "https://example.dzcdn.net/media/2.flac";
  moved.autoplay(moved.a);
  moved.run("disconnect");
  assert.equal(moved.a.paused, false);
  const personal = mediaPage(), c = personal.create(false);
  c.start();
  personal.run("snapshot");
  personal.run("disconnect");
  assert.equal(c.paused, false);
});

test("pause falls back to the audio element when the site's control fails or does nothing", () => {
  for (const handler of [() => {}, () => { throw new Error("broken"); }, () => Promise.reject(new Error("late"))]) {
    const { run, session, create } = mediaPage();
    const a = create(false);
    session.setActionHandler("pause", handler);
    a.start();
    run("pause");
    assert.equal(a.paused, true);
    assert.equal(run("snapshot").state, "paused");
  }
});

test("all three theme names are applied and unknown ones are ignored", () => {
  const { context } = page();
  const attrs = new Map();
  context.document.documentElement = {
    getAttribute: name => attrs.get(name), setAttribute: (name, value) => attrs.set(name, value)
  };
  for (const theme of ["graphite", "covers", "spotify"]) {
    context.__riff("configure", true, false, "strict", theme);
    assert.equal(attrs.get("data-riff"), theme);
  }
  context.__riff("configure", true, false, "strict", "other");
  assert.equal(attrs.get("data-riff"), "spotify");
});

test("changing the appearance reuses one style and does not touch transport", () => {
  const {context,nodes,session} = page();
  const attrs = new Map();
  context.document.documentElement = {
    getAttribute:name=>attrs.get(name), setAttribute:(name,value)=>attrs.set(name,value)
  };
  let paused=false;
  session.setActionHandler("pause",()=>{paused=true;});
  for (let i=0; i<500; i++) context.__riff("configure",true,false,"strict",i%2?"covers":"graphite");
  assert.equal(attrs.get("data-riff"),"covers");
  assert.equal(nodes.filter(n=>n.id==="riff-appearance").length,1);
  assert.equal(paused,false);
});

test("a visible profile link follows a Family switch and hidden login controls are ignored", () => {
  const {run, context, elements} = page();
  const link = '.sidebar-user a[href*="/profile/"],[data-testid="user-menu"] a[href*="/profile/"],a[data-testid="profile-link"]';
  context.USER = { USER_ID: 42 };
  elements.set(link, {getAttribute: () => "/en/profile/77"});
  assert.deepEqual(identity(run), [true,77]);
  elements.set(link, {getAttribute: () => "/en/profile/81", checkVisibility:()=>false});
  assert.deepEqual(identity(run), [true,81]);
  elements.delete(link);
  assert.deepEqual(identity(run), [true,81]);
  context.USER = undefined;
  elements.set(LOGIN_LINK, {checkVisibility: () => false});
  elements.set(MENU, {});
  assert.deepEqual(identity(run), [true,null]);
});

test("delayed DOM readiness preserves the latest theme and respects disconnect", () => {
  let loaded;
  const { context } = page({listen: (name, callback) => {
    if (name === "DOMContentLoaded") loaded = callback;
  }});
  context.__riff("configure",false,false,"strict","covers");
  const attrs = new Map();
  context.document.documentElement = {
    getAttribute: name => attrs.get(name), setAttribute: (name,value) => attrs.set(name,value),
    removeAttribute: name => attrs.delete(name),
  };
  loaded();
  assert.equal(attrs.get("data-riff"), "covers");
  context.__riff("disconnect");
  loaded();
  assert.equal(attrs.has("data-riff"), false);
});

test("exact song page skips unrelated rows and can fall back from a breadcrumb to the main button", () => {
  const {run, context, elements} = page();
  context.USER = {USER_ID: 42};
  context.location.pathname = "/en/track/7";
  elements.set('main a[href$="/track/7"],.datagrid a[href$="/track/7"]',
    {closest: () => ({querySelector: () => null})});
  const clicks = [];
  const play = (id, row) => ({closest: () => ({
    closest: () => row, getAttribute: () => null, click: () => clicks.push(id),
  })});
  const nodes = [play(8, {})];
  elements.set('main,[role="main"],.page-content', {querySelectorAll: () => nodes});
  run({select: 7});
  assert.deepEqual(clicks, []);
  nodes.push(play(7,null));
  run({select: 7});
  assert.deepEqual(clicks, [7]);
});

// Deezer's track action bar is a <ul role="group">, with one <li> per
// action. A list of recommendations may contain a very similar Play icon.
function trackActions() {
  const p = page(), clicks = [], controls = [];
  p.context.USER = { USER_ID: 42 };
  p.context.location.pathname = "/ru/track/7/";
  p.elements.set('main,[role="main"],.page-content', {querySelectorAll: () => controls});
  function add(name, { group = true, nested = false, testid = "track_mix-play-button" } = {}) {
    const list = { matches: selector => group && selector.includes('role="group"'),
      closest: () => nested ? {} : null };
    const li = { matches: selector => selector === "li", parentElement:list };
    const button = {
      closest: selector => selector === "button" ? button : li,
      getAttribute: name => name === "data-testid" ? testid : null,
      click: () => clicks.push(name),
    };
    controls.push(button);
    return button;
  }
  return { ...p, clicks, add };
}

test("the Listen action in a track header list starts the requested song exactly once", () => {
  const {run,add,clicks,elements} = trackActions();
  add("recommendation", { nested:true });
  add("generic", { testid:"play_button" });
  add("other list", { group:false });
  const target = add("requested");
  run({select: 8});
  elements.set(CHOOSER, {});
  run({select: 7});
  elements.delete(CHOOSER);
  target.disabled = true;
  run({select: 7});
  assert.deepEqual(clicks, []);
  target.disabled = false;
  run({select: 7});
  run({select: 7});
  assert.deepEqual(clicks, ["requested"]);
});

test("no track matches a nested group or two conflicting header actions", () => {
  const {run,add,clicks} = trackActions();
  add("in a recommendation", {nested:true});
  run({select: 7});
  add("one");
  add("two");
  run({select: 7});
  assert.deepEqual(clicks, []);
});

test("the current Deezer transport works without Media Session action handlers", () => {
  const {run,elements} = page();
  const clicked = [];
  let state = "play";
  const bar = {querySelector(selector) {
    const name = ["play_button_"+state, "next_track_button", "previous_track_button",
      "add_to_favorite_button_off"].find(id => selector.includes('"'+id+'"'));
    if (!name) return null;
    const target = { closest: () => target, getAttribute: () => null,
      click: () => { clicked.push(name); if (name.startsWith("play_button_")) state = state === "play" ? "pause" : "play"; } };
    return target;
  }};
  elements.set('[data-testid="miniplayer_container"]', bar);
  run("play");
  assert.equal(run("snapshot").state, "playing");
  run("pause");
  run("next");
  run("previous");
  run("favorite");
  assert.deepEqual(clicked, ["play_button_play","play_button_pause","next_track_button",
    "previous_track_button","add_to_favorite_button_off"]);
});

function planned(options = {}) {
  const p = requested();
  p.context.dzPlayer.getNextSong = () => ({ SNG_ID: 8 });
  p.plan = (overrides = {}) => p.context.__riff("snapshot", true, false, "strict", "spotify", {
    quality:"service", current:7, next:8, ...options, ...overrides,
  });
  p.plan();
  return p;
}

test("a prepared album continues once with no second play request", () => {
  const p = planned();
  p.a.volume = .43;
  p.a.finish();
  assert.equal(p.plan().ended, false);
  const next = p.create(false,"8.flac");
  p.autoplay(next);
  const s = p.plan();
  assert.deepEqual([s.track_id, s.handoff_from, s.state, s.ended, s.volume], [8,7,"playing",false,43]);
  assert.equal(next.paused,false);
  assert.equal(p.plan({current:8,next:9}).handoff_from,null);
  assert.equal(p.target.clicks,1);
  next.finish();
  assert.equal(p.snap().ended,true);
});

test("pause after the click still cancels a late audio start", () => {
  const p = mediaPage();
  p.context.USER = { USER_ID: 42 };
  p.context.dzPlayer = { getCurrentSong: () => ({ SNG_ID: 7 }) };
  const target = p.song(7);
  p.run({select:7});
  p.run("pause");
  const late = p.create(false);
  late.start();
  assert.equal(late.paused,true);
  p.run({select:7});
  late.start();
  assert.equal(late.paused,false);
  assert.equal(target.clicks,2);
});

test("pause or toggle at an unreported end prevents automatic advancement", () => {
  for (const command of ["pause", "toggle"]) {
    const p = planned();
    p.a.finish();
    p.run(command);
    assert.equal(p.snap().ended,false);
    assert.equal(p.a.paused,true);
    const late = p.create(false,"8.flac");
    p.autoplay(late);
    assert.equal(late.paused,true);
    assert.equal(p.snap().ended,false);
  }
});

test("a prepared start can precede its ID but cannot override a pause, expiry or new source", () => {
  for (const condition of ["normal","paused","expired","replaced","wrong"]) {
    const p = planned();
    p.a.finish();
    const next = p.create(false,"8.flac");
    next.start(); // play() arrives while track 7 is still in the header.
    assert.equal(next.paused,true);
    if (condition === "paused") p.run("pause");
    if (condition === "expired") p.service.now += 1900;
    if (condition === "replaced") next.src = "other.flac";
    p.service.id = condition === "wrong" ? 9 : 8;
    const snap = p.plan();
    assert.equal(next.paused,condition !== "normal",condition);
    assert.equal(snap.handoff_from,condition === "normal" ? 7 : null,condition);
  }
});

test("pausing a confirmed handoff retains the pair until the host acknowledges it", () => {
  const p = planned();
  p.a.finish();
  const next = p.create(false,"8.flac");
  p.autoplay(next);
  p.run("pause");
  assert.equal(next.paused,true);
  const s = p.plan();
  assert.deepEqual([s.handoff_from, s.track_id, s.state, s.ended], [7, 8, "paused", false]);
});

test("an edit before acknowledgement returns control to the updated queue", () => {
  const p = planned();
  p.a.finish();
  const next = p.create(false,"8.flac");
  p.autoplay(next);
  const s = p.plan({next:10});
  assert.deepEqual([next.paused,s.ended,s.handoff_from], [true,true,null]);
  assert.equal(p.plan({next:10}).ended,false);
});

test("a brief Family chooser can defer a handoff, a different profile drops it", () => {
  for (const id of [42, 105]) {
    const p = planned({profile:42});
    p.a.finish();
    p.autoplay(p.create(false,"8.flac"));
    const chooser = '[data-testid="profile-selector"],.modal-profiles,[data-testid="choose-profile"]';
    p.elements.set(chooser,{});
    assert.equal(p.plan().signed_in,null);
    p.elements.delete(chooser);
    p.context.USER.USER_ID = id;
    const settling = p.context.__riff("snapshot", true, false, "strict", "spotify", {settling:true,profile:42});
    assert.equal(settling.handoff_from,id === 42 ? 7 : null);
    assert.equal(p.plan({profile:id}).handoff_from,id === 42 ? 7 : null);
  }
});

test("seeking back to the start does not reapply the automatic fade-in", () => {
  const p = planned({intro_ms:2000});
  p.run({volume:60});
  p.a.currentTime = 5;
  assert.equal(p.plan().volume,60);
  p.run({seek:0});
  p.a.currentTime = 0;
  assert.equal(p.plan().volume,60);
  assert.equal(p.a.volume,.6);
});

test("a prepared handoff that does not start falls back to the host queue", () => {
  const p = planned();
  p.a.finish();
  assert.equal(p.snap().ended,false);
  p.service.now += 2100;
  assert.equal(p.snap().ended,true);
  const late = p.create(false, "8.flac");
  p.autoplay(late);
  assert.equal(late.paused,true);
  assert.equal(p.snap().handoff_from,null);
});

test("an edit at the boundary cancels the prepared handoff and a different id stays held", () => {
  for (const edit of [false,true]) {
    const p = planned();
    p.a.finish();
    if (edit) assert.equal(p.plan({next:10}).ended,true);
    const wrong=p.create(false,"9.flac");
    p.autoplay(wrong, edit ? 8 : 9);
    assert.equal(wrong.paused,true);
    p.service.now += 2200;
    assert.equal(p.snap().handoff_from,null);
  }
});

test("a prepared lossy source never bypasses the FLAC guard", () => {
  const p = planned();
  p.a.finish();
  const next = p.create(false,"8.mp3");
  p.autoplay(next);
  assert.equal(next.paused,true);
  const s = p.plan();
  assert.equal(s.blocked,true);
  assert.equal(s.format,"mp3");
  assert.equal(s.handoff_from,7);
});

test("one continuous source can change metadata only at a prepared boundary", () => {
  for (const action of ["early","manual","native"]) {
    const p = planned();
    p.a.currentTime = action === "early" ? 11 : 99;
    p.plan();
    p.service.now += 1010;
    if (action === "manual") p.press("pointerdown");
    p.a.currentTime = .01;
    p.service.id = 8;
    assert.equal(p.plan().handoff_from,action === "native" ? 7 : null);
  }
});

test("the tail and the next intro change real gain but keep logical volume stable", () => {
  const p = planned({fade_ms:2000});
  p.run({volume:60});
  p.a.currentTime = 99;
  let info=p.plan();
  assert.ok(p.a.volume > .39 && p.a.volume < .47);
  assert.equal(info.volume,60);
  p.a.finish();
  const next=p.create(false, "8.flac");
  p.autoplay(next);
  assert.ok(next.volume < .01);
  next.currentTime=1;
  info=p.plan();
  assert.equal(info.volume,60);
  assert.ok(next.volume > .39 && next.volume < .47);
  p.run("disconnect");
  assert.equal(next.volume,.6);
  assert.equal(next.paused,true);
});

// Album 5 lists songs 17, 7 and 8. Its rows have no track links.
function albumPage({ songs = [17, 7, 8], sorted = false, edit } = {}) {
  const p = page(), clicks = [], opened = [], service = { now: 0 };
  p.context.USER = { USER_ID: 42 };
  p.context.performance = { now: () => service.now };
  Object.assign(p.context.location, { pathname: "/en/album/5", assign: url => opened.push(url) });
  const rows = [[17, "First"], [7, "Second"], [8, "Third"]].map(([id, name], i) =>
    ({ id, index: i + 1, title: `${i + 1}. ${name}`, labels: [`Play ${name} by Artist`, `Add ${name} to favorites`] }));
  edit?.(rows);
  const nodes = rows.map(row => ({
    index: row.index,
    querySelector: s => s === '[data-testid="title"]' && row.title !== null ? { textContent: row.title } : null,
    querySelectorAll: s => s === "button[aria-label]" ? row.labels.map(label => ({
      disabled: row.disabled,
      getAttribute: name => name === "aria-label" ? label : null, click: () => clicks.push([row.id, label]),
    })) : [],
  }));
  p.elements.set('main,[role="main"],.page-content', {
    querySelector: s => sorted && s.includes("aria-sort") ? {} : null,
    querySelectorAll: s => nodes.filter(node => s === `[role="row"][aria-rowindex="${node.index}"]`),
  });
  const all = p.context.document.querySelectorAll;
  p.context.document.querySelectorAll = s => s === 'meta[property="music:song"]' ?
    songs.map(id => ({ content: typeof id === "string" ? id : `https://www.deezer.com/track/${id}` })) : all(s);
  const select = (id = 7, album = 5) => p.context.__riff({ select: id }, true, false, "observe", "spotify",
    { quality: "service", current: id, album, title_key: id === 7 ? 2472554644 : null });
  return { ...p, clicks, opened, service, select };
}

test("an album song is played once from exactly its own row", () => {
  for (const [id, label] of [[17, "Play First by Artist"], [7, "Play Second by Artist"], [8, "Play Third by Artist"]]) {
    const p = albumPage({ edit: rows => rows.reverse() }); // DOM order is not the row number.
    p.select(id);
    p.select(id);
    assert.deepEqual(p.clicks, [[id, label]]);
    assert.deepEqual(p.opened, []);
  }
  const plain = albumPage({ edit: rows => { rows[1].title = "Second"; rows[1].labels = ["Слушать Second"]; } });
  plain.select();
  assert.deepEqual(plain.clicks, [[7, "Слушать Second"]]);
  const german = albumPage({ edit: rows => { rows[1].labels = ["Second von Artist abspielen"]; } });
  german.select();
  assert.deepEqual(german.clicks, [[7, "Second von Artist abspielen"]]);
});

test("localized album labels match the requested song and skip like and menu actions", () => {
  for (const label of ["Слушать трек Second исполнителя Artist", "Spiele Second von Artist",
    "Écouter Second par Artist", "Reproducir Second de Artist", "Reproduzir Second de Artist",
    "Ascolta Second di Artist"]) {
    const p = albumPage({edit:rows=>{ rows[1].labels = ["Add Second to favorites", label, "Show menu"]; }});
    p.select();
    assert.deepEqual(p.clicks, [[7, label]]);
  }
});

test("an uncertain album row is never clicked and opens the exact track page instead", () => {
  for (const [reason, options] of Object.entries({
    "no metadata": { songs: [] },
    "only a similar ID": { songs: [17, 77, 8] },
    "invalid or foreign metadata": { songs: ["", "https://example.com/track/7", "/track/7"] },
    "sorted rows": { sorted: true },
    "virtualised row": { edit: rows => rows.splice(1, 1) },
    "duplicate row number": { edit: rows => { rows[2].index = 2; } },
    "shifted row numbers": { edit: rows => rows.forEach(row => row.index++) },
    "no title": { edit: rows => { rows[1].title = null; } },
    "disabled play": { edit: rows => { rows[1].disabled = true; } },
    "unsignalled reorder": { edit: rows => { rows[1].title = "2. Third"; rows[1].labels = ["Play Third"]; } },
    "label of another song": { edit: rows => { rows[1].labels = ["Play Third by Artist"]; } },
    "no play label": { edit: rows => { rows[1].labels.shift(); } },
    "ambiguous play labels": { edit: rows => { rows[1].labels.push("Play Second again"); } },
  })) {
    const p = albumPage(options);
    p.select();
    p.service.now = 2499;
    p.select();
    assert.deepEqual([p.clicks, p.opened], [[], []], reason);
    p.service.now = 2500;
    p.select();
    assert.deepEqual([p.clicks, p.opened], [[], ["https://www.deezer.com/en/track/7"]], reason);
  }
});

test("a late album row is used without leaving the page, and another album is left alone", () => {
  let late;
  const p = albumPage({ edit: rows => { late = rows[1]; late.title = null; } });
  p.select();
  p.service.now = 2000;
  late.title = "2. Second";
  p.select();
  p.service.now = 9000;
  p.select();
  assert.deepEqual([p.clicks.length, p.opened], [1, []]);

  const other = albumPage();
  other.select(7, 55);
  other.service.now = 9000;
  other.select(7, 55);
  assert.deepEqual([other.clicks, other.opened], [[], []]);
});

test("a cancelled selection leaves a fresh deadline for the same album row", () => {
  const p = albumPage({ songs: [] });
  p.select();
  p.run("pause");
  p.service.now = 7000;
  p.select();
  assert.deepEqual([p.clicks, p.opened], [[], []]);
  p.service.now += 2500;
  p.select();
  assert.deepEqual(p.opened, ["https://www.deezer.com/en/track/7"]);
});
