//! End to end, every layer in one handoff: two private Xvfb displays with
//! NIRUWM, each "host" with its own HOME, runtime and config folders. The
//! source runs NIRUTERM in a project folder, NPLAY (in NIRUTERM) playing a
//! local file at 0:30, and a throwaway Helium profile with the NIRULINK
//! extension and three tabs. The target has a different file at the same
//! `~` path. One `nirulink handoff` must bring the layout, the terminal's
//! folder, the player at its second, the file (as a conflict copy, the
//! target's own file untouched) and the three tabs, and NPLAY on the target
//! must play the conflict copy.
//!
//!   cargo build --release --workspace
//!   NIRUWM_BIN=… NIRUTERM_BIN=… NPLAY_BIN=… NIRULINK_E2E_DISPLAYS=":112 :113" \
//!     cargo test --release --test combined_e2e -- --ignored --nocapture
//!
//! Needs Xvfb, ffmpeg, mpv (it plays to a null output: MPV_HOME), Helium
//! (/opt/helium/helium or NIRULINK_HELIUM), NIRUWM 0.39, NIRUTERM 0.4 and
//! NPLAY 2.1 (with the app contract). Every process it starts carries the
//! temporary folder in its environment and is killed at the end.
#[path = "../nirulink-browser/tests/common/mod.rs"]
mod browser_common;
mod common;

use browser_common::{helium_bin, kill_leftovers, pages, processes_with, wait_for, Group, Profile};
use common::*;
use nirulink_proto::browser::{self as pb, BrowserApp, Request};
use nirulink_proto::contract;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

fn wait(what: &str, secs: u64, f: impl FnMut() -> bool) {
    assert!(wait_for(what, secs, f), "timed out: {what}");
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

fn desktop(c: &RustConnection, w: Window) -> u32 {
    u32s(c, w, "_NET_WM_DESKTOP").first().copied().unwrap_or(99)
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
        .map(|w| (w, desktop(c, w)))
        .collect()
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
            // Marks it for the clean-up, like everything else here.
            .env("NIRULINK_E2E_DIR", dir)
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

/// The contract apps' states in one runtime folder: (app, state).
fn dumps(run: &Path) -> Vec<(String, serde_json::Value)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(run.join("nirulink/app"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(v) = contract::call(
            &e.path(),
            &contract::dump_request(),
            Duration::from_millis(500),
        ) {
            if let Some(d) = contract::Dump::from_value(&v) {
                if let Some(w) = d.windows.first() {
                    out.push((d.app.clone(), w.state.clone()));
                }
            }
        }
    }
    out
}

fn state_of(d: &[(String, serde_json::Value)], app: &str) -> Option<serde_json::Value> {
    d.iter().find(|(a, _)| a == app).map(|(_, s)| s.clone())
}

fn browser_dump(sock: &Path) -> Option<BrowserApp> {
    pb::call(
        sock,
        &Request::Dump { v: pb::VERSION },
        Duration::from_secs(5),
    )
    .ok()
}

fn urls(app: &BrowserApp) -> Vec<Vec<String>> {
    app.windows
        .iter()
        .map(|w| w.state.tabs.iter().map(|t| t.url.clone()).collect())
        .collect()
}

fn tone(path: &Path, hz: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    assert!(Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi", "-i"])
        .arg(format!("sine=frequency={hz}:duration=120"))
        .arg(path)
        .status()
        .unwrap()
        .success());
}

#[test]
#[ignore = "needs Xvfb, ffmpeg, mpv, Helium, NIRUWM_BIN, NIRUTERM_BIN, NPLAY_BIN and a built nirulink-browser"]
fn one_handoff_carries_every_layer() {
    let niruwm = PathBuf::from(std::env::var("NIRUWM_BIN").expect("NIRUWM_BIN"));
    let niruterm = PathBuf::from(std::env::var("NIRUTERM_BIN").expect("NIRUTERM_BIN"));
    let nplay = PathBuf::from(std::env::var("NPLAY_BIN").expect("NPLAY_BIN"));
    let displays = std::env::var("NIRULINK_E2E_DISPLAYS").unwrap_or_else(|_| ":112 :113".into());
    let mut displays = displays.split_whitespace();
    let (sd, td) = (displays.next().unwrap(), displays.next().unwrap());
    let host = Path::new(env!("CARGO_BIN_EXE_nirulink")).with_file_name("nirulink-browser");
    assert!(
        host.is_file(),
        "{} is missing: cargo build --workspace first",
        host.display()
    );
    let ext = Path::new(env!("CARGO_MANIFEST_DIR")).join("extension");
    let dir = std::env::temp_dir().join(format!("nirulink-combined-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.to_string_lossy().into_owned();
    let base = pages();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let api = FakeLocalApi::start(
            &dir,
            Answers {
                status: status_json("nSELF3", &[("nPEER3", "source", "100.64.0.3", true)]),
                whois: Some(whois_json("nPEER3", LOGIN, &[])),
            },
        );
        let source = desk(sd, &dir, &niruwm);
        let target = desk(td, &dir, &niruwm);
        let src = Profile::new(&dir, "src", sd);
        let tgt = Profile::new(&dir, "tgt", td);

        // The programs on PATH, like on a NIRUX machine; `helium` keeps
        // Helium in the throwaway profile and loads the extension unpacked.
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(&niruterm, bin.join("niruterm")).unwrap();
        std::os::unix::fs::symlink(&nplay, bin.join("nplay")).unwrap();
        std::fs::write(
            bin.join("helium"),
            format!(
                "#!/bin/sh\nexec {} --user-data-dir=\"$HOME/.config/net.imput.helium\" --no-first-run --no-default-browser-check --password-store=basic --load-extension={} --disable-features=DisableLoadExtensionCommandLineSwitch \"$@\"\n",
                helium_bin().display(),
                ext.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(bin.join("helium"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        std::fs::create_dir_all(dir.join("mpv")).unwrap();
        std::fs::write(dir.join("mpv/mpv.conf"), "ao=null\n").unwrap();
        for p in [&src, &tgt] {
            let cfg = p.home.join(".config");
            std::fs::create_dir_all(cfg.join("nirulink")).unwrap();
            std::fs::write(cfg.join("nirulink/trusted"), "nPEER3 name=test\n").unwrap();
            std::fs::create_dir_all(cfg.join("nplay")).unwrap();
            std::fs::write(
                cfg.join("nplay/config.ini"),
                format!(
                    "[general]\nmusic_dirs = {}\nyoutube_enabled = false\nsr_enabled = false\nnavidrome_enabled = false\nstatistics_enabled = false\ntrack_notifications = false\nmpris_enabled = false\nauto_library_refresh = false\n",
                    p.home.join("Music").display()
                ),
            )
            .unwrap();
            for sub in ["proj/alpha", ".local/state", ".local/share", ".cache"] {
                std::fs::create_dir_all(p.home.join(sub)).unwrap();
            }
        }
        let env_of = |c: &mut Command, p: &Profile| {
            p.env(c);
            c.env("PATH", &path)
                .env("MPV_HOME", dir.join("mpv"))
                .env("XDG_STATE_HOME", p.home.join(".local/state"))
                .env("XDG_DATA_HOME", p.home.join(".local/share"))
                .env_remove(contract::RESTORE_ENV);
        };

        // The file: the source plays its own; the target has another one
        // at the same place, which must stay as it is.
        tone(&src.home.join("Music/tone.ogg"), 440);
        tone(&tgt.home.join("Music/tone.ogg"), 660);
        let src_bytes = std::fs::read(src.home.join("Music/tone.ogg")).unwrap();
        let tgt_bytes = std::fs::read(tgt.home.join("Music/tone.ogg")).unwrap();
        assert_ne!(src_bytes, tgt_bytes);

        // The source session: the terminal on workspace 2, NPLAY's terminal
        // floating on workspace 3 (shown), Helium where it opens.
        let first = r#"{"v":1,"placements":[
            {"instance":"e2eT","tag":1},
            {"instance":"e2eP","tag":2,"floating":true,"geometry":{"x":120,"y":80,"w":640,"h":400},"focused":true}],
            "view":[{"monitor":0,"tag":2}]}"#;
        assert_eq!(place(&source.c, source.root, first), "ok 2");
        let mut term = Command::new("niruterm");
        term.args(["--class", "e2eT"])
            .current_dir(src.home.join("proj/alpha"));
        env_of(&mut term, &src);
        let _term = Group(
            term.stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let track = serde_json::json!({"source": "local", "id": "~/Music/tone.ogg", "title": "Tone",
            "path": "~/Music/tone.ogg", "url": "~/Music/tone.ogg", "kind": "track", "seekable": true, "duration": 120.0});
        let seed = contract::RestoreFile {
            source: "seed".into(),
            created: contract::now_secs(),
            apps: vec![(
                "nplay".into(),
                serde_json::json!({"v": 1, "current": track, "position": 30.0, "playing": true,
                    "volume": 70.0, "queue": [track], "play_context": [track], "context_index": 0}),
            )],
            ..Default::default()
        }
        .write(&src.run.join("nirulink/in"), "seed.json")
        .unwrap();
        let mut player = Command::new("niruterm");
        player
            .args(["--class", "e2eP", "-e", "nplay"])
            .current_dir(&src.home);
        env_of(&mut player, &src);
        player.env(contract::RESTORE_ENV, &seed);
        let _player = Group(
            player
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        src.install(&host, None);
        // Installed on the target too (the way NIRUX does it), not running.
        tgt.install(&host, None);
        let tabs: Vec<String> = (1..=3).map(|n| format!("{base}/p/{n}")).collect();
        let mut helium = Command::new(helium_bin());
        helium
            .arg(format!("--user-data-dir={}", src.data_dir().display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--password-store=basic",
                "--disable-features=DisableLoadExtensionCommandLineSwitch",
            ])
            .arg(format!("--load-extension={}", ext.display()))
            .args(&tabs);
        src.env(&mut helium);
        let _helium = Group(
            helium
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(dir.join("src-helium.log")).unwrap())
                .process_group(0)
                .spawn()
                .expect("helium"),
        );
        wait("source windows", 30, || {
            by_instance(&source.c, source.root, "e2eT").is_some()
                && by_instance(&source.c, source.root, "e2eP").is_some()
                && helium_windows(&source.c, source.root).len() == 1
        });
        let mut playing_at = 0.0;
        wait("NPLAY plays on the source", 15, || {
            state_of(&dumps(&src.run), "nplay").is_some_and(|s| {
                playing_at = s["position"].as_f64().unwrap_or(0.0);
                s["playing"] == true && playing_at >= 30.0
            })
        });
        let mut ssock = None;
        wait("source browser host", 30, || {
            ssock = src.host_socket();
            ssock.is_some()
        });
        let ssock = ssock.unwrap();
        wait("source tabs loaded", 30, || {
            browser_dump(&ssock).is_some_and(|d| {
                urls(&d) == vec![tabs.clone()]
                    && d.windows[0]
                        .state
                        .tabs
                        .iter()
                        .all(|t| t.title.starts_with("Page "))
            })
        });
        let tag_of = |d: &Desk, name: &str| desktop(&d.c, by_instance(&d.c, d.root, name).unwrap());
        let src_tags = (
            tag_of(&source, "e2eT"),
            tag_of(&source, "e2eP"),
            helium_windows(&source.c, source.root)[0].1,
        );
        assert_eq!((src_tags.0, src_tags.1), (1, 2));

        // serve on the source, on loopback.
        let port = free_port();
        let bind = format!("127.0.0.1:{port}");
        let serve_log = dir.join("serve.log");
        let mut serve = Command::new(env!("CARGO_BIN_EXE_nirulink"));
        serve.arg("serve");
        env_of(&mut serve, &src);
        let serve = Group(
            serve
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
        let serve_pid = serve.0.id();
        let log = || std::fs::read_to_string(&serve_log).unwrap_or_default();

        // The handoff, on the target, where Helium does not run yet.
        let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
        c.args(["handoff", "source", "--json", "--timeout", "30"]);
        env_of(&mut c, &tgt);
        c.env("NIRULINK_LOCALAPI_SOCKET", &api.path)
            .env("NIRULINK_TEST_PEER", &bind)
            .current_dir(&tgt.home);
        let start = Instant::now();
        let out = c.output().unwrap();
        let wall = start.elapsed().as_millis();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let events: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        assert_eq!(out.status.code(), Some(0), "{text}\n{}", log());
        let ev = |name: &str| {
            events
                .iter()
                .find(|e| e["event"] == name)
                .unwrap_or_else(|| panic!("no {name} event in\n{text}"))
        };
        let (check, file, started, browser, done) = (
            ev("files-check"),
            ev("file"),
            ev("started"),
            ev("browser"),
            ev("done"),
        );
        println!(
            "combined handoff: snapshot {} ms, files checked in {} ms, file fetched in {} ms, windows placed {} ms, browser asked {} ms, all mapped {} ms, {wall} ms wall (with process starts)",
            started["snapshot_ms"],
            check["check_ms"],
            file["ms"],
            started["placed_ms"],
            browser["browser_ms"],
            done["total_ms"]
        );
        assert!(started["placed_ms"].as_u64().unwrap() < 500, "{text}");

        // The file: fetched as a conflict copy; the target's own untouched.
        assert_eq!(check["fetch"], 1, "{text}");
        let copy = PathBuf::from(
            done["files"]["~/Music/tone.ogg"]
                .as_str()
                .unwrap_or_else(|| panic!("no location for the file in\n{text}")),
        );
        assert_eq!(
            copy,
            tgt.home.join("Downloads/handoff/source/Music/tone.ogg")
        );
        assert_eq!(std::fs::read(&copy).unwrap(), src_bytes);
        assert_eq!(
            std::fs::read(tgt.home.join("Music/tone.ogg")).unwrap(),
            tgt_bytes
        );

        // The apps took their content.
        let mut apps: Vec<&str> = done["apps"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        apps.sort();
        assert_eq!(apps, vec!["niruterm", "niruterm", "nplay"], "{text}");

        // The layout: the terminals on their workspaces.
        wait("target windows", 10, || {
            by_instance(&target.c, target.root, "e2eT").is_some()
                && by_instance(&target.c, target.root, "e2eP").is_some()
        });
        assert_eq!(tag_of(&target, "e2eT"), src_tags.0);
        assert_eq!(tag_of(&target, "e2eP"), src_tags.1);

        // NPLAY plays the conflict copy on the target from the source's
        // second; the source paused.
        let mut target_at = 0.0;
        let mut target_state = serde_json::Value::Null;
        wait("NPLAY plays on the target at the second", 20, || {
            state_of(&dumps(&tgt.run), "nplay").is_some_and(|s| {
                target_at = s["position"].as_f64().unwrap_or(0.0);
                target_state = s.clone();
                s["playing"] == true && target_at >= playing_at
            })
        });
        assert_eq!(
            target_state["current"]["path"], "~/Downloads/handoff/source/Music/tone.ogg",
            "{target_state}"
        );
        let mut source_at = 0.0;
        wait("NPLAY paused on the source", 10, || {
            state_of(&dumps(&src.run), "nplay").is_some_and(|s| {
                source_at = s["position"].as_f64().unwrap_or(0.0);
                s["playing"] == false
            })
        });
        println!(
            "NPLAY: source paused at {source_at:.1} s, target plays the conflict copy at {target_at:.1} s"
        );
        assert!(target_at < source_at + 10.0);

        // The terminal is in its project folder on the target.
        let cwds: Vec<String> = dumps(&tgt.run)
            .iter()
            .filter(|(a, _)| a == "niruterm")
            .filter_map(|(_, s)| s["cwd"].as_str().map(String::from))
            .collect();
        assert!(cwds.contains(&"~/proj/alpha".to_string()), "{cwds:?}");

        // The three tabs, in a Helium the handoff started, on the same
        // workspace.
        let mut tsock = None;
        wait("target browser host", 30, || {
            tsock = tgt.host_socket();
            tsock.is_some()
        });
        let tsock = tsock.unwrap();
        wait("target has the three tabs", 30, || {
            browser_dump(&tsock).is_some_and(|d| urls(&d) == vec![tabs.clone()])
        });
        wait("target Helium window placed", 10, || {
            helium_windows(&target.c, target.root)
                .iter()
                .map(|w| w.1)
                .collect::<Vec<_>>()
                == vec![src_tags.2]
        });

        // The source: nothing closed, and serve back to idle.
        assert_eq!(u32s(&source.c, source.root, "_NET_CLIENT_LIST").len(), 3);
        wait("serve logged the end", 10, || {
            log().contains("told to pause")
        });
        assert!(log().contains("1 of 1 file(s) fetched"), "{}", log());
        assert!(log().contains("3 browser tab(s)"), "{}", log());
        println!(
            "serve after the combined handoff: RSS {} kB (anon {} kB)",
            browser_common::proc_status(serve_pid, "VmRSS"),
            browser_common::proc_status(serve_pid, "RssAnon")
        );
    }));
    std::thread::sleep(Duration::from_millis(300));
    // Everything started here or by the handoff carries the temporary
    // folder in its environment: end it all.
    for pid in processes_with(&marker) {
        // SAFETY: processes running with our temporary folders.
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
