# Changelog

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
