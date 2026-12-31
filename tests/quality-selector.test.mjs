import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const code = readFileSync(new URL("../crates/riff-player/src/quality-selector.js", import.meta.url), "utf8");

// Just enough of an element tree for the selectors used by the script.
function matches(node, selector) {
  return selector.split(",").some(part => {
    const not = part.match(/:not\((.+)\)$/);
    if (not && matches(node, not[1])) return false;
    const plain = not ? part.slice(0, not.index) : part;
    const tag = plain.match(/^[a-z]+/)?.[0];
    if (tag && node.tag !== tag) return false;
    return [...plain.matchAll(/\[([\w-]+)(?:([*^$]?)="([^"]*)"( i)?)?\]/g)].every(([, name, op, value, i]) => {
      let own = node.getAttribute(name);
      if (own === null || value === undefined) return own !== null;
      if (i) { own = own.toLowerCase(); value = value.toLowerCase(); }
      return op === "*" ? own.includes(value) : op === "^" ? own.startsWith(value)
        : op === "$" ? own.endsWith(value) : own === value;
    });
  });
}

class Node {
  constructor(tag, attrs = {}, ...children) {
    Object.assign(this, { tag, attrs, children: [], text: "", clicks: 0, shown: true, parentElement: null });
    for (const child of children) typeof child === "string" ? this.text += child : this.append(child);
  }
  append(child) { child.parentElement = this; this.children.push(child); }
  remove() { this.parentElement.children.splice(this.parentElement.children.indexOf(this), 1); this.parentElement = null; }
  getAttribute(name) { return this.attrs[name] ?? null; }
  hasAttribute(name) { return name in this.attrs; }
  get value() { return this.attrs.value ?? "on"; }
  get disabled() { return "disabled" in this.attrs; }
  get textContent() { return this.text + this.children.map(x => x.textContent).join(""); }
  get isConnected() { return this.tag === "body" || !!this.parentElement?.isConnected; }
  matches(selector) { return matches(this, selector); }
  closest(selector) { return this.matches(selector) ? this : this.parentElement?.closest(selector) ?? null; }
  contains(node) { return !!node && (node === this || this.contains(node.parentElement)); }
  querySelectorAll(selector) { return this.children.flatMap(x => [...x.matches(selector) ? [x] : [], ...x.querySelectorAll(selector)]); }
  querySelector(selector) { return this.querySelectorAll(selector)[0] ?? null; }
  checkVisibility() { return this.isConnected && this.shown && this.parentElement?.shown !== false; }
  focus() { this.doc.activeElement = this; }
  blur() { this.doc.activeElement = this.doc.body; }
  click() { this.clicks++; this.onclick?.(); }
}
const el = (...args) => new Node(...args);

const ALL = [["standard", "Standard"], ["high", "High Quality"], ["lossless", "High Fidelity"]];

function page({ options = ALL, checked = 0, delay = 0, works = true, closes = false, title = "Audio Quality" } = {}) {
  const timers = [];
  const listeners = new Map();
  const body = el("body");
  const doc = {
    body, activeElement: body,
    querySelectorAll: selector => body.querySelectorAll(selector),
    getElementById: id => id ? body.querySelector(`[id="${id}"]`) : null,
    addEventListener: (name, fn) => listeners.set(name, fn),
    removeEventListener: name => listeners.delete(name),
  };
  Node.prototype.doc = doc;
  let now = 0;
  let next = 0;
  const later = (fn, ms) => { timers.push({ id: ++next, at: now + ms, fn }); return next; };
  const t = { doc, body, timers, listeners, checked, menu: null };
  const button = t.button = el("button", {
    "data-testid": "audio_settings_button", "aria-expanded": "false", "aria-controls": "pop" });
  body.append(button);

  t.radio = i => t.menu.querySelectorAll('input[type="radio"]')[i];
  t.picks = 0;
  // A rerender replaces every node, as the site may do at any moment.
  t.render = () => {
    t.menu?.remove();
    const group = el("fieldset", { role: "radiogroup" }, el("legend", { "data-testid": "audio_setting_title" }, title));
    options.forEach(([value, name, extra = {}], i) => {
      const input = el("input", { type: "radio", value, ...extra.input });
      input.checked = i === t.checked;
      input.onclick = () => {
        t.picks++;
        if (works) later(() => { t.checked = i; if (t.menu) t.render(); if (closes) t.toggle(false); }, delay);
      };
      const label = el("label", { ...(i === t.checked ? { "data-checked": "" } : {}), ...extra.label },
        input, el("span", {}, name));
      group.append(el("div", { class: "setting-item" }, label, ...(extra.beside || [])));
    });
    t.menu = el("div", { "data-testid": "audio_settings_menu" }, group,
      el("ul", {}, el("input", { type: "checkbox", value: "high" })));
    body.append(t.menu);
  };
  t.toggle = open => {
    button.attrs["aria-expanded"] = String(open);
    if (open) { t.render(); t.radio(0)?.focus(); } else { t.menu?.remove(); t.menu = null; button.focus(); }
  };
  button.onclick = () => t.toggle(!t.menu);
  t.run = ms => {
    for (const end = now + ms; ;) {
      const due = timers.filter(x => x.at <= end).sort((a, b) => a.at - b.at || a.id - b.id)[0];
      if (!due) { now = end; return; }
      timers.splice(timers.indexOf(due), 1);
      now = due.at;
      due.fn();
    }
  };
  t.user = target => listeners.get("pointerdown")?.({ isTrusted: true, target });
  t.api = runInNewContext(code + "\ncreateRiffQualitySelector()", {
    document: doc, setTimeout: later,
    clearTimeout: id => { const i = timers.findIndex(x => x.id === id); if (i >= 0) timers.splice(i, 1); },
  });
  return t;
}

function result(t, preference, ms = 20000) {
  t.api.configure(preference, true, 7);
  t.run(ms);
  return t.api.status();
}

test("service, unknown and signed-out states never touch the page", () => {
  const t = page();
  for (const args of [["service", true, 7], ["ultra", true, 7], ["toString", true, 7], ["flac", false, 7],
    ["flac", null, null], ["flac", undefined, 7]]) {
    t.api.configure(...args);
    t.run(20000);
    assert.equal(t.api.status(), "idle");
  }
  assert.equal(t.button.clicks, 0);
});

test("only an explicit repeat can retry an ignored choice and a double click is coalesced", () => {
  const t = page({works:false});
  t.api.configure("high",true,7,1);
  t.api.configure("high",true,7,2);
  t.run(12000);
  assert.equal(t.api.status(),"manual");
  assert.equal(t.picks,1);
  t.api.configure("high",true,7,2);
  t.run(12000);
  assert.equal(t.picks,1);
  t.api.configure("high",true,7,3);
  t.run(12000);
  assert.equal(t.picks,2);
  assert.equal(t.api.status(),"manual");
});

test("a checked option is matched without selecting it, and focus returns", () => {
  const t = page();
  const link = el("a", { href: "/album/1" });
  t.body.append(link);
  link.focus();
  t.api.configure("standard", true, null);
  assert.equal(t.api.status(), "pending");
  t.run(20000);
  assert.equal(t.api.status(), "matched");
  assert.equal(t.picks, 0);
  assert.equal(t.menu, null);
  assert.equal(t.doc.activeElement, link);
  assert.equal(t.timers.length, 0);
});

test("every known value or label selects its own option", () => {
  const cases = {
    standard: [["standard", "x"], ["0", "Standard"], ["0", "MP3 128 kbps"], ["0", "Стандартное качество"], ["128", "x"]],
    high: [["high", "x"], ["HQ", "x"], ["better", "x"], ["high_quality", "x"], ["0", "High (320 kbps)"],
      ["0", "Высокое качество"], ["0", "320 кбит/с"], ["mp3_320", "x"]],
    flac: [["hifi", "x"], ["lossless", "x"], ["FLAC", "x"], ["high_fidelity", "High Fidelity"], ["0", "Hi-Fi"],
      ["0", "Без потерь"], ["high-fidelity", "FLAC 1411 kbps"]],
  };
  for (const [preference, options] of Object.entries(cases)) for (const option of options) {
    const t = page({ options: [["other", "Other"], option] });
    assert.equal(result(t, preference), "matched", option.join());
    assert.equal(t.checked, 1);
    assert.equal(t.picks, 1);
    for (const wrong of Object.keys(cases).filter(x => x !== preference)) {
      const u = page({ options: [["other", "Other"], option] });
      assert.equal(result(u, wrong), "unavailable", option.join());
      assert.equal(u.picks, 0);
    }
  }
});

test("a delayed update is pending until confirmed and repeated calls do nothing", () => {
  const t = page({ delay: 3000 });
  for (let i = 0; i < 20; i++) { t.api.configure("flac", true, i ? 7 : null); t.run(100); }
  assert.equal(t.api.status(), "pending");
  t.run(4000);
  assert.equal(t.api.status(), "matched");
  for (let i = 0; i < 50; i++) { t.api.configure("flac", true, i % 2 ? 7 : null); t.run(1000); }
  assert.equal(t.picks, 1);
  assert.equal(t.button.clicks, 2);
});

test("a choice after which the site closes the menu is confirmed by reopening once", () => {
  const t = page({ closes: true });
  assert.equal(result(t, "high"), "matched");
  assert.equal(t.picks, 1);
  assert.equal(t.menu, null);
});

test("a choice the site ignores or shows inconsistently is never matched or repeated", () => {
  const ignored = page({ works: false });
  assert.equal(result(ignored, "flac"), "manual");
  const odd = page({ works: false });
  odd.api.configure("flac", true, 7);
  odd.run(300);
  odd.radio(0).checked = false;
  odd.radio(2).checked = true; // data-checked still marks Standard.
  odd.run(20000);
  assert.equal(odd.api.status(), "manual");
  for (const t of [ignored, odd]) {
    t.api.configure("flac", true, 7);
    t.run(20000);
    assert.equal(t.picks, 1);
    assert.equal(t.menu, null);
  }
});

test("missing, disabled, locked and contradictory options are unavailable and not clicked", () => {
  const upgrade = el("a", { href: "/offers" }, "Go");
  const extras = [
    null, { input: { disabled: "" } }, { label: { "aria-disabled": "true" } }, { label: { "data-disabled": "" } },
    { beside: [upgrade] }, { beside: [el("span", {}, "Upgrade to unlock")] },
    { beside: [el("span", {}, "Оформить подписку")] }, { beside: [el("i", { "data-testid": "LockIcon" })] },
  ];
  for (const extra of extras) {
    const t = page({ options: [ALL[0], ...(extra ? [["lossless", "FLAC", extra]] : [])] });
    assert.equal(result(t, "flac"), "unavailable", JSON.stringify(extra?.label));
    assert.equal(t.picks, 0);
    assert.equal(t.menu, null);
  }
  assert.equal(upgrade.clicks, 0);
  const locked = page({ options:[ALL[0],["lossless","FLAC",{input:{disabled:""}}]], checked:1 });
  assert.equal(result(locked,"flac"), "unavailable");
  assert.equal(locked.picks,0);
  assert.equal(result(page({ options: [ALL[0], ["high", "FLAC"]] }), "high"), "unavailable");
});

test("unrelated, ambiguous or missing menus are manual", () => {
  const crossfade = page();
  crossfade.button.onclick = () => {
    crossfade.toggle(true);
    crossfade.menu.querySelector("legend").attrs = {};
    crossfade.menu.querySelector("legend").text = "Crossfade";
  };
  assert.equal(result(crossfade, "flac"), "manual");
  assert.equal(crossfade.picks, 0);

  const foreign = page();
  foreign.body.append(el("div", { id: "pop" })); // The button controls something else.
  assert.equal(result(foreign, "flac"), "manual");
  assert.equal(foreign.picks, 0);

  const twice = page({ options: [...ALL, ["flac", "FLAC"]] });
  assert.equal(result(twice, "flac"), "manual");
  assert.equal(twice.picks, 0);
});

test("a missing or hidden button times out, then a late one is used", () => {
  const t = page();
  t.button.shown = false;
  assert.equal(result(t, "flac", 5000), "pending");
  t.run(2000);
  assert.equal(t.api.status(), "manual");
  assert.equal(t.timers.length, 0);
  t.button.shown = true;
  assert.equal(result(t, "flac"), "matched");
});

test("first playback can build a missing audio bar while selection continues", () => {
  for (const reason of ["absent","disabled","aria-disabled"]) {
    const t = page();
    if (reason === "absent") t.button.shown = false;
    else t.button.attrs[reason] = "true";
    assert.equal(result(t, "flac", 1200), "pending");
    assert.equal(t.api.waitBeforePlay(), true);
    t.run(300);
    assert.equal(t.api.waitBeforePlay(), false);
    assert.equal(t.api.status(), "pending");
    t.button.shown = true;
    delete t.button.attrs[reason];
    assert.equal(t.api.waitBeforePlay(), true);
    t.run(2000);
    assert.equal(t.api.status(), "matched");
    assert.equal(t.api.waitBeforePlay(), false);
    assert.equal(t.picks, 1);
  }
});

test("the disabled animation of a closed audio menu cannot block the next choice", () => {
  for (const wrapper of [false,true]) {
    const t = page();
    assert.equal(result(t, "high"), "matched");
    const old = el("div", {role:"menu", "data-testid":"audio_settings_menu"});
    const stale = wrapper ? el("div",{role:"dialog",id:"pop"},old) : old;
    t.body.append(stale);
    const open = t.button.onclick;
    t.button.onclick = () => {
      if (stale.isConnected) stale.remove();
      open();
    };
    assert.equal(result(t, "flac"), "matched");
    assert.equal(t.picks, 2);
  }
});

test("typing and other dialogs are not interrupted", () => {
  for (const node of [el("input", { type: "text" }), el("div", { role: "dialog" })]) {
    const t = page();
    t.body.append(node);
    if (node.tag === "input") node.focus();
    assert.equal(result(t, "flac"), "manual");
    assert.equal(t.button.clicks, 0);
  }
});

test("a menu opened by the user is used but left open with its focus", () => {
  const t = page();
  t.toggle(true);
  const mine = el("a", { href: "/" });
  t.body.append(mine);
  mine.focus();
  assert.equal(result(t, "flac"), "matched");
  assert.equal(t.button.clicks, 0);
  assert.ok(t.menu);
  assert.equal(t.doc.activeElement, mine);
  t.checked = 0; // The user picks another quality later: report it, do not fight.
  t.render();
  assert.equal(result(t, "flac"), "manual");
  assert.equal(t.picks, 1);
});

test("the user takes over a menu Riff opened", () => {
  const t = page({ delay: 5000 });
  t.api.configure("flac", true, 7);
  t.run(160);
  assert.ok(t.menu);
  t.user(t.radio(1));
  assert.equal(t.api.status(), "manual");
  t.run(20000);
  assert.ok(t.menu);
  assert.equal(t.picks, 0);
  assert.equal(t.button.clicks, 1);
});

test("signing out, service and disconnect cancel work and close only our menu", () => {
  for (const cancel of [t => t.api.configure("flac", false, null), t => t.api.configure("flac", null, 7),
    t => t.api.configure("service", true, 7), t => t.api.disconnect()]) {
    const t = page();
    t.api.configure("flac", true, 7);
    t.run(160);
    assert.ok(t.menu);
    cancel(t);
    assert.equal(t.api.status(), "idle");
    assert.equal(t.menu, null);
    t.run(20000);
    assert.equal(t.picks, 0);
    assert.equal(t.timers.length, 0);
  }
  const t = page();
  t.api.configure("flac", true, 7);
  t.api.disconnect();
  assert.equal(t.listeners.size, 0);
});

test("a new preference or profile starts again, an unknown moment does not", () => {
  const t = page();
  t.api.configure("high", true, 7);
  t.run(160);
  assert.equal(result(t, "flac"), "matched");
  assert.equal(t.checked, 2);
  assert.equal(t.picks, 1);
  t.api.configure("flac", null, null);
  assert.equal(t.api.status(), "idle");
  const clicks = t.button.clicks;
  assert.equal(result(t, "flac"), "matched");
  assert.equal(t.button.clicks, clicks);
  t.checked = 0;
  t.api.configure("flac", null, null); // A Family profile is being chosen.
  t.api.configure("flac", true, 8);
  assert.equal(t.api.status(), "pending");
  t.run(20000);
  assert.equal(t.api.status(), "matched");
  assert.equal(t.checked, 2);
});
