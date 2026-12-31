import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const code = readFileSync(new URL("../crates/riff-player/src/transition.js", import.meta.url), "utf8");
const near = (actual, expected, message, within = 0.03) =>
  assert.ok(Math.abs(actual - expected) <= within, `${message ?? "value"}: ${actual} is not near ${expected}`);
const sine = x => Math.sin(Math.PI / 2 * x);

// One virtual clock drives timers, media time and 4 Hz timeupdate events.
// Events are queued like in a browser and delivered in the next step.
function world({ throttle = 0 } = {}) {
  let now = 0, serial = 0, fired = 0;
  const timers = new Map(), elements = [], queue = [];
  class Audio {
    listeners = new Map(); writes = []; seeks = 0; mutes = 0;
    stalled = false; readOnly = false;
    #volume = 1; #time = 0; #muted = false;
    constructor(src, duration, volume = 1) { this.#volume = volume; this.load(src, duration); elements.push(this); }
    load(src, duration) {
      Object.assign(this, { currentSrc: src, duration, ended: false, paused: true });
      this.#time = 0;
    }
    get volume() { return this.#volume; }
    set volume(value) {
      assert.ok(value >= 0 && value <= 1, "a real element would throw");
      if (this.readOnly === "throws") throw new Error("read-only");
      if (this.readOnly) return;
      this.writes.push(value);
      if (value !== this.#volume) { this.#volume = value; this.emit("volumechange"); }
    }
    get muted() { return this.#muted; }
    set muted(value) { this.mutes++; this.#muted = value; this.emit("volumechange"); }
    get currentTime() { return this.#time; }
    set currentTime(value) { this.seeks++; this.#time = value; }
    addEventListener(name, listener) {
      if (!this.listeners.has(name)) this.listeners.set(name, new Set());
      this.listeners.get(name).add(listener);
    }
    removeEventListener(name, listener) { this.listeners.get(name)?.delete(listener); }
    get attached() { return [...this.listeners.values()].reduce((sum, set) => sum + set.size, 0); }
    emit(type) { queue.push([this, type]); }
    play() { this.paused = false; this.ended = false; this.emit("playing"); }
    pause() { this.paused = true; this.emit("pause"); }
    at(time) { this.#time = time; return this; }
    step(ms) {
      if (this.paused || this.stalled) return;
      this.#time += ms / 1000;
      if (this.#time >= this.duration - 1e-6) {
        this.#time = this.duration;
        this.ended = this.paused = true; // The standard order at a natural end.
        for (const type of ["timeupdate", "pause", "ended"]) this.emit(type);
      } else if (now % 250 === 0) this.emit("timeupdate");
    }
  }
  const context = {
    setTimeout(run, ms) {
      timers.set(++serial, { run, at: now + Math.max(ms, throttle) });
      return serial;
    },
    clearTimeout(id) { timers.delete(id); },
  };
  runInNewContext(code, context);
  function flush() {
    for (let left = 1000; queue.length; left--) {
      assert.ok(left, "endless events");
      const [audio, type] = queue.shift();
      for (const listener of [...audio.listeners.get(type) ?? []]) listener({ type, target: audio });
    }
  }
  function run(ms, each) {
    flush();
    for (let i = 0; i < ms; i += 10) {
      now += 10;
      for (const audio of elements) audio.step(10);
      flush();
      for (const [id, timer] of [...timers]) if (timer.at <= now) { timers.delete(id); fired++; timer.run(); }
      flush();
      each?.();
    }
  }
  return { context, Audio, run, flush, timers, fade: context.createRiffTransition(), fired: () => fired };
}

function playing(options, duration = 100, volume = 0.8) {
  const w = world(options);
  const audio = new w.Audio("one", duration, volume);
  audio.play();
  w.flush();
  return { ...w, audio };
}

test("only one function is defined and zero-gap playback is untouched", () => {
  const { context, fade, audio, run, timers } = playing({}, 10);
  assert.deepEqual(Object.keys(context).sort(), ["clearTimeout", "createRiffTransition", "setTimeout"]);
  assert.deepEqual(Object.keys(fade).sort(), ["reset", "setVolume", "update", "volume"]);
  run(11_000, () => fade.update(audio, 0, 0));
  fade.update(null, 5000, 5000);
  fade.update(audio, NaN, undefined);
  fade.reset();
  assert.deepEqual(audio.writes, []);
  assert.equal(audio.attached, 0);
  assert.equal(timers.size, 0);
});

test("both ramps are smooth, bounded and idle in between", () => {
  const { fade, audio, run, timers, fired } = playing();
  fade.update(audio, 4000, 4000);
  assert.equal(audio.volume, 0, "silent at once");
  let last = 0;
  run(4100, () => {
    assert.ok(audio.volume >= last && audio.volume - last < 0.04);
    last = audio.volume;
    near(audio.volume, 0.8 * sine(Math.min(1, audio.currentTime / 4)));
    assert.equal(fade.volume(audio), 0.8);
  });
  assert.equal(audio.volume, 0.8);
  assert.equal(timers.size, 0);
  const writes = audio.writes.length, count = fired();
  run(91_000, () => fade.update(audio, 4000, 4000));
  assert.equal(audio.writes.length, writes, "no work in the sustained part");
  assert.equal(fired(), count);
  run(4900, () => {
    const step = last - audio.volume;
    assert.ok(step >= 0 && step < 0.04);
    last = audio.volume;
    if (!audio.ended) near(audio.volume, 0.8 * sine(Math.min(1, (100 - audio.currentTime) / 4)));
  });
  assert.equal(audio.ended, true);
  assert.equal(audio.volume, 0);
  assert.equal(fade.volume(audio), 0.8);
  assert.equal(timers.size, 0);
  assert.ok(audio.writes.length < 250);
  assert.equal(audio.seeks + audio.mutes, 0);
  fade.reset();
  assert.equal(audio.volume, 0.8);
  assert.equal(audio.attached, 0);
});

test("a handoff in the same element keeps the logical volume", () => {
  const { fade, audio, run, flush } = playing({}, 40);
  fade.update(audio, 5000, 0);
  run(41_000);
  assert.equal(audio.volume, 0);
  audio.load("two", 60);
  audio.play();
  fade.update(audio, 0, 3000); // From the caller's own, earlier "playing" listener.
  flush();
  run(1500);
  near(audio.volume, 0.8 * sine(0.5));
  assert.equal(fade.volume(audio), 0.8);
  run(2000);
  assert.equal(audio.volume, 0.8);
  // Without an intro the next song starts at full volume at once.
  fade.update(audio, 5000, 3000);
  run(60_000);
  assert.equal(audio.volume, 0);
  audio.load("three", 60);
  audio.play();
  fade.update(audio, 0, 0);
  assert.equal(audio.volume, 0.8);
  assert.equal(audio.attached, 0);
});

test("a song nobody adopted never stays silent", () => {
  const { fade, audio, run } = playing({}, 40);
  fade.update(audio, 5000, 0);
  run(41_000);
  audio.load("someone else's", 60);
  audio.play();
  run(10);
  assert.equal(audio.volume, 0.8);
  assert.equal(audio.attached, 0);
});

test("a new element replaces and restores the old one", () => {
  const { Audio, fade, audio, run } = playing({}, 40);
  fade.update(audio, 5000, 0);
  run(38_000);
  assert.ok(audio.volume < 0.6);
  const next = new Audio("two", 60, 0.8);
  fade.update(next, 0, 2000);
  assert.equal(audio.volume, 0.8);
  assert.equal(audio.attached, 0);
  assert.equal(next.volume, 0, "silent before its first sound");
  next.play();
  run(2100);
  assert.equal(next.volume, 0.8);
});

test("late or repeated plans do not jump or restart", () => {
  const { fade, audio, run } = playing();
  audio.at(3);
  fade.update(audio, 0, 5000);
  run(500);
  assert.deepEqual(audio.writes, [], "a song already heard is not silenced");
  audio.at(98);
  fade.update(audio, 8000, 5000);
  near(audio.volume, 0.8, "the shortened tail starts at full volume", 0.001);
  run(1000);
  near(audio.volume, 0.8 * sine(0.5));
  fade.update(audio, 12000, 5000);
  near(audio.volume, 0.8 * sine(0.5), "a changed plan keeps the running tail");
});

test("a short intro does not run twice", () => {
  const { fade, audio, run } = playing();
  fade.update(audio, 0, 400);
  run(500);
  assert.equal(audio.volume, 0.8);
  fade.update(audio, 0, 400);
  assert.equal(audio.volume, 0.8);
});

test("a cancelled ramp returns quickly without a jump", () => {
  for (const cancelled of ["in", "out"]) {
    const { fade, audio, run, timers } = playing();
    if (cancelled === "out") audio.at(94);
    fade.update(audio, cancelled === "out" ? 5000 : 0, cancelled === "in" ? 8000 : 0);
    run(cancelled === "in" ? 1500 : 5000);
    const before = audio.volume;
    assert.ok(before < 0.3);
    fade.update(audio, 0, 0);
    near(audio.volume, before);
    run(400);
    assert.equal(audio.volume, 0.8);
    assert.equal(audio.attached + timers.size, 0);
  }
});

test("short, unknown and growing durations are safe", () => {
  const { fade, audio, run } = playing({}, 8);
  let full = 0;
  fade.update(audio, 12000, 12000);
  run(8000, () => { if (audio.volume === 0.8) full += 10; });
  assert.ok(full >= 3900, `sustained for ${full} ms`);

  const live = playing({}, Infinity);
  live.fade.update(live.audio, 5000, 2000);
  live.run(60_000);
  assert.equal(live.audio.volume, 0.8);
  live.audio.duration = 70;
  live.run(5500);
  near(live.audio.volume, 0.8 * sine(0.9));
  live.audio.duration = 90;
  live.run(1000);
  near(live.audio.volume, 0.8, "the tail moved to the later end");
});

test("Riff volume commands apply to the logical volume during a ramp", () => {
  const { fade, audio, run } = playing();
  fade.update(audio, 0, 4000);
  run(2000);
  fade.setVolume(audio, 0.4);
  assert.equal(fade.volume(audio), 0.4);
  near(audio.volume, 0.4 * sine(0.5));
  run(2100);
  assert.equal(audio.volume, 0.4);
  fade.setVolume(audio, 7);
  assert.equal(audio.volume, 1);
  fade.setVolume(audio, NaN);
  assert.equal(audio.volume, 1);
  fade.reset();
  fade.setVolume(audio, 0.3);
  assert.equal(audio.volume, 0.3);
  assert.equal(fade.volume(audio), 0.3);
  assert.equal(fade.volume(null), undefined);
});

test("an external volume change becomes the logical volume", () => {
  const { fade, audio, run } = playing();
  fade.update(audio, 0, 4000);
  run(2000);
  audio.volume = 0.5;
  assert.equal(fade.volume(audio), 0.5);
  run(100);
  near(audio.volume, 0.5 * sine(0.525));
  audio.volume = 0.2;
  fade.reset(); // Before the event was delivered.
  assert.equal(audio.volume, 0.2);
});

test("a site that keeps writing its volume wins without a fight", () => {
  const { fade, audio, run } = playing();
  audio.addEventListener("volumechange", () => { if (audio.volume !== 0.6) audio.volume = 0.6; });
  fade.update(audio, 0, 8000);
  run(3000, () => fade.update(audio, 0, 8000));
  assert.equal(audio.volume, 0.6);
  assert.equal(fade.volume(audio), 0.6);
  assert.ok(audio.writes.length < 20);
  fade.update(audio, 0, 0);
  assert.equal(audio.volume, 0.6);
  assert.equal(audio.attached, 1, "only the site's own listener is left");
});

test("muted and zero volumes need no timers and stay as they are", () => {
  const { fade, audio, run, timers } = playing();
  fade.update(audio, 0, 4000);
  run(1000);
  audio.muted = true;
  run(50);
  const writes = audio.writes.length;
  run(1000);
  assert.equal(audio.writes.length, writes);
  assert.equal(timers.size, 0);
  audio.muted = false;
  run(10);
  near(audio.volume, 0.8 * sine(0.515));
  assert.equal(audio.mutes, 2);
  fade.setVolume(audio, 0);
  run(500);
  assert.equal(audio.volume, 0);
  assert.equal(timers.size, 0);
  fade.reset();
  assert.equal(audio.volume, 0);

  const silent = playing({}, 100, 0);
  silent.fade.update(silent.audio, 4000, 4000);
  silent.run(5000);
  silent.fade.reset();
  assert.deepEqual(silent.audio.writes, []);
});

test("a pause restores the volume and a later resume does not dip", () => {
  const { fade, audio, run, timers } = playing();
  fade.update(audio, 0, 6000);
  run(2000);
  audio.pause();
  run(10);
  assert.equal(audio.volume, 0.8);
  assert.equal(audio.attached + timers.size, 0);
  const writes = audio.writes.length;
  audio.play();
  fade.update(audio, 0, 6000);
  run(1000);
  assert.equal(audio.writes.length, writes);
  fade.reset();
  fade.reset();
  assert.equal(audio.volume, 0.8);
});

test("a stall stops the timer and media time resumes the ramp", () => {
  const { fade, audio, run, timers, fired } = playing();
  fade.update(audio, 0, 4000);
  run(1000);
  audio.stalled = true;
  run(1000);
  assert.equal(timers.size, 0);
  const count = fired();
  run(60_000);
  assert.equal(fired(), count);
  audio.stalled = false;
  run(1000);
  near(audio.volume, 0.8 * sine(0.5));
});

test("timeupdate alone is enough when timers are throttled", () => {
  const { fade, audio, run } = playing({ throttle: 60_000 });
  fade.update(audio, 0, 4000);
  run(4300, () => near(audio.volume, 0.8 * sine(Math.min(1, audio.currentTime / 4)), "gain", 0.09));
  assert.equal(audio.volume, 0.8);
});

test("a read-only volume leaves playback alone", () => {
  for (const readOnly of [true, "throws"]) {
    const { fade, audio, run, timers } = playing({}, 20, 1);
    audio.readOnly = readOnly;
    fade.update(audio, 4000, 4000);
    run(19_000, () => fade.update(audio, 4000, 4000));
    fade.setVolume(audio, 0.5);
    assert.equal(fade.volume(audio), 1);
    assert.equal(audio.paused, false);
    assert.equal(timers.size, 0);
    fade.reset();
    fade.setVolume(audio, 0.5);
    assert.equal(audio.volume, 1);
    assert.equal(audio.attached, 0);
  }
});
