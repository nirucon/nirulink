//! End to end: two private X servers act as source and target, each with
//! its own NIRUWM; `nirulink serve` runs on the source bound to 127.0.0.1
//! (the loopback-only test override), both ends ask a fake LocalAPI, and
//! `nirulink handoff` on the target rebuilds the source's windows.
//!
//! Needs Xvfb, xterm and a NIRUWM with session-dump (0.39 or later):
//!   NIRUWM_BIN=/path/to/niruwm cargo test --test e2e -- --ignored
//! NIRULINK_E2E_DISPLAYS=":102 :103" picks the two display numbers.
//!
//! The content test (the app layer and the clipboard) also needs NIRUTERM
//! 0.4 and NPLAY 2.1 (with the app contract), mpv, ffmpeg and xclip:
//!   NIRUWM_BIN=… NIRUTERM_BIN=… NPLAY_BIN=… cargo test --test e2e -- --ignored
//! NIRULINK_E2E_CONTENT_DISPLAYS=":104 :105" picks its two displays. mpv
//! plays to a null audio output there (MPV_HOME), never to the speakers.
mod common;

use common::*;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct Proc(Child);
impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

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

fn by_instance(c: &RustConnection, root: Window, name: &str) -> Option<Window> {
    u32s(c, root, "_NET_CLIENT_LIST").into_iter().find(|w| {
        prop(c, *w, "WM_CLASS").is_some_and(|r| r.value.starts_with(format!("{name}\0").as_bytes()))
    })
}

fn outer(c: &RustConnection, w: Window) -> (i16, i16, u16, u16) {
    let g = c.get_geometry(w).unwrap().reply().unwrap();
    (
        g.x,
        g.y,
        g.width + 2 * g.border_width,
        g.height + 2 * g.border_width,
    )
}

fn command(c: &RustConnection, root: Window, data: [u32; 5]) {
    c.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ClientMessageEvent::new(32, root, atom(c, "_NIRUWM_COMMAND"), data),
    )
    .unwrap();
    c.flush().unwrap();
}

/// Register placements on a display the way `niructl handoff-place` does.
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
    command(c, root, [26, win, 0, 0, 0]);
    let mut answer = String::new();
    wait("placement answer", 5, || {
        let r = prop(c, win, "_NIRUWM_PLACE_RESULT").unwrap();
        answer = String::from_utf8_lossy(&r.value).to_string();
        r.type_ != 0
    });
    answer
}

struct Desk {
    display: String,
    _x: Proc,
    _wm: Proc,
    c: RustConnection,
    root: Window,
}

fn desk(display: &str, dir: &Path, niruwm: &Path) -> Desk {
    let n = display.trim_start_matches(':');
    let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{n}"));
    let x = Proc(
        Command::new("Xvfb")
            .args([display, "-screen", "0", "1280x1024x24", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
    let wm = Proc(
        Command::new(niruwm)
            .env("DISPLAY", display)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_STATE_HOME", cfg.join("state"))
            .env("PATH", "/usr/bin:/bin")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait("NIRUWM with handoff", 10, || {
        u32s(&c, root, "_NET_SUPPORTING_WM_CHECK")
            .first()
            .is_some_and(|check| u32s(&c, *check, "_NIRUWM_HANDOFF_CONTROL") == vec![1])
    });
    Desk {
        display: display.into(),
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

fn proc_status(pid: u32, key: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        .unwrap()
}

/// The serve budget: under 3 MB RSS for the released static (musl)
/// binary. A glibc build maps some 1.5 MB more of shared libraries, so
/// there only the heap is held to the budget (under 1 MB).
fn rss_budget(pid: u32) {
    let (rss, anon, file) = (
        proc_status(pid, "VmRSS"),
        proc_status(pid, "RssAnon"),
        proc_status(pid, "RssFile"),
    );
    println!("  serve RSS {rss} kB (anon {anon} kB, file {file} kB)");
    if cfg!(debug_assertions) {
        return;
    }
    assert!(anon < 1024, "serve keeps {anon} kB of heap");
    if cfg!(target_env = "musl") {
        assert!(rss < 3 * 1024, "serve RSS {rss} kB is over 3 MB");
    }
}

#[test]
#[ignore = "needs Xvfb, xterm and NIRUWM_BIN (NIRUWM 0.39 or later)"]
fn a_session_moves_between_two_displays() {
    let niruwm = PathBuf::from(std::env::var("NIRUWM_BIN").expect("NIRUWM_BIN"));
    let displays = std::env::var("NIRULINK_E2E_DISPLAYS").unwrap_or_else(|_| ":102 :103".into());
    let mut displays = displays.split_whitespace();
    let (sd, td) = (displays.next().unwrap(), displays.next().unwrap());
    let dir = std::env::temp_dir().join(format!("nirulink-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let api = FakeLocalApi::start(
        &dir,
        Answers {
            status: status_json("nSELF1", &[("nPEER1", "source", "100.64.0.1", true)]),
            whois: Some(whois_json("nPEER1", LOGIN, &[])),
        },
    );
    let source = desk(sd, &dir, &niruwm);
    let target = desk(td, &dir, &niruwm);
    let trusted = |side: &str, id: &str| {
        let d = dir.join(side).join("nirulink");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("trusted"), format!("{id} name=test\n")).unwrap();
    };
    trusted("src", "nPEER1");
    trusted("tgt", "nPEER1");

    // The source session: a floating xterm on workspace 3 and a tiled,
    // focused one on workspace 5, shown.
    let first = r#"{"v":1,"placements":[
        {"instance":"e2eA","tag":2,"floating":true,"geometry":{"x":140,"y":90,"w":420,"h":260}},
        {"instance":"e2eB","tag":4,"focused":true}],"view":[{"monitor":0,"tag":4}]}"#;
    assert_eq!(place(&source.c, source.root, first), "ok 2");
    let xterm = |display: &str, name: &str| {
        Proc(
            Command::new("xterm")
                .args(["-name", name, "-e", "sleep", "120"])
                .env("DISPLAY", display)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let _a = xterm(&source.display, "e2eA");
    let _b = xterm(&source.display, "e2eB");
    wait("source windows", 10, || {
        by_instance(&source.c, source.root, "e2eA").is_some()
            && by_instance(&source.c, source.root, "e2eB").is_some()
    });
    wait("source focus", 10, || {
        u32s(&source.c, source.root, "_NET_CURRENT_DESKTOP") == vec![4]
    });

    // serve on the source, on loopback.
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let serve_log = dir.join("serve.log");
    let mut serve = Proc(
        Command::new(env!("CARGO_BIN_EXE_nirulink"))
            .arg("serve")
            .env("DISPLAY", &source.display)
            .env("XDG_CONFIG_HOME", dir.join("src"))
            .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
            .env("NIRULINK_TEST_BIND", &bind)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&serve_log).unwrap())
            .spawn()
            .unwrap(),
    );
    let serve_says = || std::fs::read_to_string(&serve_log).unwrap_or_default();
    let end = Instant::now() + Duration::from_secs(10);
    while !serve_says().contains("listening on") {
        assert!(
            Instant::now() < end,
            "serve is not listening:\n{}",
            serve_says()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let serve_pid = serve.0.id();

    // Idle: no wakeups at all, and small.
    let before = proc_status(serve_pid, "voluntary_ctxt_switches")
        + proc_status(serve_pid, "nonvoluntary_ctxt_switches");
    std::thread::sleep(Duration::from_secs(5));
    let after = proc_status(serve_pid, "voluntary_ctxt_switches")
        + proc_status(serve_pid, "nonvoluntary_ctxt_switches");
    let rss = proc_status(serve_pid, "VmRSS");
    println!(
        "serve idle: {} wakeups in 5 s, RSS {rss} kB",
        after - before
    );
    assert_eq!(after - before, 0, "serve woke up while idle");
    rss_budget(serve_pid);

    let handoff = |extra: &[&str]| {
        let mut args = vec!["handoff", "source", "--json"];
        args.extend_from_slice(extra);
        let out = Command::new(env!("CARGO_BIN_EXE_nirulink"))
            .args(&args)
            .env("DISPLAY", &target.display)
            .env("HOME", dir.join("home"))
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", dir.join("tgt"))
            .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
            .env("NIRULINK_TEST_PEER", &bind)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let events: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        (out.status.code().unwrap_or(-1), events, text)
    };

    // A dry run changes nothing.
    let (code, events, text) = handoff(&["--dry-run"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "would-start")
            .count(),
        2,
        "{text}"
    );
    assert!(u32s(&target.c, target.root, "_NET_CLIENT_LIST").is_empty());

    // The handoff.
    let (code, events, text) = handoff(&[]);
    assert_eq!(
        code,
        0,
        "{text}\n{}",
        std::fs::read_to_string(&serve_log).unwrap()
    );
    let started = events.iter().find(|e| e["event"] == "started").unwrap();
    let done = events.iter().find(|e| e["event"] == "done").unwrap();
    println!(
        "handoff: snapshot {} ms, windows placed (programs started, placements in) {} ms, all windows mapped {} ms",
        started["snapshot_ms"], started["placed_ms"], done["total_ms"]
    );
    assert!(started["placed_ms"].as_u64().unwrap() < 500, "{text}");
    let wa = by_instance(&target.c, target.root, "e2eA").expect("e2eA on the target");
    let wb = by_instance(&target.c, target.root, "e2eB").expect("e2eB on the target");
    assert_eq!(u32s(&target.c, wa, "_NET_WM_DESKTOP"), vec![2]);
    assert_eq!(u32s(&target.c, wb, "_NET_WM_DESKTOP"), vec![4]);
    wait("target shows workspace 5", 10, || {
        u32s(&target.c, target.root, "_NET_CURRENT_DESKTOP") == vec![4]
    });
    wait("target focus", 10, || {
        u32s(&target.c, target.root, "_NET_ACTIVE_WINDOW") == vec![wb]
    });
    command(&target.c, target.root, [13, 2, 0, 0, 0]);
    wait("floating xterm in place", 10, || {
        outer(&target.c, wa) == (140, 90, 420, 260)
    });
    let rss = proc_status(serve_pid, "VmRSS");
    println!("serve after a handoff: RSS {rss} kB");
    rss_budget(serve_pid);
    // The source is left as it was.
    assert_eq!(u32s(&source.c, source.root, "_NET_CLIENT_LIST").len(), 2);
    wait("serve logged the end", 10, || {
        std::fs::read_to_string(&serve_log).is_ok_and(|l| l.contains("done: 2 restored"))
    });

    // The source no longer trusts the target: nothing is sent.
    trusted("src", "nOTHER1");
    let (code, events, text) = handoff(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(events.iter().any(|e| e["code"] == "not-trusted"), "{text}");
    assert!(std::fs::read_to_string(&serve_log)
        .unwrap()
        .contains("refused 127.0.0.1"));
    // A peer that is another user's is refused by both ends.
    trusted("src", "nPEER1");
    api.set(Answers {
        status: status_json("nSELF1", &[("nPEER1", "source", "100.64.0.1", true)]),
        whois: Some(whois_json("nPEER1", "mallory@example.com", &[])),
    });
    let (code, _, text) = handoff(&[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("not-trusted"), "{text}");

    // Unpairing with `nirulink trust --remove` stops the listener at once
    // (SIGHUP), with or without inotify.
    let out = Command::new(env!("CARGO_BIN_EXE_nirulink"))
        .args(["trust", "--remove", "nPEER1"])
        .env("XDG_CONFIG_HOME", dir.join("src"))
        .output()
        .unwrap();
    assert!(out.status.success());
    wait("serve stopped listening", 10, || {
        std::net::TcpStream::connect(&bind).is_err()
    });
    assert!(serve_says().contains("stopped listening"));
    // Pairing again with `nirulink trust` starts it again.
    api.set(Answers {
        status: status_json("nSELF1", &[("nPEER1", "source", "100.64.0.1", true)]),
        whois: Some(whois_json("nPEER1", LOGIN, &[])),
    });
    let mut pair = Command::new(env!("CARGO_BIN_EXE_nirulink"))
        .args(["trust", "source"])
        .env("XDG_CONFIG_HOME", dir.join("src"))
        .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    pair.stdin.take().unwrap().write_all(b"yes\n").unwrap();
    assert!(pair.wait().unwrap().success());
    wait("serve listening again", 10, || {
        std::net::TcpStream::connect(&bind).is_ok()
    });

    // The session ends: serve leaves with it.
    let Desk { _x, .. } = source;
    drop(_x);
    wait("serve exits with the session", 10, || {
        serve.0.try_wait().unwrap().is_some()
    });
    for w in u32s(&target.c, target.root, "_NET_CLIENT_LIST") {
        if let Some(pid) = u32s(&target.c, w, "_NET_WM_PID").first() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }
    drop(target);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The state a contract app answers, found by its process among the
/// sockets of one runtime folder.
fn dumps(run: &Path) -> Vec<(u32, nirulink_proto::contract::Dump)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(run.join("nirulink/app"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(pid) = name.strip_suffix(".sock").and_then(|p| p.parse().ok()) else {
            continue;
        };
        if let Ok(v) = nirulink_proto::contract::call(
            &e.path(),
            &nirulink_proto::contract::dump_request(),
            Duration::from_millis(500),
        ) {
            if let Some(d) = nirulink_proto::contract::Dump::from_value(&v) {
                out.push((pid, d));
            }
        }
    }
    out
}

fn state_of<'a>(
    d: &'a [(u32, nirulink_proto::contract::Dump)],
    app: &str,
) -> Option<&'a serde_json::Value> {
    d.iter()
        .find(|(_, d)| d.app == app)
        .map(|(_, d)| &d.windows[0].state)
}

fn clipboard(display: &str) -> String {
    Command::new("xclip")
        .args(["-selection", "clipboard", "-o"])
        .env("DISPLAY", display)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

fn set_clipboard(display: &str, text: &str) {
    use std::io::Write as _;
    let mut c = Command::new("xclip")
        .args(["-selection", "clipboard", "-i"])
        .env("DISPLAY", display)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    c.wait().unwrap();
    wait("clipboard set", 5, || clipboard(display) == text);
}

#[test]
#[ignore = "needs Xvfb, xclip, ffmpeg, mpv, NIRUWM_BIN, NIRUTERM_BIN and NPLAY_BIN"]
fn content_moves_between_two_displays() {
    let niruwm = PathBuf::from(std::env::var("NIRUWM_BIN").expect("NIRUWM_BIN"));
    let niruterm = PathBuf::from(std::env::var("NIRUTERM_BIN").expect("NIRUTERM_BIN"));
    let nplay = PathBuf::from(std::env::var("NPLAY_BIN").expect("NPLAY_BIN"));
    let displays =
        std::env::var("NIRULINK_E2E_CONTENT_DISPLAYS").unwrap_or_else(|_| ":104 :105".into());
    let mut displays = displays.split_whitespace();
    let (sd, td) = (displays.next().unwrap(), displays.next().unwrap());
    let dir = std::env::temp_dir().join(format!("nirulink-e2c-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("proj/alpha")).unwrap();
    std::fs::create_dir_all(home.join("Music")).unwrap();
    // The programs, found on PATH like on a NIRUX machine.
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&niruterm, bin.join("niruterm")).unwrap();
    std::os::unix::fs::symlink(&nplay, bin.join("nplay")).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    // Two minutes of a tone, and mpv on a null output.
    let tone = home.join("Music/tone.ogg");
    assert!(Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=120"
        ])
        .arg(&tone)
        .status()
        .unwrap()
        .success());
    std::fs::create_dir_all(dir.join("mpv")).unwrap();
    std::fs::write(dir.join("mpv/mpv.conf"), "ao=null\n").unwrap();
    // Each "host" has its own runtime, config, state and data folders; the
    // home folder is shared (paths are ~-relative anyway).
    let side = |s: &str, sub: &str| dir.join(s).join(sub);
    for s in ["src", "tgt"] {
        for sub in [
            "run",
            "config/nirulink",
            "config/nplay",
            "state",
            "data",
            "cache",
        ] {
            std::fs::create_dir_all(side(s, sub)).unwrap();
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(side(s, "run"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            side(s, "config/nplay/config.ini"),
            format!(
                "[general]\nmusic_dirs = {}\nyoutube_enabled = false\nsr_enabled = false\nnavidrome_enabled = false\nstatistics_enabled = false\ntrack_notifications = false\nmpris_enabled = false\nauto_library_refresh = false\n",
                home.join("Music").display()
            ),
        )
        .unwrap();
        std::fs::write(side(s, "config/nirulink/trusted"), "nPEER2 name=test\n").unwrap();
    }
    let env_of = |c: &mut Command, s: &str, display: &str| {
        c.env("DISPLAY", display)
            .env("HOME", &home)
            .env("PATH", &path)
            .env("MPV_HOME", dir.join("mpv"))
            .env("XDG_RUNTIME_DIR", side(s, "run"))
            .env("XDG_CONFIG_HOME", side(s, "config"))
            .env("XDG_STATE_HOME", side(s, "state"))
            .env("XDG_DATA_HOME", side(s, "data"))
            .env("XDG_CACHE_HOME", side(s, "cache"))
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .env_remove(nirulink_proto::contract::RESTORE_ENV);
    };
    let api = FakeLocalApi::start(
        &dir,
        Answers {
            status: status_json("nSELF2", &[("nPEER2", "source", "100.64.0.2", true)]),
            whois: Some(whois_json("nPEER2", LOGIN, &[])),
        },
    );
    // mpv must not outlive the test, also when it fails.
    struct Mpv(String);
    impl Drop for Mpv {
        fn drop(&mut self) {
            let _ = Command::new("pkill")
                .args(["-f", &format!("input-ipc-server={}/", self.0)])
                .status();
        }
    }
    let _mpv = Mpv(dir.display().to_string());
    let source = desk(sd, &dir, &niruwm);
    let target = desk(td, &dir, &niruwm);

    // The source session: a terminal in ~/proj/alpha, and NPLAY in a
    // terminal playing the tone at 0:30 (seeded through the same restore
    // path a handoff uses).
    let mut term = Command::new("niruterm");
    term.args(["--class", "e2eT"])
        .current_dir(home.join("proj/alpha"));
    env_of(&mut term, "src", sd);
    let _term = Proc(
        term.stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let track = serde_json::json!({"source": "local", "id": "~/Music/tone.ogg", "title": "Tone",
        "path": "~/Music/tone.ogg", "url": "~/Music/tone.ogg", "kind": "track", "seekable": true, "duration": 120.0});
    let seed = nirulink_proto::contract::RestoreFile {
        source: "seed".into(),
        created: nirulink_proto::contract::now_secs(),
        apps: vec![(
            "nplay".into(),
            serde_json::json!({"v": 1, "current": track, "position": 30.0, "playing": true,
                "volume": 70.0, "queue": [track], "play_context": [track], "context_index": 0}),
        )],
        ..Default::default()
    }
    .write(&side("src", "run").join("nirulink/in"), "seed.json")
    .unwrap();
    let mut player = Command::new("niruterm");
    player
        .args(["--class", "e2eP", "-e", "nplay"])
        .current_dir(&home);
    env_of(&mut player, "src", sd);
    player.env(nirulink_proto::contract::RESTORE_ENV, &seed);
    let _player = Proc(
        player
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait("source windows", 10, || {
        by_instance(&source.c, source.root, "e2eT").is_some()
            && by_instance(&source.c, source.root, "e2eP").is_some()
    });
    let mut playing_at = 0.0;
    wait("NPLAY plays on the source", 15, || {
        let d = dumps(&side("src", "run"));
        state_of(&d, "nplay").is_some_and(|s| {
            playing_at = s["position"].as_f64().unwrap_or(0.0);
            s["playing"] == true && playing_at >= 30.0
        })
    });
    set_clipboard(sd, "handed over from the source");

    // serve on the source.
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let serve_log = dir.join("serve.log");
    let mut serve = Command::new(env!("CARGO_BIN_EXE_nirulink"));
    serve.arg("serve");
    env_of(&mut serve, "src", sd);
    let _serve = Proc(
        serve
            .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
            .env("NIRULINK_TEST_BIND", &bind)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&serve_log).unwrap())
            .spawn()
            .unwrap(),
    );
    wait("serve listening", 10, || {
        std::fs::read_to_string(&serve_log).is_ok_and(|l| l.contains("listening on"))
    });

    let handoff = |extra: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
        c.args(["handoff", "source", "--json"]).args(extra);
        env_of(&mut c, "tgt", td);
        let out = c
            .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
            .env("NIRULINK_TEST_PEER", &bind)
            .current_dir(&home)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let events: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        (out.status.code().unwrap_or(-1), events, text)
    };

    // A dry run names the content it would restore.
    let (code, events, text) = handoff(&["--dry-run"]);
    assert_eq!(code, 0, "{text}");
    let would: Vec<&str> = events
        .iter()
        .filter(|e| e["event"] == "would-restore")
        .filter_map(|e| e["app"].as_str())
        .collect();
    assert!(
        would.contains(&"nplay") && would.contains(&"niruterm"),
        "{text}"
    );
    assert!(would.contains(&"clipboard"), "{text}");

    // The handoff.
    let (code, events, text) = handoff(&[]);
    let log = || std::fs::read_to_string(&serve_log).unwrap_or_default();
    assert_eq!(code, 0, "{text}\n{}", log());
    let started = events.iter().find(|e| e["event"] == "started").unwrap();
    let done = events.iter().find(|e| e["event"] == "done").unwrap();
    println!(
        "content handoff: snapshot {} ms, windows placed {} ms, all windows mapped {} ms",
        started["snapshot_ms"], started["placed_ms"], done["total_ms"]
    );
    assert!(started["placed_ms"].as_u64().unwrap() < 500, "{text}");
    let mut apps: Vec<&str> = done["apps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a.as_str())
        .collect();
    apps.sort();
    assert_eq!(apps, vec!["niruterm", "niruterm", "nplay"], "{text}");
    wait("target windows", 10, || {
        by_instance(&target.c, target.root, "e2eT").is_some()
            && by_instance(&target.c, target.root, "e2eP").is_some()
    });

    // NPLAY plays on the target from where the source was, and the source
    // paused.
    let mut target_at = 0.0;
    // (It reports 0:00 for a moment while mpv loads, then the second.)
    wait("NPLAY plays on the target at the second", 15, || {
        let d = dumps(&side("tgt", "run"));
        state_of(&d, "nplay").is_some_and(|s| {
            target_at = s["position"].as_f64().unwrap_or(0.0);
            s["playing"] == true && target_at >= playing_at
        })
    });
    let mut source_at = 0.0;
    wait("NPLAY paused on the source", 10, || {
        let d = dumps(&side("src", "run"));
        state_of(&d, "nplay").is_some_and(|s| {
            source_at = s["position"].as_f64().unwrap_or(0.0);
            s["playing"] == false
        })
    });
    println!("NPLAY: source paused at {source_at:.1} s, target playing at {target_at:.1} s");
    assert!(
        target_at < source_at + 10.0,
        "source {source_at}, target {target_at}"
    );
    assert!(log().contains("told to pause"), "{}", log());

    // The terminal opened in ~/proj/alpha (its shell is there), the other
    // one in the folder of its source (home).
    let tgt = dumps(&side("tgt", "run"));
    let mut cwds: Vec<String> = tgt
        .iter()
        .filter(|(_, d)| d.app == "niruterm")
        .filter_map(|(_, d)| d.windows[0].state["cwd"].as_str().map(String::from))
        .collect();
    cwds.sort();
    assert_eq!(cwds, vec!["~", "~/proj/alpha"], "{tgt:?}");
    let wt = by_instance(&target.c, target.root, "e2eT").unwrap();
    let tpid = u32s(&target.c, wt, "_NET_WM_PID")[0];
    let shell: u32 = std::fs::read_to_string(format!("/proc/{tpid}/task/{tpid}/children"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        std::fs::read_link(format!("/proc/{shell}/cwd")).unwrap(),
        home.join("proj/alpha")
    );

    // The clipboard came over.
    wait("clipboard on the target", 5, || {
        clipboard(td) == "handed over from the source"
    });

    // A secret on the clipboard stays on the source (only the clipboard is
    // asked for: no windows start).
    set_clipboard(sd, "ghp_0123456789abcdefghijABCDEFGHIJ012345");
    let before = u32s(&target.c, target.root, "_NET_CLIENT_LIST").len();
    let (code, events, text) = handoff(&["--only", "clipboard"]);
    assert_eq!(code, 0, "{text}");
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "clipboard" && e["set"] == false),
        "{text}"
    );
    assert_eq!(clipboard(td), "handed over from the source");
    assert_eq!(
        u32s(&target.c, target.root, "_NET_CLIENT_LIST").len(),
        before
    );
    // Only the kind of secret is named, never the secret.
    assert!(log().contains("clipboard held back"), "{}", log());
    assert!(
        !log().contains("0123456789abcdefghij") && !text.contains("0123456789abcdefghij"),
        "the secret reached the log"
    );

    // Tidy up: the target's programs, then the servers.
    for w in u32s(&target.c, target.root, "_NET_CLIENT_LIST") {
        if let Some(pid) = u32s(&target.c, w, "_NET_WM_PID").first() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }
    // xclip leaves with its X server.
    drop(target);
    drop(source);
    let _ = std::fs::remove_dir_all(&dir);
}
