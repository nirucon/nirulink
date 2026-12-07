# Changelog

## 0.2.0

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
