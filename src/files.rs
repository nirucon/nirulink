//! Files: the app layer names files (`~/…` paths in the snapshot); the
//! target fetches only those it lacks or has in another version, and never
//! overwrites one of its own (design sections 7.5, 7.6, 8 and 11).
//!
//! Source side ([`complete_paths`], [`serve_get`]): a path is offered and
//! sent only when it is in the snapshot, lexically clean (`~/`, no `.`,
//! `..` or empty parts), and resolves (symlinks included) to a regular
//! file under the home folder. It is opened read-only, through `openat2`
//! with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` on the resolved path, so a
//! symlink swapped in between cannot lead out. Several files are compressed
//! (zstd level [`ZSTD_LEVEL`]) and sent at once by [`WORKERS`] threads, as
//! data frames interleaved on the one connection.
//!
//! Target side ([`check`], [`fetch`]): a file that is already there with the
//! same sha256 (the [`Index`] makes that cheap) is not sent. A missing file
//! is written at its own place, unless a part of its path is hidden (a dot
//! file or folder, where a planted file could change how programs behave);
//! that one, and every file whose local copy differs, goes to
//! `~/Downloads/handoff/SOURCE/…` and the app is pointed there. Writes are
//! atomic (a temporary file, fsync, a rename that never replaces), keep the
//! modification time, and drop set-id bits and group/other write. The cap
//! is enforced on what arrives: a file can never grow past the size the
//! snapshot gave it, nor the whole past the cap, whatever the source says.

use crate::index::{self, Index};
use nirulink_proto::{
    self as proto, FileEnd, FileStart, FilesDone, Frame, Get, GetFile, Message, PathEntry,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// The default cap per handoff, uncompressed: 200 MB (MiB).
pub const DEFAULT_MAX_BYTES: u64 = 200 << 20;
/// The source never sends more than this in one handoff, whatever is asked.
pub const HARD_MAX: u64 = 4 << 30;
/// zstd level: 1 favours speed (see README for the numbers).
pub const ZSTD_LEVEL: i32 = 1;
/// Files compressed and sent at once by the source.
pub const WORKERS: usize = 4;
/// Streams the target accepts open at once (each holds a decoder window).
pub const MAX_OPEN: usize = WORKERS;
/// At most this many files per handoff.
pub const MAX_FILES: usize = 4096;
/// Uncompressed bytes read per step, and the largest data payload sent.
const CHUNK: usize = 128 << 10;
/// The largest zstd window the target accepts (4 MiB): bounds the memory
/// a hostile source can make a decoder take.
const WINDOW_LOG_MAX: u32 = 22;
/// The largest frame the target reads while files arrive.
const MAX_FILE_FRAME: usize = 1 << 20;

/// The home folder.
pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/nonexistent"))
}

/// The part after `~/` of a clean path, or why it is not one.
pub fn rel_path(path: &str) -> Result<&str, &'static str> {
    let rel = path.strip_prefix("~/").ok_or("not a ~/ path")?;
    if rel.is_empty() || rel.len() > 4096 {
        return Err("empty or too long");
    }
    if rel.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("a control character");
    }
    if rel
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err("a `.`, `..` or empty part");
    }
    Ok(rel)
}

/// Whether a part of the path is hidden (`.config`, `.bashrc`, …).
pub fn is_hidden(rel: &str) -> bool {
    rel.split('/').any(|c| c.starts_with('.'))
}

/// `~/…` for a path under `home`, else the path itself.
pub fn tilde(home: &Path, path: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rel) if !rel.as_os_str().is_empty() => format!("~/{}", rel.display()),
        _ => path.display().to_string(),
    }
}

fn kind(ft: std::fs::FileType) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    if ft.is_dir() {
        "a folder"
    } else if ft.is_fifo() {
        "a fifo"
    } else if ft.is_char_device() || ft.is_block_device() {
        "a device"
    } else if ft.is_socket() {
        "a socket"
    } else if ft.is_symlink() {
        "a symlink"
    } else {
        "not a regular file"
    }
}

/// Open `rel` (no symlinks left in it) as an `O_PATH` descriptor strictly
/// beneath `dir`.
fn open_beneath(dir: &Path, rel: &Path) -> io::Result<OwnedFd> {
    let dirf = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(dir)?;
    let c = CString::new(rel.as_os_str().as_bytes())?;
    // SAFETY: a zeroed open_how is valid; we set its fields below.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: a live directory descriptor, a NUL-terminated path and a
    // valid open_how of the size we pass.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dirf.as_raw_fd(),
            c.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd >= 0 {
        // SAFETY: a new descriptor that nothing else owns.
        return Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) });
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::ENOSYS) {
        return Err(e);
    }
    // Kernels before 5.6: the path has no symlinks (it is canonical), and
    // the last part is not followed.
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(dir.join(rel))?;
    Ok(f.into())
}

/// A file of the home folder, open for reading.
pub struct Source {
    pub file: File,
    /// Where it really is (symlinks resolved).
    pub canonical: PathBuf,
    pub size: u64,
    pub mode: u32,
    pub mtime: i64,
    pub mtime_nsec: u32,
}

/// Open the snapshot path `path` of the home folder `home` for sending, or
/// say why it may not be sent.
pub fn open_source(home: &Path, path: &str) -> Result<Source, String> {
    let rel = rel_path(path).map_err(|e| format!("unsafe path ({e})"))?;
    let home_c = std::fs::canonicalize(home).map_err(|e| format!("home folder: {e}"))?;
    let canonical = std::fs::canonicalize(home_c.join(rel)).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => "missing".to_string(),
        _ => e.to_string(),
    })?;
    let inner = canonical
        .strip_prefix(&home_c)
        .map_err(|_| "it leads outside the home folder".to_string())?;
    if inner.as_os_str().is_empty() {
        return Err("a folder".into());
    }
    let pathfd = File::from(
        open_beneath(&home_c, inner).map_err(|e| match e.raw_os_error() {
            Some(libc::EXDEV) | Some(libc::ELOOP) => "it leads outside the home folder".to_string(),
            _ => e.to_string(),
        })?,
    );
    let m = pathfd.metadata().map_err(|e| e.to_string())?;
    if !m.file_type().is_file() {
        return Err(kind(m.file_type()).into());
    }
    // Now that it is known to be a regular file, open it for reading
    // through the descriptor (no second lookup by name).
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", pathfd.as_raw_fd()))
        .map_err(|e| e.to_string())?;
    let m2 = file.metadata().map_err(|e| e.to_string())?;
    if m2.dev() != m.dev() || m2.ino() != m.ino() || !m2.is_file() {
        return Err("it changed while it was opened".into());
    }
    Ok(Source {
        file,
        canonical,
        size: m2.size(),
        mode: m2.mode() & 0o777,
        mtime: m2.mtime(),
        mtime_nsec: m2.mtime_nsec() as u32,
    })
}

/// Source side, before the snapshot goes out: keep only the paths that may
/// be sent (each once), and give each its real size and sha256. Returns
/// the paths left out, with the reason. A file too large to hash stays
/// listed with its size and no sha256, so the target can name the cap.
pub fn complete_paths(
    home: &Path,
    paths: &mut Vec<PathEntry>,
    index: &mut Index,
) -> Vec<(String, String)> {
    let mut dropped = Vec::new();
    let mut seen = HashSet::new();
    paths.retain_mut(|p| {
        if !seen.insert(p.path.clone()) {
            return false;
        }
        if seen.len() > MAX_FILES {
            dropped.push((p.path.clone(), format!("more than {MAX_FILES} files")));
            return false;
        }
        let src = match open_source(home, &p.path) {
            Ok(s) => s,
            Err(e) => {
                dropped.push((p.path.clone(), e));
                return false;
            }
        };
        p.size = src.size;
        match index.sha256_file(&src.canonical, &src.file) {
            Ok((sha, stamp)) => {
                p.sha256 = sha;
                p.size = stamp.size;
            }
            Err(_) => p.sha256.clear(),
        }
        true
    });
    dropped
}

/// What the source sent for one GET.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendStats {
    pub sent: usize,
    pub refused: usize,
    /// Uncompressed bytes of the files sent.
    pub bytes: u64,
    /// Bytes on the wire (compressed payload).
    pub wire: u64,
}

/// Writes whole frames to the connection, one at a time.
struct Out<'a> {
    stream: Mutex<&'a TcpStream>,
    broken: AtomicBool,
}

impl Out<'_> {
    fn message(&self, m: &Message) -> io::Result<()> {
        let frame = proto::encode(m)?;
        self.raw(&frame)
    }

    fn raw(&self, frame: &[u8]) -> io::Result<()> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "connection lost"));
        }
        let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        let r = s.write_all(frame);
        if r.is_err() {
            self.broken.store(true, Ordering::SeqCst);
        }
        r
    }

    fn fail(&self, id: u32, error: impl Into<String>) -> io::Result<()> {
        self.message(&Message::FileEnd(FileEnd {
            id,
            ok: false,
            error: error.into(),
        }))
    }
}

/// The compressed stream of one file, cut into data frames.
struct DataSink<'a, 'b> {
    out: &'a Out<'b>,
    id: u32,
    /// The frame header's room, then the payload.
    buf: Vec<u8>,
    wire: u64,
    /// The connection failed (as opposed to the file).
    broken: bool,
}

impl DataSink<'_, '_> {
    fn emit(&mut self) -> io::Result<()> {
        let payload = self.buf.len() - 4 - proto::DATA_HEADER;
        if payload == 0 {
            return Ok(());
        }
        let h = proto::data_header(self.id, payload)?;
        self.buf[..h.len()].copy_from_slice(&h);
        if let Err(e) = self.out.raw(&self.buf) {
            self.broken = true;
            return Err(e);
        }
        self.wire += payload as u64;
        self.buf.truncate(4 + proto::DATA_HEADER);
        Ok(())
    }
}

impl Write for DataSink<'_, '_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = 4 + proto::DATA_HEADER + CHUNK - self.buf.len();
        let n = data.len().min(room);
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() >= 4 + proto::DATA_HEADER + CHUNK {
            self.emit()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit()
    }
}

/// Send one file: FileStart, its data frames, FileEnd. `Err` only when the
/// connection failed; a file that cannot be sent is a FileEnd with `ok`
/// false.
fn send_one(
    out: &Out,
    id: u32,
    entry: &PathEntry,
    home: &Path,
    budget: &AtomicU64,
    stats: &Mutex<SendStats>,
) -> io::Result<()> {
    let refuse = |why: String| -> io::Result<()> {
        stats.lock().unwrap_or_else(|e| e.into_inner()).refused += 1;
        out.fail(id, why)
    };
    let mut src = match open_source(home, &entry.path) {
        Ok(s) => s,
        Err(e) => return refuse(e),
    };
    if src.size != entry.size {
        return refuse("it changed since the snapshot".into());
    }
    // Take the file's size from the budget, or refuse it.
    let mut left = budget.load(Ordering::SeqCst);
    loop {
        if src.size > left {
            return refuse(format!(
                "over the cap ({} bytes left of what the target accepts)",
                left
            ));
        }
        match budget.compare_exchange(left, left - src.size, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(now) => left = now,
        }
    }
    out.message(&Message::FileStart(FileStart {
        id,
        path: entry.path.clone(),
        size: src.size,
        mode: src.mode,
        mtime: src.mtime,
        mtime_nsec: src.mtime_nsec,
        compression: "zstd".into(),
    }))?;
    let mut sink = DataSink {
        out,
        id,
        buf: vec![0u8; 4 + proto::DATA_HEADER],
        wire: 0,
        broken: false,
    };
    sink.buf.reserve(CHUNK);
    let size = src.size;
    let result = (|| -> io::Result<()> {
        let mut enc = zstd::stream::write::Encoder::new(&mut sink, ZSTD_LEVEL)?;
        enc.set_pledged_src_size(Some(size))?;
        enc.include_checksum(false)?;
        let mut buf = vec![0u8; CHUNK];
        let mut r = (&mut src.file).take(size);
        let mut total = 0u64;
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            total += n as u64;
            enc.write_all(&buf[..n])?;
        }
        if total != size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "it shrank while it was read",
            ));
        }
        enc.finish()?.flush()
    })();
    if sink.broken {
        return Err(result
            .err()
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "connection lost")));
    }
    match result {
        Ok(()) => {
            out.message(&Message::FileEnd(FileEnd {
                id,
                ok: true,
                error: String::new(),
            }))?;
            let mut s = stats.lock().unwrap_or_else(|e| e.into_inner());
            s.sent += 1;
            s.bytes += size;
            s.wire += sink.wire;
            Ok(())
        }
        Err(e) => refuse(e.to_string()),
    }
}

/// Source side: answer a GET. Only paths of `offered` (the snapshot that
/// went out), each once, within the cap the target asked for and at most
/// [`HARD_MAX`]. Ends with FilesDone.
pub fn serve_get(
    stream: &TcpStream,
    get: &Get,
    offered: &[PathEntry],
    home: &Path,
) -> io::Result<SendStats> {
    let out = Out {
        stream: Mutex::new(stream),
        broken: AtomicBool::new(false),
    };
    let allowed: HashMap<&str, &PathEntry> = offered.iter().map(|p| (p.path.as_str(), p)).collect();
    let budget = AtomicU64::new(get.max_bytes.min(HARD_MAX));
    let stats = Mutex::new(SendStats::default());
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    let mut queue = VecDeque::new();
    for f in get.files.iter().take(MAX_FILES) {
        if !ids.insert(f.id) {
            continue;
        }
        match allowed.get(f.path.as_str()) {
            Some(entry) if paths.insert(f.path.as_str()) => queue.push_back((f.id, *entry)),
            _ => {
                stats.lock().unwrap_or_else(|e| e.into_inner()).refused += 1;
                out.fail(f.id, "not in the snapshot")?;
            }
        }
    }
    let workers = WORKERS.min(queue.len());
    let queue = Mutex::new(queue);
    let failed: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers {
            let spawned = std::thread::Builder::new()
                .name("nirulink-send".into())
                .stack_size(256 << 10)
                .spawn_scoped(s, || loop {
                    let next = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                    let Some((id, entry)) = next else { break };
                    if let Err(e) = send_one(&out, id, entry, home, &budget, &stats) {
                        out.broken.store(true, Ordering::SeqCst);
                        failed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(e);
                        break;
                    }
                });
            if let Err(e) = spawned {
                failed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(e);
                break;
            }
        }
    });
    // A worker that could not start leaves files unanswered: answer them.
    if out.broken.load(Ordering::SeqCst) {
        let e = failed.into_inner().unwrap_or_else(|e| e.into_inner());
        return Err(e.unwrap_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "lost")));
    }
    for (id, _) in queue.into_inner().unwrap_or_else(|e| e.into_inner()) {
        out.fail(id, "the source could not start a sender")?;
    }
    out.message(&Message::FilesDone(FilesDone {
        v: proto::FILES_VERSION,
    }))?;
    Ok(stats.into_inner().unwrap_or_else(|e| e.into_inner()))
}

// ---------------------------------------------------------------- target

/// What to do with one file of the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// It is already here, at `location` (its own place, or the handoff
    /// folder from an earlier handoff).
    Same {
        location: PathBuf,
        conflict: bool,
    },
    /// Fetch it to `dest`; `conflict` when that is the handoff folder.
    Fetch {
        dest: PathBuf,
        conflict: bool,
    },
    Skip(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub entry: PathEntry,
    pub action: Action,
}

/// A source name fit for a folder name.
pub fn folder_name(source: &str) -> String {
    let mut s: String = source
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while s.starts_with('.') {
        s.remove(0);
    }
    s.truncate(64);
    if s.is_empty() {
        "peer".into()
    } else {
        s
    }
}

/// The handoff folder's place for `rel` from `source`: `n` = 1 is the plain
/// name, then `name (2).ext`, `name (3).ext`, …
pub fn conflict_path(home: &Path, source: &str, rel: &str, n: u32) -> PathBuf {
    let base = home
        .join("Downloads")
        .join("handoff")
        .join(folder_name(source))
        .join(rel);
    if n <= 1 {
        return base;
    }
    let name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name.as_str(), ""),
    };
    base.with_file_name(format!("{stem} ({n}){ext}"))
}

#[derive(Debug, PartialEq, Eq)]
enum Local {
    Missing,
    Same,
    Different,
}

fn local_state(path: &Path, entry: &PathEntry, index: &mut Index) -> Local {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Local::Missing,
        Err(_) => return Local::Different,
        Ok(_) => {}
    }
    // The user's own symlinks are followed; a dangling one counts as taken.
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.size() == entry.size && !entry.sha256.is_empty() => {}
        _ => return Local::Different,
    }
    match index.sha256_path(path) {
        Ok((sha, _)) if sha.eq_ignore_ascii_case(&entry.sha256) => Local::Same,
        _ => Local::Different,
    }
}

/// Target side: decide for every path of the snapshot. `offered`: the
/// source serves files. The cap counts the files to fetch, in snapshot
/// order.
pub fn check(
    paths: &[PathEntry],
    home: &Path,
    source: &str,
    max_bytes: u64,
    offered: bool,
    index: &mut Index,
) -> Vec<Planned> {
    let mut seen = HashSet::new();
    let mut used = 0u64;
    let mut planned = Vec::new();
    let mb = |b: u64| (b + (1 << 20) - 1) >> 20;
    for entry in paths {
        if !seen.insert(entry.path.as_str()) {
            continue;
        }
        let skip = |why: String| Planned {
            entry: entry.clone(),
            action: Action::Skip(why),
        };
        if seen.len() > MAX_FILES {
            planned.push(skip(format!("more than {MAX_FILES} files")));
            continue;
        }
        let rel = match rel_path(&entry.path) {
            Ok(r) => r,
            Err(e) => {
                planned.push(skip(format!("unsafe path ({e})")));
                continue;
            }
        };
        let own = home.join(rel);
        let state = local_state(&own, entry, index);
        let mut action = match state {
            Local::Same => Action::Same {
                location: own,
                conflict: false,
            },
            Local::Missing if !is_hidden(rel) => Action::Fetch {
                dest: own,
                conflict: false,
            },
            _ => {
                let mut found = None;
                for n in 1..1000 {
                    let c = conflict_path(home, source, rel, n);
                    match local_state(&c, entry, index) {
                        Local::Missing => {
                            found = Some(Action::Fetch {
                                dest: c,
                                conflict: true,
                            });
                            break;
                        }
                        Local::Same => {
                            found = Some(Action::Same {
                                location: c,
                                conflict: true,
                            });
                            break;
                        }
                        Local::Different => {}
                    }
                }
                found.unwrap_or_else(|| Action::Skip("no free name in the handoff folder".into()))
            }
        };
        if matches!(action, Action::Fetch { .. }) {
            action = if !offered {
                Action::Skip("the source does not send files (an older NIRULINK there)".into())
            } else if entry.size > max_bytes.saturating_sub(used) {
                Action::Skip(format!(
                    "{} MB is over the --max-size cap ({} MB{})",
                    mb(entry.size),
                    mb(max_bytes),
                    if used > 0 {
                        ", with the files before it"
                    } else {
                        ""
                    }
                ))
            } else if entry.sha256.len() != 64 {
                Action::Skip("the source gave no sha256 for it".into())
            } else {
                used += entry.size;
                action
            };
        }
        planned.push(Planned {
            entry: entry.clone(),
            action,
        });
    }
    planned
}

/// A file being received: decompressed into a temporary file beside its
/// destination, checked, then renamed into place.
struct Sink {
    tmp: PathBuf,
    dest: PathBuf,
    file: File,
    dec: zstd::stream::raw::Decoder<'static>,
    out: Vec<u8>,
    hasher: Sha256,
    written: u64,
    size: u64,
    wire: u64,
    expect: String,
    mode: u32,
    mtime: (i64, u32),
    frame_done: bool,
    created: Vec<PathBuf>,
}

/// Create the missing folders above `path`; returns those it made.
fn make_parents(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut missing = Vec::new();
    let mut p = path.parent();
    while let Some(dir) = p {
        if std::fs::symlink_metadata(dir).is_ok() {
            break;
        }
        missing.push(dir.to_path_buf());
        p = dir.parent();
    }
    let mut created = Vec::new();
    for dir in missing.into_iter().rev() {
        match std::fs::create_dir(&dir) {
            Ok(()) => created.push(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                remove_dirs(&created);
                return Err(e);
            }
        }
    }
    Ok(created)
}

fn remove_dirs(created: &[PathBuf]) {
    for d in created.iter().rev() {
        let _ = std::fs::remove_dir(d);
    }
}

/// Rename without ever replacing: `renameat2(RENAME_NOREPLACE)`, or a hard
/// link where the file system lacks it.
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let a = CString::new(from.as_os_str().as_bytes())?;
    let b = CString::new(to.as_os_str().as_bytes())?;
    // The raw syscall: the musl that static builds use has no wrapper.
    // SAFETY: two NUL-terminated paths.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {
            std::fs::hard_link(from, to)?;
            let _ = std::fs::remove_file(from);
            Ok(())
        }
        _ => Err(e),
    }
}

impl Sink {
    fn create(dest: &Path, id: u32, start: &FileStart, expect: &str) -> io::Result<Self> {
        let created = make_parents(dest)?;
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut short: String = name.chars().take(80).collect();
        short.retain(|c| c != '/');
        let tmp = dest.with_file_name(format!(
            ".{short}.nirulink-{}-{id}.part",
            std::process::id()
        ));
        let file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) => {
                remove_dirs(&created);
                return Err(e);
            }
        };
        let mut dec = zstd::stream::raw::Decoder::new()?;
        dec.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(WINDOW_LOG_MAX))?;
        Ok(Self {
            tmp,
            dest: dest.to_path_buf(),
            file,
            dec,
            out: vec![0u8; CHUNK],
            hasher: Sha256::new(),
            written: 0,
            size: start.size,
            wire: 0,
            expect: expect.to_ascii_lowercase(),
            mode: start.mode,
            mtime: (start.mtime, start.mtime_nsec),
            frame_done: false,
            created,
        })
    }

    /// Decompress a piece of the stream. The file can never grow past the
    /// size the snapshot gave it.
    fn feed(&mut self, data: &[u8]) -> Result<u64, String> {
        use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
        self.wire += data.len() as u64;
        let mut input = InBuffer::around(data);
        let mut produced = 0u64;
        loop {
            let mut out = OutBuffer::around(&mut self.out[..]);
            let consumed = input.pos();
            let hint = self
                .dec
                .run(&mut input, &mut out)
                .map_err(|e| format!("broken stream ({e})"))?;
            let n = out.pos();
            if n > 0 {
                if self.written + n as u64 > self.size {
                    return Err("more data than its size".into());
                }
                self.hasher.update(&self.out[..n]);
                self.file
                    .write_all(&self.out[..n])
                    .map_err(|e| format!("cannot write: {e}"))?;
                self.written += n as u64;
                produced += n as u64;
            }
            // 0: a frame is complete and flushed. A call that only looked
            // (no input taken, no output) after that keeps the answer: a
            // finished decoder asks for the next frame's header.
            if hint == 0 {
                self.frame_done = true;
            } else if input.pos() > consumed || n > 0 {
                self.frame_done = false;
            }
            if input.pos() == data.len() && n < self.out.len() {
                break;
            }
        }
        Ok(produced)
    }

    /// Check and move into place.
    fn finish(&mut self) -> Result<(PathBuf, String), String> {
        if !self.frame_done || self.written != self.size {
            return Err(format!(
                "incomplete ({} of {} bytes)",
                self.written, self.size
            ));
        }
        let sha = index::hex(&std::mem::take(&mut self.hasher).finalize());
        if sha != self.expect {
            return Err("its sha256 differs from the snapshot".into());
        }
        let fd = self.file.as_raw_fd();
        // No set-id bits, no group or other write; the owner can read it.
        let mode = (self.mode & 0o755) | 0o400;
        let times = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            libc::timespec {
                tv_sec: self.mtime.0 as libc::time_t,
                tv_nsec: (self.mtime.1 as i64).min(999_999_999) as _,
            },
        ];
        let r = (|| -> io::Result<()> {
            self.file.sync_all()?;
            self.file
                .set_permissions(std::fs::Permissions::from_mode(mode))?;
            // SAFETY: our own descriptor and a valid two-element array.
            if unsafe { libc::futimens(fd, times.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            rename_noreplace(&self.tmp, &self.dest)?;
            if let Some(dir) = self.dest.parent() {
                if let Ok(d) = File::open(dir) {
                    let _ = d.sync_all();
                }
            }
            Ok(())
        })();
        match r {
            Ok(()) => Ok((self.dest.clone(), sha)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                Err("a file appeared there meanwhile; it was kept".into())
            }
            Err(e) => Err(format!("cannot write: {e}")),
        }
    }

    /// Remove the partial file and the folders made for it.
    fn discard(self) {
        let _ = std::fs::remove_file(&self.tmp);
        remove_dirs(&self.created);
    }
}

/// Progress while files arrive.
#[derive(Clone, Debug, PartialEq)]
pub enum FetchEvent {
    Bytes {
        received: u64,
        total: u64,
    },
    Done {
        path: String,
        location: PathBuf,
        bytes: u64,
        ms: u64,
    },
    Failed {
        path: String,
        reason: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FetchReport {
    /// Index into the plan, and the file's final place or why it failed.
    pub results: Vec<(usize, Result<PathBuf, String>)>,
    /// Uncompressed bytes written.
    pub bytes: u64,
    /// Compressed bytes received.
    pub wire: u64,
    pub ms: u64,
}

/// Target side: fetch every [`Action::Fetch`] of `plan` over `stream` (the
/// source must offer files). A broken file fails alone; a broken
/// connection fails what is still open. Partial files are removed. Files
/// written are added to `index`.
pub fn fetch(
    stream: &mut TcpStream,
    plan: &[Planned],
    max_bytes: u64,
    index: &mut Index,
    progress: &mut dyn FnMut(&FetchEvent),
) -> io::Result<FetchReport> {
    let start = Instant::now();
    let mut report = FetchReport::default();
    // id -> plan index.
    let mut pending: HashMap<u32, usize> = HashMap::new();
    let mut files = Vec::new();
    let mut total = 0u64;
    let mut wire_limit = 1u64 << 20;
    for (i, p) in plan.iter().enumerate() {
        if let Action::Fetch { .. } = p.action {
            let id = files.len() as u32 + 1;
            pending.insert(id, i);
            files.push(GetFile {
                id,
                path: p.entry.path.clone(),
            });
            total += p.entry.size;
            // zstd never grows data by more than a little; allow some
            // slack, but bounded.
            wire_limit += p.entry.size + p.entry.size / 64 + (64 << 10);
        }
    }
    if files.is_empty() {
        return Ok(report);
    }
    proto::write_frame(
        stream,
        &Message::Get(Get {
            v: proto::FILES_VERSION,
            max_bytes: max_bytes.min(total),
            files,
        }),
    )?;

    let mut active: HashMap<u32, (usize, Sink, Instant)> = HashMap::new();
    // Failed while their data still comes: their frames are dropped.
    let mut ignored: HashSet<u32> = HashSet::new();
    let mut received = 0u64;
    let mut last_progress = Instant::now();
    let mut abort: Option<String> = None;

    let fail =
        |progress: &mut dyn FnMut(&FetchEvent), report: &mut FetchReport, i: usize, why: String| {
            progress(&FetchEvent::Failed {
                path: plan[i].entry.path.clone(),
                reason: why.clone(),
            });
            report.results.push((i, Err(why)));
        };

    loop {
        let frame = match proto::read_any(stream, MAX_FILE_FRAME) {
            Ok(f) => f,
            Err(e) => {
                abort = Some(match e.kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                        "the source sent nothing for 5 s".to_string()
                    }
                    _ => format!("the connection broke ({e})"),
                });
                break;
            }
        };
        match frame {
            Frame::Data { id, data } => {
                report.wire += data.len() as u64;
                if report.wire > wire_limit {
                    abort = Some("the source sent more than it announced".into());
                    break;
                }
                if let Some((i, sink, _)) = active.get_mut(&id) {
                    match sink.feed(&data) {
                        Ok(n) => {
                            received += n;
                            // Never past the cap, whatever the source says.
                            if received > max_bytes {
                                abort = Some("the source sent more than the cap".into());
                                break;
                            }
                        }
                        Err(why) => {
                            let i = *i;
                            let (_, sink, _) = active.remove(&id).unwrap();
                            sink.discard();
                            ignored.insert(id);
                            fail(progress, &mut report, i, why);
                        }
                    }
                    if last_progress.elapsed().as_millis() >= 200 {
                        last_progress = Instant::now();
                        progress(&FetchEvent::Bytes { received, total });
                    }
                } else if !ignored.contains(&id) {
                    abort = Some("the source sent data for a file it had not started".into());
                    break;
                }
            }
            Frame::Message(Message::FileStart(s)) => {
                let Some(i) = pending.remove(&s.id) else {
                    abort = Some("the source started a file that was not asked for".into());
                    break;
                };
                if active.len() >= MAX_OPEN {
                    fail(progress, &mut report, i, "too many files at once".into());
                    abort = Some("the source sent too many files at once".into());
                    break;
                }
                let entry = &plan[i].entry;
                let Action::Fetch { dest, .. } = &plan[i].action else {
                    unreachable!()
                };
                if s.size != entry.size {
                    ignored.insert(s.id);
                    fail(
                        progress,
                        &mut report,
                        i,
                        "its size differs from the snapshot".into(),
                    );
                } else if s.compression != "zstd" {
                    ignored.insert(s.id);
                    fail(
                        progress,
                        &mut report,
                        i,
                        format!("unknown compression {:?}", s.compression),
                    );
                } else {
                    match Sink::create(dest, s.id, &s, &entry.sha256) {
                        Ok(sink) => {
                            active.insert(s.id, (i, sink, Instant::now()));
                        }
                        Err(e) => {
                            ignored.insert(s.id);
                            fail(progress, &mut report, i, format!("cannot write: {e}"));
                        }
                    }
                }
            }
            Frame::Message(Message::FileEnd(e)) => {
                if let Some((i, mut sink, t)) = active.remove(&e.id) {
                    if !e.ok {
                        sink.discard();
                        fail(
                            progress,
                            &mut report,
                            i,
                            format!("the source failed: {}", e.error),
                        );
                        continue;
                    }
                    match sink.finish() {
                        Ok((path, sha)) => {
                            if let Ok(m) = std::fs::metadata(&path) {
                                index.insert(&path, index::Stamp::of(&m), sha);
                            }
                            report.bytes += plan[i].entry.size;
                            progress(&FetchEvent::Done {
                                path: plan[i].entry.path.clone(),
                                location: path.clone(),
                                bytes: plan[i].entry.size,
                                ms: t.elapsed().as_millis() as u64,
                            });
                            report.results.push((i, Ok(path)));
                        }
                        Err(why) => {
                            sink.discard();
                            fail(progress, &mut report, i, why);
                        }
                    }
                } else if let Some(i) = pending.remove(&e.id) {
                    fail(
                        progress,
                        &mut report,
                        i,
                        format!("the source refused: {}", e.error),
                    );
                } else if !ignored.remove(&e.id) {
                    abort = Some("the source ended a file that was not open".into());
                    break;
                }
            }
            Frame::Message(Message::FilesDone(_)) => break,
            Frame::Message(Message::Error(e)) => {
                abort = Some(format!("the source stopped: {}", e.message));
                break;
            }
            Frame::Message(_) => {}
        }
    }
    let why = abort.unwrap_or_else(|| "the source did not send it".into());
    let mut left: Vec<(u32, (usize, Sink, Instant))> = active.drain().collect();
    left.sort_by_key(|(id, _)| *id);
    for (_, (i, sink, _)) in left {
        sink.discard();
        fail(progress, &mut report, i, why.clone());
    }
    let mut left: Vec<(u32, usize)> = pending.drain().collect();
    left.sort();
    for (_, i) in left {
        fail(progress, &mut report, i, why.clone());
    }
    report.ms = start.elapsed().as_millis() as u64;
    report.results.sort_by_key(|r| r.0);
    Ok(report)
}

#[cfg(test)]
mod tests;
