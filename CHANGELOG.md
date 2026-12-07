# Changelog

## 0.2.0

Phase 2 ("Content") of the NIRUX handoff design: the app layer and the
clipboard.

- **The app contract** (`nirulink-proto` 0.2.0, `contract.rs`, one
  self-contained file apps copy or depend on): `handoff.dump`,
  `handoff.restore` and `handoff.done` over
  `$XDG_RUNTIME_DIR/nirulink/app/PID.sock`, and the relaunch handover
  through `NIRULINK_RESTORE` (a private file, used once, passed on to
  programs the app starts, 120 s).
- `serve` finds the contract apps behind the windows (their process or a
  child of it), asks them in parallel and cuts off at 300 ms; it offers
  only `~` files that are regular files under `~`; it reads the clipboard
  through the secret filter (configurable in `~/.config/nirulink/config`);
  after DONE it tells the restored apps, and media pauses unless `--keep`.
  New snapshot fields `apps` (filled), `clipboard`; DONE `restored_apps`;
  all optional, so 0.1.0 peers still work both ways.
- `handoff`: one launch per source process (two terminals with the same
  command line are two programs again), each with its state;
  `--only`/`--except` with categories, `--detach-remote`, `--keep` now
  meaningful; the clipboard is set with `xclip`/`xsel`; `would-restore`,
  `app-restored` and `clipboard` progress events; `done` lists the apps.
- Apps: NPLAY 2.1, NIRUAMP 0.8, NIRUTERM 0.4, NIRUNOTE 1.1.
- Budgets (othala, glibc release build, busy machine): serve idle 0 wakeups,
  RSS 2.6 to 2.7 MB idle and 2.9 to 3.0 MB after a handoff (0.1.0: 2.5 and
  2.7 MB); one malloc arena and a trim after each handoff keep it there, and
  the entropy test avoids libm. Binary 859 to 1,095 KB. Content e2e (NPLAY
  in NIRUTERM plus a terminal, two Xvfb hosts): snapshot 1 to 2 ms, windows
  placed 2 to 3 ms, all mapped 38 to 68 ms; NPLAY continues at the second
  the source paused at (30.1 s against 30.0 s).
Phase 3 of the NIRUX handoff design: files.

- Files named in the snapshot (`~/...` paths from the app layer) follow
  the handoff. The target compares each with its own copy by sha256 and
  fetches only the missing or different ones, before any program starts.
- The source streams them as raw zstd streams (level 1) in data frames on
  the same connection, four files at once. Loopback on othala: 192 MiB in
  0.85 s (227 MiB/s, the target's sha256 is the limit), 34 % of the bytes
  on the wire for text, random and mixed files together.
- A persistent sha256 index (`$XDG_CACHE_HOME/nirulink/sha256-index`, keyed
  by path, size, mtime, ctime, device and inode): an unchanged file is
  hashed once. It is loaded only during a handoff, never by an idle serve.
- Never overwrites: a file that differs on the target, or whose path has a
  hidden part (`.config`, `.ssh`, ...), goes to
  `~/Downloads/handoff/SOURCE/...` (then `name (2).ext` and so on), and the
  restore info points there (`files` in the `done` JSON event and in DONE).
  Writes are atomic (temporary file, fsync, a rename that never replaces),
  keep the modification time, and drop set-id bits and group or other
  write; exec bits stay only if the source had them.
- The source sends only regular files under the home folder that its own
  snapshot listed: symlinks are resolved and must stay under `~`, the file
  is opened through `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`, and
  fifos, devices, sockets and folders are refused.
- `--max-size` (default 200 MB per handoff) caps the files. The cap is
  enforced while receiving: a file cannot grow past the size the snapshot
  gave it, the zstd window is limited to 4 MiB, and the compressed bytes are
  bounded too, so a lying source cannot pass it. A broken stream fails only
  its file; partial files are removed.
- JSON progress: `files-check`, `files-progress`, `file`, `files`, and
  `files` (snapshot path to local path) in `done`.
- Protocol: additive and optional. `Snapshot.files` (the files version the
  source serves), new messages `get`, `file_start`, `file_end`,
  `files_done`, `Done.files`, and binary data frames (a body that starts
  with a 0 byte). A 0.1 peer never sees any of it and keeps working both
  ways. `nirulink-proto` 0.2.0.
- `serve` on glibc: one malloc arena and a trim after each handoff, so the
  heap returns to its idle size (musl needs neither).
- Size: the static binary grows from 0.99 MB to 1.36 MB (zstd; only its
  "fast" compressor is built in, see `.cargo/config.toml`). `serve` idles
  with 0 wakeups at 1.0 MB RSS, 1.5 MB after a 192 MiB transfer.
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
