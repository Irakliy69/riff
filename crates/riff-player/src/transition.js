// Optional ramps on the volume of the one audio element that Riff owns. The
// gain depends on media time only, so repeated updates never restart a ramp.
// The logical volume (what the user chose) is kept apart from the faded one.
function createRiffTransition() {
  const STEP = 50;       // ms between writes, only inside or just before a ramp
  const LEAD = 0.3;      // timeupdate arrives about every 250 ms
  const EARLY = 1;       // a later intro may not silence a song already heard
  const RELEASE = 0.3;   // return from a cancelled ramp without a jump
  const EPS = 0.005;     // engines may round the stored volume
  const FOREIGN = 3;     // more external writes than this during ramps win
  const EVENTS = ["timeupdate", "playing", "pause", "volumechange"];
  let s = null;

  const media = audio => audio.srcObject || audio.currentSrc || audio.src || "";
  const seconds = ms => Number.isFinite(ms) ? Math.min(12000, Math.max(0, ms)) / 1000 : 0;
  const curve = x => Math.sin(Math.PI / 2 * Math.min(1, Math.max(0, x)));
  const running = audio => !audio.paused && !audio.ended;

  // A volume that Riff did not write is the user's or the site's choice.
  function sync() {
    const now = s.audio.volume;
    if (Math.abs(now - s.written) <= EPS) return;
    s.base = s.written = now;
    if ((s.intro || s.tail) && ++s.foreign > FOREIGN) s.yielded = true;
  }

  function write(value) {
    if (value === s.written) return;
    try { s.audio.volume = value; } catch { /* Checked by reading it back. */ }
    s.written = s.audio.volume;
    if (Math.abs(s.written - value) <= EPS) return;
    s.yielded = true; // Read-only here: play on without ramps.
    s.base = s.written;
  }

  function gain() {
    const { audio, intro } = s;
    const time = audio.currentTime || 0;
    const duration = audio.duration > 0 && Number.isFinite(audio.duration) ? audio.duration : null;
    const most = duration ? duration / 4 : Infinity; // At least half stays at full volume.
    let result = 1;
    if (intro) {
      const end = Math.min(intro.end, Math.max(intro.start + RELEASE, most));
      if (time >= end) s.intro = null;
      else result = intro.from + (1 - intro.from) * curve((time - intro.start) / (end - intro.start));
    }
    s.tail = s.near = false;
    if (s.fadeOut && duration) {
      const left = duration - time;
      // A tail planned late is shortened, so it still starts at full volume.
      if (s.length === null || duration !== s.duration && left > s.length) {
        s.length = Math.max(0.05, Math.min(s.fadeOut, most, left));
        s.duration = duration;
      }
      s.tail = left <= s.length;
      s.near = left <= s.length + LEAD;
      result *= curve(left / s.length);
    }
    return result;
  }

  function tick() {
    if (!s) return;
    clearTimeout(s.timer);
    const { audio } = s;
    s.muted = audio.muted;
    if (media(audio) !== s.source) return; // Hold until the new song is adopted.
    sync();
    if (s.yielded) return;
    const level = gain();
    if (!audio.muted || level === 1) write(s.base * level);
    if (s.yielded) return;
    if (!s.fadeIn && !s.fadeOut && !s.intro) return reset();
    // timeupdate starts the timer again after a stall, unmute or resume.
    s.still = audio.currentTime === s.time ? s.still + 1 : 0;
    s.time = audio.currentTime;
    if ((s.intro || s.near) && running(audio) && !audio.muted && s.base > 0 && s.still < 10) {
      s.timer = setTimeout(tick, STEP);
    }
  }

  function event({ type }) {
    if (!s) return;
    const { audio } = s;
    if (type === "pause") {
      if (audio.paused && !audio.ended) reset();
    } else if (type === "playing" && media(audio) !== s.source) {
      reset(); // Nobody adopted this song, so it must not stay silent.
    } else if (type !== "volumechange" || audio.muted !== s.muted || Math.abs(audio.volume - s.written) > EPS) {
      tick(); // Riff's own writes must not cause further ones.
    }
  }

  function reset() {
    if (!s) return;
    clearTimeout(s.timer);
    for (const name of EVENTS) s.audio.removeEventListener(name, event);
    sync();
    write(s.base);
    s = null;
  }

  function update(audio, fadeOutMs, fadeInMs) {
    const fadeOut = seconds(fadeOutMs), fadeIn = seconds(fadeInMs);
    if (s && s.audio !== audio) reset();
    if (!audio || !s && !fadeOut && !fadeIn) return;
    if (!s) {
      s = { audio, base: audio.volume, written: audio.volume, source: null, muted: audio.muted, still: 0 };
      for (const name of EVENTS) audio.addEventListener(name, event);
    }
    sync();
    const source = media(audio), fresh = source !== s.source, time = audio.currentTime || 0;
    const heard = s.base > 0 ? Math.min(1, s.written / s.base) : 1;
    if (fresh) Object.assign(s, {
      source, fadeIn: 0, fadeOut: 0, intro: null, length: null, tail: false, foreign: 0, yielded: false,
    });
    if (s.yielded) {
      if (!fadeOut && !fadeIn) reset();
      return;
    }
    if (fadeOut !== s.fadeOut) {
      if (!fadeOut || !s.tail) s.length = null; // A tail that began keeps its shape.
      s.fadeOut = fadeOut;
    }
    if (fadeIn !== s.fadeIn) {
      s.fadeIn = fadeIn;
      s.intro = null;
      const early = time < EARLY, start = early ? 0 : time;
      if (fadeIn && (early || heard < 0.99)) {
        s.intro = { from: early ? 0 : heard, start, end: Math.max(fadeIn, start + RELEASE) };
      }
    }
    if (!fresh && !s.intro && running(audio)) {
      const level = gain();
      if (level > heard + 0.02) s.intro = { from: heard / level, start: time, end: time + RELEASE };
    }
    tick();
  }

  function volume(audio) {
    if (!s || s.audio !== audio) return audio?.volume;
    sync();
    return s.base;
  }

  function setVolume(audio, value) {
    if (!audio || !Number.isFinite(value)) return;
    value = Math.min(1, Math.max(0, value));
    if (!s || s.audio !== audio) {
      try { audio.volume = value; } catch { /* Read-only on this system. */ }
      return;
    }
    sync();
    s.base = value;
    write(s.yielded ? value : value * gain());
    tick();
  }

  return { update, volume, setVolume, reset };
}
