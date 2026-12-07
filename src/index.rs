//! The sha256 index: a small persistent cache from a file's identity
//! (path, size, modification and change time, device and inode) to its
//! sha256, so a file that did not change is never hashed twice.
//!
//! It lives in `$XDG_CACHE_HOME/nirulink/sha256-index` (mode 0600), one
//! line per file, the most recently used first, at most [`MAX_ENTRIES`].
//! It is loaded only when a handoff needs a hash and dropped afterwards:
//! an idle `serve` never holds it.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// How many files the index remembers.
pub const MAX_ENTRIES: usize = 4096;
/// Larger files are never hashed (a sparse file can claim terabytes).
pub const MAX_HASH: u64 = 2 << 30;
const HEADER: &str = "nirulink-sha256-index 1";

/// What identifies a file's content without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    pub dev: u64,
    pub ino: u64,
}

impl Stamp {
    pub fn of(m: &Metadata) -> Self {
        Self {
            size: m.size(),
            mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
            ctime_ns: m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
            dev: m.dev(),
            ino: m.ino(),
        }
    }
}

struct Entry {
    stamp: Stamp,
    sha: String,
    used: u64,
}

pub struct Index {
    file: Option<PathBuf>,
    map: HashMap<PathBuf, Entry>,
    loaded: bool,
    dirty: bool,
    clock: u64,
    /// Files hashed (not answered from the cache) since this index opened.
    pub hashed: u32,
}

pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("nirulink").join("sha256-index"))
}

/// The sha256 of a whole reader, as lowercase hex.
pub fn hash_reader(r: &mut impl Read) -> io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 128 << 10];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(hex(&h.finalize()))
}

pub fn hex(bytes: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(D[(b >> 4) as usize] as char);
        s.push(D[(b & 15) as usize] as char);
    }
    s
}

impl Index {
    /// The index in its usual place (not read until first used).
    pub fn open() -> Self {
        Self::at(default_path())
    }

    /// An index kept in `file`, or only in memory with `None`.
    pub fn at(file: Option<PathBuf>) -> Self {
        Self {
            file,
            map: HashMap::new(),
            loaded: false,
            dirty: false,
            clock: 0,
            hashed: 0,
        }
    }

    fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(text) = self
            .file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
        else {
            return;
        };
        let mut lines = text.lines();
        if lines.next() != Some(HEADER) {
            return;
        }
        // Most recently used first: the first lines get the highest clock.
        let all: Vec<&str> = lines.take(MAX_ENTRIES).collect();
        let n = all.len() as u64;
        for (i, line) in all.into_iter().enumerate() {
            let mut f = line.splitn(7, ' ');
            let (Some(sha), Some(size), Some(mt), Some(ct), Some(dev), Some(ino), Some(path)) = (
                f.next(),
                f.next(),
                f.next(),
                f.next(),
                f.next(),
                f.next(),
                f.next(),
            ) else {
                continue;
            };
            let parsed = (|| {
                Some(Stamp {
                    size: size.parse().ok()?,
                    mtime_ns: mt.parse().ok()?,
                    ctime_ns: ct.parse().ok()?,
                    dev: dev.parse().ok()?,
                    ino: ino.parse().ok()?,
                })
            })();
            if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if let Some(stamp) = parsed {
                self.map.insert(
                    PathBuf::from(path),
                    Entry {
                        stamp,
                        sha: sha.to_string(),
                        used: n - i as u64,
                    },
                );
            }
        }
        self.clock = n + 1;
    }

    /// The cached sha256 of `path` if its stamp still matches.
    pub fn lookup(&mut self, path: &Path, stamp: &Stamp) -> Option<String> {
        self.load();
        self.clock += 1;
        let clock = self.clock;
        let e = self.map.get_mut(path)?;
        if e.stamp != *stamp {
            return None;
        }
        e.used = clock;
        // Reordering only: worth a save, cheap to skip.
        self.dirty = true;
        Some(e.sha.clone())
    }

    pub fn insert(&mut self, path: &Path, stamp: Stamp, sha: String) {
        // A path with a newline cannot be stored in a line.
        if path.as_os_str().as_bytes().contains(&b'\n') || !path.is_absolute() {
            return;
        }
        self.load();
        self.clock += 1;
        self.map.insert(
            path.to_path_buf(),
            Entry {
                stamp,
                sha,
                used: self.clock,
            },
        );
        self.dirty = true;
    }

    /// The sha256 of an open regular file, from the cache or by reading it.
    /// `path` is the name it is cached under.
    pub fn sha256_file(&mut self, path: &Path, file: &File) -> io::Result<(String, Stamp)> {
        let m = file.metadata()?;
        if !m.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let stamp = Stamp::of(&m);
        if let Some(sha) = self.lookup(path, &stamp) {
            return Ok((sha, stamp));
        }
        if stamp.size > MAX_HASH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too large to hash",
            ));
        }
        let mut r = file.take(stamp.size);
        let sha = hash_reader(&mut r)?;
        self.hashed += 1;
        // Changed while it was read: answer, but do not remember.
        let after = Stamp::of(&file.metadata()?);
        if after == stamp {
            self.insert(path, stamp, sha.clone());
        }
        Ok((sha, stamp))
    }

    /// The sha256 of the regular file at `path` (the caller's own tree:
    /// symlinks are followed). Fifos and devices are refused without
    /// blocking.
    pub fn sha256_path(&mut self, path: &Path) -> io::Result<(String, Stamp)> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?;
        self.sha256_file(path, &f)
    }

    /// Write the index back if it changed: the most recently used entries,
    /// at most [`MAX_ENTRIES`], atomically, mode 0600.
    pub fn save(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let Some(file) = self.file.clone() else {
            return Ok(());
        };
        let mut entries: Vec<(&PathBuf, &Entry)> = self.map.iter().collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.1.used));
        entries.truncate(MAX_ENTRIES);
        let mut out = String::with_capacity(entries.len() * 128);
        out.push_str(HEADER);
        out.push('\n');
        for (path, e) in entries {
            let Some(p) = path.to_str() else { continue };
            let s = &e.stamp;
            out.push_str(&format!(
                "{} {} {} {} {} {} {p}\n",
                e.sha, s.size, s.mtime_ns, s.ctime_ns, s.dev, s.ino
            ));
        }
        let dir = file.parent().unwrap_or(Path::new("."));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let tmp = dir.join(format!(".sha256-index.{}.tmp", std::process::id()));
        let result = (|| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(out.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &file)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        self.dirty = false;
        result
    }

    pub fn len(&mut self) -> usize {
        self.load();
        self.map.len()
    }

    pub fn is_empty(&mut self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "nirulink-index-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn an_unchanged_file_is_hashed_once_even_across_runs() {
        let d = tmpdir("once");
        let store = d.join("cache/nirulink/sha256-index");
        let a = d.join("a.txt");
        std::fs::write(&a, b"hello\n").unwrap();
        let mut ix = Index::at(Some(store.clone()));
        let (sha, stamp) = ix.sha256_path(&a).unwrap();
        assert_eq!(
            sha,
            "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        );
        assert_eq!(stamp.size, 6);
        assert_eq!(ix.sha256_path(&a).unwrap().0, sha);
        assert_eq!(ix.hashed, 1);
        ix.save().unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // A new process: the cache answers without reading the file.
        let mut ix = Index::at(Some(store.clone()));
        assert_eq!(ix.sha256_path(&a).unwrap().0, sha);
        assert_eq!(ix.hashed, 0);
        // Changed content (same size, new mtime): hashed again.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&a, b"HELLO\n").unwrap();
        let (sha2, _) = ix.sha256_path(&a).unwrap();
        assert_ne!(sha2, sha);
        assert_eq!(ix.hashed, 1);
        // Replaced by another file (a new inode): the stamp differs, so no
        // stale answer.
        let b = d.join("b.txt");
        std::fs::write(&b, b"hello\n").unwrap();
        std::fs::rename(&b, &a).unwrap();
        assert_eq!(ix.sha256_path(&a).unwrap().0, sha);
        assert_eq!(ix.hashed, 2);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_index_is_bounded_and_survives_garbage() {
        let d = tmpdir("bounded");
        let store = d.join("ix");
        let mut ix = Index::at(Some(store.clone()));
        let stamp = Stamp {
            size: 1,
            mtime_ns: 2,
            ctime_ns: 3,
            dev: 4,
            ino: 5,
        };
        for i in 0..MAX_ENTRIES + 10 {
            ix.insert(&d.join(format!("f{i}")), stamp, "a".repeat(64));
        }
        // Not stored: relative paths and names with a newline.
        ix.insert(Path::new("rel"), stamp, "b".repeat(64));
        ix.insert(&d.join("x\ny"), stamp, "b".repeat(64));
        ix.save().unwrap();
        let mut ix = Index::at(Some(store.clone()));
        assert_eq!(ix.len(), MAX_ENTRIES);
        // The newest survive.
        let newest = d.join(format!("f{}", MAX_ENTRIES + 9));
        assert!(ix.lookup(&newest, &stamp).is_some());
        assert!(ix.lookup(&d.join("f0"), &stamp).is_none());
        // A stale stamp is a miss.
        assert!(ix.lookup(&newest, &Stamp { ino: 6, ..stamp }).is_none());
        // Garbage lines and a wrong header are ignored, not fatal.
        std::fs::write(&store, "nirulink-sha256-index 1\nzz 1 2 3 4 5 /x\nshort\n").unwrap();
        assert_eq!(Index::at(Some(store.clone())).len(), 0);
        std::fs::write(&store, "something else\n").unwrap();
        assert_eq!(Index::at(Some(store.clone())).len(), 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn fifos_and_huge_sparse_files_are_not_read() {
        let d = tmpdir("special");
        let fifo = d.join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let mut ix = Index::at(None);
        // Returns at once (O_NONBLOCK), refused as not regular.
        assert!(ix.sha256_path(&fifo).is_err());
        let sparse = d.join("sparse");
        std::fs::File::create(&sparse)
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        let e = ix.sha256_path(&sparse).unwrap_err();
        assert!(e.to_string().contains("too large"), "{e}");
        assert_eq!(ix.hashed, 0);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
