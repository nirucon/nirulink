// NIRULINK: hands this browser's windows and tabs to `nirux handoff`.
//
// It talks only to the local native host, nirulink-browser, which the
// browser starts. It has no host permissions, loads no remote code, never
// reads page content, cookies, history or form data, and never reports a
// private (incognito) window: the manifest keeps it out of them, and both
// this file and the host drop any window marked incognito.
//
// The host asks:  {id, op: "dump"}            -> {id, ok, windows: [...]}
//                 {id, op: "restore", windows, adopt_first}
//                                                -> {id, ok, opened, tabs}
//                 {id, op: "pins_apply", apply}  -> {id, ok, opened, closed}
//                 {id, op: "pins_report"}        -> {id, ok}
// and it tells:   {op: "pins", report}  whenever a pinned tab changes
//
// Pinned tabs: the host passes each report on to nirulink serve, which
// keeps the pinned tabs of all paired machines the same and answers with
// pins_apply: which tab is which page, what to open (pinned, in the
// background, in the first normal window) and what to close. Only normal
// windows count: never private windows, never web-app (--app) windows.
"use strict";

const HOST = "net.nirucon.nirulink";
let port = null;
let failures = 0;

function connect() {
  if (port) return;
  let p;
  try {
    p = chrome.runtime.connectNative(HOST);
  } catch (e) {
    return;
  }
  port = p;
  p.onMessage.addListener((msg) => {
    failures = 0;
    handle(p, msg);
  });
  p.onDisconnect.addListener(() => {
    void chrome.runtime.lastError;
    if (port === p) port = null;
    // The host is not installed, or it ended: a few more tries, then wait
    // for the next browser start.
    failures += 1;
    if (failures <= 5) setTimeout(connect, 1000 * failures);
  });
  p.postMessage({ op: "hello", version: chrome.runtime.getManifest().version });
  if (pins.initial) pins.settle = Date.now() + 3000;
  schedule(500);
}

async function handle(p, msg) {
  const reply = { id: msg && msg.id };
  try {
    if (msg.op === "dump") {
      reply.windows = await dump();
    } else if (msg.op === "pins_apply") {
      Object.assign(reply, await applyPins((msg && msg.apply) || {}));
    } else if (msg.op === "pins_report") {
      schedule(0);
    } else if (msg.op === "restore") {
      Object.assign(
        reply,
        await restore(Array.isArray(msg.windows) ? msg.windows : [], !!msg.adopt_first),
      );
    } else {
      throw new Error("unknown request " + msg.op);
    }
    reply.ok = true;
  } catch (e) {
    reply.ok = false;
    reply.error = String((e && e.message) || e);
  }
  try {
    p.postMessage(reply);
  } catch (e) {
    // The host went away meanwhile.
  }
}

async function groupInfo(id) {
  // Title, colour and collapsed need the tabGroups permission; without it
  // only the grouping itself is kept.
  if (chrome.tabGroups) {
    try {
      const g = await chrome.tabGroups.get(id);
      return { title: g.title || "", color: g.color || "", collapsed: !!g.collapsed };
    } catch (e) {}
  }
  return {};
}

async function dump() {
  const wins = await chrome.windows.getAll({ populate: true, windowTypes: ["normal"] });
  const out = [];
  for (const w of wins) {
    if (w.incognito) continue;
    const index = new Map();
    const groups = [];
    const tabs = [];
    for (const t of w.tabs || []) {
      let group = null;
      if (typeof t.groupId === "number" && t.groupId >= 0) {
        if (!index.has(t.groupId)) {
          index.set(t.groupId, groups.length);
          groups.push(await groupInfo(t.groupId));
        }
        group = index.get(t.groupId);
      }
      tabs.push({
        // A tab that is still loading has its destination in pendingUrl.
        url: t.pendingUrl || t.url || "",
        title: t.title || "",
        pinned: !!t.pinned,
        active: !!t.active,
        group,
      });
    }
    const active = tabs.find((t) => t.active);
    out.push({
      incognito: false,
      state: w.state || "normal",
      focused: !!w.focused,
      bounds:
        typeof w.left === "number"
          ? { x: w.left, y: w.top, w: w.width, h: w.height }
          : null,
      title: active ? active.title : "",
      tabs,
      groups,
    });
  }
  return out;
}

function same(a, b) {
  try {
    return new URL(a).href === new URL(b).href;
  } catch (e) {
    return a === b;
  }
}

// The window the browser was started with: its last tabs are the wanted
// addresses, in order (Helium shows its pinned tabs in every window, in
// front). It may take a moment to appear. Returns the window and its tabs
// that are ours.
async function findStarted(list) {
  const want = list.map((t) => t.url || "chrome://newtab/");
  for (let tries = 0; tries < 50; tries++) {
    const wins = await chrome.windows.getAll({ populate: true, windowTypes: ["normal"] });
    for (const win of wins) {
      if (win.incognito) continue;
      const tabs = (win.tabs || []).slice(-want.length);
      const have = tabs.map((t) => t.pendingUrl || t.url || "");
      if (have.length === want.length && have.every((u, i) => same(u, want[i]))) {
        return { win, tabs };
      }
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  return null;
}

// Pinned tabs, groups and the active tab of a window whose tabs are open.
async function arrange(win, created, w, list) {
  const n = Math.min(list.length, created.length);
  // Pinned tabs come first in both windows, so pinning in order keeps
  // every tab at its index.
  for (let i = 0; i < n; i++) {
    if (list[i].pinned) await chrome.tabs.update(created[i].id, { pinned: true });
  }
  const byGroup = new Map();
  for (let i = 0; i < n; i++) {
    const g = list[i].group;
    if (Number.isInteger(g) && !list[i].pinned) {
      if (!byGroup.has(g)) byGroup.set(g, []);
      byGroup.get(g).push(created[i].id);
    }
  }
  for (const [g, ids] of byGroup) {
    try {
      const gid = await chrome.tabs.group({ tabIds: ids, createProperties: { windowId: win.id } });
      const info = (Array.isArray(w.groups) && w.groups[g]) || {};
      if (chrome.tabGroups) {
        const props = { collapsed: !!info.collapsed };
        if (info.title) props.title = info.title;
        if (info.color) props.color = info.color;
        await chrome.tabGroups.update(gid, props);
      }
    } catch (e) {}
  }
  const a = list.findIndex((t) => t.active);
  if (a >= 0 && a < n) await chrome.tabs.update(created[a].id, { active: true });
}

// Windows open one after the other, in the order given, so that the window
// manager can place each as it maps. With adoptFirst the first window is
// already open (the browser was started with its addresses).
async function restore(windows, adoptFirst) {
  let opened = 0;
  let count = 0;
  for (let k = 0; k < windows.length; k++) {
    const w = windows[k];
    const list = (Array.isArray(w.tabs) ? w.tabs : []).filter((t) => typeof t.url === "string");
    if (!list.length) continue;
    let win = null;
    let created = null;
    if (k === 0 && adoptFirst) {
      const found = await findStarted(list);
      if (found) ({ win, tabs: created } = found);
    }
    if (!win) {
      const urls = list.map((t) => t.url || "chrome://newtab/");
      const create = { url: urls, focused: !!w.focused };
      if (w.state === "normal" && w.bounds) {
        Object.assign(create, {
          left: w.bounds.x,
          top: w.bounds.y,
          width: w.bounds.w,
          height: w.bounds.h,
        });
      }
      try {
        win = await chrome.windows.create(create);
      } catch (e) {
        // Bounds this screen cannot show.
        win = await chrome.windows.create({ url: urls, focused: !!w.focused });
      }
    }
    opened += 1;
    if (!created) {
      created = win.tabs && win.tabs.length ? win.tabs : await chrome.tabs.query({ windowId: win.id });
    }
    count += created.length;
    await arrange(win, created, w, list);
  }
  return { opened, tabs: count };
}

// ------------------------------------------------------------ pinned tabs
//
// Helium shows every pinned tab in every window, as a tab of its own in
// each: pinning one tab pins a copy in every window, unpinning one unpins
// them all (they stay open as normal tabs), a pinned tab that is closed
// comes straight back, and closing a window unpins its copies before it
// closes them. So: an unpin counts only if the tab is still open after it
// (a window closing is no unpin), only a tab the user pinned can pin a page
// again, and a page unpinned elsewhere is unpinned here before its tabs
// are closed. In other Chromium browsers the same rules hold as well.

const pins = {
  keys: new Map(), // tab id -> the page (key) nirulink serve says it is
  known: new Map(), // tab id -> address, of the pinned tabs last reported
  fresh: new Set(), // tab ids the user pinned, until serve has keyed them
  unpinning: new Map(), // tab id -> {key, url}: unpinned, to be checked
  closing: new Set(), // tab ids being unpinned and closed on serve's word
  removed: [], // {key, url, seq}: unpinned or closed here, not yet answered
  seq: 0,
  applied: 0,
  initial: true,
  timer: null,
  due: 0,
  settle: 0,
};

// Report after `delay` ms; an earlier report already due stays (a burst of
// changes is one report). The first report after the extension started
// waits until the browser has brought its last session back.
function schedule(delay) {
  const due = Math.max(Date.now() + delay, pins.settle);
  if (pins.timer && pins.due <= due) return;
  if (pins.timer) clearTimeout(pins.timer);
  pins.due = due;
  pins.timer = setTimeout(() => {
    pins.timer = null;
    report();
  }, due - Date.now());
}

function address(t) {
  return t.pendingUrl || t.url || "";
}

// The normal windows: no private, web-app or popup windows.
async function normalWindows() {
  const wins = await chrome.windows.getAll({ populate: true, windowTypes: ["normal"] });
  return wins.filter((w) => !w.incognito && w.type === "normal");
}

function removedHere(key, url) {
  pins.removed.push({ key: key || "", url: url || "", seq: 0 });
  if (pins.removed.length > 200) pins.removed.shift();
}

async function report() {
  if (!port) return;
  // Unpins that hold: the tab is still open and no longer pinned.
  for (const [id, r] of pins.unpinning) {
    let t = null;
    try {
      t = await chrome.tabs.get(id);
    } catch (e) {}
    if (t && !t.pinned) removedHere(r.key, r.url);
  }
  pins.unpinning.clear();
  let wins;
  try {
    wins = await normalWindows();
  } catch (e) {
    return;
  }
  const tabs = wins.flatMap((w) => (w.tabs || []).filter((t) => t.pinned));
  pins.known = new Map(tabs.map((t) => [t.id, address(t)]));
  pins.seq += 1;
  for (const r of pins.removed) if (!r.seq) r.seq = pins.seq;
  const msg = {
    op: "pins",
    report: {
      seq: pins.seq,
      initial: pins.initial,
      has_window: wins.length > 0,
      tabs: tabs.map((t) => ({
        tab: t.id,
        url: address(t),
        key: pins.keys.get(t.id) || "",
        fresh: pins.fresh.has(t.id),
      })),
      removed: pins.removed.map((r) => ({ key: r.key, url: r.url })),
    },
  };
  try {
    port.postMessage(msg);
  } catch (e) {}
}

function forget(id) {
  pins.keys.delete(id);
  pins.fresh.delete(id);
  pins.known.delete(id);
}

async function applyPins(a) {
  const seq = typeof a.seq === "number" ? a.seq : 0;
  if (seq < pins.applied) return { opened: 0, closed: 0 };
  pins.applied = seq;
  pins.initial = false;
  pins.removed = pins.removed.filter((r) => !r.seq || r.seq > seq);
  for (const pair of Array.isArray(a.keys) ? a.keys : []) {
    if (Array.isArray(pair) && pins.known.has(pair[0])) {
      pins.keys.set(pair[0], String(pair[1]));
      pins.fresh.delete(pair[0]);
    }
  }
  // Unpinned elsewhere: only tabs that are still pinned (they may have
  // changed meanwhile). All are unpinned first, then closed.
  const close = [];
  for (const id of Array.isArray(a.close) ? a.close : []) {
    try {
      const t = await chrome.tabs.get(id);
      if (t.pinned && !t.incognito) close.push(id);
    } catch (e) {}
  }
  for (const id of close) pins.closing.add(id);
  for (const id of close) {
    try {
      await chrome.tabs.update(id, { pinned: false });
    } catch (e) {}
  }
  let closed = 0;
  for (const id of close) {
    try {
      await chrome.tabs.remove(id);
      closed += 1;
    } catch (e) {
      pins.closing.delete(id);
    }
    forget(id);
  }
  let opened = 0;
  const open = Array.isArray(a.open) ? a.open : [];
  if (open.length) {
    const wins = await normalWindows();
    // Never a second tab for a page that is here already.
    const have = new Set();
    for (const w of wins) {
      for (const t of w.tabs || []) if (t.pinned && pins.keys.has(t.id)) have.add(pins.keys.get(t.id));
    }
    const win = wins[0];
    for (const o of win ? open : []) {
      if (!o || typeof o.url !== "string" || typeof o.key !== "string" || have.has(o.key)) continue;
      try {
        const t = await chrome.tabs.create({
          windowId: win.id,
          url: o.url,
          pinned: true,
          active: false,
        });
        pins.keys.set(t.id, o.key);
        pins.known.set(t.id, o.url);
        have.add(o.key);
        opened += 1;
      } catch (e) {}
    }
  }
  return { opened, closed };
}

chrome.tabs.onCreated.addListener((t) => {
  if (t.pinned) schedule(500);
});
chrome.tabs.onUpdated.addListener((id, info, t) => {
  if (info.pinned === false) {
    if (pins.closing.has(id)) return;
    if (pins.known.has(id) || pins.keys.has(id)) {
      pins.unpinning.set(id, { key: pins.keys.get(id) || "", url: pins.known.get(id) || address(t) });
      forget(id);
      schedule(500);
    }
  } else if (info.pinned === true) {
    pins.fresh.add(id);
    schedule(500);
  } else if (info.url && t.pinned) {
    // Where a pinned tab is now: so it is recognised after a restart.
    schedule(5000);
  }
});
chrome.tabs.onRemoved.addListener((id, info) => {
  if (pins.closing.delete(id)) return;
  if (!pins.known.has(id)) return;
  // A window closing (or the browser quitting) unpins nothing.
  if (!(info && info.isWindowClosing)) removedHere(pins.keys.get(id), pins.known.get(id));
  forget(id);
  schedule(500);
});
chrome.tabs.onReplaced.addListener((added, removed) => {
  for (const m of [pins.keys, pins.known]) {
    if (m.has(removed)) {
      m.set(added, m.get(removed));
      m.delete(removed);
    }
  }
  if (pins.fresh.delete(removed)) pins.fresh.add(added);
  schedule(500);
});
chrome.tabs.onAttached.addListener(() => schedule(500));
chrome.windows.onCreated.addListener(() => schedule(1000));
chrome.windows.onRemoved.addListener(() => schedule(1000));

chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
connect();
