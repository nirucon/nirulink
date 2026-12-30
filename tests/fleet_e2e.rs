//! End to end, fleet pairing: `nirulink trust --fleet` on machine A against
//! a real `nirulink serve` on machine B (loopback, a private Xvfb), each
//! with its own fake LocalAPI. A's tailnet also holds machines that must
//! never be paired (tagged, another user's, shared in) and two that cannot
//! be (offline, no serve). No real tailnet is touched.
//!
//!   NIRULINK_FLEET_DISPLAY=:120 cargo test --release --test fleet_e2e -- --ignored --nocapture
#[path = "../nirulink-browser/tests/common/mod.rs"]
mod browser_common;
mod common;

use browser_common::{kill_leftovers, wait, xvfb, Group, Profile};
use common::*;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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

/// A peer entry of a Tailscale status.
fn peer(id: &str, host: &str, user: u32, online: bool, extra: &str) -> String {
    format!(
        r#""nodekey:{id}":{{"ID":"{id}","PublicKey":"nodekey:{id}","HostName":"{host}","DNSName":"{host}.test.ts.net.","TailscaleIPs":["100.64.0.{}"],"UserID":{user},"Online":{online}{extra}}}"#,
        id.len()
    )
}

fn status(self_id: &str, peers: &[String]) -> String {
    format!(
        r#"{{"BackendState":"Running","Self":{{"ID":"{self_id}","PublicKey":"nodekey:{self_id}","HostName":"self","DNSName":"{}.test.ts.net.","TailscaleIPs":["100.64.0.9"],"UserID":1,"Online":true}},"User":{{"1":{{"LoginName":"{LOGIN}"}},"2":{{"LoginName":"friend@example.com"}}}},"Peer":{{{}}}}}"#,
        self_id.trim_start_matches('n').to_ascii_lowercase(),
        peers.join(",")
    )
}

fn trusted(home: &Path) -> String {
    std::fs::read_to_string(home.join(".config/nirulink/trusted")).unwrap_or_default()
}

#[test]
#[ignore = "needs Xvfb"]
fn the_fleet_pairs_both_ways_on_tailscale_identity() {
    let display = std::env::var("NIRULINK_FLEET_DISPLAY").unwrap_or_else(|_| ":120".into());
    let root = root("fleet-e2e");
    let marker = root.to_string_lossy().into_owned();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _x = xvfb(&display);
        let a = Profile::new(&root, "a", &display);
        let b = Profile::new(&root, "b", &display);
        let (port_b, port_dead) = (free_port(), free_port());
        let addr_b = format!("127.0.0.1:{port_b}");
        let addr_dead = format!("127.0.0.1:{port_dead}");

        // A sees B, a machine without serve, one offline, and three that
        // must never be paired.
        let api_a_dir = root.join("a/api");
        std::fs::create_dir_all(&api_a_dir).unwrap();
        let api_a = FakeLocalApi::start(
            &api_a_dir,
            Answers {
                status: status(
                    "nSIDEA",
                    &[
                        peer("nSIDEB", "b", 1, true, ""),
                        peer("nNOSERVE", "quiet", 1, true, ""),
                        peer("nASLEEP", "asleep", 1, false, ""),
                        peer("nKIOSK", "surface", 1, true, r#","Tags":["tag:kiosk"]"#),
                        peer("nFRIEND", "friendpc", 2, true, ""),
                        peer("nSHARED", "nas", 1, true, r#","ShareeNode":true"#),
                    ],
                ),
                whois: None,
            },
        );
        api_a.whois_for(&addr_b, &whois_json("nSIDEB", LOGIN, &[]));
        api_a.whois_for(&addr_dead, &whois_json("nNOSERVE", LOGIN, &[]));
        // B is asked by A: its whois for the caller says A.
        let api_b_dir = root.join("b/api");
        std::fs::create_dir_all(&api_b_dir).unwrap();
        let api_b = FakeLocalApi::start(
            &api_b_dir,
            Answers {
                status: status_json("nSIDEB", &[("nSIDEA", "a", "100.64.0.6", true)]),
                whois: Some(whois_json("nSIDEA", LOGIN, &[])),
            },
        );
        // A has a pairing made by hand; B has one with another machine (so
        // its serve listens).
        let cfg = |p: &Profile| {
            let d = p.home.join(".config/nirulink");
            std::fs::create_dir_all(&d).unwrap();
            d
        };
        std::fs::write(cfg(&a).join("trusted"), "nMANUAL1 name=manual\n").unwrap();
        std::fs::write(cfg(&b).join("trusted"), "nOLDPEER name=old\n").unwrap();

        let env_a = |c: &mut Command| {
            a.env(c);
            c.env("NIRULINK_LOCALAPI_SOCKET", &api_a.path).env(
                "NIRULINK_TEST_PEERS",
                format!("nSIDEB={addr_b} nNOSERVE={addr_dead}"),
            );
        };
        let cli = |args: &[&str], input: &str| -> (i32, String) {
            let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
            c.args(args);
            env_a(&mut c);
            let mut child = c
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            (
                out.status.code().unwrap_or(-1),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };

        // B's serve.
        let log_b = root.join("b-serve.log");
        let serve_b = {
            use std::os::unix::process::CommandExt;
            let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
            c.arg("serve");
            b.env(&mut c);
            c.env("XDG_STATE_HOME", b.home.join(".local/state"))
                .env("NIRULINK_LOCALAPI_SOCKET", &api_b.path)
                .env("NIRULINK_TEST_BIND", &addr_b)
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log_b).unwrap())
                .process_group(0);
            Group(c.spawn().unwrap())
        };
        let says_b = || std::fs::read_to_string(&log_b).unwrap_or_default();
        wait("B listening", 10, || says_b().contains("listening on"));

        // The list: what would happen, and nothing changes.
        let (code, out) = cli(&["trust", "--fleet", "--list"], "");
        println!("{out}");
        assert_eq!(code, 0, "{out}");
        let line = |name: &str| {
            out.lines()
                .find(|l| l.trim_start().starts_with(name))
                .unwrap_or_else(|| panic!("no line for {name}: {out}"))
                .to_string()
        };
        assert!(line("b ").contains("will pair"), "{out}");
        assert!(
            line("quiet").contains("no nirulink serve answers there"),
            "{out}"
        );
        assert!(line("asleep").contains("offline"), "{out}");
        assert!(
            out.contains("3 tagged, shared or other users' node(s) left out"),
            "{out}"
        );
        for never in ["surface", "friendpc", "nas"] {
            assert!(!out.contains(never), "{never} listed: {out}");
        }
        assert_eq!(
            trusted(&a.home)
                .lines()
                .filter(|l| l.starts_with('n'))
                .count(),
            1
        );
        assert!(!trusted(&b.home).contains("nSIDEA"));

        // No: nothing paired.
        let (code, out) = cli(&["trust", "--fleet"], "no\n");
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("Pair this machine with 1 machine(s), both ways?"),
            "{out}"
        );
        assert!(!trusted(&a.home).contains("nSIDEB"));
        assert!(!trusted(&b.home).contains("nSIDEA"));

        // Yes: paired both ways; the hand-made pairings stay.
        let (code, out) = cli(&["trust", "--fleet"], "yes\n");
        println!("{out}");
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("b: paired"), "{out}");
        let ta = trusted(&a.home);
        let tb = trusted(&b.home);
        assert!(ta.lines().any(|l| l == "nSIDEB name=b fleet"), "{ta}");
        assert!(ta.contains("nMANUAL1 name=manual"), "{ta}");
        assert!(
            tb.lines()
                .any(|l| l.starts_with("nSIDEA ") && l.ends_with(" fleet")),
            "{tb}"
        );
        assert!(tb.contains("nOLDPEER name=old"), "{tb}");
        for home in [&a.home, &b.home] {
            let mode = std::fs::metadata(home.join(".config/nirulink/trusted"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(says_b().contains("fleet: paired with"), "{}", says_b());

        // Again: nothing to do.
        let (code, out) = cli(&["trust", "--fleet", "--yes"], "");
        assert_eq!(code, 0, "{out}");
        assert!(line_of(&out, "b ").contains("paired both ways"), "{out}");
        assert!(out.contains("Nothing to pair."), "{out}");

        // Mutual: when B's own whois of A does not say "our user", B
        // refuses and A trusts nothing either.
        for home in [&a.home, &b.home] {
            let t = trusted(home);
            let kept: String = t
                .lines()
                .filter(|l| !l.contains(" fleet"))
                .map(|l| format!("{l}\n"))
                .collect();
            std::fs::write(home.join(".config/nirulink/trusted"), kept).unwrap();
        }
        api_b.set(Answers {
            status: status_json("nSIDEB", &[("nSIDEA", "a", "100.64.0.6", true)]),
            whois: Some(whois_json("nSIDEA", "mallory@example.com", &[])),
        });
        let (code, out) = cli(&["trust", "--fleet", "--yes"], "");
        println!("{out}");
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("Nothing to pair."), "{out}");
        assert!(line_of(&out, "b ").contains("refused"), "{out}");
        assert!(!trusted(&a.home).contains("nSIDEB"));
        assert!(!trusted(&b.home).contains("nSIDEA"));
        // A tagged caller is refused the same way.
        api_b.set(Answers {
            status: status_json("nSIDEB", &[("nSIDEA", "a", "100.64.0.6", true)]),
            whois: Some(whois_json("nSIDEA", LOGIN, &["tag:server"])),
        });
        let (_, out) = cli(&["trust", "--fleet", "--yes"], "");
        assert!(line_of(&out, "b ").contains("refused"), "{out}");
        assert!(!trusted(&b.home).contains("nSIDEA"));
        assert!(!trusted(&a.home).contains("nSIDEB"));
        // A's check of B: B's address answering as another node is refused
        // before A connects.
        api_b.set(Answers {
            status: status_json("nSIDEB", &[("nSIDEA", "a", "100.64.0.6", true)]),
            whois: Some(whois_json("nSIDEA", LOGIN, &[])),
        });
        api_a.whois_for(&addr_b, &whois_json("nIMPOSTOR", LOGIN, &[]));
        let (_, out) = cli(&["trust", "--fleet", "--list"], "");
        assert!(
            line_of(&out, "b ").contains("its address belongs to nIMPOSTOR"),
            "{out}"
        );
        api_a.whois_for(&addr_b, &whois_json("nSIDEB", LOGIN, &[]));

        // fleet = off on B: it reads nothing from an unpaired machine, so it
        // refuses, and pairs nothing.
        std::fs::write(b.home.join(".config/nirulink/config"), "fleet = off\n").unwrap();
        let (_, out) = cli(&["trust", "--fleet", "--yes"], "");
        assert!(line_of(&out, "b ").contains("refused"), "{out}");
        assert!(!trusted(&b.home).contains("nSIDEA"));
        // On again: paired.
        std::fs::write(b.home.join(".config/nirulink/config"), "fleet = on\n").unwrap();
        let (code, out) = cli(&["trust", "--fleet", "--yes"], "");
        assert_eq!(code, 0, "{out}");
        assert!(trusted(&b.home).contains("nSIDEA"));
        assert!(trusted(&a.home).contains("nSIDEB name=b fleet"));
        // `trust --list` marks fleet pairings.
        let (_, out) = cli(&["trust", "--list"], "");
        assert!(
            out.lines()
                .any(|l| l.starts_with("nSIDEB") && l.ends_with("fleet")),
            "{out}"
        );
        println!("--- B's log\n{}", says_b());
        drop(serve_b);
    }));
    let left = kill_leftovers(&marker);
    if let Err(e) = result {
        eprintln!("kept {} for a look", root.display());
        std::panic::resume_unwind(e);
    }
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(left, 0, "processes outlived the test");
}

fn line_of(out: &str, name: &str) -> String {
    out.lines()
        .find(|l| l.trim_start().starts_with(name))
        .unwrap_or_else(|| panic!("no line for {name}: {out}"))
        .to_string()
}
