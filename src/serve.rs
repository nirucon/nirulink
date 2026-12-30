//! `nirulink serve`: the session service, one per X session.
//!
//! One thread blocks in `poll(2)` without a timeout over the listeners, the
//! X connection (to leave with the session), an inotify watch on the config
//! directory (pairing changes) and a timerfd (retrying the bind while
//! Tailscale is not up). Idle, it wakes up never. Each accepted connection
//! gets one short-lived worker thread; at most two run at a time.
//!
//! Nothing listens until at least one peer is paired, and then only on this
//! machine's Tailscale addresses. Every connection is checked with `whois`
//! before a byte of the session leaves (see `trust::decide`).
//!
//! The pinned-tab sync (`pinsync`) adds a local socket for the browser
//! hosts and a second timer, which runs every five minutes while a peer is
//! paired and the sync is on (on the boot clock, so it fires at once after
//! the machine wakes).
//!
//! Continue (`cont`) adds an alarm on the X server's idle counter while a
//! peer is paired and `continue` is on: it fires when input stops for 30 s
//! and at the next input, and nothing in between (see `activity`).
//!
//! A peer of this machine's own Tailscale user on an untagged node that is
//! not paired may send one small frame, which must be a fleet pairing
//! request (`fleet`); with `fleet = off` nothing is read from it.

use crate::activity::Activity;
use crate::files;
use crate::index::Index;
use crate::pinsync::{self, Sync};
use crate::trust::{self, Trusted};
use crate::wm::Wm;
use crate::Result;
use crate::{apps, clipboard, localapi};
use nirulink_proto::pins as pp;
use nirulink_proto::presence as pr;
use nirulink_proto::{self as proto, contract, Message, Snapshot, SourceInfo};
use std::collections::HashSet;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;

const MAX_WORKERS: usize = 2;
/// How long a peer may take to say HELLO, and to read the snapshot.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the target may take to restore before it reports DONE.
const DONE_TIMEOUT: Duration = Duration::from_secs(90);
/// The largest GET (a list of paths) the source reads.
const MAX_GET: usize = 1 << 20;

fn log(msg: &str) {
    eprintln!("nirulink: {msg}");
}

/// The bind retry: 5 s at first, doubling to at most 5 minutes.
fn next_retry(current: u64) -> u64 {
    if current == 0 {
        5
    } else {
        (current * 2).min(300)
    }
}

struct Timer(i32);

impl Timer {
    fn new() -> Result<Self> {
        Self::on(libc::CLOCK_MONOTONIC)
    }

    fn on(clock: libc::clockid_t) -> Result<Self> {
        // SAFETY: plain syscall; the descriptor is owned by Timer.
        let fd = unsafe { libc::timerfd_create(clock, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(fd))
    }

    /// Fire once after `secs` seconds; 0 disarms.
    fn arm(&self, secs: u64) {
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
        // SAFETY: valid itimerspec, our own descriptor.
        unsafe {
            libc::timerfd_settime(self.0, 0, &spec, std::ptr::null_mut());
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 8];
        // SAFETY: reading 8 bytes into a live buffer.
        unsafe {
            libc::read(self.0, buf.as_mut_ptr().cast(), buf.len());
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: our own descriptor.
        unsafe {
            libc::close(self.0);
        }
    }
}

/// SIGHUP through a signalfd: `nirulink trust` changed the pairing.
struct Hup(i32);

impl Hup {
    /// Block SIGHUP (before any thread exists, so every thread has it
    /// blocked) and read it from a descriptor instead.
    fn new() -> Result<Self> {
        // SAFETY: plain signal-mask and signalfd syscalls on a local set.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGHUP);
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                return Err("cannot block SIGHUP".into());
            }
            let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(Self(fd))
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 128];
        // SAFETY: reading whole signalfd_siginfo records into a live buffer.
        while unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

impl Drop for Hup {
    fn drop(&mut self) {
        // SAFETY: our own descriptor.
        unsafe {
            libc::close(self.0);
        }
    }
}

/// inotify on the config directory: the trusted file appearing, changing or
/// going away.
struct Watch(i32);

impl Watch {
    fn new(dir: &std::path::Path) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        // SAFETY: plain syscalls on a descriptor Watch owns.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dir.as_os_str()))?;
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_DELETE | libc::IN_MOVED_FROM;
        if unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) } < 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(e.into());
        }
        Ok(Self(fd))
    }

    fn drain(&self) {
        let mut buf = [0u8; 4096];
        // SAFETY: reading into a live buffer until it is empty.
        while unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: our own descriptor.
        unsafe {
            libc::close(self.0);
        }
    }
}

/// Bind every Tailscale address of this machine.
fn bind() -> Result<Vec<TcpListener>> {
    let status = if std::env::var_os("NIRULINK_TEST_BIND").is_some() {
        localapi::Status::default()
    } else {
        localapi::status()?
    };
    let addrs = crate::net::listen_addrs(&status, proto::PORT)?;
    let mut listeners = Vec::new();
    for addr in addrs {
        // Belt and braces: whatever the source of the list, never an
        // address outside Tailscale or loopback (tests).
        if !(crate::net::is_tailscale(addr.ip()) || addr.ip().is_loopback()) {
            return Err(format!("refusing to listen on {addr}").into());
        }
        let l = TcpListener::bind(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
        l.set_nonblocking(true)?;
        listeners.push(l);
    }
    Ok(listeners)
}

pub fn run(args: &[String]) -> Result<i32> {
    if !args.is_empty() {
        return Err("usage: nirulink serve".into());
    }
    // One malloc arena for every thread: a handoff's short-lived threads
    // would otherwise each keep one, and serve idles under 3 MB.
    #[cfg(target_env = "gnu")]
    // SAFETY: plain call before any thread exists.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
    // First of all, so a SIGHUP from `nirulink trust` can never end us.
    let hup = Hup::new()?;
    // glibc: one heap for all threads, so what a handoff's threads freed
    // can be given back (see release_memory). musl needs nothing.
    #[cfg(target_env = "gnu")]
    // SAFETY: plain allocator setting, before any thread exists.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
    // The session's X connection: when it closes, the session is over.
    let (x, screen) = x11rb::connect(None).map_err(|e| format!("no X display ({e})"))?;
    let x_fd = x.stream().as_raw_fd();
    let root = x.setup().roots[screen].root;
    // Continue: the user coming back, and what to offer then.
    let cont = crate::cont::Continue::new();
    let mut activity: Option<Activity> = None;
    let mut activity_failed = false;
    // Pairing changes arrive as SIGHUP from `nirulink trust`, and through
    // inotify for hand edits. A user whose inotify instances are used up
    // (128 by default, and desktops use many) still gets a working serve:
    // SIGHUP alone is enough, and every connection reads the file again.
    let watch = match Watch::new(&trust::config_dir()) {
        Ok(w) => Some(w),
        Err(e) => {
            log(&format!(
                "cannot watch {} ({e}); pairing changes arrive from `nirulink trust` only",
                trust::config_dir().display()
            ));
            None
        }
    };
    let timer = Timer::new()?;
    let workers = Arc::new(AtomicUsize::new(0));
    // Pinned tabs: the local socket for the browser hosts, and the check
    // for peers that came online (boot clock: it counts sleep).
    let pins = Sync::open();
    let pins_socket = Sync::listen();
    let pins_timer = Timer::on(libc::CLOCK_BOOTTIME)?;
    pins.set_timer(pins_timer.0);
    let mut pins_armed = false;
    let gap = |c: (u64, u64)| c.0.saturating_sub(c.1);
    let mut slept = gap(pinsync::clocks());
    pins.start();
    let mut listeners: Vec<TcpListener> = Vec::new();
    // Seconds of the current bind backoff; 0 when not backing off.
    let mut retry = 0u64;
    // A bind attempt is due: at start, after a pairing change, or when the
    // backoff timer fired.
    let mut due = true;
    let mut wanted_before = None;

    loop {
        let wanted = !Trusted::load().is_empty();
        if wanted_before != Some(wanted) {
            if !wanted {
                log("no paired peer: not listening (pair one with `nirulink trust HOST`)");
            }
            wanted_before = Some(wanted);
        }
        if !wanted {
            if !listeners.is_empty() {
                listeners.clear();
                log("the last paired peer was removed: stopped listening");
            }
            retry = 0;
            timer.arm(0);
        } else if listeners.is_empty() && due {
            match bind() {
                Ok(l) => {
                    let addrs: Vec<String> = l
                        .iter()
                        .filter_map(|l| l.local_addr().ok())
                        .map(|a| a.to_string())
                        .collect();
                    log(&format!("listening on {}", addrs.join(", ")));
                    listeners = l;
                    retry = 0;
                    timer.arm(0);
                }
                Err(e) => {
                    retry = next_retry(retry);
                    log(&format!("{e}; trying again in {retry} s"));
                    timer.arm(retry);
                }
            }
        }
        due = false;
        let cont_on = wanted && crate::cont::Config::load().on;
        if cont_on && activity.is_none() && !activity_failed {
            match Activity::new(&x, root) {
                Ok(a) => activity = Some(a),
                Err(e) => {
                    activity_failed = true;
                    log(&format!("continue: cannot watch for the user ({e})"));
                }
            }
        } else if !cont_on {
            if let Some(a) = activity.take() {
                a.stop(&x);
            }
        }
        let pins_on = wanted && Sync::enabled();
        if pins_on != pins_armed {
            pins_timer.arm(if pins_on { pinsync::TICK } else { 0 });
            pins_armed = pins_on;
        }

        let mut fds: Vec<libc::pollfd> = listeners
            .iter()
            .map(|l| libc::pollfd {
                fd: l.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let fixed = fds.len();
        // A missing watch is a descriptor poll() ignores (-1).
        for fd in [
            x_fd,
            watch.as_ref().map_or(-1, |w| w.0),
            timer.0,
            hup.0,
            pins_socket.as_ref().map_or(-1, |l| l.as_raw_fd()),
            pins_timer.0,
        ] {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // SAFETY: a live array of pollfd; no timeout: idle costs nothing.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if fds[fixed].revents != 0 {
            // We ask for no events (only MappingNotify comes unasked):
            // readable almost always means the server went away.
            loop {
                match x.poll_for_event() {
                    Ok(Some(ev)) => {
                        if let Some(away) = activity.as_mut().and_then(|a| a.handle(&x, &ev)) {
                            cont.back(away);
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        log("the X session ended");
                        return Ok(0);
                    }
                }
            }
        }
        if fds[fixed + 1].revents != 0 {
            if let Some(w) = &watch {
                w.drain();
            }
            // A new pairing is worth an immediate bind attempt.
            due = true;
            pins.changed_config();
        }
        if fds[fixed + 2].revents != 0 {
            timer.drain();
            due = true;
        }
        if fds[fixed + 3].revents != 0 {
            hup.drain();
            due = true;
            pins.changed_config();
        }
        if fds[fixed + 4].revents != 0 {
            if let Some(l) = &pins_socket {
                pins.accept(l);
            }
        }
        if fds[fixed + 5].revents != 0 {
            pins_timer.drain();
            let now = gap(pinsync::clocks());
            let resumed = now > slept + 30;
            slept = now;
            pins.tick(resumed);
            if pins_armed {
                pins_timer.arm(pinsync::TICK);
            }
        }
        for (i, l) in listeners.iter().enumerate() {
            if fds[i].revents == 0 {
                continue;
            }
            while let Ok((stream, peer)) = l.accept() {
                let _ = stream.set_nonblocking(false);
                if workers.load(Ordering::SeqCst) >= MAX_WORKERS {
                    let mut stream = stream;
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                    let _ = proto::write_frame(
                        &mut stream,
                        &Message::error("busy", "another handoff is running"),
                    );
                    continue;
                }
                workers.fetch_add(1, Ordering::SeqCst);
                let count = Arc::clone(&workers);
                let pins = Arc::clone(&pins);
                let spawned = std::thread::Builder::new()
                    .name("nirulink-handoff".into())
                    .stack_size(256 << 10)
                    .spawn(move || {
                        if let Err(e) = serve_one(stream, peer, &pins) {
                            log(&format!("{peer}: {e}"));
                        }
                        release_memory();
                        count.fetch_sub(1, Ordering::SeqCst);
                    });
                if spawned.is_err() {
                    workers.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
    }
}

/// Tests only: extra snapshot paths, one `~/…` per line, from the file
/// named by `NIRULINK_TEST_PATHS`, read for each connection. Honoured only
/// with the loopback test bind, like the other overrides; the paths go
/// through the same checks as an app's.
fn test_paths() -> Vec<proto::PathEntry> {
    if std::env::var_os("NIRULINK_TEST_BIND").is_none() {
        return Vec::new();
    }
    let Some(file) = std::env::var_os("NIRULINK_TEST_PATHS") else {
        return Vec::new();
    };
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| proto::PathEntry {
            path: l.to_string(),
            ..Default::default()
        })
        .collect()
}

/// Give the memory of a finished handoff (zstd contexts, the index, the
/// sender threads' heaps) back to the system, so an idle serve stays small.
/// musl does this by itself; glibc keeps freed arenas until asked.
pub(crate) fn release_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: plain allocator call, safe from any thread.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

/// Does the target want `layer` (`"browser"`, …)? An older target asks
/// for the layout only and gets only that.
fn wants(hello: &proto::Hello, layer: &str) -> bool {
    hello.want.iter().any(|w| w == layer || w == "apps")
        && proto::wanted(layer, &hello.only, &hello.except)
}

/// One connection: identity, then HELLO, SNAPSHOT, DONE; or the pinned-tab
/// exchange.
fn serve_one(mut stream: TcpStream, peer: SocketAddr, pins: &Arc<Sync>) -> Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let _ = stream.set_nodelay(true);

    // Identity first: nothing is read from an unknown peer.
    let own = localapi::status()?.own_login();
    let who = localapi::whois(peer)?;
    let accepted = trust::decide(who.as_ref(), own.as_deref(), &Trusted::load());
    let peer_id = match accepted {
        Ok(p) => p,
        // This user's own untagged node, not paired: it may ask for fleet
        // pairing, in one small frame, and nothing else.
        Err(trust::Reject::NotTrusted(_)) if crate::fleet::enabled() => {
            let node = who.as_ref().and_then(|w| w.node.clone());
            match (
                node,
                proto::read_frame::<_, Message>(&mut stream, pr::MAX_REQUEST),
            ) {
                (Some(node), Ok(Message::Fleet(f))) => {
                    crate::fleet::answer(&mut stream, &node, &f, false);
                }
                _ => {
                    log(&format!("refused {peer}: not paired"));
                    let _ = proto::write_frame(
                        &mut stream,
                        &Message::error("not-trusted", "this machine does not trust you"),
                    );
                }
            }
            return Ok(());
        }
        Err(reason) => {
            log(&format!("refused {peer}: {reason}"));
            let _ = proto::write_frame(
                &mut stream,
                &Message::error("not-trusted", "this machine does not trust you"),
            );
            return Ok(());
        }
    };
    let who_name = if peer_id.name.is_empty() {
        peer_id.stable_id.clone()
    } else {
        format!("{} ({})", peer_id.name, peer_id.stable_id)
    };

    // A trusted peer only: a pinned-tab state may be larger than a HELLO.
    let hello = match proto::read_frame::<_, Message>(&mut stream, pp::MAX_FRAME)? {
        Message::Hello(h) => h,
        Message::Pins(theirs) => {
            pins.answer(&mut stream, &peer_id, theirs);
            return Ok(());
        }
        Message::Fleet(f) => {
            if let Some(node) = who.as_ref().and_then(|w| w.node.as_ref()) {
                crate::fleet::answer(&mut stream, node, &f, true);
            }
            return Ok(());
        }
        Message::Ask(a) => {
            crate::cont::answer_ask(&mut stream, &a);
            return Ok(());
        }
        Message::Take(t) => {
            let (snapshot, found) = match crate::cont::answer_take(&t) {
                Ok(x) => x,
                Err(e) => {
                    let _ = proto::write_frame(
                        &mut stream,
                        &Message::error("continue-off", e.to_string()),
                    );
                    return Ok(());
                }
            };
            let offered = snapshot.paths.clone();
            let n = snapshot.apps.len();
            proto::write_frame(&mut stream, &Message::Snapshot(snapshot))?;
            log(&format!(
                "continue: sent {n} app state(s) and {} file name(s) to {who_name}",
                offered.len()
            ));
            return finish(
                stream,
                "continue",
                &who_name,
                &peer_id,
                &found,
                &offered,
                &files::home(),
                true,
            );
        }
        other => {
            let _ = proto::write_frame(
                &mut stream,
                &Message::error("bad-request", "expected hello"),
            );
            return Err(format!("expected hello, got {other:?}").into());
        }
    };
    let want = |layer: &str| hello.want.iter().any(|w| w == layer);
    let deadline = Instant::now() + contract::DUMP_DEADLINE;
    let mut layout = match Wm::connect().and_then(|wm| wm.dump()) {
        Ok(l) => l,
        Err(e) => {
            let _ = proto::write_frame(&mut stream, &Message::error("no-session", e.to_string()));
            return Err(e);
        }
    };
    // The app layer: every contract app behind a window, asked in
    // parallel; the clipboard is read on this thread meanwhile.
    let found: Vec<apps::Found> = if want("apps") {
        let pids: HashSet<u32> = layout.windows.iter().filter_map(|w| w.pid).collect();
        apps::find_with(&contract::socket_dir(), &pids, apps::parent)
            .into_iter()
            .filter(|f| {
                let c = proto::category(&f.exe);
                c == "other" || proto::wanted(c, &hello.only, &hello.except)
            })
            .collect()
    } else {
        Vec::new()
    };
    let read_clip = want("clipboard") && proto::wanted("clipboard", &hello.only, &hello.except);
    // Meanwhile on this thread: browsers with the NIRULINK extension (asked
    // even when the target does not want them: their answer is what blanks
    // the titles of private windows in the layout), then the clipboard.
    let (dumps, (browsers, clip)) = apps::dump_all_with(&found, deadline, || {
        let browsers = crate::browser::dump_all(&mut layout);
        if !read_clip {
            return (browsers, None);
        }
        let filter = clipboard::Filter::load(&trust::config_dir());
        (browsers, clipboard::read(&filter, deadline).ok().flatten())
    });
    let dumps: Vec<_> = dumps
        .into_iter()
        .filter(|(_, d)| {
            let c = proto::category(&d.app);
            c == "other" || proto::wanted(c, &hello.only, &hello.except)
        })
        .collect();
    let mut app_states = apps::states(&dumps, &layout);
    let browser_apps = if wants(&hello, "browser") {
        browsers
    } else {
        Vec::new()
    };
    let tabs: usize = browser_apps
        .iter()
        .filter_map(|a| a["windows"].as_array())
        .flatten()
        .filter_map(|w| w["state"]["tabs"].as_array().map(Vec::len))
        .sum();
    app_states.extend(browser_apps);
    let windows = layout.windows.len();
    let wm_name = layout.wm.clone();
    // The files the app layer names: only regular files under ~, each with
    // its real size and sha256 (the index is loaded only here, and keeps
    // the hashes of unchanged files). Only a target that asks for files may
    // fetch them.
    let home = files::home();
    let mut paths = apps::checked_paths(&dumps, &home);
    paths.extend(test_paths());
    if !paths.is_empty() {
        let mut index = Index::open();
        for (path, why) in files::complete_paths(&home, &mut paths, &mut index) {
            log(&format!("not offering {path}: {why}"));
        }
        let _ = index.save();
    }
    let serve_files = want("files");
    let offered = if serve_files {
        paths.clone()
    } else {
        Vec::new()
    };
    let snapshot = Snapshot {
        v: proto::VERSION,
        source: SourceInfo {
            host: hostname(),
            wm: wm_name,
            nirulink: env!("CARGO_PKG_VERSION").into(),
            locked: false,
        },
        layout,
        apps: app_states,
        paths,
        clipboard: clip.clone().map(Box::new),
        files: if serve_files { proto::FILES_VERSION } else { 0 },
    };
    proto::write_frame(&mut stream, &Message::Snapshot(snapshot))?;
    let clip_note = match &clip {
        Some(c) if !c.withheld.is_empty() => format!(", clipboard held back: {}", c.withheld),
        Some(c) if c.image.is_some() => ", the clipboard picture".into(),
        Some(_) => ", the clipboard text".into(),
        None => String::new(),
    };
    log(&format!(
        "sent the session ({windows} window(s), {} app state(s) of {} app(s){}{clip_note}, protocol {}) to {who_name}",
        dumps.iter().map(|(_, d)| d.windows.len()).sum::<usize>(),
        found.len(),
        if tabs > 0 {
            format!(", {tabs} browser tab(s)")
        } else {
            String::new()
        },
        hello.v.min(proto::VERSION)
    ));

    finish(
        stream,
        "handoff",
        &who_name,
        &peer_id,
        &found,
        &offered,
        &home,
        serve_files,
    )
}

/// After the snapshot: at most one GET (files), then DONE, and the apps
/// whose state the target took hear it.
#[allow(clippy::too_many_arguments)]
fn finish(
    mut stream: TcpStream,
    what: &str,
    who_name: &str,
    peer_id: &trust::Peer,
    found: &[apps::Found],
    offered: &[proto::PathEntry],
    home: &std::path::Path,
    serve_files: bool,
) -> Result<()> {
    stream.set_read_timeout(Some(DONE_TIMEOUT))?;
    let mut get_served = false;
    loop {
        match proto::read_frame::<_, Message>(&mut stream, MAX_GET) {
            Ok(Message::Get(get)) if serve_files && !get_served => {
                get_served = true;
                let t = std::time::Instant::now();
                match files::serve_get(&stream, &get, offered, home) {
                    Ok(st) => log(&format!(
                        "sent {} file(s) to {who_name} ({} bytes, {} on the wire, {} refused) in {} ms",
                        st.sent,
                        st.bytes,
                        st.wire,
                        st.refused,
                        t.elapsed().as_millis()
                    )),
                    Err(e) => {
                        log(&format!("sending files to {who_name} failed: {e}"));
                        return Ok(());
                    }
                }
            }
            Ok(Message::Done(done)) => {
                // Source side-effects: the apps whose state the target took
                // hear it; media pauses unless the user said --keep. Nothing
                // is ever closed here.
                let told = apps::done(found, &done.restored_apps, &peer_id.name, !done.keep);
                let fetched = done
                    .files
                    .iter()
                    .filter(|f| f.status == "fetched" || f.status == "conflict")
                    .count();
                log(&format!(
                    "{what} to {who_name} done: {} restored, {} skipped{}{}",
                    done.restored.len(),
                    done.skipped.len(),
                    if done.files.is_empty() {
                        String::new()
                    } else {
                        format!(", {fetched} of {} file(s) fetched", done.files.len())
                    },
                    match (told, done.keep) {
                        (0, _) => String::new(),
                        (n, true) => format!("; {n} app(s) told (kept as they were)"),
                        (n, false) => format!("; {n} app(s) told to pause"),
                    }
                ));
                break;
            }
            Ok(_) | Err(_) => {
                log(&format!("{who_name} did not report the end of the handoff"));
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn layers_are_sent_only_when_wanted() {
        let hello = |want: &[&str], only: &[&str], except: &[&str]| super::proto::Hello {
            want: want.iter().map(|s| s.to_string()).collect(),
            only: only.iter().map(|s| s.to_string()).collect(),
            except: except.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert!(!super::wants(&hello(&["layout"], &[], &[]), "browser"));
        assert!(super::wants(
            &hello(&["layout", "browser"], &[], &[]),
            "browser"
        ));
        assert!(super::wants(
            &hello(&["layout", "apps"], &[], &[]),
            "browser"
        ));
        assert!(!super::wants(
            &hello(&["apps"], &[], &["browser"]),
            "browser"
        ));
        assert!(!super::wants(&hello(&["apps"], &["music"], &[]), "browser"));
        assert!(super::wants(
            &hello(&["apps"], &["browser"], &[]),
            "browser"
        ));
    }

    #[test]
    fn the_bind_retry_backs_off_to_five_minutes() {
        let mut r = 0;
        let mut seen = Vec::new();
        for _ in 0..9 {
            r = super::next_retry(r);
            seen.push(r);
        }
        assert_eq!(seen, vec![5, 10, 20, 40, 80, 160, 300, 300, 300]);
    }
}
