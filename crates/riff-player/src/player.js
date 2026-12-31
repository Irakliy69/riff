// Runs in the top-level music page only. There is deliberately no native API
// exposed to scripts. The host can read one snapshot and issue fixed actions.
(() => {
  "use strict";
  if (window !== window.top || !["https://www.deezer.com", "https://deezer.com"].includes(location.origin)) return;
  if (typeof window.__riff === "function") return;
  /* QUALITY_GUARD */
  /* QUALITY_SELECTOR */
  /* TRANSITION */
  const transition = createRiffTransition();
  const selector = createRiffQualitySelector();
  let preferred = "service";
  const quality = createQualityGuard("strict", () => control("pause"), songEnded, holding);
  const styles = "/* THEME_STYLES */";
  let currentTheme = "/* INITIAL_THEME */";
  function applyTheme(theme) {
    if (!["covers", "graphite", "spotify"].includes(theme)) return;
    currentTheme = theme;
    if (!document.documentElement || !document.head) return;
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
  document.addEventListener?.("DOMContentLoaded", () => applyTheme(currentTheme), {once:true});

  const mediaSession = navigator.mediaSession;
  const actions = new Map();
  const supported = new Set(["play", "pause", "nexttrack", "previoustrack", "seekto"]);
  const STARTS = new Set(["play", "nexttrack", "previoustrack"]);
  let clock = null;
  // The Media Session API has no getter for the site's action handlers or
  // position state. Retain the current registrations only, never a history.
  if (mediaSession) {
    try {
      const set = mediaSession.setActionHandler.bind(mediaSession);
      mediaSession.setActionHandler = (name, handler) => {
        // A media key is the user's choice, unlike a song that starts by itself.
        const starts = typeof handler === "function" && STARTS.has(name);
        set(name, starts ? details => { userControl(); return handler(details); } : handler);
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
    play: '.player-controls [data-testid="PlayIcon"],[data-testid="play_button"],[data-testid="play_button_play"],[data-testid="player-play"]',
    pause: '.player-controls [data-testid="PauseIcon"],[data-testid="pause_button"],[data-testid="play_button_pause"],[data-testid="player-pause"]',
    nexttrack: '.player-controls [data-testid="StepForwardIcon"],[data-testid="next_track_button"],[data-testid="player-next"]',
    previoustrack: '.player-controls [data-testid="StepBackwardIcon"],[data-testid="previous_track_button"],[data-testid="player-previous"]',
    favorite: '.player-bottom [data-testid="HeartIcon"],.player-bottom [data-testid="HeartFillIcon"],[data-testid="player-favorite"],.player-track [data-testid*="avorite"],[data-testid="add_to_favorite_button_off"],[data-testid="add_to_favorite_button_on"]',
    lyrics: '.player-bottom [data-testid="LyricsIcon"],.player-bottom [data-testid="MicrophoneIcon"],[data-testid="player-lyrics"],[data-testid="lyrics_button"]',
  };
  const button = name => {
    const bar = find('[data-testid="miniplayer_container"]') ||
      find('.player-controls, .player-bottom, .player-control-bar, [data-testid="player"]');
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
  const visible = node => !!node && !node.hidden && (node.checkVisibility
    ? node.checkVisibility({checkVisibilityCSS:true, checkOpacity:true})
    : !node.getClientRects || node.getClientRects().length > 0 && getComputedStyle(node).visibility !== "hidden");
  const idFromLink = (element, kind) => {
    const path = element?.getAttribute("href") || "";
    return numeric(path.split("/"+kind+"/")[1]?.split(/[/?#]/)[0]);
  };
  // Current Deezer pages may omit USER. Inspect only the public numeric
  // profile marker, newest first. A guest marker supersedes any older ID.
  let markerIndex = null;
  function profileMarker() {
    const previous = markerIndex;
    markerIndex = null;
    const layer = window.dataLayer;
    if (!Array.isArray(layer)) return;
    const end = layer.length;
    for (let i = end - 1; i >= Math.max(0, end - 128); --i) {
      const id = layer[i]?.deezer_user_id;
      if (id !== undefined) {
        markerIndex = { layer, end, i };
        return id;
      }
    }
    // On a long session the marker can scroll out of the scan window.
    // Re-check its public value only when we've seen all intervening
    // events. Never assume a profile survives a reset or a missed batch.
    if (previous?.layer === layer && end >= previous.end && end - previous.end <= 128) {
      const id = layer[previous.i]?.deezer_user_id;
      if (id !== undefined) markerIndex = { layer, end, i:previous.i };
      return id;
    }
  }
  const profileNumber = value => typeof value === "number" ||
    typeof value === "string" && /^[0-9]{1,16}$/.test(value) ? numeric(value) : null;
  let family = null;
  function account() {
    // Only the numeric profile ID is relevant. Never inspect a login input,
    // credentials, the cookie jar, storage, requests or private endpoints.
    // A Family account has no final ID until one of its profiles is chosen.
    const chooser = find('[data-testid="profile-selector"],.modal-profiles,[data-testid="choose-profile"]');
    if (visible(chooser)) {
      markerIndex = null;
      family = null;
      return { signed_in: null, profile_id: null, choosing:true };
    }
    const login = find('a[href*="account.deezer.com/"][href*="/login"],[data-testid="login-button"]');
    if (visible(login) || visible(find('a[href$="/login"],a[href$="/login/"],a[href*="/login?"],[data-testid="signup-button"]'))) {
      markerIndex = null;
      family = null;
      return { signed_in:false, profile_id:null };
    }
    const user = safe(() => window.USER?.USER_ID);
    const own = find('.sidebar-user a[href*="/profile/"],[data-testid="user-menu"] a[href*="/profile/"],a[data-testid="profile-link"]');
    const linked = idFromLink(own,"profile");
    const marker = user ?? safe(profileMarker);
    const initial = profileNumber(marker);
    // A visible personal link may update before a guest marker on a SPA
    // navigation. A generic avatar or someone else's profile never suffices.
    const visitor = marker !== undefined && !initial && !(user == null && linked && visible(own));
    // The initial USER object can outlive a Family switch within the same page.
    // A closed menu can keep its profile link in the DOM. Keep a previously
    // confirmed Family choice when the menu disappears entirely, too.
    if (visitor || family?.initial !== initial) family = null;
    if (linked && !visitor && (visible(own) || linked !== initial && initial)) {
      family = { initial, id:linked };
    }
    const profile_id = visitor ? null : family?.id || initial;
    if (profile_id) return { signed_in: true, profile_id };
    const menu = find('[data-testid="user-menu"],[data-testid="profile-button"],.sidebar-user .avatar');
    if (visitor && (marker === 0 || marker === "0") && document.readyState === "complete" && !visible(menu)) {
      return { signed_in:false, profile_id:null };
    }
    return { signed_in: !visitor && visible(menu) ? true : null, profile_id };
  }
  function songId(track) {
    return numeric(track?.SNG_ID) ||
      idFromLink(find('.player-track a[href*="/track/"],.player-control-bar a[href*="/track/"]'), "track") ||
      idFromLink(find('[data-testid="miniplayer_container"] [data-testid="item_title"] a[href*="/track/"],[data-testid="miniplayer_container"] a[data-testid="item_title"][href*="/track/"]'), "track");
  }

  // The host navigates to a public Deezer track page after an explicit user
  // selection. Only a matching row or an exact track page may be played.
  let selected = null;
  let owner = null;      // Where the selected song was last seen playing.
  let missedEnd = false; // It ended and no snapshot has reported that yet.
  let reported = 0;      // The latest end: 0 not reported, 1 reported, 2 playback went on.
  let holdUntil = 0;     // Deezer may not continue by itself before this time.
  const HOLD = 30000;    // Covers a slow snapshot and opening the next track.
  const media = audio => audio?.srcObject || audio?.currentSrc || audio?.src || "";
  const owns = audio => !!audio && owner?.audio === audio && owner.media === media(audio);
  const currentId = () => songId(safe(() => window.dzPlayer?.getCurrentSong?.()));
  // Only release Deezer's own continuation for the exact pair the host
  // supplied. No second decoder or access to media bytes is involved.
  let plan = {};
  let boundary = null;
  let handoff = null;
  let skipIntro = null;
  let tryingAlbum = null;
  let unsettledSince = null;
  let touched = -Infinity;
  function userControl() {
    touched = performance.now();
    tryingAlbum = null;
    boundary = null;
    holdUntil = 0;
  }
  function configureAudio(options) {
    const current = numeric(options?.current), next = numeric(options?.next);
    const ms = x => Number.isSafeInteger(x) && x >= 0 && x <= 6000 ? x : 0;
    const start = options?.start_volume;
    if (plan.current !== current || plan.album !== numeric(options?.album)) tryingAlbum = null;
    plan = {
      current, next: next !== current ? next : null,
      album: numeric(options?.album),
      titleKey: options?.title_key,
      intro: ms(options?.intro_ms), fade: ms(options?.fade_ms),
      volume: Number.isInteger(start) && start >= 0 && start <= 100 ? start / 100 : null,
    };
    if (boundary && (boundary.from !== current || boundary.to !== plan.next)) boundary = null;
    if (handoff && current === handoff.from && plan.next !== handoff.to &&
        selected === handoff.to && currentId() === selected) {
      // The queue was edited after the browser switched but before the host
      // acknowledged the switch. Give the host the original end exactly once.
      const active = player();
      if (active && !active.paused && !active.ended) {
        control("pause");
        missedEnd = true;
        holdUntil = performance.now() + HOLD;
        release();
      }
    }
    if (handoff && (current !== handoff.from || plan.next !== handoff.to)) handoff = null;
    if (!current) transition.reset();
  }
  function queuedBySite() {
    const dz = window.dzPlayer;
    const next = safe(() => dz?.getNextSong?.());
    if (next != null) return numeric(next.SNG_ID ?? next);
    if (safe(() => dz?.isShuffle?.())) return null;
    const index = safe(() => dz?.getTrackListIndex?.());
    return Number.isSafeInteger(index) && index >= 0 ?
      numeric(safe(() => dz.getTrackList()[index + 1]?.SNG_ID)) : null;
  }
  function ramps(audio) {
    if (!audio || !selected || !plan.current) return;
    if (selected === plan.current) transition.update(audio, plan.next ? plan.fade : 0, skipIntro === selected ? 0 : plan.intro);
    else if (selected === handoff?.to) transition.update(audio, 0, skipIntro === selected ? 0 : handoff.fade);
  }
  function acceptNext(audio, id) {
    if (!boundary || id !== boundary.to || performance.now() > boundary.until || !audio || audio.ended) return false;
    const active = account();
    if (active.signed_in !== true || active.profile_id !== plan.profile) return false;
    handoff = boundary;
    boundary = null;
    selected = id;
    skipIntro = null;
    owner = null;
    holdUntil = reported = 0;
    missedEnd = false;
    if (Number.isFinite(handoff.volume)) transition.setVolume(audio, handoff.volume);
    ramps(audio);
    return true;
  }
  function holding(audio) {
    if (audio) {
      if (boundary) {
        const id = currentId();
        if (acceptNext(audio,id)) return false;
        // A service may issue play() before publishing the new track ID.
        // Remember only the held start of an already predicted pair.
        if (boundary.prepared && (!id || id === boundary.from) && !audio.ended &&
            performance.now() <= boundary.until) {
          boundary.held = {audio, source:media(audio)};
        }
      }
      if (selected && selected === plan.current && !owner && currentId() === selected) {
        if (plan.volume !== null) transition.setVolume(audio,plan.volume);
        ramps(audio);
      }
    }
    return performance.now() < holdUntil;
  }
  function release() {
    tryingAlbum = null;
    selected = owner = handoff = skipIntro = null;
    transition.reset();
  }
  function songEnded(audio) {
    // Deezer may start a song of its own before the host looks again, so keep
    // the end of a song Riff asked for and hold that start. The end of any
    // other song does neither. The same song may then be asked again.
    if (owns(audio)) {
      missedEnd = true;
      holdUntil = performance.now() + HOLD;
      if (plan.next && plan.current === selected) {
        const prepared = owner.prepared || queuedBySite() === plan.next;
        boundary = {from:selected, to:plan.next, fade:plan.fade, volume:transition.volume(audio),
          until:performance.now() + 1800, prepared};
      }
    }
    reported = 0;
    release();
  }
  for (const name of ["pointerdown", "keydown"])
    document.addEventListener?.(name, event => { if (event.isTrusted) userControl(); }, true);

  // Album rows have no track links in the current UI. Match the requested
  // id to the public track list in the document head, then require exactly
  // that numbered, unsorted row. Never start the album's first song by guess.
  function albumButton(id, main, titleKey) {
    const songs = Array.from(document.querySelectorAll('meta[property="music:song"]'));
    const at = songs.findIndex(node => {
      const item = safe(() => new URL(node.content));
      return item?.origin === location.origin && item.pathname.replace(/\/$/,"").endsWith("/track/"+id);
    });
    if (at < 0 || !main || main.querySelector('[aria-sort="descending"],[aria-sort="ascending"]')) return null;
    const rows = main.querySelectorAll('[role="row"][aria-rowindex="'+(at + 1)+'"]');
    if (rows.length !== 1) return null;
    const row = rows[0];
    const title = text(row.querySelector('[data-testid="title"]')?.textContent);
    const number = title.match(/^(\d+)\.\s/);
    if (!title || number && Number(number[1]) !== at + 1) return null;
    const name = title.replace(/^\d+\.\s+/, "").trim();
    if (!name) return null;
    if (Number.isInteger(titleKey)) {
      // The service may keep aria-rowindex while reordering the row contents.
      let key = 0;
      for (let i = 0; i < name.length; ++i) key = (Math.imul(key, 31) + name.charCodeAt(i)) >>> 0;
      if (key !== titleKey) return null;
    }
    const needle = name.toLowerCase();
    const controls = Array.from(row.querySelectorAll("button[aria-label]")).filter(button => {
      const label = text(button.getAttribute("aria-label")).toLowerCase();
      return label.includes(needle) && (/^(?:play|listen|слушать|воспроизвести|écouter|lire|reproducir|reproduzir|riproduci|ascolta|ouvir|tocar|abspielen|spiele)\s/.test(label)
        || /\sabspielen$/.test(label));
    });
    return controls.length === 1 && !controls[0].disabled && controls[0].getAttribute("aria-disabled") !== "true" ?
      controls[0] : null;
  }

  const songRows = '[role="row"],[data-testid="track-item"],.datagrid-row,li,tr';
  const playButtons = 'button[data-testid="track_mix-play-button"],button[data-testid="play_button"],button[data-testid="play-button"],button[aria-label="Play"],button[aria-label="Слушать"],button[aria-label="Воспроизвести"],button [data-testid="PlayIcon"]';

  function trackButton(main) {
    const primary = new Set(), fallback = new Set();
    for (const node of main?.querySelectorAll(playButtons) ?? []) {
      const button = node.closest("button");
      if (!visible(button)) continue;
      const dedicated = button.getAttribute("data-testid") === "track_mix-play-button";
      const row = button.closest(songRows);
      if (row) {
        // Deezer renders the track header as a list of actions. Only
        // accept its dedicated Listen button, never a similar button
        // inside a recommendation, track row or second enclosing list.
        const group = row.parentElement;
        if (!dedicated || !row.matches?.("li") || !group?.matches('[role="group"]') ||
            group.closest(songRows)) continue;
      }
      (dedicated ? primary : fallback).add(button);
    }
    const choices = primary.size ? primary : fallback;
    return choices.size === 1 ? choices.values().next().value : null;
  }

  function selectSong(id) {
    if (!numeric(id) || selected === id || !account().signed_in || selector.waitBeforePlay()) return;
    if (currentId() === id && transport(player()) === "playing") { selected = id; owner = null; return; }
    const path = "/track/" + id;
    const anchor = find('main a[href$="' + path + '"],.datagrid a[href$="' + path + '"]');
    const row = anchor?.closest(songRows);
    const route = location.pathname?.replace(/\/$/,"");
    const exact = route?.endsWith(path);
    let target = exact ? trackButton(find('main,[role="main"],.page-content')) : null;
    if (!target) target = row?.querySelector(playButtons)?.closest("button");
    if (!target && plan.current === id && plan.album && route?.endsWith("/album/"+plan.album)) {
      target = albumButton(id, find('main,[role="main"],.page-content'), plan.titleKey);
      if (!target) {
        // A long album may virtualise this row. Fall back only for the
        // pending explicit request, without disturbing profile selection.
        if (tryingAlbum?.id !== id) tryingAlbum = {id, since:performance.now()};
        if (performance.now() - tryingAlbum.since >= 2500) {
          tryingAlbum = null;
          location.assign("https://www.deezer.com/en/track/"+id);
        }
        return;
      }
    }
    if (!target || target.disabled || target.getAttribute("aria-disabled") === "true") return;
    release();
    boundary = null;
    selected = id;
    holdUntil = 0;
    target.click();
  }

  function player() {
    // Prefer Deezer's player over any muted video embedded elsewhere on the page.
    const active = quality.active();
    if (active && !active.paused && !active.ended) return active;
    const all = document.querySelectorAll("audio");
    for (const audio of all) if (!audio.paused && !audio.ended) return audio;
    // The element that played last stays current after its end. Falling back to
    // a preloaded one would hide that end, and an idle one never reports it.
    if (active) return active;
    for (const audio of all) if (audio.readyState > 0 && !audio.ended && (audio.currentSrc || all.length === 1)) return audio;
    return null;
  }

  function transport(audio) {
    // play() can clear paused before the first frame arrives. Chromium can
    // leave a background element in that state indefinitely without sound.
    if (audio && !audio.paused && !audio.ended) return audio.readyState < 2 ? "unknown" : "playing";
    const playing = safe(() => window.dzPlayer?.isPlaying?.());
    if (playing === true) return "playing";
    if (audio?.ended) return "paused"; // The controls below may be stale here.
    if (mediaSession?.playbackState === "playing" || button("pause")) return "playing";
    if (playing === false || mediaSession?.playbackState === "paused" ||
        (audio?.paused && audio.readyState >= 2)) return "paused";
    return "unknown";
  }

  function snapshot() {
    const meta = mediaSession?.metadata;
    const dz = window.dzPlayer;
    const track = safe(() => dz?.getCurrentSong?.());
    const track_id = songId(track);
    if (boundary?.held && track_id === boundary.to && performance.now() <= boundary.until) {
      const {audio, source} = boundary.held;
      delete boundary.held;
      if (audio.paused && !audio.ended && media(audio) === source) {
        safe(() => audio.play())?.catch?.(() => {});
      }
    }
    const audio = player();
    let state = transport(audio);
    if (state === "playing" && audio && !audio.paused && !audio.ended) {
      // Some engines keep one MediaSource active across a gapless join.
      // Accept that path only at the predicted end of a prepared song.
      if (!boundary && owner?.prepared && plan.current === selected && track_id === plan.next &&
          performance.now() - touched > 1500 && Math.abs(owner.endAt - performance.now()) <= 4000) {
        boundary = {from:selected, to:track_id, fade:plan.fade,
          volume:transition.volume(owner.audio), until:performance.now()+500};
      }
      acceptNext(audio,track_id);
    }
    if (state === "playing" && !boundary?.held && holding() && audio?.paused) {
      // Deezer still believes that the song held after an end is playing.
      control("pause");
      state = transport(audio);
    }
    const art = meta?.artwork;
    const picture = art && (art.find(item => /^(384|400|500|512)x/.test(item.sizes))
        || art.find(item => /^(250|256|300)x/.test(item.sizes)) || art[0]);
    const src = picture?.src || find(".player-track img, .player-bottom img")?.src ||
      find('[data-testid="miniplayer_container"] [data-testid="item_cover"] img,[data-testid="miniplayer_container"] img[data-testid="item_cover"]')?.src;
    const favorite = button("favorite")?.getAttribute("aria-pressed");
    const elapsed = clock && state === "playing" ? (performance.now() - clock.time) * clock.rate / 1000 : 0;
    const position = audio?.currentTime ?? safe(() => dz?.getPosition?.()) ?? ((clock?.current || 0) + elapsed);
    const duration = millis([audio?.duration,clock?.duration,Number(track?.DURATION)].find(n => Number.isFinite(n) && n > 0));
    const volume = transition.volume(audio) ?? safe(() => dz?.getVolume?.());
    // Sound after the end comes from something else. The finished element is no
    // evidence of its format.
    const source = audio?.ended && state === "playing" ? null : audio;
    const report = quality.inspect(source, state, () => control("pause"));
    // An end is not reported again after a snapshot showed playback going on.
    const waiting = boundary?.prepared && performance.now() < boundary.until;
    const ended = !waiting && (missedEnd || !!audio?.ended && reported !== 2);
    if (ended) { missedEnd = false; boundary = null; }
    reported = ended ? 1 : reported && 2;
    if (state === "playing" && !audio?.ended && selected !== null) {
      if (track_id === selected) {
        if (!report.blocked) {
          const prepared = !!plan.next && selected === plan.current && queuedBySite() === plan.next;
          owner = { audio, media: media(audio), prepared,
            endAt: duration > 0 ? performance.now() + duration - millis(position) : Infinity };
          if (audio && !audio.paused) ramps(audio);
        }
      } else if (owner && track_id !== null) release(); // The user chose another song.
    }
    return {
      ...account(),
      preferred,
      quality_status: selector.status(),
      handoff_from: handoff?.from ?? null,
      track_id,
      ended,
      state: report.blocked && audio?.paused ? "paused" : state,
      ...report,
      title: text(meta?.title) || text(track?.SNG_TITLE) || text(find('.player-track a[href*="/track/"],.player-bottom .track-link')?.textContent) ||
        text(find('[data-testid="miniplayer_container"] [data-testid="item_title"]')?.textContent),
      artist: text(meta?.artist) || text(track?.ART_NAME) || text(find('.player-track a[href*="/artist/"],.player-bottom a[href*="/artist/"]')?.textContent) ||
        text(find('[data-testid="miniplayer_container"] [data-testid="item_subtitle"]')?.textContent),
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
        transition.setVolume(audio, cmd.volume / 100);
      }
      return;
    }
    const state = transport(audio);
    let name = cmd === "toggle" ? (state === "playing" ? "pause" : "play") : cmd;
    if (name === "play" && state === "playing" || name === "pause" && state === "paused") return;
    if (name === "next") name = "nexttrack";
    if (name === "previous") name = "previoustrack";
    if (STARTS.has(name)) userControl();
    if (actions.has(name)) {
      const result = safe(() => actions.get(name)({ action: name }));
      result?.catch?.(() => {});
    } else if (buttons[name]) {
      const target = button(name);
      if (target) {
        if (!target.disabled && target.getAttribute("aria-disabled") !== "true") target.click();
      } else if (audio && name === "play") audio.play().catch(() => {});
    }
    // The site's own control can be missing, fail or do nothing.
    if (name === "pause" && audio && !audio.paused && !audio.ended) audio.pause();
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
    value: (cmd, save, hidden, policy, theme, options) => {
      if (cmd === "disconnect") {
        // Stop only the song Riff asked for. Everything else is the user's.
        const id = currentId();
        if (selected !== null && (id === selected || id === null && owns(player()))) control("pause");
        release();
        boundary = null;
        plan = {};
        unsettledSince = null;
        missedEnd = false;
        holdUntil = 0;
        currentTheme = null;
        selector.disconnect();
        preferred = "service";
        quality.set("observe");
        economy(false,false);
        document.getElementById("riff-appearance")?.remove();
        document.documentElement?.removeAttribute("data-riff");
        return null;
      }
      quality.set(policy);
      if (options !== undefined) {
        if (!options?.settling)
          preferred = ["standard", "high", "flac"].includes(options?.quality) ? options.quality : "service";
        const { signed_in, profile_id } = account();
        const sameProfile = options?.profile === undefined || options.profile === profile_id;
        const settling = signed_in == null || options?.settling && sameProfile && signed_in === true;
        selector.configure(preferred, !settling && sameProfile ? signed_in : null, profile_id, options?.quality_request);
        // A transient rerender must not reset the gain or forget the choice.
        // No new selection is allowed until the same profile is confirmed.
        if (settling) {
          unsettledSince ??= performance.now();
          if (performance.now() - unsettledSince > 3500) configureAudio(null);
        } else {
          unsettledSince = null;
          configureAudio(sameProfile && signed_in === true ? options : null);
          plan.profile = profile_id;
        }
        if ((!sameProfile || settling) && cmd?.select !== undefined) return null;
      }
      if (cmd === "snapshot" || cmd === "configure") {
        applyTheme(theme);
        economy(save, hidden);
        return cmd === "snapshot" ? snapshot() : null;
      }
      // A newer transport request replaces an end that was not reported yet.
      if (cmd === "toggle" && (missedEnd || boundary || selected && !owner && !handoff)) cmd = "pause";
      if (cmd === "pause") {
        if (missedEnd || boundary || player()?.ended) reported = 2;
        // A click can precede the creation of the audio element. Cancel
        // that pending start as well, even when the controls say paused.
        if (selected && !owner && !handoff) {
          release();
          holdUntil = performance.now() + HOLD;
        }
      }
      if (cmd?.seek !== undefined) skipIntro = selected;
      if (cmd?.select !== undefined || cmd?.seek !== undefined ||
          ["play", "pause", "toggle", "next", "previous"].includes(cmd)) {
        if (cmd?.select === undefined) tryingAlbum = null;
        missedEnd = false;
        boundary = null;
        if (cmd === "pause" || cmd?.seek !== undefined) transition.reset();
      }
      control(cmd);
      return null;
    }
  });
})();
