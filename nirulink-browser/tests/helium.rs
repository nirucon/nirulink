//! End to end with real Helium: two throwaway profiles on two private Xvfb
//! displays, local pages from a loopback server, no network.
//!
//! Profile A loads the unpacked extension; windows with 30 tabs (pinned
//! tabs, groups, an active tab per window) are restored into it, plus a
//! private window that must never show up. Its dump is then restored into
//! profile B, which gets the extension the way NIRUX installs it (the
//! packed CRX through `External Extensions`, when NIRULINK_EXTENSION_KEY
//! names the signing key; else unpacked too). B's dump must match.
//!
//!   cargo build --release -p nirulink-browser
//!   NIRULINK_BROWSER_DISPLAYS=":114 :115" NIRULINK_EXTENSION_KEY=KEY.pem \
//!     cargo test --release -p nirulink-browser --test helium -- --ignored --nocapture
mod common;

use common::*;
use nirulink_proto::browser::{
    self, BrowserApp, BrowserState, BrowserTab, BrowserWindow, Request, RestoreReply, TabGroup,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn dump(sock: &Path) -> BrowserApp {
    browser::call(
        sock,
        &Request::Dump {
            v: browser::VERSION,
        },
        Duration::from_secs(5),
    )
    .unwrap()
}

fn restore(sock: &Path, windows: Vec<BrowserWindow>) -> RestoreReply {
    browser::call(
        sock,
        &Request::Restore {
            v: browser::VERSION,
            state: BrowserState {
                windows,
                adopt_first: false,
            },
        },
        Duration::from_secs(30),
    )
    .unwrap()
}

fn tab(base: &str, n: usize, active: bool, pinned: bool, group: Option<usize>) -> BrowserTab {
    BrowserTab {
        url: format!("{base}/p/{n}"),
        title: String::new(),
        pinned,
        active,
        group,
    }
}

/// Three windows, 30 tabs.
fn fixture(base: &str) -> Vec<BrowserWindow> {
    let w1 = (1..=12)
        .map(|n| tab(base, n, n == 7, n <= 2, (3..=5).contains(&n).then_some(0)))
        .collect();
    let w2 = (13..=22)
        .map(|n| {
            let group = match n {
                13 | 14 => Some(0),
                15 => Some(1),
                _ => None,
            };
            tab(base, n, n == 20, false, group)
        })
        .collect();
    let w3 = (23..=30)
        .map(|n| tab(base, n, n == 23, false, None))
        .collect();
    let window = |tabs: Vec<BrowserTab>, groups: usize, x: i32| BrowserWindow {
        state: "normal".into(),
        bounds: Some(nirulink_proto::Geometry {
            x,
            y: 40,
            w: 900,
            h: 700,
        }),
        tabs,
        groups: vec![TabGroup::default(); groups],
        ..Default::default()
    };
    vec![window(w1, 1, 0), window(w2, 2, 300), window(w3, 0, 600)]
}

/// What must survive: the pinned addresses (Helium shows pinned tabs in
/// every window, so they are one set), and per window, per other tab, its
/// address, whether it is active and its group. The window each browser
/// was started with (`/p/0`) is not part of it.
type Shape = (Vec<String>, Vec<Vec<(String, bool, Option<usize>)>>);

fn shape_of(windows: &[BrowserWindow]) -> Shape {
    let mut pinned: Vec<String> = windows
        .iter()
        .flat_map(|w| &w.tabs)
        .filter(|t| t.pinned)
        .map(|t| t.url.clone())
        .collect();
    pinned.sort();
    pinned.dedup();
    let mut v: Vec<Vec<_>> = windows
        .iter()
        .filter(|w| !w.tabs.iter().any(|t| t.url.ends_with("/p/0")))
        .map(|w| {
            w.tabs
                .iter()
                .filter(|t| !t.pinned)
                .map(|t| (t.url.clone(), t.active, t.group))
                .collect()
        })
        .collect();
    v.sort();
    (pinned, v)
}

fn shape(app: &BrowserApp) -> Shape {
    let windows: Vec<BrowserWindow> = app.windows.iter().map(|w| w.state.clone()).collect();
    shape_of(&windows)
}

/// The dump has the wanted shape and every page (but the pinned ones, which
/// Helium may show unloaded in some windows) has loaded.
fn arrived(app: &BrowserApp, want: &Shape) -> bool {
    &shape(app) == want
        && app
            .windows
            .iter()
            .flat_map(|w| &w.state.tabs)
            .filter(|t| !t.pinned)
            .all(|t| t.title.starts_with("Page "))
}

fn crx(root: &Path) -> Option<PathBuf> {
    let key = std::env::var_os("NIRULINK_EXTENSION_KEY")?;
    let out = root.join("nirulink-extension.crx");
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let st = Command::new("python3")
        .arg("-I")
        .arg(manifest_dir.join("../tools/pack-crx.py"))
        .arg("--key")
        .arg(&key)
        .arg("--out")
        .arg(&out)
        .arg(manifest_dir.join("../extension"))
        .status()
        .unwrap();
    assert!(st.success(), "pack-crx");
    Some(out)
}

#[test]
#[ignore = "needs Helium (/opt/helium/helium or NIRULINK_HELIUM) and Xvfb"]
fn tabs_move_between_two_throwaway_profiles() {
    let displays =
        std::env::var("NIRULINK_BROWSER_DISPLAYS").unwrap_or_else(|_| ":114 :115".into());
    let mut displays = displays.split_whitespace();
    let (da, db) = (displays.next().unwrap(), displays.next().unwrap());
    let root = std::env::temp_dir().join(format!("nirulink-browser-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let marker = root.to_string_lossy().into_owned();
    let host = PathBuf::from(env!("CARGO_BIN_EXE_nirulink-browser"));
    let ext = Path::new(env!("CARGO_MANIFEST_DIR")).join("../extension");
    let base = pages();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _xa = xvfb(da);
        let _xb = xvfb(db);
        let a = Profile::new(&root, "a", da);
        let b = Profile::new(&root, "b", db);
        a.install(&host, None);
        let packed = crx(&root);
        b.install(&host, packed.as_deref());

        // A: the extension unpacked, as a developer would.
        let started = Instant::now();
        let ha = a.helium(Some(&ext), &format!("{base}/p/0"), &root.join("a.log"));
        let mut sock_a = None;
        wait("A's host connects", 30, || {
            sock_a = a.host_socket();
            sock_a.is_some()
        });
        let sock_a = sock_a.unwrap();
        println!(
            "A: Helium start to host connected: {} ms",
            started.elapsed().as_millis()
        );
        let host_pid = peer_pid(&sock_a);

        let want = fixture(&base);
        let reply = restore(&sock_a, want.clone());
        assert!(reply.ok, "{reply:?}");
        assert_eq!((reply.opened, reply.tabs), (3, 30), "{reply:?}");
        let want_shape = shape_of(&want);
        let mut loaded = None;
        let waited = wait_for("A shows the 30 tabs", 60, || {
            let d = dump(&sock_a);
            let ok = arrived(&d, &want_shape);
            loaded = Some(d);
            ok
        });
        let dumped = loaded.unwrap();
        assert!(waited, "A is not what was restored: {:?}", shape(&dumped));
        assert_eq!(dumped.app, "browser");
        assert!(dumped.browser.contains("helium"), "{}", dumped.browser);

        // A private window: it must never be reported.
        let mut c = Command::new(helium_bin());
        c.arg(format!("--user-data-dir={}", a.data_dir().display()))
            .arg("--incognito")
            .arg(format!("{base}/secret"));
        a.env(&mut c);
        let st = c.status().unwrap();
        assert!(st.success());
        wait("the private window opens", 20, || {
            Command::new("xdotool")
                .args(["search", "--name", "Secret page"])
                .env("DISPLAY", da)
                .output()
                .is_ok_and(|o| !o.stdout.is_empty())
        });

        // Dump timing for 30 tabs, and the host's size and idleness.
        let mut times = Vec::new();
        let mut last = None;
        for _ in 0..20 {
            let t = Instant::now();
            let d = dump(&sock_a);
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            last = Some(d);
        }
        let last = last.unwrap();
        let text = serde_json::to_string(&last).unwrap();
        assert!(
            !text.contains("secret") && !text.contains("Secret"),
            "a private window leaked: {text}"
        );
        assert_eq!(shape(&last), want_shape);
        times.sort_by(|x, y| x.partial_cmp(y).unwrap());
        println!(
            "dump of 30 tabs in 3 windows: median {:.1} ms, max {:.1} ms, {} bytes",
            times[times.len() / 2],
            times[times.len() - 1],
            text.len()
        );
        let switches = |p| {
            proc_status(p, "voluntary_ctxt_switches") + proc_status(p, "nonvoluntary_ctxt_switches")
        };
        // The extension reports where pinned tabs are a few seconds after
        // they load (the pinned-tab sync): let that pass first.
        std::thread::sleep(Duration::from_secs(6));
        let before = switches(host_pid);
        std::thread::sleep(Duration::from_secs(5));
        let idle = switches(host_pid) - before;
        let rss = proc_status(host_pid, "VmRSS");
        println!("host: RSS {rss} kB, {idle} wakeups in 5 s idle");
        assert_eq!(idle, 0, "the host woke up while idle");

        // B: the extension as NIRUX installs it, when the key is at hand.
        let started = Instant::now();
        let hb = if packed.is_some() {
            println!("B: extension from the packed CRX (External Extensions)");
            b.helium(None, &format!("{base}/p/0"), &root.join("b.log"))
        } else {
            println!("B: NIRULINK_EXTENSION_KEY not set; extension unpacked");
            b.helium(Some(&ext), &format!("{base}/p/0"), &root.join("b.log"))
        };
        let mut sock_b = None;
        wait("B's host connects", 60, || {
            sock_b = b.host_socket();
            sock_b.is_some()
        });
        let sock_b = sock_b.unwrap();
        println!(
            "B: Helium start to host connected: {} ms",
            started.elapsed().as_millis()
        );
        let t = Instant::now();
        let reply = restore(
            &sock_b,
            last.windows.iter().map(|w| w.state.clone()).collect(),
        );
        println!(
            "restore of 30 tabs into B answered in {} ms",
            t.elapsed().as_millis()
        );
        assert!(reply.ok, "{reply:?}");
        // A's start window comes along too.
        assert_eq!(reply.opened, 4, "{reply:?}");
        let mut loaded = None;
        let waited = wait_for("B shows the 30 tabs", 60, || {
            let d = dump(&sock_b);
            let ok = arrived(&d, &want_shape);
            loaded = Some(d);
            ok
        });
        assert!(waited, "B is not what A had: {:?}", shape(&loaded.unwrap()));

        // The host leaves with its browser, and takes its socket along.
        drop(ha);
        wait("A's host is gone", 10, || {
            !Path::new(&format!("/proc/{host_pid}")).exists()
        });
        wait("A's socket is removed", 10, || !sock_a.exists());
        drop(hb);
    }));
    // Whatever happened: nothing of ours may keep running.
    std::thread::sleep(Duration::from_millis(500));
    let left = kill_leftovers(&marker);
    std::thread::sleep(Duration::from_millis(300));
    let still = processes_with(&marker).len();
    if let Err(e) = result {
        eprintln!("kept {} for a look", root.display());
        std::panic::resume_unwind(e);
    }
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(left, 0, "processes outlived their process group");
    assert_eq!(still, 0, "processes survived SIGKILL");
}
