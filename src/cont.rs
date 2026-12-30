//! Continue where you were.
//!
//! When the user comes back to this machine (input after [`activity`]'s
//! idle threshold, or the screen unlocked after it), `serve` asks every
//! paired machine that is online when it was last used and what it showed
//! ([`Message::Ask`]). If one was used after this machine went idle, and
//! within the window (`continue_window`, 30 minutes by default), this
//! machine shows ONE notification: "Continue from void3: the tab / the
//! track at mm:ss / the document", with a Continue action. Nothing happens
//! until the user picks it.
//!
//! Only what is new is offered: a tab that is open here already, the track
//! the player here has on, a document open here, or anything offered from
//! that machine before, is left out; with nothing left, no notification.
//!
//! Continue fetches a fresh state ([`Message::Take`]): the player's state
//! (the track at the second it is at now) and the files of the track and
//! the document, through the files layer of a handoff (fetched only when
//! missing or different, never overwriting). The player here takes the
//! state (or NIRUAMP starts with it), the browser here opens the tab, the
//! document opens in its app; the source's player pauses, as after a
//! handoff.
//!
//! [`activity`]: crate::activity

use crate::apps::{self, Found};
use crate::files::{self, Action};
use crate::index::Index;
use crate::localapi;
use crate::trust::{self, Trusted};
use crate::wm::Wm;
use crate::Result;
use nirulink_proto::browser::BrowserApp;
use nirulink_proto::contract::{self, Dump, Restore, RestoreFile};
use nirulink_proto::presence::{self as pr, Ask, Document, Music, Presence, Tab, Take};
use nirulink_proto::{self as proto, AppState, Done, FileResult, Layout, Message, PathEntry};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The most a Continue fetches (the track and the document).
const MAX_BYTES: u64 = 200 << 20;
/// How long the notification waits for the user.
const WAIT: Duration = Duration::from_secs(600);
/// The players whose state can continue.
const PLAYERS: &[&str] = &["niruamp", "nplay"];

fn log(msg: &str) {
    eprintln!("nirulink: continue: {msg}");
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

/// `continue = on|off` and `continue_window = MINUTES` in the config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub on: bool,
    pub window_ms: u64,
}

impl Config {
    pub fn parse(text: &str) -> Self {
        Self {
            on: crate::config::switch(text, "continue", true),
            window_ms: crate::config::number(text, "continue_window", 30, 1, 24 * 60) * 60_000,
        }
    }

    pub fn load() -> Self {
        Self::parse(&crate::config::read(&trust::config_dir()))
    }
}

// ------------------------------------------------------------ what is shown

/// What this machine shows: the items in front (for a peer), and every tab,
/// track and document open (to tell what is new here).
#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub tab: Option<Tab>,
    pub music: Option<Music>,
    pub document: Option<Document>,
    pub tabs: HashSet<String>,
    pub tracks: HashSet<String>,
    pub documents: HashSet<String>,
}

/// The session's contract apps, the dumps they gave and the browsers.
struct Gathered {
    layout: Layout,
    dumps: Vec<(Found, Dump)>,
    browsers: Vec<BrowserApp>,
}

/// Every contract app of this user that is running (not only those behind
/// a window: a player without one still counts).
fn running_apps() -> Vec<Found> {
    let dir = contract::socket_dir();
    let pids: HashSet<u32> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()?
                .strip_suffix(".sock")?
                .parse::<u32>()
                .ok()
        })
        .filter(|pid| Path::new(&format!("/proc/{pid}")).exists())
        .collect();
    apps::find_with(&dir, &pids, |_| None)
}

fn gather() -> Gathered {
    let deadline = Instant::now() + contract::DUMP_DEADLINE;
    // NIRUWM tells which window is in front; without it the apps alone.
    let mut layout = Wm::connect().and_then(|w| w.dump()).unwrap_or_default();
    let found = running_apps();
    let (dumps, browsers) =
        apps::dump_all_with(&found, deadline, || crate::browser::dump_all(&mut layout));
    let browsers = browsers
        .into_iter()
        .filter_map(|v| serde_json::from_value::<BrowserApp>(v).ok())
        .collect();
    Gathered {
        layout,
        dumps,
        browsers,
    }
}

/// How tabs are told apart: the pinned-tab key (case, default port,
/// fragment, trailing slash do not matter), else the address.
pub fn tab_key(url: &str) -> String {
    proto::pins::key(url).unwrap_or_else(|| url.to_string())
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// How tracks are told apart: a local file by its `~` path, others by
/// their source and stable id (else address, else title and artist).
pub fn track_key(t: &Value) -> String {
    let source = text(t, "source");
    let path = text(t, "path");
    if source == "local" && !path.is_empty() {
        return format!("local:{}", contract::tilde(&path));
    }
    for k in ["id", "url"] {
        let v = text(t, k);
        if !v.is_empty() {
            return format!("{source}:{v}");
        }
    }
    let title = text(t, "title");
    if title.is_empty() {
        return String::new();
    }
    format!("{source}:{title}/{}", text(t, "artist"))
}

/// The music a player dump has on.
fn music_of(app: &str, state: &Value) -> Option<Music> {
    let cur = state.get("current").filter(|c| c.is_object())?;
    let m = Music {
        app: app.to_string(),
        title: text(cur, "title"),
        artist: text(cur, "artist"),
        position: state.get("position").and_then(Value::as_f64).unwrap_or(0.0),
        playing: state
            .get("playing")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        key: track_key(cur),
    };
    (!m.title.is_empty() && !m.key.is_empty()).then_some(m)
}

/// The first file argument of a document viewer's command line, `~`-relative.
fn document_arg(pid: Option<u32>, command: &[String], home: &Path) -> Option<String> {
    let cwd = pid.and_then(|p| std::fs::read_link(format!("/proc/{p}/cwd")).ok());
    command.iter().skip(1).find_map(|a| {
        if a.starts_with('-') {
            return None;
        }
        let a = a.strip_prefix("file://").unwrap_or(a);
        let p = Path::new(a);
        let p = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.as_ref()?.join(p)
        };
        let real = std::fs::canonicalize(&p).ok()?;
        if !real.is_file() || !real.starts_with(std::fs::canonicalize(home).ok()?) {
            return None;
        }
        contract::home_relative(&p).filter(|r| r.starts_with("~/"))
    })
}

fn is_viewer(w: &proto::Window) -> bool {
    [&w.class, &w.instance]
        .iter()
        .any(|n| n.eq_ignore_ascii_case("nirueditview"))
        || w.exe
            .as_deref()
            .is_some_and(|e| e.rsplit('/').next() == Some("nirueditview"))
}

fn shown_from(g: &Gathered, home: &Path) -> Shown {
    let mut s = Shown::default();
    // Browsers: every tab, and the active tab of the focused window.
    for b in &g.browsers {
        for w in b.windows.iter().map(|e| &e.state).filter(|w| !w.incognito) {
            for t in w.tabs.iter().filter(|t| !t.url.is_empty()) {
                s.tabs.insert(tab_key(&t.url));
            }
        }
        let front = b
            .windows
            .iter()
            .map(|e| &e.state)
            .filter(|w| !w.incognito)
            .max_by_key(|w| w.focused);
        let tab = front.and_then(|w| w.tabs.iter().find(|t| t.active && !t.url.is_empty()));
        if let Some(t) = tab {
            if s.tab.is_none() || front.is_some_and(|w| w.focused) {
                s.tab = Some(Tab {
                    url: t.url.clone(),
                    title: t.title.clone(),
                });
            }
        }
    }
    // Players: every current track; the one in front plays, NIRUAMP first.
    let mut players: Vec<Music> = Vec::new();
    for (_, d) in &g.dumps {
        if !PLAYERS.contains(&d.app.as_str()) {
            continue;
        }
        for w in &d.windows {
            if let Some(m) = music_of(&d.app, &w.state) {
                s.tracks.insert(m.key.clone());
                players.push(m);
            }
        }
    }
    players.sort_by_key(|m| (!m.playing, m.app != "niruamp"));
    s.music = players.into_iter().next();
    // Documents: the note NIRUNOTE has open, and the file NIRUEDITVIEW was
    // opened with while its title still names it. The focused one first.
    let focused_pid = g
        .layout
        .windows
        .iter()
        .find(|w| w.focused)
        .and_then(|w| w.pid);
    let mut docs: Vec<(bool, Document)> = Vec::new();
    for (f, d) in &g.dumps {
        if d.app != "nirunote" {
            continue;
        }
        for w in &d.windows {
            let path = text(&w.state, "path");
            if path.starts_with("~/") {
                let front = focused_pid.is_some_and(|p| p == f.pid || p == f.window_pid);
                docs.push((
                    front,
                    Document {
                        app: "nirunote".into(),
                        path,
                    },
                ));
            }
        }
    }
    for w in g.layout.windows.iter().filter(|w| is_viewer(w)) {
        let Some(cmd) = w.command.as_ref() else {
            continue;
        };
        let Some(path) = document_arg(w.pid, cmd, home) else {
            continue;
        };
        let name = path.rsplit('/').next().unwrap_or("");
        if !w.title.is_empty() && !w.title.starts_with(name) {
            continue;
        }
        docs.push((
            w.focused,
            Document {
                app: "nirueditview".into(),
                path,
            },
        ));
    }
    for (_, d) in &docs {
        s.documents.insert(d.path.clone());
    }
    docs.sort_by_key(|(front, _)| !front);
    s.document = docs.into_iter().next().map(|(_, d)| d);
    s
}

/// What this machine shows now.
pub fn shown() -> Shown {
    shown_from(&gather(), &files::home())
}

// --------------------------------------------------------------- the source

/// A paired peer asks: the answer is this machine's idle time and what it
/// shows in front. With `continue = off` nothing is said.
pub fn answer_ask(stream: &mut TcpStream, _ask: &Ask) {
    if !Config::load().on {
        let _ = proto::write_frame(
            stream,
            &Message::error("continue-off", "continue is off on this machine"),
        );
        return;
    }
    let (idle_ms, locked) = crate::activity::now().unwrap_or((u64::MAX, false));
    let s = shown();
    let mut p = Presence {
        v: pr::VERSION,
        host: hostname(),
        idle_ms,
        locked,
        tab: s.tab,
        music: s.music,
        document: s.document,
    };
    p.sanitize();
    let _ = proto::write_frame(stream, &Message::Presence(p));
}

/// A paired peer continues: send the player's state with its current
/// track's file, and the document's file; then GET and DONE as in a
/// handoff. Returns the contract apps whose state went out (for DONE).
pub fn answer_take(take: &Take) -> Result<(proto::Snapshot, Vec<Found>)> {
    if !Config::load().on {
        return Err("continue is off on this machine".into());
    }
    let g = gather();
    let home = files::home();
    let s = shown_from(&g, &home);
    let mut chosen: Vec<(Found, Dump)> = Vec::new();
    let mut paths: Vec<PathEntry> = Vec::new();
    if take.music {
        let pick = s.music.as_ref().and_then(|m| {
            g.dumps.iter().find(|(_, d)| {
                d.app == m.app
                    && d.windows
                        .iter()
                        .any(|w| music_of(&d.app, &w.state).is_some_and(|x| x.key == m.key))
            })
        });
        if let Some((f, d)) = pick {
            // Only the current track's file: the queue stays where it is.
            let current = d
                .windows
                .iter()
                .filter_map(|w| w.state.get("current"))
                .map(|c| contract::tilde(&text(c, "path")))
                .find(|p| p.starts_with("~/"));
            let mut one = d.clone();
            one.paths.retain(|p| Some(p) == current.as_ref());
            paths.extend(apps::checked_paths(&[(f.clone(), one.clone())], &home));
            chosen.push((f.clone(), one));
        }
    }
    if !take.document.is_empty() && s.documents.contains(&take.document) {
        let doc = Dump {
            app: "document".into(),
            windows: Vec::new(),
            paths: vec![take.document.clone()],
        };
        let f = Found {
            pid: 0,
            window_pid: 0,
            depth: 0,
            exe: String::new(),
            socket: PathBuf::new(),
        };
        paths.extend(apps::checked_paths(&[(f, doc)], &home));
    }
    if !paths.is_empty() {
        let mut index = Index::open();
        for (path, why) in files::complete_paths(&home, &mut paths, &mut index) {
            log(&format!("not offering {path}: {why}"));
        }
        let _ = index.save();
    }
    let snapshot = proto::Snapshot {
        v: proto::VERSION,
        source: proto::SourceInfo {
            host: hostname(),
            wm: String::new(),
            nirulink: env!("CARGO_PKG_VERSION").into(),
            locked: false,
        },
        layout: Layout::default(),
        apps: apps::states(&chosen, &g.layout),
        paths,
        clipboard: None,
        files: proto::FILES_VERSION,
    };
    Ok((snapshot, chosen.into_iter().map(|(f, _)| f).collect()))
}

// --------------------------------------------------------------- the target

/// What was offered from a machine last time (its keys).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offered {
    pub tab: String,
    pub music: String,
    pub document: String,
}

impl Offered {
    pub fn of(p: &Presence) -> Self {
        Self {
            tab: p.tab.as_ref().map(|t| tab_key(&t.url)).unwrap_or_default(),
            music: p.music.as_ref().map(|m| m.key.clone()).unwrap_or_default(),
            document: p
                .document
                .as_ref()
                .map(|d| d.path.clone())
                .unwrap_or_default(),
        }
    }
}

/// The items worth offering: new here, and not offered before.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Items {
    pub tab: Option<Tab>,
    pub music: Option<Music>,
    pub document: Option<Document>,
}

impl Items {
    pub fn is_empty(&self) -> bool {
        self.tab.is_none() && self.music.is_none() && self.document.is_none()
    }

    /// "the tab / the track at 01:23 / the document".
    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(t) = &self.tab {
            parts.push(if t.title.is_empty() {
                t.url.clone()
            } else {
                t.title.clone()
            });
        }
        if let Some(m) = &self.music {
            let what = if m.artist.is_empty() {
                m.title.clone()
            } else {
                format!("{} - {}", m.artist, m.title)
            };
            parts.push(format!("{what} at {}", pr::clock(m.position)));
        }
        if let Some(d) = &self.document {
            parts.push(d.name().to_string());
        }
        parts.join(" / ")
    }
}

pub fn fresh(p: &Presence, here: &Shown, before: Option<&Offered>) -> Items {
    let before = before.cloned().unwrap_or_default();
    Items {
        tab: p.tab.clone().filter(|t| {
            let k = tab_key(&t.url);
            !here.tabs.contains(&k) && before.tab != k
        }),
        music: p
            .music
            .clone()
            .filter(|m| !here.tracks.contains(&m.key) && before.music != m.key),
        document: p
            .document
            .clone()
            .filter(|d| !here.documents.contains(&d.path) && before.document != d.path),
    }
}

/// The machine to continue from: used after this one went idle (`away_ms`
/// ago) and within the window; the most recent of them.
pub fn pick<T>(answers: &[(T, Presence)], away_ms: u64, window_ms: u64) -> Option<&(T, Presence)> {
    answers
        .iter()
        .filter(|(_, p)| p.idle_ms < away_ms && p.idle_ms <= window_ms)
        .min_by_key(|(_, p)| p.idle_ms)
}

/// A paired machine to talk to.
#[derive(Clone, Debug)]
struct Peer {
    id: String,
    name: String,
    status: localapi::PeerStatus,
}

/// Connect to a paired peer, checked as a handoff checks it.
fn dial(p: &Peer, own: Option<&str>, trusted: &Trusted) -> Result<TcpStream> {
    let addrs = crate::net::peer_addrs(&p.status, proto::PORT)?;
    let who = localapi::whois(addrs[0])?;
    let ok = trust::decide(who.as_ref(), own, trusted).map_err(|r| r.to_string())?;
    if ok.stable_id != p.id {
        return Err(format!("its address belongs to {}", ok.stable_id).into());
    }
    let s = crate::net::connect(&addrs, Duration::from_secs(2))
        .ok_or("not reachable (nirulink serve is not running there)")?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let _ = s.set_nodelay(true);
    Ok(s)
}

fn ask(p: &Peer, own: Option<&str>, trusted: &Trusted) -> Result<Presence> {
    let mut s = dial(p, own, trusted)?;
    proto::write_frame(
        &mut s,
        &Message::Ask(Ask {
            v: pr::VERSION,
            host: hostname(),
        }),
    )?;
    match proto::read_frame::<_, Message>(&mut s, pr::MAX_PRESENCE)? {
        Message::Presence(mut p) => {
            p.sanitize();
            Ok(p)
        }
        Message::Error(e) => Err(e.message.into()),
        other => Err(format!("unexpected answer {other:?}").into()),
    }
}

/// The target's side of continue, one per `serve`.
#[derive(Default)]
pub struct Continue {
    offered: Mutex<HashMap<String, Offered>>,
    busy: AtomicBool,
}

impl Continue {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The user is back after `away_ms`: look around on a thread of its
    /// own (one at a time; while a notification is up, nothing more).
    pub fn back(self: &Arc<Self>, away_ms: u64) {
        if self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("nirulink-continue".into())
            .stack_size(256 << 10)
            .spawn(move || {
                if let Err(e) = me.run(away_ms) {
                    log(&e.to_string());
                }
                crate::serve::release_memory();
                me.busy.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.busy.store(false, Ordering::SeqCst);
        }
    }

    fn run(&self, away_ms: u64) -> Result<()> {
        let cfg = Config::load();
        let trusted = Trusted::load();
        if !cfg.on || trusted.is_empty() {
            return Ok(());
        }
        // The tests' loopback serve reaches peers only through the loopback
        // overrides, never the made-up addresses of its fake LocalAPI.
        if std::env::var_os("NIRULINK_TEST_BIND").is_some()
            && std::env::var_os("NIRULINK_TEST_PEER").is_none()
            && std::env::var_os("NIRULINK_TEST_PEERS").is_none()
        {
            return Ok(());
        }
        let status = localapi::status()?;
        let own = status.own_login();
        let peers: Vec<Peer> = trusted
            .entries
            .iter()
            .filter_map(|e| {
                let st = status.peers().find(|p| p.id == e.stable_id && p.online)?;
                Some(Peer {
                    id: e.stable_id.clone(),
                    name: if e.name.is_empty() {
                        st.display_name()
                    } else {
                        e.name.clone()
                    },
                    status: st.clone(),
                })
            })
            .collect();
        if peers.is_empty() {
            return Ok(());
        }
        let answers: Vec<(Peer, Presence)> = std::thread::scope(|sc| {
            let hs: Vec<_> = peers
                .iter()
                .map(|p| {
                    let (own, trusted) = (own.as_deref(), &trusted);
                    sc.spawn(move || (p.clone(), ask(p, own, trusted)))
                })
                .collect();
            hs.into_iter()
                .filter_map(|h| h.join().ok())
                .filter_map(|(p, r)| match r {
                    Ok(pres) => Some((p, pres)),
                    Err(_) => None,
                })
                .collect()
        });
        let Some((peer, presence)) = pick(&answers, away_ms, cfg.window_ms) else {
            return Ok(());
        };
        let here = shown();
        let items = {
            let mut offered = self.offered.lock().unwrap();
            let items = fresh(presence, &here, offered.get(&peer.id));
            offered.insert(peer.id.clone(), Offered::of(presence));
            items
        };
        if items.is_empty() {
            log(&format!(
                "back after {} s; {} was used {} s ago, nothing new there",
                away_ms / 1000,
                peer.name,
                presence.idle_ms / 1000
            ));
            return Ok(());
        }
        let summary = format!("Continue from {}", peer.name);
        let body = items.text();
        log(&format!("offering from {}: {body}", peer.name));
        let outcome = crate::dbus::notify_and_wait(
            "NIRULINK",
            &summary,
            &body,
            &["continue", "Continue"],
            WAIT,
        )
        .map_err(|e| format!("cannot show the notification: {e}"))?;
        if outcome != crate::dbus::Outcome::Action("continue".into()) {
            return Ok(());
        }
        self.take(peer, own.as_deref(), &trusted, &items)
    }

    /// Continue: fetch, open, report.
    fn take(&self, peer: &Peer, own: Option<&str>, trusted: &Trusted, items: &Items) -> Result<()> {
        let mut s = dial(peer, own, trusted)?;
        proto::write_frame(
            &mut s,
            &Message::Take(Take {
                v: pr::VERSION,
                host: hostname(),
                music: items.music.is_some(),
                document: items
                    .document
                    .as_ref()
                    .map(|d| d.path.clone())
                    .unwrap_or_default(),
            }),
        )?;
        let snapshot = match proto::read_frame::<_, Message>(&mut s, proto::MAX_FRAME)? {
            Message::Snapshot(snap) => snap,
            Message::Error(e) => return Err(format!("{}: {}", peer.name, e.message).into()),
            other => return Err(format!("{} answered {other:?}", peer.name).into()),
        };
        // The files: the track's and the document's, where missing or
        // different (into the handoff folder then, as in a handoff).
        let home = files::home();
        let mut index = Index::open();
        let plan = files::check(
            &snapshot.paths,
            &home,
            &peer.name,
            MAX_BYTES,
            snapshot.files >= 1,
            &mut index,
        );
        s.set_read_timeout(Some(Duration::from_secs(90)))?;
        let mut outcome: Vec<Option<std::result::Result<PathBuf, String>>> = vec![None; plan.len()];
        if plan
            .iter()
            .any(|p| matches!(p.action, Action::Fetch { .. }))
        {
            let report = files::fetch(&mut s, &plan, MAX_BYTES, &mut index, &mut |_| {})?;
            for (i, r) in report.results {
                outcome[i] = Some(r);
            }
        }
        let _ = index.save();
        let mut here: BTreeMap<String, String> = BTreeMap::new();
        let mut results = Vec::new();
        for (i, p) in plan.iter().enumerate() {
            let (status, at, reason) = match (&p.action, outcome[i].take()) {
                (Action::Same { location, .. }, _) => {
                    ("same", Some(location.clone()), String::new())
                }
                (Action::Skip(why), _) => ("skipped", None, why.clone()),
                (Action::Fetch { conflict, .. }, Some(Ok(at))) => (
                    if *conflict { "conflict" } else { "fetched" },
                    Some(at),
                    String::new(),
                ),
                (Action::Fetch { .. }, Some(Err(why))) => ("failed", None, why),
                (Action::Fetch { .. }, None) => ("failed", None, "not sent".into()),
            };
            if let Some(at) = &at {
                here.insert(p.entry.path.clone(), at.display().to_string());
            }
            results.push(FileResult {
                path: p.entry.path.clone(),
                status: status.into(),
                location: at.map(|a| files::tilde(&home, &a)).unwrap_or_default(),
                reason,
            });
        }
        let mut restored = Vec::new();
        let mut restored_apps = Vec::new();
        let mut notes = Vec::new();
        // The music.
        let player = snapshot
            .app_states()
            .into_iter()
            .find(|a| PLAYERS.contains(&a.app.as_str()));
        if let Some(a) = player {
            match restore_player(&a, &peer.name, &here) {
                Ok(how) => {
                    restored.push(a.app.clone());
                    restored_apps.push(a.pid);
                    notes.push(how);
                }
                Err(e) => notes.push(format!("{}: {e}", a.app)),
            }
        } else if items.music.is_some() {
            notes.push("the player there has nothing on any more".into());
        }
        // The tab.
        if let Some(t) = &items.tab {
            match open_url(&t.url) {
                Ok(how) => {
                    restored.push("tab".into());
                    notes.push(how);
                }
                Err(e) => notes.push(format!("tab: {e}")),
            }
        }
        // The document.
        if let Some(d) = &items.document {
            let at = here.get(&d.path).map(PathBuf::from);
            match at {
                Some(at) => match open_document(&d.app, &at) {
                    Ok(how) => {
                        restored.push(d.name().to_string());
                        notes.push(how);
                    }
                    Err(e) => notes.push(format!("{}: {e}", d.name())),
                },
                None => notes.push(format!("{}: not fetched", d.name())),
            }
        }
        let _ = proto::write_frame(
            &mut s,
            &Message::Done(Done {
                v: proto::VERSION,
                restored,
                restored_apps,
                keep: false,
                files: results,
                ..Default::default()
            }),
        );
        log(&format!("from {}: {}", peer.name, notes.join("; ")));
        Ok(())
    }
}

/// Start `program` with `args` on its own (it outlives `serve`'s thread and
/// leaves no zombie behind), in the home folder, with `env` added.
fn start(program: &Path, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> Result<()> {
    let mut c = std::process::Command::new("/bin/sh");
    c.arg("-c")
        .arg("\"$0\" \"$@\" </dev/null >/dev/null 2>&1 &")
        .arg(program)
        .args(args)
        .current_dir(files::home())
        .env_remove(contract::RESTORE_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let st = c.status()?;
    if !st.success() {
        return Err(format!("{} did not start", program.display()).into());
    }
    Ok(())
}

/// The player here takes the state; or NIRUAMP starts with it.
fn restore_player(a: &AppState, source: &str, files: &BTreeMap<String, String>) -> Result<String> {
    let mine: BTreeMap<String, String> = {
        let state = serde_json::to_string(&a.state).unwrap_or_default();
        files
            .iter()
            .filter(|(k, _)| serde_json::to_string(k).is_ok_and(|q| state.contains(&q)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let deadline = Instant::now() + contract::DUMP_DEADLINE;
    let running = apps::dump_all(&running_apps(), deadline);
    let local = running
        .iter()
        .filter(|(_, d)| PLAYERS.contains(&d.app.as_str()))
        .min_by_key(|(_, d)| d.app != a.app);
    if let Some((f, d)) = local {
        let r = Restore {
            app: d.app.clone(),
            source: source.to_string(),
            state: a.state.clone(),
            files: mine,
            options: Default::default(),
        };
        let reply = contract::call(&f.socket, &r.to_request(), Duration::from_secs(10))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(text(&reply, "error").into());
        }
        return Ok(format!("{} took the track", d.app));
    }
    let program = crate::launch::resolve("niruamp").ok_or("NIRUAMP is not installed here")?;
    let file = RestoreFile {
        source: source.to_string(),
        created: contract::now_secs(),
        options: Default::default(),
        files: mine,
        apps: vec![("niruamp".into(), a.state.clone())],
    };
    let path = file.write(
        &contract::restore_dir(),
        &format!("continue-{}.json", std::process::id()),
    )?;
    start(&program, &[], &[(contract::RESTORE_ENV, path.as_os_str())])?;
    Ok("started NIRUAMP with the track".into())
}

/// The browser here opens the address as a new tab (the browser whose
/// extension is connected, else the default one).
fn open_url(url: &str) -> Result<String> {
    if let Some((pid, _)) = crate::browser::live_host() {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        let name = exe
            .as_ref()
            .and_then(|e| e.file_name())
            .and_then(|n| n.to_str())
            .map(|n| n.trim_end_matches(" (deleted)").to_string());
        if let Some(program) = name.as_deref().and_then(crate::launch::resolve) {
            start(&program, &[url], &[])?;
            return Ok(format!("opened the tab in {}", name.unwrap_or_default()));
        }
    }
    let program = crate::launch::resolve("xdg-open").ok_or("no browser to open it with")?;
    start(&program, &[url], &[])?;
    Ok("opened the tab".into())
}

/// The document opens in its app here (else the default one).
fn open_document(app: &str, path: &Path) -> Result<String> {
    let p = path.to_string_lossy();
    if let Some(program) = crate::launch::resolve(app) {
        start(&program, &[&p], &[])?;
        return Ok(format!(
            "opened {} in {app}",
            files::tilde(&files::home(), path)
        ));
    }
    let program = crate::launch::resolve("xdg-open").ok_or("nothing to open it with")?;
    start(&program, &[&p], &[])?;
    Ok(format!("opened {}", files::tilde(&files::home(), path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn presence(idle_ms: u64) -> Presence {
        Presence {
            v: 1,
            host: "void3".into(),
            idle_ms,
            locked: false,
            tab: Some(Tab {
                url: "https://board.example/plan#today".into(),
                title: "Plan".into(),
            }),
            music: Some(Music {
                app: "niruamp".into(),
                title: "Song".into(),
                artist: "Band".into(),
                position: 83.4,
                playing: true,
                key: "navidrome:42".into(),
            }),
            document: Some(Document {
                app: "nirunote".into(),
                path: "~/Notes/week.md".into(),
            }),
        }
    }

    #[test]
    fn config_defaults_on_and_thirty_minutes() {
        assert_eq!(
            Config::parse(""),
            Config {
                on: true,
                window_ms: 30 * 60_000
            }
        );
        let c = Config::parse("continue = off\ncontinue_window = 10\n");
        assert!(!c.on);
        assert_eq!(c.window_ms, 600_000);
        assert_eq!(
            Config::parse("continue_window = 99999").window_ms,
            30 * 60_000
        );
    }

    #[test]
    fn the_most_recent_machine_used_after_this_one_went_idle_wins() {
        let a = [
            ("old", presence(40 * 60_000)),
            ("b", presence(5_000)),
            ("c", presence(2_000)),
            ("busy-before", presence(90_000)),
        ];
        // Away 60 s: c (2 s) and b (5 s) were used after; c is newer.
        assert_eq!(pick(&a, 60_000, 30 * 60_000).unwrap().0, "c");
        // Away 1 s: nothing was used after this machine went idle.
        assert!(pick(&a, 1_000, 30 * 60_000).is_none());
        // Away an hour: "old" is past the window.
        let only_old = [("old", presence(40 * 60_000))];
        assert!(pick(&only_old, 3_600_000, 30 * 60_000).is_none());
        assert!(pick(&only_old, 3_600_000, 60 * 60_000).is_some());
    }

    #[test]
    fn only_what_is_new_here_is_offered_and_only_once() {
        let p = presence(1000);
        let mut here = Shown::default();
        let all = fresh(&p, &here, None);
        assert!(all.tab.is_some() && all.music.is_some() && all.document.is_some());
        assert_eq!(all.text(), "Plan / Band - Song at 01:23 / week.md");
        // The same page (another fragment, case) is open here: no tab.
        here.tabs.insert(tab_key("https://BOARD.example/plan"));
        here.tracks.insert("navidrome:42".into());
        let some = fresh(&p, &here, None);
        assert!(some.tab.is_none() && some.music.is_none());
        assert_eq!(some.text(), "week.md");
        here.documents.insert("~/Notes/week.md".into());
        assert!(fresh(&p, &here, None).is_empty());
        // Offered before: not again, until it changes.
        let before = Offered::of(&p);
        assert!(fresh(&p, &Shown::default(), Some(&before)).is_empty());
        let mut q = p.clone();
        q.tab = Some(Tab {
            url: "https://news.example/".into(),
            title: String::new(),
        });
        let next = fresh(&q, &Shown::default(), Some(&before));
        assert_eq!(next.text(), "https://news.example/");
    }

    #[test]
    fn tracks_are_told_apart_by_their_identity() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            track_key(
                &json!({"source": "local", "path": format!("{home}/Music/a.flac"), "title": "A"})
            ),
            "local:~/Music/a.flac"
        );
        assert_eq!(
            track_key(&json!({"source": "local", "path": "~/Music/a.flac"})),
            "local:~/Music/a.flac"
        );
        assert_eq!(
            track_key(&json!({"source": "navidrome", "id": "42", "title": "A"})),
            "navidrome:42"
        );
        assert_eq!(
            track_key(&json!({"source": "radio", "url": "https://r/x"})),
            "radio:https://r/x"
        );
        assert_eq!(
            track_key(&json!({"source": "x", "title": "T", "artist": "A"})),
            "x:T/A"
        );
        assert_eq!(track_key(&json!({})), "");
        let m = music_of(
            "niruamp",
            &json!({"current": {"source": "navidrome", "id": "7", "title": "T", "artist": "A"}, "position": 61.0, "playing": true}),
        )
        .unwrap();
        assert_eq!(
            (m.key.as_str(), m.position, m.playing),
            ("navidrome:7", 61.0, true)
        );
        assert!(music_of("niruamp", &json!({"current": null})).is_none());
    }

    #[test]
    fn what_is_in_front_is_chosen_from_the_session() {
        let found = |pid| Found {
            pid,
            window_pid: pid,
            depth: 0,
            exe: String::new(),
            socket: PathBuf::new(),
        };
        let browser: BrowserApp = serde_json::from_value(json!({
            "app": "browser", "v": 1, "browser": "Helium", "pid": 9,
            "windows": [
                {"state": {"focused": false, "tabs": [{"url": "https://a.example/", "title": "A", "active": true}]}},
                {"state": {"focused": true, "tabs": [
                    {"url": "https://b.example/", "title": "B", "active": false},
                    {"url": "https://c.example/", "title": "C", "active": true}]}},
                {"state": {"incognito": true, "focused": false, "tabs": [{"url": "https://secret.example/", "active": true}]}}
            ]
        }))
        .unwrap();
        let player = |app: &str, playing: bool, id: &str| Dump {
            app: app.into(),
            windows: vec![contract::WindowState {
                wid: 0,
                state: json!({"current": {"source": "navidrome", "id": id, "title": id}, "position": 3.0, "playing": playing}),
            }],
            paths: Vec::new(),
        };
        let note = Dump::one("nirunote", json!({"path": "~/Notes/a.md"}));
        let g = Gathered {
            layout: Layout {
                windows: vec![proto::Window {
                    pid: Some(5),
                    focused: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
            dumps: vec![
                (found(3), player("nplay", true, "playing")),
                (found(4), player("niruamp", false, "paused")),
                (found(5), note),
            ],
            browsers: vec![browser],
        };
        let s = shown_from(&g, Path::new("/nonexistent"));
        assert_eq!(s.tab.as_ref().unwrap().title, "C");
        assert_eq!(s.tabs.len(), 3, "{:?}", s.tabs);
        assert!(!s.tabs.contains(&tab_key("https://secret.example/")));
        assert_eq!(s.music.as_ref().unwrap().key, "navidrome:playing");
        assert_eq!(s.tracks.len(), 2);
        assert_eq!(s.document.as_ref().unwrap().path, "~/Notes/a.md");
    }
}
