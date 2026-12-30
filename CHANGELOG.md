# Changelog

## Unreleased

**Fleet pairing**

- `nirulink trust --fleet` pairs this machine with all your own machines in
  the tailnet at once, both ways, with one confirmation (`--yes` for
  scripts, `--list` to only look). The trust anchor is Tailscale's
  identity: the same login, no tags, not shared in, checked by each side
  with its own `whois`, and the peer must run NIRULINK and agree. Tagged,
  shared and other users' nodes are never paired. Pairings made with
  `nirulink trust HOST` are kept; fleet pairings carry `fleet` in
  `~/.config/nirulink/trusted` and in `trust --list`.
- `serve` reads one frame of at most 4 KiB from an unpaired, untagged node
  of the same login, and answers only a fleet request. `fleet = off` in
  `~/.config/nirulink/config` turns this off.

**Continue where you were**

- When you come back to a machine (input after 30 s idle, or the unlock),
  and another paired machine was used since, within `continue_window`
  minutes (default 30), one notification offers what is new there: the
  browser tab in front, the NIRUAMP or NPLAY track at its second, the
  NIRUNOTE note or NIRUEDITVIEW file. Nothing happens until you pick
  Continue; then the files come through the files layer, the player takes
  the track at the second it is at, the tab and the document open, and the
  other machine's player pauses.
- `continue = on|off` (default on) and `continue_window = MINUTES` (1 to
  1440, default 30) in `~/.config/nirulink/config`.
- An X SYNC `IDLETIME` alarm: no polling, serve still at 0 wakeups when idle.
- New end-to-end tests `fleet_e2e` and `continue_e2e` in CI (mocked
  Tailscale LocalAPI, private D-Bus and notification server).

## 0.3.0

**Pinned tabs on every paired machine**

- Helium's pinned tabs are kept the same on all paired machines, every page
  once. Pinning a tab opens it on the others, pinned and in the background
  (nothing reloads, nothing takes the focus), in the first normal window;
  unpinning it unpins and closes it there. Pages are compared by a
  normalised address (scheme and host case, default ports, fragment,
  trailing slash); the order is the order of first pinning, and open tabs
  never move. Closing a window or quitting the browser unpins nothing.
  Private and web-app (`--app`) windows never take part; only `http`,
  `https` and `file` addresses without credentials, at most 2 KiB, at most
  200 pages.
- Per-page last-writer-wins with a hybrid logical clock: a later change
  always wins, whatever the wall clocks say, and nothing flaps; stamps more
  than a day ahead are refused; unpins are remembered for 30 days.
  Machines that were off or asleep catch up when serve starts, right after
  a wake, and on a five-minute check of who came online.
- Over the existing peer connection after the same `whois` and StableID
  check (`Message::Pins` instead of a HELLO); an older peer is skipped.
  `serve` gets a local socket for the browser hosts
  (`$XDG_RUNTIME_DIR/nirulink/serve.sock`) and a five-minute timer while a
  peer is paired and the sync is on; idle it still never wakes up
  otherwise.
- `nirulink pins [status|list|sync|on|off]`; `pinned_tabs = on|off` in
  `~/.config/nirulink/config` (default on). State in
  `~/.local/state/nirulink/pins.json` (0600); one log line per change.
- The extension reports pinned tabs and carries out serve's answer; it
  handles Helium's shared pinned tabs (a copy in every window). Its
  permissions are unchanged (`tabs`, `nativeMessaging`). The host passes
  reports on to serve.
- Tests: the merge (uniqueness, tombstones, offline catch-up, clock skew,
  every meeting order of three machines, restored sessions, Helium's
  copies), and `tests/pins_e2e.rs`: two loopback serves with fake browsers
  (in CI), and real Helium on both sides.

## 0.2.0

Phases 2 to 4 of the NIRUX handoff design in one release: the app layer and
the clipboard ("Content"), files, and the browser. One handoff carries every
layer; the target asks for `layout`, `apps`, `clipboard`, `files` and
`browser`, and on the target the files are checked and fetched first, then
the windows are planned, then the programs start with their content. Every
protocol addition is optional and versioned: a 0.1.0 peer still works both
ways and gets the layout only. `nirulink`, `nirulink-proto` and the new
`nirulink-browser` are 0.2.0, the extension too.

**Content (the app contract and the clipboard)**

- The app contract (`nirulink-proto`, `contract.rs`, one self-contained file
  apps copy or depend on): `handoff.dump`, `handoff.restore` and
  `handoff.done` over `$XDG_RUNTIME_DIR/nirulink/app/PID.sock`, and the
  relaunch handover through `NIRULINK_RESTORE` (a private file, used once,
  passed on to programs the app starts, 120 s).
- `serve` finds the contract apps behind the windows (their process or a
  child of it), asks them in parallel and cuts off at 300 ms (the browsers
  and the clipboard are read meanwhile); it reads the clipboard through the
  secret filter (configurable in `~/.config/nirulink/config`); after DONE
  it tells the restored apps, and media pauses unless `--keep`.
- `handoff`: one launch per source process (two terminals with the same
  command line are two programs again), each with its state;
  `--only`/`--except` with categories, `--detach-remote`, `--keep`; the
  clipboard is set with `xclip`/`xsel`; `would-restore`, `app-restored` and
  `clipboard` progress events; `done` lists the apps.
- Apps: NPLAY 2.1, NIRUAMP 0.8, NIRUTERM 0.4, NIRUNOTE 1.1.

**Files**

- Files the apps name (`~/...` paths) follow the handoff. `serve` offers
  only regular files under `~` that an app named, each with its size and
  sha256; the target compares each with its own copy and fetches only the
  missing or different ones, before any program starts.
- The restore file carries where each of an app's files is on the target
  (its own place, or the conflict copy), so `Restore::path` opens the right
  copy: NPLAY plays the copy that came over.
- The source streams files as raw zstd streams (level 1) in data frames on
  the same connection, four at once. A persistent sha256 index
  (`$XDG_CACHE_HOME/nirulink/sha256-index`) hashes an unchanged file once;
  it is loaded only during a handoff.
- Never overwrites: a file that differs on the target, or whose path has a
  hidden part (`.config`, `.ssh`, ...), goes to
  `~/Downloads/handoff/SOURCE/...` (then `name (2).ext` and so on). Writes
  are atomic, keep the modification time, and drop set-id bits and group or
  other write. The source opens files through
  `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` and refuses anything its
  snapshot did not list.
- `--max-size` (default 200 MB per handoff, at most 4 GB), enforced while
  receiving: a file cannot grow past its announced size, the zstd window is
  capped at 4 MiB, and a broken stream fails only its file.
- JSON progress: `files-check`, `files-progress`, `file`, `files`, and
  `files` (snapshot path to local path) in `done`.

**Browser**

- `extension/`: a Manifest V3 extension with the permissions `tabs` and
  `nativeMessaging` only (no host permissions, no content scripts, no remote
  code), kept out of private windows, its id pinned by the key in its
  manifest; a test keeps the id, the version and the permissions honest.
- `nirulink-browser`: the extension's native-messaging host (one thread, 0
  wakeups idle). While the browser runs it listens on
  `$XDG_RUNTIME_DIR/nirulink-browser/<browser pid>.sock` (0700/0600, peer
  uid checked) and answers `handoff.dump` and `handoff.restore`.
  `nirulink-browser install` registers host and extension for Helium (and
  Chromium) per user, without sudo and without developer mode; `--remove`,
  `status`, `dump` and `restore` help when debugging. It keeps its own
  socket instead of the generic contract dispatch (README: The app contract).
- `serve` asks connected browsers within 250 ms, ties their windows to the X
  windows and blanks the titles of windows the extension did not report
  (private ones). `handoff` lets the browser open its windows with pinned
  tabs, groups and the active tab, each placed by NIRUWM, and starts Helium
  when it does not run; `--dry-run` lists them (`would-open`).
- Layout layer: a Chromium-based browser rewrites its process title, so its
  command line arrives as one string; it is split at its spaces when it does
  not name a program as it is (before, such windows were skipped as "not
  installed").
- `tools/pack-crx.py` packs the CRX with python3 and openssl; the release
  ships `nirulink-browser` and `nirulink-extension.crx` (signed from the
  `NIRULINK_EXTENSION_KEY` secret) next to `nirulink`.

**Numbers** (othala, release builds, other builds running)

- Size: the static `nirulink` grows from 0.99 MB to 1.70 MB (zstd 0.37 MB,
  with only its "fast" compressor built in, see `.cargo/config.toml`; the
  content and browser layers the rest); a glibc build is 1.58 MB.
  `nirulink-browser` is 0.68 MB static, 0.58 MB glibc.
- `serve`: 0 wakeups idle, before and after handoffs. RSS of the static
  binary 1.2 to 1.3 MB idle, 1.3 MB after a handoff, 1.4 to 1.6 MB after
  192 MiB of files or a handoff with every layer (0.1.0: 0.96 MB). A glibc
  build 2.8 to 3.0 MB idle and 3.1 to 3.5 MB after, of which 0.2 to 0.3 MB
  heap: one malloc arena and a trim after each handoff keep
  it there. The tests now hold the static binary to 3 MB and a glibc build
  to its heap.
- One handoff with every layer (two NIRUTERMs, NPLAY on a local file that
  differs on the target, Helium with three tabs not yet running there):
  snapshot 3 to 8 ms, the file checked and fetched in under 10 ms, programs
  started and placements in after 6 to 11 ms, every window mapped after
  1.0 to 1.3 s (that includes starting Helium); NPLAY plays the conflict
  copy at the second the source paused at.
- Files over loopback: 192 MiB in 0.80 to 0.83 s (232 to 242 MiB/s, the
  target's sha256 is the limit), 34 % of the bytes on the wire.
- Browser: a dump of 30 tabs 6 to 12 ms (median); three browser windows
  placed 0.26 to 0.47 s after the handoff started with Helium running on
  the target, 1.15 to 1.5 s when it had to start Helium.

**CI and release**

- CI runs the layout and files end-to-end tests; the content, browser and
  combined ones need NIRUTERM 0.4, NPLAY 2.1, mpv and Helium and run
  locally. Logs are uploaded only on failure, kept one day.
- The release builds the whole workspace static (musl), checks both
  binaries' versions, packs and signs the extension, and publishes
  `nirulink`, `nirulink-browser`, `nirulink-extension.crx` and `SHA256SUMS`.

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
