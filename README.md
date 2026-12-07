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

Phase 1 of the handoff design is the **layout layer**: programs are started
again from their command lines and placed by NIRUWM. Phase 4 adds the
**browser**: Helium's windows come back with their tabs (pinned tabs, tab
groups and the active tab included), through a small extension and its
native-messaging host, `nirulink-browser` (see [Browser](#browser)). The
content of other programs (the song and position, the terminal folder, the
open notes) follows through the per-app contract.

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

nirulink-browser install --host PATH --crx PATH   # register host and extension (no sudo)
nirulink-browser install --remove
nirulink-browser status             # browsers with the extension connected
nirulink-browser dump               # what a handoff would take from the browser (JSON)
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
  file names or URLs. With the browser extension: for each browser window its
  state, position and size, and for each tab its address, title, pinned,
  active and group (see [Browser](#browser)).
- **What is never sent:** window contents, terminal scrollback, clipboard,
  files, environment variables, keys or passwords; from the browser no
  cookies, history, form data, page content, and nothing of a private
  (incognito) window, not even its title. The target starts the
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
| A web page or another extension talks to the host | The host's manifest allows only the NIRULINK extension's id (pinned by its key); the host also checks the origin it is started with. The extension has no content scripts and accepts no outside messages. |
| Another local user or program reaches the host's socket | It lives in `$XDG_RUNTIME_DIR/nirulink-browser` (0700, the socket 0600) and the host checks the peer's uid. Programs of the same user can already read the browser profile. |
| A paired peer sends hostile tab data | Only `http`, `https` and `file` addresses are opened, without user names or passwords in them; counts and sizes are capped; the extension only opens tabs, it never runs anything. |
| The test overrides | `NIRULINK_TEST_BIND` and `NIRULINK_TEST_PEER` take loopback addresses only, and a real tailscaled answers `whois` for loopback with "unknown", so they let nobody in. |

## Browser

Helium (and any Chromium) hands its windows and tabs over through two small
parts that come with NIRULINK:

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
cargo build --release
cargo build --release --target x86_64-unknown-linux-musl   # what a release ships
cargo test --workspace                    # protocol, whois decision table, pairing CLI, browser contract
NIRUWM_BIN=/path/to/niruwm cargo test --release --test e2e -- --ignored
cargo build --release --workspace
cargo test --release -p nirulink-browser --test helium -- --ignored            # needs Helium
NIRUWM_BIN=/path/to/niruwm cargo test --release --test browser_e2e -- --ignored # needs Helium
```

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

The end-to-end test runs two private Xvfb displays (`:102` and `:103`, or
`NIRULINK_E2E_DISPLAYS`), each with its own NIRUWM 0.39 or later, a fake
LocalAPI on a Unix socket, `serve` on 127.0.0.1 and `handoff` on the other
display, and checks workspaces, rectangles, shown workspace, focus, idle
wakeups, RSS and the refusals.

## Licence

MIT
