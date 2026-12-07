# NIRULINK

Take over the session of another NIRUX machine in the same tailnet:

```sh
nirux handoff void3          # the same as: nirulink handoff void3
```

You sit at `othala`. A moment later the windows and workspaces of `void3`
are open on `othala`, each program on its workspace and screen, floating
windows at their place, the workspaces shown and the window focused as they
were on `void3`. Nothing has to happen on `void3` first: it only needs to be
online with a running NIRUX session.

Phases 1 and 3 of the handoff design are here: the **layout layer** and
**files**. Programs are started again from their command lines and placed by
NIRUWM. Files that the apps name (a note, a document) come along: the target
fetches only those it does not have in the same version, and never
overwrites one of its own. The content of the programs (the song and
position, the terminal folder, browser tabs) follows through a per-app
contract.

## Commands

```sh
nirulink trust void3                # pair once, on both machines
nirulink trust --list
nirulink trust --remove void3
nirulink handoff                    # the paired machines and whether they are online
nirulink handoff void3              # take the layout of void3
nirulink handoff void3 --dry-run    # print what would start, change nothing
nirulink handoff void3 --workspace 5   # everything on workspace 5
nirulink handoff void3 --json       # progress as JSON lines (bar, launcher)
nirulink handoff void3 --only music,terminal   # only these categories
nirulink handoff void3 --except clipboard      # everything but these
nirulink handoff void3 --keep       # leave the source playing
nirulink handoff void3 --detach-remote   # tmux terminals: the folder only
nirulink handoff void3 --max-size 500   # allow 500 MB of files (default 200)
nirulink serve                      # the session service (niruwm-session starts it)
```

`handoff` exits 0 when every window came back, 2 when some were skipped
(listed, for example `skipped: nirusid (not installed)`), and 1 when nothing
was restored (peer offline, not trusted, no session).

The source never closes a window. When the handoff is done, the apps whose
content came over hear it, and media pauses there (`--keep` leaves it as it
is). Options of the full design that this version does not have yet
(`--lock-source`, `--back`, `--allow-locked`, `--with-theme`) are refused
with a clear message instead of being ignored.

Categories for `--only` and `--except`: music, terminal, notes, files,
browser, documents, presentations, clipboard, other.

## What comes over

- **The layout:** every window, on the same workspace and screen, floating
  windows at their place, the shown workspaces and the focus.
- **The content** of apps that implement the app contract: NPLAY (the track
  at its second, play or pause, the queue, the context, the volume),
  NIRUAMP (the same, through its NPLAY service), NIRUTERM (the folder; a
  tmux session is attached again over SSH, `ssh -t SOURCE tmux attach -t
  NAME`, or with `--detach-remote` the folder only) and NIRUNOTE (the open
  note and the cursor). Terminal scrollback is never sent.
- **The clipboard** (text, or a PNG picture up to 4 MB), after the secret
  filter on the source: a password manager's hint
  (`x-kde-passwordManagerHint`), private keys, known token formats,
  `password=`-style assignments and high-entropy words are held back. In
  `~/.config/nirulink/config`: `clipboard = off`, `clipboard_image = off`,
  `clipboard_max_kib = 1024`, `clipboard_entropy = 3.5` (or `off`),
  `clipboard_deny = word, word`. The target sets it with `xclip` (or `xsel`).

## The app contract

An app takes part with two small pieces, both in
`nirulink-proto/src/contract.rs` (one self-contained file: the standard
library and `serde_json`; apps copy it or depend on the crate):

- `contract::serve(handler)` listens on
  `$XDG_RUNTIME_DIR/nirulink/app/PID.sock` (0700 folder, 0600 socket) on one
  thread blocked in `accept`. `serve` finds it through the window's
  `_NET_WM_PID` (or a child of it, such as a player in a terminal), asks
  every app in parallel with `handoff.dump` and cuts off at 300 ms (an app
  answers within 150 ms and under 1 MiB; a late one is restored as layout
  only). After DONE it sends `handoff.done` (with `pause`) to the apps whose
  state was taken. Frames are the same `u32` length plus JSON.
- `contract::take_restore(APP)` at the start of `main`: the target starts
  each program with `NIRULINK_RESTORE` naming a private file (0600, in
  `$XDG_RUNTIME_DIR/nirulink/in/`, valid for 120 s) with the states for it
  and for programs it starts itself (a terminal running NPLAY); each takes
  its own entry and hands the rest on, so the state is in place before the
  first frame. `handoff.restore` over the socket exists for running apps.

File references in a dump are `~`-relative; `serve` passes on only regular
files whose real place is under `~` (size filled in, at most 4096), for the
files layer.

## How it works

```
othala (target)                            void3 (source)
nirulink handoff void3
  LocalAPI status, whois(void3)
  TCP 100.x.y.z:47832  ───────────────────► nirulink serve
                                              whois(othala) through the LocalAPI
  HELLO  ─────────────────────────────────►
                                              session-dump from NIRUWM
  ◄─────────────────────────────── SNAPSHOT
  compare the named files (sha256)
  GET the missing or different ones ──────►
  ◄──────────────── FILE_START, zstd data frames, FILE_END (4 at once)
  fork each program behind a gate,
  one NIRUWM placement per window,
  open the gate
  DONE  ──────────────────────────────────►   logged
```

- Frames are a `u32` big-endian length and JSON (`nirulink-proto`, a small
  crate in this repository, so apps can use the protocol without the daemon).
  Versioned with `v`; unknown fields and messages are ignored.
- `serve` has one thread: `poll()` without a timeout over the listeners, the
  X connection (it leaves with the session), an inotify watch and a signalfd
  for pairing changes, and a timerfd that only runs while it retries a bind
  because Tailscale is not up yet. Idle it never wakes up. A handoff runs on
  one short-lived worker thread (two at most).
- Each program is forked first and waits on a pipe; its NIRUWM placement (by
  process id, else class and instance) is registered; then all programs are
  let through at once. A window cannot map before its placement exists, so it
  opens in place without a move or flicker.

Measured on othala with two private Xvfb displays and two xterms (release
build, three runs): snapshot received under 1 ms after the command, programs
started and placements in after 1 ms, both windows mapped and placed after
38 to 48 ms (including xterm start). `serve` idles with 0 wakeups. The
released static (musl) binary is 0.99 MB and `serve` takes 0.96 MB RSS; a
glibc build takes 2.5 MB (2.8 MB after a handoff).

### Files

The snapshot lists the files the apps name, each as a `~/...` path with its
size and sha256. The target compares each with its own file at the same
path:

- the same sha256: nothing moves (the usual case with Nextcloud or
  Syncthing), and the app gets its own copy;
- missing: fetched to its own place, unless a part of the path is hidden
  (`~/.config/...`, `~/.ssh/...`); those go to the handoff folder;
- different: fetched to `~/Downloads/handoff/void3/<the same path>`, the
  target's own file stays as it is. If that name is taken by yet another
  version, `name (2).ext`, `name (3).ext` and so on;
- over the cap: skipped, and named with `--max-size` in the message.

Where each file ended up is in the `done` JSON event (`files`: the
snapshot path and the local path) and in DONE, so the app restore opens it
there. Hashes come from a small index (`$XDG_CACHE_HOME/nirulink/sha256-index`,
path, size, mtime, ctime, device and inode to sha256, at most 4096 files),
so a file that did not change is never hashed twice; it is read only during
a handoff.

The source sends files as raw zstd streams (level 1) in data frames on the
handoff connection, four at once. Level 1 against 3, measured with
`zstd -b` on othala (one core): source code 1075 against 458 MB/s at
almost the same size (1.117 against 1.126), a binary 231 against 167 MB/s
(1.94 against 2.16), text 426 against 399 MB/s (5.06 against 5.24). Over
Tailscale the link, not the compressor, should be the limit, so the faster
level wins.

Measured over loopback on othala (Xeon W-1250, no SHA extensions, static
release build, `tests/files_e2e.rs`): 192 MiB in three files (text, random
and mixed) in 0.85 s, 227 MiB/s, 66 MiB on the wire (34 %). CPU: the source
0.15 s, the target 0.85 s, mostly sha256, which bounds the speed. A
first-time snapshot of 192 MiB of new files costs the source 0.75 s of
hashing; afterwards the index answers (the check of six files took under
1 ms). The released binary grows from 0.99 MB to 1.36 MB for zstd (only its
"fast" compressor is built in, see `.cargo/config.toml`). `serve` idles at
1.0 MB RSS and 0 wakeups, 1.5 MB after the transfer (a glibc build adds
its shared libraries: 2.7 MB idle, 3.4 MB after, of which 0.25 MB heap).

## Security

A handoff copies a session from one machine to another, so the bar is high.

- **Transport:** plain TCP on port 47832 of the Tailscale addresses
  (100.64.0.0/10, fd7a:115c:a1e0::/48). WireGuard encrypts and authenticates
  the link. `serve` never binds `0.0.0.0`, `::` or a LAN address: it takes
  the addresses from the LocalAPI, drops anything outside the Tailscale ranges
  and refuses to start a listener otherwise.
- **Nothing listens until a peer is paired.** Removing the last pairing stops
  the listener.
- **Identity:** every connection is checked with `whois` through the
  Tailscale LocalAPI socket before anything is read or sent. A peer is
  accepted only when its `UserProfile.LoginName` is this machine's own login,
  the node carries no tags, and its `Node.StableID` is in
  `~/.config/nirulink/trusted` (mode 0600). `Hostinfo.Hostname` is never
  used, since a node reports it about itself. The target runs the same check
  on the source before it connects.
- **Pairing:** `nirulink trust HOST` on each machine shows both StableIDs and
  a 6-digit code derived from both node keys. The codes match exactly when
  each side sees the other's real key; you confirm by typing `yes`.
- **ACL (defence in depth, in the tailnet policy):** allow
  `autogroup:member` to `autogroup:self:47832` only. Servers (`tag:server`)
  and kiosks (`tag:kiosk`) are tagged and can be neither source nor target.
- **What is sent (this version):** the window layout as NIRUWM describes it:
  screens and workspaces, and for each program window its class, instance,
  title, process id, command line, executable path, `.desktop` id, workspace,
  floating state and rectangle. Window titles and command lines can contain
  file names or URLs.
- **Files:** only files the snapshot names, and only these: regular files
  under the home folder, by a clean `~/` path (no `.`, `..` or empty parts,
  no control characters). Symlinks are resolved and the result must still
  be under `~`; the file is then opened through
  `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` on the resolved path, so
  a link swapped in meanwhile cannot lead out. Fifos, devices, sockets and
  folders are refused without being opened for reading. A GET for anything
  else is answered "not in the snapshot". At most 200 MB per handoff by
  default (`--max-size`), never more than 4 GB.
- **What is never sent:** window contents, terminal scrollback, clipboard,
  environment variables, keys or passwords, and no file the snapshot does
  not name. The target starts the
  command lines it receives, only for programs that are installed on the
  target (a program is never fetched), with the target user's own rights, in
  `$HOME`, so a trusted peer can start any installed program here. That is
  the point of pairing: only pair machines you own.

### Threat note

| Threat | Answer |
|---|---|
| A device on the LAN or internet connects | Nothing listens there; only Tailscale addresses are bound. |
| Another tailnet user, a shared node, a server or the kitchen kiosk connects | `whois` says another login or a tagged node: refused before a byte is read. |
| A node calls itself `void3` | Names are only for finding a peer; trust is the StableID pinned at pairing, confirmed by the code. |
| A man in the middle during pairing | The 6-digit code covers both node keys; it differs unless each side sees the real key. |
| A hostile paired peer | It can read this machine's window layout and, as a target, start programs installed on its own side. Unpair with `nirulink trust --remove`. |
| A broken or hostile frame | Frames are capped (64 KiB before HELLO is read, 16 MiB at most), timeouts bound every read, and at most two handoffs run at once. |
| A hostile paired source sends files | Only the paths its snapshot named, each at most its announced size, which must fit the cap; the sha256 must match the snapshot. Nothing is overwritten (rename without replace), nothing lands at a hidden path such as `~/.bashrc` or `~/.ssh/authorized_keys` (those go to the handoff folder), set-id bits and group or other write are dropped. Such a peer can already start installed programs here (the layout layer), so these rules keep planted dot files and mistakes out rather than add a wall. |
| A lying or broken source stream | A file never grows past its announced size; the zstd window is capped at 4 MiB and at most four streams are open; compressed bytes are bounded too. The file fails, its partial copy is removed, the other files and the handoff go on. |
| A hostile paired target asks for files | It gets only what the source's own snapshot listed, after the same checks; `/etc/passwd`, `~/../x` or a symlink out of `~` are refused. |
| The test overrides | `NIRULINK_TEST_BIND` and `NIRULINK_TEST_PEER` take loopback addresses only, and a real tailscaled answers `whois` for loopback with "unknown", so they let nobody in. `NIRULINK_TEST_PATHS` (extra snapshot paths) works only with the loopback bind, and its paths pass the same checks. |

## Building and tests

```sh
cargo build --release
cargo build --release --target x86_64-unknown-linux-musl   # what a release ships
cargo test --workspace                    # protocol, whois decision table, pairing CLI
NIRUWM_BIN=/path/to/niruwm cargo test --release --test e2e --test files_e2e -- --ignored
```

The end-to-end test runs two private Xvfb displays (`:102` and `:103`, or
`NIRULINK_E2E_DISPLAYS`), each with its own NIRUWM 0.39 or later, a fake
LocalAPI on a Unix socket, `serve` on 127.0.0.1 and `handoff` on the other
display, and checks workspaces, rectangles, shown workspace, focus, idle
wakeups, RSS and the refusals. `files_e2e` (displays `:104` and `:105`)
moves a set of files with separate homes (some present, some changed, some
new, one over the cap, and hostile paths), measures the throughput and
checks that an idle serve stays small and asleep.

## Licence

MIT
