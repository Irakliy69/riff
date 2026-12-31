import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createContext, runInContext } from "node:vm";

const read = path => readFileSync(new URL("../" + path, import.meta.url), "utf8");
const player = read("crates/riff-player/src/player.js")
  .replace("/* TRANSITION */", () => read("crates/riff-player/src/transition.js"))
  .replace("/* QUALITY_SELECTOR */", () => read("crates/riff-player/src/quality-selector.js"))
  .replace("/* QUALITY_GUARD */", () => read("crates/riff-player/src/quality.js"));

const CHOOSER = '[data-testid="profile-selector"],.modal-profiles,[data-testid="choose-profile"]';
function documentFor(url) {
  const elements = new Map(), lists = new Map(), listeners = new Map(), opened = [];
  const { origin, pathname } = new URL(url);
  const session = { playbackState: "none", setActionHandler() {}, setPositionState() {} };
  const context = createContext({
    document: {
      querySelector: selector => elements.get(selector) || null,
      querySelectorAll: selector => lists.get(selector) || [],
      getElementById: () => null,
      addEventListener: (name, fn) => listeners.set(name, (listeners.get(name) || new Set()).add(fn)),
      removeEventListener: (name, fn) => listeners.get(name)?.delete(fn),
      createElement: () => ({ remove() {} }),
      head: { appendChild() {} },
    },
    location: { origin, pathname, assign: url => opened.push(url) }, navigator: { mediaSession: session }, performance,
    URL: class extends URL {},
  });
  context.window = context;
  context.top = context;
  return { url, context, elements, lists, listeners, opened, session, clicks: 0, timers: new Set() };
}

const user = id => page => { page.context.USER = { USER_ID: id }; };
// One Audio message as the native side serialises it. 2472554644 is the title
// key of "Second", the same value as in the native tests.
const PLAN = {
  quality: "service", quality_request: 0, current: 7, next: 8, album: 5, title_key: 2472554644,
  fade_ms: 0, intro_ms: 0, start_volume: 40,
};
const ALBUM = "https://www.deezer.com/en/album/5";
const MAIN = 'main,[role="main"],.page-content';

// Album 5 lists songs 17, 7 and 8. One audio element, the public track list,
// numbered rows and the Audio menu are all that the page scripts can see.
const albumPage = (account = 42) => page => {
  user(account)(page);
  const { context, lists, listeners } = page;
  class HTMLMediaElement {
    tagName = "AUDIO"; paused = true; ended = false; readyState = 4; muted = false;
    volume = 0.9; currentTime = 0; duration = 100; currentSrc = ""; plays = 0; own = new Map();
    addEventListener(name, fn) { this.own.set(name, (this.own.get(name) || new Set()).add(fn)); }
    removeEventListener(name, fn) { this.own.get(name)?.delete(fn); }
    fire(type) {
      for (const from of [listeners, this.own])
        for (const fn of [...from.get(type) || []]) fn({ type, target: this });
    }
    play() { this.plays++; this.paused = this.ended = false; return Promise.resolve(); }
    pause() { if (!this.paused) { this.paused = true; this.fire("pause"); } }
  }
  const element = new HTMLMediaElement();
  const site = page.site = {
    audio: element, song: null, next: null, clicked: [], opens: 0, picks: [], checked: "standard",
    start(id, next = null) {
      Object.assign(site, { song: id, next });
      Object.assign(element, { currentSrc: `https://cdn.dzcdn.net/media/${id}.flac`, currentTime: 0 });
      element.play();
      if (!element.paused) element.fire("playing");
    },
    finish() {
      Object.assign(element, { paused: true, ended: true, currentTime: element.duration });
      element.fire("ended");
    },
  };
  Object.assign(context, {
    HTMLMediaElement,
    dzPlayer: {
      getCurrentSong: () => site.song && { SNG_ID: site.song },
      getNextSong: () => site.next && { SNG_ID: site.next },
    },
  });
  lists.set("audio", [element]);

  const songs = [[17, "First"], [7, "Second"], [8, "Third"]];
  lists.set('meta[property="music:song"]', songs.map(([id]) => ({ content: "https://www.deezer.com/track/" + id })));
  const rows = songs.map(([id, name], i) => ({
    querySelector: s => s === '[data-testid="title"]' ? { textContent: `${i + 1}. ${name}` } : null,
    querySelectorAll: () => [{
      getAttribute: attribute => attribute === "aria-label" ? `Play ${name} by Artist` : null,
      click() { site.clicked.push(id); site.start(id, songs[i + 1]?.[0]); },
    }],
  }));
  page.elements.set(MAIN, {
    querySelector: () => null,
    querySelectorAll: s => rows.filter((_, i) => s === `[role="row"][aria-rowindex="${i + 1}"]`),
  });

  // The Audio menu is a site setting and never touches playback.
  const body = { matches: () => false, blur() {} };
  Object.assign(context.document, { body, activeElement: body });
  let open = false;
  const group = {
    getAttribute: () => null, querySelector: s => s.includes("audio_setting_title") ? {} : null,
    querySelectorAll: () => inputs,
  };
  const inputs = ["standard", "high", "flac"].map(value => {
    const label = {
      textContent: value, parentElement: group, matches: () => false, querySelector: () => null,
      hasAttribute: name => name === "data-checked" && site.checked === value,
    };
    return {
      value, closest: () => label, get checked() { return site.checked === value; },
      click() { site.picks.push(value); site.checked = value; },
    };
  });
  const menu = { checkVisibility: () => open, contains: () => false, querySelectorAll: () => [group] };
  lists.set('[data-testid="audio_settings_menu"]', [menu]);
  lists.set('button[data-testid="audio_settings_button"]', [{
    checkVisibility: () => true, contains: () => false,
    getAttribute: name => name === "aria-expanded" ? String(open) : null,
    click() { open = !open; if (open) site.opens++; },
  }]);
};

// Feed the same profile/plan combinations that the Rust browser player sends.
// This fixture exercises the real music-page script, with a deterministic clock.
function album(options = {}) {
  const page = documentFor(ALBUM);
  const timers = new Map();
  let time = 0, serial = 0;
  Object.assign(page.context,{
    Date:{now:()=>time}, performance:{now:()=>time},
    setTimeout: (fn,delay)=>{timers.set(++serial,{fn,at:time+delay});return serial;},
    clearTimeout:id=>timers.delete(id),
  });
  const advance = ms => {
    const end = time + ms;
    while(true) {
      const first = [...timers.entries()].sort(([,a],[,b])=>a.at-b.at)[0];
      if (!first || first[1].at>end) break;
      timers.delete(first[0]);
      time=first[1].at;
      first[1].fn();
    }
    time=end;
  };
  albumPage()(page);
  runInContext(player,page.context);
  const plan = {...PLAN,profile:42,...options};
  const action = (cmd,change={})=>page.context.__riff(cmd,true,true,"strict","spotify",{...plan,...change});
  const snap = change => action("snapshot",change);
  const pick = (id=7) => {
    action("configure");
    action({select:id});
    return snap();
  };
  return {...page,plan,advance,action,snap,pick};
}

test("the Audio plan used here has exactly the native fields", () => {
  const struct = read("crates/riff-protocol/src/lib.rs").match(/pub struct AudioOptions \{([^}]*)\}/)[1];
  assert.deepEqual([...struct.matchAll(/pub (\w+):/g)].map(m=>m[1]).sort(),Object.keys(PLAN).sort());
});

test("players report only the native snapshot fields",()=>{
  const p=album();
  const playback=read("crates/riff-protocol/src/lib.rs").match(/pub struct Playback \{([^}]*)\}/)[1];
  const fields=[...playback.matchAll(/pub (\w+):/g)].map(m=>m[1]);
  p.elements.set(CHOOSER,{});
  assert.equal(p.snap().choosing,true);
  for(const field of Object.keys(p.snap())) assert.ok(fields.includes(field),field);
  p.elements.delete(CHOOSER);
  for(const field of Object.keys(p.pick())) assert.ok(fields.includes(field),field);
});

test("a deferred selection uses exactly the right album row after the radio is checked",()=>{
  const p=album({quality:"flac"});
  assert.equal(p.pick().quality_status,"pending");
  assert.deepEqual(p.site.clicked,[]);
  p.advance(2000);
  assert.equal(p.pick().track_id,7);
  assert.deepEqual(p.site.picks,["flac"]);
  assert.deepEqual(p.site.clicked,[7]);
  for(let i=0;i<20;i++) p.pick();
  assert.deepEqual(p.site.clicked,[7]);
  assert.equal(p.site.opens,1);
});

test("unconfirmed or mismatched profiles never open the menu or select a track",()=>{
  for(const change of [{profile:22},{settling:true}]){
    const p=album({quality:"flac",...change});
    p.pick();p.advance(7000);
    assert.deepEqual(p.site.clicked,[]);
    assert.equal(p.site.opens,0);
  }
});

test("an album row with another title goes to the track page without a wrong click",()=>{
  const p=album({title_key:PLAN.title_key+1});
  p.pick();
  p.advance(2200);
  p.pick();
  assert.deepEqual(p.opened,[]);
  p.advance(400);p.pick();
  assert.deepEqual(p.opened,["https://www.deezer.com/en/track/7"]);
  assert.deepEqual(p.site.clicked,[]);
});

test("a repeat quality request does not interrupt a pause or repeat automatically",()=>{
  const p=album({quality:"flac",quality_request:1});
  p.pick();p.advance(1300);p.pick();p.action("pause");
  const plays=p.site.audio.plays;
  p.site.checked="standard";
  p.snap({next:9});p.advance(3500);
  assert.deepEqual(p.site.picks,["flac"]);
  p.plan.quality_request++;
  p.snap();p.advance(2200);
  assert.deepEqual(p.site.picks,["flac","flac"]);
  const changed=p.snap();
  assert.equal(changed.quality_status,"matched");
  assert.equal(changed.state,"paused");
  assert.equal(changed.format,"flac");
  assert.equal(p.site.audio.plays,plays);
});

for (const chooser of [false,true]) test("wait for a new profile before changing its preference, chooser "+chooser,()=>{
  const p=album({quality:"flac"});
  p.pick();p.advance(2000);p.pick();
  p.action("pause");
  if (chooser) p.elements.set(CHOOSER,{});
  else user(77)(p);
  p.plan.quality="high";
  p.snap();p.advance(2000);
  p.elements.delete(CHOOSER);
  user(77)(p);
  p.site.checked="standard";
  p.snap({settling:true});p.advance(2000);
  assert.deepEqual(p.site.picks,["flac"]);
  p.plan.profile=77;
  p.snap();p.advance(2000);
  assert.equal(p.snap().quality_status,"matched");
  assert.deepEqual(p.site.picks,["flac","high"]);
  assert.equal(p.site.audio.paused,true);
  assert.deepEqual(p.site.clicked,[7]);
});

test("the prepared next song passes one handoff without another click",()=>{
  const p=album();
  p.pick();
  p.site.finish();
  assert.equal(p.snap().ended,false);
  p.site.start(8);
  const next=p.snap();
  assert.deepEqual([next.track_id,next.handoff_from,next.state,next.format,next.volume],[8,7,"playing","flac",40]);
  const ack=p.snap({current:8,next:0,album:0,title_key:null,start_volume:null});
  assert.equal(ack.handoff_from,null);
  assert.equal(ack.ended,false);
  assert.deepEqual(p.site.clicked,[7]);
});

test("a prepared song that never starts or an unexpected one is an ordinary end",()=>{
  for(const other of [null,17]) {
    const p=album();p.pick();
    p.site.finish();
    if(other)p.site.start(other);
    assert.equal(p.site.audio.paused,true);
    p.advance(3000);
    p.site.start(8);
    const stalled=p.snap();
    assert.equal(stalled.handoff_from,null);
    assert.equal(stalled.ended,true);
    assert.equal(p.site.audio.paused,true);
  }
});

test("a brief chooser preserves the active fade and the original quality",()=>{
  const p=album({quality:"flac",fade_ms:2000});
  p.pick();p.advance(1900);p.pick();
  p.site.audio.currentTime=99;
  p.advance(1000);p.snap();
  const fading=p.site.audio.volume;
  assert.ok(fading>0.27&&fading<0.30);
  p.elements.set(CHOOSER,{});
  p.snap();p.advance(400);
  assert.equal(p.site.audio.volume,fading);
  p.elements.delete(CHOOSER);
  p.snap();p.advance(3000);
  assert.deepEqual([p.snap().quality_status,p.site.opens,p.site.picks],["matched",1,["flac"]]);
});
