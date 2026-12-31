// Runs in the top-level music page only. There is deliberately no native API
// exposed to scripts. The host can read one snapshot and issue fixed actions.
(() => {
  "use strict";
  if (window !== window.top || !["https://www.deezer.com", "https://deezer.com"].includes(location.origin)) return;
  if (typeof window.__riff === "function") return;
  /* QUALITY_GUARD */
  const quality = createQualityGuard("strict", () => control("pause"));
  const styles = `/* THEME_STYLES */`;
  function applyTheme(theme) {
    if (!document.documentElement || !document.head || !["covers", "graphite"].includes(theme)) return;
    if (document.documentElement.getAttribute("data-riff") !== theme) {
      document.documentElement.setAttribute("data-riff", theme);
    }
    if (!document.getElementById("riff-appearance")) {
      const style = document.createElement("style");
      style.id = "riff-appearance";
      style.textContent = styles;
      document.head.appendChild(style);
    }
  }
  document.addEventListener?.("DOMContentLoaded", () => applyTheme(/* INITIAL_THEME */), {once:true});

  const mediaSession = navigator.mediaSession;
  const actions = new Map();
  const supported = new Set(["play", "pause", "nexttrack", "previoustrack", "seekto"]);
  let clock = null;
  // The Media Session API has no getter for the site's action handlers or
  // position state. Retain the current registrations only, never a history.
  if (mediaSession) {
    try {
      const set = mediaSession.setActionHandler.bind(mediaSession);
      mediaSession.setActionHandler = (name, handler) => {
        set(name, handler);
        if (!supported.has(name)) return;
        if (typeof handler === "function") actions.set(name, handler);
        else actions.delete(name);
      };
      const position = mediaSession.setPositionState.bind(mediaSession);
      mediaSession.setPositionState = state => {
        position(state);
        clock = state?.duration > 0
          ? { duration: state.duration, current: state.position || 0,
              rate: state.playbackRate || 1, time: performance.now() }
          : null;
      };
    } catch { /* Older engines can still use the page's normal controls. */ }
  }

  const find = selector => document.querySelector(selector);
  const buttons = {
    play: '.player-controls [data-testid="PlayIcon"],[data-testid="play_button"],[data-testid="player-play"]',
    pause: '.player-controls [data-testid="PauseIcon"],[data-testid="pause_button"],[data-testid="player-pause"]',
    nexttrack: '.player-controls [data-testid="StepForwardIcon"],[data-testid="next_track_button"],[data-testid="player-next"]',
    previoustrack: '.player-controls [data-testid="StepBackwardIcon"],[data-testid="previous_track_button"],[data-testid="player-previous"]',
    favorite: '.player-bottom [data-testid="HeartIcon"],.player-bottom [data-testid="HeartFillIcon"],[data-testid="player-favorite"],.player-track [data-testid*="avorite"]',
    lyrics: '.player-bottom [data-testid="LyricsIcon"],.player-bottom [data-testid="MicrophoneIcon"],[data-testid="player-lyrics"],[data-testid="lyrics_button"]',
  };
  const button = name => {
    const bar = find('.player-controls, .player-bottom, .player-control-bar, [data-testid="player"]');
    const inside = bar?.querySelector(buttons[name]);
    if (inside) return inside.closest("button");
    // Generic play buttons also occur on album cards. Never click one of those.
    const scoped = buttons[name].split(",").filter(s => s.startsWith(".player-") || s.includes('"player-'));
    return find(scoped.join(","))?.closest("button");
  };
  const text = s => typeof s === "string" ? s.trim().slice(0, 256) : "";
  const millis = n => Number.isFinite(n) ? Math.min(86400000, Math.max(0, Math.round(n * 1000))) : 0;
  const safe = read => { try { return read(); } catch { return undefined; } };
  const numeric = x => Number.isSafeInteger(Number(x)) && Number(x)>0 ? Number(x) : null;
  const idFromLink = (element, kind) => {
    const path = element?.getAttribute("href") || "";
    return numeric(path.split("/"+kind+"/")[1]?.split(/[/?#]/)[0]);
  };
  function account() {
    // Only the numeric profile ID is relevant. Never inspect a login input,
    // credentials, the cookie jar, storage, requests or private endpoints.
    const own = find('.sidebar-user a[href*="/profile/"],[data-testid="user-menu"] a[href*="/profile/"],a[data-testid="profile-link"]');
    const layerUser = safe(() => {
      if (!Array.isArray(window.dataLayer)) return undefined;
      for (const entry of window.dataLayer) {
        if (entry && entry.deezer_user_id !== undefined) return entry.deezer_user_id;
      }
      return undefined;
    });
    const rawUser = safe(() => window.USER?.USER_ID) ?? layerUser;
    const profile_id = numeric(rawUser) || idFromLink(own, "profile");
    const mustChoose = !!find('[data-testid="profile-selector"],.modal-profiles,[data-testid="choose-profile"]');
    const authenticated = !mustChoose && (profile_id || find('[data-testid="user-menu"],[data-testid="profile-button"],.sidebar-user .avatar'));
    const guest = rawUser === 0 || rawUser === "0";
    const login = guest || find('a[href*="account.deezer.com/"][href*="/login"],a[href$="/login"],a[href*="/login?"],[data-testid="login-button"],[data-testid="signup-button"]');
    return { signed_in: authenticated ? true : login && !mustChoose ? false : null, profile_id, choose_profile: mustChoose };
  }
  function songId(track) {
    return numeric(track?.SNG_ID) || idFromLink(find('.player-track a[href*="/track/"],.player-control-bar a[href*="/track/"]'), "track");
  }

  // The host navigates to a public Deezer track page after an explicit user
  // selection. Only a matching row or an exact track page may be played.
  let selected = null;
  function selectSong(id) {
    if (!numeric(id) || selected === id || !account().signed_in) return;
    const current = safe(() => window.dzPlayer?.getCurrentSong?.());
    if (songId(current) === id && transport(player()) === "playing") { selected = id; return; }
    const path = "/track/" + id;
    const anchor = find('main a[href$="' + path + '"],.datagrid a[href$="' + path + '"]');
    const row = anchor?.closest('[role="row"],[data-testid="track-item"],.datagrid-row,li,tr');
    const exact = location.pathname?.replace(/\/$/,"").endsWith(path);
    const scope = row || (exact && find('main,[role="main"],.page-content'));
    if (!scope) return;
    const node = scope.querySelector('button[data-testid="play_button"],button[data-testid="play-button"],button[aria-label="Play"],button[aria-label="Слушать"],button[aria-label="Воспроизвести"],button [data-testid="PlayIcon"]');
    const target = node?.closest("button");
    if (!target || target.disabled || target.getAttribute("aria-disabled") === "true") return;
    selected = id;
    target.click();
  }

  function player() {
    // Prefer Deezer's player over any muted video embedded elsewhere on the page.
    const active = quality.active();
    if (active && !active.paused && !active.ended) return active;
    const all = document.querySelectorAll("audio");
    for (const audio of all) if (!audio.paused && !audio.ended) return audio;
    if (active && !active.ended) return active;
    for (const audio of all) if (audio.readyState > 0 && !audio.ended && (audio.currentSrc || all.length === 1)) return audio;
    return null;
  }

  function transport(audio) {
    if (audio && !audio.paused && !audio.ended) return "playing";
    const playing = safe(() => window.dzPlayer?.isPlaying?.());
    if (playing === true || mediaSession?.playbackState === "playing" || button("pause")) return "playing";
    if (playing === false || mediaSession?.playbackState === "paused" ||
        (audio?.paused && !audio.ended && audio.readyState >= 2)) return "paused";
    return "unknown";
  }

  function snapshot() {
    const audio = player();
    const meta = mediaSession?.metadata;
    const dz = window.dzPlayer;
    const track = safe(() => dz?.getCurrentSong?.());
    const state = transport(audio);
    const art = meta?.artwork;
    const picture = art && (art.find(item => /^(384|400|500|512)x/.test(item.sizes))
        || art.find(item => /^(250|256|300)x/.test(item.sizes)) || art[0]);
    const src = picture?.src || find(".player-track img, .player-bottom img")?.src;
    const favorite = button("favorite")?.getAttribute("aria-pressed");
    const elapsed = clock && state === "playing" ? (performance.now() - clock.time) * clock.rate / 1000 : 0;
    const position = audio?.currentTime ?? safe(() => dz?.getPosition?.()) ?? ((clock?.current || 0) + elapsed);
    const duration = millis([audio?.duration,clock?.duration,Number(track?.DURATION)].find(n => Number.isFinite(n) && n > 0));
    const volume = audio?.volume ?? safe(() => dz?.getVolume?.());
    const report = quality.inspect(audio, state, () => control("pause"));
    return {
      ...account(),
      track_id: songId(track),
      ended: !!audio?.ended,
      state: report.blocked && audio?.paused ? "paused" : state,
      ...report,
      title: text(meta?.title) || text(track?.SNG_TITLE) || text(find('.player-track a[href*="/track/"],.player-bottom .track-link')?.textContent),
      artist: text(meta?.artist) || text(track?.ART_NAME) || text(find('.player-track a[href*="/artist/"],.player-bottom a[href*="/artist/"]')?.textContent),
      album: text(meta?.album) || text(track?.ALB_TITLE),
      cover: typeof src === "string" && src.length <= 512 ? src : null,
      favorite: favorite === "true" || favorite === "false" ? favorite === "true" : null,
      position: millis(Number(position)), duration,
      volume: Number.isFinite(volume) && volume >= 0 && volume <= 1 ? Math.round(volume * 100) : null,
      seekable: !!(duration && (actions.has("seekto") || audio?.seekable?.length)),
    };
  }

  function control(cmd) {
    const audio = player();
    if (typeof cmd === "object" && cmd) {
      if (Number.isSafeInteger(cmd.select)) {
        selectSong(cmd.select);
      } else if (Number.isFinite(cmd.seek)) {
        const second = Math.max(0, cmd.seek / 1000);
        if (actions.has("seekto")) actions.get("seekto")({ action: "seekto", seekTime: second, fastSeek: false });
        else if (audio?.seekable?.length) {
          const end = Number.isFinite(audio.duration) ? audio.duration : audio.seekable.end(audio.seekable.length-1);
          if (Number.isFinite(end)) audio.currentTime = Math.min(second, end);
        }
      } else if (audio && Number.isFinite(cmd.volume)) {
        audio.volume = Math.max(0, Math.min(cmd.volume / 100, 1));
      }
      return;
    }
    const state = transport(audio);
    let name = cmd === "toggle" ? (state === "playing" ? "pause" : "play") : cmd;
    if (name === "play" && state === "playing" || name === "pause" && state === "paused") return;
    if (name === "next") name = "nexttrack";
    if (name === "previous") name = "previoustrack";
    if (actions.has(name)) {
      const result = actions.get(name)({ action: name });
      result?.catch?.(() => {});
    } else if (buttons[name]) {
      const target = button(name);
      if (target) {
        if (!target.disabled && target.getAttribute("aria-disabled") !== "true") target.click();
      } else if (audio && name === "pause") audio.pause();
      else if (audio && name === "play") audio.play().catch(() => {});
    }
  }

  function economy(enabled, hidden) {
    const id = "riff-save-resources";
    const existing = document.getElementById(id);
    if (!enabled) { existing?.remove(); return; }
    if (!document.head) return;
    const style = existing || document.createElement("style");
    const css = "*{backdrop-filter:none!important;-webkit-backdrop-filter:none!important;scroll-behavior:auto!important}" +
      (hidden ? "*,*::before,*::after{animation-play-state:paused!important;transition:none!important}" : "");
    if (style.textContent !== css) style.textContent = css;
    if (!existing) { style.id = id; document.head.appendChild(style); }
  }

  Object.defineProperty(window, "__riff", {
    configurable: false, enumerable: false, writable: false,
    value: (cmd, save, hidden, policy, theme) => {
      if (cmd === "disconnect") {
        quality.set("observe");
        economy(false,false);
        document.getElementById("riff-appearance")?.remove();
        document.documentElement?.removeAttribute("data-riff");
        return null;
      }
      quality.set(policy);
      if (cmd === "snapshot" || cmd === "configure") {
        applyTheme(theme);
        economy(save, hidden);
        return cmd === "snapshot" ? snapshot() : null;
      }
      control(cmd);
      return null;
    }
  });
})();
