//! End to end for files: `nirulink serve` on one private X server (the
//! source, its own HOME), `nirulink handoff` on another (the target, its
//! own HOME), over 127.0.0.1 with the loopback-only test overrides and a
//! fake LocalAPI. The snapshot's paths come from `NIRULINK_TEST_PATHS`
//! (honoured only with the loopback test bind).
//!
//!   NIRUWM_BIN=/path/to/niruwm cargo test --release --test files_e2e -- --ignored --nocapture
//! NIRULINK_E2E_DISPLAYS=":104 :105" picks the two display numbers.
mod common;

use common::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;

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

/// A private X server with its own NIRUWM.
fn desk(display: &str, dir: &Path, niruwm: &Path) -> (Proc, Proc) {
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
    let atom = |name: &str| {
        c.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let (check, control) = (
        atom("_NET_SUPPORTING_WM_CHECK"),
        atom("_NIRUWM_HANDOFF_CONTROL"),
    );
    let u32s = |w: Window, a: Atom| -> Vec<u32> {
        c.get_property(false, w, a, AtomEnum::ANY, 0, 16)
            .ok()
            .and_then(|r| r.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    };
    wait("NIRUWM with handoff", 10, || {
        u32s(root, check)
            .first()
            .is_some_and(|w| u32s(*w, control) == vec![1])
    });
    (x, wm)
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

/// CPU time of a process (user + system), in milliseconds.
fn cpu_ms(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let rest = &stat[stat.rfind(')').unwrap() + 2..];
    let f: Vec<u64> = rest
        .split_whitespace()
        .map(|x| x.parse().unwrap_or(0))
        .collect();
    // utime and stime are fields 14 and 15; `rest` starts at field 3.
    let ticks = f[11] + f[12];
    // SAFETY: plain sysconf.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
    ticks * 1000 / hz
}

/// CPU time of the waited-for children of this process, in milliseconds.
fn children_cpu_ms() -> u64 {
    // SAFETY: a zeroed rusage is valid for getrusage to fill.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) };
    let ms = |t: libc::timeval| t.tv_sec as u64 * 1000 + t.tv_usec as u64 / 1000;
    ms(ru.ru_utime) + ms(ru.ru_stime)
}

fn write(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// Pseudo-random bytes (xorshift), deterministic.
fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

#[test]
#[ignore = "needs Xvfb and NIRUWM_BIN (NIRUWM 0.39 or later)"]
fn files_follow_a_handoff() {
    let niruwm = PathBuf::from(std::env::var("NIRUWM_BIN").expect("NIRUWM_BIN"));
    let displays = std::env::var("NIRULINK_E2E_DISPLAYS").unwrap_or_else(|_| ":104 :105".into());
    let mut displays = displays.split_whitespace();
    let (sd, td) = (displays.next().unwrap(), displays.next().unwrap());
    let dir = std::env::temp_dir().join(format!("nirulink-files-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (src, tgt) = (dir.join("src-home"), dir.join("tgt-home"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&tgt).unwrap();
    let api = FakeLocalApi::start(
        &dir,
        Answers {
            status: status_json("nSELF1", &[("nPEER1", "source", "100.64.0.1", true)]),
            whois: Some(whois_json("nPEER1", LOGIN, &[])),
        },
    );
    let _source = desk(sd, &dir, &niruwm);
    let _target = desk(td, &dir, &niruwm);
    for side in ["src", "tgt"] {
        let d = dir.join(side).join("nirulink");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("trusted"), "nPEER1 name=test\n").unwrap();
    }

    // The source's files.
    write(&src.join("Notes/same.md"), b"the same on both\n");
    write(&tgt.join("Notes/same.md"), b"the same on both\n");
    write(&src.join("Notes/changed.md"), b"edited on the source\n");
    write(&tgt.join("Notes/changed.md"), b"edited on the target\n");
    write(&src.join("Notes/new.txt"), b"only on the source\n");
    let when = std::time::UNIX_EPOCH + Duration::new(1_650_000_000, 500);
    std::fs::File::options()
        .write(true)
        .open(src.join("Notes/new.txt"))
        .unwrap()
        .set_modified(when)
        .unwrap();
    write(&src.join("Projects/tool/run.sh"), b"#!/bin/sh\necho hi\n");
    std::fs::set_permissions(
        src.join("Projects/tool/run.sh"),
        std::fs::Permissions::from_mode(0o6775),
    )
    .unwrap();
    write(&src.join(".config/app/state.json"), b"{\"a\":1}\n");
    write(&src.join("big.bin"), &noise(3 << 20, 7));
    std::os::unix::fs::symlink("/etc/hostname", src.join("to-etc")).unwrap();
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(src.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }
    let paths_file = dir.join("paths");
    let set_paths = |list: &[&str]| std::fs::write(&paths_file, list.join("\n")).unwrap();
    set_paths(&[
        "~/Notes/same.md",
        "~/Notes/changed.md",
        "~/Notes/new.txt",
        "~/Projects/tool/run.sh",
        "~/.config/app/state.json",
        "~/big.bin",
        "~/../etc/passwd",
        "/etc/passwd",
        "~/to-etc",
        "~/fifo",
        "~/missing",
    ]);

    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let serve_log = dir.join("serve.log");
    let serve = Proc(
        Command::new(env!("CARGO_BIN_EXE_nirulink"))
            .arg("serve")
            .env("DISPLAY", sd)
            .env("HOME", &src)
            .env("XDG_CONFIG_HOME", dir.join("src"))
            .env("XDG_CACHE_HOME", dir.join("src-cache"))
            .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
            .env("NIRULINK_TEST_BIND", &bind)
            .env("NIRULINK_TEST_PATHS", &paths_file)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&serve_log).unwrap())
            .spawn()
            .unwrap(),
    );
    let serve_says = || std::fs::read_to_string(&serve_log).unwrap_or_default();
    wait("serve listening", 10, || {
        serve_says().contains("listening on")
    });
    let pid = serve.0.id();

    let idle = |label: &str| {
        let sw = || {
            proc_status(pid, "voluntary_ctxt_switches")
                + proc_status(pid, "nonvoluntary_ctxt_switches")
        };
        // `nirulink trust` anywhere on this machine (another test run)
        // signals every serve of the user: one retry absorbs such a stray
        // SIGHUP; a serve that really wakes up fails both.
        let mut wakeups = u64::MAX;
        for _ in 0..2 {
            let before = sw();
            std::thread::sleep(Duration::from_secs(3));
            wakeups = sw() - before;
            if wakeups == 0 {
                break;
            }
        }
        let rss = proc_status(pid, "VmRSS");
        println!(
            "serve idle {label}: {wakeups} wakeups in 3 s, RSS {rss} kB (anon {} kB, file {} kB)",
            proc_status(pid, "RssAnon"),
            proc_status(pid, "RssFile")
        );
        assert_eq!(wakeups, 0, "serve woke up while idle");
        // What a handoff allocated (zstd contexts, the index, the sender
        // threads) is given back: the heap stays as small as before.
        let anon = proc_status(pid, "RssAnon");
        assert!(anon < 1024, "serve keeps {anon} kB of heap while idle");
        // The budget is for the released static binary. A glibc build maps
        // about 1.5 MB more of shared libraries; after a file transfer the
        // touched zstd and sha256 code adds some 0.4 MB of file pages to
        // either build.
        if !cfg!(debug_assertions) && cfg!(target_env = "musl") {
            assert!(rss < 3 * 1024, "serve RSS {rss} kB is over 3 MB");
        }
    };
    idle("before any handoff");

    let handoff = |extra: &[&str]| {
        let mut args = vec!["handoff", "source", "--json"];
        args.extend_from_slice(extra);
        let cpu = children_cpu_ms();
        let out = Command::new(env!("CARGO_BIN_EXE_nirulink"))
            .args(&args)
            .env("DISPLAY", td)
            .env("HOME", &tgt)
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", dir.join("tgt"))
            .env("XDG_CACHE_HOME", dir.join("tgt-cache"))
            .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
            .env("NIRULINK_TEST_PEER", &bind)
            .output()
            .unwrap();
        let cpu = children_cpu_ms() - cpu;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let events: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        (out.status.code().unwrap_or(-1), events, text, cpu)
    };
    let event = |events: &[serde_json::Value], name: &str| -> serde_json::Value {
        events
            .iter()
            .find(|e| e["event"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no {name} event"))
    };

    // A dry run says what it would fetch and writes nothing.
    let (code, events, text, _) = handoff(&["--dry-run", "--max-size", "2"]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "would-fetch")
            .count(),
        4,
        "{text}"
    );
    assert!(!tgt.join("Notes/new.txt").exists());

    // 1. Cap 2 MB: the 3 MB file stays behind; the rest arrives.
    let (code, events, text, _) = handoff(&["--max-size", "2"]);
    assert_eq!(code, 2, "{text}\n{}", serve_says());
    let check = event(&events, "files-check");
    assert_eq!(
        (
            &check["files"],
            &check["same"],
            &check["fetch"],
            &check["skipped"]
        ),
        (&6.into(), &1.into(), &4.into(), &1.into()),
        "{text}"
    );
    let log = serve_says();
    for refused in [
        "~/../etc/passwd",
        "/etc/passwd",
        "~/to-etc",
        "~/fifo",
        "~/missing",
    ] {
        assert!(
            log.contains(&format!("not offering {refused}:")),
            "{refused}\n{log}"
        );
    }
    assert_eq!(
        std::fs::read(tgt.join("Notes/changed.md")).unwrap(),
        b"edited on the target\n",
        "the target's own file was overwritten"
    );
    let conflict = tgt.join("Downloads/handoff/source/Notes/changed.md");
    assert_eq!(std::fs::read(&conflict).unwrap(), b"edited on the source\n");
    assert_eq!(
        std::fs::read(tgt.join("Notes/new.txt")).unwrap(),
        b"only on the source\n"
    );
    let m = std::fs::metadata(tgt.join("Notes/new.txt")).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec()), (1_650_000_000, 500));
    assert_eq!(
        std::fs::metadata(tgt.join("Projects/tool/run.sh"))
            .unwrap()
            .mode()
            & 0o7777,
        0o755
    );
    // A hidden path is never created at its own place.
    assert!(!tgt.join(".config").exists());
    assert!(tgt
        .join("Downloads/handoff/source/.config/app/state.json")
        .exists());
    assert!(!tgt.join("big.bin").exists());
    let done = event(&events, "done");
    assert_eq!(
        done["files"]["~/Notes/changed.md"],
        serde_json::Value::from(conflict.display().to_string()),
        "{text}"
    );
    assert_eq!(
        done["files"]["~/Notes/same.md"],
        serde_json::Value::from(tgt.join("Notes/same.md").display().to_string())
    );
    assert!(done["files"].get("~/big.bin").is_none());
    assert!(done["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["what"] == "~/big.bin" && s["reason"].as_str().unwrap().contains("--max-size")));
    wait("serve logged the files", 10, || {
        serve_says().contains("4 of 6 file(s) fetched")
    });

    // 2. Default cap: only the big file moves; nothing is hashed again.
    let (code, events, text, _) = handoff(&[]);
    assert_eq!(code, 0, "{text}\n{}", serve_says());
    let check = event(&events, "files-check");
    assert_eq!(
        (&check["same"], &check["fetch"], &check["hashed"]),
        (&5.into(), &1.into(), &0.into()),
        "{text}"
    );
    assert_eq!(
        std::fs::read(tgt.join("big.bin")).unwrap(),
        noise(3 << 20, 7)
    );
    println!(
        "check of 6 files with a warm index: {} ms",
        check["check_ms"]
    );
    idle("after two handoffs");

    // 3. Throughput: three 64 MiB files (text, random, mixed).
    let mb = 64usize << 20;
    let text_data: Vec<u8> = {
        let mut v = Vec::with_capacity(mb);
        let mut i = 0u64;
        while v.len() < mb {
            v.extend_from_slice(
                format!(
                    "{i:08} the quick brown fox jumps over the lazy dog, line {}\n",
                    i * 7
                )
                .as_bytes(),
            );
            i += 1;
        }
        v.truncate(mb);
        v
    };
    let mixed: Vec<u8> = {
        let block = noise(4096, 11);
        let mut v = Vec::with_capacity(mb);
        let mut i = 0u32;
        while v.len() < mb {
            v.extend_from_slice(&block[..2048]);
            v.extend_from_slice(&i.to_le_bytes().repeat(512));
            i += 1;
        }
        v.truncate(mb);
        v
    };
    write(&src.join("bulk/text.log"), &text_data);
    write(&src.join("bulk/random.bin"), &noise(mb, 3));
    write(&src.join("bulk/mixed.dat"), &mixed);
    drop(text_data);
    drop(mixed);
    set_paths(&["~/bulk/text.log", "~/bulk/random.bin", "~/bulk/mixed.dat"]);
    // The source hashes the new files once (into its index) on the first
    // snapshot; a dry run takes that cost out of the measurement.
    let t = Instant::now();
    let (code, _, text, _) = handoff(&["--dry-run", "--max-size", "1G"]);
    assert_eq!(code, 0, "{text}");
    println!(
        "first snapshot with 192 MiB of new files (source hashes them): {} ms",
        t.elapsed().as_millis()
    );
    let serve_cpu = cpu_ms(pid);
    let (code, events, text, client_cpu) = handoff(&["--max-size", "1G"]);
    let serve_cpu = cpu_ms(pid) - serve_cpu;
    assert_eq!(code, 0, "{text}\n{}", serve_says());
    let files = event(&events, "files");
    let ms = files["ms"].as_u64().unwrap().max(1);
    let bytes = files["bytes"].as_u64().unwrap();
    let wire = files["wire_bytes"].as_u64().unwrap();
    println!(
        "loopback: {} MiB in {ms} ms = {:.0} MiB/s, {} MiB on the wire ({:.0} %), CPU: serve {serve_cpu} ms, handoff {client_cpu} ms",
        bytes >> 20,
        bytes as f64 / 1_048_576.0 / (ms as f64 / 1000.0),
        wire >> 20,
        wire as f64 * 100.0 / bytes as f64,
    );
    assert_eq!(bytes, 3 * mb as u64);
    assert!(events.iter().any(|e| e["event"] == "files-progress"));
    for f in ["bulk/text.log", "bulk/random.bin", "bulk/mixed.dat"] {
        assert_eq!(
            std::fs::metadata(tgt.join(f)).unwrap().len(),
            mb as u64,
            "{f}"
        );
    }
    let rss = proc_status(pid, "VmRSS");
    println!("serve after the bulk transfer: RSS {rss} kB");
    idle("after the bulk transfer");

    // A phase-1 target (no files, no GET) still gets its snapshot and its
    // DONE is taken.
    {
        use nirulink_proto as proto;
        let mut s = std::net::TcpStream::connect(&bind).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        proto::write_frame(
            &mut s,
            &proto::Message::Hello(proto::Hello {
                v: 1,
                want: vec!["layout".into()],
                ..Default::default()
            }),
        )
        .unwrap();
        match proto::read_frame::<_, proto::Message>(&mut s, proto::MAX_FRAME).unwrap() {
            proto::Message::Snapshot(snap) => assert_eq!(snap.paths.len(), 3),
            m => panic!("{m:?}"),
        }
        // What a 0.1.0 handoff sends: DONE without the files field.
        let done =
            br#"{"op":"done","v":1,"restored":[],"skipped":[],"keep":false,"lock_source":false}"#;
        let mut frame = (done.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(done);
        use std::io::Write as _;
        s.write_all(&frame).unwrap();
        wait("serve took the old DONE", 10, || {
            serve_says()
                .matches("done: 0 restored, 0 skipped\n")
                .count()
                >= 1
        });
    }

    drop(serve);
    let _ = std::fs::remove_dir_all(&dir);
}
