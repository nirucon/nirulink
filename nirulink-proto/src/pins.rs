//! Pinned tabs, kept the same on every paired machine.
//!
//! Each machine keeps one small state: for every pinned address it has seen,
//! whether it is pinned (`live`) or was unpinned or closed (a tombstone),
//! stamped with a hybrid logical clock ([`Hlc`]). Two machines exchange
//! their whole state in one [`Pins`] message each way over the authenticated
//! peer connection and merge it entry by entry: the newer stamp wins. The
//! merge is commutative, associative and idempotent, so machines that are
//! offline for a while catch up whenever they meet any peer, in any order,
//! and end up with the same set.
//!
//! An address is compared by its [`key`]: scheme and host in lower case,
//! no default port, no fragment, no trailing slash on a path. Two pinned
//! tabs with the same key are the same page, and a page is never opened
//! twice.
//!
//! Locally, the browser's extension tells its host what is pinned in a
//! [`Report`]; `nirulink serve` merges it and answers with an [`Apply`]:
//! which tab is which entry, what to open and what to close. These
//! messages, and those on serve's local socket ([`Local`]), are defined
//! here so the host and the daemon share them.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// The version of the pinned-tab exchange.
pub const VERSION: u32 = 1;
/// Pinned addresses longer than this stay local.
pub const MAX_URL: usize = 2048;
/// At most this many pinned pages are kept and synced.
pub const MAX_LIVE: usize = 200;
/// At most this many entries in all (pinned and tombstones).
pub const MAX_ENTRIES: usize = 1000;
/// The largest [`Pins`] frame read from a peer.
pub const MAX_FRAME: usize = 4 << 20;
/// Tombstones are forgotten after this many milliseconds (30 days).
pub const TOMBSTONE_TTL_MS: u64 = 30 * 24 * 3600 * 1000;
/// A stamp more than this far ahead of the local clock is not believed
/// (one day): such an entry is ignored instead of pulling every later
/// stamp into the future.
pub const MAX_AHEAD_MS: u64 = 24 * 3600 * 1000;
/// At most this many tabs in one report.
pub const MAX_REPORT_TABS: usize = 1000;

/// A hybrid logical clock stamp: wall-clock milliseconds, a counter for
/// events within the same millisecond (or while the wall clock lags behind
/// a stamp already seen), and the node that made it, which breaks ties.
/// Stamps compare in that order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Hlc {
    pub t: u64,
    pub n: u32,
    pub node: String,
}

impl Ord for Hlc {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.t, self.n, &self.node).cmp(&(other.t, other.n, &other.node))
    }
}

impl PartialOrd for Hlc {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A node id: 1 to 32 ASCII letters or digits.
pub fn valid_node(node: &str) -> bool {
    (1..=32).contains(&node.len()) && node.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// One pinned page, or the tombstone of one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PinEntry {
    /// The address to open, as it was pinned (cleaned: no user name or
    /// password). Its [`key`] is what entries are told apart by; a
    /// receiver computes it itself.
    pub url: String,
    /// Pinned (`true`) or unpinned or closed (`false`, a tombstone).
    pub live: bool,
    /// When it was last pinned or unpinned.
    pub at: Hlc,
    /// When it was first pinned (the order pinned tabs open in).
    pub added: Hlc,
    /// The machine that made the last change, for `nirulink pins list`.
    /// Informational only.
    pub host: String,
}

/// Peer to peer: the whole pinned-tab state, sent by the side that
/// connects instead of a HELLO and answered with the other side's state
/// (after it merged).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pins {
    pub v: u32,
    /// The sender's name, for logs. Informational: the receiver identifies
    /// the sender through Tailscale.
    pub host: String,
    pub entries: Vec<PinEntry>,
}

/// One pinned tab as the extension sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReportTab {
    /// The browser's tab id.
    pub tab: i64,
    /// Its address now (it may have moved on since it was pinned).
    pub url: String,
    /// The entry it belongs to, once `serve` said so; empty before.
    pub key: String,
    /// The user pinned it since the last report (not a copy the browser
    /// made by itself: Helium shows every pinned tab in every window, as a
    /// tab of its own in each). Only such a tab pins a page again that was
    /// unpinned elsewhere.
    pub fresh: bool,
}

/// A pinned tab the user unpinned or closed (not by closing its window).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Removed {
    pub key: String,
    pub url: String,
}

/// Extension to host to `serve`: the pinned tabs of a browser's normal
/// windows (never private or web-app windows).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    /// Counts up with each report; the [`Apply`] answering it repeats it.
    pub seq: u64,
    /// The first report since the extension started: tabs the browser
    /// brought back from its last session are matched to entries more
    /// loosely, and a missing one is not an unpin.
    pub initial: bool,
    /// There is a normal window to open pinned tabs in.
    pub has_window: bool,
    pub tabs: Vec<ReportTab>,
    pub removed: Vec<Removed>,
}

/// A page to open as a pinned tab, in the background.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Open {
    pub key: String,
    pub url: String,
}

/// `serve` to host to extension: the answer to a [`Report`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Apply {
    pub seq: u64,
    /// Which entry each reported tab is: `(tab id, key)`.
    pub keys: Vec<(i64, String)>,
    /// Pages to open, in order, pinned and inactive, in the first normal
    /// window.
    pub open: Vec<Open>,
    /// Pinned tabs to close: their page was unpinned on another machine.
    /// The extension unpins them first (Helium brings a pinned tab back
    /// when it is only closed), then closes them.
    pub close: Vec<i64>,
}

/// Messages on `serve`'s local socket (`$XDG_RUNTIME_DIR/nirulink/serve.sock`,
/// mode 0600 in a 0700 directory, the peer's uid checked).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum Local {
    /// Host to serve, no answer: a browser's pinned tabs. `pid` is the
    /// browser's process id, which names the host's socket.
    #[serde(rename = "pins.report")]
    Report {
        #[serde(default)]
        pid: u32,
        #[serde(default)]
        report: Report,
    },
    /// `nirulink pins sync` to serve: sync with every online peer now and
    /// bring the browsers here up to date. Answered with [`SyncReply`].
    #[serde(rename = "pins.sync")]
    Sync,
    #[serde(other)]
    Unknown,
}

/// What `serve` answers to [`Local::Sync`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncReply {
    pub ok: bool,
    /// One line per peer and browser.
    pub lines: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// `serve`'s local socket: `$XDG_RUNTIME_DIR/nirulink/serve.sock`.
pub fn serve_socket() -> std::path::PathBuf {
    crate::contract::runtime_dir().join("serve.sock")
}

/// The host's answer to [`crate::browser::Request::PinsApply`] and
/// [`crate::browser::Request::PinsRefresh`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PinsReply {
    pub ok: bool,
    pub opened: u32,
    pub closed: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// The address a pinned tab is synced with, or `None` to keep it local:
/// only `http`, `https` and `file` addresses, without user names or
/// passwords, at most [`MAX_URL`] bytes.
pub fn clean(url: &str) -> Option<String> {
    let url = crate::browser::clean_url(url).filter(|u| !u.is_empty())?;
    (url.len() <= MAX_URL).then_some(url)
}

/// What two pinned addresses are compared by. Of a [`clean`] address:
/// scheme and host in lower case, the default port (80, 443) dropped, the
/// fragment dropped, an empty path as `/`, a trailing slash on any other
/// path dropped, a lone `?` dropped. The path and query are kept as they
/// are otherwise (they are case sensitive). `None` for an address that
/// does not sync.
pub fn key(url: &str) -> Option<String> {
    let url = clean(url)?;
    let url = url.split('#').next().unwrap_or("");
    let (scheme, rest) = url.split_once("://")?;
    let (authority, tail) = if scheme == "file" {
        ("", rest)
    } else {
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        rest.split_at(end)
    };
    let mut host = authority.to_ascii_lowercase();
    let default = match scheme {
        "http" => ":80",
        "https" => ":443",
        _ => "",
    };
    if !default.is_empty() && host.ends_with(default) {
        host.truncate(host.len() - default.len());
    }
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, q),
        None => (tail, ""),
    };
    let mut path = path.to_string();
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    if path.is_empty() {
        path.push('/');
    }
    let mut out = format!("{scheme}://{host}{path}");
    if !query.is_empty() {
        out.push('?');
        out.push_str(query);
    }
    Some(out)
}

/// The scheme and host of a key (`https://mail.example`), for matching a
/// restored tab that moved on within its site.
pub fn origin(key: &str) -> &str {
    let start = key.find("://").map_or(0, |i| i + 3);
    let end = key[start..]
        .find(['/', '?'])
        .map_or(key.len(), |i| start + i);
    &key[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_normalise_what_does_not_matter_and_keep_what_does() {
        let same = [
            (
                "https://Mail.Example.com/inbox",
                "https://mail.example.com/inbox",
            ),
            (
                "HTTPS://mail.example.com:443/inbox/",
                "https://mail.example.com/inbox",
            ),
            (
                "https://mail.example.com/inbox#label/x",
                "https://mail.example.com/inbox",
            ),
            (
                "https://u:p@mail.example.com/inbox",
                "https://mail.example.com/inbox",
            ),
            ("http://example.com:80", "http://example.com/"),
            ("http://example.com", "http://example.com/"),
            ("http://example.com/?", "http://example.com/"),
            ("https://example.com/a//", "https://example.com/a"),
            ("file:///home/u/notes.html#top", "file:///home/u/notes.html"),
            ("file:///home/u/dir/", "file:///home/u/dir"),
        ];
        for (url, want) in same {
            assert_eq!(key(url).as_deref(), Some(want), "{url}");
        }
        // Different pages stay different.
        let distinct = [
            "https://example.com/A",
            "https://example.com/a",
            "https://example.com/a?x=1",
            "https://example.com/a?x=2",
            "http://example.com/a",
            "https://example.com:8443/a",
            "https://www.example.com/a",
        ];
        let keys: std::collections::HashSet<String> =
            distinct.iter().map(|u| key(u).unwrap()).collect();
        assert_eq!(keys.len(), distinct.len());
        assert_eq!(
            key("https://[::1]:443/x").as_deref(),
            Some("https://[::1]/x")
        );
        assert_eq!(
            key("https://[::443]/x").as_deref(),
            Some("https://[::443]/x")
        );
        assert_eq!(
            key("http://example.com:443/").as_deref(),
            Some("http://example.com:443/")
        );
    }

    #[test]
    fn only_web_and_file_pages_sync() {
        for bad in [
            "chrome://settings",
            "chrome://newtab/",
            "about:blank",
            "",
            "javascript:alert(1)",
            "data:text/html,x",
            "chrome-extension://abc/x.html",
            "mailto:a@b",
        ] {
            assert_eq!(key(bad), None, "{bad}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL));
        assert_eq!(key(&long), None);
        assert_eq!(
            clean("https://u:secret@example.com/x#f").as_deref(),
            Some("https://example.com/x#f")
        );
    }

    #[test]
    fn origins_and_stamps() {
        assert_eq!(
            origin("https://mail.example.com/u/0?x"),
            "https://mail.example.com"
        );
        assert_eq!(origin("https://example.com?x"), "https://example.com");
        assert_eq!(origin("file:///home/u/a"), "file://");
        let s = |t, n, node: &str| Hlc {
            t,
            n,
            node: node.into(),
        };
        assert!(s(2, 0, "a") > s(1, 9, "z"));
        assert!(s(2, 1, "a") > s(2, 0, "z"));
        assert!(s(2, 1, "b") > s(2, 1, "a"));
        assert!(valid_node("a1B2") && !valid_node("") && !valid_node("a-b"));
        assert!(!valid_node(&"a".repeat(33)));
    }

    #[test]
    fn the_local_messages_are_tagged_and_tolerant() {
        let m = Local::Report {
            pid: 7,
            report: Report {
                seq: 3,
                tabs: vec![ReportTab {
                    tab: 11,
                    url: "https://a/".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        let text = serde_json::to_string(&m).unwrap();
        assert!(text.starts_with(r#"{"op":"pins.report""#), "{text}");
        assert_eq!(serde_json::from_str::<Local>(&text).unwrap(), m);
        assert_eq!(
            serde_json::from_str::<Local>(r#"{"op":"pins.later","x":1}"#).unwrap(),
            Local::Unknown
        );
        let a: Apply = serde_json::from_str(
            r#"{"seq":2,"keys":[[5,"https://a/"]],"open":[{"key":"k","url":"u","x":0}]}"#,
        )
        .unwrap();
        assert_eq!(a.keys, vec![(5, "https://a/".to_string())]);
        assert_eq!(a.open[0].url, "u");
    }
}
