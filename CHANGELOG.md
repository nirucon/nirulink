# Changelog

## 0.2.0

Phase 4 ("Browser") of the NIRUX handoff design: Helium's windows come
along with their tabs.

- `extension/`: a Manifest V3 extension with the permissions `tabs` and
  `nativeMessaging` only (no host permissions, no content scripts, no remote
  code), kept out of private windows. Its id is pinned by the key in its
  manifest; a test keeps the id, the version and the permissions honest.
- `nirulink-browser`: the extension's native-messaging host (Rust, one
  thread, 0 wakeups idle, 0.6 MB RSS as the released static binary, 2.4 MB
  as a glibc build; 0.68 MB on disk). While the browser runs it listens on
  `$XDG_RUNTIME_DIR/nirulink-browser/<browser pid>.sock` (0700/0600, peer
  uid checked) and answers the app contract, `handoff.dump` and
  `handoff.restore`. `nirulink-browser install` registers host and
  extension for Helium (and Chromium) per user, without sudo and without
  developer mode (`NativeMessagingHosts` plus `External Extensions` with the
  packed CRX); `--remove` takes them away; `status`, `dump` and `restore`
  help when debugging.
- `nirulink-proto`: the `browser` module (messages, `sanitize`, `fit`, a
  small socket client). Only `http`, `https` and `file` addresses travel,
  without user names or passwords; private windows never; sizes capped.
- `serve` asks connected browsers within 250 ms, ties their windows to the
  X windows and blanks the titles of windows the extension did not report
  (private ones). A target must ask for `browser`; NIRULINK 0.1.0 targets
  get the layout only.
- `handoff` asks for `browser` and lets the browser open its windows,
  with pinned tabs, groups and the active tab, each placed by NIRUWM. When
  Helium does not run on the target it is started with the first window's
  tabs and the extension does the rest; without the extension the windows
  open from their addresses (`--new-window`), and the handoff says what was
  lost. `--dry-run` lists them (`would-open`).
- `tools/pack-crx.py` packs the CRX with python3 and openssl; the release
  ships `nirulink-browser` and `nirulink-extension.crx` (signed from the
  `NIRULINK_EXTENSION_KEY` secret) next to `nirulink`.
- Measured on othala: a dump of 30 tabs 12 ms (median of 20, 27 ms at
  most); three browser windows placed 0.47 s after the handoff started with
  Helium running on the target, 1.5 s when it had to start Helium. `serve`
  idle unchanged (0 wakeups, 2.5 to 2.6 MB RSS glibc). The static
  `nirulink` grows from 0.99 to 1.10 MB for the browser layer.
- Layout layer: a Chromium-based browser rewrites its process title, so its
  command line arrives as one string; it is split at its spaces when it does
  not name a program as it is (before, such windows were skipped as "not
  installed").

## 0.1.0

First version: phase 1 ("Core") of the NIRUX handoff design.

- `nirulink-proto`: length-prefixed JSON frames, HELLO, SNAPSHOT, DONE and
  ERROR, versioned, unknown fields and messages ignored.
- `nirulink serve`: one thread, `poll()` without a timeout, 0 idle wakeups,
  under 1 MB RSS as the released static binary; listens only on the Tailscale addresses and only while a peer
  is paired; `whois` check (same login, untagged, pinned StableID).
- `nirulink trust HOST`: pairing with both StableIDs and a 6-digit code from
  both node keys; `--list`, `--remove`.
- `nirulink handoff HOST`: the layout layer. Programs start behind a gate,
  NIRUWM places each window by process id or class, the shown workspaces and
  the focus follow. `--dry-run`, `--workspace N`, `--json`, `--timeout`.
  Exit 0, 2 (partly) or 1. Needs NIRUWM 0.39.
