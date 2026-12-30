//! Pinned tabs on every paired machine: the state each machine keeps, the
//! merge of two states, and the answer to a browser's report. No I/O but
//! the state file; `pinsync` does the talking. The model is in
//! `nirulink_proto::pins`.
//!
//! - A pinned page is one entry, by its key (the normalised address). The
//!   browser's tabs are matched to entries, so a page pinned on several
//!   machines, or pinned again, is still one entry and one tab.
//! - Pinning a tab makes its entry live; unpinning or closing it (not by
//!   closing its window, which is also how a browser quits) makes it a
//!   tombstone. Both are stamped with the hybrid clock and the newer stamp
//!   wins everywhere. Tombstones are forgotten after 30 days.
//! - Every clock this machine has seen moves its own clock on, so an
//!   unpin made after seeing a pin always wins over it, however wrong the
//!   wall clocks are. A stamp more than a day ahead is not believed.

use crate::Result;
use nirulink_proto::pins::{self as pp, Apply, Hlc, Open, PinEntry, Report};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// What this machine last knew of a peer, for `nirulink pins status`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerSeen {
    pub name: String,
    /// Milliseconds since the epoch of the last successful exchange.
    pub ok_at: u64,
    /// Why the last attempt failed, if it did.
    pub error: String,
}

/// The pinned-tab state of this machine (`$XDG_STATE_HOME/nirulink/pins.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub v: u32,
    /// This machine's node id in stamps (random, made once).
    pub node: String,
    /// The newest stamp made or seen here.
    pub clock: Hlc,
    /// Every entry by its key.
    pub entries: BTreeMap<String, PinEntry>,
    /// Local only: per live key, the key of the address its tab had here
    /// last. A browser brings a pinned tab back at the address it had, which
    /// may differ from the one it was pinned with.
    pub here: BTreeMap<String, String>,
    /// Local only: the peers, by StableID.
    pub peers: BTreeMap<String, PeerSeen>,
}

/// The result of a merge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Merged {
    /// The shared state changed.
    pub changed: bool,
    /// Entries refused: bad addresses or stamps, stamps too far ahead.
    pub ignored: usize,
}

/// The result of a report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub apply: Apply,
    /// The shared state changed: peers should hear it.
    pub changed: bool,
    /// Pages pinned or unpinned here.
    pub pinned: usize,
    pub unpinned: usize,
}

fn random_node() -> String {
    use std::io::Read;
    let mut b = [0u8; 8];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok();
    if !ok {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        b = (t ^ (std::process::id() as u64) << 32).to_be_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A short, printable machine name for an entry.
fn host_label(host: &str) -> String {
    host.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        .take(64)
        .collect()
}

/// `$XDG_STATE_HOME/nirulink/pins.json` (`~/.local/state/...`).
pub fn state_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
        });
    base.join("nirulink").join("pins.json")
}

/// Milliseconds since the epoch. Tests shift this machine's clock with
/// `NIRULINK_TEST_CLOCK_SKEW_MS`, honoured only with the loopback bind.
pub fn now_ms() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if std::env::var_os("NIRULINK_TEST_BIND").is_none() {
        return now;
    }
    let skew: i64 = std::env::var("NIRULINK_TEST_CLOCK_SKEW_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    now.saturating_add_signed(skew)
}

/// Whether `pinned_tabs` is on in `config_dir/config` (default on).
pub fn enabled(config_dir: &Path) -> bool {
    let text = std::fs::read_to_string(config_dir.join("config")).unwrap_or_default();
    parse_enabled(&text)
}

pub fn parse_enabled(text: &str) -> bool {
    let mut on = true;
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "pinned_tabs" {
                match v.trim().trim_matches('"').to_ascii_lowercase().as_str() {
                    "on" | "true" | "yes" | "1" => on = true,
                    "off" | "false" | "no" | "0" => on = false,
                    _ => {}
                }
            }
        }
    }
    on
}

/// The config text with `pinned_tabs` set, other lines kept.
pub fn with_enabled(text: &str, on: bool) -> String {
    let line = format!("pinned_tabs = {}", if on { "on" } else { "off" });
    let mut out = String::new();
    let mut done = false;
    for l in text.lines() {
        let t = l.trim();
        let is_key = !t.starts_with('#')
            && t.split_once('=')
                .is_some_and(|(k, _)| k.trim() == "pinned_tabs");
        if is_key {
            if !done {
                out.push_str(&line);
                out.push('\n');
                done = true;
            }
        } else {
            out.push_str(l);
            out.push('\n');
        }
    }
    if !done {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Does tab address `k` lie below entry key `entry` (the same page, or a
/// page under its path)?
fn below(k: &str, entry: &str) -> bool {
    k == entry
        || k.strip_prefix(entry)
            .is_some_and(|rest| rest.starts_with(['/', '?']) || entry.ends_with('/'))
}

impl State {
    pub fn new() -> Self {
        Self {
            v: pp::VERSION,
            node: random_node(),
            ..Default::default()
        }
    }

    /// The state file, or a fresh state when there is none or it is broken.
    pub fn load(path: &Path) -> Self {
        let mut s: State = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if !pp::valid_node(&s.node) {
            let peers = std::mem::take(&mut s.peers);
            s = Self::new();
            s.peers = peers;
        }
        // Keys are recomputed: a file from another version (or edited by
        // hand) cannot smuggle in an address that does not sync.
        let entries = std::mem::take(&mut s.entries);
        for (_, e) in entries {
            if let Some(k) = pp::key(&e.url) {
                s.entries.insert(k, e);
            }
        }
        s
    }

    /// Write the state atomically, readable by the owner only.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let dir = path.parent().ok_or("no state directory")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let tmp = dir.join(".pins.json.new");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(self)?)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// A new stamp, later than every stamp made or seen here.
    pub fn stamp(&mut self, now: u64) -> Hlc {
        if now > self.clock.t {
            self.clock.t = now;
            self.clock.n = 0;
        } else if self.clock.n == u32::MAX {
            self.clock.t += 1;
            self.clock.n = 0;
        } else {
            self.clock.n += 1;
        }
        self.clock.node = self.node.clone();
        self.clock.clone()
    }

    /// Move the clock past a stamp seen from elsewhere.
    fn observe(&mut self, at: &Hlc) {
        if (at.t, at.n) > (self.clock.t, self.clock.n) {
            self.clock.t = at.t;
            self.clock.n = at.n;
        }
    }

    /// The pinned pages, in the order they were first pinned.
    pub fn live(&self) -> Vec<(&String, &PinEntry)> {
        let mut v: Vec<_> = self.entries.iter().filter(|(_, e)| e.live).collect();
        v.sort_by(|a, b| (&a.1.added, a.0).cmp(&(&b.1.added, b.0)));
        v
    }

    pub fn tombstones(&self) -> usize {
        self.entries.values().filter(|e| !e.live).count()
    }

    /// What is sent to a peer: every entry.
    pub fn wire(&self) -> Vec<PinEntry> {
        self.entries.values().cloned().collect()
    }

    /// Merge a peer's entries. The newer stamp wins per key; when both are
    /// pinned, the earlier first-pinned stamp is kept (the order).
    pub fn merge(&mut self, remote: &[PinEntry], now: u64) -> Merged {
        let mut m = Merged::default();
        for e in remote.iter().take(pp::MAX_ENTRIES) {
            let (Some(k), Some(url)) = (pp::key(&e.url), pp::clean(&e.url)) else {
                m.ignored += 1;
                continue;
            };
            if !pp::valid_node(&e.at.node) || e.at.t > now.saturating_add(pp::MAX_AHEAD_MS) {
                m.ignored += 1;
                continue;
            }
            if !e.live && e.at.t.saturating_add(pp::TOMBSTONE_TTL_MS) < now {
                continue;
            }
            self.observe(&e.at);
            let added = if pp::valid_node(&e.added.node) && e.added <= e.at {
                e.added.clone()
            } else {
                e.at.clone()
            };
            let incoming = PinEntry {
                url,
                live: e.live,
                at: e.at.clone(),
                added,
                host: host_label(&e.host),
            };
            let live_now = self.entries.values().filter(|x| x.live).count();
            match self.entries.get_mut(&k) {
                None => {
                    if incoming.live && live_now >= pp::MAX_LIVE {
                        m.ignored += 1;
                        continue;
                    }
                    self.entries.insert(k, incoming);
                    m.changed = true;
                }
                Some(cur) => {
                    if incoming.at > cur.at {
                        if incoming.live && !cur.live && live_now >= pp::MAX_LIVE {
                            m.ignored += 1;
                            continue;
                        }
                        let keep = (cur.live && incoming.live && cur.added < incoming.added)
                            .then(|| cur.added.clone());
                        *cur = incoming;
                        if let Some(a) = keep {
                            cur.added = a;
                        }
                        m.changed = true;
                    } else if cur.live && incoming.live && incoming.added < cur.added {
                        cur.added = incoming.added;
                        m.changed = true;
                    }
                }
            }
        }
        self.prune(now);
        m
    }

    /// Forget old tombstones, keep within the caps, and drop local notes of
    /// pages that are no longer pinned.
    pub fn prune(&mut self, now: u64) {
        self.entries
            .retain(|_, e| e.live || e.at.t.saturating_add(pp::TOMBSTONE_TTL_MS) >= now);
        if self.entries.len() > pp::MAX_ENTRIES {
            let mut dead: Vec<(Hlc, String)> = self
                .entries
                .iter()
                .filter(|(_, e)| !e.live)
                .map(|(k, e)| (e.at.clone(), k.clone()))
                .collect();
            dead.sort();
            let extra = self.entries.len() - pp::MAX_ENTRIES;
            for (_, k) in dead.into_iter().take(extra) {
                self.entries.remove(&k);
            }
        }
        let entries = &self.entries;
        self.here
            .retain(|k, _| entries.get(k).is_some_and(|e| e.live));
    }

    fn set(&mut self, key: &str, url: &str, live: bool, now: u64, host: &str) {
        let at = self.stamp(now);
        let added = match self.entries.get(key) {
            Some(e) if e.live && live => e.added.clone(),
            _ => at.clone(),
        };
        self.entries.insert(
            key.to_string(),
            PinEntry {
                url: url.to_string(),
                live,
                at,
                added,
                host: host_label(host),
            },
        );
    }

    /// Answer a browser's report: which tab is which entry, what is new or
    /// gone here, and what the browser must open or close to match.
    pub fn reconcile(&mut self, r: &Report, now: u64, host: &str) -> Outcome {
        struct Tab {
            id: i64,
            /// The key of its address now.
            k: String,
            url: String,
            given: String,
            fresh: bool,
        }
        let mut out = Outcome {
            apply: Apply {
                seq: r.seq,
                ..Default::default()
            },
            ..Default::default()
        };
        let tabs: Vec<Tab> = r
            .tabs
            .iter()
            .take(pp::MAX_REPORT_TABS)
            .filter_map(|t| {
                Some(Tab {
                    id: t.tab,
                    k: pp::key(&t.url)?,
                    url: pp::clean(&t.url)?,
                    given: t.key.clone(),
                    fresh: t.fresh,
                })
            })
            .collect();

        // Which entry each tab is.
        let mut assigned: Vec<Option<String>> = vec![None; tabs.len()];
        for (i, t) in tabs.iter().enumerate() {
            if !t.given.is_empty() && self.entries.contains_key(&t.given) {
                assigned[i] = Some(t.given.clone());
            } else if self.entries.contains_key(&t.k) {
                assigned[i] = Some(t.k.clone());
            }
        }
        // A tab at the address its pinned page had here last time.
        for (i, t) in tabs.iter().enumerate() {
            if assigned[i].is_none() {
                assigned[i] = self
                    .here
                    .iter()
                    .find(|(k, v)| **v == t.k && self.entries.get(*k).is_some_and(|e| e.live))
                    .map(|(k, _)| k.clone());
            }
        }
        // Brought back from the last session after it moved on within its
        // site: the pinned page of that site it lies below (the longest
        // such), else the only pinned page of that site no tab has.
        if r.initial {
            let mut taken: HashSet<String> = assigned.iter().flatten().cloned().collect();
            for (i, t) in tabs.iter().enumerate() {
                if assigned[i].is_some() {
                    continue;
                }
                let site = pp::origin(&t.k);
                let candidates: Vec<&String> = self
                    .entries
                    .iter()
                    .filter(|(k, e)| e.live && !taken.contains(*k) && pp::origin(k) == site)
                    .map(|(k, _)| k)
                    .collect();
                let pick = candidates
                    .iter()
                    .filter(|k| below(&t.k, k))
                    .max_by_key(|k| k.len())
                    .or_else(|| {
                        (candidates.len() == 1 && site != "file://").then(|| &candidates[0])
                    })
                    .map(|k| (*k).clone());
                if let Some(k) = pick {
                    taken.insert(k.clone());
                    assigned[i] = Some(k);
                }
            }
        }

        // New pins, pins again, and tabs of pages unpinned elsewhere.
        let mut close: Vec<i64> = Vec::new();
        for (i, t) in tabs.iter().enumerate() {
            let k = assigned[i].clone().unwrap_or_else(|| t.k.clone());
            match self.entries.get(&k).map(|e| e.live) {
                Some(true) => assigned[i] = Some(k),
                Some(false) => {
                    if !t.fresh || t.given == k || r.initial {
                        // Unpinned on another machine since this tab was
                        // pinned here (or a copy of such a tab the browser
                        // made for a new window).
                        close.push(t.id);
                        assigned[i] = None;
                    } else {
                        self.set(&k, &t.url, true, now, host);
                        out.changed = true;
                        out.pinned += 1;
                        assigned[i] = Some(k);
                    }
                }
                None => {
                    if self.live().len() >= pp::MAX_LIVE {
                        assigned[i] = None;
                        continue;
                    }
                    self.set(&k, &t.url, true, now, host);
                    out.changed = true;
                    out.pinned += 1;
                    assigned[i] = Some(k);
                }
            }
        }
        let present: HashSet<String> = assigned.iter().flatten().cloned().collect();

        // Unpinned or closed here.
        for rm in r.removed.iter().take(pp::MAX_REPORT_TABS) {
            let k = if self.entries.contains_key(&rm.key) {
                rm.key.clone()
            } else if let Some(k) = pp::key(&rm.url) {
                if self.entries.contains_key(&k) {
                    k
                } else if let Some((pk, _)) = self.here.iter().find(|(_, v)| **v == k) {
                    pk.clone()
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let Some(e) = self.entries.get(&k) else {
                continue;
            };
            if e.live && !present.contains(&k) {
                let url = e.url.clone();
                self.set(&k, &url, false, now, host);
                out.changed = true;
                out.unpinned += 1;
            }
        }

        // Remember where each pinned page's tab is now (its first tab).
        let mut noted: HashSet<&str> = HashSet::new();
        for (i, a) in assigned.iter().enumerate() {
            if let Some(k) = a {
                out.apply.keys.push((tabs[i].id, k.clone()));
                if noted.insert(k.as_str()) && self.entries.get(k).is_some_and(|e| e.live) {
                    self.here.insert(k.clone(), tabs[i].k.clone());
                }
            }
        }

        // Pinned elsewhere, not here yet.
        if r.has_window {
            out.apply.open = self
                .live()
                .into_iter()
                .filter(|(k, _)| !present.contains(*k))
                .map(|(k, e)| Open {
                    key: k.clone(),
                    url: e.url.clone(),
                })
                .collect();
        }
        close.sort_unstable();
        close.dedup();
        out.apply.close = close;
        self.prune(now);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nirulink_proto::pins::{Removed, ReportTab};

    const T0: u64 = 1_800_000_000_000;

    fn state(node: &str) -> State {
        State {
            v: 1,
            node: node.into(),
            ..Default::default()
        }
    }

    fn tab(id: i64, url: &str, key: &str) -> ReportTab {
        ReportTab {
            tab: id,
            url: url.into(),
            key: key.into(),
            fresh: true,
        }
    }

    /// A pinned tab the browser made by itself (Helium's copy for a window).
    fn copy(id: i64, url: &str, key: &str) -> ReportTab {
        ReportTab {
            fresh: false,
            ..tab(id, url, key)
        }
    }

    fn report(seq: u64, tabs: Vec<ReportTab>) -> Report {
        Report {
            seq,
            initial: false,
            has_window: true,
            tabs,
            removed: Vec::new(),
        }
    }

    fn live(s: &State) -> Vec<String> {
        s.live().into_iter().map(|(k, _)| k.clone()).collect()
    }

    fn opens(o: &Outcome) -> Vec<String> {
        o.apply.open.iter().map(|o| o.key.clone()).collect()
    }

    /// Two machines meet: each merges the other's state.
    fn meet(a: &mut State, b: &mut State, now: u64) -> (bool, bool) {
        let ca = a.merge(&b.wire(), now).changed;
        let cb = b.merge(&a.wire(), now).changed;
        (ca, cb)
    }

    #[test]
    fn a_pin_here_reaches_the_other_machine_once() {
        let mut a = state("a");
        let mut b = state("b");
        let o = a.reconcile(
            &report(1, vec![tab(1, "https://Mail.example/inbox#x", "")]),
            T0,
            "othala",
        );
        assert!(o.changed && o.pinned == 1);
        assert_eq!(o.apply.keys, vec![(1, "https://mail.example/inbox".into())]);
        assert!(o.apply.open.is_empty() && o.apply.close.is_empty());
        assert_eq!(meet(&mut a, &mut b, T0 + 5), (false, true));
        // B's browser has nothing yet: it opens the page, as pinned with.
        let o = b.reconcile(&report(1, vec![]), T0 + 6, "void3");
        assert!(!o.changed);
        assert_eq!(o.apply.open.len(), 1);
        assert_eq!(o.apply.open[0].url, "https://Mail.example/inbox#x");
        // Once open (keyed), nothing more happens.
        let k = o.apply.open[0].key.clone();
        let o = b.reconcile(
            &report(2, vec![tab(9, "https://Mail.example/inbox#x", &k)]),
            T0 + 7,
            "void3",
        );
        assert!(!o.changed && o.apply.open.is_empty() && o.apply.close.is_empty());
        // The same page pinned on B too (another tab, another fragment)
        // is the same entry: still one, nothing opens twice.
        let o = b.reconcile(
            &report(
                3,
                vec![
                    tab(9, "https://Mail.example/inbox#x", &k),
                    tab(10, "https://MAIL.example:443/inbox/#y", ""),
                ],
            ),
            T0 + 8,
            "void3",
        );
        assert!(!o.changed && o.apply.open.is_empty());
        assert_eq!(live(&b), vec![k.clone()]);
        assert_eq!(meet(&mut a, &mut b, T0 + 9), (false, false));
    }

    #[test]
    fn an_unpin_removes_the_page_everywhere_and_it_does_not_come_back() {
        let mut a = state("a");
        let mut b = state("b");
        let mut c = state("c"); // offline the whole time
        a.reconcile(
            &report(1, vec![tab(1, "https://cal.example/", "")]),
            T0,
            "a",
        );
        meet(&mut a, &mut b, T0 + 1);
        meet(&mut a, &mut c, T0 + 2);
        let k = "https://cal.example/".to_string();
        // Unpinned on B.
        let mut r = report(2, vec![]);
        r.removed = vec![Removed {
            key: k.clone(),
            url: "https://cal.example/".into(),
        }];
        let o = b.reconcile(&r, T0 + 10, "b");
        assert!(o.changed && o.unpinned == 1);
        assert!(live(&b).is_empty());
        meet(&mut a, &mut b, T0 + 11);
        assert!(live(&a).is_empty());
        // A's browser still shows it (keyed): it is closed.
        let o = a.reconcile(
            &report(3, vec![tab(1, "https://cal.example/", &k)]),
            T0 + 12,
            "a",
        );
        assert_eq!(o.apply.close, vec![1]);
        assert!(o.apply.open.is_empty());
        // C was offline with the old pin; it meets A: the tombstone wins,
        // both ways.
        assert_eq!(meet(&mut c, &mut a, T0 + 100), (true, false));
        assert!(live(&c).is_empty() && live(&a).is_empty());
    }

    #[test]
    fn closing_a_window_or_quitting_is_no_unpin() {
        let mut a = state("a");
        a.reconcile(&report(1, vec![tab(1, "https://a.example/", "")]), T0, "a");
        // The tab vanished without a removal (its window closed): it is
        // opened again in the window that is left.
        let o = a.reconcile(&report(2, vec![]), T0 + 1, "a");
        assert!(!o.changed);
        assert_eq!(opens(&o), vec!["https://a.example/"]);
        // No window at all: nothing to open, still pinned.
        let mut r = report(3, vec![]);
        r.has_window = false;
        let o = a.reconcile(&r, T0 + 2, "a");
        assert!(o.apply.open.is_empty() && !o.changed);
        assert_eq!(live(&a).len(), 1);
    }

    #[test]
    fn a_page_pinned_again_comes_back_everywhere() {
        let mut a = state("a");
        let mut b = state("b");
        a.reconcile(&report(1, vec![tab(1, "https://x.example/p", "")]), T0, "a");
        let mut r = report(2, vec![]);
        r.removed = vec![Removed {
            key: "https://x.example/p".into(),
            url: String::new(),
        }];
        a.reconcile(&r, T0 + 1, "a");
        meet(&mut a, &mut b, T0 + 2);
        assert!(live(&b).is_empty());
        // Pinned again on B (a fresh tab, not keyed, not the first report).
        let o = b.reconcile(
            &report(1, vec![tab(5, "https://x.example/p", "")]),
            T0 + 3,
            "b",
        );
        assert!(o.changed && o.pinned == 1 && o.apply.close.is_empty());
        meet(&mut a, &mut b, T0 + 4);
        assert_eq!(live(&a), vec!["https://x.example/p"]);
    }

    #[test]
    fn concurrent_edits_converge_whatever_the_meeting_order() {
        // Three machines, each offline, change the same pages; every order
        // of meetings ends in one state.
        let make = || {
            let mut a = state("a");
            let mut b = state("b");
            let mut c = state("c");
            a.reconcile(
                &report(1, vec![tab(1, "https://1/", ""), tab(2, "https://2/", "")]),
                T0,
                "a",
            );
            meet(&mut a, &mut b, T0 + 1);
            meet(&mut b, &mut c, T0 + 2);
            // Offline now: B unpins 1, C pins 3, A unpins 2.
            let mut r = report(2, vec![tab(2, "https://2/", "https://2/")]);
            r.removed = vec![Removed {
                key: "https://1/".into(),
                url: String::new(),
            }];
            b.reconcile(&r, T0 + 10, "b");
            c.reconcile(
                &report(
                    3,
                    vec![
                        tab(1, "https://1/", "https://1/"),
                        tab(2, "https://2/", "https://2/"),
                        tab(3, "https://3/", ""),
                    ],
                ),
                T0 + 11,
                "c",
            );
            let mut r = report(4, vec![tab(1, "https://1/", "https://1/")]);
            r.removed = vec![Removed {
                key: "https://2/".into(),
                url: String::new(),
            }];
            a.reconcile(&r, T0 + 12, "a");
            vec![a, b, c]
        };
        let pairs = [(0usize, 1usize), (1, 2), (0, 2)];
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let mut results = Vec::new();
        for order in orders {
            let mut m = make();
            for _ in 0..2 {
                for &i in &order {
                    let (x, y) = pairs[i];
                    let (l, r) = m.split_at_mut(y);
                    meet(&mut l[x], &mut r[0], T0 + 50);
                }
            }
            for s in &m {
                assert_eq!(s.entries, m[0].entries, "order {order:?}");
            }
            results.push(m[0].entries.clone());
        }
        for r in &results {
            assert_eq!(r, &results[0]);
        }
        let mut m = make();
        for (x, y) in pairs {
            let (l, r) = m.split_at_mut(y);
            meet(&mut l[x], &mut r[0], T0 + 50);
        }
        assert_eq!(live(&m[0]), vec!["https://3/"]);
    }

    #[test]
    fn a_machine_whose_clock_is_behind_still_wins_with_a_later_edit() {
        let mut a = state("a");
        let mut b = state("b");
        // A's clock is an hour ahead of B's.
        a.reconcile(
            &report(1, vec![tab(1, "https://n.example/", "")]),
            T0 + 3_600_000,
            "a",
        );
        meet(&mut a, &mut b, T0);
        // B unpins it afterwards, by its own (slow) clock.
        let mut r = report(1, vec![]);
        r.removed = vec![Removed {
            key: "https://n.example/".into(),
            url: String::new(),
        }];
        let o = b.reconcile(&r, T0 + 1, "b");
        assert!(o.changed);
        assert!(b.entries["https://n.example/"].at > a.entries["https://n.example/"].at);
        meet(&mut a, &mut b, T0 + 2);
        assert!(live(&a).is_empty(), "the later unpin wins");
        // And nothing flaps: more meetings change nothing.
        for i in 0..5 {
            assert_eq!(meet(&mut a, &mut b, T0 + 10 + i), (false, false));
        }
    }

    #[test]
    fn stamps_from_far_in_the_future_are_not_believed() {
        let mut a = state("a");
        let future = PinEntry {
            url: "https://f.example/".into(),
            live: true,
            at: Hlc {
                t: T0 + 2 * pp::MAX_AHEAD_MS,
                n: 0,
                node: "z".into(),
            },
            added: Hlc::default(),
            host: "broken".into(),
        };
        let m = a.merge(std::slice::from_ref(&future), T0);
        assert_eq!(
            m,
            Merged {
                changed: false,
                ignored: 1
            }
        );
        assert!(a.clock.t < T0 + pp::MAX_AHEAD_MS);
        // An hour ahead is within reason: taken, and the clock follows.
        let near = PinEntry {
            at: Hlc {
                t: T0 + 3_600_000,
                ..future.at.clone()
            },
            ..future
        };
        assert!(a.merge(&[near], T0).changed);
        assert!(a.stamp(T0) > a.entries["https://f.example/"].at);
    }

    #[test]
    fn tombstones_expire_after_thirty_days() {
        let mut a = state("a");
        a.reconcile(
            &report(1, vec![tab(1, "https://old.example/", "")]),
            T0,
            "a",
        );
        let mut r = report(2, vec![]);
        r.removed = vec![Removed {
            key: "https://old.example/".into(),
            url: String::new(),
        }];
        a.reconcile(&r, T0 + 1, "a");
        assert_eq!(a.tombstones(), 1);
        a.prune(T0 + pp::TOMBSTONE_TTL_MS - 1000);
        assert_eq!(a.tombstones(), 1);
        a.prune(T0 + pp::TOMBSTONE_TTL_MS + 1000);
        assert_eq!(a.tombstones(), 0);
        // An expired tombstone from a peer is not taken either.
        let mut b = state("b");
        let old = PinEntry {
            url: "https://old.example/".into(),
            live: false,
            at: Hlc {
                t: T0,
                n: 0,
                node: "a".into(),
            },
            ..Default::default()
        };
        assert!(!b.merge(&[old], T0 + pp::TOMBSTONE_TTL_MS + 1).changed);
        assert!(b.entries.is_empty());
    }

    #[test]
    fn a_restored_session_is_matched_not_duplicated() {
        let mut a = state("a");
        // Pinned: a mail inbox for two accounts and a chat.
        let o = a.reconcile(
            &report(
                1,
                vec![
                    tab(1, "https://mail.example/u/0", ""),
                    tab(2, "https://mail.example/u/1", ""),
                    tab(3, "https://chat.example/", ""),
                ],
            ),
            T0,
            "a",
        );
        assert_eq!(o.pinned, 3);
        // The tabs moved on; the last report saw chat at /room/5.
        a.reconcile(
            &report(
                2,
                vec![
                    tab(1, "https://mail.example/u/0", "https://mail.example/u/0"),
                    tab(2, "https://mail.example/u/1", "https://mail.example/u/1"),
                    tab(3, "https://chat.example/room/5", "https://chat.example/"),
                ],
            ),
            T0 + 1,
            "a",
        );
        assert_eq!(
            a.here["https://chat.example/"],
            "https://chat.example/room/5"
        );
        // The browser restarts: new tab ids, no keys, the mail tabs at
        // pages below their pins, chat where it was last seen.
        let mut r = report(
            1,
            vec![
                tab(11, "https://mail.example/u/1/thread/9", ""),
                tab(12, "https://mail.example/u/0/inbox", ""),
                tab(13, "https://chat.example/room/5", ""),
            ],
        );
        r.initial = true;
        let o = a.reconcile(&r, T0 + 2, "a");
        assert!(!o.changed, "nothing new was pinned");
        assert!(
            o.apply.open.is_empty(),
            "nothing opens twice: {:?}",
            o.apply.open
        );
        let mut keys = o.apply.keys.clone();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                (11, "https://mail.example/u/1".to_string()),
                (12, "https://mail.example/u/0".to_string()),
                (13, "https://chat.example/".to_string()),
            ]
        );
    }

    #[test]
    fn a_page_pinned_in_every_window_is_one_page() {
        // Helium shows each pinned tab in every window, as a tab of its own.
        let mut a = state("a");
        let mut b = state("b");
        let o = a.reconcile(
            &report(
                1,
                vec![
                    tab(1, "https://a.example/", ""),
                    copy(2, "https://a.example/", ""),
                    copy(3, "https://a.example/", ""),
                ],
            ),
            T0,
            "a",
        );
        assert_eq!(o.pinned, 1);
        assert_eq!(live(&a), vec!["https://a.example/"]);
        assert_eq!(o.apply.keys.len(), 3);
        // Unpinning it unpins every copy: one unpin.
        let k = "https://a.example/".to_string();
        let mut r = report(2, vec![]);
        r.removed = (1..=3)
            .map(|_| Removed {
                key: k.clone(),
                url: k.clone(),
            })
            .collect();
        let o = a.reconcile(&r, T0 + 1, "a");
        assert_eq!(o.unpinned, 1);
        // Unpinning one tab of two that the user pinned is no unpin.
        let o = a.reconcile(
            &report(
                3,
                vec![
                    tab(4, "https://b.example/", ""),
                    tab(5, "https://b.example/", ""),
                ],
            ),
            T0 + 2,
            "a",
        );
        assert_eq!(o.pinned, 1);
        let mut r = report(4, vec![tab(5, "https://b.example/", "https://b.example/")]);
        r.removed = vec![Removed {
            key: "https://b.example/".into(),
            url: String::new(),
        }];
        let o = a.reconcile(&r, T0 + 3, "a");
        assert!(!o.changed && live(&a) == vec!["https://b.example/"]);

        // B has the page in two windows when A's unpin of b.example comes:
        // every copy is closed.
        b.reconcile(
            &report(
                1,
                vec![
                    tab(7, "https://b.example/", ""),
                    copy(8, "https://b.example/", ""),
                ],
            ),
            T0 + 4,
            "b",
        );
        let mut r = report(5, vec![]);
        r.removed = vec![Removed {
            key: "https://b.example/".into(),
            url: String::new(),
        }];
        a.reconcile(&r, T0 + 5, "a");
        meet(&mut a, &mut b, T0 + 6);
        let o = b.reconcile(
            &report(
                2,
                vec![
                    copy(7, "https://b.example/", "https://b.example/"),
                    copy(8, "https://b.example/", "https://b.example/"),
                ],
            ),
            T0 + 7,
            "b",
        );
        assert_eq!(o.apply.close, vec![7, 8]);
        // A window opened meanwhile got a copy of its own (no key yet, not
        // pinned by the user): closed too, never pinned again.
        let o = b.reconcile(
            &report(3, vec![copy(9, "https://b.example/", "")]),
            T0 + 8,
            "b",
        );
        assert_eq!(o.apply.close, vec![9]);
        assert!(!o.changed && live(&b).is_empty());
    }

    #[test]
    fn a_restored_tab_of_a_page_unpinned_elsewhere_is_closed() {
        let mut a = state("a");
        let mut b = state("b");
        a.reconcile(
            &report(1, vec![tab(1, "https://gone.example/", "")]),
            T0,
            "a",
        );
        meet(&mut a, &mut b, T0 + 1);
        let mut r = report(1, vec![]);
        r.removed = vec![Removed {
            key: "https://gone.example/".into(),
            url: String::new(),
        }];
        b.reconcile(&r, T0 + 2, "b");
        meet(&mut a, &mut b, T0 + 3);
        // A's browser starts again with the old pinned tab.
        let mut r = report(1, vec![tab(21, "https://gone.example/", "")]);
        r.initial = true;
        let o = a.reconcile(&r, T0 + 4, "a");
        assert_eq!(o.apply.close, vec![21]);
        assert!(!o.changed);
    }

    #[test]
    fn order_is_first_pinned_and_survives_a_pin_on_two_machines() {
        let mut a = state("a");
        let mut b = state("b");
        a.reconcile(&report(1, vec![tab(1, "https://1/", "")]), T0, "a");
        a.reconcile(
            &report(
                2,
                vec![tab(1, "https://1/", "https://1/"), tab(2, "https://2/", "")],
            ),
            T0 + 10,
            "a",
        );
        // B pins 2 on its own, later (it has not heard of A's).
        b.reconcile(&report(1, vec![tab(5, "https://2/", "")]), T0 + 20, "b");
        b.reconcile(
            &report(
                2,
                vec![tab(5, "https://2/", "https://2/"), tab(6, "https://3/", "")],
            ),
            T0 + 30,
            "b",
        );
        meet(&mut a, &mut b, T0 + 40);
        assert_eq!(live(&a), vec!["https://1/", "https://2/", "https://3/"]);
        assert_eq!(live(&a), live(&b));
        assert_eq!(a.entries, b.entries);
        let o = b.reconcile(
            &report(
                3,
                vec![
                    tab(5, "https://2/", "https://2/"),
                    tab(6, "https://3/", "https://3/"),
                ],
            ),
            T0 + 41,
            "b",
        );
        assert_eq!(opens(&o), vec!["https://1/"]);
    }

    #[test]
    fn what_does_not_sync_stays_out() {
        let mut a = state("a");
        let o = a.reconcile(
            &report(
                1,
                vec![
                    tab(1, "chrome://settings", ""),
                    tab(2, "about:blank", ""),
                    tab(3, "https://user:pw@site.example/x", ""),
                    tab(
                        4,
                        &format!("https://long.example/{}", "a".repeat(pp::MAX_URL)),
                        "",
                    ),
                ],
            ),
            T0,
            "a",
        );
        assert_eq!(live(&a), vec!["https://site.example/x"]);
        assert_eq!(
            a.entries["https://site.example/x"].url,
            "https://site.example/x"
        );
        assert_eq!(o.apply.keys.len(), 1);
        // A peer's bad entries are refused.
        let bad = |url: &str, node: &str| PinEntry {
            url: url.into(),
            live: true,
            at: Hlc {
                t: T0,
                n: 0,
                node: node.into(),
            },
            ..Default::default()
        };
        let m = a.merge(
            &[
                bad("javascript:alert(1)", "z"),
                bad("https://ok.example/", "not valid!"),
                bad("data:text/html,x", "z"),
            ],
            T0,
        );
        assert_eq!(m.ignored, 3);
        // Too many pins: the rest are refused, not dropped at random.
        let many: Vec<PinEntry> = (0..pp::MAX_LIVE + 50)
            .map(|i| bad(&format!("https://m.example/{i}"), "z"))
            .collect();
        a.merge(&many, T0);
        assert_eq!(a.live().len(), pp::MAX_LIVE);
    }

    #[test]
    fn the_state_file_round_trips_privately() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nirulink-pins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nirulink/pins.json");
        let mut s = State::new();
        assert!(pp::valid_node(&s.node));
        s.reconcile(&report(1, vec![tab(1, "https://a.example/", "")]), T0, "a");
        s.save(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(State::load(&path), s);
        std::fs::write(&path, "junk").unwrap();
        let fresh = State::load(&path);
        assert!(fresh.entries.is_empty() && pp::valid_node(&fresh.node));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_switch_is_on_by_default_and_keeps_other_lines() {
        assert!(parse_enabled(""));
        assert!(!parse_enabled("pinned_tabs = off\n"));
        assert!(parse_enabled("# pinned_tabs = off\nclipboard = off\n"));
        assert!(!parse_enabled("pinned_tabs=\"no\""));
        let text = "clipboard = off\npinned_tabs = on\n# note\n";
        let off = with_enabled(text, false);
        assert_eq!(off, "clipboard = off\npinned_tabs = off\n# note\n");
        assert!(!parse_enabled(&off));
        assert_eq!(with_enabled("", true), "pinned_tabs = on\n");
    }
}
