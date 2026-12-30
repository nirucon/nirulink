//! Who may take a session from this machine, and pairing.
//!
//! A peer is accepted only when Tailscale says (`whois` through the
//! LocalAPI) that it is logged in as the same user as this machine, that the
//! node carries no tags, and when its StableID is in
//! `~/.config/nirulink/trusted`. `Hostinfo.Hostname` is never used: the node
//! reports it about itself.
//!
//! `nirulink trust HOST` writes that file. It shows both StableIDs and a
//! 6-digit code derived from the two node keys; the code is the same on
//! both machines exactly when each sees the other's real key, so comparing
//! the codes confirms that nothing stands in between.
//!
//! `nirulink trust --fleet` (see `fleet`) pairs all of the owner's machines
//! at once on Tailscale's word alone: same user, untagged node, running
//! NIRULINK, confirmed by each side's own `whois`. Its entries carry the
//! word `fleet` in the file.

use crate::localapi::{self, PeerStatus, WhoIs};
use crate::Result;
use sha2::{Digest, Sha256};
use std::io::{BufRead, Write};
use std::path::PathBuf;

/// One trusted peer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub stable_id: String,
    /// The name it had when it was paired, for people reading the file.
    pub name: String,
    /// Allow a handoff while this machine is locked (later versions).
    pub allow_locked: bool,
    /// Paired by `nirulink trust --fleet` (for people reading the file).
    pub fleet: bool,
}

/// The `trusted` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trusted {
    pub entries: Vec<Entry>,
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    base.join("nirulink")
}

pub fn trusted_path() -> PathBuf {
    config_dir().join("trusted")
}

impl Trusted {
    /// Parse the file. Lines are `STABLEID [name=NAME] [allow-locked]`;
    /// `#` starts a comment. A line that is not a StableID is skipped.
    pub fn parse(text: &str) -> Self {
        let entries = text
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let stable_id = fields.next()?.to_string();
                if !valid_stable_id(&stable_id) {
                    return None;
                }
                let mut entry = Entry {
                    stable_id,
                    ..Default::default()
                };
                for f in fields {
                    if let Some(name) = f.strip_prefix("name=") {
                        entry.name = name.to_string();
                    } else if f == "allow-locked" {
                        entry.allow_locked = true;
                    } else if f == "fleet" {
                        entry.fleet = true;
                    }
                }
                Some(entry)
            })
            .collect();
        Self { entries }
    }

    pub fn render(&self) -> String {
        let mut out = String::from(
            "# NIRULINK trusted peers: Tailscale StableID, name when paired.\n\
             # Written by `nirulink trust HOST` (or `--fleet`: marked fleet); a\n\
             # peer must also be the same Tailscale user and untagged.\n",
        );
        for e in &self.entries {
            out.push_str(&e.stable_id);
            if !e.name.is_empty() {
                out.push_str(&format!(" name={}", e.name));
            }
            if e.allow_locked {
                out.push_str(" allow-locked");
            }
            if e.fleet {
                out.push_str(" fleet");
            }
            out.push('\n');
        }
        out
    }

    /// The file, or an empty list when there is none.
    pub fn load() -> Self {
        std::fs::read_to_string(trusted_path())
            .map(|t| Self::parse(&t))
            .unwrap_or_default()
    }

    /// Write the file atomically, readable by the owner only.
    pub fn save(&self) -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let dir = config_dir();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let tmp = dir.join(".trusted.new");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(self.render().as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, trusted_path())?;
        Ok(())
    }

    /// Change the file under a lock, so `serve` (answering a fleet request)
    /// and `nirulink trust` never lose each other's change. Returns what
    /// `f` returned; the file is written only when the list changed.
    pub fn update<T>(f: impl FnOnce(&mut Trusted) -> T) -> Result<T> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        use std::os::unix::io::AsRawFd;
        let dir = config_dir();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join(".trusted.lock"))?;
        // SAFETY: flock on a descriptor we own; released when it closes.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut t = Self::load();
        let before = t.clone();
        let out = f(&mut t);
        if t != before {
            t.save()?;
        }
        Ok(out)
    }

    pub fn get(&self, stable_id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.stable_id == stable_id)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A Tailscale StableNodeID: letters and digits (`nXXXXXXCNTRL`).
pub(crate) fn valid_stable_id(id: &str) -> bool {
    (4..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Why a peer was turned away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    /// The address is not a node of this tailnet, or the answer had no node
    /// or user.
    Unknown,
    /// Our own login name is not known (LocalAPI without a user).
    NoOwnLogin,
    OtherUser(String),
    Tagged(Vec<String>),
    NotTrusted(String),
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reject::Unknown => write!(f, "not a known node of this tailnet"),
            Reject::NoOwnLogin => write!(f, "this machine's Tailscale user is unknown"),
            Reject::OtherUser(login) => write!(f, "another Tailscale user ({login})"),
            Reject::Tagged(tags) => write!(f, "a tagged node ({})", tags.join(", ")),
            Reject::NotTrusted(id) => write!(f, "node {id} is not paired"),
        }
    }
}

/// An accepted peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub stable_id: String,
    /// MagicDNS name from the coordination server, for logs.
    pub name: String,
    pub allow_locked: bool,
}

/// The whole identity check (design 7.1). `who` is the LocalAPI's `whois`
/// answer (`None` for an address it does not know).
pub fn decide(
    who: Option<&WhoIs>,
    own_login: Option<&str>,
    trusted: &Trusted,
) -> std::result::Result<Peer, Reject> {
    let own = own_login
        .filter(|l| !l.is_empty())
        .ok_or(Reject::NoOwnLogin)?;
    let who = who.ok_or(Reject::Unknown)?;
    let node = who.node.as_ref().ok_or(Reject::Unknown)?;
    let user = who.user_profile.as_ref().ok_or(Reject::Unknown)?;
    if node.stable_id.is_empty() || user.login_name.is_empty() {
        return Err(Reject::Unknown);
    }
    if user.login_name != own {
        return Err(Reject::OtherUser(user.login_name.clone()));
    }
    if let Some(tags) = node.tags.as_ref().filter(|t| !t.is_empty()) {
        return Err(Reject::Tagged(tags.clone()));
    }
    let entry = trusted
        .get(&node.stable_id)
        .ok_or_else(|| Reject::NotTrusted(node.stable_id.clone()))?;
    Ok(Peer {
        stable_id: node.stable_id.clone(),
        name: node.name.trim_end_matches('.').to_string(),
        allow_locked: entry.allow_locked,
    })
}

/// Tell every `nirulink serve` of this user that the pairing changed
/// (SIGHUP): it starts or stops listening at once.
pub fn notify_serve() {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|p| p.parse::<i32>().ok())
        else {
            continue;
        };
        if entry.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let mut args = cmdline.split(|b| *b == 0);
        let program = args.next().unwrap_or_default();
        let is_nirulink = program.rsplit(|b| *b == b'/').next() == Some(&b"nirulink"[..]);
        if is_nirulink && args.next() == Some(&b"serve"[..]) {
            // SAFETY: a signal to a process of our own user.
            unsafe {
                libc::kill(pid, libc::SIGHUP);
            }
        }
    }
}

/// The pairing code of two node keys: the same on both machines.
pub fn pair_code(key_a: &str, key_b: &str) -> String {
    let (lo, hi) = if key_a <= key_b {
        (key_a, key_b)
    } else {
        (key_b, key_a)
    };
    let mut h = Sha256::new();
    h.update(b"nirulink-pair-v1\0");
    h.update(lo.as_bytes());
    h.update(b"\0");
    h.update(hi.as_bytes());
    let d = h.finalize();
    let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000;
    format!("{n:06}")
}

const USAGE: &str =
    "usage: nirulink trust HOST | --list | --remove HOST|STABLEID | --fleet [--list] [--yes]";

/// `nirulink trust HOST | --list | --remove HOST|STABLEID | --fleet`.
pub fn command(args: &[String]) -> Result<i32> {
    if args.iter().any(|a| a == "--fleet") {
        return crate::fleet::command(args);
    }
    match args.first().map(String::as_str) {
        None | Some("--help") | Some("-h") => {
            println!("{USAGE}");
            Ok(if args.is_empty() { 1 } else { 0 })
        }
        Some("--list") => {
            let trusted = Trusted::load();
            if trusted.is_empty() {
                println!("No trusted peers. Pair one with: nirulink trust HOST");
            }
            for e in &trusted.entries {
                println!(
                    "{}  {}{}{}",
                    e.stable_id,
                    if e.name.is_empty() { "-" } else { &e.name },
                    if e.allow_locked { "  allow-locked" } else { "" },
                    if e.fleet { "  fleet" } else { "" }
                );
            }
            Ok(0)
        }
        Some("--remove") => {
            let what = args
                .get(1)
                .ok_or("usage: nirulink trust --remove HOST|STABLEID")?;
            let removed = Trusted::update(|trusted| {
                let before = trusted.entries.len();
                trusted
                    .entries
                    .retain(|e| &e.stable_id != what && !e.name.eq_ignore_ascii_case(what));
                trusted.entries.len() != before
            })?;
            if !removed {
                return Err(format!("{what} is not trusted").into());
            }
            notify_serve();
            println!("{what} is no longer trusted.");
            Ok(0)
        }
        Some(host) if !host.starts_with('-') && args.len() == 1 => pair(host),
        Some(_) => Err(USAGE.into()),
    }
}

/// Pair with `host`: check it through Tailscale, show the code, ask.
fn pair(host: &str) -> Result<i32> {
    let status = localapi::status()?;
    let own_login = status
        .own_login()
        .ok_or("this machine's Tailscale user is unknown; is Tailscale logged in?")?;
    if status.self_.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        return Err("this machine is a tagged node; NIRULINK pairs only personal machines".into());
    }
    let peer: &PeerStatus = status.find_peer(host)?;
    // The authoritative identity comes from whois on the peer's address,
    // exactly what `serve` will check later.
    let addr = peer
        .ips()
        .find_map(|ip| ip.parse::<std::net::IpAddr>().ok())
        .ok_or_else(|| format!("{host} has no Tailscale address"))?;
    let who = localapi::whois(std::net::SocketAddr::new(addr, nirulink_proto::PORT))?
        .ok_or_else(|| format!("Tailscale does not know {addr}"))?;
    let node = who.node.as_ref().ok_or("whois returned no node")?;
    let login = who
        .user_profile
        .as_ref()
        .map(|u| u.login_name.as_str())
        .unwrap_or("");
    if login != own_login {
        return Err(format!("{host} belongs to another Tailscale user ({login})").into());
    }
    if let Some(tags) = node.tags.as_ref().filter(|t| !t.is_empty()) {
        return Err(format!(
            "{host} is a tagged node ({}); it cannot be paired",
            tags.join(", ")
        )
        .into());
    }
    if !valid_stable_id(&node.stable_id)
        || node.key.is_empty()
        || status.self_.public_key.is_empty()
    {
        return Err("Tailscale returned no node identity".into());
    }
    let code = pair_code(&status.self_.public_key, &node.key);
    let name = peer.display_name();
    println!(
        "This machine:  {}  {}",
        status.self_.display_name(),
        status.self_.id
    );
    println!("Peer:          {}  {}", name, node.stable_id);
    println!();
    println!("Pairing code:  {} {}", &code[..3], &code[3..]);
    println!();
    println!(
        "Run `nirulink trust {}` on {name} too.",
        status.self_.display_name()
    );
    print!("Does {name} show the same code? Type yes to trust it: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        println!("Not trusted.");
        return Ok(1);
    }
    Trusted::update(|trusted| {
        trusted.entries.retain(|e| e.stable_id != node.stable_id);
        trusted.entries.push(Entry {
            stable_id: node.stable_id.clone(),
            name: name.clone(),
            allow_locked: false,
            fleet: false,
        });
    })?;
    notify_serve();
    println!("{name} is trusted ({}).", trusted_path().display());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localapi::{Node, UserProfile};

    fn who(id: &str, login: &str, tags: Option<Vec<&str>>) -> WhoIs {
        WhoIs {
            node: Some(Node {
                stable_id: id.into(),
                key: "nodekey:aa".into(),
                name: "void3.tail.ts.net.".into(),
                tags: tags.map(|t| t.into_iter().map(String::from).collect()),
            }),
            user_profile: Some(UserProfile {
                login_name: login.into(),
            }),
        }
    }

    #[test]
    fn the_decision_table() {
        let trusted = Trusted::parse("nVOID3CNTRL name=void3\nnLOCKED1 allow-locked\n");
        let me = Some("me@example.com");
        // Accepted: same user, untagged, paired.
        let ok = decide(
            Some(&who("nVOID3CNTRL", "me@example.com", None)),
            me,
            &trusted,
        )
        .unwrap();
        assert_eq!(ok.stable_id, "nVOID3CNTRL");
        assert_eq!(ok.name, "void3.tail.ts.net");
        assert!(!ok.allow_locked);
        // An empty tag list is untagged.
        assert!(decide(
            Some(&who("nVOID3CNTRL", "me@example.com", Some(vec![]))),
            me,
            &trusted
        )
        .is_ok());
        assert!(
            decide(Some(&who("nLOCKED1", "me@example.com", None)), me, &trusted)
                .unwrap()
                .allow_locked
        );
        // Rejected, one reason each.
        assert_eq!(
            decide(
                Some(&who("nVOID3CNTRL", "other@example.com", None)),
                me,
                &trusted
            ),
            Err(Reject::OtherUser("other@example.com".into()))
        );
        assert_eq!(
            decide(
                Some(&who(
                    "nVOID3CNTRL",
                    "me@example.com",
                    Some(vec!["tag:server"])
                )),
                me,
                &trusted
            ),
            Err(Reject::Tagged(vec!["tag:server".into()]))
        );
        assert_eq!(
            decide(
                Some(&who("nSTRANGER1", "me@example.com", None)),
                me,
                &trusted
            ),
            Err(Reject::NotTrusted("nSTRANGER1".into()))
        );
        assert_eq!(decide(None, me, &trusted), Err(Reject::Unknown));
        assert_eq!(
            decide(Some(&WhoIs::default()), me, &trusted),
            Err(Reject::Unknown)
        );
        assert_eq!(
            decide(Some(&who("", "me@example.com", None)), me, &trusted),
            Err(Reject::Unknown)
        );
        assert_eq!(
            decide(Some(&who("nVOID3CNTRL", "", None)), me, &trusted),
            Err(Reject::Unknown)
        );
        assert_eq!(
            decide(
                Some(&who("nVOID3CNTRL", "me@example.com", None)),
                None,
                &trusted
            ),
            Err(Reject::NoOwnLogin)
        );
        assert_eq!(
            decide(
                Some(&who("nVOID3CNTRL", "me@example.com", None)),
                Some(""),
                &trusted
            ),
            Err(Reject::NoOwnLogin)
        );
        // Nothing is trusted without a file.
        assert!(matches!(
            decide(
                Some(&who("nVOID3CNTRL", "me@example.com", None)),
                me,
                &Trusted::default()
            ),
            Err(Reject::NotTrusted(_))
        ));
    }

    #[test]
    fn the_trusted_file_round_trips_and_skips_junk() {
        let t = Trusted::parse(
            "# comment\n\nnABC123 name=void3 allow-locked\n  nDEF456   # trailing\nnot-an-id!\nx\nnGHI789 name=studio fleet future-flag\n",
        );
        assert_eq!(t.entries.len(), 3);
        assert_eq!(t.entries[0].name, "void3");
        assert!(t.entries[0].allow_locked);
        assert!(!t.entries[0].fleet);
        assert_eq!(t.entries[1].stable_id, "nDEF456");
        assert!(t.entries[2].fleet && !t.entries[2].allow_locked);
        assert_eq!(Trusted::parse(&t.render()), t);
    }

    #[test]
    fn the_pairing_code_is_symmetric_and_six_digits() {
        let a = "nodekey:1111";
        let b = "nodekey:2222";
        let code = pair_code(a, b);
        assert_eq!(code, pair_code(b, a));
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|c| c.is_ascii_digit()));
        assert_ne!(code, pair_code(a, "nodekey:3333"));
    }
}
