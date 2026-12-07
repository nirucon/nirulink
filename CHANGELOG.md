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
