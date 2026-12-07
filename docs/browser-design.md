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
- Helium shows pinned tabs in every window (an unloaded copy in each).
  `sanitize` keeps a pinned address only the first time it appears, so it
  is restored once and Helium shows it everywhere again.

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

## Not done (yet)

- Tab group titles and colours need the `tabGroups` permission (no warning
  is shown for it). Left out to keep the permissions at `tabs` and
  `nativeMessaging`; the grouping itself comes across. Adding it is a
  manifest change only: the code uses `chrome.tabGroups` when present.
- Restored background tabs all load at once (Chromium has no API to create
  an unloaded tab). A later version could discard them after creation.
- Firefox is not covered.
