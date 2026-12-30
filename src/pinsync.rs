//! `serve`'s side of the pinned-tab sync: its local socket (browser hosts
//! report there, `nirulink pins sync` asks there), the browsers here, and
//! the exchange with paired peers over the same authenticated connection
//! as a handoff. The state and the merge are in `pins`.
//!
//! - A browser's host sends a report whenever a pinned tab changes; `serve`
//!   merges it and answers the host with what to open and close.
//! - When the shared state changed, every online paired peer that has not
//!   seen this version gets it, on one background thread: one connection
//!   each, the whole state each way.
//! - When a peer's state changed ours, the browsers here are asked for a
//!   fresh report, which brings them up to date the same way.
//! - Peers that come online catch up at serve's start, every five minutes
//!   (a timer that only runs while something is paired and the sync is on),
//!   and right after this machine wakes from sleep.

use crate::pins::{self, State};
use crate::trust::{self, Trusted};
use crate::{localapi, Result};
use nirulink_proto::browser::{self as pb, Request};
use nirulink_proto::pins::{self as pp, Local, Pins, PinsReply, Report, SyncReply};
use nirulink_proto::{self as proto, Message};
use std::collections::{HashMap, HashSet};
use std::net::TcpStream;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The periodic check for peers that came online.
pub const TICK: u64 = 300;
/// The check again soon after a peer that looked online could not be
/// reached (Tailscale coming up after a wake).
pub const RETRY: u64 = 30;
/// How long the host may take to answer.
const HOST_TIMEOUT: Duration = Duration::from_secs(5);
/// One exchange with a peer, each way.
const PEER_TIMEOUT: Duration = Duration::from_secs(5);
/// Local clients served at once.
const MAX_LOCAL: usize = 4;

fn log(msg: &str) {
    eprintln!("nirulink: pinned tabs: {msg}");
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

/// The uid on the other end of a Unix socket.
pub fn peer_uid(s: &UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a ucred-sized buffer for SO_PEERCRED on our own descriptor.
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

fn own_uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// What the background thread is asked to do.
#[derive(Default)]
struct Job {
    /// Exchange with every online peer, seen or not.
    all: bool,
    /// Exchange with these peers in any case.
    peers: HashSet<String>,
    /// Ask the browsers here for a report afterwards.
    browsers: bool,
}

/// The shared pinned-tab service of one `serve`.
pub struct Sync {
    path: PathBuf,
    state: Mutex<State>,
    /// Counts the changes of the shared state.
    version: AtomicU64,
    /// Per peer (StableID): the version it has seen.
    seen: Mutex<HashMap<String, u64>>,
    /// Peers online at the last check.
    online: Mutex<HashSet<String>>,
    /// Peers whose last error was logged (not again until it changes).
    told: Mutex<HashMap<String, String>>,
    job: Mutex<Option<Job>>,
    running: AtomicBool,
    /// serve's timer for the next check (a timerfd), so the background
    /// thread can ask for an early one.
    timer: AtomicU64,
    locals: AtomicUsize,
    /// Per browser: the last report taken (reports arrive on separate
    /// connections; an older one that comes late is dropped).
    last_seq: Mutex<HashMap<u32, u64>>,
}

impl Sync {
    pub fn open() -> Arc<Self> {
        let path = pins::state_path();
        let state = State::load(&path);
        Arc::new(Self {
            path,
            state: Mutex::new(state),
            version: AtomicU64::new(1),
            seen: Mutex::new(HashMap::new()),
            online: Mutex::new(HashSet::new()),
            told: Mutex::new(HashMap::new()),
            job: Mutex::new(None),
            running: AtomicBool::new(false),
            timer: AtomicU64::new(u64::MAX),
            locals: AtomicUsize::new(0),
            last_seq: Mutex::new(HashMap::new()),
        })
    }

    pub fn enabled() -> bool {
        pins::enabled(&trust::config_dir())
    }

    /// The timerfd `serve` arms for the next check.
    pub fn set_timer(&self, fd: i32) {
        self.timer.store(fd as u64, Ordering::SeqCst);
    }

    fn arm(&self, secs: u64) {
        let fd = self.timer.load(Ordering::SeqCst);
        if fd == u64::MAX {
            return;
        }
        arm_timer(fd as i32, secs);
    }

    fn save(&self, s: &State) {
        if let Err(e) = s.save(&self.path) {
            log(&format!("cannot write {}: {e}", self.path.display()));
        }
    }

    /// The local socket, `$XDG_RUNTIME_DIR/nirulink/serve.sock`. `None`
    /// (logged) when another serve of this user has it.
    pub fn listen() -> Option<UnixListener> {
        let path = pp::serve_socket();
        let dir = path.parent()?;
        if let Err(e) = proto::contract::private_dir(dir) {
            log(&format!("no local socket ({e})"));
            return None;
        }
        if UnixStream::connect(&path).is_ok() {
            log(
                "another nirulink serve of this user has the local socket; no pinned-tab sync here",
            );
            return None;
        }
        let _ = std::fs::remove_file(&path);
        let l = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                log(&format!("cannot listen on {}: {e}", path.display()));
                return None;
            }
        };
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let _ = l.set_nonblocking(true);
        Some(l)
    }

    /// Serve's start: catch up with every online peer and the browsers.
    pub fn start(self: &Arc<Self>) {
        if Self::enabled() && !Trusted::load().is_empty() {
            self.kick(Job {
                all: true,
                browsers: true,
                ..Default::default()
            });
        } else {
            self.refresh_browsers();
        }
    }

    /// The timer fired (`resumed`: the machine slept meanwhile). Peers
    /// that came online since the last check, or have not seen the newest
    /// state, get it.
    pub fn tick(self: &Arc<Self>, resumed: bool) {
        if !Self::enabled() || Trusted::load().is_empty() {
            return;
        }
        if resumed {
            log("woke from sleep: catching up");
        }
        self.kick(Job {
            all: resumed,
            browsers: resumed,
            ..Default::default()
        });
    }

    /// The pairing or the config changed.
    pub fn changed_config(self: &Arc<Self>) {
        // Rare, and may be the sync just turned on: everything, the
        // browsers too (what they did meanwhile was kept, not carried out).
        if Self::enabled() && !Trusted::load().is_empty() {
            self.kick(Job {
                all: true,
                browsers: true,
                ..Default::default()
            });
        }
    }

    /// Accept local clients; each gets a short thread.
    pub fn accept(self: &Arc<Self>, l: &UnixListener) {
        while let Ok((s, _)) = l.accept() {
            if peer_uid(&s) != Some(own_uid()) {
                continue;
            }
            if self.locals.load(Ordering::SeqCst) >= MAX_LOCAL {
                continue;
            }
            let _ = s.set_nonblocking(false);
            self.locals.fetch_add(1, Ordering::SeqCst);
            let me = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("nirulink-pins".into())
                .stack_size(256 << 10)
                .spawn(move || {
                    me.local(s);
                    me.locals.fetch_sub(1, Ordering::SeqCst);
                });
            if spawned.is_err() {
                self.locals.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    fn local(self: &Arc<Self>, mut s: UnixStream) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        match proto::read_frame::<_, Local>(&mut s, pp::MAX_FRAME) {
            Ok(Local::Report { pid, report }) => {
                drop(s);
                self.report(pid, &report);
            }
            Ok(Local::Sync) => {
                let _ = s.set_write_timeout(Some(Duration::from_secs(60)));
                let reply = self.sync_now();
                let _ = proto::write_frame(&mut s, &reply);
            }
            _ => {}
        }
    }

    /// A browser's report: merge, answer the browser, tell the peers.
    pub fn report(self: &Arc<Self>, pid: u32, r: &Report) {
        let on = Self::enabled();
        let host = hostname();
        let out = {
            let mut s = self.state.lock().unwrap();
            {
                // Seq 1 is an extension that started again.
                let mut last = self.last_seq.lock().unwrap();
                if r.seq <= last.get(&pid).copied().unwrap_or(0) && r.seq != 1 {
                    return;
                }
                last.retain(|p, _| std::path::Path::new(&format!("/proc/{p}")).exists());
                last.insert(pid, r.seq);
            }
            let out = s.reconcile(r, pins::now_ms(), &host);
            self.save(&s);
            out
        };
        if out.pinned + out.unpinned > 0 {
            log(&format!(
                "{} pinned, {} unpinned here (browser {pid})",
                out.pinned, out.unpinned
            ));
        }
        let mut apply = out.apply;
        if !on {
            // Off: the state still follows this machine (so turning it on
            // later does not undo what was done meanwhile), but nothing is
            // opened, closed or sent.
            apply.open.clear();
            apply.close.clear();
        }
        let acts = (apply.open.len(), apply.close.len());
        match self.call_host(pid, &Request::PinsApply { apply }) {
            Ok(reply) if acts != (0, 0) => log(&format!(
                "opened {}, closed {} in browser {pid}{}",
                reply.opened,
                reply.closed,
                if reply.ok {
                    String::new()
                } else {
                    format!(" ({})", reply.error)
                }
            )),
            Ok(_) => {}
            Err(e) => log(&format!("browser {pid}: {e}")),
        }
        if out.changed {
            self.version.fetch_add(1, Ordering::SeqCst);
            if on {
                self.kick(Job::default());
            }
        }
    }

    fn host_socket(pid: u32) -> Option<PathBuf> {
        pb::sockets()
            .into_iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, path)| path)
    }

    fn call_host(&self, pid: u32, req: &Request) -> Result<PinsReply> {
        let path = Self::host_socket(pid).ok_or("its host is gone")?;
        Ok(pb::call(&path, req, HOST_TIMEOUT)?)
    }

    /// Ask every browser here for a fresh report.
    pub fn refresh_browsers(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (pid, path) in pb::sockets() {
            match pb::call::<PinsReply>(&path, &Request::PinsRefresh, HOST_TIMEOUT) {
                Ok(r) if r.ok => lines.push(format!("browser {pid}: asked for its pinned tabs")),
                Ok(r) => lines.push(format!(
                    "browser {pid}: {}",
                    if r.error.is_empty() {
                        "no answer".into()
                    } else {
                        r.error
                    }
                )),
                Err(e) => lines.push(format!("browser {pid}: {e}")),
            }
        }
        lines
    }

    /// Queue work for the background thread, starting it when idle.
    fn kick(self: &Arc<Self>, job: Job) {
        {
            let mut q = self.job.lock().unwrap();
            let j = q.get_or_insert_with(Job::default);
            j.all |= job.all;
            j.browsers |= job.browsers;
            j.peers.extend(job.peers);
        }
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("nirulink-pinsync".into())
            .stack_size(256 << 10)
            .spawn(move || {
                loop {
                    let job = me.job.lock().unwrap().take();
                    match job {
                        Some(j) => {
                            me.run(&j);
                        }
                        None => {
                            me.running.store(false, Ordering::SeqCst);
                            // A job queued between take and store.
                            if me.job.lock().unwrap().is_none()
                                || me.running.swap(true, Ordering::SeqCst)
                            {
                                break;
                            }
                        }
                    }
                }
                crate::serve::release_memory();
            });
        if spawned.is_err() {
            self.running.store(false, Ordering::SeqCst);
        }
    }

    /// `nirulink pins sync`: every online peer now, then the browsers.
    fn sync_now(self: &Arc<Self>) -> SyncReply {
        if !Self::enabled() {
            return SyncReply {
                error: "pinned-tab sync is off (nirulink pins on)".into(),
                ..Default::default()
            };
        }
        let mut lines = self.run(&Job {
            all: true,
            browsers: false,
            ..Default::default()
        });
        lines.extend(self.refresh_browsers());
        SyncReply {
            ok: true,
            lines,
            error: String::new(),
        }
    }

    /// One round: exchange with the peers that need it; if anything came
    /// in, the browsers here hear it. Returns a line per peer.
    fn run(self: &Arc<Self>, job: &Job) -> Vec<String> {
        let mut lines = Vec::new();
        // The tests' loopback serve talks to peers only through the
        // loopback peer override, never to the made-up addresses of its
        // fake LocalAPI.
        if std::env::var_os("NIRULINK_TEST_BIND").is_some()
            && std::env::var_os("NIRULINK_TEST_PEER").is_none()
        {
            return lines;
        }
        let trusted = Trusted::load();
        let status = match localapi::status() {
            Ok(s) => s,
            Err(e) => {
                lines.push(format!("Tailscale: {e}"));
                self.arm(RETRY);
                return lines;
            }
        };
        let online: HashSet<String> = status
            .peers()
            .filter(|p| p.online)
            .map(|p| p.id.clone())
            .collect();
        let newly: HashSet<String> = {
            let mut before = self.online.lock().unwrap();
            let n = online.difference(&before).cloned().collect();
            *before = online.clone();
            n
        };
        let own = status.own_login();
        let mut got_news = job.browsers;
        let mut retry = false;
        for e in &trusted.entries {
            let Some(peer) = status.peers().find(|p| p.id == e.stable_id) else {
                continue;
            };
            let name = if e.name.is_empty() {
                peer.display_name()
            } else {
                e.name.clone()
            };
            if !peer.online {
                lines.push(format!("{name}: offline"));
                continue;
            }
            let version = self.version.load(Ordering::SeqCst);
            let seen = self.seen.lock().unwrap().get(&e.stable_id).copied();
            let due = job.all
                || job.peers.contains(&e.stable_id)
                || newly.contains(&e.stable_id)
                || seen != Some(version);
            if !due {
                continue;
            }
            match self.exchange(peer, own.as_deref(), &trusted) {
                Ok((changed, n)) => {
                    if changed {
                        self.version.fetch_add(1, Ordering::SeqCst);
                        got_news = true;
                        log(&format!("{name}: took its changes ({n} pinned now)"));
                    }
                    self.seen
                        .lock()
                        .unwrap()
                        .insert(e.stable_id.clone(), self.version.load(Ordering::SeqCst));
                    self.told.lock().unwrap().remove(&e.stable_id);
                    self.note(&e.stable_id, &name, None);
                    lines.push(format!(
                        "{name}: in sync{}",
                        if changed { " (took its changes)" } else { "" }
                    ));
                }
                Err(err) => {
                    let msg = err.to_string();
                    let old = msg.contains("expected hello");
                    let shown = if old {
                        "runs an older NIRULINK without pinned-tab sync".to_string()
                    } else {
                        msg
                    };
                    let first = self
                        .told
                        .lock()
                        .unwrap()
                        .insert(e.stable_id.clone(), shown.clone())
                        .as_ref()
                        != Some(&shown);
                    if first {
                        log(&format!("{name}: {shown}"));
                    }
                    if old {
                        // Nothing to retry until it is updated.
                        self.seen
                            .lock()
                            .unwrap()
                            .insert(e.stable_id.clone(), self.version.load(Ordering::SeqCst));
                    } else {
                        retry = true;
                    }
                    self.note(&e.stable_id, &name, Some(&shown));
                    lines.push(format!("{name}: {shown}"));
                }
            }
        }
        if got_news {
            self.refresh_browsers();
        }
        if retry {
            self.arm(RETRY);
        }
        lines
    }

    fn note(&self, id: &str, name: &str, error: Option<&str>) {
        let mut s = self.state.lock().unwrap();
        let p = s.peers.entry(id.to_string()).or_default();
        p.name = name.to_string();
        match error {
            Some(e) => p.error = e.to_string(),
            None => {
                p.error.clear();
                p.ok_at = pins::now_ms();
            }
        }
        self.save(&s);
    }

    /// Connect to a peer, check it like a handoff does, and swap states.
    /// Returns whether ours changed and how many pages are pinned now.
    fn exchange(
        &self,
        peer: &localapi::PeerStatus,
        own: Option<&str>,
        trusted: &Trusted,
    ) -> Result<(bool, usize)> {
        let addrs = crate::net::peer_addrs(peer, proto::PORT)?;
        let who = localapi::whois(addrs[0])?;
        let p = trust::decide(who.as_ref(), own, trusted).map_err(|r| format!("{r}"))?;
        if p.stable_id != peer.id {
            return Err(format!("its address belongs to {}", p.stable_id).into());
        }
        let mut stream = None;
        for addr in &addrs {
            if let Ok(s) = TcpStream::connect_timeout(addr, Duration::from_secs(2)) {
                stream = Some(s);
                break;
            }
        }
        let mut stream = stream.ok_or("not reachable (nirulink serve is not running there)")?;
        stream.set_read_timeout(Some(PEER_TIMEOUT))?;
        stream.set_write_timeout(Some(PEER_TIMEOUT))?;
        let _ = stream.set_nodelay(true);
        let entries = self.state.lock().unwrap().wire();
        proto::write_frame(
            &mut stream,
            &Message::Pins(Pins {
                v: pp::VERSION,
                host: hostname(),
                entries,
            }),
        )?;
        match proto::read_frame::<_, Message>(&mut stream, pp::MAX_FRAME)? {
            Message::Pins(theirs) => {
                let mut s = self.state.lock().unwrap();
                let m = s.merge(&theirs.entries, pins::now_ms());
                if m.ignored > 0 {
                    log(&format!(
                        "{}: ignored {} entries",
                        peer.display_name(),
                        m.ignored
                    ));
                }
                self.save(&s);
                Ok((m.changed, s.live().len()))
            }
            Message::Error(e) => Err(e.message.into()),
            other => Err(format!("unexpected answer {other:?}").into()),
        }
    }

    /// A peer connected with its state (already checked by `serve`):
    /// merge it and answer with ours.
    pub fn answer(self: &Arc<Self>, stream: &mut TcpStream, peer: &trust::Peer, theirs: Pins) {
        if !Self::enabled() {
            let _ = proto::write_frame(
                stream,
                &Message::error("pins-off", "pinned-tab sync is off on this machine"),
            );
            return;
        }
        let (changed, entries, ignored) = {
            let mut s = self.state.lock().unwrap();
            let m = s.merge(&theirs.entries, pins::now_ms());
            self.save(&s);
            (m.changed, s.wire(), m.ignored)
        };
        let name = Trusted::load()
            .get(&peer.stable_id)
            .map(|e| e.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| {
                let short = peer.name.split('.').next().unwrap_or("");
                (!short.is_empty()).then(|| short.to_string())
            })
            .unwrap_or_else(|| peer.stable_id.clone());
        if ignored > 0 {
            log(&format!("{name}: ignored {ignored} entries"));
        }
        let sent = proto::write_frame(
            stream,
            &Message::Pins(Pins {
                v: pp::VERSION,
                host: hostname(),
                entries,
            }),
        );
        if changed {
            self.version.fetch_add(1, Ordering::SeqCst);
            log(&format!("{name}: took its changes"));
        }
        if sent.is_ok() {
            self.seen
                .lock()
                .unwrap()
                .insert(peer.stable_id.clone(), self.version.load(Ordering::SeqCst));
            self.note(&peer.stable_id, &name, None);
        }
        if changed {
            // The browsers here, and the other peers, hear it.
            self.kick(Job {
                browsers: true,
                ..Default::default()
            });
        }
    }
}

/// Arm timerfd `fd` to fire once after `secs` seconds.
pub fn arm_timer(fd: i32, secs: u64) {
    let spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: secs as libc::time_t,
            tv_nsec: 0,
        },
    };
    // SAFETY: a valid itimerspec for a timerfd of this process.
    unsafe {
        libc::timerfd_settime(fd, 0, &spec, std::ptr::null_mut());
    }
}

/// Seconds on the boot clock (counts sleep) and the monotonic clock (does
/// not): their difference grows by the time the machine slept.
pub fn clocks() -> (u64, u64) {
    let read = |id| {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a live timespec.
        unsafe { libc::clock_gettime(id, &mut ts) };
        ts.tv_sec as u64
    };
    (read(libc::CLOCK_BOOTTIME), read(libc::CLOCK_MONOTONIC))
}

// ------------------------------------------------------------------ the CLI

fn ago(ms: u64) -> String {
    if ms == 0 {
        return "never".into();
    }
    let s = pins::now_ms().saturating_sub(ms) / 1000;
    match s {
        0..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86399 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

fn serve_running() -> bool {
    UnixStream::connect(pp::serve_socket()).is_ok()
}

/// `nirulink pins [status|list|sync|on|off]`.
pub fn command(args: &[String]) -> Result<i32> {
    let usage = "usage: nirulink pins [status|list|sync|on|off]";
    match args.first().map(String::as_str).unwrap_or("status") {
        "status" => status(),
        "list" => {
            let s = State::load(&pins::state_path());
            let live = s.live();
            if live.is_empty() {
                println!("No pinned tabs are synced yet.");
            }
            for (_, e) in live {
                println!("{}", e.url);
                let by = if e.host.is_empty() {
                    String::new()
                } else {
                    format!(" by {}", e.host)
                };
                println!("    pinned{by}, {}", ago(e.at.t));
            }
            Ok(0)
        }
        "sync" => {
            if !Sync::enabled() {
                eprintln!("nirulink: pinned-tab sync is off; turn it on with: nirulink pins on");
                return Ok(1);
            }
            let mut s = UnixStream::connect(pp::serve_socket()).map_err(|_| {
                "nirulink serve is not running in this session (NIRUX starts it with the session)"
            })?;
            s.set_read_timeout(Some(Duration::from_secs(90)))?;
            s.set_write_timeout(Some(Duration::from_secs(2)))?;
            proto::write_frame(&mut s, &Local::Sync)?;
            let reply: SyncReply = proto::read_frame(&mut s, 1 << 20)?;
            for l in &reply.lines {
                println!("{l}");
            }
            if !reply.ok {
                eprintln!("nirulink: {}", reply.error);
                return Ok(1);
            }
            if reply.lines.is_empty() {
                println!("No paired machine to sync with.");
            }
            Ok(0)
        }
        "on" | "off" => {
            let on = args[0] == "on";
            let dir = trust::config_dir();
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dir)?;
            }
            let path = dir.join("config");
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let new = pins::with_enabled(&text, on);
            if new != text {
                let tmp = dir.join(".config.new");
                std::fs::write(&tmp, &new)?;
                std::fs::rename(&tmp, &path)?;
            }
            trust::notify_serve();
            println!(
                "Pinned-tab sync is {} (pinned_tabs = {} in {}).",
                if on { "on" } else { "off" },
                if on { "on" } else { "off" },
                path.display()
            );
            Ok(0)
        }
        "-h" | "--help" | "help" => {
            println!("{usage}");
            Ok(0)
        }
        _ => {
            eprintln!("{usage}");
            Ok(1)
        }
    }
}

fn status() -> Result<i32> {
    let on = Sync::enabled();
    let s = State::load(&pins::state_path());
    println!(
        "Pinned-tab sync: {}{}",
        if on { "on" } else { "off" },
        if serve_running() {
            ""
        } else {
            " (nirulink serve is not running in this session)"
        }
    );
    println!(
        "Pinned pages: {} ({} recently unpinned remembered)",
        s.live().len(),
        s.tombstones()
    );
    let trusted = Trusted::load();
    if trusted.is_empty() {
        println!("No paired machines. Pair one with: nirulink trust HOST (on both machines)");
    }
    let status = localapi::status().ok();
    for e in &trusted.entries {
        let peer = status
            .as_ref()
            .and_then(|st| st.peers().find(|p| p.id == e.stable_id));
        let name = peer
            .map(|p| p.display_name())
            .unwrap_or_else(|| e.name.clone());
        let state = match peer {
            Some(p) if p.online => "online",
            Some(_) => "offline",
            None => "unknown",
        };
        let seen = s.peers.get(&e.stable_id).cloned().unwrap_or_default();
        let last = if seen.error.is_empty() {
            format!("last synced {}", ago(seen.ok_at))
        } else {
            format!("last synced {}; then: {}", ago(seen.ok_at), seen.error)
        };
        println!("  {name:<20} {state:<8} {last}");
    }
    let browsers = pb::sockets()
        .into_iter()
        .filter(|(_, p)| UnixStream::connect(p).is_ok())
        .count();
    println!("Browsers with the NIRULINK extension here: {browsers}");
    Ok(0)
}
