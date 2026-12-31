// The real service worker and the real player script against a small model of
// Chrome: tabs, documents, script injection, one loopback socket and a clock.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createContext, runInContext, runInNewContext } from "node:vm";

const read = path => readFileSync(new URL("../" + path, import.meta.url), "utf8");
const service = read("browser/service.js");
const pair = read("browser/pair.js");
const player = read("crates/riff-player/src/player.js")
  .replace("/* TRANSITION */", () => read("crates/riff-player/src/transition.js"))
  .replace("/* QUALITY_SELECTOR */", () => read("crates/riff-player/src/quality-selector.js"))
  .replace("/* QUALITY_GUARD */", () => read("crates/riff-player/src/quality.js"));

const EXTENSION = "chrome-extension://bpaebpngddpfjelfoaongfojhoeiofbm/";
const LOGIN = "https://account.deezer.com/en/login/";
const HOME = "https://www.deezer.com/en/";
const TOKEN = "ab".repeat(32);
const PORT = 43210;
const TAB = 5;
const CHOOSER = '[data-testid="profile-selector"],.modal-profiles,[data-testid="choose-profile"]';
const LOGIN_LINK = 'a[href*="account.deezer.com/"][href*="/login"],[data-testid="login-button"]';

const plain = value => value === undefined ? undefined : JSON.parse(JSON.stringify(value));
const flush = async () => { for (let i = 0; i < 5; i++) await new Promise(setImmediate); };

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

function browser() {
  const event = () => {
    const listeners = [];
    return { addListener: fn => listeners.push(fn), emit: (...args) => listeners.map(fn => fn(...args)) };
  };
  const events = {
    external: event(), message: event(), updated: event(), removed: event(), clicked: event(),
  };
  const state = {
    now: 1_000_000, timers: new Map(), serial: 0, sockets: [], visited: [], shown: 0,
    page: documentFor("http://127.0.0.1:" + PORT + "/riff/connect"), closed: false, gate: null,
  };

  class FakeSocket {
    static OPEN = 1;
    readyState = 0;
    received = [];
    constructor(url) { this.url = url; state.sockets.push(this); }
    send(text) { assert.equal(this.readyState, 1); this.received.push(JSON.parse(text)); }
    close() {
      if (this.readyState === 3) return;
      this.readyState = 3;
      queueMicrotask(() => this.onclose?.());
    }
    open() { this.readyState = 1; this.onopen(); }
  }

  const visibleUrl = () => /^https:\/\/(www\.)?deezer\.com\//.test(state.page.url) ? state.page.url : undefined;
  const tabInfo = () => ({ id: TAB, windowId: 1, url: visibleUrl() });
  const chrome = {
    runtime: {
      id: "bpaebpngddpfjelfoaongfojhoeiofbm", getURL: path => EXTENSION + path,
      onMessageExternal: events.external, onMessage: events.message,
    },
    tabs: {
      onUpdated: events.updated, onRemoved: events.removed,
      async get() { if (state.closed) throw new Error("No tab"); return tabInfo(); },
      async update(id, change) {
        assert.equal(id, TAB);
        if (state.closed) throw new Error("No tab");
        if (change.url) { state.visited.push(change.url); events.updated.emit(TAB, { status: "loading" }, tabInfo()); }
        if (change.active) state.shown++;
        return tabInfo();
      },
    },
    windows: { async update() {} },
    action: { onClicked: events.clicked, async setBadgeText() {} },
    scripting: {
      async executeScript({ files, func, args }) {
        const page = state.page;
        if (!visibleUrl()) throw new Error("Cannot access this page");
        if (files && state.failures > 0) { state.failures--; throw new Error("Renderer unavailable"); }
        if (state.gate) await state.gate;
        if (page !== state.page) throw new Error("Frame was removed");
        if (files) { runInContext(player, page.context); return [{ result: null }]; }
        page.context.__args = plain(args);
        const result = runInContext("(" + func + ")(...__args)", page.context);
        return [{ result: plain(result) ?? null }];
      },
    },
  };
  const schedule = repeat => (fn, delay) => {
    const id = ++state.serial;
    state.timers.set(id, { fn, delay, repeat, at: state.now + delay });
    return id;
  };
  const cancel = id => state.timers.delete(id);
  runInNewContext(service, {
    chrome, WebSocket: FakeSocket, URL, Date: { now: () => state.now },
    setInterval: schedule(true), setTimeout: schedule(false), clearInterval: cancel, clearTimeout: cancel,
  });

  const b = {
    state, events,
    get socket() { return state.sockets.at(-1); },
    // The page's own short timers run in order between the worker's samples.
    async seconds(n) {
      for (const end = state.now + n * 1000; ;) {
        const due = [...state.timers].filter(([, t]) => t.at <= end).sort(([a, x], [b, y]) => x.at - y.at || a - b)[0];
        if (!due) { state.now = end; return; }
        const [id, t] = due;
        state.now = t.at;
        if (t.repeat) t.at += t.delay; else state.timers.delete(id);
        t.fn();
        await flush();
      }
    },
    // A committed navigation in the order Chrome normally reports it.
    async load(url, setup) {
      state.page.timers.forEach(cancel); // They end with their document.
      const page = state.page = documentFor(url);
      Object.assign(page.context, {
        performance: { now: () => state.now }, Date: { now: () => state.now }, clearTimeout: cancel,
        setTimeout: (fn, delay) => { const id = schedule(false)(fn, delay); page.timers.add(id); return id; },
      });
      setup?.(page);
      events.updated.emit(TAB, { status: "loading" }, tabInfo());
      if (visibleUrl()) events.message.emit({ type: "document" },
        { id: chrome.runtime.id, tab: { id: TAB }, frameId: 0, url }, () => {});
      await flush();
      events.updated.emit(TAB, { status: "complete" }, tabInfo());
      await flush();
      return page;
    },
    approve(sender = {}, message = {}) {
      const replies = [];
      events.message.emit({ type: "approved", port: PORT, token: TOKEN, ...message },
        { id: chrome.runtime.id, tab: { id: TAB }, frameId: 0, url: EXTENSION + "pair.html#x", ...sender },
        value => replies.push(plain(value)));
      return replies;
    },
    async command(value) { b.socket.onmessage({ data: JSON.stringify(value) }); await flush(); },
    async connect() {
      const replies = b.approve();
      b.socket.open();
      await flush();
      assert.deepEqual(replies, [{ ok: true }]);
      await b.load(LOGIN);
    },
    snapshots: () => b.socket.received.filter(m => m.Snapshot).map(m => m.Snapshot),
    focused: () => b.socket.received.filter(m => m === "Focus").length,
    tracks: () => state.visited.filter(url => url.includes("/track/")),
  };
  return b;
}

const user = id => page => { page.context.USER = { USER_ID: id }; };
const songPage = (id, account = 42) => page => {
  user(account)(page);
  const target = { closest: () => null, getAttribute: () => null, click() { page.clicks++; } };
  page.elements.set('main,[role="main"],.page-content', { querySelectorAll: () => [{ closest: () => target }] });
};
async function signedIn() {
  const b = browser();
  await b.connect();
  await b.load(HOME, user(42));
  await b.seconds(3);
  assert.equal(b.focused(), 1);
  return b;
}

test("a loopback page can only ask; just our pairing page can connect", async () => {
  const b = browser();
  const replies = [];
  const ask = (url, token = TOKEN, frameId = 0) => b.events.external.emit({ type: "connect", token },
    { url, tab: { id: TAB }, frameId }, value => replies.push(plain(value)));
  const good = "http://127.0.0.1:" + PORT + "/riff/connect";
  for (const url of ["http://localhost:43210/riff/connect", "https://127.0.0.1:43210/riff/connect",
    "http://127.0.0.1/riff/connect", good + "?a=1", good + "/other", "not a url"]) ask(url);
  ask(good, "short");
  ask(good, TOKEN, 1);
  assert.deepEqual(replies, []);
  ask(good);
  await flush();
  assert.deepEqual(replies, [{ accepted: true }]);
  assert.deepEqual(b.state.visited, [EXTENSION + "pair.html#" + PORT + "/" + TOKEN]);
  assert.equal(b.state.sockets.length, 0);

  b.approve({ url: HOME });
  b.approve({ url: EXTENSION + "other.html" });
  b.approve({ frameId: 1 });
  b.approve({ id: "someone-else" });
  b.approve({}, { port: 80 });
  b.approve({}, { token: "x" });
  assert.equal(b.state.sockets.length, 0);
  b.approve();
  assert.equal(b.socket.url, "ws://127.0.0.1:" + PORT + "/riff/socket/" + TOKEN);
});

for (const existing of [false,true]) test("pairing needs one trusted click, existing session: " + existing, async () => {
  const sent = [];
  const control = () => ({ addEventListener(name, fn) { this.click = fn; } });
  const nodes = {
    "#confirm": control(), "#existing": control(), "#message": {},
  };
  let address = "";
  runInNewContext(pair, {
    location: { hash: "#" + PORT + "/" + TOKEN }, history: { replaceState: (a, b, url) => { address = url; } },
    document: { querySelector: selector => nodes[selector] },
    chrome: { runtime: { async sendMessage(m) { sent.push(plain(m)); return { ok: false }; } } },
  });
  assert.equal(address, "pair.html");
  const choice = nodes[existing ? "#existing" : "#confirm"];
  await choice.click({ isTrusted: false });
  assert.deepEqual(sent, []);
  await choice.click({ isTrusted: true });
  await nodes[existing ? "#confirm" : "#existing"].click({ isTrusted:true });
  assert.deepEqual(sent, [{ type: "approved", port: PORT, token: TOKEN, existing }]);
  assert.equal(nodes["#confirm"].hidden, true);
  assert.equal(nodes["#existing"].hidden, true);
});

test("existing session opens only the approved home tab and waits for a stable profile", async () => {
  const b = browser();
  b.approve({}, {existing:true});
  b.socket.open();
  await flush();
  assert.deepEqual(b.state.visited, [HOME]);
  await b.load(HOME, page => { page.context.dataLayer = [{deezer_user_id:53}]; });
  await b.seconds(3);
  assert.equal(b.focused(),1);
  assert.equal(b.snapshots().at(-1).profile_id,53);
  await b.command("CheckLogin");
  assert.deepEqual(b.state.visited,[HOME]);
  assert.equal(b.state.shown,0);
});

test("CheckLogin can recover a separate window without redirecting the Family chooser", async () => {
  const b = browser();
  await b.connect();
  await b.command("CheckLogin");
  assert.deepEqual(b.state.visited,[LOGIN,HOME]);
  assert.equal(b.state.shown,1);
  const page = await b.load(HOME, p => {
    p.context.dataLayer = [{deezer_user_id:20}];
    p.elements.set(CHOOSER,{});
  });
  await b.command("CheckLogin");
  await b.seconds(4);
  assert.equal(b.state.shown,2);
  assert.deepEqual(b.state.visited,[LOGIN,HOME]);
  assert.equal(b.focused(),0);
  page.context.dataLayer.push({deezer_user_id:"21"});
  page.elements.delete(CHOOSER);
  await b.command("CheckLogin");
  await b.seconds(4);
  assert.equal(b.focused(),1);
  assert.equal(b.snapshots().at(-1).profile_id,21);
  assert.ok(b.snapshots().every(s => !s.profile_id || s.profile_id === 21));
});

test("CheckLogin refreshes a guest page but drops a check from a stale document", async () => {
  const b = browser();
  await b.connect();
  await b.load(HOME,p=>p.elements.set(LOGIN_LINK,{}));
  await b.command("CheckLogin");
  assert.deepEqual(b.state.visited,[LOGIN,HOME]);
  await b.load(HOME,p=>p.elements.set(LOGIN_LINK,{}));
  let release;
  b.state.gate = new Promise(resolve=>{ release=resolve; });
  await b.command("CheckLogin");
  b.state.gate = null;
  await b.load(HOME,user(17));
  release();
  await b.seconds(4);
  assert.deepEqual(b.state.visited,[LOGIN,HOME]);
  assert.equal(b.focused(),1);
  assert.equal(b.snapshots().at(-1).profile_id,17);
});

test("a renderer swap after the load event is retried and a permanent failure is bounded", async () => {
  const b = browser();
  await b.connect();
  b.state.failures = 3;
  await b.load(HOME,user(61));
  await b.seconds(10);
  assert.equal(b.snapshots().at(-1).profile_id,61);
  await b.load(LOGIN);
  b.state.failures = 10;
  await b.load(HOME,user(62));
  await b.seconds(45);
  assert.equal(b.state.failures,6);
  assert.equal(b.focused(),1);
  b.state.failures = 0;
  await b.command("CheckLogin");
  await b.seconds(3);
  assert.equal(b.snapshots().at(-1).profile_id,62);
  assert.equal(b.focused(),2);
});

test("returns to Riff once, after the sign-in is stable and already reported", async () => {
  const b = browser();
  await b.connect();
  assert.deepEqual(b.state.visited, [LOGIN]);
  await b.seconds(60);
  assert.deepEqual(b.socket.received, ["Heartbeat", "Heartbeat", "Heartbeat", "Heartbeat"]);

  await b.load(HOME, user(42));
  await b.seconds(1);
  assert.equal(b.focused(), 0);
  assert.ok(b.snapshots().length > 0);
  assert.ok(b.snapshots().every(s => !("signed_in" in s) && !("profile_id" in s)));

  await b.seconds(2);
  assert.equal(b.focused(), 1);
  const before = b.socket.received[b.socket.received.indexOf("Focus") - 1];
  assert.equal(before.Snapshot.signed_in, true);
  assert.equal(before.Snapshot.profile_id, 42);

  await b.seconds(120);
  await b.load(HOME, user(42));
  await b.seconds(5);
  assert.equal(b.focused(), 1);
});

test("a signed-out page and quick redirects never return to Riff", async () => {
  const b = browser();
  await b.connect();
  await b.load(HOME, page => page.elements.set(LOGIN_LINK, {}));
  await b.seconds(5);
  assert.equal(b.snapshots().at(-1).signed_in, false);
  for (let i = 0; i < 6; i++) {
    await b.load(HOME, user(42));
    await b.seconds(1);
  }
  await b.load(LOGIN);
  await b.seconds(10);
  assert.equal(b.focused(), 0);
});

test("Family: waits for the chosen profile and reports only that one", async () => {
  const b = browser();
  await b.connect();
  const page = await b.load(HOME, page => { user(42)(page); page.elements.set(CHOOSER, {}); });
  await b.seconds(30);
  assert.equal(b.focused(), 0);
  // The chooser closes a moment before Deezer switches the account.
  page.elements.delete(CHOOSER);
  await b.seconds(1);
  user(77)(page);
  await b.seconds(2);
  assert.equal(b.focused(), 0);
  await b.seconds(1);
  assert.equal(b.focused(), 1);
  assert.deepEqual([...new Set(b.snapshots().map(s => s.profile_id))], [undefined, 77]);
});

test("changing the profile later updates it without stealing focus", async () => {
  const b = await signedIn();
  b.state.page.elements.set(CHOOSER, {});
  await b.seconds(5);
  assert.equal("signed_in" in b.snapshots().at(-1), false);
  b.state.page.elements.delete(CHOOSER);
  user(77)(b.state.page);
  await b.seconds(3);
  assert.equal(b.snapshots().at(-1).profile_id, 77);
  assert.equal(b.focused(), 1);
});

test("a song requested during sign-in or profile choice does not interrupt it", async () => {
  const b = browser();
  await b.connect();
  await b.command({ Track: 7 });
  assert.deepEqual(b.tracks(), []);
  const page = await b.load(HOME, page => { user(42)(page); page.elements.set(CHOOSER, {}); });
  await b.seconds(5);
  assert.deepEqual(b.tracks(), []);
  page.elements.delete(CHOOSER);
  await b.seconds(3);
  assert.deepEqual(b.tracks(), ["https://www.deezer.com/en/track/7"]);
  assert.equal(b.focused(), 1);
  const song = await b.load("https://www.deezer.com/en/track/7", songPage(7));
  await b.seconds(5);
  assert.equal(song.clicks, 1);
});

test("an old song request expires instead of starting after a slow sign-in", async () => {
  const b = browser();
  await b.connect();
  await b.command({ Track: 7 });
  await b.seconds(20);
  await b.load(HOME, user(42));
  await b.seconds(10);
  assert.equal(b.focused(), 1);
  assert.deepEqual(b.tracks(), []);
});

test("pause cancels a held song even before the user finishes sign-in", async () => {
  const b = browser();
  await b.connect();
  await b.command({ Track: 7 });
  await b.command({ Control: "pause" });
  await b.load(HOME, user(42));
  await b.seconds(5);
  assert.equal(b.focused(), 1);
  assert.deepEqual(b.tracks(), []);
});

test("pause during navigation stops the extension from starting the new page", async () => {
  const b = await signedIn();
  await b.command({ Track: 7 });
  await b.command({ Control: "pause" });
  const page = await b.load("https://www.deezer.com/en/track/7", songPage(7));
  await b.seconds(5);
  assert.equal(page.clicks, 0);
  await b.command({ Track: 8 });
  const next = await b.load("https://www.deezer.com/en/track/8", songPage(8));
  await b.seconds(5);
  assert.equal(next.clicks, 1);
});

test("a signed-in tab opens songs at once and the newest request wins", async () => {
  const b = await signedIn();
  await b.command({ Track: 7 });
  await b.command({ Track: 8 });
  assert.deepEqual(b.tracks(), ["https://www.deezer.com/en/track/7", "https://www.deezer.com/en/track/8"]);
  const late = await b.load("https://www.deezer.com/en/track/7", songPage(7));
  const page = await b.load("https://www.deezer.com/en/track/8", songPage(8));
  await b.seconds(3);
  assert.equal(late.clicks, 0);
  assert.equal(page.clicks, 1);
});

test("a song request does not pull the tab away from the sign-in site", async () => {
  const b = await signedIn();
  await b.load(LOGIN);
  await b.command({ Track: 7 });
  await b.seconds(2);
  assert.deepEqual(b.tracks(), []);
});

test("a login button flash is ignored; a real sign-out arms one more return", async () => {
  const b = await signedIn();
  const page = b.state.page;
  page.context.USER = undefined;
  page.elements.set(LOGIN_LINK, {});
  await b.seconds(1);
  page.elements.delete(LOGIN_LINK);
  user(42)(page);
  await b.seconds(5);
  assert.equal(b.snapshots().some(s => s.signed_in === false), false);
  assert.equal(b.focused(), 1);

  page.context.USER = undefined;
  page.elements.set(LOGIN_LINK, {});
  await b.seconds(4);
  assert.equal(b.snapshots().at(-1).signed_in, false);
  await b.load(HOME, user(42));
  await b.seconds(3);
  assert.equal(b.focused(), 2);
});

test("the Login command starts a new handoff", async () => {
  const b = await signedIn();
  await b.command("Login");
  assert.equal(b.state.visited.at(-1), LOGIN);
  await b.load(LOGIN);
  await b.seconds(5);
  assert.equal(b.focused(), 1);
  await b.load(HOME, user(42));
  await b.seconds(3);
  assert.equal(b.focused(), 2);
});

test("a document replaced during injection is prepared again", async () => {
  const b = browser();
  await b.connect();
  let release;
  b.state.gate = new Promise(resolve => { release = resolve; });
  await b.load(HOME, user(41));
  await b.load(HOME, user(42));
  assert.deepEqual(b.snapshots(), []);
  b.state.gate = null;
  release();
  await flush();
  await b.seconds(3);
  assert.equal(b.focused(), 1);
  assert.equal(b.snapshots().at(-1).profile_id, 42);
});

test("an answer from the previous document is discarded", async () => {
  const b = await signedIn();
  const count = b.snapshots().length;
  let release;
  b.state.gate = new Promise(resolve => { release = resolve; });
  await b.seconds(1);
  b.events.updated.emit(TAB, { status: "loading" }, {});
  b.state.gate = null;
  release();
  await flush();
  assert.equal(b.snapshots().length, count);
});

test("committed sign-out clears the account and returns once on a new login", async () => {
  const b = await signedIn();
  await b.load(LOGIN);
  assert.deepEqual(b.snapshots().at(-1),{signed_in:false});
  await b.seconds(4);
  assert.equal(b.focused(),1);
  await b.load(HOME,user(77));
  await b.seconds(3);
  assert.equal(b.snapshots().at(-1).profile_id,77);
  assert.equal(b.focused(),2);
});

test("an expired pairing fails cleanly and keeps the working link", async () => {
  const b = await signedIn();
  const first = b.socket;
  const refused = b.approve();
  b.socket.onerror();
  await flush();
  assert.deepEqual(refused, [{ ok: false }]);
  const silent = b.approve();
  await b.seconds(10);
  assert.deepEqual(silent, [{ ok: false }]);
  assert.equal(first.readyState, 1);
  const next = b.approve();
  b.socket.open();
  await flush();
  assert.deepEqual(next, [{ ok: true }]);
  assert.equal(first.readyState, 3);
  assert.equal(b.socket.readyState, 1);
});

test("closing the tab or quitting ends the link and its timers", async () => {
  for (const end of [b => b.events.removed.emit(TAB), b => b.command("Quit"), b => b.socket.close()]) {
    const b = await signedIn();
    await end(b);
    await flush();
    const count = b.socket.received.length;
    assert.equal(b.socket.readyState, 3);
    assert.equal(b.state.timers.size, 0);
    await b.load(HOME, user(42));
    await b.seconds(20);
    assert.equal(b.socket.received.length, count);
  }
});

test("a tab closed right after approval ends the link", async () => {
  const b = browser();
  b.approve();
  b.state.closed = true;
  b.socket.open();
  await flush();
  assert.equal(b.socket.readyState, 3);
  assert.equal(b.state.timers.size, 0);
});

test("snapshots carry only fields the native protocol accepts", async () => {
  const b = await signedIn();
  const lib = read("crates/riff-protocol/src/lib.rs");
  const struct = lib.match(/pub struct Playback \{([^}]*)\}/)[1];
  const fields = new Set([...struct.matchAll(/pub (\w+):/g)].map(m => m[1]));
  for (const snapshot of b.snapshots())
    for (const key of Object.keys(snapshot)) assert.ok(fields.has(key), key);
});

test("the browser waits for the user's FLAC rule and every theme name reaches the page", async () => {
  const b = await signedIn();
  await b.command({ Economy: true });
  assert.equal(b.state.page.context.__args[2], "observe");
  await b.command({ Quality:"strict" });
  assert.equal(b.state.page.context.__args[2], "strict");
  for (const theme of ["graphite", "covers", "spotify"]) {
    await b.command({ Theme: theme });
    assert.equal(b.state.page.context.__args[3], theme);
  }
  await b.command({ Theme: "other" });
  assert.equal(b.state.page.context.__args[3], "spotify");
});

test("the toolbar icon returns only from the linked, ready tab", async () => {
  const b = browser();
  await b.connect();
  b.events.clicked.emit({ id: TAB });
  assert.equal(b.focused(), 0);
  await b.load(HOME, user(42));
  await b.seconds(3);
  b.events.clicked.emit({ id: TAB + 1 });
  assert.equal(b.focused(), 1);
  b.events.clicked.emit({ id: TAB });
  assert.equal(b.focused(), 2);
});

test("same-document loading events do not restart the sign-in timer", async () => {
  const b = browser();
  await b.connect();
  await b.load(HOME, user(42));
  for (let i=0; i<4; i++) {
    b.events.updated.emit(TAB, {status:"loading"}, {url: HOME+"?view="+i});
    await b.seconds(1);
  }
  assert.equal(b.focused(), 1);
  assert.equal(b.snapshots().at(-1).profile_id, 42);
});

test("a closing Family switcher cannot confirm the old ID or release a pending song", async () => {
  const b = await signedIn();
  const page = b.state.page;
  page.elements.set(CHOOSER, {});
  await b.seconds(1);
  page.elements.delete(CHOOSER);
  await b.seconds(1);
  await b.command({Track: 7});
  assert.equal("profile_id" in b.snapshots().at(-1), false);
  assert.deepEqual(b.tracks(), []);
  user(77)(page);
  await b.seconds(2);
  assert.deepEqual(b.tracks(), []);
  await b.seconds(1);
  assert.equal(b.snapshots().at(-1).profile_id, 77);
  assert.deepEqual(b.tracks(), ["https://www.deezer.com/en/track/7"]);
  assert.equal(b.focused(), 1);
});

test("a switch to an account without a visible ID clears the previous profile", async () => {
  const b = await signedIn();
  const page = b.state.page;
  page.context.USER = undefined;
  page.elements.set('[data-testid="user-menu"],[data-testid="profile-button"],.sidebar-user .avatar', {});
  await b.seconds(4);
  const last = b.snapshots().at(-1);
  assert.equal(last.signed_in, true);
  assert.equal("profile_id" in last, false);
  assert.equal(b.focused(), 1);
});

test("the connection page handles old workers and disabled browser storage", async () => {
  const b = browser();
  const url = "http://127.0.0.1:" + PORT + "/riff/connect";
  const controls = { "#setup": {hidden: true}, "#heading": {}, "#message": {}, "#retry": {}, "#extensions": {} };
  const runtime = {sendMessage: (_id, _message, reply) => reply(undefined)};
  let visibleLocation;
  runInNewContext(read("browser/connect.js"), {
    chrome: {runtime}, navigator: {userAgent:"Edg/125"}, document: {querySelector: name => controls[name]},
    location: {hash: "#" + TOKEN}, history: {replaceState(_a, _b, path) { visibleLocation = path; }},
    get sessionStorage() { throw new Error("storage disabled"); },
  });
  assert.equal(visibleLocation, "/riff/connect");
  assert.equal(controls["#setup"].hidden, false);
  assert.equal(controls["#extensions"].textContent, "edge://extensions");
  runtime.sendMessage = (_id, message, reply) => {
    assert.equal(message.type, "connect-v4");
    b.events.external.emit(message, {url, tab:{id:TAB}, frameId:0}, reply);
  };
  controls["#retry"].onclick();
  await flush();
  assert.equal(controls["#setup"].hidden, true);
  assert.deepEqual(b.state.visited, [EXTENSION + "pair.html#" + PORT + "/" + TOKEN]);
  assert.equal(b.state.sockets.length, 0);
});

// One Audio message as the native side serialises it. 2472554644 is the title
// key of "Second", the same value as in the native tests.
const PLAN = {
  quality: "service", quality_request: 0, current: 7, next: 8, album: 5, title_key: 2472554644,
  fade_ms: 0, intro_ms: 0, start_volume: 40,
};
const audio = (overrides = {}) => ({ Audio: { ...PLAN, ...overrides } });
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

async function playingAlbum(overrides) {
  const b = await signedIn();
  await b.command(audio(overrides));
  await b.command({ Track: 7 });
  const page = await b.load(ALBUM, albumPage());
  // A song may start only after a pending quality choice is settled.
  await b.seconds(4);
  const last = () => b.snapshots().at(-1);
  assert.deepEqual([last().track_id, last().state], [7, "playing"]);
  return { b, page, site: page.site, last };
}

test("the Audio plan used here has exactly the native fields", () => {
  const struct = read("crates/riff-protocol/src/lib.rs").match(/pub struct AudioOptions \{([^}]*)\}/)[1];
  assert.deepEqual([...struct.matchAll(/pub (\w+):/g)].map(m => m[1]).sort(), Object.keys(PLAN).sort());
});

test("a planned song opens its official album and plays exactly its own row", async () => {
  const { b, site, page, last } = await playingAlbum();
  assert.equal(b.state.visited.at(-1), ALBUM);
  await b.seconds(5);
  assert.deepEqual([site.clicked, page.opened, b.tracks()], [[7], [], []]);
  assert.equal(last().volume, 40);

  // The album belongs to song 7 only. Any other request uses its own page.
  await b.command({ Track: 9 });
  assert.equal(b.state.visited.at(-1), "https://www.deezer.com/en/track/9");
  await b.command(audio({ album: 0, title_key: null }));
  await b.command({ Track: 7 });
  assert.equal(b.state.visited.at(-1), "https://www.deezer.com/en/track/7");
});

test("an album row with another title is not played and falls back to the song page", async () => {
  const b = await signedIn();
  await b.command(audio({ title_key: PLAN.title_key + 1 }));
  await b.command({ Track: 7 });
  const page = await b.load(ALBUM, albumPage());
  await b.seconds(2);
  assert.deepEqual([page.site.clicked, page.opened], [[], []]);
  await b.seconds(1);
  assert.deepEqual([page.site.clicked, page.opened], [[], ["https://www.deezer.com/en/track/7"]]);
});

test("reselecting a preference explicitly in Riff applies it again to the existing tab", async () => {
  const { b, site, last } = await playingAlbum({quality:"flac",quality_request:1});
  assert.deepEqual(site.picks,["flac"]);
  site.checked = "standard";
  await b.command(audio({quality:"flac",quality_request:1, next:9}));
  await b.seconds(3);
  assert.deepEqual(site.picks,["flac"]);
  await b.command(audio({quality:"flac",quality_request:2, next:9}));
  await b.seconds(4);
  assert.deepEqual(site.picks,["flac","flac"]);
  assert.equal(last().quality_status,"matched");
});

test("changing the preferred quality during a pause selects it once and stays paused", async () => {
  const { b, site, last } = await playingAlbum();
  assert.deepEqual([last().preferred, last().quality_status, site.opens], ["service", "idle", 0]);
  await b.command({ Control: "pause" });
  const plays = site.audio.plays, picks = [];
  for (const quality of ["flac", "high"]) {
    await b.command(audio({ quality, start_volume: null }));
    await b.seconds(5);
    picks.push(quality);
    assert.deepEqual([last().preferred, last().quality_status, last().state], [quality, "matched", "paused"]);
    assert.deepEqual(site.picks, picks);
  }
  // Giving the choice back to the service leaves the site's setting alone.
  await b.command(audio({ start_volume: null }));
  await b.seconds(5);
  assert.deepEqual([last().preferred, last().quality_status], ["service", "idle"]);
  assert.deepEqual([site.picks, site.checked, site.opens], [picks, "high", 2]);
  assert.deepEqual([site.audio.plays, site.audio.paused, site.clicked], [plays, true, [7]]);
});

for (const chooser of [true, false]) {
  test(`a preference changed while switching profiles ${chooser ? "with" : "without"} a chooser waits for the new one`, async () => {
    const { b, page, site, last } = await playingAlbum({ quality: "flac" });
    await b.command({ Control: "pause" });
    await b.seconds(5);
    assert.deepEqual([last().profile_id, last().quality_status, site.picks], [42, "matched", ["flac"]]);
    if (chooser) {
      page.elements.set(CHOOSER, {});
      await b.seconds(2);
    } else user(77)(page);
    await b.command(audio({ quality: "high", start_volume: null }));
    if (chooser) {
      await b.seconds(5);
      page.elements.delete(CHOOSER);
      user(77)(page);
    }
    site.checked = "standard"; // Every profile has a setting of its own.
    await b.seconds(2);
    assert.equal("profile_id" in last(), false);
    assert.deepEqual([site.picks, site.opens], [["flac"], 1]);
    await b.seconds(6);
    assert.deepEqual([last().profile_id, last().preferred, last().quality_status], [77, "high", "matched"]);
    assert.deepEqual([site.picks, site.opens], [["flac", "high"], 2]);
    assert.deepEqual([site.audio.paused, site.clicked], [true, [7]]);
  });
}

test("malformed numbers in a plan become neutral values before they reach the page", async () => {
  const neutral = { quality_request: 0, current: 0, next: 0, album: 0, title_key: null, fade_ms: 0, intro_ms: 0, start_volume: null };
  // 1e999 is valid JSON that parses to Infinity.
  const bad = ['"7"', "-1", "1.5", "9007199254740992", "1e999", "true", "null", "[7]", "{}", '"../track/9"'];
  const large = { quality_request: "4294967296", title_key: "4294967296", fade_ms: "6001", intro_ms: "6001", start_volume: "101" };
  const b = await signedIn();
  const received = () => b.state.page.context.__args[4];
  for (const key of Object.keys(neutral)) {
    for (const value of key in large ? [...bad, large[key]] : bad) {
      b.socket.onmessage({ data: JSON.stringify(audio({ [key]: "@" })).replace('"@"', value) });
      await flush();
      assert.deepEqual(received(), { ...PLAN, [key]: neutral[key], profile: 42 }, `${key}: ${value}`);
    }
  }
  // Without a known quality it is not a plan, and the previous one stays.
  await b.command(audio());
  for (const quality of ["best", null, 3, ["flac"], undefined]) await b.command(audio({ quality, current: 99 }));
  for (const value of [null, 7, "flac", []]) await b.command({ Audio: value });
  assert.deepEqual(received(), { ...PLAN, profile: 42 });
});

test("a plan with malformed numbers still plays the requested song and prepares nothing", async () => {
  const b = await signedIn();
  await b.command(audio({ album: "5", next: -8, title_key: 1.5, fade_ms: 1e9, intro_ms: "x", start_volume: 400 }));
  await b.command({ Track: 7 });
  assert.equal(b.state.visited.at(-1), "https://www.deezer.com/en/track/7");
  const page = await b.load("https://www.deezer.com/en/track/7", page => {
    albumPage()(page);
    const target = {
      closest: () => null, getAttribute: () => null, click() { page.clicks++; page.site.start(7, 8); },
    };
    page.elements.set(MAIN, { querySelectorAll: () => [{ closest: () => target }] });
  });
  await b.seconds(3);
  const last = () => b.snapshots().at(-1);
  assert.deepEqual([page.clicks, last().track_id, last().state, last().volume], [1, 7, "playing", 90]);
  page.site.finish();
  page.site.start(8);
  await b.seconds(1);
  assert.deepEqual([last().ended, "handoff_from" in last(), page.site.audio.paused], [true, false, true]);
});

test("a prepared next song is reported as one handoff without a new request", async () => {
  const { b, page, site, last } = await playingAlbum();
  await b.command({ Quality: "strict" });
  await b.seconds(1);
  assert.equal("handoff_from" in last(), false);
  const visited = b.state.visited.length, before = b.snapshots().length;
  site.finish();
  await b.seconds(1); // The gap between two prepared songs is not an end.
  assert.deepEqual([last().track_id, last().ended], [7, false]);
  site.start(8);
  await b.seconds(1);
  assert.deepEqual([last().track_id, last().handoff_from, last().state, last().format, last().volume],
    [8, 7, "playing", "flac", 40]);
  // The host answers with the plan of the song that is playing now.
  await b.command(audio({ current: 8, next: 0, album: 0, title_key: null, start_volume: null }));
  await b.seconds(2);
  assert.deepEqual([last().track_id, "handoff_from" in last(), last().state], [8, false, "playing"]);
  assert.ok(b.snapshots().slice(before).every(s => s.ended === false));
  assert.deepEqual([b.state.visited.length, site.clicked, page.opened], [visited, [7], []]);
});

test("a prepared song that never starts, or another one, is an ordinary end", async () => {
  for (const other of [null, 17]) {
    const { b, site } = await playingAlbum();
    const before = b.snapshots().length;
    site.finish();
    if (other) site.start(other);
    assert.equal(site.audio.paused, true);
    await b.seconds(3);
    site.start(8); // Too late: the host's own queue decides now.
    assert.equal(site.audio.paused, true);
    await b.seconds(1);
    const seen = b.snapshots().slice(before);
    assert.ok(seen.some(s => s.ended));
    assert.ok(seen.every(s => !("handoff_from" in s)));
    assert.deepEqual(site.clicked, [7]);
  }
});

test("the same returning profile keeps its confirmed quality and the active fade", async () => {
  const { b, page, site, last } = await playingAlbum({quality:"flac",fade_ms:2000});
  await b.seconds(4);
  site.audio.currentTime = 99;
  await b.seconds(1);
  const fading = site.audio.volume;
  assert.ok(fading > .27 && fading < .30);
  const old = page.context.USER;
  page.context.USER = undefined;
  await b.seconds(1);
  assert.equal(site.audio.volume,fading);
  page.context.USER = old;
  await b.seconds(6);
  assert.deepEqual([last().profile_id, last().quality_status, site.opens, site.picks], [42,"matched",1,["flac"]]);
});

test("a brief account rerender keeps the prepared pair for that profile only", async () => {
  for (const id of [42, 77]) {
    const { b, page, site, last } = await playingAlbum();
    site.finish();
    page.context.USER = undefined;
    await b.seconds(1);
    assert.equal(last().ended,false);
    user(id)(page);
    site.start(8);
    assert.equal(site.audio.paused,id !== 42);
    await b.seconds(4);
    assert.equal(last().profile_id,id);
    assert.equal(last().handoff_from,id === 42 ? 7 : undefined);
  }
});
