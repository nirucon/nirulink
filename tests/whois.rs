//! The identity check against a fake LocalAPI over a real Unix socket.
mod common;

use common::*;
use nirulink::localapi;
use nirulink::trust::{decide, Reject, Trusted};

#[test]
fn whois_answers_drive_the_decision() {
    let dir = std::env::temp_dir().join(format!("nirulink-whois-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let api = FakeLocalApi::start(
        &dir,
        Answers {
            status: status_json("nSELF1", &[("nVOID3", "void3", "100.64.0.3", true)]),
            whois: None,
        },
    );
    // This test binary has one test, so the variable is ours alone.
    std::env::set_var("NIRULINK_LOCALAPI_SOCKET", &api.path);
    let addr: std::net::SocketAddr = "100.64.0.3:47832".parse().unwrap();
    let trusted = Trusted::parse("nVOID3 name=void3\n");

    let status = localapi::status().unwrap();
    assert_eq!(status.own_login().as_deref(), Some(LOGIN));
    assert_eq!(status.find_peer("void3").unwrap().id, "nVOID3");
    let own = status.own_login();

    let check = |whois: Option<String>| {
        api.set(Answers {
            status: status_json("nSELF1", &[]),
            whois,
        });
        let who = localapi::whois(addr).unwrap();
        decide(who.as_ref(), own.as_deref(), &trusted)
    };
    // Accepted.
    let peer = check(Some(whois_json("nVOID3", LOGIN, &[]))).unwrap();
    assert_eq!(peer.stable_id, "nVOID3");
    // The name the node gives itself (Hostinfo.Hostname) plays no part.
    assert_eq!(peer.name, "nVOID3.test.ts.net");
    // Unknown address (404), other user, tagged, not paired.
    assert_eq!(check(None), Err(Reject::Unknown));
    assert_eq!(
        check(Some(whois_json("nVOID3", "mallory@example.com", &[]))),
        Err(Reject::OtherUser("mallory@example.com".into()))
    );
    assert_eq!(
        check(Some(whois_json("nVOID3", LOGIN, &["tag:server"]))),
        Err(Reject::Tagged(vec!["tag:server".into()]))
    );
    assert_eq!(
        check(Some(whois_json("nKIOSK1", LOGIN, &[]))),
        Err(Reject::NotTrusted("nKIOSK1".into()))
    );
    // A malformed answer is an error, never an acceptance.
    api.set(Answers {
        status: status_json("nSELF1", &[]),
        whois: Some("{not json".into()),
    });
    assert!(localapi::whois(addr).is_err());
    let requests = api.requests.lock().unwrap().clone();
    assert!(requests
        .iter()
        .any(|r| r == "/localapi/v0/whois?addr=100.64.0.3:47832"));
    // No LocalAPI at all: an error, not a pass.
    std::env::set_var("NIRULINK_LOCALAPI_SOCKET", dir.join("missing.sock"));
    assert!(localapi::whois(addr).is_err());
    std::env::remove_var("NIRULINK_LOCALAPI_SOCKET");
    let _ = std::fs::remove_dir_all(&dir);
}
