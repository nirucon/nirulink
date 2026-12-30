//! End to end, pinned tabs: two `nirulink serve` on loopback (the test
//! bind and peer overrides), each with its own fake LocalAPI that names the
//! other as a paired, online peer, its own home, state and runtime
//! directory, on a private Xvfb (serve needs an X session, nothing more).
//!
//! `pinned_tabs_follow_between_two_machines` puts a small fake browser on
//! each side: it plays the extension and its host (the host socket, the
//! reports to serve's socket, `pins.apply`), so every rule can be checked
//! without a browser: a pin goes everywhere once, an unpin closes the tab
//! on the other side, a machine whose serve was down catches up when it
//! comes back, one with its clock an hour behind still wins with a later
//! edit, and `pinned_tabs = off` keeps a machine out until it is on again.
//!
//! `pinned_tabs_in_real_helium` does the same with real Helium on both
//! sides (throwaway profiles, the unpacked extension, the real host).
//!
//!   cargo build --release --workspace
//!   NIRULINK_PINS_DISPLAYS=":116 :117" cargo test --release --test pins_e2e -- --ignored --nocapture
#[path = "../nirulink-browser/tests/common/mod.rs"]
mod browser_common;
mod common;

use browser_common::{kill_leftovers, pages, processes_with, wait_for, xvfb, Group, Profile};
use common::*;
use nirulink_proto::browser::{self as pb, BrowserState, BrowserTab, BrowserWindow, Request};
use nirulink_proto::pins::{Apply, Local, PinsReply, Removed, Report, ReportTab};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn wait(what: &str, secs: u64, f: impl FnMut() -> bool) {
    assert!(wait_for(what, secs, f), "timed out: {what}");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn proc_status(pid: u32, key: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(0)
}

/// One machine: a profile's directories, a fake LocalAPI and a serve.
struct Side {
    p: Profile,
    id: &'static str,
    port: u16,
    peer_port: u16,
    api: FakeLocalApi,
    skew_ms: i64,
    serve: Option<Group>,
    log: PathBuf,
    starts: usize,
}

impl Side {
    fn new(root: &Path, name: &str, display: &str, ids: (&'static str, &'static str)) -> Self {
        let p = Profile::new(root, name, display);
        let api_dir = root.join(name).join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        let (id, peer) = ids;
        let api = FakeLocalApi::start(
            &api_dir,
            Answers {
                status: status_json(id, &[(peer, peer, "100.64.0.2", true)]),
                whois: Some(whois_json(peer, LOGIN, &[])),
            },
        );
        let cfg = p.home.join(".config/nirulink");
        std::fs::create_dir_all(&cfg).unwrap();
        let short = if peer == "nSIDEA" { "a" } else { "b" };
        std::fs::write(cfg.join("trusted"), format!("{peer} name={short}\n")).unwrap();
        let log = root.join(format!("{name}-serve.log"));
        Self {
            p,
            id,
            port: free_port(),
            peer_port: 0,
            api,
            skew_ms: 0,
            serve: None,
            log,
            starts: 0,
        }
    }

    fn peer_online(&self, online: bool) {
        let peer = if self.id == "nSIDEA" {
            "nSIDEB"
        } else {
            "nSIDEA"
        };
        self.api.set(Answers {
            status: status_json(self.id, &[(peer, peer, "100.64.0.2", online)]),
            whois: Some(whois_json(peer, LOGIN, &[])),
        });
    }

    fn env(&self, c: &mut Command) {
        self.p.env(c);
        c.env("XDG_STATE_HOME", self.p.home.join(".local/state"))
            .env("NIRULINK_LOCALAPI_SOCKET", &self.api.path)
            .env("NIRULINK_TEST_BIND", format!("127.0.0.1:{}", self.port))
            .env(
                "NIRULINK_TEST_PEER",
                format!("127.0.0.1:{}", self.peer_port),
            )
            .env("NIRULINK_TEST_CLOCK_SKEW_MS", self.skew_ms.to_string());
    }

    fn start(&mut self) {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
        c.arg("serve");
        self.env(&mut c);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        c.stdout(Stdio::null()).stderr(log).process_group(0);
        self.serve = Some(Group(c.spawn().unwrap()));
        self.starts += 1;
        let n = self.starts;
        wait("serve listening", 10, || {
            self.says().matches("listening on").count() >= n
        });
        let sock = self.p.run.join("nirulink/serve.sock");
        wait("serve's local socket", 10, || {
            std::os::unix::net::UnixStream::connect(&sock).is_ok()
        });
    }

    fn stop(&mut self) {
        self.serve = None;
    }

    fn pid(&self) -> u32 {
        self.serve.as_ref().unwrap().0.id()
    }

    fn says(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn cli(&self, args: &[&str]) -> (i32, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
        c.args(args);
        self.env(&mut c);
        let out = c.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }
}

// ------------------------------------------------------------ fake browser

#[derive(Clone, Debug)]
struct FTab {
    id: i64,
    url: String,
    key: String,
    /// The user pinned it and serve has not keyed it yet.
    fresh: bool,
}

#[derive(Default)]
struct Model {
    tabs: Vec<FTab>,
    next: i64,
    removed: Vec<(u64, Removed)>,
    seq: u64,
    applied: u64,
    started: bool,
    applies: usize,
}

/// The extension and its host, as far as pinned tabs go: what the
/// extension's `report` and `applyPins` do, on a socket where the host's
/// would be (named by this process's id, which is alive).
#[derive(Clone)]
struct FakeBrowser {
    m: Arc<Mutex<Model>>,
    run: PathBuf,
}

impl FakeBrowser {
    fn start(run: &Path) -> Self {
        let dir = run.join("nirulink-browser");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join(format!("{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let l = UnixListener::bind(&path).unwrap();
        let me = Self {
            m: Arc::new(Mutex::new(Model {
                next: 100,
                ..Default::default()
            })),
            run: run.to_path_buf(),
        };
        let b = me.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let Ok(req) = nirulink_proto::read_frame::<_, Request>(&mut s, 1 << 24) else {
                    continue;
                };
                match req {
                    Request::PinsApply { apply } => {
                        let r = b.apply(&apply);
                        let _ = nirulink_proto::write_frame(&mut s, &r);
                    }
                    Request::PinsRefresh => {
                        let _ = nirulink_proto::write_frame(
                            &mut s,
                            &PinsReply {
                                ok: true,
                                ..Default::default()
                            },
                        );
                        drop(s);
                        b.report();
                    }
                    _ => {}
                }
            }
        });
        me
    }

    fn apply(&self, a: &Apply) -> PinsReply {
        let mut m = self.m.lock().unwrap();
        m.applies += 1;
        if a.seq < m.applied {
            return PinsReply {
                ok: true,
                ..Default::default()
            };
        }
        m.applied = a.seq;
        m.started = true;
        m.removed.retain(|(s, _)| *s == 0 || *s > a.seq);
        for (id, k) in &a.keys {
            if let Some(t) = m.tabs.iter_mut().find(|t| t.id == *id) {
                t.key = k.clone();
                t.fresh = false;
            }
        }
        let before = m.tabs.len();
        m.tabs.retain(|t| !a.close.contains(&t.id));
        let closed = (before - m.tabs.len()) as u32;
        let mut opened = 0;
        for o in &a.open {
            if m.tabs.iter().any(|t| t.key == o.key) {
                continue;
            }
            let id = m.next;
            m.next += 1;
            m.tabs.push(FTab {
                id,
                url: o.url.clone(),
                key: o.key.clone(),
                fresh: false,
            });
            opened += 1;
        }
        PinsReply {
            ok: true,
            opened,
            closed,
            error: String::new(),
        }
    }

    fn report(&self) {
        let r = {
            let mut m = self.m.lock().unwrap();
            m.seq += 1;
            let seq = m.seq;
            for (s, _) in m.removed.iter_mut() {
                if *s == 0 {
                    *s = seq;
                }
            }
            Report {
                seq,
                initial: !m.started,
                has_window: true,
                tabs: m
                    .tabs
                    .iter()
                    .map(|t| ReportTab {
                        tab: t.id,
                        url: t.url.clone(),
                        key: t.key.clone(),
                        fresh: t.fresh,
                    })
                    .collect(),
                removed: m.removed.iter().map(|(_, r)| r.clone()).collect(),
            }
        };
        let sock = self.run.join("nirulink/serve.sock");
        if let Ok(mut s) = std::os::unix::net::UnixStream::connect(sock) {
            let _ = nirulink_proto::write_frame(
                &mut s,
                &Local::Report {
                    pid: std::process::id(),
                    report: r,
                },
            );
        }
    }

    /// The user pins a tab.
    fn pin(&self, url: &str) {
        {
            let mut m = self.m.lock().unwrap();
            let id = m.next;
            m.next += 1;
            m.tabs.push(FTab {
                id,
                url: url.into(),
                key: String::new(),
                fresh: true,
            });
        }
        self.report();
    }

    /// The user unpins (or closes) the tab at `url`.
    fn unpin(&self, url: &str) {
        {
            let mut m = self.m.lock().unwrap();
            let i = m.tabs.iter().position(|t| t.url == url).unwrap();
            let t = m.tabs.remove(i);
            m.removed.push((
                0,
                Removed {
                    key: t.key,
                    url: t.url,
                },
            ));
        }
        self.report();
    }

    fn urls(&self) -> Vec<String> {
        self.m
            .lock()
            .unwrap()
            .tabs
            .iter()
            .map(|t| t.url.clone())
            .collect()
    }

    fn has(&self, url: &str) -> bool {
        self.urls().iter().any(|u| u == url)
    }
}

fn root(name: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("nirulink-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn displays() -> (String, String) {
    let d = std::env::var("NIRULINK_PINS_DISPLAYS").unwrap_or_else(|_| ":116 :117".into());
    let mut d = d.split_whitespace().map(String::from);
    (d.next().unwrap(), d.next().unwrap())
}

/// Two sides that know each other, A's clock right, B's an hour behind.
fn two_sides(root: &Path, da: &str, db: &str) -> (Side, Side) {
    let mut a = Side::new(root, "a", da, ("nSIDEA", "nSIDEB"));
    let mut b = Side::new(root, "b", db, ("nSIDEB", "nSIDEA"));
    a.peer_port = b.port;
    b.peer_port = a.port;
    b.skew_ms = -3_600_000;
    (a, b)
}

#[test]
#[ignore = "needs Xvfb"]
fn pinned_tabs_follow_between_two_machines() {
    let (da, db) = displays();
    let root = root("pins-e2e");
    let marker = root.to_string_lossy().into_owned();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _xa = xvfb(&da);
        let _xb = xvfb(&db);
        let (mut a, mut b) = two_sides(&root, &da, &db);
        let fa = FakeBrowser::start(&a.p.run);
        let fb = FakeBrowser::start(&b.p.run);
        a.start();
        b.start();

        // Pinned on A: opened on B, once, in the order pinned.
        let t = Instant::now();
        fa.pin("https://mail.example/inbox#all");
        fa.pin("https://cal.example/week");
        wait("B opens A's pins", 10, || fb.urls().len() == 2);
        println!(
            "a pin on A was open on B after {} ms",
            t.elapsed().as_millis()
        );
        assert_eq!(
            fb.urls(),
            vec!["https://mail.example/inbox#all", "https://cal.example/week"]
        );
        assert_eq!(fa.urls().len(), 2, "A keeps what it had");

        // The same page pinned on B too, by the user: no new tab on A, and
        // NIRULINK closes no tab the user pinned.
        fb.pin("https://MAIL.example:443/inbox/");
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(fa.urls().len(), 2, "{:?}", fa.urls());
        assert_eq!(fb.urls().len(), 3, "{:?}", fb.urls());

        // Idle: no wakeups (the check runs every five minutes).
        let pid = b.pid();
        let sw = || {
            proc_status(pid, "voluntary_ctxt_switches")
                + proc_status(pid, "nonvoluntary_ctxt_switches")
        };
        std::thread::sleep(Duration::from_millis(500));
        let before = sw();
        std::thread::sleep(Duration::from_secs(3));
        let idle = sw() - before;
        println!(
            "serve B idle: {idle} wakeups in 3 s, RSS {} kB",
            proc_status(pid, "VmRSS")
        );
        assert_eq!(idle, 0, "serve woke up while idle");

        // Unpinned on B (by B's slow clock, after A's pin): closed on A.
        fb.unpin("https://cal.example/week");
        wait("A closes the unpinned tab", 10, || {
            !fa.has("https://cal.example/week")
        });
        std::thread::sleep(Duration::from_millis(1000));
        assert!(!fb.has("https://cal.example/week"), "it does not come back");
        assert!(b.says().contains("1 unpinned here"), "{}", b.says());

        // B's serve is down (its session ended, the laptop sleeps): A pins
        // more and cannot reach it.
        b.stop();
        fa.pin("https://notes.example/");
        wait("A notices B is gone", 10, || {
            a.says().contains("b: not reachable")
        });
        // B is back: it catches up at once.
        let t = Instant::now();
        b.start();
        wait("B catches up", 10, || fb.has("https://notes.example/"));
        println!(
            "B caught up {} ms after its serve started",
            t.elapsed().as_millis()
        );

        // Offline in Tailscale: nothing is tried; `nirulink pins sync`
        // after it is back sends it.
        a.peer_online(false);
        fa.pin("https://chat.example/");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!fb.has("https://chat.example/"));
        let (code, out) = a.cli(&["pins", "status"]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("Pinned-tab sync: on"), "{out}");
        assert!(out.contains("offline"), "{out}");
        a.peer_online(true);
        let (code, out) = a.cli(&["pins", "sync"]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("b: in sync"), "{out}");
        wait("B gets the pin made while it was offline", 10, || {
            fb.has("https://chat.example/")
        });

        // Off on B: B takes nothing and sends nothing.
        let (code, out) = b.cli(&["pins", "off"]);
        assert_eq!(code, 0, "{out}");
        assert!(
            std::fs::read_to_string(b.p.home.join(".config/nirulink/config"))
                .unwrap()
                .contains("pinned_tabs = off")
        );
        std::thread::sleep(Duration::from_millis(500));
        fa.pin("https://wiki.example/");
        wait("A hears B is off", 10, || {
            a.says().contains("is off on this machine")
        });
        assert!(!fb.has("https://wiki.example/"));
        let (code, out) = b.cli(&["pins", "sync"]);
        assert_eq!(code, 1, "{out}");
        // On again: B catches up.
        let (code, _) = b.cli(&["pins", "on"]);
        assert_eq!(code, 0);
        wait("B is on again and catches up", 10, || {
            fb.has("https://wiki.example/")
        });

        // Both lists are the same, every page once.
        let norm = |v: Vec<String>| {
            let mut v: Vec<String> = v
                .iter()
                .map(|u| nirulink_proto::pins::key(u).unwrap())
                .collect();
            v.sort();
            v
        };
        let unique = |v: Vec<String>| {
            let mut v = norm(v);
            v.dedup();
            v
        };
        wait("both sides agree", 10, || {
            unique(fa.urls()) == unique(fb.urls())
        });
        let keys = norm(fa.urls());
        let mut unique = keys.clone();
        unique.dedup();
        assert_eq!(keys, unique, "no page twice on A");
        assert_eq!(keys.len(), 4, "{keys:?}");
        let (_, list) = a.cli(&["pins", "list"]);
        assert!(list.contains("https://wiki.example/"), "{list}");
        assert!(!list.contains("cal.example"), "{list}");

        // The state file is private.
        let state = a.p.home.join(".local/state/nirulink/pins.json");
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600
        );
        println!("--- A's log\n{}--- B's log\n{}", a.says(), b.says());
    }));
    let left = kill_leftovers(&marker);
    if let Err(e) = result {
        eprintln!("kept {} for a look", root.display());
        std::panic::resume_unwind(e);
    }
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(left, 0, "processes outlived the test");
}

// ------------------------------------------------------------ real Helium

/// The pinned tabs of a profile's normal windows: `(url, window index)`.
fn helium_pins(sock: &Path) -> Vec<(String, usize)> {
    let app: pb::BrowserApp = match pb::call(
        sock,
        &Request::Dump { v: pb::VERSION },
        Duration::from_secs(5),
    ) {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    app.windows
        .iter()
        .enumerate()
        .flat_map(|(i, w)| {
            w.state
                .tabs
                .iter()
                .filter(|t| t.pinned)
                .map(move |t| (t.url.clone(), i))
        })
        .collect()
}

fn helium_dump(sock: &Path) -> Vec<BrowserWindow> {
    pb::call::<pb::BrowserApp>(
        sock,
        &Request::Dump { v: pb::VERSION },
        Duration::from_secs(5),
    )
    .map(|a| a.windows.into_iter().map(|w| w.state).collect())
    .unwrap_or_default()
}

fn xdotool(display: &str, args: &[&str]) -> String {
    let out = Command::new("xdotool")
        .args(args)
        .env("DISPLAY", display)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
#[ignore = "needs Helium (/opt/helium/helium or NIRULINK_HELIUM), Xvfb and xdotool"]
fn pinned_tabs_in_real_helium() {
    let (da, db) = displays();
    let root = root("pins-helium");
    let marker = root.to_string_lossy().into_owned();
    let host = Path::new(env!("CARGO_BIN_EXE_nirulink")).with_file_name("nirulink-browser");
    assert!(
        host.exists(),
        "build nirulink-browser first: cargo build --release --workspace"
    );
    let ext = Path::new(env!("CARGO_MANIFEST_DIR")).join("extension");
    let base = pages();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _xa = xvfb(&da);
        let _xb = xvfb(&db);
        let (mut a, mut b) = two_sides(&root, &da, &db);
        a.p.install(&host, None);
        b.p.install(&host, None);
        a.start();
        b.start();

        // A and B run Helium with the extension; B has two windows.
        let ha =
            a.p.helium(Some(&ext), &format!("{base}/p/0"), &root.join("a.log"));
        let hb =
            b.p.helium(Some(&ext), &format!("{base}/p/90"), &root.join("b.log"));
        let mut sa = None;
        let mut sb = None;
        wait("both hosts connect", 30, || {
            sa = sa.clone().or_else(|| a.p.host_socket());
            sb = sb.clone().or_else(|| b.p.host_socket());
            sa.is_some() && sb.is_some()
        });
        let (sa, sb) = (sa.unwrap(), sb.unwrap());
        let restore = |sock: &Path, windows: Vec<BrowserWindow>| {
            let r: pb::RestoreReply = pb::call(
                sock,
                &Request::Restore {
                    v: pb::VERSION,
                    state: BrowserState {
                        windows,
                        adopt_first: false,
                    },
                },
                Duration::from_secs(30),
            )
            .unwrap();
            assert!(r.ok, "{r:?}");
        };
        let page = |n: usize, pinned: bool, active: bool| BrowserTab {
            url: format!("{base}/p/{n}"),
            pinned,
            active,
            ..Default::default()
        };
        // B's second window, its active tab /p/92.
        restore(
            &sb,
            vec![BrowserWindow {
                state: "normal".into(),
                tabs: vec![page(91, false, false), page(92, false, true)],
                ..Default::default()
            }],
        );
        // A web-app window on B: never gets pinned tabs, never reports.
        let mut c = Command::new(browser_common::helium_bin());
        c.arg(format!("--user-data-dir={}", b.p.data_dir().display()))
            .arg(format!("--app={base}/p/95"));
        b.p.env(&mut c);
        assert!(c.status().unwrap().success());
        wait("the web-app window opens", 20, || {
            !xdotool(&db, &["search", "--name", "Page 95"]).is_empty()
        });
        // The first report waits for the session to settle.
        std::thread::sleep(Duration::from_secs(4));
        let b_before = helium_dump(&sb);
        let focus_before = xdotool(&db, &["getwindowfocus"]);

        // The user pins two pages on A (a window opened with pinned tabs is
        // what a user pinning them looks like to the extension).
        let t = Instant::now();
        restore(
            &sa,
            vec![BrowserWindow {
                state: "normal".into(),
                tabs: vec![
                    page(1, true, false),
                    page(2, true, false),
                    page(3, false, true),
                ],
                ..Default::default()
            }],
        );
        let pinned_b = || {
            let mut v: Vec<String> = helium_pins(&sb).into_iter().map(|p| p.0).collect();
            v.sort();
            v
        };
        wait("B gets A's pinned tabs", 20, || {
            pinned_b() == vec![format!("{base}/p/1"), format!("{base}/p/2")]
        });
        println!(
            "pinned on A, pinned on B after {} ms",
            t.elapsed().as_millis()
        );
        // In the background: B's active tabs and focus did not change, and
        // nothing went into the web app. (Helium keeps one set of pinned
        // tabs and shows it in the focused window.)
        let after = helium_dump(&sb);
        let windows: std::collections::HashSet<usize> =
            helium_pins(&sb).iter().map(|(_, w)| *w).collect();
        assert_eq!(windows.len(), 1, "{after:?}");
        let active = |ws: &[BrowserWindow]| -> Vec<String> {
            ws.iter()
                .flat_map(|w| w.tabs.iter().filter(|t| t.active).map(|t| t.url.clone()))
                .collect()
        };
        assert_eq!(active(&after), active(&b_before));
        assert_eq!(xdotool(&db, &["getwindowfocus"]), focus_before);
        let app_windows = xdotool(&db, &["search", "--name", "Page 95"]);
        assert_eq!(app_windows.lines().count(), 1);

        // Pinned on B as well (the same page): still one tab each.
        restore(
            &sb,
            vec![BrowserWindow {
                state: "normal".into(),
                tabs: vec![page(1, true, false), page(93, false, true)],
                ..Default::default()
            }],
        );
        std::thread::sleep(Duration::from_secs(3));
        let count = |s: &Path, n: usize| {
            helium_pins(s)
                .iter()
                .filter(|(u, _)| u.ends_with(&format!("/p/{n}")))
                .count()
        };
        assert_eq!(count(&sa, 1), 1);
        assert_eq!(count(&sb, 1), 1, "{:?}", helium_pins(&sb));
        assert_eq!(count(&sb, 2), 1, "{:?}", helium_pins(&sb));
        assert_eq!(helium_pins(&sa).len(), 2, "{:?}", helium_pins(&sa));

        // The user unpins a pinned tab on A: right click on the first
        // pinned tab, "Unpin" (Helium closes no pinned tab with Ctrl+W or a
        // middle click; unpinning is how one goes). It goes on B too.
        let win = helium_dump(&sa)
            .into_iter()
            .find(|w| w.tabs.iter().any(|t| t.pinned))
            .expect("A's window with the pinned tabs");
        let closed = win.tabs.iter().find(|t| t.pinned).unwrap().url.clone();
        let wa = xdotool(
            &da,
            &[
                "search",
                "--onlyvisible",
                "--name",
                &format!("^{} - ", win.title),
            ],
        );
        let wa = wa.lines().next().expect("A's window").to_string();
        // No window manager here: raise it, then the menu.
        xdotool(&da, &["windowraise", &wa]);
        std::thread::sleep(Duration::from_millis(300));
        xdotool(
            &da,
            &["mousemove", "--window", &wa, "22", "17", "click", "3"],
        );
        std::thread::sleep(Duration::from_millis(700));
        xdotool(
            &da,
            &["mousemove", "--window", &wa, "90", "213", "click", "1"],
        );
        let gone = closed.rsplit('/').next().unwrap().parse::<usize>().unwrap();
        wait("the tab is unpinned on A", 10, || count(&sa, gone) == 0);
        wait("and on B", 20, || count(&sb, gone) == 0);
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(count(&sa, gone), 0, "it does not come back");
        assert_eq!(helium_pins(&sa).len(), 1);
        assert_eq!(helium_pins(&sb).len(), 1);

        // A quits (all windows close: no unpin) and starts again with its
        // session: nothing doubles, nothing is lost on B.
        drop(ha);
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(helium_pins(&sb).len(), 1, "quitting A unpinned nothing");
        let ha =
            a.p.helium(Some(&ext), &format!("{base}/p/0"), &root.join("a2.log"));
        let mut sa = None;
        wait("A's host connects again", 30, || {
            sa = a.p.host_socket();
            sa.is_some()
        });
        let sa = sa.unwrap();
        // The first report waits 3 s for the session; then one tab per page.
        std::thread::sleep(Duration::from_secs(6));
        let pins_a = helium_pins(&sa);
        println!("A after a restart: {pins_a:?}");
        assert_eq!(pins_a.len(), 1, "{pins_a:?}");
        assert_eq!(helium_pins(&sb).len(), 1);
        drop(ha);
        drop(hb);
        println!("--- A's log\n{}--- B's log\n{}", a.says(), b.says());
    }));
    std::thread::sleep(Duration::from_millis(500));
    let left = kill_leftovers(&marker);
    std::thread::sleep(Duration::from_millis(300));
    let still = processes_with(&marker).len();
    if let Err(e) = result {
        eprintln!("kept {} for a look", root.display());
        std::panic::resume_unwind(e);
    }
    let _ = std::fs::remove_dir_all(&root);
    let _ = left;
    assert_eq!(still, 0, "processes survived SIGKILL");
}
