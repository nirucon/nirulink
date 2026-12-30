# Browser layer: design notes

Phase 4 of the NIRUX handoff design (sections 4.2, 5 and 12 of
`HANDOFF-DESIGN.md`). The README has the user-facing description; these
notes keep the decisions and what was verified.

## Why an extension and a native host

- The browser's own session files (`Current Session`, `Sessions/`) are
  written lazily, are an undocumented format and include history and form
  state. Reading them would send more than tabs and lag behind.
- The remote debugging port (CDP) would expose every page, cookie and
  password to whatever can reach the port. Not acceptable.
- An extension with `tabs` alone sees exactly the addresses and titles,
  pinned, active and group of each tab and the window bounds, and can open
  windows. `nativeMessaging` lets it talk to one local program without any
  network. Nothing else is asked for.

## Process and socket model

- The browser starts the host when the extension calls `connectNative`; the
  host's parent is the browser's main process, whose pid is also the
  `_NET_WM_PID` of every browser window. The socket is named by that pid,
  so `serve` ties windows to sockets without a registry, and two browsers
  (two profiles) get two sockets.
- The host lives exactly as long as the port: end of standard input, or
  SIGTERM/SIGINT/SIGHUP through a signalfd, removes the socket (only if it
  is still its own inode: a reconnecting host takes the path over).
- A Manifest V3 service worker is kept alive by an open native port. The
  extension connects on `runtime.onStartup` and `onInstalled` (an MV3
  worker is not started at browser start without such a listener; verified)
  and retries five times with a growing delay if the host goes away.
- Native messages are a `u32` length in native byte order plus JSON; host
  to browser at most 1 MB, so restore states are fitted below that.

## Source

- `serve` dumps every live socket within 250 ms (the contract's budget is
  150 ms per app, 300 ms in all; measured 12 ms for 30 tabs).
- Matching a browser window to its X window: the same pid, then the X title
  `"<active tab title> - Helium"`, then the order of the rest.
- Private windows: the extension is `incognito: not_allowed`, filters
  `incognito` windows itself, and `sanitize` drops them on both ends. The
  layout layer would still carry a private window's X title; `serve` blanks
  the title of every window of that browser that the extension did not
  report. (Without the extension the layout layer stays as in 0.1.0.)
- Helium shows pinned tabs in every window (a copy in each, see Pinned
  tabs below). `sanitize` keeps a pinned address only the first time it
  appears, so it is restored once and Helium shows it everywhere again.

## Target

- Browser windows leave the layout layer; X windows of a browser that the
  extension did not report are listed as skipped, never relaunched (a
  relaunch would open an unexpected normal window for a private one).
- Placement: one NIRUWM placement per window, by the browser's pid, in the
  order the extension opens them (one after the other), so each maps on its
  workspace and screen at once; no move after map.
- A browser without windows quits (`--no-startup-window` alone ends at once,
  verified), so a browser that is not running is started with the first
  window's addresses, behind the gate, with a placement by its pid (a fresh
  Helium keeps the pid through `/bin/helium`'s `exec`). When its extension
  connects, the restore says `adopt_first`: the extension finds that window
  by its addresses (the last tabs: Helium puts its shared pinned tabs in
  front) and gives it pinned tabs, groups and the active tab.
- If the started process ends at once, it handed its command line to a
  browser that already runs without the extension: there is nothing to
  wait for. If the host manifest is missing, the extension cannot connect:
  nothing to wait for either. Otherwise the wait is at most 10 s, on
  inotify.
- Fallback without the extension: `--new-window` with the addresses,
  placed by class in order.

## Installation, verified with Helium 0.22.6.1 (Chromium 158) on othala

- Helium's user data directory is `~/.config/net.imput.helium`; its binary
  uses Chromium's system paths (`/etc/chromium/policies`,
  `/etc/chromium/native-messaging-hosts`, `/usr/share/chromium/extensions`).
- `NativeMessagingHosts/` under the user data directory: found by the
  browser, also with `--user-data-dir`.
- `External Extensions/<id>.json` with `external_crx` and
  `external_version` under the user data directory: installed at the next
  start, enabled, no prompt, no developer mode; kept over restarts. Chosen
  route: per user, no sudo.
- Policy `ExtensionInstallForcelist` with a `file://` update manifest and a
  local CRX: works too (tested by bind-mounting a policy directory in a
  private user and mount namespace; `/etc` was not changed). Only needed if
  the owner wants an extension that cannot be removed; it needs sudo.
- `--load-extension` still works in Helium (with
  `--disable-features=DisableLoadExtensionCommandLineSwitch`); the tests use
  it for the profile that plays the developer.

## The key

The id `nadfcmhjemdlhmpjdhdboieaamnfggka` comes from the RSA key whose public
half is `key` in `extension/manifest.json`. The private key signs the CRX; it
is not in the repository (release secret `NIRULINK_EXTENSION_KEY`). It is no
security boundary for the owner's machine (installing a CRX for this id
needs the owner's files or root), but a public private key would let anyone
publish an extension with the same id.

## Pinned tabs

The README has the user-facing rules; these are the decisions behind them.

- **Model.** A last-writer-wins map per page (a state-based CRDT): page key
  to pinned or tombstone, stamped with a hybrid logical clock (wall ms,
  counter, random node id). Whole states are exchanged; the merge is
  commutative, associative and idempotent, so any order of meetings between
  machines converges (unit test with three machines and every order). The
  first-pinned stamp (the order) merges by minimum. Tombstones live 30
  days; a machine offline for longer pins its old pages again. A stamp more
  than a day ahead is refused (no convergence for that one entry, but no
  flapping either: both sides keep what they have).
- **Keys.** Compared by a normalised address (scheme and host in lower case,
  no default port, no fragment, no trailing slash on a path, an empty path
  as `/`); opened by the address it was pinned with. The fragment is
  dropped because single-page apps change it all the time and pinned mail
  or chat tabs would otherwise be new pages every minute.
- **Identity of a tab.** The extension keeps, per tab id, the key serve gave
  it; navigating in a pinned tab does not make it another page. After a
  browser restart (new tab ids) a tab is matched by its key, then by the
  last address reported for that page on this machine (reports follow
  navigation in pinned tabs, five seconds late), then, in the first report
  only, by the pinned page of its site it lies below, else the only
  unmatched pinned page of its site.
- **Where the logic lives.** All matching and merging is in Rust
  (`src/pins.rs`, unit tested); the extension only reports tab ids,
  addresses, its keys and what the user unpinned, and carries out opens and
  closes. A second normaliser in JavaScript could disagree and duplicate.
- **Transport.** The browser host passes reports to `serve` on a local
  socket and does not wait; `serve` answers through the host's own socket
  (`pins.apply`), so neither ever waits on the other. Reports carry a
  sequence number; an older one that arrives late is dropped. Peers:
  `Message::Pins` instead of a HELLO on the usual connection, after the
  same `whois` and StableID check; an older peer answers "expected hello"
  and is skipped. Changes go out at once; peers that were offline catch up
  at serve's start, after a wake (serve's timer runs on the boot clock and
  compares it with the monotonic clock to notice sleep), and on the
  five-minute check of who came online. A failed peer that looked online
  is tried again after 30 s.

### Helium's shared pinned tabs (verified with Helium 0.23.4.1)

A probe extension (tabs permission, console log) showed:

- Every normal window has its own copy of every pinned tab, each with its
  own tab id. Pinning a tab in one window creates pinned copies in all the
  others (`onCreated` with `pinned`); a new window gets copies too.
- Unpinning one copy unpins all of them; they stay open as normal tabs.
- Removing a pinned copy (`tabs.remove`) makes Helium create a new pinned
  copy in that window at once. Ctrl+W and a middle click do not close a
  pinned tab; the tab menu has Unpin, "Return to pinned URL" and "Use
  current URL as pinned URL".
- Closing a window first unpins that window's copies (`pinned: false`),
  then removes them with `isWindowClosing`.

Hence: an unpin counts only if the tab is still open, unpinned, when the
report is made (a closing window's copies are gone by then); a page
unpinned elsewhere is first unpinned (which takes every copy along) and
then each of its tabs is closed; a copy the browser made by itself never
pins a page again that was unpinned elsewhere, only a tab the user pinned
(`pinned: true` in `onUpdated`) does. The same rules are right for a
browser that pins per window.

`sanitize` drops repeated pinned addresses, so `nirulink-browser dump`
shows each pinned page once even though every window has a copy.

## Not done (yet)

- Tab group titles and colours need the `tabGroups` permission (no warning
  is shown for it). Left out to keep the permissions at `tabs` and
  `nativeMessaging`; the grouping itself comes across. Adding it is a
  manifest change only: the code uses `chrome.tabGroups` when present.
- Restored background tabs all load at once (Chromium has no API to create
  an unloaded tab). A later version could discard them after creation.
- Firefox is not covered.
