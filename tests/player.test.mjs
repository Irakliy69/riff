import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const guard = readFileSync(new URL("../crates/riff-player/src/quality.js", import.meta.url), "utf8");
const code = readFileSync(new URL("../crates/riff-player/src/player.js", import.meta.url), "utf8")
  .replace("/* QUALITY_GUARD */", () => guard);

function page({ origin = "https://www.deezer.com", frame = false } = {}) {
  const elements = new Map();
  const audio = [];
  const nodes = [];
  const session = {
    playbackState: "none", setActionHandler() {}, setPositionState() {},
  };
  const context = {
    document: {
      querySelector: (selector) => elements.get(selector) || null,
      querySelectorAll: (selector) => selector === "audio" ? audio : [],
      getElementById: (id) => nodes.find(x => x.id === id),
      createElement: () => ({ remove() { nodes.splice(nodes.indexOf(this), 1); } }),
      head: { appendChild(x) { nodes.push(x); } },
    },
    location: { origin }, navigator: { mediaSession: session }, performance, URL: class extends URL {},
  };
  context.window = context;
  context.top = frame ? {} : context;
  runInNewContext(code, context);
  const run = context.__riff && ((cmd, save, hidden, mode = "observe") => context.__riff(cmd, save, hidden, mode));
  return { context, session, audio, nodes, elements, run };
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

test("account detects guest USER_ID, signed-in profile, and Family profile selector", () => {
  const { context, elements, run } = page();
  assert.equal(run("snapshot").signed_in, null);
  assert.equal(run("snapshot").choose_profile, false);

  context.USER = { USER_ID: 0 };
  assert.equal(run("snapshot").signed_in, false);

  context.USER = { USER_ID: 424242 };
  elements.set('[data-testid="profile-selector"],.modal-profiles,[data-testid="choose-profile"]', {});
  assert.equal(run("snapshot").signed_in, null);
  assert.equal(run("snapshot").choose_profile, true);

  elements.clear();
  assert.equal(run("snapshot").signed_in, true);
  assert.equal(run("snapshot").profile_id, 424242);
  assert.equal(run("snapshot").choose_profile, false);

  delete context.USER;
  context.dataLayer = [{ deezer_user_id: 987654 }];
  assert.equal(run("snapshot").signed_in, true);
  assert.equal(run("snapshot").profile_id, 987654);
});
