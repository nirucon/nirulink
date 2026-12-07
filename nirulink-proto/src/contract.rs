//! The NIRULINK app contract: how `nirulink serve` asks a running app for its
//! state, how the target hands that state to the app it starts again, and
//! how the source app hears that the handoff is over.
//!
//! This file is self-contained (the standard library and `serde_json`, no
//! other crate, no `serde` derive) so that an app can either depend on
//! `nirulink-proto` by git tag or copy this one file into its own tree.
//! Copies say which version they came from in their first line; keep them
//! in step when the contract version changes.
//!
//! # Finding an app (source)
//!
//! An app that implements the contract calls [`serve`] once it is up. That
//! binds `$XDG_RUNTIME_DIR/nirulink/app/<pid>.sock` (directory 0700, socket
//! 0600) and answers on one thread that blocks in `accept`: no wakeups while
//! idle. `nirulink serve` maps each window's `_NET_WM_PID` to the sockets in
//! that directory whose process is the window's process or one of its
//! children (a player in a terminal), so there is no registry file and no
//! process is started on the hot path.
//!
//! # Wire
//!
//! One request per connection. A frame is a `u32` big-endian length and
//! that many bytes of one JSON object, as between machines.
//!
//! ```text
//! → {"op":"handoff.dump","v":1}
//! ← {"v":1,"app":"nplay","windows":[{"wid":0,"state":{…}}],"paths":[{"path":"~/Music/a.flac"}]}
//! → {"op":"handoff.restore","v":1,"app":"nplay","source":"void3","state":{…},"files":{…},"options":{…}}
//! ← {"ok":true,"wids":[]}
//! → {"op":"handoff.done","v":1,"target":"othala","pause":true}
//! ← {"ok":true}
//! ```
//!
//! - **dump** answers within [`DUMP_BUDGET`] (150 ms) and under
//!   [`MAX_DUMP`] (1 MiB). `serve` asks every app in parallel and cuts off
//!   at 300 ms; a late app is restored as layout only. `paths` lists the
//!   files the state refers to, `~`-relative; only those (and only under
//!   `~`) can ever be sent by the files layer. State never contains
//!   terminal scrollback, passwords or tokens.
//! - **done** tells the source app that the target took its state:
//!   `pause` is true unless the user said `--keep`, and media apps pause.
//!   The source never closes a window.
//! - **restore** over the socket is for an app that is already running.
//!
//! # Relaunch (target)
//!
//! The target starts the program again with `NIRULINK_RESTORE` pointing to
//! a private file (in `$XDG_RUNTIME_DIR/nirulink/in/`, 0600):
//!
//! ```text
//! {"v":1,"source":"void3","created":1765000000,"options":{"detach_remote":false},
//!  "files":{"~/x.md":"/run/user/1000/nirulink/in/3/x.md"},
//!  "apps":[{"app":"niruterm","state":{…}},{"app":"nplay","state":{…}}]}
//! ```
//!
//! The app calls [`take_restore`] with its own name at the very start of
//! `main` (before it starts threads: it changes the environment). It gets
//! its entry, the file is removed, and entries for programs it starts
//! itself (a player in a terminal) are handed on in a new file through the
//! same variable; when none are left the variable is removed, so nothing
//! leaks into later programs. A file older than [`RESTORE_TTL`] is ignored.
//! This way the state is in place before the first frame, with no wait for
//! a socket and no flicker.

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The contract version this file speaks.
pub const VERSION: u32 = 1;
/// How fast an app must answer `handoff.dump`.
pub const DUMP_BUDGET: Duration = Duration::from_millis(150);
/// The most `serve` waits for all apps together.
pub const DUMP_DEADLINE: Duration = Duration::from_millis(300);
/// The largest dump an app may send.
pub const MAX_DUMP: usize = 1 << 20;
/// The largest request an app reads (a restore carries a dump).
pub const MAX_REQUEST: usize = 2 * MAX_DUMP;
/// The environment variable that names a restore file.
pub const RESTORE_ENV: &str = "NIRULINK_RESTORE";
/// How long a restore file is good for.
pub const RESTORE_TTL: Duration = Duration::from_secs(120);

/// The state of one window of an app (`wid` 0: the app's only window).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowState {
    pub wid: u32,
    pub state: Value,
}

/// An app's answer to `handoff.dump`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dump {
    pub app: String,
    pub windows: Vec<WindowState>,
    /// Files the state refers to, `~`-relative.
    pub paths: Vec<String>,
}

impl Dump {
    /// The common case: one window, no files.
    pub fn one(app: &str, state: Value) -> Self {
        Dump {
            app: app.into(),
            windows: vec![WindowState { wid: 0, state }],
            paths: Vec::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "v": VERSION,
            "app": self.app,
            "windows": self.windows.iter().map(|w| json!({"wid": w.wid, "state": w.state})).collect::<Vec<_>>(),
            "paths": self.paths.iter().map(|p| json!({"path": p})).collect::<Vec<_>>(),
        })
    }

    /// Lenient: unknown fields are ignored, odd entries dropped.
    pub fn from_value(v: &Value) -> Option<Dump> {
        let o = v.as_object()?;
        let windows = o
            .get("windows")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|w| {
                        Some(WindowState {
                            wid: w
                                .get("wid")
                                .and_then(Value::as_u64)
                                .and_then(|n| u32::try_from(n).ok())
                                .unwrap_or(0),
                            state: w.get("state")?.clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let paths = o
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        p.get("path")
                            .and_then(Value::as_str)
                            .or_else(|| p.as_str())
                            .map(String::from)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Dump {
            app: str_of(o, "app"),
            windows,
            paths,
        })
    }
}

/// What the target hands an app: its state from the source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Restore {
    pub app: String,
    /// The source machine as the user named it (`nirux handoff void3`):
    /// a name the target can reach, for `ssh -t void3 …`.
    pub source: String,
    pub state: Value,
    /// `~`-relative path on the source → where the file is on this machine,
    /// when the files layer put it somewhere else.
    pub files: BTreeMap<String, String>,
    /// Handoff options that concern apps (`detach_remote`).
    pub options: Map<String, Value>,
}

impl Restore {
    /// A boolean option, false when unset.
    pub fn option(&self, key: &str) -> bool {
        self.options
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Where a path of the state is on this machine: the files layer's
    /// copy, else the same `~`-relative path here, else an absolute path as
    /// it is.
    pub fn path(&self, p: &str) -> Option<PathBuf> {
        if let Some(local) = self.files.get(p) {
            return Some(PathBuf::from(local));
        }
        expand(p)
    }

    pub fn to_request(&self) -> Value {
        json!({
            "op": "handoff.restore",
            "v": VERSION,
            "app": self.app,
            "source": self.source,
            "state": self.state,
            "files": self.files,
            "options": self.options,
        })
    }

    pub fn from_value(v: &Value) -> Option<Restore> {
        let o = v.as_object()?;
        Some(Restore {
            app: str_of(o, "app"),
            source: str_of(o, "source"),
            state: o.get("state").cloned().unwrap_or(Value::Null),
            files: files_of(o),
            options: o
                .get("options")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        })
    }
}

/// The end of a handoff, told to the source app.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Done {
    pub target: String,
    /// Pause media (the default; false with `--keep`).
    pub pause: bool,
}

impl Done {
    pub fn to_request(&self) -> Value {
        json!({"op": "handoff.done", "v": VERSION, "target": self.target, "pause": self.pause})
    }

    pub fn from_value(v: &Value) -> Done {
        Done {
            target: v.get("target").and_then(Value::as_str).unwrap_or("").into(),
            pause: v.get("pause").and_then(Value::as_bool).unwrap_or(false),
        }
    }
}

pub fn dump_request() -> Value {
    json!({"op": "handoff.dump", "v": VERSION})
}

/// What an app implements. Called on the contract thread, so the app keeps
/// what `dump` needs reachable from there (an `Arc`, a channel to its loop).
pub trait Handler: Send + Sync + 'static {
    fn dump(&self) -> Dump;
    /// Restore into the running app; returns the windows used.
    fn restore(&self, _r: Restore) -> Result<Vec<u32>, String> {
        Err("this app restores only when started again".into())
    }
    /// The target took the state. Media apps pause when `pause` is set.
    fn done(&self, _d: &Done) {}
}

fn str_of(o: &Map<String, Value>, k: &str) -> String {
    o.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn files_of(o: &Map<String, Value>) -> BTreeMap<String, String> {
    o.get("files")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------------ places

fn own_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

/// `$XDG_RUNTIME_DIR/nirulink`, else a private folder in the temp folder.
pub fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d).join("nirulink"),
        None => std::env::temp_dir().join(format!("nirulink-{}", own_uid())),
    }
}

/// Where contract sockets live.
pub fn socket_dir() -> PathBuf {
    runtime_dir().join("app")
}

/// The contract socket of process `pid`.
pub fn socket_path(pid: u32) -> PathBuf {
    socket_dir().join(format!("{pid}.sock"))
}

/// Where the target writes restore files.
pub fn restore_dir() -> PathBuf {
    runtime_dir().join("in")
}

/// Create `dir` (and its parents) as a private folder and check that it is
/// ours, a real folder and closed to others.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let m = std::fs::symlink_metadata(dir)?;
    if !m.is_dir() || m.uid() != own_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a private folder of this user", dir.display()),
        ));
    }
    if m.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

// ------------------------------------------------------------------ paths

/// `$HOME`, when it is set and absolute.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
}

fn plain(p: &Path) -> bool {
    p.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::RootDir))
}

/// `~/…` for a path under `$HOME`; `None` for anything else.
pub fn home_relative(p: &Path) -> Option<String> {
    let home = home()?;
    let rest = p.strip_prefix(&home).ok()?;
    if !plain(rest) {
        return None;
    }
    let rest = rest.to_str()?;
    Some(if rest.is_empty() {
        "~".into()
    } else {
        format!("~/{rest}")
    })
}

/// A path for a state: `~`-relative under `$HOME`, else as it is.
pub fn tilde(p: &str) -> String {
    if p.starts_with('/') {
        if let Some(r) = home_relative(Path::new(p)) {
            return r;
        }
    }
    p.to_string()
}

/// A state's path on this machine: `~` and `~/…` under `$HOME`, absolute
/// paths as they are. `..`, relative paths and NUL bytes give `None`.
pub fn expand(p: &str) -> Option<PathBuf> {
    if p.contains('\0') {
        return None;
    }
    let out = if p == "~" {
        home()?
    } else if let Some(rest) = p.strip_prefix("~/") {
        home()?.join(rest)
    } else if p.starts_with('/') {
        PathBuf::from(p)
    } else {
        return None;
    };
    plain(&out).then_some(out)
}

// ------------------------------------------------------------------ frames

/// Write one JSON value as a frame.
pub fn write_frame<W: Write>(w: &mut W, v: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame)?;
    w.flush()
}

/// Read one frame of at most `max` bytes.
pub fn read_frame<R: Read>(r: &mut R, max: usize) -> io::Result<Value> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes is over the limit of {max}"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// One request to an app's socket, answered within `timeout`.
pub fn call(socket: &Path, request: &Value, timeout: Duration) -> io::Result<Value> {
    let mut s = UnixStream::connect(socket)?;
    let timeout = timeout.max(Duration::from_millis(1));
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    write_frame(&mut s, request)?;
    read_frame(&mut s, MAX_DUMP)
}

// ------------------------------------------------------------------ server

/// The app's listening contract socket; removed when dropped.
pub struct Server {
    path: PathBuf,
}

impl Server {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Answer one request (the server's dispatch, also used by tests).
pub fn answer(handler: &dyn Handler, request: &Value) -> Value {
    let op = request.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "handoff.dump" => {
            let v = handler.dump().to_value();
            // Over the cap: say so rather than send a cut state.
            if serde_json::to_vec(&v).map_or(0, |b| b.len()) > MAX_DUMP {
                json!({"ok": false, "error": "state over 1 MiB"})
            } else {
                v
            }
        }
        "handoff.restore" => match Restore::from_value(request) {
            Some(r) => match handler.restore(r) {
                Ok(wids) => json!({"ok": true, "wids": wids}),
                Err(e) => json!({"ok": false, "error": e}),
            },
            None => json!({"ok": false, "error": "bad request"}),
        },
        "handoff.done" => {
            handler.done(&Done::from_value(request));
            json!({"ok": true})
        }
        _ => json!({"ok": false, "error": format!("unknown op {op:?}")}),
    }
}

/// Listen on this process's contract socket. One thread, blocked in
/// `accept` while idle; requests are answered one after the other.
pub fn serve(handler: Arc<dyn Handler>) -> io::Result<Server> {
    serve_at(socket_path(std::process::id()), handler)
}

/// [`serve`] at a chosen path (tests).
pub fn serve_at(path: PathBuf, handler: Arc<dyn Handler>) -> io::Result<Server> {
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    // A socket with our process id is a stale one from an earlier process.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    std::thread::Builder::new()
        .name("nirulink-contract".into())
        .stack_size(256 << 10)
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                let Ok(request) = read_frame(&mut s, MAX_REQUEST) else {
                    continue;
                };
                let reply = answer(&*handler, &request);
                let _ = write_frame(&mut s, &reply);
            }
        })?;
    Ok(Server { path })
}

// ------------------------------------------------------------------ relaunch

/// A restore file, as the target writes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RestoreFile {
    pub source: String,
    /// Seconds since the epoch.
    pub created: u64,
    pub options: Map<String, Value>,
    pub files: BTreeMap<String, String>,
    /// (app, state), in the order the apps start (outermost first).
    pub apps: Vec<(String, Value)>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl RestoreFile {
    pub fn to_value(&self) -> Value {
        json!({
            "v": VERSION,
            "source": self.source,
            "created": self.created,
            "options": self.options,
            "files": self.files,
            "apps": self.apps.iter().map(|(a, s)| json!({"app": a, "state": s})).collect::<Vec<_>>(),
        })
    }

    pub fn from_value(v: &Value) -> Option<RestoreFile> {
        let o = v.as_object()?;
        Some(RestoreFile {
            source: str_of(o, "source"),
            created: o.get("created").and_then(Value::as_u64).unwrap_or(0),
            options: o
                .get("options")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            files: files_of(o),
            apps: o
                .get("apps")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|e| {
                            Some((
                                e.get("app")?.as_str()?.to_string(),
                                e.get("state").cloned().unwrap_or(Value::Null),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// Take `app`'s entry out. `now` in seconds since the epoch.
    pub fn take(&mut self, app: &str, now: u64) -> Option<Restore> {
        let fresh =
            self.created <= now + 60 && now.saturating_sub(self.created) <= RESTORE_TTL.as_secs();
        if !fresh {
            self.apps.clear();
            return None;
        }
        let i = self.apps.iter().position(|(a, _)| a == app)?;
        let (app, state) = self.apps.remove(i);
        Some(Restore {
            app,
            source: self.source.clone(),
            state,
            files: self.files.clone(),
            options: self.options.clone(),
        })
    }

    /// Write it privately into `dir` as `name`; returns the path.
    pub fn write(&self, dir: &Path, name: &str) -> io::Result<PathBuf> {
        private_dir(dir)?;
        let path = dir.join(name);
        let tmp = dir.join(format!(".{name}.{}", std::process::id()));
        let body = serde_json::to_vec(&self.to_value())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&body)?;
        }
        std::fs::rename(&tmp, &path)?;
        Ok(path)
    }

    /// Read and remove a restore file, if it is a private file of ours in
    /// the restore folder.
    pub fn take_file(path: &Path) -> Option<RestoreFile> {
        let dir = std::fs::canonicalize(restore_dir()).ok()?;
        let real = std::fs::canonicalize(path).ok()?;
        if real.parent() != Some(dir.as_path()) {
            return None;
        }
        let m = std::fs::symlink_metadata(&real).ok()?;
        if !m.is_file() || m.uid() != own_uid() || m.len() > (MAX_REQUEST * 2) as u64 {
            return None;
        }
        let body = std::fs::read(&real).ok();
        let _ = std::fs::remove_file(&real);
        RestoreFile::from_value(&serde_json::from_slice(&body?).ok()?)
    }
}

/// The state the target handed this program, if any (see the module notes).
/// Call at the very start of `main`, before any thread exists.
pub fn take_restore(app: &str) -> Option<Restore> {
    let path = std::env::var_os(RESTORE_ENV)?;
    std::env::remove_var(RESTORE_ENV);
    let mut file = RestoreFile::take_file(Path::new(&path))?;
    let mine = file.take(app, now_secs());
    if !file.apps.is_empty() {
        // Entries for the programs this one starts.
        let name = format!("{}-{}.json", app, std::process::id());
        if let Ok(next) = file.write(&restore_dir(), &name) {
            std::env::set_var(RESTORE_ENV, next);
        }
    }
    mine
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Tests change HOME and XDG_RUNTIME_DIR: one at a time.
    static ENV: Mutex<()> = Mutex::new(());

    fn sandbox(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nlc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("home")).unwrap();
        std::fs::create_dir_all(d.join("run")).unwrap();
        std::env::set_var("HOME", d.join("home"));
        std::env::set_var("XDG_RUNTIME_DIR", d.join("run"));
        d
    }

    struct Player {
        state: Mutex<Value>,
        paused: Mutex<bool>,
    }

    impl Handler for Player {
        fn dump(&self) -> Dump {
            Dump {
                app: "player".into(),
                windows: vec![WindowState {
                    wid: 0,
                    state: self.state.lock().unwrap().clone(),
                }],
                paths: vec!["~/Music/a.flac".into()],
            }
        }
        fn restore(&self, r: Restore) -> Result<Vec<u32>, String> {
            *self.state.lock().unwrap() = r.state;
            Ok(vec![])
        }
        fn done(&self, d: &Done) {
            *self.paused.lock().unwrap() = d.pause;
        }
    }

    #[test]
    fn paths_are_home_relative_and_never_climb() {
        let _g = ENV.lock().unwrap();
        let d = sandbox("paths");
        let home = d.join("home");
        assert_eq!(
            home_relative(&home.join("Music/a b.flac")).as_deref(),
            Some("~/Music/a b.flac")
        );
        assert_eq!(home_relative(&home).as_deref(), Some("~"));
        assert_eq!(home_relative(Path::new("/etc/passwd")), None);
        assert_eq!(home_relative(&home.join("../x")), None);
        assert_eq!(tilde(&home.join("x").display().to_string()), "~/x");
        assert_eq!(tilde("/media/music/x"), "/media/music/x");
        assert_eq!(expand("~/x/y"), Some(home.join("x/y")));
        assert_eq!(expand("~"), Some(home.clone()));
        assert_eq!(expand("/srv/a"), Some(PathBuf::from("/srv/a")));
        assert_eq!(expand("~/../etc/passwd"), None);
        assert_eq!(expand("/a/../b"), None);
        assert_eq!(expand("relative"), None);
        assert_eq!(expand("~/a\0b"), None);
        let r = Restore {
            files: [("~/x".to_string(), "/run/in/x".to_string())].into(),
            ..Default::default()
        };
        assert_eq!(r.path("~/x"), Some(PathBuf::from("/run/in/x")));
        assert_eq!(r.path("~/y"), Some(home.join("y")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn dump_restore_and_done_round_trip_over_the_socket() {
        let _g = ENV.lock().unwrap();
        let d = sandbox("socket");
        let player = Arc::new(Player {
            state: Mutex::new(json!({"position": 42.5})),
            paused: Mutex::new(false),
        });
        let server = serve(player.clone()).unwrap();
        assert_eq!(server.path(), socket_path(std::process::id()));
        let mode = std::fs::metadata(socket_dir()).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let started = std::time::Instant::now();
        let reply = call(server.path(), &dump_request(), DUMP_BUDGET).unwrap();
        assert!(started.elapsed() < DUMP_BUDGET);
        let dump = Dump::from_value(&reply).unwrap();
        assert_eq!(dump.app, "player");
        assert_eq!(dump.windows[0].state["position"], 42.5);
        assert_eq!(dump.paths, vec!["~/Music/a.flac"]);
        assert_eq!(reply["v"], VERSION);

        let restore = Restore {
            app: "player".into(),
            source: "void3".into(),
            state: json!({"position": 7}),
            ..Default::default()
        };
        let reply = call(server.path(), &restore.to_request(), DUMP_BUDGET).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(player.state.lock().unwrap()["position"], 7);

        let done = Done {
            target: "othala".into(),
            pause: true,
        };
        assert_eq!(
            call(server.path(), &done.to_request(), DUMP_BUDGET).unwrap()["ok"],
            true
        );
        assert!(*player.paused.lock().unwrap());
        let reply = call(server.path(), &json!({"op": "teleport"}), DUMP_BUDGET).unwrap();
        assert_eq!(reply["ok"], false);

        let path = server.path().to_path_buf();
        drop(server);
        assert!(!path.exists(), "the socket is removed with the server");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn dumps_from_newer_apps_are_read_leniently() {
        let v = json!({"v": 9, "app": "x", "future": 1,
            "windows": [{"wid": 5, "state": {"a": 1}, "more": true}, {"wid": 6}],
            "paths": [{"path": "~/a", "sha256": "ab"}, "~/b", 3]});
        let d = Dump::from_value(&v).unwrap();
        assert_eq!(d.windows.len(), 1);
        assert_eq!(d.windows[0].wid, 5);
        assert_eq!(d.paths, vec!["~/a", "~/b"]);
        assert!(Dump::from_value(&json!([1])).is_none());
    }

    #[test]
    fn a_large_dump_is_refused_rather_than_cut() {
        struct Big;
        impl Handler for Big {
            fn dump(&self) -> Dump {
                Dump::one("big", Value::String("x".repeat(MAX_DUMP + 1)))
            }
        }
        let reply = answer(&Big, &dump_request());
        assert_eq!(reply["ok"], false);
        // Restore is refused plainly by apps that only restore at start.
        let reply = answer(&Big, &Restore::default().to_request());
        assert_eq!(reply["ok"], false);
    }

    #[test]
    fn a_relaunched_program_takes_its_entry_and_hands_on_the_rest() {
        let _g = ENV.lock().unwrap();
        let d = sandbox("relaunch");
        let file = RestoreFile {
            source: "void3".into(),
            created: now_secs(),
            options: [("detach_remote".to_string(), Value::Bool(true))]
                .into_iter()
                .collect(),
            files: BTreeMap::new(),
            apps: vec![
                ("niruterm".into(), json!({"cwd": "~/src"})),
                ("nplay".into(), json!({"position": 42})),
            ],
        };
        let path = file.write(&restore_dir(), "1.json").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().mode() & 0o777,
            0o600,
            "restore files are private"
        );
        std::env::set_var(RESTORE_ENV, &path);
        let r = take_restore("niruterm").unwrap();
        assert_eq!(r.state["cwd"], "~/src");
        assert_eq!(r.source, "void3");
        assert!(r.option("detach_remote"));
        assert!(!path.exists(), "the file is used once");
        // The player inside the terminal gets the rest.
        let next = std::env::var_os(RESTORE_ENV).expect("handed on");
        let r = take_restore("nplay").unwrap();
        assert_eq!(r.state["position"], 42);
        assert!(!Path::new(&next).exists());
        assert!(std::env::var_os(RESTORE_ENV).is_none(), "nothing leaks on");
        // Nothing for an app without an entry, and the variable is gone.
        let path = file.write(&restore_dir(), "2.json").unwrap();
        std::env::set_var(RESTORE_ENV, &path);
        assert!(take_restore("nirunote").is_none());
        assert!(std::env::var_os(RESTORE_ENV).is_some());
        std::env::remove_var(RESTORE_ENV);

        // Stale files and files outside the restore folder are ignored.
        let mut old = file.clone();
        old.created = now_secs() - RESTORE_TTL.as_secs() - 5;
        let path = old.write(&restore_dir(), "3.json").unwrap();
        std::env::set_var(RESTORE_ENV, &path);
        assert!(take_restore("niruterm").is_none());
        assert!(std::env::var_os(RESTORE_ENV).is_none());
        let elsewhere = file.write(&d.join("home"), "4.json").unwrap();
        std::env::set_var(RESTORE_ENV, &elsewhere);
        assert!(take_restore("niruterm").is_none());
        assert!(elsewhere.exists(), "a file elsewhere is not touched");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn frames_are_capped() {
        let mut big = (MAX_REQUEST as u32 + 1).to_be_bytes().to_vec();
        big.extend_from_slice(b"{}");
        assert!(read_frame(&mut &big[..], MAX_REQUEST).is_err());
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"op": "handoff.dump", "v": 1})).unwrap();
        assert_eq!(read_frame(&mut &buf[..], 64).unwrap()["op"], "handoff.dump");
    }
}
