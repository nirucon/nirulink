//! `nirulink trust --fleet`: pair all of the owner's NIRUX machines at once,
//! on Tailscale's identity instead of a 6-digit code per pair.
//!
//! A machine takes part when Tailscale says it belongs to the same user as
//! this one (`UserID` in `status`, then `UserProfile.LoginName` from
//! `whois` on its address), its node carries no tags, it was not shared in
//! from another tailnet (`ShareeNode`), and `nirulink serve` answers there.
//! The pairing is mutual and each side decides on its own `whois`:
//!
//! 1. This machine checks the peer's address with `whois` (same login, no
//!    tags, the StableID the status named) and connects.
//! 2. The peer's `serve` checks this machine with its own `whois` before it
//!    reads anything; a peer of the same user on an untagged node that is
//!    not paired yet may send exactly one small frame, and only a
//!    [`Message::Fleet`] is answered.
//! 3. The peer trusts this machine and says so; only then does this machine
//!    trust the peer.
//!
//! `fleet = off` in `~/.config/nirulink/config` keeps a machine out: it
//! neither answers fleet requests nor reads a frame from an unpaired peer.
//! Pairings made by hand stay as they are; nothing is ever removed here.

use crate::localapi::{self, Node, PeerStatus, Status, WhoIs};
use crate::trust::{self, Entry, Trusted};
use crate::Result;
use nirulink_proto::presence::{self as pr, Fleet, FleetReply};
use nirulink_proto::{self as proto, Message};
use std::io::{BufRead, Write};
use std::net::TcpStream;
use std::time::Duration;

fn log(msg: &str) {
    eprintln!("nirulink: fleet: {msg}");
}

/// `fleet` in the config (default on).
pub fn enabled() -> bool {
    crate::config::switch(&crate::config::read(&trust::config_dir()), "fleet", true)
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

/// Why a peer of the tailnet is left out before anything is asked.
pub fn left_out(status: &Status, peer: &PeerStatus) -> Option<&'static str> {
    if peer.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        Some("tagged")
    } else if peer.sharee_node {
        Some("shared into this tailnet")
    } else if peer.user_id != status.self_.user_id || status.self_.user_id == 0 {
        Some("another Tailscale user")
    } else {
        None
    }
}

/// The `whois` answer for a peer: is it this machine's user on an untagged
/// node, with the StableID the status named? Returns the node.
pub fn check_whois<'a>(
    who: Option<&'a WhoIs>,
    own_login: &str,
    stable_id: &str,
) -> std::result::Result<&'a Node, String> {
    let who = who.ok_or("Tailscale does not know its address")?;
    let node = who.node.as_ref().ok_or("whois returned no node")?;
    let login = who
        .user_profile
        .as_ref()
        .map(|u| u.login_name.as_str())
        .unwrap_or("");
    if own_login.is_empty() || login != own_login {
        return Err(format!("another Tailscale user ({login})"));
    }
    if let Some(tags) = node.tags.as_ref().filter(|t| !t.is_empty()) {
        return Err(format!("a tagged node ({})", tags.join(", ")));
    }
    if !trust::valid_stable_id(&node.stable_id) {
        return Err("Tailscale returned no node identity".into());
    }
    if node.stable_id != stable_id {
        return Err(format!("its address belongs to {}", node.stable_id));
    }
    Ok(node)
}

/// Where a machine stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Paired both ways already.
    Paired,
    /// Would be paired; `here`/`there`: already trusted on that side.
    Pair {
        here: bool,
        there: bool,
    },
    Offline {
        here: bool,
    },
    /// No `nirulink serve` answers there (not installed, no session, or
    /// nothing paired there yet, so it does not listen).
    NoServe {
        here: bool,
    },
    /// Fleet pairing is off there.
    Off {
        here: bool,
    },
    /// An older NIRULINK, or it refused.
    Refused {
        here: bool,
        why: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub id: String,
    pub state: State,
}

impl Row {
    fn describe(&self) -> String {
        let here = |h: bool| if h { "paired here; " } else { "" };
        match &self.state {
            State::Paired => "paired both ways".into(),
            State::Pair { here: true, .. } => "will pair (paired here already)".into(),
            State::Pair { there: true, .. } => "will pair (it trusts this machine already)".into(),
            State::Pair { .. } => "will pair".into(),
            State::Offline { here: h } => format!("{}offline", here(*h)),
            State::NoServe { here: h } => format!(
                "{}no nirulink serve answers there (run `nirulink trust --fleet` on {})",
                here(*h),
                self.name
            ),
            State::Off { here: h } => format!("{}fleet pairing is off there", here(*h)),
            State::Refused { here: h, why } => format!("{}{why}", here(*h)),
        }
    }

    pub fn will_pair(&self) -> bool {
        matches!(self.state, State::Pair { .. })
    }
}

/// Ask one machine: dry run or for real.
fn ask(
    peer: &PeerStatus,
    own_login: &str,
    dry_run: bool,
) -> std::result::Result<FleetReply, State> {
    let refused = |why: String| State::Refused { here: false, why };
    let addrs = crate::net::peer_addrs(peer, proto::PORT).map_err(|e| refused(e.to_string()))?;
    let who = localapi::whois(addrs[0]).map_err(|e| refused(e.to_string()))?;
    check_whois(who.as_ref(), own_login, &peer.id).map_err(refused)?;
    let mut s: TcpStream = crate::net::connect(&addrs, Duration::from_secs(2))
        .ok_or(State::NoServe { here: false })?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    proto::write_frame(
        &mut s,
        &Message::Fleet(Fleet {
            v: pr::VERSION,
            host: hostname(),
            dry_run,
        }),
    )
    .map_err(|e| refused(e.to_string()))?;
    match proto::read_frame::<_, Message>(&mut s, pr::MAX_REQUEST) {
        Ok(Message::FleetReply(r)) if r.ok => Ok(r),
        Ok(Message::FleetReply(r)) if r.code == "fleet-off" => Err(State::Off { here: false }),
        Ok(Message::FleetReply(r)) => Err(refused(r.message)),
        Ok(Message::Error(e)) if e.code == "not-trusted" || e.code == "bad-request" => Err(refused(
            "refused (its own Tailscale check of this machine said no, `fleet = off` there, or NIRULINK there is older than 0.4 and pairs only with `nirulink trust`)"
                .into(),
        )),
        Ok(Message::Error(e)) => Err(refused(e.message)),
        Ok(other) => Err(refused(format!("answered {other:?}"))),
        // An old serve that trusts us reads the frame as unknown and closes.
        Err(e) => Err(refused(format!("no answer ({e})"))),
    }
}

/// Every machine of this user, and where it stands (asks each online one).
pub fn survey(status: &Status, own_login: &str, trusted: &Trusted) -> (Vec<Row>, usize) {
    let mut left = 0;
    let mut peers: Vec<&PeerStatus> = Vec::new();
    for p in status.peers() {
        if left_out(status, p).is_some() || !trust::valid_stable_id(&p.id) {
            left += 1;
        } else {
            peers.push(p);
        }
    }
    peers.sort_by_key(|p| (p.display_name().to_ascii_lowercase(), p.id.clone()));
    // Ask in parallel: a peer that does not answer costs its timeout once.
    let rows = std::thread::scope(|sc| {
        let handles: Vec<_> = peers
            .iter()
            .map(|p| {
                let here = trusted.get(&p.id).is_some();
                sc.spawn(move || {
                    let with_here = |s: State| match s {
                        State::Offline { .. } => State::Offline { here },
                        State::NoServe { .. } => State::NoServe { here },
                        State::Off { .. } => State::Off { here },
                        State::Refused { why, .. } => State::Refused { here, why },
                        other => other,
                    };
                    let state = if !p.online {
                        State::Offline { here }
                    } else {
                        match ask(p, own_login, true) {
                            Ok(r) if here && r.already => State::Paired,
                            Ok(r) => State::Pair {
                                here,
                                there: r.already,
                            },
                            Err(s) => with_here(s),
                        }
                    };
                    Row {
                        name: p.display_name(),
                        id: p.id.clone(),
                        state,
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect::<Vec<_>>()
    });
    (rows, left)
}

fn print_rows(rows: &[Row], left: usize) {
    if rows.is_empty() {
        println!("No other machine of this Tailscale user is in the tailnet.");
    }
    let width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0).max(8);
    for r in rows {
        println!("  {:<width$}  {:<14}  {}", r.name, r.id, r.describe());
    }
    if left > 0 {
        println!("  ({left} tagged, shared or other users' node(s) left out: never paired)");
    }
}

/// `nirulink trust --fleet [--list] [--yes]`.
pub fn command(args: &[String]) -> Result<i32> {
    let mut list = false;
    let mut yes = false;
    for a in args {
        match a.as_str() {
            "--fleet" => {}
            "--list" => list = true,
            "--yes" | "-y" => yes = true,
            _ => return Err("usage: nirulink trust --fleet [--list] [--yes]".into()),
        }
    }
    let status = localapi::status()?;
    let own_login = status
        .own_login()
        .ok_or("this machine's Tailscale user is unknown; is Tailscale logged in?")?;
    if status.self_.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        return Err("this machine is a tagged node; NIRULINK pairs only personal machines".into());
    }
    let trusted = Trusted::load();
    let (rows, left) = survey(&status, &own_login, &trusted);
    println!(
        "Machines of {own_login} in this tailnet (this machine: {}):",
        status.self_.display_name()
    );
    print_rows(&rows, left);
    if list {
        return Ok(0);
    }
    let todo: Vec<&Row> = rows.iter().filter(|r| r.will_pair()).collect();
    if todo.is_empty() {
        println!("Nothing to pair.");
        return Ok(0);
    }
    if !yes {
        print!(
            "Pair this machine with {} machine(s), both ways? Type yes: ",
            todo.len()
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Nothing paired.");
            return Ok(1);
        }
    }
    let mut failed = 0;
    let mut added = Vec::new();
    for r in todo {
        let Some(peer) = status.peers().find(|p| p.id == r.id) else {
            continue;
        };
        match ask(peer, &own_login, false) {
            Ok(_) => {
                added.push(Entry {
                    stable_id: r.id.clone(),
                    name: r.name.clone(),
                    allow_locked: false,
                    fleet: true,
                });
                println!("  {}: paired", r.name);
            }
            Err(s) => {
                failed += 1;
                let row = Row {
                    state: s,
                    ..r.clone()
                };
                println!("  {}: not paired ({})", r.name, row.describe());
            }
        }
    }
    if !added.is_empty() {
        Trusted::update(|t| {
            for e in added {
                if t.get(&e.stable_id).is_none() {
                    t.entries.push(e);
                }
            }
        })?;
        trust::notify_serve();
    }
    Ok(if failed > 0 { 2 } else { 0 })
}

/// `serve`'s side: a fleet request from a peer whose `whois` said this
/// machine's user and an untagged node. `paired`: it is trusted already.
pub fn answer(stream: &mut TcpStream, node: &Node, req: &Fleet, paired: bool) {
    let reply = |ok: bool, code: &str, message: String| FleetReply {
        v: pr::VERSION,
        ok,
        already: paired,
        host: hostname(),
        nirulink: env!("CARGO_PKG_VERSION").into(),
        code: code.into(),
        message,
    };
    let name = node
        .name
        .trim_end_matches('.')
        .split('.')
        .next()
        .unwrap_or("")
        .to_string();
    let r = if !enabled() {
        reply(
            false,
            "fleet-off",
            "fleet pairing is off on this machine".into(),
        )
    } else if localapi::status()
        .map(|s| s.self_.tags.is_some_and(|t| !t.is_empty()))
        .unwrap_or(true)
    {
        reply(false, "tagged", "this machine is a tagged node".into())
    } else if req.dry_run || paired {
        reply(true, "", String::new())
    } else {
        let added = Trusted::update(|t| {
            if t.get(&node.stable_id).is_some() {
                return false;
            }
            t.entries.push(Entry {
                stable_id: node.stable_id.clone(),
                name: name.clone(),
                allow_locked: false,
                fleet: true,
            });
            true
        });
        match added {
            Ok(added) => {
                if added {
                    log(&format!(
                        "paired with {name} ({}) at its request: Tailscale says it is this user's untagged node",
                        node.stable_id
                    ));
                }
                reply(true, "", String::new())
            }
            Err(e) => reply(
                false,
                "error",
                format!("cannot write the trusted file: {e}"),
            ),
        }
    };
    let _ = proto::write_frame(stream, &Message::FleetReply(r));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localapi::UserProfile;

    fn status() -> Status {
        serde_json::from_str(
            r#"{"Self":{"ID":"nSELF","UserID":1},"User":{"1":{"LoginName":"me@x"}},
               "Peer":{"a":{"ID":"nVOID3","HostName":"void3","UserID":1,"Online":true},
                       "b":{"ID":"nKIOSK","HostName":"surface","UserID":1,"Tags":["tag:kiosk"]},
                       "c":{"ID":"nFRIEND","HostName":"pc","UserID":2},
                       "d":{"ID":"nSHARED","HostName":"nas","UserID":1,"ShareeNode":true},
                       "e":{"ID":"nSTUDIO","HostName":"studio","UserID":1,"Tags":[]}}}"#,
        )
        .unwrap()
    }

    #[test]
    fn only_the_users_own_untagged_unshared_nodes_take_part() {
        let s = status();
        let mut out: Vec<(String, Option<&str>)> =
            s.peers().map(|p| (p.id.clone(), left_out(&s, p))).collect();
        out.sort();
        assert_eq!(
            out,
            vec![
                ("nFRIEND".into(), Some("another Tailscale user")),
                ("nKIOSK".into(), Some("tagged")),
                ("nSHARED".into(), Some("shared into this tailnet")),
                ("nSTUDIO".into(), None),
                ("nVOID3".into(), None),
            ]
        );
        // A status without our own user id pairs nothing.
        let mut s = status();
        s.self_.user_id = 0;
        assert!(s.peers().all(|p| left_out(&s, p).is_some()));
    }

    #[test]
    fn whois_must_agree_with_the_status() {
        let who = |id: &str, login: &str, tags: Option<Vec<&str>>| WhoIs {
            node: Some(Node {
                stable_id: id.into(),
                key: "nodekey:1".into(),
                name: "void3.tail.ts.net.".into(),
                tags: tags.map(|t| t.into_iter().map(String::from).collect()),
            }),
            user_profile: Some(UserProfile {
                login_name: login.into(),
            }),
        };
        assert!(check_whois(Some(&who("nVOID3", "me@x", None)), "me@x", "nVOID3").is_ok());
        assert!(check_whois(Some(&who("nVOID3", "me@x", Some(vec![]))), "me@x", "nVOID3").is_ok());
        let err = |w: Option<&WhoIs>| check_whois(w, "me@x", "nVOID3").unwrap_err();
        assert!(err(Some(&who("nVOID3", "you@x", None))).contains("another Tailscale user"));
        assert!(err(Some(&who("nVOID3", "me@x", Some(vec!["tag:server"])))).contains("tagged"));
        assert!(err(Some(&who("nOTHER", "me@x", None))).contains("belongs to nOTHER"));
        assert!(err(Some(&who("bad id!", "me@x", None))).contains("no node identity"));
        assert!(err(None).contains("does not know"));
        assert!(err(Some(&WhoIs::default())).contains("no node"));
        assert!(check_whois(Some(&who("nVOID3", "", None)), "", "nVOID3").is_err());
    }

    #[test]
    fn rows_say_what_will_happen() {
        let row = |state| Row {
            name: "void3".into(),
            id: "nVOID3".into(),
            state,
        };
        assert!(row(State::Pair {
            here: false,
            there: false
        })
        .will_pair());
        assert!(!row(State::Paired).will_pair());
        assert!(!row(State::Offline { here: true }).will_pair());
        assert_eq!(
            row(State::Offline { here: true }).describe(),
            "paired here; offline"
        );
        assert!(row(State::NoServe { here: false })
            .describe()
            .contains("run `nirulink trust --fleet` on void3"));
    }
}
