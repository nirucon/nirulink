//! End to end, the browser layer: two private Xvfb displays with NIRUWM,
//! a throwaway Helium profile with the extension on the source, `serve`
//! there on loopback, and `nirulink handoff` on the target, where Helium
//! does not run yet. The target's Helium is started by the handoff with the
//! first window's tabs, its extension (installed the way NIRUX installs it)
//! connects and opens the rest; NIRUWM places every window. A second
//! handoff then finds Helium running and opens the windows again through
//! the running extension.
//!
//!   cargo build --release --workspace
//!   NIRUWM_BIN=/path/to/niruwm NIRULINK_E2E_DISPLAYS=":114 :115" \
//!     [NIRULINK_EXTENSION_KEY=KEY.pem] \
//!     cargo test --release --test browser_e2e -- --ignored --nocapture
#[path = "../nirulink-browser/tests/common/mod.rs"]
mod browser_common;
mod common;

use browser_common::{kill_leftovers, pages, processes_with, wait_for, Group, Profile};
use common::*;
use nirulink_proto::browser::{
    self, BrowserApp, BrowserState, BrowserTab, BrowserWindow, Request, RestoreReply, TabGroup,
};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

fn atom(c: &RustConnection, n: &str) -> Atom {
    c.intern_atom(false, n.as_bytes())
        .unwrap()
        .reply()
        .unwrap()
        .atom
}

fn prop(c: &RustConnection, w: Window, n: &str) -> Option<GetPropertyReply> {
    c.get_property(false, w, atom(c, n), AtomEnum::ANY, 0, 1 << 16)
        .ok()?
        .reply()
        .ok()
}

fn u32s(c: &RustConnection, w: Window, n: &str) -> Vec<u32> {
    prop(c, w, n)
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default()
}

fn wait(what: &str, secs: u64, f: impl FnMut() -> bool) {
    assert!(wait_for(what, secs, f), "timed out: {what}");
}

/// Register placements the way `niructl handoff-place` does.
fn place(c: &RustConnection, root: Window, json: &str) -> String {
    let win = c.generate_id().unwrap();
    c.create_window(
        0,
        win,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    c.change_property8(
        PropMode::REPLACE,
        win,
        atom(c, "_NIRUWM_PLACE"),
        atom(c, "UTF8_STRING"),
        json.as_bytes(),
    )
    .unwrap();
    c.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ClientMessageEvent::new(32, root, atom(c, "_NIRUWM_COMMAND"), [26, win, 0, 0, 0]),
    )
    .unwrap();
    c.flush().unwrap();
    let mut answer = String::new();
    wait("placement answer", 5, || {
        let r = prop(c, win, "_NIRUWM_PLACE_RESULT").unwrap();
        answer = String::from_utf8_lossy(&r.value).to_string();
        r.type_ != 0
    });
    answer
}

struct Desk {
    _x: Group,
    _wm: Group,
    c: RustConnection,
    root: Window,
}

fn desk(display: &str, dir: &Path, niruwm: &Path) -> Desk {
    assert!(display != ":0", "never the live display");
    let n = display.trim_start_matches(':');
    let x = Group(
        Command::new("Xvfb")
            .args([display, "-screen", "0", "1600x1000x24", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("Xvfb"),
    );
    let mut conn = None;
    wait("Xvfb up", 10, || {
        conn = x11rb::connect(Some(display)).ok();
        conn.is_some()
    });
    let (c, s) = conn.unwrap();
    let root = c.setup().roots[s].root;
    let cfg = dir.join(format!("wm{n}"));
    std::fs::create_dir_all(cfg.join("niruwm")).unwrap();
    std::fs::write(
        cfg.join("niruwm/config.toml"),
        "theme = \"niru-noir\"\n[bar]\nenabled = false\n[wallpaper]\nenabled = false\n",
    )
    .unwrap();
    let wm = Group(
        Command::new(niruwm)
            .env("DISPLAY", display)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_STATE_HOME", cfg.join("state"))
            .env("PATH", "/usr/bin:/bin")
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    wait("NIRUWM with handoff", 10, || {
        u32s(&c, root, "_NET_SUPPORTING_WM_CHECK")
            .first()
            .is_some_and(|check| u32s(&c, *check, "_NIRUWM_HANDOFF_CONTROL") == vec![1])
    });
    Desk {
        _x: x,
        _wm: wm,
        c,
        root,
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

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

/// Helium windows on a display: (window, workspace).
fn helium_windows(c: &RustConnection, root: Window) -> Vec<(Window, u32)> {
    u32s(c, root, "_NET_CLIENT_LIST")
        .into_iter()
        .filter(|w| {
            prop(c, *w, "WM_CLASS").is_some_and(|r| {
                String::from_utf8_lossy(&r.value)
                    .to_ascii_lowercase()
                    .contains("helium")
            })
        })
        .map(|w| {
            (
                w,
                u32s(c, w, "_NET_WM_DESKTOP").first().copied().unwrap_or(99),
            )
        })
        .collect()
}

/// Per window (sorted): its unpinned addresses, the active one and groups.
type Shape = (Vec<String>, Vec<Vec<(String, bool, Option<usize>)>>);

fn shape(app: &BrowserApp) -> Shape {
    let mut pinned: Vec<String> = app
        .windows
        .iter()
        .flat_map(|w| &w.state.tabs)
        .filter(|t| t.pinned)
        .map(|t| t.url.clone())
        .collect();
    pinned.sort();
    pinned.dedup();
    let mut v: Vec<Vec<_>> = app
        .windows
        .iter()
        .map(|w| {
            w.state
                .tabs
                .iter()
                .filter(|t| !t.pinned)
                .map(|t| (t.url.clone(), t.active, t.group))
                .collect()
        })
        .collect();
    v.sort();
    (pinned, v)
}

#[test]
#[ignore = "needs Xvfb, Helium, NIRUWM_BIN and a built nirulink-browser"]
fn browser_tabs_move_with_a_handoff() {
    let niruwm = PathBuf::from(std::env::var("NIRUWM_BIN").expect("NIRUWM_BIN"));
    let displays = std::env::var("NIRULINK_E2E_DISPLAYS").unwrap_or_else(|_| ":114 :115".into());
    let mut displays = displays.split_whitespace();
    let (sd, td) = (displays.next().unwrap(), displays.next().unwrap());
    let host = Path::new(env!("CARGO_BIN_EXE_nirulink")).with_file_name("nirulink-browser");
    assert!(
        host.is_file(),
        "{} is missing: cargo build --workspace first",
        host.display()
    );
    let ext = Path::new(env!("CARGO_MANIFEST_DIR")).join("extension");
    let dir = std::env::temp_dir().join(format!("nirulink-browser-handoff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.to_string_lossy().into_owned();
    let base = pages();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let api = FakeLocalApi::start(
            &dir,
            Answers {
                status: status_json("nSELF1", &[("nPEER1", "source", "100.64.0.1", true)]),
                whois: Some(whois_json("nPEER1", LOGIN, &[])),
            },
        );
        let source = desk(sd, &dir, &niruwm);
        let target = desk(td, &dir, &niruwm);
        let src = Profile::new(&dir, "src", sd);
        let tgt = Profile::new(&dir, "tgt", td);
        for p in [&src, &tgt] {
            let d = p.home.join(".config/nirulink");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("trusted"), "nPEER1 name=test\n").unwrap();
        }

        // The source: Helium with the extension, a start window on
        // workspace 1, then two windows restored into it, placed on
        // workspace 3 (floating) and 5 (focused).
        src.install(&host, None);
        let src_helium = src.helium(Some(&ext), &format!("{base}/p/0"), &dir.join("src.log"));
        let browser_pid = src_helium.0.id();
        let mut sock = None;
        wait("source host connects", 30, || {
            sock = src.host_socket();
            sock.is_some()
        });
        let sock = sock.unwrap();
        wait("source start window", 20, || {
            helium_windows(&source.c, source.root).len() == 1
        });
        let placed = place(
            &source.c,
            source.root,
            &format!(
                r#"{{"v":1,"placements":[
                {{"pid":{browser_pid},"tag":2,"floating":true,"geometry":{{"x":100,"y":80,"w":900,"h":600}}}},
                {{"pid":{browser_pid},"tag":4,"focused":true}}],"view":[{{"monitor":0,"tag":4}}]}}"#
            ),
        );
        assert_eq!(placed, "ok 2");
        let tab = |n: usize, active: bool, pinned: bool, group: Option<usize>| BrowserTab {
            url: format!("{base}/p/{n}"),
            active,
            pinned,
            group,
            ..Default::default()
        };
        let windows = vec![
            BrowserWindow {
                tabs: (1..=6)
                    .map(|n| tab(n, n == 4, n == 1, (2..=3).contains(&n).then_some(0)))
                    .collect(),
                groups: vec![TabGroup::default()],
                ..Default::default()
            },
            BrowserWindow {
                tabs: (7..=10).map(|n| tab(n, n == 9, false, None)).collect(),
                ..Default::default()
            },
        ];
        let reply: RestoreReply = browser::call(
            &sock,
            &Request::Restore {
                v: browser::VERSION,
                state: BrowserState {
                    windows,
                    adopt_first: false,
                },
            },
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(reply.ok, "{reply:?}");
        wait("source has 3 windows on workspaces 1, 3, 5", 20, || {
            let mut tags: Vec<u32> = helium_windows(&source.c, source.root)
                .iter()
                .map(|w| w.1)
                .collect();
            tags.sort();
            tags == vec![0, 2, 4]
        });
        let mut on_source = dump(&sock);
        wait("source pages loaded", 30, || {
            on_source = dump(&sock);
            on_source
                .windows
                .iter()
                .flat_map(|w| &w.state.tabs)
                .filter(|t| !t.pinned)
                .all(|t| t.title.starts_with("Page "))
        });
        let want = shape(&on_source);

        // serve on the source.
        let port = free_port();
        let bind = format!("127.0.0.1:{port}");
        let serve_log = dir.join("serve.log");
        let _serve = Group(
            Command::new(env!("CARGO_BIN_EXE_nirulink"))
                .arg("serve")
                .env("DISPLAY", sd)
                .env("XDG_CONFIG_HOME", src.home.join(".config"))
                .env("XDG_RUNTIME_DIR", &src.run)
                .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
                .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
                .env("NIRULINK_TEST_BIND", &bind)
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&serve_log).unwrap())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        wait("serve listening", 10, || {
            std::fs::read_to_string(&serve_log).is_ok_and(|l| l.contains("listening on"))
        });

        // The target: Helium installed (not running) the way NIRUX does it.
        // `helium` on PATH is a wrapper that keeps it in the throwaway
        // profile (and loads the extension unpacked without the key).
        let crx = std::env::var_os("NIRULINK_EXTENSION_KEY").map(|key| {
            let out = dir.join("nirulink-extension.crx");
            let st = Command::new("python3")
                .arg("-I")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/pack-crx.py"))
                .arg("--key")
                .arg(&key)
                .arg("--out")
                .arg(&out)
                .arg(&ext)
                .status()
                .unwrap();
            assert!(st.success());
            out
        });
        tgt.install(&host, crx.as_deref());
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let load = if crx.is_some() {
            String::new()
        } else {
            format!(
                " --load-extension={} --disable-features=DisableLoadExtensionCommandLineSwitch",
                ext.display()
            )
        };
        std::fs::write(
            bin.join("helium"),
            format!(
                "#!/bin/sh\nexec {} --user-data-dir=\"$HOME/.config/net.imput.helium\" --no-first-run --no-default-browser-check --password-store=basic{load} \"$@\"\n",
                browser_common::helium_bin().display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(bin.join("helium"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let handoff = || {
            let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
            c.args(["handoff", "source", "--json", "--timeout", "30"]);
            tgt.env(&mut c);
            c.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
                .env("NIRULINK_TEST_PEER", &bind);
            let start = Instant::now();
            let out = c.output().unwrap();
            let ms = start.elapsed().as_millis();
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            let events: Vec<serde_json::Value> = text
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            (out.status.code().unwrap_or(-1), events, text, ms)
        };

        // A dry run lists the browser windows.
        {
            let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
            c.args(["handoff", "source", "--json", "--dry-run"]);
            tgt.env(&mut c);
            c.env("NIRULINK_LOCALAPI_SOCKET", &api.path)
                .env("NIRULINK_TEST_PEER", &bind);
            let text = String::from_utf8_lossy(&c.output().unwrap().stdout).to_string();
            assert_eq!(text.matches("\"would-open\"").count(), 3, "{text}");
            assert!(!text.contains("would-start"), "{text}");
        }

        // 1. Helium does not run on the target.
        let (code, events, text, ms) = handoff();
        assert_eq!(
            code,
            0,
            "{text}\n{}",
            std::fs::read_to_string(&serve_log).unwrap_or_default()
        );
        let done = events.iter().find(|e| e["event"] == "done").unwrap();
        let b = events.iter().find(|e| e["event"] == "browser").unwrap();
        println!(
            "handoff, Helium not running: browser windows asked for after {} ms, all 3 placed after {} ms ({ms} ms with process start)",
            b["browser_ms"], done["total_ms"]
        );
        let mut tsock = None;
        wait("target host", 10, || {
            tsock = tgt.host_socket();
            tsock.is_some()
        });
        let tsock = tsock.unwrap();
        let mut got = None;
        let same = wait_for("target has what the source had", 30, || {
            let d = dump(&tsock);
            let ok = shape(&d) == want;
            got = Some(d);
            ok
        });
        assert!(same, "target {:?}\nsource {:?}", shape(&got.unwrap()), want);
        let mut tags: Vec<u32> = helium_windows(&target.c, target.root)
            .iter()
            .map(|w| w.1)
            .collect();
        tags.sort();
        assert_eq!(tags, vec![0, 2, 4], "workspaces on the target");
        wait("target shows workspace 5", 10, || {
            u32s(&target.c, target.root, "_NET_CURRENT_DESKTOP") == vec![4]
        });
        let log = std::fs::read_to_string(&serve_log).unwrap();
        assert!(log.contains("browser tab(s)"), "{log}");

        // 2. Helium runs on the target, with the extension: three more.
        let (code, events, text, ms) = handoff();
        assert_eq!(code, 0, "{text}");
        let done = events.iter().find(|e| e["event"] == "done").unwrap();
        let b = events.iter().find(|e| e["event"] == "browser").unwrap();
        println!(
            "handoff, Helium running: browser windows asked for after {} ms, all 3 placed after {} ms ({ms} ms with process start)",
            b["browser_ms"], done["total_ms"]
        );
        let mut tags: Vec<u32> = helium_windows(&target.c, target.root)
            .iter()
            .map(|w| w.1)
            .collect();
        tags.sort();
        assert_eq!(tags, vec![0, 0, 2, 2, 4, 4]);
        drop(src_helium);
    }));
    std::thread::sleep(Duration::from_millis(300));
    // The target's Helium was started by the handoff: end it, and anything
    // else still running with the temporary directory.
    for pid in processes_with(&marker) {
        // SAFETY: processes running with our temporary HOME.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    }
    std::thread::sleep(Duration::from_secs(2));
    let left = kill_leftovers(&marker);
    std::thread::sleep(Duration::from_millis(300));
    let still = processes_with(&marker).len();
    if let Err(e) = result {
        eprintln!(
            "kept {} for a look ({left} leftovers killed)",
            dir.display()
        );
        std::panic::resume_unwind(e);
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(still, 0, "processes survived SIGKILL");
}
