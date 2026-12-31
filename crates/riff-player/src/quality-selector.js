// Choose the preferred sound quality in Deezer's own Audio menu, as the user
// would. A checked radio is a site setting, never evidence of the real stream.
function createRiffQualitySelector() {
  const TICK = 150; // Work is bounded in ticks: hidden windows slow timers down.
  const TICKS = 36;
  const SETTLE = 8; // Ticks before a missing or locked option is believed.
  const KINDS = {
    standard: /^standard|^normal$|^стандарт|^обычное|(?:^|\D)128(?:$| ?[kк])/,
    high: /^(?:high|better)(?: quality)?(?=$| ?[^a-z ])|^hq|^высокое|(?:^|\D)320(?:$| ?[kк])/,
    flac: /flac|lossless|^hi ?fi|^high fidelity|без потерь|^высокая (?:точность|верность)/,
  };
  const LOCKED = 'a[href],button,[aria-disabled="true"],[data-disabled],[data-testid^="lock" i],' +
    '[data-testid*="_lock" i],[data-testid*="LockIcon"],[data-testid*="upgrade" i],[data-testid*="upsell" i]';
  const OFFER = /upgrade|premium|subscri|unlock|free trial|подпис|оформ|попробо|разблок/i;
  const OVERLAY = '[role="dialog"],[role="alertdialog"],[role="menu"],[aria-modal="true"]';
  const EDITABLE = 'input,textarea,select,[contenteditable]:not([contenteditable="false"])';
  const EVENTS = ["pointerdown", "keydown"];

  let state = "idle";
  let session = null; // What `state` describes: { preference, profile, request, away, retry }.
  let run = null;     // Work in progress: { ticks, opens, chosen, stable, absent }.
  let timer;
  let owned = 0;      // Menu opened by Riff: 1 requested, 2 seen open. 0 is the user's.
  let before = null;  // Focus to give back after closing our menu.

  const only = list => list.length === 1 ? list[0] : null;
  // Opacity is ignored: a hidden window may never finish the opening animation.
  const visible = node => node.checkVisibility ? node.checkVisibility({checkVisibilityCSS:true})
    : node.getClientRects().length > 0 && getComputedStyle(node).visibility !== "hidden";
  const shown = selector => [...document.querySelectorAll(selector)].filter(visible);

  function panel() {
    const button = only(shown('button[data-testid="audio_settings_button"]'));
    const closed = !button || button.getAttribute("aria-expanded") === "false";
    let menu = closed ? null : only(shown('[data-testid="audio_settings_menu"]'));
    const target = menu && document.getElementById(button.getAttribute("aria-controls") || "");
    if (target && !target.contains(menu) && !menu.contains(target)) menu = null;
    if (menu && owned) owned = 2;
    else if (owned === 2) owned = 0; // Already closed by the site or the user.
    return { button, menu };
  }

  function kindOf(text) {
    const clean = (text || "").toLowerCase().replace(/[\s_-]+/g, " ").trim();
    return only(Object.keys(KINDS).filter(kind => KINDS[kind].test(clean)));
  }

  function describe(input, group) {
    const label = input.closest("label") || input;
    const title = label.querySelector('[data-testid^="quality_"][data-testid$="_title"]');
    const id = title?.getAttribute("data-testid").replace(/^quality_|_title$/g, "");
    const kinds = new Set([input.value, id, (title || label).textContent].map(kindOf).filter(Boolean));
    // An offer may stand next to the label, so look at the option's whole row.
    let row = label;
    while (row.parentElement && row.parentElement !== group &&
      row.parentElement.querySelectorAll('input[type="radio"]').length === 1) row = row.parentElement;
    return {
      input, label, kind: only([...kinds]), // Contradictory names are not a match.
      locked: input.disabled || group.disabled || group.getAttribute("aria-disabled") === "true" ||
        row.matches(LOCKED) || !!row.querySelector(LOCKED) || OFFER.test(row.textContent),
    };
  }

  // null: no trustworthy quality list. Otherwise the wanted option, if any.
  function read(menu) {
    const options = only([...menu.querySelectorAll('[role="radiogroup"]')].filter(group =>
      group.querySelector('[data-testid="audio_setting_title"]') ||
      /audio quality|качество/i.test(group.querySelector("legend")?.textContent || ""))
      .map(group => [...group.querySelectorAll('input[type="radio"]')].map(input => describe(input, group)))
      .filter(list => list.some(option => option.kind)));
    const matches = options?.filter(option => option.kind === session.preference);
    if (!matches || matches.length > 1) return null;
    const option = matches[0];
    const marked = options.some(({label}) => label.hasAttribute("data-checked"));
    return { option, checked: !!option?.input.checked && !option.locked && (!marked || option.label.hasAttribute("data-checked")) };
  }

  const enabled = button => !!button && !button.disabled && button.getAttribute("aria-disabled") !== "true";
  function blockingOverlay(node, button) {
    // The closed audio popover can linger until its exit animation ends,
    // especially in a minimized tab. Respect all other dialogs and menus.
    if (button.getAttribute("aria-expanded") !== "false") return true;
    const audio = '[data-testid="audio_settings_menu"]';
    const target = button.getAttribute("aria-controls");
    if (node.closest(audio)) return false;
    return !(target && node.getAttribute("id") === target && node.querySelector(audio));
  }
  const canOpen = button => enabled(button) && !owned && button.getAttribute("aria-expanded") !== "true" &&
    !document.activeElement?.matches(EDITABLE) && !shown(OVERLAY).some(node => blockingOverlay(node, button));

  function close(tries) {
    if (!owned) return;
    const { button, menu } = panel();
    if (menu) {
      owned = 0;
      button.click();
      setTimeout(() => { // The site moves focus to its button while closing.
        const now = document.activeElement;
        if (!before || now && now !== document.body && now !== button && !menu.contains(now)) return;
        if (before !== document.body && before.isConnected) before.focus({preventScroll:true});
        else now?.blur();
      }, TICK);
    } else if (owned && tries > 0) timer = setTimeout(() => close(tries - 1), TICK);
    else owned = 0;
  }

  function finish(result, tries = SETTLE) {
    clearTimeout(timer);
    run = null;
    state = result;
    close(tries);
  }

  function start() {
    clearTimeout(timer);
    state = "pending";
    const started = Date.now();
    run = { ticks: TICKS, started, until: started + (document.hidden ? 9600 : 5600), opens: 0, chosen: false, stable: 0, absent: 0 };
    timer = setTimeout(tick, TICK);
  }

  function tick() {
    if (--run.ticks < 0 || Date.now() > run.until) {
      session.retry = !run.opens && !run.chosen;
      return finish("manual");
    }
    timer = setTimeout(tick, TICK);
    const { button, menu } = panel();
    if (!menu) {
      run.stable = run.absent = 0;
      // A second opening only confirms a choice after which the site closed it.
      if (run.opens >= (run.chosen ? 2 : 1) || !canOpen(button)) return;
      if (!run.opens++) before = document.activeElement || document.body;
      owned = 1;
      return button.click();
    }
    const found = read(menu);
    run.stable = found?.checked ? run.stable + 1 : 0;
    if (run.stable >= 2) return finish("matched");
    if (!found || found.checked || run.chosen) return;
    if (!found.option || found.option.locked) {
      run.missingAt ??= Date.now();
      if (++run.absent >= SETTLE || Date.now() - run.missingAt >= (document.hidden ? 3000 : 1200)) finish("unavailable");
      return;
    }
    run.chosen = true; // Never repeated, even if the site ignores it.
    found.option.input.click(); // The radio itself: a label may contain links.
  }

  // The user's own use of the menu wins over a pending choice.
  function onUser(event) {
    if (!event.isTrusted || !run && !owned) return;
    const { button, menu } = panel();
    if (!button?.contains(event.target) && !menu?.contains(event.target)) return;
    owned = 0;
    before = null;
    if (run) finish("manual");
  }

  return {
    configure(preference, signedIn, profileId, request = 0) {
      const profile = profileId ?? null;
      if (!Object.prototype.hasOwnProperty.call(KINDS, preference) || signedIn !== true) {
        // An unknown account may be a rerender: keep a result for the same profile.
        if (preference === session?.preference && signedIn == null && session.profile !== null && !run)
          session.away = true;
        else {
          session = null;
          if (run) finish("idle");
          state = "idle";
        }
        return;
      }
      // A render can drop just the id for a sample. Do not reopen the menu
      // for transient gaps. A lasting loss of the id is a profile change.
      if (session?.preference === preference && !session.away && session.profile !== null && profile === null) {
        session.missingAt ??= Date.now();
        if (Date.now() - session.missingAt < 2000) return;
      } else if (session) session.missingAt = null;
      const same = session?.preference === preference && (session.profile === profile ||
        !session.away && session.profile === null); // An ID may load later.
      if (!same) {
        if (run) finish("idle");
        session = { preference, profile, request, away: false, retry: false };
        for (const name of EVENTS) document.addEventListener(name, onUser, true);
        return start();
      }
      session.profile ??= profile;
      session.away = false;
      if (request !== session.request) {
        session.request = request;
        if (!run) {
          session.retry = false;
          return start();
        }
      }
      if (run) return;
      const { button, menu } = panel();
      if (menu && !owned) { // Follow a later change made by the user, without undoing it.
        const found = read(menu);
        if (found?.checked) state = "matched";
        else if (found && state === "matched") state = "manual";
      } else if (session.retry && canOpen(button)) start(); // Nothing was clicked before.
    },
    status: () => session?.away ? "idle" : state,
    waitBeforePlay() {
      if (!run) return false;
      // Some layouts do not create the audio menu until the first track
      // starts. Let that track hydrate the bar while the selector keeps
      // trying. An active selection must still settle before playback.
      if (run.opens || run.chosen || owned) return true;
      if (TICKS - run.ticks < 10 && Date.now() - run.started < 1500) return true;
      const { button, menu } = panel();
      return !!menu || enabled(button);
    },
    disconnect() {
      session = null;
      if (run || owned) finish("idle", 0);
      state = "idle";
      for (const name of EVENTS) document.removeEventListener?.(name, onUser, true);
    },
  };
}
