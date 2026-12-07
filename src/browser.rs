//! The browser layer of a handoff: Helium's windows and tabs, through the
//! NIRULINK extension and its host, `nirulink-browser` (see
//! `nirulink_proto::browser`).
//!
//! Source: `serve` asks every connected browser for its windows, ties each
//! to its X window (same process id, then the title, then the order) and
//! blanks the title of any window of that browser the extension did not
//! report, which is how a private window looks from here.
//!
//! Target: the browser's X windows leave the layout layer; instead the
//! browser opens them itself, in order, each taking a NIRUWM placement by
//! the browser's process id. When the browser is not running it is started
//! with the first window's addresses and its extension then fixes that
//! window up and opens the rest; when the extension is not there, each
//! window is opened with `--new-window` and its addresses (tabs only:
//! pinned, groups and the active tab are lost).

use crate::launch::{self, Gate};
use crate::wm::{self, Wm};
use crate::Result;
use nirulink_proto::browser::{
    self as pb, BrowserApp, BrowserState, BrowserWindow, Request, RestoreReply, WindowEntry,
};
use nirulink_proto::{Layout, Skipped, Snapshot, Window};
use std::collections::HashSet;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long `serve` waits for one browser's dump (the contract: 150 ms to
/// answer, 300 ms for all apps).
const DUMP_TIMEOUT: Duration = Duration::from_millis(250);
/// How long a started browser may take until its extension is connected.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the browser may take to open the windows.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(20);

/// Which browser state goes with which X window: the windows of the
/// browser's process, first by title (`"<tab title> - Helium"`), then the
/// rest in order. Returns one X window id (or none) per browser window.
pub fn match_windows(layout: &[Window], pid: u32, windows: &[BrowserWindow]) -> Vec<Option<u32>> {
    let candidates: Vec<&Window> = layout.iter().filter(|w| w.pid == Some(pid)).collect();
    let mut used = vec![false; candidates.len()];
    let mut out = vec![None; windows.len()];
    for (i, b) in windows.iter().enumerate() {
        if b.title.is_empty() {
            continue;
        }
        let suffixed = format!("{} - ", b.title);
        if let Some(j) = (0..candidates.len()).find(|&j| {
            !used[j]
                && (candidates[j].title == b.title || candidates[j].title.starts_with(&suffixed))
        }) {
            used[j] = true;
            out[i] = Some(candidates[j].wid);
        }
    }
    for slot in out.iter_mut().filter(|s| s.is_none()) {
        if let Some(j) = (0..candidates.len()).find(|&j| !used[j]) {
            used[j] = true;
            *slot = Some(candidates[j].wid);
        }
    }
    out
}

/// Source: the `apps` entries of every connected browser. Titles of that
/// browser's X windows that no reported window explains are blanked.
pub fn dump_all(layout: &mut Layout) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for (pid, path) in pb::sockets() {
        let Ok(mut app) =
            pb::call::<BrowserApp>(&path, &Request::Dump { v: pb::VERSION }, DUMP_TIMEOUT)
        else {
            continue;
        };
        if app.app != "browser" || app.error.is_some() {
            continue;
        }
        // The socket's name is the browser's process id; the host says the
        // same, but the name is what this user's directory vouches for.
        app.pid = pid;
        let mut windows: Vec<BrowserWindow> = app.windows.into_iter().map(|e| e.state).collect();
        pb::sanitize(&mut windows);
        let wids = match_windows(&layout.windows, pid, &windows);
        let known: HashSet<u32> = wids.iter().flatten().copied().collect();
        for w in layout
            .windows
            .iter_mut()
            .filter(|w| w.pid == Some(pid) && !known.contains(&w.wid))
        {
            w.title.clear();
        }
        app.windows = windows
            .into_iter()
            .zip(wids)
            .map(|(state, wid)| WindowEntry { wid, state })
            .collect();
        // Through bytes rather than `to_value`: the byte serializer is in
        // the binary anyway, a `Value` one would add its own copy.
        if let Ok(v) = serde_json::to_vec(&app).and_then(|b| serde_json::from_slice(&b)) {
            out.push(v);
        }
    }
    out
}

/// Target: one browser's windows to open, each with the source window it
/// was (for its place).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Restore {
    pub browser: String,
    /// The program to start when the browser is not running here.
    pub program: Option<String>,
    pub windows: Vec<(BrowserWindow, Window)>,
}

/// Target: take the browser windows out of the layout layer. Returns the
/// layout that is left, the browsers to restore, and the browser windows
/// that are skipped (a window of a browser whose extension did not report
/// it: private, or not a tab window).
pub fn split(snapshot: &Snapshot) -> (Layout, Vec<Restore>, Vec<Skipped>) {
    let mut layout = snapshot.layout.clone();
    let mut restores = Vec::new();
    let mut skipped = Vec::new();
    let fallback_tag = snapshot
        .layout
        .monitors
        .iter()
        .find(|m| m.index == snapshot.layout.focused_monitor)
        .map_or(0, |m| m.active_tag);
    for value in &snapshot.apps {
        if value.get("app").and_then(|a| a.as_str()) != Some("browser") {
            continue;
        }
        // Through bytes, as in `dump_all`.
        let Ok(app) =
            serde_json::to_vec(value).and_then(|b| serde_json::from_slice::<BrowserApp>(&b))
        else {
            continue;
        };
        if app.app != "browser" {
            continue;
        }
        let mine: Vec<Window> = layout
            .windows
            .iter()
            .filter(|w| w.pid == Some(app.pid))
            .cloned()
            .collect();
        let mut r = Restore {
            browser: app.browser.clone(),
            program: mine.iter().find_map(source_program),
            windows: Vec::new(),
        };
        let mut covered = HashSet::new();
        for entry in app.windows {
            let mut one = vec![entry.state];
            pb::sanitize(&mut one);
            let Some(state) = one.pop() else { continue };
            let place = entry
                .wid
                .and_then(|wid| mine.iter().find(|w| w.wid == wid))
                .cloned()
                .unwrap_or_else(|| Window {
                    tag: fallback_tag,
                    monitor: snapshot.layout.focused_monitor,
                    ..Default::default()
                });
            covered.insert(place.wid);
            r.windows.push((state, place));
        }
        for w in &mine {
            if !covered.contains(&w.wid) {
                skipped.push(Skipped {
                    what: if w.class.is_empty() {
                        app.browser.clone()
                    } else {
                        w.class.clone()
                    },
                    reason: "a browser window the extension did not report (private, or not a tab window)".into(),
                });
            }
        }
        layout.windows.retain(|w| w.pid != Some(app.pid));
        if !r.windows.is_empty() {
            restores.push(r);
        }
    }
    (layout, restores, skipped)
}

/// A short label for progress and the DONE report.
pub fn label(browser: &str, w: &BrowserWindow) -> String {
    let name = if browser.is_empty() {
        "browser"
    } else {
        browser
    };
    format!(
        "{name} ({} tab{})",
        w.tabs.len(),
        if w.tabs.len() == 1 { "" } else { "s" }
    )
}

/// `$XDG_RUNTIME_DIR/nirulink-browser`, created private if missing.
fn socket_dir() -> Option<PathBuf> {
    let dir = pb::socket_dir()?;
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    (m.is_dir() && m.uid() == uid && m.permissions().mode() & 0o077 == 0).then_some(dir)
}

/// A browser here with the extension connected: its pid and socket.
pub fn live_host() -> Option<(u32, PathBuf)> {
    socket_dir()?;
    pb::sockets()
        .into_iter()
        .rev()
        .find(|(_, p)| std::os::unix::net::UnixStream::connect(p).is_ok())
}

/// Wait for a host to connect, while `child` (a browser we started) runs.
/// The child ending early means it handed its command line to a browser
/// that was already running without the extension: no point waiting.
fn wait_for_host(child: u32, timeout: Duration) -> Option<(u32, PathBuf)> {
    let dir = socket_dir()?;
    // SAFETY: inotify on a directory path; the descriptor is closed below.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd >= 0 {
        if let Ok(p) =
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dir.as_os_str()))
        {
            unsafe { libc::inotify_add_watch(fd, p.as_ptr(), libc::IN_CREATE | libc::IN_MOVED_TO) };
        }
    }
    let deadline = Instant::now() + timeout;
    let found = loop {
        if let Some(h) = live_host() {
            break Some(h);
        }
        // SAFETY: plain waitpid with WNOHANG on our own child.
        let r = unsafe { libc::waitpid(child as i32, std::ptr::null_mut(), libc::WNOHANG) };
        if r == child as i32 {
            break None;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break None;
        }
        // The inotify event wakes us when a socket appears; the short cap
        // notices the child ending.
        wm::wait_readable(fd, left.min(Duration::from_millis(100)));
        let mut buf = [0u8; 1024];
        // SAFETY: draining into a live buffer.
        while fd >= 0 && unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    };
    if fd >= 0 {
        // SAFETY: our own descriptor.
        unsafe { libc::close(fd) };
    }
    found
}

/// The browser program to start here: its name on `PATH` first (Helium's
/// `/bin/helium` wrapper sets up its libraries), else the path the source
/// ran.
fn program(r: &Restore) -> Option<PathBuf> {
    let path = r.program.as_deref()?;
    let name = Path::new(path).file_name()?.to_str()?;
    launch::resolve(name).or_else(|| launch::resolve(path))
}

/// What the source ran: the executable, else the command's first word.
/// Chromium rewrites its process title, so `/proc/PID/cmdline` of the
/// browser is one string with every argument in it.
fn source_program(w: &Window) -> Option<String> {
    w.exe.clone().filter(|e| !e.is_empty()).or_else(|| {
        let argv0 = w.command.as_ref()?.first()?;
        argv0.split(' ').next().map(str::to_string)
    })
}

fn placement(pid: Option<u32>, w: &Window) -> wm::Placement {
    wm::Placement {
        pid,
        class: (!w.class.is_empty()).then(|| w.class.clone()),
        instance: (!w.instance.is_empty()).then(|| w.instance.clone()),
        monitor: w.monitor,
        tag: w.tag,
        floating: w.floating,
        fullscreen: w.fullscreen,
        geometry: w.floating.then_some(w.geometry),
        focused: w.focused,
    }
}

/// What a browser restore did.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Windows to wait for: (pid or 0, class, instance, label).
    pub expected: Vec<(u32, String, String, String)>,
    pub skipped: Vec<Skipped>,
    /// Plain notes for the progress output.
    pub notes: Vec<String>,
}

/// The addresses to start a window with; a new-tab page is named.
fn urls(b: &BrowserWindow) -> impl Iterator<Item = String> + '_ {
    b.tabs.iter().map(|t| {
        if t.url.is_empty() {
            "chrome://newtab/".to_string()
        } else {
            t.url.clone()
        }
    })
}

/// Is the NIRULINK host registered for this browser here? Without it the
/// extension cannot connect, so there is nothing to wait for.
fn extension_installed(exe: &Path) -> bool {
    let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
    else {
        return false;
    };
    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let dirs: &[&str] = match name {
        "helium" => &["net.imput.helium"],
        "chromium" | "chromium-browser" => &["chromium"],
        _ => &["net.imput.helium", "chromium"],
    };
    dirs.iter().any(|d| {
        config
            .join(d)
            .join("NativeMessagingHosts")
            .join(format!("{}.json", pb::HOST_NAME))
            .is_file()
    })
}

/// Target: open one browser's windows. `windows` are already mapped onto
/// this machine's screens and workspaces.
///
/// - The browser runs here with the extension: it opens every window, each
///   placed by the browser's process id as it maps.
/// - It does not run: it is started with the first window's addresses (that
///   window opens in its place at once), then its extension connects and
///   gives that window its pinned tabs, groups and active tab and opens
///   the others.
/// - No extension here: every window is opened with `--new-window` and its
///   addresses, placed by class in order.
pub fn restore(wm: &Wm, r: &Restore, timeout: Duration) -> Result<Outcome> {
    let mut out = Outcome::default();
    if r.windows.is_empty() {
        return Ok(out);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let name = if r.browser.is_empty() {
        "browser"
    } else {
        r.browser.as_str()
    };
    let skip = |out: &mut Outcome, from: usize, reason: &str| {
        for (b, _) in &r.windows[from..] {
            out.skipped.push(Skipped {
                what: label(name, b),
                reason: reason.into(),
            });
        }
    };
    let place = |placements: Vec<wm::Placement>| -> Result<()> {
        if !placements.is_empty() {
            wm.place(&wm::PlaceRequest {
                v: 1,
                timeout_ms: timeout.as_millis() as u64,
                placements,
                view: Vec::new(),
                focus_monitor: None,
            })?;
        }
        Ok(())
    };
    let exe = program(r);
    let mut host = live_host();
    // Windows from the front that are already on their way.
    let mut started = 0;
    if host.is_none() {
        let Some(exe) = exe.as_ref() else {
            skip(&mut out, 0, "not installed");
            return Ok(out);
        };
        let (b, w) = &r.windows[0];
        let mut argv = vec![exe.to_string_lossy().into_owned()];
        argv.extend(urls(b));
        let mut gate = Gate::new()?;
        let child = gate.spawn(exe, &argv, &home, &[])?;
        // A fresh browser is the process we forked; a browser that already
        // runs (without the extension) takes the window by class.
        place(vec![placement(Some(child), w)])?;
        gate.open()?;
        out.expected
            .push((child, w.class.clone(), w.instance.clone(), label(name, b)));
        started = 1;
        if extension_installed(exe) {
            host = wait_for_host(child, START_TIMEOUT);
        }
    }
    if let Some((pid, path)) = host {
        place(
            r.windows[started..]
                .iter()
                .map(|(_, w)| placement(Some(pid), w))
                .collect(),
        )?;
        let state = BrowserState {
            windows: r.windows.iter().map(|(b, _)| b.clone()).collect(),
            adopt_first: started == 1,
        };
        match pb::call::<RestoreReply>(
            &path,
            &Request::Restore {
                v: pb::VERSION,
                state,
            },
            RESTORE_TIMEOUT,
        ) {
            Ok(reply) if reply.ok => {
                let opened = reply.opened as usize;
                for (i, (b, w)) in r.windows.iter().enumerate().skip(started) {
                    if i < opened {
                        out.expected.push((
                            pid,
                            w.class.clone(),
                            w.instance.clone(),
                            label(name, b),
                        ));
                    } else {
                        out.skipped.push(Skipped {
                            what: label(name, b),
                            reason: "the browser did not open it".into(),
                        });
                    }
                }
            }
            Ok(reply) => skip(
                &mut out,
                started,
                &format!("the browser refused: {}", reply.error),
            ),
            Err(e) => skip(
                &mut out,
                started,
                &format!("the browser did not answer: {e}"),
            ),
        }
        return Ok(out);
    }

    // No extension here: the windows from their addresses.
    let Some(exe) = exe else {
        skip(&mut out, started, "not installed");
        return Ok(out);
    };
    out.notes.push(format!(
        "{name}: the NIRULINK extension is not connected here; tabs only, without pinned tabs, groups or the active tab (nirux update installs it; then restart {name})"
    ));
    let mut gate = Gate::new()?;
    let mut placements = Vec::new();
    for (b, w) in &r.windows[started..] {
        let mut argv = vec![exe.to_string_lossy().into_owned(), "--new-window".into()];
        argv.extend(urls(b));
        match gate.spawn(&exe, &argv, &home, &[]) {
            Ok(_) => {
                // The window belongs to the running browser, not to this
                // process: placed by class, in order.
                placements.push(placement(None, w));
                out.expected
                    .push((0, w.class.clone(), w.instance.clone(), label(name, b)));
            }
            Err(e) => out.skipped.push(Skipped {
                what: label(name, b),
                reason: format!("could not start: {e}"),
            }),
        }
    }
    place(placements)?;
    gate.open()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nirulink_proto::browser::BrowserTab;
    use nirulink_proto::Monitor;

    fn xwin(wid: u32, pid: u32, title: &str) -> Window {
        Window {
            wid,
            pid: Some(pid),
            class: "helium".into(),
            title: title.into(),
            // As Chromium shows it: one string.
            command: Some(vec!["/opt/helium/helium --user-data-dir=/x/y --flag".into()]),
            tag: wid % 10,
            ..Default::default()
        }
    }

    fn bwin(title: &str, urls: &[&str]) -> BrowserWindow {
        BrowserWindow {
            state: "normal".into(),
            title: title.into(),
            tabs: urls
                .iter()
                .enumerate()
                .map(|(i, u)| BrowserTab {
                    url: u.to_string(),
                    title: title.into(),
                    active: i == 0,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn browser_windows_find_their_x_windows_by_pid_title_and_order() {
        let layout = vec![
            xwin(1, 50, "Mail - Helium"),
            xwin(2, 99, "News - Other"),
            xwin(3, 50, "Docs - Helium"),
            xwin(4, 50, "Untitled - Helium"),
        ];
        let windows = vec![
            bwin("Docs", &["https://d/"]),
            bwin("Changed meanwhile", &["https://x/"]),
            bwin("Mail", &["https://m/"]),
        ];
        assert_eq!(
            match_windows(&layout, 50, &windows),
            vec![Some(3), Some(4), Some(1)]
        );
        // More browser windows than X windows: the rest have none.
        let more = vec![bwin("A", &["https://a/"]), bwin("B", &["https://b/"])];
        assert_eq!(match_windows(&layout[..1], 50, &more), vec![Some(1), None]);
    }

    #[test]
    fn split_takes_browser_windows_out_of_the_layout_and_skips_unreported_ones() {
        let app = BrowserApp {
            app: "browser".into(),
            v: 1,
            browser: "helium".into(),
            pid: 50,
            windows: vec![
                WindowEntry {
                    wid: Some(3),
                    state: bwin("Docs", &["https://d/", "chrome://settings"]),
                },
                WindowEntry {
                    wid: None,
                    state: bwin("Lost", &["https://l/"]),
                },
                WindowEntry {
                    wid: Some(1),
                    state: BrowserWindow {
                        incognito: true,
                        ..bwin("Secret", &["https://s/"])
                    },
                },
            ],
            error: None,
        };
        let snapshot = Snapshot {
            layout: Layout {
                focused_monitor: 0,
                monitors: vec![Monitor {
                    active_tag: 6,
                    ..Default::default()
                }],
                windows: vec![
                    xwin(1, 50, ""),
                    xwin(2, 99, "Other program"),
                    xwin(3, 50, "Docs - Helium"),
                ],
                ..Default::default()
            },
            apps: vec![
                serde_json::to_value(&app).unwrap(),
                serde_json::json!({"app": "music", "pid": 99}),
            ],
            ..Default::default()
        };
        let (layout, restores, skipped) = split(&snapshot);
        assert_eq!(
            layout.windows.iter().map(|w| w.wid).collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(restores.len(), 1);
        let r = &restores[0];
        assert_eq!(r.program.as_deref(), Some("/opt/helium/helium"));
        assert_eq!(r.windows.len(), 2);
        assert_eq!(r.windows[0].1.wid, 3);
        assert_eq!(r.windows[0].1.tag, 3);
        assert_eq!(r.windows[0].0.tabs.len(), 1, "a browser page stays home");
        // No X window known: the shown workspace of the focused screen.
        assert_eq!(r.windows[1].1.tag, 6);
        // Window 1 (the private one) is not restored, only named.
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].reason.contains("did not report"));
    }

    #[test]
    fn serve_blanks_titles_of_windows_the_extension_did_not_report() {
        // dump_all with no XDG_RUNTIME_DIR sockets finds nothing and leaves
        // the layout alone.
        let mut layout = Layout {
            windows: vec![xwin(1, 50, "Secret - Helium")],
            ..Default::default()
        };
        let before = layout.clone();
        std::env::set_var("XDG_RUNTIME_DIR", "/nonexistent-nirulink-test");
        assert!(dump_all(&mut layout).is_empty());
        assert_eq!(layout, before);
    }
}
