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

Version 0.2.0 carries every layer of the handoff design in one handoff
(the options `--lock-source`, `--back`, `--allow-locked` and `--with-theme`
come later):

- the **layout**: programs are started again from their command lines and
  placed by NIRUWM;
- the **content** of the apps that implement the app contract (the song at
  its second, the terminal's folder, the open note) and the **clipboard**,
  through a secret filter;
- **files** the apps name (a song, a note, a document): the target fetches
  only those it does not have in the same version and never overwrites one
  of its own; the app then opens the copy that came over;
- the **browser**: Helium's windows come back with their tabs (pinned tabs,
  tab groups and the active tab included), through a small extension and
  its native-messaging host, `nirulink-browser` (see [Browser](#browser)).

On the target the order is: the files are checked and fetched, then the
windows are planned, then the programs start (each with its content), then
the clipboard is set and the browser opens its windows.

Apart from handoffs, paired machines keep Helium's **pinned tabs** the same
everywhere, every page once (see [Pinned tabs](#pinned-tabs)), and when you
come back to one machine after working on another, it offers to **continue
where you were** there: the tab, the track at its second, the document (see
[Continue where you were](#continue-where-you-were)).

`nirulink trust --fleet` pairs all your own machines at once, on Tailscale's
identity instead of a code per pair (see [Fleet pairing](#fleet-pairing)).

## Commands

```sh
nirulink trust void3                # pair once, on both machines
nirulink trust --fleet              # pair with all your own machines at once (asks once)
nirulink trust --fleet --list       # what --fleet would pair, change nothing
nirulink trust --fleet --yes        # the same without the question (scripts)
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
nirulink pins                       # pinned-tab sync: on or off, pages, peers, last sync
nirulink pins list                  # the pinned pages, in order, who pinned them and when
nirulink pins sync                  # sync with every online paired machine now
nirulink pins off                   # stop syncing pinned tabs here (nirulink pins on: again)

nirulink-browser install --host PATH --crx PATH   # register host and extension (no sudo)
nirulink-browser install --remove
nirulink-browser status             # browsers with the extension connected
nirulink-browser dump               # what a handoff would take from the browser (JSON)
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
- **Files** the apps name, fetched before any program starts (see
  [Files](#files)).
- **Browser windows and tabs** of Helium with the NIRULINK extension (see
  [Browser](#browser)).

## Fleet pairing

`nirulink trust --fleet` pairs this machine with every other machine of
yours in the tailnet that runs NIRULINK, both ways, with one confirmation:

```
$ nirulink trust --fleet
Machines of owner@example.com in this tailnet (this machine: othala):
  debian     nDDDD4CNTRL     offline
  niruxwork  nAAAA1CNTRL     paired both ways
  studio     nBBBB2CNTRL     will pair
  void3      nCCCC3CNTRL     will pair (paired here already)
  (2 tagged, shared or other users' node(s) left out: never paired)
Pair this machine with 2 machine(s), both ways? Type yes: yes
  studio: paired
  void3: paired
```

- **Who takes part:** a node of the same Tailscale user as this machine
  (`UserID` in the LocalAPI status, then `UserProfile.LoginName` from
  `whois` on its address), with no tags, not shared in from another
  tailnet, online, and with `nirulink serve` answering. Tagged nodes
  (servers, kiosks), other users' nodes and shared nodes are never paired
  and never listed by name.
- **Mutual, each side on its own `whois`:** this machine checks the peer's
  address (same login, untagged, the StableID the status named) before it
  connects; the peer's `serve` checks this machine with its own `whois`
  before it reads a byte, and trusts it only then; this machine trusts the
  peer only after the peer said it did.
- **Existing pairings stay.** Pairings made with `nirulink trust HOST` are
  kept; nothing is ever removed. Fleet pairings carry the word `fleet` in
  `~/.config/nirulink/trusted` and in `nirulink trust --list`; remove one
  with `nirulink trust --remove HOST` like any other.
- **Rows:** `paired both ways`; `will pair` (with `paired here already` or
  `it trusts this machine already` when one side has it); `offline` (run it
  again later, or on that machine); `no nirulink serve answers there`
  (NIRULINK is not installed or no session runs there, or that machine has
  nothing paired yet and so does not listen: run `nirulink trust --fleet`
  on it, which pairs it with every machine that listens); `refused` (its
  own check of this machine said no, `fleet = off` there, or it runs
  NIRULINK older than 0.4).
- `--list` changes nothing; `--yes` pairs without the question. It exits 0
  when everything it tried was paired (or there was nothing to pair), 2
  when some machine could not be paired, 1 when you answer no.
- `fleet = off` in `~/.config/nirulink/config` keeps a machine out (see
  [Continue where you were](#continue-where-you-were) for the file).

Why this is safe enough for your own machines: the 6-digit code of
`nirulink trust HOST` proves that each side sees the other's real node key,
which guards even against a coordination server that lies about keys.
Fleet pairing trusts Tailscale's coordination server for that instead, as
the tailnet ACL and the `whois` check of every connection already do: a
node is in your tailnet under your login only when it was logged in with
your account. On top of plain `whois` it refuses tags and shared nodes (so
a server or the kitchen kiosk is never paired, even when it was logged in
as you), the peer must run NIRULINK and agree on its own check, and only
nodes of the same login are asked at all. Someone who could log a device
into your Tailscale account could pair it this way; where that is a risk
you want the code to cover, use `nirulink trust HOST` and set
`fleet = off`.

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
files whose real place is under `~` (at most 4096), each with its size and
sha256 for the files layer. On the target the restore file's `files` maps
each such path to where the file is here (its own place, or a copy in the
handoff folder, see [Files](#files)); an app calls `Restore::path(p)` and
opens what it returns. NPLAY does so for its tracks.

The browser is the one app that does not use this generic dispatch: its
host is not the process that owns the windows (the browser starts it for the
extension), it can never read `NIRULINK_RESTORE` (a browser does not pass
its environment to an extension), its windows are opened by the running
browser one by one rather than by a relaunched program, and `serve` must ask
it even when the target did not ask for the browser (its answer is what
blanks the titles of private windows). So it keeps its own socket,
`$XDG_RUNTIME_DIR/nirulink-browser/<browser pid>.sock`, named by the
browser's process id, and its own entries in the snapshot's `apps`
(`"app": "browser"`), while speaking the same frames and the same
`handoff.dump`/`handoff.restore` names.

## How it works

```
othala (target)                            void3 (source)
nirulink handoff void3
  LocalAPI status, whois(void3)
  TCP 100.x.y.z:47832  ───────────────────► nirulink serve
                                              whois(othala) through the LocalAPI
  HELLO  ─────────────────────────────────►
                                              session-dump from NIRUWM
                                              app states (contract apps, in
                                              parallel), browsers, clipboard,
                                              named files (size, sha256)
  ◄─────────────────────────────── SNAPSHOT
  compare the named files (sha256)
  GET the missing or different ones ──────►
  ◄──────────────── FILE_START, zstd data frames, FILE_END (4 at once)
  fork each program behind a gate
  (NIRULINK_RESTORE: its state, where
  its files are here),
  one NIRUWM placement per window,
  open the gate; the clipboard is set;
  the browser opens its windows
  DONE  ──────────────────────────────────►   the restored apps hear it
                                              (media pauses unless --keep)
```

- Frames are a `u32` big-endian length and JSON (`nirulink-proto`, a small
  crate in this repository, so apps can use the protocol without the daemon).
  Versioned with `v`; unknown fields and messages are ignored.
- `serve` has one thread: `poll()` without a timeout over the listeners, the
  X connection (it leaves with the session), an inotify watch and a signalfd
  for pairing changes, a timerfd that only runs while it retries a bind
  because Tailscale is not up yet, its local socket for the browser hosts
  (pinned tabs) and the pinned-tab check, a timerfd that fires every five
  minutes while a peer is paired and the sync is on. Otherwise idle it never
  wakes up. A handoff runs on one short-lived worker thread (two at most);
  pinned tabs are synced on one more, short-lived.
- Each program is forked first and waits on a pipe; its NIRUWM placement (by
  process id, else class and instance) is registered; then all programs are
  let through at once. A window cannot map before its placement exists, so it
  opens in place without a move or flicker.

Measured on othala (Xeon W-1250, other builds running) with two private
Xvfb displays, release builds:

| | 0.1.0 | 0.2.0 |
|---|---|---|
| `nirulink`, static (musl) | 0.99 MB | 1.70 MB (zstd 0.37, content, browser) |
| `nirulink`, glibc build | | 1.58 MB |
| `nirulink-browser`, static / glibc | | 0.68 / 0.58 MB |
| `serve` idle wakeups | 0 | 0 |
| `serve` RSS idle, static | 0.96 MB | 1.2 to 1.3 MB (1.3 MB after a handoff, 1.4 to 1.6 MB after 192 MiB of files or a handoff with every layer) |
| `serve` RSS idle, glibc | 2.5 MB | 2.8 to 3.0 MB (3.1 to 3.5 MB after a handoff, of which 0.2 to 0.3 MB heap) |
| layout handoff, two xterms: windows placed / all mapped | 1 / 38 to 48 ms | 1 to 9 / 39 to 51 ms |

One handoff with every layer (`tests/combined_e2e.rs`: two NIRUTERMs, one
running NPLAY on a local file, a changed copy of that file on the target,
Helium with three tabs not yet running on the target): snapshot 3 to 8 ms,
the file checked and fetched in under 10 ms, programs started and placements
in after 6 to 11 ms, every window mapped after 1.0 to 1.3 s (that includes
starting Helium, which dominates). NPLAY plays on at the second the source
paused at (31.9 s against 32.1 s), from the conflict copy.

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
  on the source before it connects. The one exception: a node of this
  machine's own login with no tags that is not paired may send one frame of
  at most 4 KiB, and only a fleet pairing request is answered (anything
  else gets "not trusted"); with `fleet = off` nothing is read from it.
- **Fleet pairing:** `nirulink trust --fleet` trusts a machine when both
  sides' `whois` say it is the same login on an untagged, unshared node and
  both agree (see [Fleet pairing](#fleet-pairing) for what that trusts and
  what the code of `nirulink trust HOST` adds).
- **Pairing:** `nirulink trust HOST` on each machine shows both StableIDs and
  a 6-digit code derived from both node keys. The codes match exactly when
  each side sees the other's real key; you confirm by typing `yes`.
- **ACL (defence in depth, in the tailnet policy):** allow
  `autogroup:member` to `autogroup:self:47832` only. Servers (`tag:server`)
  and kiosks (`tag:kiosk`) are tagged and can be neither source nor target.
- **What is sent:** the window layout as NIRUWM describes it: screens and
  workspaces, and for each program window its class, instance, title,
  process id, command line, executable path, `.desktop` id, workspace,
  floating state and rectangle (window titles and command lines can contain
  file names or URLs). The state of contract apps as each app chooses it
  (NPLAY: the tracks by their stable ids, never an authenticated stream or
  cover URL; NIRUTERM: the folder and a tmux session name; NIRUNOTE: the
  note and cursor). The clipboard after the secret filter. With the browser
  extension: for each browser window its state, position and size, and for
  each tab its address, title, pinned, active and group (see
  [Browser](#browser)). The target asks for each layer; `--only` and
  `--except` leave categories out on the source already.
- **Files:** only files the snapshot names, and only these: regular files
  under the home folder, by a clean `~/` path (no `.`, `..` or empty parts,
  no control characters). Symlinks are resolved and the result must still
  be under `~`; the file is then opened through
  `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` on the resolved path, so
  a link swapped in meanwhile cannot lead out. Fifos, devices, sockets and
  folders are refused without being opened for reading. A GET for anything
  else is answered "not in the snapshot". At most 200 MB per handoff by
  default (`--max-size`), never more than 4 GB.
- **Pinned tabs:** with every paired machine that runs NIRULINK 0.3 or
  later and has the sync on, the list of pinned pages: per page its address
  (`http`, `https` or `file` only, without user names or passwords, at most
  2 KiB), whether it is pinned or was unpinned, two clock stamps (with a
  random node id made on this machine) and this machine's host name. Also
  without a handoff, whenever the list changes. Never a page's title or
  content, nothing of other tabs, nothing of private or web-app windows.
- **Continue:** to a paired machine that asks (it does when you come back
  to it), and only with `continue = on`: the milliseconds since the last
  input here, whether the screen is locked, and the item in front of each
  kind: the active tab of the focused browser window (address and title;
  `http`, `https` or `file` only, without user names or passwords), the
  current track of NIRUAMP or NPLAY (title, artist, the second, playing,
  and its source and stable id or its `~` path) and the document in front
  (its `~` path). On Continue: the player's state and only the files of
  the current track and of that document (while it is still open here).
- **What is never sent:** window contents, terminal scrollback, a clipboard
  the filter holds back (only the kind of secret is named, in the log),
  environment variables, keys or passwords, no file the snapshot does not
  name; from the browser no cookies, history, form data, page content, and
  nothing of a private (incognito) window, not even its title.
- **What the target runs:** the command lines it receives, only for
  programs that are installed on the target (a program is never fetched),
  with the target user's own rights, in `$HOME`, so a trusted peer can start
  any installed program here. That is the point of pairing: only pair
  machines you own.

### Threat note

| Threat | Answer |
|---|---|
| A device on the LAN or internet connects | Nothing listens there; only Tailscale addresses are bound. |
| Another tailnet user, a shared node, a server or the kitchen kiosk connects | `whois` says another login or a tagged node: refused before a byte is read. |
| A node calls itself `void3` | Names are only for finding a peer; trust is the StableID pinned at pairing, confirmed by the code. |
| A man in the middle during pairing | The 6-digit code covers both node keys; it differs unless each side sees the real key. |
| A hostile paired peer | It can read this machine's window layout and, as a target, start programs installed on its own side. Unpair with `nirulink trust --remove`. |
| A device logged in with your Tailscale account runs `trust --fleet` | It is paired, like any machine of yours: fleet pairing takes the coordination server's word that a node is yours. Tagged and shared nodes and other users are refused by both sides' `whois`. Pair with the code (`nirulink trust HOST`) and set `fleet = off` where that is not enough. |
| An unpaired node of your own login sends junk | One frame of at most 4 KiB is read, and only a fleet request is answered; with `fleet = off` not even that. |
| A paired peer asks what this machine shows | It learns the tab, track and document in front and the idle time, nothing else; `continue = off` answers nothing. Continue sends only the current track's and that document's files, through the files layer's checks. |
| A paired peer sends a hostile presence | Titles are cut to 300 bytes; only `http`, `https` and `file` addresses without credentials and `~/` paths without `.`, `..` or empty parts are kept. Nothing is opened until you pick Continue, and then only through the browser, the player's restore and the document's app. |
| A broken or hostile frame | Frames are capped (4 MiB for the first frame, a HELLO or a pinned-tab state, read only after the identity check; 16 MiB at most), timeouts bound every read, and at most two handoffs run at once. |
| A paired peer sends a hostile pinned-tab state | Only `http`, `https` and `file` addresses without user names or passwords, at most 2 KiB each; at most 200 pinned pages and 1000 entries; stamps more than a day ahead are ignored, so a peer cannot pin a page "forever" or drag the clock into the future. The extension only opens such a page as a pinned tab in the background, or unpins and closes a pinned tab. |
| Another local program talks to serve's local socket | `$XDG_RUNTIME_DIR/nirulink/serve.sock` (0700 folder, 0600 socket, the peer's uid checked). Programs of the same user can already change the browser profile. |
| A hostile paired source sends files | Only the paths its snapshot named, each at most its announced size, which must fit the cap; the sha256 must match the snapshot. Nothing is overwritten (rename without replace), nothing lands at a hidden path such as `~/.bashrc` or `~/.ssh/authorized_keys` (those go to the handoff folder), set-id bits and group or other write are dropped. Such a peer can already start installed programs here (the layout layer), so these rules keep planted dot files and mistakes out rather than add a wall. |
| A lying or broken source stream | A file never grows past its announced size; the zstd window is capped at 4 MiB and at most four streams are open; compressed bytes are bounded too. The file fails, its partial copy is removed, the other files and the handoff go on. |
| A hostile paired target asks for files | It gets only what the source's own snapshot listed, after the same checks; `/etc/passwd`, `~/../x` or a symlink out of `~` are refused. |
| A web page or another extension talks to the host | The host's manifest allows only the NIRULINK extension's id (pinned by its key); the host also checks the origin it is started with. The extension has no content scripts and accepts no outside messages. |
| Another local user or program reaches the host's socket | It lives in `$XDG_RUNTIME_DIR/nirulink-browser` (0700, the socket 0600) and the host checks the peer's uid. Programs of the same user can already read the browser profile. |
| A paired peer sends hostile tab data | Only `http`, `https` and `file` addresses are opened, without user names or passwords in them; counts and sizes are capped; the extension only opens tabs, it never runs anything. |
| A secret on the source's clipboard | The secret filter holds it back (password manager hint, private keys, token formats, `password=`, high-entropy words); the log names the kind only. `clipboard = off` turns the layer off. |
| A paired peer sends a hostile app state | The state goes only to the app it names, through a private file (0600, in a 0700 folder, read once, at most 120 s old, checked to be ours); each app validates its own state, and file paths in it resolve through `Restore::path` to `~` or the files layer's copy. |
| Another local program plants a restore file or answers as an app | The restore folder and the app sockets are 0700/0600 in `$XDG_RUNTIME_DIR`; `take_restore` reads only a regular file of our uid in that folder. Programs of the same user are trusted as they are anyway. |
| The test overrides | `NIRULINK_TEST_BIND` and `NIRULINK_TEST_PEER` take loopback addresses only, and a real tailscaled answers `whois` for loopback with "unknown", so they let nobody in. `NIRULINK_TEST_PATHS` (extra snapshot paths) works only with the loopback bind, and its paths pass the same checks. |

## Continue where you were

When you come back to a machine (the first keyboard or pointer input after
30 s without any, or the unlock when the screen was locked), `serve` asks
the paired machines that are online when they were last used and what they
show. If one was used after this machine went idle, and within the last 30
minutes, this machine shows **one** notification:

```
Continue from void3
Plan board / Band - Song at 03:12 / report.pdf
                                   [Continue]
```

- **The items:** the browser tab in front there (the active tab of the
  focused Helium window, through the NIRULINK extension), what NIRUAMP (or
  NPLAY) has on with the second it is at, and the document in front (the
  note NIRUNOTE has open; the file NIRUEDITVIEW was opened with, while its
  title still names it). Only what is new is offered: a tab open here
  already (the same page, compared as pinned tabs are), the track the
  player here has on, a document open here, or an item offered from that
  machine before, is left out. With nothing left, no notification. Only
  the most recently used machine is offered.
- **It never acts by itself.** Nothing happens until you pick Continue.
  Closing the notification, or letting it go, does nothing.
- **Continue:** this machine fetches a fresh state from the other one (the
  track at the second it is at by then) and the files of the track and the
  document through the files layer of a handoff (only when missing or
  different here, never overwriting; a different version lands in
  `~/Downloads/handoff/HOST/`). The player here takes the track at that
  second, or NIRUAMP starts with it; the browser here opens the tab (the
  browser whose extension is connected, else `xdg-open`); the document
  opens in its app here (`nirunote`, `nirueditview`, else `xdg-open`). On
  the other machine the player pauses, as after a handoff; nothing is
  closed there.
- **A KVM switch** is the quick case of the same thing: the machine you
  switch to gets input after a pause, the one you left was used a moment
  ago. Nothing is specific to a KVM.
- **Locked:** input while NIRULOCK holds the screen offers nothing; the
  offer comes after the unlock.
- **Cost:** an alarm on the X server's `IDLETIME` counter (the SYNC
  extension). `serve` wakes up once when input stops for 30 s and once at
  the next input, nothing in between, and only while a peer is paired and
  continue is on. The look around runs on one short thread; the
  notification goes to the session bus (`org.freedesktop.Notifications`:
  NIRUNOTIFY or any other server). In the end-to-end test the notification
  is up a few milliseconds after the input.

In `~/.config/nirulink/config`:

```
continue = on           # default; off: this machine neither offers nor tells its peers anything
continue_window = 30    # minutes (1 to 1440): how recently the other machine must have been used
fleet = on              # default; off: no fleet pairing with this machine (see Fleet pairing)
```

The session log has a line per offer (`continue: offering from void3:
...`), per return with nothing new (`back after 95 s; void3 was used 4 s
ago, nothing new there`) and per Continue (`from void3: niruamp took the
track; opened the tab; opened ~/Notes/plan.md in nirunote`).

## Browser

Helium (and any Chromium) hands its windows and tabs over, and keeps its
pinned tabs in step ([Pinned tabs](#pinned-tabs)), through two small parts
that come with NIRULINK:

- **`extension/`**: a Manifest V3 extension with the permissions `tabs` and
  `nativeMessaging` only: no host permissions, no content scripts, no
  remote code, no network. It is kept out of private windows
  (`"incognito": "not_allowed"`) and drops any window marked private before
  it answers. Its id, `nadfcmhjemdlhmpjdhdboieaamnfggka`, is pinned by the
  public key in its manifest.
- **`nirulink-browser`**: its native-messaging host. The browser starts it
  when the extension connects, and it lives exactly as long as the browser.
  It listens on `$XDG_RUNTIME_DIR/nirulink-browser/<browser pid>.sock`
  (directory 0700, socket 0600, peer uid checked) and speaks the app
  contract there: `handoff.dump` and `handoff.restore`, in the same frames
  as the rest of NIRULINK. One thread, `poll()` without a timeout: idle it
  never wakes up.

On the **source**, `serve` asks every connected browser for its windows
(within 250 ms), ties each to its X window (the browser's process id, then
the active tab's title, then the order) and blanks the title of any window
of that browser the extension did not report, which is how a private window
looks from outside. A target that does not ask for `browser` (NIRULINK
0.1.0) gets the layout only.

What a window carries: its state (normal, maximized, minimized, fullscreen),
position and size, and per tab the address, title, pinned, active and its
group (title and colour only if the extension is given the `tabGroups`
permission, which it does not ask for now). Only `http`, `https` and `file`
addresses travel, without user names or passwords; new-tab pages travel
empty; browser, extension, `data:`, `blob:` and `javascript:` pages stay
home. Helium shows its pinned tabs in every window, so a pinned address
travels once. Both ends cap counts and sizes (64 windows, 500 tabs per
window, 2000 in all, 8 KiB per address, under 1 MiB in all).

On the **target**, the browser windows leave the layout layer and the
browser opens them itself:

- **The browser runs here with the extension:** it opens every window in
  order; each takes a NIRUWM placement by the browser's process id as it
  maps, so it opens on its workspace and screen at once.
- **It does not run:** it is started with the first window's addresses (that
  window opens in its place straight away); its extension connects about a
  second later, gives that window its pinned tabs, groups and active tab,
  and opens the others.
- **No extension here:** each window is opened with `--new-window` and its
  addresses, placed by class in order; pinned tabs, groups and the active
  tab are lost, and the handoff says so.

Nothing on the target is closed or replaced. `--dry-run` lists the browser
windows it would open.

### Pinned tabs

Helium's pinned tabs are the same on every paired machine (othala, void3,
niruxwork: any machines paired with `nirulink trust`), with no server in
between: the machines tell each other over the same authenticated
connection as a handoff.

- **Pin a tab** on one machine: it opens on the others, pinned, in the
  background (no tab is reloaded, nothing takes the focus), in the first
  normal window, after the pinned tabs already there. Helium then shows it
  in every window, as it does with any pinned tab.
- **Unpin it** (or close it, in a browser that lets you close a pinned tab)
  on one machine: it is unpinned and closed on the others.
- **Every page once.** A page pinned on several machines, or pinned again,
  is one page. Addresses are compared without what does not matter: the
  scheme and host in lower case, no default port (`:80`, `:443`), no
  `#fragment`, no trailing slash on a path, an empty path as `/`. The path
  and the query stay as they are (`/a?x=1` and `/a?x=2` are two pages). The
  page opens at the address it was pinned with, fragment included.
  NIRULINK never opens a second tab for a page that is pinned already, and
  never closes a tab you pinned yourself: if you pin a page that is already
  pinned, you have two tabs of it until you unpin one (that is no unpin of
  the page).
- **Order:** pages open in the order they were first pinned, each after the
  pinned tabs that are there; tabs that are already open never move.
- **Machines that are off or asleep catch up:** when `serve` starts (with
  the session), right after a wake from sleep, and every five minutes for a
  machine that came online in the meantime. `nirulink pins sync` does it at
  once. A pinned tab that navigated stays the same page: after a restart
  of the browser it is recognised by the address it had last, or as a page
  under a pinned address of its site.
- **Closing a window, or quitting the browser, unpins nothing.** A pinned
  page whose tabs all went with a closed window opens again in a window
  that is left. With no normal window open (or Helium not running), nothing
  is opened; the pages come when Helium starts and its extension connects.
- **Only normal windows:** private windows never take part, and web-app
  windows (NIRUWEBAPP, `--app`) neither report their tabs nor get pinned
  tabs.
- **Only web pages and files:** `http`, `https` and `file` addresses up to
  2 KiB, without user names or passwords. Pinned browser pages
  (`chrome://...`) and longer addresses stay on their machine. At most 200
  pinned pages.

How it decides: each machine keeps, per page, whether it is pinned or was
unpinned (a tombstone), stamped with a hybrid logical clock (the wall clock
in milliseconds, a counter, and a random node id that breaks ties). Two
machines exchange their whole list and keep, per page, the newer stamp. A
machine's clock moves past every stamp it has seen, so a change made after
seeing another one always wins, even when the wall clocks disagree: a wrong
clock can neither undo a later edit nor make tabs flap. Stamps more than a
day ahead of the local clock are ignored. Tombstones are forgotten after 30
days: a machine that was offline longer than that and still has the page
pinned pins it again for all.

In `~/.config/nirulink/config`:

```
pinned_tabs = on        # default; off: this machine keeps its pinned tabs to itself
```

`nirulink pins off` and `nirulink pins on` write that line. While it is off,
nothing is opened or closed here and nothing is sent or taken; what you pin
and unpin meanwhile is still noted, so turning it on later does not undo it.

The state is in `~/.local/state/nirulink/pins.json` (0600). `serve` logs
what it does to the session log, one line per change (`pinned tabs: 1
pinned, 0 unpinned here`, `pinned tabs: void3: took its changes`, `opened
1, closed 0 in browser 4242`, and why a machine could not be reached, once).

Each machine must be paired with at least one other that is online when it
is: pages travel on from machine to machine, so othala, void3 and niruxwork
need not all be paired with each other, but pairing each with each is the
quickest. A machine with an older NIRULINK is skipped (once, in the log).

### Installation (per user, no sudo, no developer mode)

Helium reads both files from its user data directory,
`~/.config/net.imput.helium` (Chromium: `~/.config/chromium`); it uses
Chromium's system paths too (`/etc/chromium/...`). `nirulink-browser
install` writes them, idempotently, and only when their content changes:

```
~/.config/net.imput.helium/NativeMessagingHosts/net.nirucon.nirulink.json
    {"name": "net.nirucon.nirulink", "path": "<host>", "type": "stdio",
     "allowed_origins": ["chrome-extension://nadfcmhjemdlhmpjdhdboieaamnfggka/"]}
~/.config/net.imput.helium/External Extensions/nadfcmhjemdlhmpjdhdboieaamnfggka.json
    {"external_crx": "<crx>", "external_version": "<NIRULINK version>"}
```

At its next start Helium installs the packed extension from `<crx>`,
enabled, without a prompt and without developer mode, and updates it when
the version changes (verified with Helium 0.22.6.1, Chromium 158, in a
throwaway profile, over restarts). The owner can still remove it in the
browser; an external extension removed there stays removed. What NIRUX
does:

1. Ship `nirulink-browser` and `nirulink-extension.crx` with NIRULINK (two
   more release assets).
2. On install and update, after the generation is active:
   `nirulink-browser install --host "$BIN/nirulink-browser" --crx PATH`
   with a path that stays valid across generations. No sudo.
3. On removal: `nirulink-browser install --remove`.
4. Tell the owner to restart Helium once (as for the Microsoft 365 policy).

**Alternative, stricter (needs sudo, not needed):** a managed policy
installs the extension so that it cannot be removed in the browser. Also
verified (in a private mount namespace, `/etc` untouched):

```
/etc/chromium/policies/managed/nirux-nirulink.json
    {"ExtensionInstallForcelist":
      ["nadfcmhjemdlhmpjdhdboieaamnfggka;file:///usr/local/share/nirulink/updates.xml"]}
/usr/local/share/nirulink/updates.xml   (gupdate manifest: codebase file:///usr/local/share/nirulink/nirulink-extension.crx)
/usr/local/share/nirulink/nirulink-extension.crx
```

NIRUX would write these the way it writes `nirux-m365.json`
(`write_binary`, ownership record, idempotent). The policy also applies to
Chromium where it is installed.

### The packed extension (CRX)

`tools/pack-crx.py` packs `extension/` into a CRX3 file signed with the
extension key, with only python3 and openssl (no browser), deterministically:

```sh
python3 -I tools/pack-crx.py --key KEY.pem --out nirulink-extension.crx extension/
```

The private key is not in this repository; the public half in
`extension/manifest.json` pins the id, and the script refuses another key.
The release workflow packs it from the `NIRULINK_EXTENSION_KEY` secret.

## Building and tests

```sh
cargo build --release --workspace
cargo build --release --workspace --target x86_64-unknown-linux-musl   # what a release ships
cargo test --workspace      # protocol, contract, files, clipboard filter, whois table, pairing CLI, browser contract, pinned-tab merge, fleet and continue rules, D-Bus
# The layout and files layers, and pinned tabs between two serves (in CI too):
NIRUWM_BIN=/path/to/niruwm cargo test --release --test e2e --test files_e2e --test pins_e2e \
    --test fleet_e2e --test continue_e2e -- --ignored \
    a_session_moves_between_two_displays files_follow_a_handoff pinned_tabs_follow_between_two_machines \
    the_fleet_pairs_both_ways_on_tailscale_identity the_target_offers_to_continue_and_continues_on_request
# Local only: they need NIRUTERM 0.4, NPLAY 2.1, mpv, ffmpeg, xclip and Helium.
NIRUWM_BIN=… NIRUTERM_BIN=… NPLAY_BIN=… cargo test --release --test e2e content_moves -- --ignored
NIRUWM_BIN=… cargo test --release --test browser_e2e -- --ignored
cargo test --release -p nirulink-browser --test helium -- --ignored
NIRUWM_BIN=… NIRUTERM_BIN=… NPLAY_BIN=… cargo test --release --test combined_e2e -- --ignored
cargo test --release --test pins_e2e -- --ignored pinned_tabs_in_real_helium   # needs Helium, Xvfb, xdotool
```

`pins_e2e` runs two `serve` on loopback, each with its own fake LocalAPI
(the other is a paired, online peer), home, state and runtime directory,
on two private Xvfb displays (`NIRULINK_PINS_DISPLAYS`, default
`:116 :117`); the second machine's clock runs an hour behind
(`NIRULINK_TEST_CLOCK_SKEW_MS`, honoured only with the loopback bind).
`pinned_tabs_follow_between_two_machines` gives each a small fake browser
that plays the extension and its host: a pin goes over once, a pin of the
same page adds nothing, an unpin made by the slow clock still wins and
closes the tab on the other side, a machine whose serve was down catches up
when it starts, a peer offline in Tailscale is not tried and gets the pin
from `nirulink pins sync`, `pinned_tabs = off` keeps a machine out until it
is on again, and serve stays asleep when idle.
`pinned_tabs_in_real_helium` does it with Helium and the extension on both
sides: two pinned tabs go over in the background (the active tabs and the
focus stay, a web-app window gets nothing), an unpin through Helium's tab
menu goes over, and quitting and restarting Helium unpins and doubles
nothing.

Measured on urdr (Core i7-11700K, other builds running; release glibc
builds, Helium 0.23.4.1): a pin reached the other serve's browser in about
100 ms with the fake browser and 0.66 s from Helium to Helium (the
extension waits half a second to gather a burst of changes); a serve that
starts catches up in about 100 ms; serve idles at 0 wakeups and 3.4 to
3.5 MB RSS after the sync (glibc).

`fleet_e2e` runs `nirulink trust --fleet` against a real serve on one
private Xvfb (`NIRULINK_FLEET_DISPLAY`, default `:120`), with fake
LocalAPIs that answer `whois` per address (`NIRULINK_TEST_PEERS` names a
loopback address per StableID, loopback only): the list, no, yes (both
files, 0600, the hand-made pairings kept), again (nothing to do), a peer
whose own `whois` of the caller says another user or a tagged node, an
address that answers as another node, `fleet = off`, and tagged, shared
and other users' nodes that are never listed.

`continue_e2e` runs two serves on two private Xvfb displays
(`NIRULINK_CONTINUE_DISPLAYS`, default `:118 :119`) with a private
`dbus-daemon` and a fake notification server on the target, fake NIRUAMP
and NIRUNOTE contract apps and a fake browser host on the source, fake
`xdg-open`, `nirunote` and `niruamp` programs on the target's PATH, input
from `xdotool` and the idle threshold at 1.5 s (`NIRULINK_TEST_IDLE_MS`,
loopback bind only): one notification with all three items, nothing done
before Continue; Continue (the tab, the track at the second it is at then,
both files fetched, the note opened, the source's player paused); nothing
new, no notification; a new tab alone; a dismissed offer; no offer while
locked and one after the unlock; NIRUAMP started with the state when no
player runs; `continue = off` on either side; serve at 0 wakeups when idle.

The serve budget (under 3 MB RSS) holds for the static binary; the tests
check it there (`--target x86_64-unknown-linux-musl`) and hold a glibc build
to its heap (under 1 MB), since glibc maps some 1.5 MB more of shared
libraries.

The browser tests run real Helium (`/opt/helium/helium`, or
`NIRULINK_HELIUM`) in throwaway profiles (a temporary HOME, `--user-data-dir`
inside it, local pages from a loopback server, no network) on two private
Xvfb displays (`NIRULINK_BROWSER_DISPLAYS` / `NIRULINK_E2E_DISPLAYS`, default
`:114 :115`), and kill every process they start. `helium` moves 30 tabs
in three windows (pinned tabs, groups, active tabs) and a private window
from one profile to another; with `NIRULINK_EXTENSION_KEY` set the second
profile gets the packed extension the way NIRUX installs it.
`browser_e2e` runs a whole handoff with NIRUWM on both sides, once with
Helium not running on the target and once with it running.

Measured on othala (release builds, Helium 0.22.6.1): a dump of 30 tabs in
three windows takes 12 to 17 ms (31 ms at most of 20), 3.8 KB of JSON; the
host takes 0.6 MB RSS as the released static binary (2.4 MB as a glibc
build) and 0 wakeups when idle; a restore of 30 tabs into a running Helium
answers in 0.55 s. A whole handoff of three browser windows (11 tabs)
placed all of them after 0.47 to 0.74 s with Helium running on the target,
and after 1.5 to 2.4 s when the handoff had to start it (othala under the
load of other builds).

The end-to-end tests run two private Xvfb displays (`NIRULINK_E2E_DISPLAYS`
and `NIRULINK_E2E_CONTENT_DISPLAYS` pick them), each with its own NIRUWM
0.39 or later, a fake LocalAPI on a Unix socket, `serve` on 127.0.0.1 and
`handoff` on the other display. The layout test checks workspaces,
rectangles, shown workspace, focus, idle wakeups, RSS and the refusals.
`files_e2e` moves a set of files with separate homes (some present, some
changed, some new, one over the cap, and hostile paths), measures the
throughput and checks that an idle serve stays small and asleep. The content
test moves NPLAY at its second, NIRUTERM's folders and the clipboard, and
keeps a secret on the clipboard at home. `combined_e2e` runs one handoff
with every layer and checks that NPLAY plays the conflict copy of its
changed file.

## Licence

MIT
