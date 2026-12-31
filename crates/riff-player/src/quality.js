// Read only the active element's declared media type. A response may be for
// the next track, so the downloader's last MIME type never unlocks playback.
function createQualityGuard(initial, onPause, onEnd, onStart) {
  const sources = new Map();      // capped blob identifiers, no retained media data
  const entries = new WeakMap();  // MediaSource -> { kind, ref }
  const buffers = new WeakMap();  // SourceBuffer -> { entry, kind }
  const observed = new WeakSet();
  const weak = obj => typeof WeakRef === "function" ? new WeakRef(obj) : null;
  let active, candidate;
  let done; // The element whose latest end was already handled.
  let mode = initial;
  let blocked = false;
  let rejected = "unknown";
  let noElementSince;

  function declared(type) {
    if (typeof type !== "string") return "unknown";
    const clean = type.toLowerCase().trim();
    if (!clean.startsWith("audio/")) return "unknown";
    const mime = clean.split(";",1)[0].trim();
    const codec = clean.match(/;\s*codecs\s*=\s*["']?([^;"']+)/)?.[1]?.trim();
    if (codec?.includes(",")) return "unknown";
    if (mime === "audio/flac" || mime === "audio/x-flac") return "flac";
    if (mime === "audio/mp3" || mime === "audio/mpeg") return "mp3";
    if (["audio/mp4","audio/ogg","audio/webm"].includes(mime) && codec === "flac") return "flac";
    if (/^audio\/aacp?$/.test(mime) || /^mp4a\b/.test(codec)) return "aac";
    if (mime === "audio/opus" || codec === "opus") return "opus";
    if (/^audio\/(?:wav|vorbis|alac|aiff|ogg)$/.test(mime) ||
        /^(?:vorbis|alac|ac-3|ec-3)$/.test(codec)) return "other";
    return "unknown";
  }

  function record(media) {
    if (!entries.has(media)) entries.set(media, { ref: weak(media), kind: "unknown" });
    return entries.get(media);
  }

  function sourceKind(entry) {
    const media = entry.ref?.deref();
    if (!media) return entry.kind;
    const list = media.activeSourceBuffers?.length ? media.activeSourceBuffers : media.sourceBuffers;
    // Keep only a string if the engine releases the MediaSource JS wrapper.
    entry.kind = list?.length === 1 ? buffers.get(list[0])?.kind || "unknown" : "unknown";
    return entry.kind;
  }

  function format(audio) {
    if (!audio) return "unknown";
    try {
      if (audio.srcObject) return sourceKind(record(audio.srcObject));
      const src = audio.currentSrc || audio.src || "";
      const local = sources.get(src);
      if (local) return sourceKind(local);
      for (const tag of audio.querySelectorAll?.("source") || []) {
        if (tag.src === src && src) return declared(tag.type);
      }
      // Never use a query parameter or an album title as quality evidence.
      if (src.startsWith("https://")) {
        const url = new URL(src);
        if (url.hostname.endsWith(".dzcdn.net")) {
          if (/\.flac$/i.test(url.pathname)) return "flac";
          if (/\.mp3$/i.test(url.pathname)) return "mp3";
          if (/\.aac$/i.test(url.pathname)) return "aac";
        }
      }
    } catch { /* The engine does not expose a usable format. */ }
    return "unknown";
  }

  function shouldPause(kind) {
    return kind !== "flac" && (mode === "strict" || mode === "known" && kind !== "unknown");
  }

  function block(kind, audio, pause) {
    rejected = kind;
    blocked = true;
    try { (onPause || pause)?.(); } catch { /* use the audio element below */ }
    if (audio && !audio.paused) audio.pause();
  }

  function guard(audio) {
    if (!audio || audio.paused || audio.ended || audio.readyState < 2) return;
    const kind = format(audio);
    if (!shouldPause(kind)) { blocked = false; return; }
    block(kind, audio);
  }

  // The host may refuse a song that the service starts by itself.
  function refused(audio) {
    if (!onStart?.(audio)) return false;
    if (!audio.paused) audio.pause();
    return true;
  }

  function started(audio) {
    if (refused(audio)) return;
    active = weak(audio);
    done = undefined;
    candidate = undefined;
    noElementSince = undefined;
    guard(audio);
  }

  // Only the element that really played last can end a song. A preloaded or
  // replaced one says nothing about the current track.
  function finished(audio) {
    if (audio !== active?.deref() || audio === done?.deref()) return;
    done = weak(audio);
    onEnd?.(audio);
    // The next song may have been asked to play just before this event.
    const next = candidate?.deref();
    if (next && !next.paused && !next.ended) refused(next);
  }

  function watch(audio) {
    if (observed.has(audio)) return;
    observed.add(audio);
    audio.addEventListener("playing", () => started(audio));
    // Capture runs before the site's own listener, which may replace the source.
    audio.addEventListener("ended", () => finished(audio), true);
  }

  try {
    if (typeof MediaSource === "function") {
      const add = MediaSource.prototype.addSourceBuffer;
      MediaSource.prototype.addSourceBuffer = function(type) {
        const buffer = add.call(this,type);
        const entry = record(this);
        buffers.set(buffer, { entry, kind:declared(type) });
        sourceKind(entry);
        return buffer;
      };
      if (typeof SourceBuffer === "function" && SourceBuffer.prototype.changeType) {
        const change = SourceBuffer.prototype.changeType;
        SourceBuffer.prototype.changeType = function(type) {
          const result = change.call(this,type);
          const data = buffers.get(this);
          if (data) {
            data.kind = declared(type);
            sourceKind(data.entry);
            guard(active?.deref());
          }
          return result;
        };
      }
    }

    if (typeof URL === "function" && URL.createObjectURL) {
      const create = URL.createObjectURL.bind(URL);
      URL.createObjectURL = obj => {
        const key = create(obj);
        const isMedia = typeof MediaSource === "function" && obj instanceof MediaSource;
        const kind = isMedia ? null : declared(obj?.type);
        if (isMedia || kind !== "unknown") {
          if (sources.size >= 12) {
            const current = active?.deref();
            const next = candidate?.deref();
            for (const id of sources.keys()) {
              if (id !== current?.currentSrc && id !== current?.src && id !== next?.currentSrc && id !== next?.src) {
                sources.delete(id);
                break;
              }
            }
          }
          sources.set(key,isMedia ? record(obj) : {kind});
        }
        return key;
      };
    }

    if (typeof HTMLMediaElement === "function") {
      // The web player can use a detached new Audio() rather than a DOM child.
      const prototype = HTMLMediaElement.prototype;
      const play = prototype.play;
      prototype.play = function(...args) {
        if (this.tagName === "AUDIO") {
          watch(this);
          if (this.ended) finished(this);
          candidate = weak(this);
        }
        const result = play.apply(this,args);
        if (this.tagName === "AUDIO") refused(this);
        return result;
      };
      const src = Object.getOwnPropertyDescriptor(prototype, "src");
      if (src?.configurable && src.set) {
        Object.defineProperty(prototype, "src", {...src, set(value) {
          if (this.tagName === "AUDIO") {
            watch(this);
            if (this.ended) finished(this); // Its event may never arrive now.
          }
          src.set.call(this, value);
        }});
      }
      document.addEventListener("playing", e => {
        if (e.target?.tagName === "AUDIO" && !observed.has(e.target)) started(e.target);
      },true);
      document.addEventListener("ended", e => {
        if (e.target?.tagName === "AUDIO" && !observed.has(e.target)) finished(e.target);
      },true);
    }
  } catch { /* Frozen prototypes still allow observation of DOM audio. */ }

  return {
    active() {
      const current = active?.deref();
      if (current && !current.paused && !current.ended) return current;
      const next = candidate?.deref();
      if (!next || next.ended) return current;
      // A rejected or abandoned play() must not hide the end of the last song.
      // One still waiting for data means that the next song is starting.
      if (current?.ended && (next.paused || next.error)) return current;
      return next;
    },
    set(value) {
      if (!["strict","known","observe"].includes(value) || mode === value) return;
      mode = value;
      blocked = false;
      guard(active?.deref());
    },
    inspect(audio, state, pause) {
      const kind = format(audio);
      if (!shouldPause(kind)) blocked = false;
      if (state === "playing" && !blocked && shouldPause(kind)) {
        if (audio && !audio.paused && !audio.ended) {
          noElementSince = undefined;
          active = weak(audio);
          guard(audio);
        } else {
          // Media Session can report "playing" while a detached element is
          // still buffering. Wait for playing or a bounded grace period.
          noElementSince ??= performance.now();
          if (performance.now() - noElementSince >= 3500) {
            block(kind, null, pause);
            noElementSince = undefined;
          }
        }
      } else {
        noElementSince = undefined;
        // A song that is still starting becomes active on its "playing" event.
        if (audio && !audio.paused && audio !== candidate?.deref()) active = weak(audio);
      }
      const result = { format: blocked ? rejected : kind, blocked };
      blocked = false;
      return result;
    },
  };
}
