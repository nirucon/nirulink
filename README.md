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

This is phase 1 of the handoff design: the **layout layer**. Programs are
started again from their command lines and placed by NIRUWM; their content
(the song and position, the terminal folder, the open notes, browser tabs)
follows in later versions through a per-app contract.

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
nirulink serve                      # the session service (niruwm-session starts it)
```

`handoff` exits 0 when every window came back, 2 when some were skipped
(listed, for example `skipped: nirusid (not installed)`), and 1 when nothing
was restored (peer offline, not trusted, no session).

The source is never changed: no window is closed there. Options of the full
design that this version does not have yet (`--only`, `--except`,
`--lock-source`, `--back`, `--allow-locked`) are refused with a clear
message instead of being ignored.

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
- **What is never sent:** window contents, terminal scrollback, clipboard,
  files, environment variables, keys or passwords. The target starts the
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
| The test overrides | `NIRULINK_TEST_BIND` and `NIRULINK_TEST_PEER` take loopback addresses only, and a real tailscaled answers `whois` for loopback with "unknown", so they let nobody in. |

## Building and tests

```sh
cargo build --release
cargo build --release --target x86_64-unknown-linux-musl   # what a release ships
cargo test --workspace                    # protocol, whois decision table, pairing CLI
NIRUWM_BIN=/path/to/niruwm cargo test --release --test e2e -- --ignored
```

The end-to-end test runs two private Xvfb displays (`:102` and `:103`, or
`NIRULINK_E2E_DISPLAYS`), each with its own NIRUWM 0.39 or later, a fake
LocalAPI on a Unix socket, `serve` on 127.0.0.1 and `handoff` on the other
display, and checks workspaces, rectangles, shown workspace, focus, idle
wakeups, RSS and the refusals.

## Licence

MIT
