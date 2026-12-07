//! `nirulink trust` and the early `handoff` refusals, against a fake
//! LocalAPI. No X display is needed.
mod common;

use common::*;
use std::io::Write;
use std::process::{Command, Stdio};

fn run(dir: &std::path::Path, api: &FakeLocalApi, args: &[&str], input: &str) -> (i32, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nirulink"))
        .args(args)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("NIRULINK_LOCALAPI_SOCKET", &api.path)
        .env_remove("DISPLAY")
        .env_remove("NIRULINK_TEST_PEER")
        .env_remove("NIRULINK_TEST_BIND")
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
}

#[test]
fn pairing_and_refusals() {
    let dir = std::env::temp_dir().join(format!("nirulink-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let peers = [
        ("nVOID3", "void3", "100.64.0.3", true),
        ("nSLEEPY", "sleepy", "100.64.0.4", false),
    ];
    let api = FakeLocalApi::start(
        &dir,
        Answers {
            status: status_json("nSELF1", &peers),
            whois: Some(whois_json("nVOID3", LOGIN, &[])),
        },
    );
    let trusted = dir.join("config/nirulink/trusted");
    let code = nirulink::trust::pair_code("nodekey:nSELF1", "nodekey:nVOID3");
    let shown = format!("{} {}", &code[..3], &code[3..]);

    // Saying no trusts nothing.
    let (status, out) = run(&dir, &api, &["trust", "void3"], "no\n");
    assert_eq!(status, 1, "{out}");
    assert!(out.contains(&shown), "{out}");
    assert!(!trusted.exists());

    // Saying yes pins the StableID, in a file only the owner can read.
    let (status, out) = run(&dir, &api, &["trust", "void3"], "yes\n");
    assert_eq!(status, 0, "{out}");
    let text = std::fs::read_to_string(&trusted).unwrap();
    assert!(text.lines().any(|l| l.starts_with("nVOID3 ")), "{text}");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&trusted).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let (status, out) = run(&dir, &api, &["trust", "--list"], "");
    assert_eq!(status, 0);
    assert!(out.contains("nVOID3"), "{out}");

    // A tagged node or another user's node cannot be paired.
    api.set(Answers {
        status: status_json("nSELF1", &peers),
        whois: Some(whois_json("nVOID3", LOGIN, &["tag:kiosk"])),
    });
    let (status, out) = run(&dir, &api, &["trust", "void3"], "yes\n");
    assert_eq!(status, 1);
    assert!(out.contains("tagged"), "{out}");
    api.set(Answers {
        status: status_json("nSELF1", &peers),
        whois: Some(whois_json("nVOID3", "mallory@example.com", &[])),
    });
    let (status, out) = run(&dir, &api, &["trust", "void3"], "yes\n");
    assert_eq!(status, 1);
    assert!(out.contains("another Tailscale user"), "{out}");

    // handoff: an offline peer, then a peer whose whois is no longer ours.
    let (status, out) = run(&dir, &api, &["handoff", "sleepy"], "");
    assert_eq!(status, 1);
    assert!(out.contains("sleepy is offline"), "{out}");
    let (status, out) = run(&dir, &api, &["handoff", "void3", "--json"], "");
    assert_eq!(status, 1);
    assert!(out.contains(r#""code":"not-trusted""#), "{out}");
    let (status, out) = run(&dir, &api, &["handoff", "nowhere"], "");
    assert_eq!(status, 1);
    assert!(out.contains("not a machine in this tailnet"), "{out}");
    // The list of paired machines.
    let (status, out) = run(&dir, &api, &["handoff"], "");
    assert_eq!(status, 0);
    assert!(out.contains("void3") && out.contains("online"), "{out}");

    // Removing the pin.
    let (status, _) = run(&dir, &api, &["trust", "--remove", "void3"], "");
    assert_eq!(status, 0);
    assert!(!std::fs::read_to_string(&trusted)
        .unwrap()
        .contains("nVOID3"));
    let _ = std::fs::remove_dir_all(&dir);
}
