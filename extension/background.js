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
}

async function handle(p, msg) {
  const reply = { id: msg && msg.id };
  try {
    if (msg.op === "dump") {
      reply.windows = await dump();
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

chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
connect();
