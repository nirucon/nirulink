//! The browser part of the app contract.
//!
//! Helium (and any Chromium) tells NIRULINK its windows and tabs through a
//! small extension and its native-messaging host, `nirulink-browser`. The
//! host lives as long as the browser runs and listens on
//! `$XDG_RUNTIME_DIR/nirulink-browser/<browser pid>.sock` (a directory of
//! mode 0700, a socket of mode 0600, the peer's uid checked). `serve` and
//! `handoff` speak the app contract with it, in the same frames as the rest
//! of the protocol:
//!
//! ```text
//! → {"op":"handoff.dump","v":1}
//! ← {"app":"browser","v":1,"browser":"Helium 0.22","pid":4242,"windows":[{"wid":null,"state":{…}}]}
//! → {"op":"handoff.restore","v":1,"state":{"windows":[{…}]}}
//! ← {"ok":true,"opened":2,"tabs":31}
//! ```
//!
//! What a window carries is deliberately small: per tab the address, the
//! title, pinned, active and its group; per window its state and bounds.
//! Never cookies, history, form data, scroll positions or anything from a
//! private (incognito) window. [`sanitize`] enforces that on both ends, so a
//! broken or hostile extension or peer cannot widen it.
//!
//! The small client at the end is std-only (a Unix socket, no threads), so
//! the host's command line and the daemon share it.

use crate::Geometry;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The native-messaging host name the extension connects to.
pub const HOST_NAME: &str = "net.nirucon.nirulink";
/// The extension's id, pinned by the public key in its manifest.
pub const EXTENSION_ID: &str = "nadfcmhjemdlhmpjdhdboieaamnfggka";
/// The directory under `$XDG_RUNTIME_DIR` that holds the host sockets.
pub const SOCKET_DIR: &str = "nirulink-browser";
/// The contract's version of the browser state.
pub const VERSION: u32 = 1;

/// At most this many windows, tabs per window, tabs in all, groups per
/// window, and bytes per address and title.
pub const MAX_WINDOWS: usize = 64;
pub const MAX_TABS: usize = 500;
pub const MAX_TABS_TOTAL: usize = 2000;
pub const MAX_GROUPS: usize = 64;
pub const MAX_URL: usize = 8192;
pub const MAX_TITLE: usize = 300;
/// A dump answers in under 1 MiB (the contract's budget); a restore request
/// must also fit the browser's 1 MB limit for one native message.
pub const MAX_STATE: usize = 1000 * 1000 - 4096;

/// The tab group colours Chromium knows.
const COLORS: &[&str] = &[
    "grey", "blue", "red", "yellow", "green", "pink", "purple", "cyan", "orange",
];

/// A request to the host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum Request {
    #[serde(rename = "handoff.dump")]
    Dump {
        #[serde(default)]
        v: u32,
    },
    #[serde(rename = "handoff.restore")]
    Restore {
        #[serde(default)]
        v: u32,
        #[serde(default)]
        state: BrowserState,
    },
    /// `serve` to host: the answer to a pinned-tab report, for the
    /// extension to carry out (see [`crate::pins`]). Answered with
    /// [`crate::pins::PinsReply`].
    #[serde(rename = "pins.apply")]
    PinsApply {
        #[serde(default)]
        apply: crate::pins::Apply,
    },
    /// `serve` to host: ask the extension for a fresh pinned-tab report
    /// (it goes to `serve`'s socket). Answered with
    /// [`crate::pins::PinsReply`].
    #[serde(rename = "pins.refresh")]
    PinsRefresh,
    #[serde(other)]
    Unknown,
}

/// What is restored: the windows, in the order they should open.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserState {
    pub windows: Vec<BrowserWindow>,
    /// The first window was already opened from the command line (the
    /// browser was started with its addresses): find it by them and give it
    /// its pinned tabs, groups and active tab instead of opening it again.
    pub adopt_first: bool,
}

/// The host's answer to a dump, and the browser's entry in
/// [`crate::Snapshot::apps`] (then with `wid` filled in by `serve`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserApp {
    /// Always `"browser"`: what `apps` entries are told apart by.
    pub app: String,
    pub v: u32,
    /// The browser's name and version, for messages.
    pub browser: String,
    /// The browser's process id on the source (its windows' `_NET_WM_PID`).
    pub pid: u32,
    pub windows: Vec<WindowEntry>,
    /// Set when the host could not ask the browser.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One browser window and the X window it is (as the contract has it).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowEntry {
    pub wid: Option<u32>,
    pub state: BrowserWindow,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserWindow {
    /// Reported by the extension so that both ends can drop it. A private
    /// window never leaves the host.
    pub incognito: bool,
    /// `normal`, `maximized`, `minimized` or `fullscreen`.
    pub state: String,
    pub focused: bool,
    /// Screen position and size as the browser reports it.
    pub bounds: Option<Geometry>,
    /// The active tab's title: how `serve` finds the X window.
    pub title: String,
    pub tabs: Vec<BrowserTab>,
    pub groups: Vec<TabGroup>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserTab {
    /// `http`, `https` or `file`; an empty address is a new-tab page.
    pub url: String,
    pub title: String,
    pub pinned: bool,
    pub active: bool,
    /// Index into the window's `groups`.
    pub group: Option<usize>,
}

/// A tab group. Title, colour and collapsed are only known when the
/// extension has the `tabGroups` permission; without it the grouping
/// itself still comes across.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabGroup {
    pub title: String,
    pub color: String,
    pub collapsed: bool,
}

/// The host's answer to a restore.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RestoreReply {
    pub ok: bool,
    pub opened: u32,
    pub tabs: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

fn truncate(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// The address to hand over, or `None` to leave the tab out. Only `http`,
/// `https` and `file` addresses travel; user names and passwords in an
/// address are dropped; a new-tab or blank page becomes `""`. Browser
/// pages, extension pages, `data:`, `blob:`, `javascript:` and the like
/// stay where they are.
pub fn clean_url(url: &str) -> Option<String> {
    if url.len() > MAX_URL || url.chars().any(|c| c.is_control() || c == ' ') {
        return None;
    }
    if url.is_empty()
        || url == "about:blank"
        || url.starts_with("chrome://newtab")
        || url.starts_with("chrome://new-tab-page")
    {
        return Some(String::new());
    }
    let (scheme, rest) = url.split_once(':')?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => {
            let rest = rest.strip_prefix("//")?;
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let (authority, path) = rest.split_at(end);
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            if host.is_empty() {
                return None;
            }
            Some(format!("{}://{host}{path}", scheme.to_ascii_lowercase()))
        }
        "file" => rest.starts_with("///").then(|| format!("file:{rest}")),
        _ => None,
    }
}

/// Make windows safe to send or to open: private windows and unknown
/// addresses go, sizes are capped, indices checked, one tab per window is
/// active, empty windows go.
///
/// A pinned tab whose address is already pinned in an earlier window goes
/// too: Helium shows its pinned tabs in every window, so they would
/// otherwise come back once per window. (In a browser that pins per window
/// the same address pinned in several windows comes back in the first.)
pub fn sanitize(windows: &mut Vec<BrowserWindow>) {
    windows.retain(|w| !w.incognito);
    windows.truncate(MAX_WINDOWS);
    let mut total = 0usize;
    let mut pinned = std::collections::HashSet::new();
    for w in windows.iter_mut() {
        if !matches!(
            w.state.as_str(),
            "normal" | "maximized" | "minimized" | "fullscreen"
        ) {
            w.state = "normal".into();
        }
        w.bounds = w.bounds.filter(|b| {
            (1..=16384).contains(&b.w)
                && (1..=16384).contains(&b.h)
                && b.x.abs() <= 32768
                && b.y.abs() <= 32768
        });
        truncate(&mut w.title, MAX_TITLE);
        w.groups.truncate(MAX_GROUPS);
        for g in &mut w.groups {
            truncate(&mut g.title, MAX_TITLE);
            if !COLORS.contains(&g.color.as_str()) {
                g.color.clear();
            }
        }
        let groups = w.groups.len();
        let room = MAX_TABS.min(MAX_TABS_TOTAL.saturating_sub(total));
        let tabs = std::mem::take(&mut w.tabs);
        for mut t in tabs {
            if w.tabs.len() >= room {
                break;
            }
            let Some(url) = clean_url(&t.url) else {
                continue;
            };
            if t.pinned && !url.is_empty() && !pinned.insert(url.clone()) {
                continue;
            }
            t.url = url;
            truncate(&mut t.title, MAX_TITLE);
            if t.group.is_some_and(|g| g >= groups) {
                t.group = None;
            }
            w.tabs.push(t);
        }
        total += w.tabs.len();
        let mut seen = false;
        for t in &mut w.tabs {
            t.active = t.active && !seen;
            seen |= t.active;
        }
        if !seen {
            if let Some(t) = w.tabs.first_mut() {
                t.active = true;
            }
        }
    }
    windows.retain(|w| !w.tabs.is_empty());
}

/// The size of `windows` as JSON.
fn json_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value)
        .map(|v| v.len())
        .unwrap_or(usize::MAX)
}

/// Shrink sanitized windows until they encode in `limit` bytes: titles go
/// first (the addresses are what matters), then tabs from the end.
pub fn fit(windows: &mut Vec<BrowserWindow>, limit: usize) {
    if json_len(windows) <= limit {
        return;
    }
    for w in windows.iter_mut() {
        for t in &mut w.tabs {
            t.title.clear();
        }
    }
    while json_len(windows) > limit {
        let Some(w) = windows.last_mut() else { return };
        if w.tabs.pop().is_none() || w.tabs.is_empty() {
            windows.pop();
        }
    }
    // Popping may have taken the active tab.
    for w in windows.iter_mut() {
        if !w.tabs.iter().any(|t| t.active) {
            if let Some(t) = w.tabs.first_mut() {
                t.active = true;
            }
        }
    }
}

/// `$XDG_RUNTIME_DIR/nirulink-browser`, where the hosts listen.
pub fn socket_dir() -> Option<PathBuf> {
    let run = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty())?;
    Some(Path::new(&run).join(SOCKET_DIR))
}

/// The hosts' sockets: `(browser pid, path)`, newest browser last. Whether
/// one is live shows when it is called.
pub fn sockets() -> Vec<(u32, PathBuf)> {
    let Some(dir) = socket_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u32, PathBuf)> = entries
        .filter_map(|e| {
            let e = e.ok()?;
            let name = e.file_name();
            let pid: u32 = name.to_str()?.strip_suffix(".sock")?.parse().ok()?;
            Path::new(&format!("/proc/{pid}"))
                .exists()
                .then(|| (pid, e.path()))
        })
        .collect();
    found.sort();
    found
}

/// Send one request to a host and read its answer.
pub fn call<T: DeserializeOwned>(path: &Path, req: &Request, timeout: Duration) -> io::Result<T> {
    let mut s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    crate::write_frame(&mut s, req)?;
    crate::read_frame(&mut s, crate::MAX_FRAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(url: &str, active: bool) -> BrowserTab {
        BrowserTab {
            url: url.into(),
            title: format!("t {url}"),
            active,
            ..Default::default()
        }
    }

    #[test]
    fn only_web_and_file_addresses_travel_and_without_credentials() {
        assert_eq!(
            clean_url("https://user:pw@example.com:8443/a?b#c").as_deref(),
            Some("https://example.com:8443/a?b#c")
        );
        assert_eq!(
            clean_url("HTTP://Example.com").as_deref(),
            Some("http://Example.com")
        );
        assert_eq!(
            clean_url("http://example.com/x@y").as_deref(),
            Some("http://example.com/x@y")
        );
        assert_eq!(
            clean_url("file:///home/u/a.pdf").as_deref(),
            Some("file:///home/u/a.pdf")
        );
        assert_eq!(clean_url("chrome://newtab/").as_deref(), Some(""));
        assert_eq!(clean_url("about:blank").as_deref(), Some(""));
        for bad in [
            "chrome://settings/passwords",
            "chrome-extension://abc/page.html",
            "data:text/html,<script>x</script>",
            "blob:https://example.com/1",
            "javascript:alert(1)",
            "view-source:https://example.com",
            "file://otherhost/x",
            "https://",
            "https://exa mple.com",
            "https://example.com/\n",
            "mailto:a@b",
        ] {
            assert_eq!(clean_url(bad), None, "{bad}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL));
        assert_eq!(clean_url(&long), None);
    }

    #[test]
    fn sanitize_drops_private_windows_and_fixes_what_it_keeps() {
        let mut windows = vec![
            BrowserWindow {
                incognito: true,
                tabs: vec![tab("https://secret.example/", true)],
                ..Default::default()
            },
            BrowserWindow {
                state: "weird".into(),
                bounds: Some(Geometry {
                    x: 0,
                    y: 0,
                    w: 0,
                    h: 10,
                }),
                title: "é".repeat(400),
                groups: vec![TabGroup {
                    title: "Work".into(),
                    color: "#ff0000".into(),
                    collapsed: true,
                }],
                tabs: vec![
                    tab("chrome://settings", true),
                    BrowserTab {
                        group: Some(0),
                        ..tab("https://a.example/", true)
                    },
                    BrowserTab {
                        group: Some(3),
                        ..tab("https://b.example/", true)
                    },
                ],
                ..Default::default()
            },
            BrowserWindow {
                state: "maximized".into(),
                tabs: vec![tab("chrome://history", true)],
                ..Default::default()
            },
        ];
        sanitize(&mut windows);
        assert_eq!(windows.len(), 1);
        let w = &windows[0];
        assert_eq!(w.state, "normal");
        assert_eq!(w.bounds, None);
        assert!(w.title.len() <= MAX_TITLE && w.title.chars().all(|c| c == 'é'));
        assert_eq!(w.groups[0].color, "");
        assert_eq!(w.groups[0].title, "Work");
        let urls: Vec<&str> = w.tabs.iter().map(|t| t.url.as_str()).collect();
        assert_eq!(urls, vec!["https://a.example/", "https://b.example/"]);
        assert_eq!(w.tabs[0].group, Some(0));
        assert_eq!(w.tabs[1].group, None);
        assert_eq!(
            w.tabs.iter().filter(|t| t.active).count(),
            1,
            "exactly one active tab"
        );
        assert!(w.tabs[0].active);
    }

    #[test]
    fn a_pinned_tab_shown_in_every_window_comes_back_once() {
        let pinned = |u: &str| BrowserTab {
            pinned: true,
            ..tab(u, false)
        };
        let mut windows = vec![
            BrowserWindow {
                tabs: vec![pinned("https://mail/"), tab("https://a/", true)],
                ..Default::default()
            },
            BrowserWindow {
                tabs: vec![
                    pinned("https://mail/"),
                    pinned("https://cal/"),
                    tab("https://b/", true),
                ],
                ..Default::default()
            },
        ];
        sanitize(&mut windows);
        let urls = |w: &BrowserWindow| w.tabs.iter().map(|t| t.url.clone()).collect::<Vec<_>>();
        assert_eq!(urls(&windows[0]), vec!["https://mail/", "https://a/"]);
        assert_eq!(urls(&windows[1]), vec!["https://cal/", "https://b/"]);
    }

    #[test]
    fn sanitize_caps_tabs_and_windows() {
        let many = |n: usize| BrowserWindow {
            tabs: (0..n)
                .map(|i| tab(&format!("https://e.example/{i}"), false))
                .collect(),
            ..Default::default()
        };
        let mut windows: Vec<BrowserWindow> = (0..80).map(|_| many(600)).collect();
        sanitize(&mut windows);
        assert_eq!(windows[0].tabs.len(), MAX_TABS);
        assert_eq!(
            windows.iter().map(|w| w.tabs.len()).sum::<usize>(),
            MAX_TABS_TOTAL
        );
        assert!(windows.len() <= MAX_WINDOWS);
        assert!(windows.iter().all(|w| w.tabs[0].active));
    }

    #[test]
    fn fit_drops_titles_then_tabs() {
        let mut windows = vec![BrowserWindow {
            tabs: (0..100)
                .map(|i| BrowserTab {
                    title: "x".repeat(200),
                    ..tab(&format!("https://e.example/{i}"), i == 99)
                })
                .collect(),
            ..Default::default()
        }];
        fit(&mut windows, 4000);
        assert!(json_len(&windows) <= 4000);
        assert!(windows[0].tabs.iter().all(|t| t.title.is_empty()));
        assert!(windows[0].tabs.len() < 100 && !windows[0].tabs.is_empty());
        assert_eq!(windows[0].tabs.iter().filter(|t| t.active).count(), 1);
        let mut tiny = windows.clone();
        fit(&mut tiny, 2);
        assert!(tiny.is_empty());
    }

    #[test]
    fn the_contract_messages_are_what_the_design_says() {
        let dump = serde_json::to_string(&Request::Dump { v: 1 }).unwrap();
        assert_eq!(dump, r#"{"op":"handoff.dump","v":1}"#);
        let r: Request = serde_json::from_str(
            r#"{"op":"handoff.restore","v":1,"state":{"windows":[{"tabs":[{"url":"https://a/","pinned":true,"x":1}]}]},"future":2}"#,
        )
        .unwrap();
        match r {
            Request::Restore { v, state } => {
                assert_eq!(v, 1);
                assert!(state.windows[0].tabs[0].pinned);
            }
            other => panic!("{other:?}"),
        }
        let r: Request = serde_json::from_str(r#"{"op":"handoff.teleport"}"#).unwrap();
        assert_eq!(r, Request::Unknown);
        let app: BrowserApp = serde_json::from_str(
            r#"{"app":"browser","v":1,"pid":5,"windows":[{"wid":7,"state":{"title":"A","tabs":[]}}],"new":1}"#,
        )
        .unwrap();
        assert_eq!(app.windows[0].wid, Some(7));
        assert!(!serde_json::to_string(&app).unwrap().contains("error"));
    }
}
