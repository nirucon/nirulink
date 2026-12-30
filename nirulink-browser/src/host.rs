//! The native-messaging host: started by the browser when the NIRULINK
//! extension connects, it lives exactly as long as that connection.
//!
//! One thread blocks in `poll(2)` without a timeout over standard input (the
//! extension), the listening socket, its clients and a signalfd. Idle, it
//! never wakes up. A request from `nirulink` (dump or restore) is passed to
//! the extension with an id; the extension's answer goes back to the client
//! that asked, cleaned by [`browser::sanitize`] on the way.
//!
//! Pinned tabs: the extension's reports (a notice, no id) are passed on to
//! `nirulink serve`'s local socket, without waiting for an answer; `serve`
//! answers with a `pins.apply` request on this host's socket, like any
//! other client.

use nirulink_proto::browser::{
    self, BrowserApp, BrowserWindow, Request, RestoreReply, WindowEntry, EXTENSION_ID,
};
use nirulink_proto::pins::{self, Apply, Local, PinsReply, Report};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The largest message taken from the extension. Its dumps are sanitized
/// and fitted to the contract's 1 MiB afterwards.
const MAX_FROM_BROWSER: usize = 8 << 20;
/// The browser refuses messages from a host above 1 MB.
const MAX_TO_BROWSER: usize = 1024 * 1024;
/// Clients waiting for a request or an answer, at most.
const MAX_CLIENTS: usize = 8;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

fn log(msg: &str) {
    // The browser passes the host's standard error to its own.
    eprintln!("nirulink-browser: {msg}");
}

/// Read one native message: a `u32` length in native byte order, then that
/// many bytes of JSON. `None` at a clean end of input.
pub fn read_native<R: Read>(r: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("message of {len} bytes from the browser is over {max}"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some(body))
}

/// Write one native message.
pub fn write_native<W: Write, T: Serialize>(w: &mut W, value: &T) -> io::Result<()> {
    let body =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_TO_BROWSER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message for the browser is over 1 MB",
        ));
    }
    w.write_all(&(body.len() as u32).to_ne_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

/// What the extension sends: answers carry the request's `id`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FromExtension {
    pub op: String,
    pub id: u64,
    pub ok: bool,
    pub error: String,
    pub windows: Vec<BrowserWindow>,
    pub opened: u32,
    pub tabs: u32,
    pub closed: u32,
    pub version: String,
    /// With `op: "pins"`: the pinned tabs.
    pub report: Option<Report>,
}

/// What the host asks the extension.
#[derive(Debug, Serialize)]
pub struct ToExtension<'a> {
    pub id: u64,
    pub op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<&'a [BrowserWindow]>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub adopt_first: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apply: Option<&'a Apply>,
}

/// Pass a report on to `serve` (which answers through this host's socket
/// later). Nothing happens when `serve` does not run.
pub fn forward_report(pid: u32, report: Report) {
    let Ok(mut s) = UnixStream::connect(pins::serve_socket()) else {
        return;
    };
    let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
    if let Err(e) = nirulink_proto::write_frame(&mut s, &Local::Report { pid, report }) {
        log(&format!("pinned tabs to nirulink serve: {e}"));
    }
}

/// The dump answer built from the extension's windows.
pub fn dump_reply(browser: &str, pid: u32, msg: FromExtension) -> BrowserApp {
    let mut windows = msg.windows;
    browser::sanitize(&mut windows);
    // Room for the envelope around the windows.
    browser::fit(&mut windows, browser::MAX_STATE - 4096);
    BrowserApp {
        app: "browser".into(),
        v: browser::VERSION,
        browser: browser.into(),
        pid,
        windows: windows
            .into_iter()
            .map(|state| WindowEntry { wid: None, state })
            .collect(),
        error: (!msg.ok).then(|| {
            if msg.error.is_empty() {
                "the browser did not answer".into()
            } else {
                msg.error
            }
        }),
    }
}

/// The browser's name from its executable, e.g. `helium`.
fn browser_name(pid: u32) -> String {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "browser".into())
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// The listening socket; it is removed when the host ends, unless another
/// host has taken the path over meanwhile.
pub struct Socket {
    pub path: PathBuf,
    ino: u64,
    pub listener: UnixListener,
}

impl Drop for Socket {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.ino() == self.ino) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Make sure `dir` is ours and private: a real directory, owned by us,
/// with no access for group or others.
pub fn private_dir(dir: &Path) -> Result<(), String> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
    }
    let m = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    if !m.is_dir() || m.uid() != uid || m.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} is not a private directory of this user; not listening",
            dir.display()
        ));
    }
    Ok(())
}

/// Listen on `$XDG_RUNTIME_DIR/nirulink-browser/<pid>.sock`.
pub fn open_socket(pid: u32) -> Result<Socket, String> {
    let dir = browser::socket_dir().ok_or("XDG_RUNTIME_DIR is not set; not listening")?;
    private_dir(&dir)?;
    // Sockets of browsers that are gone.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".sock")) else {
                continue;
            };
            if stem.parse::<u32>().is_ok_and(|p| !pid_alive(p)) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let path = dir.join(format!("{pid}.sock"));
    // A host of the same browser that is ending (the extension reconnected):
    // the newest one serves.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let ino = std::fs::symlink_metadata(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .ino();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Socket {
        path,
        ino,
        listener,
    })
}

/// The uid on the other end of a Unix socket.
fn peer_uid(s: &UnixStream) -> Option<u32> {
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

/// SIGTERM, SIGINT and SIGHUP through a signalfd, so the socket is removed
/// whichever way the host is ended.
struct Signals(i32);

impl Signals {
    fn new() -> io::Result<Self> {
        // SAFETY: signal-mask and signalfd syscalls on a local set; the host
        // has one thread.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut set, s);
            }
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(fd))
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        // SAFETY: our own descriptor.
        unsafe { libc::close(self.0) };
    }
}

enum Waiting {
    Dump,
    Restore,
    Pins,
}

/// Run as the browser's host. `origin` is the first argument the browser
/// gives, `chrome-extension://ID/`.
pub fn run(origin: &str) -> i32 {
    if origin != format!("chrome-extension://{EXTENSION_ID}/") {
        log(&format!("refusing {origin}: not the NIRULINK extension"));
        return 1;
    }
    let signals = match Signals::new() {
        Ok(s) => s,
        Err(e) => {
            log(&format!("signals: {e}"));
            return 1;
        }
    };
    // SAFETY: getppid cannot fail. The browser starts its hosts itself.
    let browser_pid = unsafe { libc::getppid() } as u32;
    let name = browser_name(browser_pid);
    let socket = match open_socket(browser_pid) {
        Ok(s) => s,
        Err(e) => {
            log(&e);
            return 1;
        }
    };
    // Unbuffered: a buffered reader could hold a second message that
    // poll() then never reports.
    // SAFETY: descriptor 0 stays open for the life of the process and is
    // never closed through this File.
    let mut stdin = std::mem::ManuallyDrop::new(unsafe {
        <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(0)
    });
    let mut stdout = io::stdout().lock();
    // Clients that have connected but not yet sent their request.
    let mut fresh: Vec<UnixStream> = Vec::new();
    // Requests passed to the extension: (id, what, client).
    let mut waiting: Vec<(u64, Waiting, UnixStream)> = Vec::new();
    let mut next_id = 1u64;

    loop {
        let mut fds = vec![
            libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: socket.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signals.0,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        fds.extend(fresh.iter().map(|s| libc::pollfd {
            fd: s.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        // SAFETY: a live pollfd array; no timeout, so idle costs nothing.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return 1;
        }
        if fds[2].revents != 0 {
            return 0;
        }
        if fds[0].revents != 0 {
            let body = match read_native(&mut *stdin, MAX_FROM_BROWSER) {
                Ok(Some(b)) => b,
                // The browser closed the connection: the host's life is over.
                Ok(None) => return 0,
                Err(e) => {
                    log(&format!("from the browser: {e}"));
                    return 1;
                }
            };
            let Ok(msg) = serde_json::from_slice::<FromExtension>(&body) else {
                log("a message from the browser that is not JSON");
                continue;
            };
            if msg.id == 0 {
                // Hello and other notices; a pinned-tab report goes on.
                if msg.op == "pins" {
                    if let Some(r) = msg.report {
                        forward_report(browser_pid, r);
                    }
                }
                continue;
            }
            let Some(i) = waiting.iter().position(|w| w.0 == msg.id) else {
                continue;
            };
            let (_, what, mut client) = waiting.remove(i);
            let _ = client.set_write_timeout(Some(CLIENT_TIMEOUT));
            let sent = match what {
                Waiting::Dump => {
                    nirulink_proto::write_frame(&mut client, &dump_reply(&name, browser_pid, msg))
                }
                Waiting::Restore => nirulink_proto::write_frame(
                    &mut client,
                    &RestoreReply {
                        ok: msg.ok,
                        opened: msg.opened,
                        tabs: msg.tabs,
                        error: msg.error,
                    },
                ),
                Waiting::Pins => nirulink_proto::write_frame(
                    &mut client,
                    &PinsReply {
                        ok: msg.ok,
                        opened: msg.opened,
                        closed: msg.closed,
                        error: msg.error,
                    },
                ),
            };
            if let Err(e) = sent {
                log(&format!("answer to a client: {e}"));
            }
        }
        // Requests from clients (the descriptors after the fixed three).
        let ready: Vec<usize> = (0..fresh.len())
            .filter(|i| fds[3 + i].revents != 0)
            .collect();
        for i in ready.into_iter().rev() {
            let mut client = fresh.remove(i);
            let req = match nirulink_proto::read_frame::<_, Request>(
                &mut client,
                browser::MAX_STATE + (64 << 10),
            ) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let id = next_id;
            next_id += 1;
            let (what, sent) = match req {
                Request::Dump { .. } => (
                    Waiting::Dump,
                    write_native(
                        &mut stdout,
                        &ToExtension {
                            id,
                            op: "dump",
                            windows: None,
                            adopt_first: false,
                            apply: None,
                        },
                    ),
                ),
                Request::Restore { mut state, .. } => {
                    browser::sanitize(&mut state.windows);
                    browser::fit(&mut state.windows, browser::MAX_STATE);
                    (
                        Waiting::Restore,
                        write_native(
                            &mut stdout,
                            &ToExtension {
                                id,
                                op: "restore",
                                windows: Some(&state.windows),
                                adopt_first: state.adopt_first,
                                apply: None,
                            },
                        ),
                    )
                }
                Request::PinsApply { apply } => (
                    Waiting::Pins,
                    write_native(
                        &mut stdout,
                        &ToExtension {
                            id,
                            op: "pins_apply",
                            windows: None,
                            adopt_first: false,
                            apply: Some(&apply),
                        },
                    ),
                ),
                Request::PinsRefresh => (
                    Waiting::Pins,
                    write_native(
                        &mut stdout,
                        &ToExtension {
                            id,
                            op: "pins_report",
                            windows: None,
                            adopt_first: false,
                            apply: None,
                        },
                    ),
                ),
                Request::Unknown => {
                    let _ = nirulink_proto::write_frame(
                        &mut client,
                        &RestoreReply {
                            error: "unknown request".into(),
                            ..Default::default()
                        },
                    );
                    continue;
                }
            };
            if let Err(e) = sent {
                log(&format!("to the browser: {e}"));
                return 1;
            }
            waiting.push((id, what, client));
            // A browser that never answers cannot pile up clients.
            while waiting.len() > MAX_CLIENTS {
                waiting.remove(0);
            }
        }
        if fds[1].revents != 0 {
            while let Ok((s, _)) = socket.listener.accept() {
                // SAFETY: getuid cannot fail.
                if peer_uid(&s) != Some(unsafe { libc::getuid() }) {
                    continue;
                }
                if fresh.len() >= MAX_CLIENTS {
                    continue;
                }
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(CLIENT_TIMEOUT));
                fresh.push(s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nirulink_proto::browser::BrowserTab;

    #[test]
    fn native_messages_round_trip_in_native_byte_order() {
        let mut buf = Vec::new();
        write_native(&mut buf, &serde_json::json!({"id": 3, "op": "dump"})).unwrap();
        assert_eq!(
            u32::from_ne_bytes(buf[..4].try_into().unwrap()) as usize,
            buf.len() - 4
        );
        let mut r = &buf[..];
        let body = read_native(&mut r, 1024).unwrap().unwrap();
        assert_eq!(body, br#"{"id":3,"op":"dump"}"#);
        assert_eq!(read_native(&mut r, 1024).unwrap(), None);
        // Too big, and cut short.
        let mut big = (5000u32).to_ne_bytes().to_vec();
        big.extend_from_slice(b"{}");
        assert!(read_native(&mut &big[..], 1024).is_err());
        assert!(read_native(&mut &buf[..buf.len() - 2], 1024).is_err());
        let huge = serde_json::json!({ "x": "y".repeat(MAX_TO_BROWSER) });
        assert!(write_native(&mut Vec::new(), &huge).is_err());
    }

    #[test]
    fn a_dump_answer_is_sanitized_and_carries_no_private_window() {
        let msg: FromExtension = serde_json::from_str(
            r#"{"id":4,"ok":true,"windows":[
                {"incognito":true,"title":"secret","tabs":[{"url":"https://bank.example/","active":true}]},
                {"state":"normal","focused":true,"bounds":{"x":0,"y":0,"w":800,"h":600},"title":"A",
                 "tabs":[{"url":"https://u:p@a.example/","title":"A","active":true,"cookies":"x"},
                         {"url":"chrome://settings/","title":"Settings"}]}]}"#,
        )
        .unwrap();
        let app = dump_reply("helium", 42, msg);
        assert_eq!(app.app, "browser");
        assert_eq!(app.pid, 42);
        assert_eq!(app.windows.len(), 1);
        let w = &app.windows[0].state;
        assert_eq!(
            w.tabs,
            vec![BrowserTab {
                url: "https://a.example/".into(),
                title: "A".into(),
                active: true,
                ..Default::default()
            }]
        );
        let text = serde_json::to_string(&app).unwrap();
        assert!(!text.contains("secret") && !text.contains("bank") && !text.contains("cookies"));
        assert!(app.error.is_none());
        let failed = dump_reply(
            "helium",
            42,
            FromExtension {
                ok: false,
                ..Default::default()
            },
        );
        assert!(failed.error.is_some());
    }

    #[test]
    fn pinned_tab_messages_pass_through() {
        let msg: FromExtension = serde_json::from_str(
            r#"{"op":"pins","report":{"seq":4,"initial":true,"has_window":true,
                "tabs":[{"tab":12,"url":"https://a.example/","key":"","fresh":true,"x":1}],
                "removed":[{"key":"https://b.example/","url":"https://b.example/"}]}}"#,
        )
        .unwrap();
        assert_eq!(msg.id, 0);
        let r = msg.report.unwrap();
        assert!(r.initial && r.has_window);
        assert_eq!((r.seq, r.tabs[0].tab, r.removed.len()), (4, 12, 1));
        let apply = Apply {
            seq: 4,
            keys: vec![(12, "https://a.example/".into())],
            open: vec![nirulink_proto::pins::Open {
                key: "https://c.example/".into(),
                url: "https://c.example/#x".into(),
            }],
            close: vec![13],
        };
        let text = serde_json::to_string(&ToExtension {
            id: 9,
            op: "pins_apply",
            windows: None,
            adopt_first: false,
            apply: Some(&apply),
        })
        .unwrap();
        assert_eq!(
            text,
            r#"{"id":9,"op":"pins_apply","apply":{"seq":4,"keys":[[12,"https://a.example/"]],"open":[{"key":"https://c.example/","url":"https://c.example/#x"}],"close":[13]}}"#
        );
        let answer: FromExtension =
            serde_json::from_str(r#"{"id":9,"ok":true,"opened":1,"closed":1}"#).unwrap();
        assert_eq!((answer.opened, answer.closed), (1, 1));
        // Without serve nothing happens (and nothing blocks).
        forward_report(1, Report::default());
    }

    #[test]
    fn the_socket_directory_must_be_private() {
        let dir = std::env::temp_dir().join(format!("nlb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.join("ok");
        private_dir(&d).unwrap();
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let open = dir.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&open).is_err());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&d, &link).unwrap();
        assert!(private_dir(&link).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
