//! The app layer on the source: find the contract apps behind the session's
//! windows, ask them all for their state in parallel within the budget, keep
//! only file references that are safe to name, and tell the apps when the
//! target took their state (`handoff.done`: media pauses unless `--keep`).
//!
//! An app is found by its socket, `$XDG_RUNTIME_DIR/nirulink/app/<pid>.sock`
//! (see `nirulink_proto::contract`): it belongs to a window when its process
//! is the window's `_NET_WM_PID` or a child of it (a player in a terminal).
//! Nothing is started and no file is read that an app did not name.

use nirulink_proto::contract::{self, Dump};
use nirulink_proto::{AppState, Layout, PathEntry};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// At most this many contract apps are asked in one handoff.
const MAX_APPS: usize = 64;
/// At most this many file references are passed on.
const MAX_PATHS: usize = 4096;
/// The most app state one snapshot carries (the frame cap is 16 MiB).
const MAX_STATE_TOTAL: usize = 8 << 20;

/// A contract app found behind a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub pid: u32,
    pub window_pid: u32,
    pub depth: u32,
    /// The program's file name (from `/proc/PID/exe`), for the categories.
    pub exe: String,
    pub socket: PathBuf,
}

fn own_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

/// The parent of `pid`, from `/proc/PID/stat` (the command name may hold
/// spaces and parentheses, so read after the last `)`).
pub fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

fn exe_name(pid: u32) -> String {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| {
            p.file_name().map(|n| {
                n.to_string_lossy()
                    .trim_end_matches(" (deleted)")
                    .to_string()
            })
        })
        .unwrap_or_default()
}

/// The contract apps in `dir` that belong to one of `window_pids`.
/// `parent_of` walks the process tree (the real one is [`parent`]).
pub fn find_with(
    dir: &Path,
    window_pids: &HashSet<u32>,
    parent_of: impl Fn(u32) -> Option<u32>,
) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let uid = own_uid();
    let mut found = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".sock"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        // Only sockets of this user (the folder is 0700 anyway).
        if !e.metadata().is_ok_and(|m| m.uid() == uid) {
            continue;
        }
        let mut cur = pid;
        for depth in 0..32u32 {
            if window_pids.contains(&cur) {
                found.push(Found {
                    pid,
                    window_pid: cur,
                    depth,
                    exe: exe_name(pid),
                    socket: e.path(),
                });
                break;
            }
            match parent_of(cur) {
                Some(p) if p > 1 && p != cur => cur = p,
                _ => break,
            }
        }
        if found.len() >= MAX_APPS {
            break;
        }
    }
    found.sort_by_key(|f| (f.window_pid, f.depth, f.pid));
    found
}

/// Ask every app for its state in parallel; whatever has not answered by
/// `deadline` is left out (its window is restored as layout only).
pub fn dump_all(found: &[Found], deadline: Instant) -> Vec<(Found, Dump)> {
    dump_all_with(found, deadline, || ()).0
}

/// [`dump_all`], running `meanwhile` on this thread while the apps answer
/// (the clipboard: no extra thread for it).
pub fn dump_all_with<T>(
    found: &[Found],
    deadline: Instant,
    meanwhile: impl FnOnce() -> T,
) -> (Vec<(Found, Dump)>, T) {
    let (tx, rx) = mpsc::channel();
    let mut asked = 0;
    for (i, f) in found.iter().enumerate() {
        let tx = tx.clone();
        let socket = f.socket.clone();
        let left = deadline.saturating_duration_since(Instant::now());
        let spawned = std::thread::Builder::new()
            .name("nirulink-dump".into())
            .stack_size(128 << 10)
            .spawn(move || {
                let r = contract::call(&socket, &contract::dump_request(), left);
                let _ = tx.send((i, r));
            });
        if spawned.is_ok() {
            asked += 1;
        }
    }
    drop(tx);
    let other = meanwhile();
    let mut out = Vec::new();
    for _ in 0..asked {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((i, Ok(v))) => {
                if v.get("ok").and_then(|o| o.as_bool()) == Some(false) {
                    continue;
                }
                if let Some(d) = Dump::from_value(&v).filter(|d| !d.app.is_empty()) {
                    out.push((found[i].clone(), d));
                }
            }
            Ok((_, Err(_))) => {}
            Err(_) => break,
        }
    }
    out.sort_by_key(|(f, _)| (f.window_pid, f.depth, f.pid));
    (out, other)
}

/// The snapshot's app entries. The window id is the one the app named when
/// the layout has it, else the first window of the app's window process.
pub fn states(dumps: &[(Found, Dump)], layout: &Layout) -> Vec<serde_json::Value> {
    let mut first_wid: HashMap<u32, u32> = HashMap::new();
    for w in &layout.windows {
        if let Some(pid) = w.pid {
            first_wid.entry(pid).or_insert(w.wid);
        }
    }
    let wids: HashSet<u32> = layout.windows.iter().map(|w| w.wid).collect();
    let mut total = 0;
    let mut out = Vec::new();
    for (f, d) in dumps {
        for w in &d.windows {
            let wid = if w.wid != 0 && wids.contains(&w.wid) {
                w.wid
            } else {
                first_wid.get(&f.window_pid).copied().unwrap_or(0)
            };
            let v = serde_json::to_value(AppState {
                app: d.app.clone(),
                pid: f.pid,
                window_pid: f.window_pid,
                wid,
                depth: f.depth,
                state: w.state.clone(),
            })
            .unwrap_or_default();
            total += serde_json::to_vec(&v).map_or(0, |b| b.len());
            if total > MAX_STATE_TOTAL {
                return out;
            }
            out.push(v);
        }
    }
    out
}

/// The files the apps named that may be offered: `~/…` only, no `..`, a
/// regular file whose real place is still under `$HOME`. Size is filled
/// in; `sha256` is left to the files layer (with its hash cache).
pub fn checked_paths(dumps: &[(Found, Dump)], home: &Path) -> Vec<PathEntry> {
    let Ok(real_home) = std::fs::canonicalize(home) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in dumps.iter().flat_map(|(_, d)| d.paths.iter()) {
        if out.len() >= MAX_PATHS {
            break;
        }
        let Some(rest) = p.strip_prefix("~/") else {
            continue;
        };
        if p.contains('\0')
            || !Path::new(rest)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            || !seen.insert(p.clone())
        {
            continue;
        }
        let Ok(real) = std::fs::canonicalize(home.join(rest)) else {
            continue;
        };
        if !real.starts_with(&real_home) {
            continue;
        }
        let Ok(m) = std::fs::metadata(&real) else {
            continue;
        };
        if !m.is_file() {
            continue;
        }
        out.push(PathEntry {
            path: p.clone(),
            sha256: String::new(),
            size: m.len(),
        });
    }
    out
}

/// Tell the apps the target restored that the handoff is over.
pub fn done(found: &[Found], restored: &[u32], target: &str, pause: bool) -> usize {
    let request = contract::Done {
        target: target.into(),
        pause,
    }
    .to_request();
    let mut told = 0;
    for f in found.iter().filter(|f| restored.contains(&f.pid)) {
        if contract::call(&f.socket, &request, Duration::from_secs(1)).is_ok() {
            told += 1;
        }
    }
    told
}

#[cfg(test)]
mod tests {
    use super::*;
    use nirulink_proto::contract::WindowState;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nirulink-apps-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn apps_are_found_behind_their_windows_and_children() {
        let d = tmp("find");
        for name in ["10.sock", "21.sock", "30.sock", "x.sock", "11.txt"] {
            std::fs::write(d.join(name), "").unwrap();
        }
        // 10 is a window's process; 21 runs in 20, a child of 10; 30 has no
        // window.
        let parents: HashMap<u32, u32> = [(21, 20), (20, 10), (10, 1), (30, 2), (2, 1)].into();
        let windows: HashSet<u32> = [10, 40].into();
        let f = find_with(&d, &windows, |p| parents.get(&p).copied());
        assert_eq!(
            f.iter()
                .map(|f| (f.pid, f.window_pid, f.depth))
                .collect::<Vec<_>>(),
            vec![(10, 10, 0), (21, 10, 2)]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_real_parent_is_read_from_proc() {
        let me = std::process::id();
        let p = parent(me).unwrap();
        assert!(p > 0 && p != me);
    }

    #[test]
    fn only_safe_files_under_home_are_offered() {
        let d = tmp("paths");
        let home = d.join("home");
        std::fs::create_dir_all(home.join("Music")).unwrap();
        std::fs::write(home.join("Music/a.flac"), "abc").unwrap();
        std::fs::write(d.join("outside"), "x").unwrap();
        std::os::unix::fs::symlink(d.join("outside"), home.join("link")).unwrap();
        let dump = Dump {
            app: "nplay".into(),
            windows: vec![],
            paths: vec![
                "~/Music/a.flac".into(),
                "~/Music/a.flac".into(),
                "~/Music".into(),
                "~/missing".into(),
                "~/link".into(),
                "~/../outside".into(),
                "/etc/passwd".into(),
                "Music/a.flac".into(),
            ],
        };
        let f = Found {
            pid: 1,
            window_pid: 1,
            depth: 0,
            exe: String::new(),
            socket: PathBuf::new(),
        };
        let p = checked_paths(&[(f, dump)], &home);
        assert_eq!(
            p,
            vec![PathEntry {
                path: "~/Music/a.flac".into(),
                sha256: String::new(),
                size: 3
            }]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn states_name_the_window_they_belong_to() {
        let layout = Layout {
            windows: vec![
                nirulink_proto::Window {
                    wid: 100,
                    pid: Some(10),
                    ..Default::default()
                },
                nirulink_proto::Window {
                    wid: 101,
                    pid: Some(10),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let f = Found {
            pid: 21,
            window_pid: 10,
            depth: 2,
            exe: "nplay".into(),
            socket: PathBuf::new(),
        };
        let d = Dump {
            app: "nplay".into(),
            windows: vec![
                WindowState {
                    wid: 0,
                    state: serde_json::json!({"a": 1}),
                },
                WindowState {
                    wid: 101,
                    state: serde_json::json!({"b": 2}),
                },
            ],
            paths: vec![],
        };
        let s = states(&[(f, d)], &layout);
        let parsed: Vec<AppState> = s
            .iter()
            .map(|v| serde_json::from_value(v.clone()).unwrap())
            .collect();
        assert_eq!(parsed[0].wid, 100);
        assert_eq!(parsed[1].wid, 101);
        assert_eq!(
            (parsed[0].pid, parsed[0].window_pid, parsed[0].depth),
            (21, 10, 2)
        );
    }

    #[test]
    fn a_slow_app_is_cut_off_at_the_deadline() {
        use std::os::unix::net::UnixListener;
        let d = tmp("slow");
        // One app answers, one never does.
        let fast = d.join("1.sock");
        let slow = d.join("2.sock");
        let lf = UnixListener::bind(&fast).unwrap();
        let _ls = UnixListener::bind(&slow).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = lf.accept().unwrap();
            let _ = contract::read_frame(&mut s, 1 << 20);
            contract::write_frame(&mut s, &Dump::one("fast", serde_json::json!({})).to_value())
                .unwrap();
        });
        let mk = |pid, socket: &Path| Found {
            pid,
            window_pid: pid,
            depth: 0,
            exe: String::new(),
            socket: socket.to_path_buf(),
        };
        let start = Instant::now();
        let out = dump_all(
            &[mk(1, &fast), mk(2, &slow)],
            start + contract::DUMP_DEADLINE,
        );
        let took = start.elapsed();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1.app, "fast");
        assert!(took < Duration::from_millis(450), "took {took:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
