use super::*;
use std::net::TcpListener;
use std::os::unix::fs::symlink;

/// A temporary folder of one test, removed when it goes out of scope
/// (also when the test fails).
struct TmpDir(PathBuf);

impl std::ops::Deref for TmpDir {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for TmpDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tmpdir(name: &str) -> TmpDir {
    let d = std::env::temp_dir().join(format!(
        "nirulink-files-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    TmpDir(d)
}

fn sha(data: &[u8]) -> String {
    index::hex(&Sha256::digest(data))
}

fn entry(path: &str, data: &[u8]) -> PathEntry {
    PathEntry {
        path: path.into(),
        sha256: sha(data),
        size: data.len() as u64,
    }
}

fn mkfifo(p: &Path) {
    let c = CString::new(p.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

#[test]
fn hostile_paths_are_refused_by_shape() {
    for ok in ["~/a", "~/Notes/x.md", "~/a b/c..d", "~/.config/x"] {
        assert!(rel_path(ok).is_ok(), "{ok}");
    }
    for bad in [
        "~",
        "~/",
        "/etc/passwd",
        "/home/u/x",
        "x.md",
        "~user/x",
        "~/../etc/passwd",
        "~/a/../../etc/passwd",
        "~/a/..",
        "~/./a",
        "~/a//b",
        "~/a/",
        "~/a\nb",
        "~/a\0b",
        "~/a\x1b[2J",
    ] {
        assert!(rel_path(bad).is_err(), "{bad:?}");
    }
    assert!(rel_path(&format!("~/{}", "a".repeat(5000))).is_err());
    assert!(is_hidden(".config/x") && is_hidden("a/.ssh/b") && !is_hidden("a/b.c"));
}

#[test]
fn the_source_sends_only_regular_files_inside_home() {
    let d = tmpdir("source");
    let home = d.join("home");
    std::fs::create_dir_all(home.join("sub")).unwrap();
    std::fs::write(home.join("note.md"), b"note").unwrap();
    std::fs::write(home.join("sub/deep.txt"), b"deep").unwrap();
    std::fs::write(d.join("outside.txt"), b"secret").unwrap();
    symlink("/etc/hostname", home.join("to-etc")).unwrap();
    symlink(d.join("outside.txt"), home.join("to-outside")).unwrap();
    symlink("../outside.txt", home.join("relative-out")).unwrap();
    symlink("/etc", home.join("etc-dir")).unwrap();
    symlink("note.md", home.join("inner-link")).unwrap();
    symlink(home.join("sub"), home.join("abs-inner-dir")).unwrap();
    symlink("/dev/null", home.join("devnull")).unwrap();
    symlink("loop", home.join("loop")).unwrap();
    mkfifo(&home.join("fifo"));
    File::create(home.join("huge"))
        .unwrap()
        .set_len(1 << 40)
        .unwrap();
    let cases: &[(&str, Result<&[u8], &str>)] = &[
        ("~/note.md", Ok(b"note")),
        ("~/sub/deep.txt", Ok(b"deep")),
        ("~/inner-link", Ok(b"note")),
        ("~/abs-inner-dir/deep.txt", Ok(b"deep")),
        ("~/../outside.txt", Err("unsafe path")),
        ("~/sub/../../outside.txt", Err("unsafe path")),
        ("/etc/passwd", Err("unsafe path")),
        ("~/to-etc", Err("outside the home folder")),
        ("~/to-outside", Err("outside the home folder")),
        ("~/relative-out", Err("outside the home folder")),
        ("~/etc-dir/passwd", Err("outside the home folder")),
        ("~/devnull", Err("outside the home folder")),
        ("~/fifo", Err("a fifo")),
        ("~/sub", Err("a folder")),
        ("~/loop", Err("")),
        ("~/missing", Err("missing")),
    ];
    for (path, want) in cases {
        match (open_source(&home, path), want) {
            (Ok(mut s), Ok(data)) => {
                let mut got = Vec::new();
                s.file.read_to_end(&mut got).unwrap();
                assert_eq!(&got[..], *data, "{path}");
            }
            (Err(e), Err(w)) => assert!(e.contains(w), "{path}: {e}"),
            (Ok(_), Err(w)) => panic!("{path} was opened, wanted {w}"),
            (Err(e), Ok(_)) => panic!("{path} refused: {e}"),
        }
    }
    // A device (no mknod without root): /dev as the home folder.
    let e = open_source(Path::new("/dev"), "~/null").err().unwrap();
    assert_eq!(e, "a device");
    // The huge sparse file opens (it is regular) but is never hashed: it
    // stays listed with its size and no sha256, so the target names the cap.
    let mut paths: Vec<PathEntry> = [
        "~/note.md",
        "~/note.md",
        "~/huge",
        "~/fifo",
        "~/to-etc",
        "~/../outside.txt",
    ]
    .iter()
    .map(|p| PathEntry {
        path: p.to_string(),
        sha256: "forged".into(),
        size: 1,
    })
    .collect();
    let mut ix = Index::at(None);
    let dropped = complete_paths(&home, &mut paths, &mut ix);
    assert_eq!(
        paths,
        vec![
            entry("~/note.md", b"note"),
            PathEntry {
                path: "~/huge".into(),
                sha256: String::new(),
                size: 1 << 40
            }
        ]
    );
    assert_eq!(
        dropped.iter().map(|d| d.0.as_str()).collect::<Vec<_>>(),
        vec!["~/fifo", "~/to-etc", "~/../outside.txt"]
    );
    assert_eq!(ix.hashed, 1);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn conflict_folder_names() {
    let home = Path::new("/h");
    assert_eq!(
        conflict_path(home, "void3", "Notes/x.md", 1),
        PathBuf::from("/h/Downloads/handoff/void3/Notes/x.md")
    );
    assert_eq!(
        conflict_path(home, "void3", "Notes/x.md", 2),
        PathBuf::from("/h/Downloads/handoff/void3/Notes/x (2).md")
    );
    assert_eq!(
        conflict_path(home, "void3", "Makefile", 3),
        PathBuf::from("/h/Downloads/handoff/void3/Makefile (3)")
    );
    assert_eq!(
        conflict_path(home, "void3", ".config/app/.rc", 2),
        PathBuf::from("/h/Downloads/handoff/void3/.config/app/.rc (2)")
    );
    assert_eq!(
        conflict_path(home, "void3", "a.tar.gz", 2),
        PathBuf::from("/h/Downloads/handoff/void3/a.tar (2).gz")
    );
    // The source's name cannot climb out or hide.
    assert_eq!(folder_name("../../etc"), "_.._etc");
    assert_eq!(folder_name(".hidden"), "hidden");
    assert_eq!(folder_name("a/b c"), "a_b_c");
    assert_eq!(folder_name(""), "peer");
    assert_eq!(folder_name("..."), "peer");
    assert_eq!(folder_name(&"x".repeat(300)).len(), 64);
    assert_eq!(
        tilde(home, Path::new("/h/Downloads/x")),
        "~/Downloads/x".to_string()
    );
    assert_eq!(tilde(home, Path::new("/etc/x")), "/etc/x".to_string());
}

#[test]
fn the_target_fetches_only_what_it_lacks_and_never_overwrites() {
    let d = tmpdir("check");
    let home = d.join("home");
    std::fs::create_dir_all(home.join("Notes")).unwrap();
    std::fs::write(home.join("Notes/same.md"), b"same").unwrap();
    std::fs::write(home.join("Notes/changed.md"), b"mine").unwrap();
    std::fs::write(home.join("Notes/twice.md"), b"mine too").unwrap();
    let hc = conflict_path(&home, "void3", "Notes/twice.md", 1);
    std::fs::create_dir_all(hc.parent().unwrap()).unwrap();
    // An earlier handoff left another version there; and one equal copy.
    std::fs::write(&hc, b"older").unwrap();
    let eq = conflict_path(&home, "void3", "Notes/earlier.md", 1);
    std::fs::write(&eq, b"theirs").unwrap();
    std::fs::write(home.join("Notes/earlier.md"), b"mine").unwrap();
    symlink("/nonexistent", home.join("dangling")).unwrap();
    let paths = vec![
        entry("~/Notes/same.md", b"same"),
        entry("~/Notes/changed.md", b"theirs"),
        entry("~/Notes/new.md", b"new"),
        entry("~/.config/app/rc", b"rc"),
        entry("~/Notes/twice.md", b"newest"),
        entry("~/Notes/earlier.md", b"theirs"),
        entry("~/dangling", b"x"),
        entry("~/../escape", b"x"),
        PathEntry {
            path: "~/big.iso".into(),
            sha256: sha(b"x"),
            size: 300 << 20,
        },
        PathEntry {
            path: "~/nosha".into(),
            sha256: String::new(),
            size: 3,
        },
    ];
    let mut ix = Index::at(None);
    let plan = check(&paths, &home, "void3", DEFAULT_MAX_BYTES, true, &mut ix);
    let got: Vec<(&str, String)> = plan
        .iter()
        .map(|p| {
            (
                p.entry.path.as_str(),
                match &p.action {
                    Action::Same { location, conflict } => {
                        format!("same {} {conflict}", tilde(&home, location))
                    }
                    Action::Fetch { dest, conflict } => {
                        format!("fetch {} {conflict}", tilde(&home, dest))
                    }
                    Action::Skip(why) => format!("skip {why}"),
                },
            )
        })
        .collect();
    let want = vec![
        ("~/Notes/same.md", "same ~/Notes/same.md false"),
        (
            "~/Notes/changed.md",
            "fetch ~/Downloads/handoff/void3/Notes/changed.md true",
        ),
        ("~/Notes/new.md", "fetch ~/Notes/new.md false"),
        (
            "~/.config/app/rc",
            "fetch ~/Downloads/handoff/void3/.config/app/rc true",
        ),
        (
            "~/Notes/twice.md",
            "fetch ~/Downloads/handoff/void3/Notes/twice (2).md true",
        ),
        (
            "~/Notes/earlier.md",
            "same ~/Downloads/handoff/void3/Notes/earlier.md true",
        ),
        (
            "~/dangling",
            "fetch ~/Downloads/handoff/void3/dangling true",
        ),
        (
            "~/../escape",
            "skip unsafe path (a `.`, `..` or empty part)",
        ),
        (
            "~/big.iso",
            "skip 300 MB is over the --max-size cap (200 MB, with the files before it)",
        ),
        ("~/nosha", "skip the source gave no sha256 for it"),
    ];
    assert_eq!(
        got.iter()
            .map(|(a, b)| (*a, b.as_str()))
            .collect::<Vec<_>>(),
        want
    );
    // The cap counts what is fetched: 10 bytes cap, files of 6 and 3 fit,
    // the next one of 6 does not.
    let small = vec![
        entry("~/a", b"aaaaaa"),
        entry("~/b", b"bbb"),
        entry("~/c", b"cccccc"),
    ];
    let plan = check(&small, &home, "void3", 10, true, &mut ix);
    assert!(matches!(plan[0].action, Action::Fetch { .. }));
    assert!(matches!(plan[1].action, Action::Fetch { .. }));
    assert!(matches!(&plan[2].action, Action::Skip(w) if w.contains("--max-size")));
    // A phase-1 source sends no files: named, not attempted.
    let plan = check(&small[..1], &home, "void3", 10, false, &mut ix);
    assert!(matches!(&plan[0].action, Action::Skip(w) if w.contains("older NIRULINK")));
    std::fs::remove_dir_all(&d).unwrap();
}

/// Serve `offered` from `home` on a loopback listener; returns its address.
fn source(
    home: PathBuf,
    offered: Vec<PathEntry>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<SendStats>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let get = match proto::read_frame::<_, Message>(&mut s, 1 << 20).unwrap() {
            Message::Get(g) => g,
            m => panic!("{m:?}"),
        };
        serve_get(&s, &get, &offered, &home).unwrap()
    });
    (addr, t)
}

/// A hand-written source: reads the GET, then runs `script`.
fn liar(
    script: impl FnOnce(&mut TcpStream, Get) + Send + 'static,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let get = match proto::read_frame::<_, Message>(&mut s, 1 << 20).unwrap() {
            Message::Get(g) => g,
            m => panic!("{m:?}"),
        };
        script(&mut s, get);
    });
    (addr, t)
}

fn connect(addr: std::net::SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    s
}

/// Leftover `.part` files anywhere under `dir`.
fn parts(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            } else if p.to_string_lossy().ends_with(".part") {
                out.push(p);
            }
        }
    }
    out
}

#[test]
fn files_move_over_loopback_with_their_time_and_safe_modes() {
    let d = tmpdir("loopback");
    let (src, dst) = (d.join("src"), d.join("dst"));
    std::fs::create_dir_all(src.join("Notes")).unwrap();
    std::fs::create_dir_all(dst.join("Notes")).unwrap();
    let text: Vec<u8> = (0..200_000)
        .flat_map(|i| format!("line {i} of the notes\n").into_bytes())
        .collect();
    let mut noise = vec![0u8; 3 << 20];
    let mut x = 0x2545_f491_4f6c_dd1du64;
    for b in noise.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    std::fs::write(src.join("Notes/big.txt"), &text).unwrap();
    // Exactly 8 decoder buffers of compressible data: the frame ends on a
    // full output buffer.
    let even: Vec<u8> = text.iter().copied().take(8 * CHUNK).collect();
    std::fs::write(src.join("even.txt"), &even).unwrap();
    std::fs::write(src.join("noise.bin"), &noise).unwrap();
    std::fs::write(src.join("Notes/changed.md"), b"theirs").unwrap();
    std::fs::write(dst.join("Notes/changed.md"), b"mine").unwrap();
    std::fs::write(src.join("empty"), b"").unwrap();
    std::fs::write(src.join("run.sh"), b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(src.join("run.sh"), std::fs::Permissions::from_mode(0o6777)).unwrap();
    std::fs::set_permissions(
        src.join("noise.bin"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    std::fs::write(src.join("gone.txt"), b"soon gone").unwrap();
    // A fixed modification time, to see it kept.
    let when = std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123_456_789);
    File::options()
        .write(true)
        .open(src.join("Notes/big.txt"))
        .unwrap()
        .set_modified(when)
        .unwrap();

    let mut offered: Vec<PathEntry> = [
        "~/Notes/big.txt",
        "~/noise.bin",
        "~/Notes/changed.md",
        "~/empty",
        "~/run.sh",
        "~/gone.txt",
        "~/even.txt",
    ]
    .iter()
    .map(|p| PathEntry {
        path: p.to_string(),
        ..Default::default()
    })
    .collect();
    let mut ix = Index::at(None);
    assert!(complete_paths(&src, &mut offered, &mut ix).is_empty());
    let mut tix = Index::at(None);
    let plan = check(&offered, &dst, "void3", DEFAULT_MAX_BYTES, true, &mut tix);
    // Gone between the snapshot and the GET.
    std::fs::remove_file(src.join("gone.txt")).unwrap();

    let (addr, t) = source(src.clone(), offered.clone());
    let mut s = connect(addr);
    let mut events = Vec::new();
    let report = fetch(&mut s, &plan, DEFAULT_MAX_BYTES, &mut tix, &mut |e| {
        events.push(e.clone())
    })
    .unwrap();
    let stats = t.join().unwrap();
    assert_eq!(stats.sent, 6);
    assert_eq!(stats.refused, 1);
    let ok: Vec<String> = report
        .results
        .iter()
        .filter_map(|(_, r)| r.as_ref().ok().map(|p| tilde(&dst, p)))
        .collect();
    assert_eq!(
        ok,
        vec![
            "~/Notes/big.txt",
            "~/noise.bin",
            "~/Downloads/handoff/void3/Notes/changed.md",
            "~/empty",
            "~/run.sh",
            "~/even.txt"
        ]
    );
    assert_eq!(std::fs::read(dst.join("even.txt")).unwrap(), even);
    let failed: Vec<&String> = report
        .results
        .iter()
        .filter_map(|(_, r)| r.as_ref().err())
        .collect();
    assert_eq!(failed.len(), 1);
    assert!(failed[0].contains("missing"), "{failed:?}");
    assert_eq!(std::fs::read(dst.join("Notes/big.txt")).unwrap(), text);
    assert_eq!(std::fs::read(dst.join("noise.bin")).unwrap(), noise);
    assert_eq!(
        std::fs::read(dst.join("Notes/changed.md")).unwrap(),
        b"mine"
    );
    assert_eq!(
        std::fs::read(dst.join("Downloads/handoff/void3/Notes/changed.md")).unwrap(),
        b"theirs"
    );
    assert_eq!(std::fs::read(dst.join("empty")).unwrap(), b"");
    let m = std::fs::metadata(dst.join("Notes/big.txt")).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec()), (1_700_000_000, 123_456_789));
    // Exec kept, set-id and group/other write dropped.
    assert_eq!(
        std::fs::metadata(dst.join("run.sh")).unwrap().mode() & 0o7777,
        0o755
    );
    // Group and other write dropped.
    assert_eq!(
        std::fs::metadata(dst.join("noise.bin")).unwrap().mode() & 0o777,
        0o644
    );
    // Text compresses; the wire carries far less than the bytes.
    assert!(report.wire < report.bytes, "{report:?}");
    assert!(parts(&dst).is_empty());
    assert!(events
        .iter()
        .any(|e| matches!(e, FetchEvent::Failed { path, .. } if path == "~/gone.txt")));
    // The written files are in the index: a second check hashes nothing
    // and finds everything in place.
    let before = tix.hashed;
    std::fs::write(src.join("gone.txt"), b"soon gone").unwrap();
    let again = check(&offered, &dst, "void3", DEFAULT_MAX_BYTES, true, &mut tix);
    assert_eq!(tix.hashed, before);
    assert_eq!(
        again
            .iter()
            .filter(|p| matches!(p.action, Action::Same { .. }))
            .count(),
        6
    );
    std::fs::remove_dir_all(&d).unwrap();
}

fn compress(data: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(data, 1).unwrap()
}

fn start(id: u32, path: &str, size: u64) -> Message {
    Message::FileStart(FileStart {
        id,
        path: path.into(),
        size,
        mode: 0o644,
        compression: "zstd".into(),
        ..Default::default()
    })
}

fn end(id: u32) -> Message {
    Message::FileEnd(FileEnd {
        id,
        ok: true,
        error: String::new(),
    })
}

fn run_liar(
    name: &str,
    offered: &[PathEntry],
    max: u64,
    script: impl FnOnce(&mut TcpStream, Get) + Send + 'static,
) -> (TmpDir, FetchReport) {
    let d = tmpdir(name);
    let mut ix = Index::at(None);
    let plan = check(offered, &d, "liar", max, true, &mut ix);
    assert!(plan
        .iter()
        .all(|p| matches!(p.action, Action::Fetch { .. })));
    let (addr, t) = liar(script);
    let mut s = connect(addr);
    let report = fetch(&mut s, &plan, max, &mut ix, &mut |_| {}).unwrap();
    drop(s);
    t.join().unwrap();
    assert!(parts(&d).is_empty(), "{:?}", parts(&d));
    (d, report)
}

fn outcome(r: &FetchReport) -> Vec<Result<(), String>> {
    r.results
        .iter()
        .map(|(_, r)| r.as_ref().map(|_| ()).map_err(|e| e.clone()))
        .collect()
}

#[test]
fn a_lying_source_cannot_grow_a_file_or_pass_the_cap() {
    // It announces 10 bytes (as the snapshot said) and streams 5 MB of
    // zeros: the file fails at 10 bytes, the next file still arrives.
    let offered = [entry("~/small", b"0123456789"), entry("~/ok", b"fine")];
    let (d, r) = run_liar("grow", &offered, DEFAULT_MAX_BYTES, |s, _| {
        let w = |s: &mut TcpStream, m: &Message| proto::write_frame(s, m).unwrap();
        w(s, &start(1, "~/small", 10));
        let bomb = compress(&vec![0u8; 5 << 20]);
        proto::write_data(s, 1, &bomb).unwrap();
        w(s, &end(1));
        w(s, &start(2, "~/ok", 4));
        proto::write_data(s, 2, &compress(b"fine")).unwrap();
        w(s, &end(2));
        w(s, &Message::FilesDone(FilesDone { v: 1 }));
    });
    assert_eq!(
        outcome(&r),
        vec![Err("more data than its size".into()), Ok(())]
    );
    assert!(!d.join("small").exists());
    assert_eq!(std::fs::read(d.join("ok")).unwrap(), b"fine");

    // It claims a size other than the snapshot's.
    let (d, r) = run_liar("size", &offered[..1], DEFAULT_MAX_BYTES, |s, _| {
        proto::write_frame(s, &start(1, "~/small", 1 << 30)).unwrap();
        proto::write_data(s, 1, &compress(b"x")).unwrap();
        proto::write_frame(s, &end(1)).unwrap();
        proto::write_frame(s, &Message::FilesDone(FilesDone { v: 1 })).unwrap();
    });
    assert_eq!(
        outcome(&r),
        vec![Err("its size differs from the snapshot".into())]
    );
    assert!(!d.join("small").exists());

    // Other content than the snapshot's (same size): the sha256 differs.
    let (d, r) = run_liar("sha", &offered[..1], DEFAULT_MAX_BYTES, |s, _| {
        proto::write_frame(s, &start(1, "~/small", 10)).unwrap();
        proto::write_data(s, 1, &compress(b"9876543210")).unwrap();
        proto::write_frame(s, &end(1)).unwrap();
        proto::write_frame(s, &Message::FilesDone(FilesDone { v: 1 })).unwrap();
    });
    assert_eq!(
        outcome(&r),
        vec![Err("its sha256 differs from the snapshot".into())]
    );
    assert!(!d.join("small").exists());

    // Endless compressed padding (empty zstd frames) for a 10-byte file:
    // stopped by the bound on the wire bytes, not by the source.
    let (_, r) = run_liar("wire", &offered[..1], DEFAULT_MAX_BYTES, |s, _| {
        proto::write_frame(s, &start(1, "~/small", 10)).unwrap();
        let empty = compress(b"");
        let whole = (64 << 10) / empty.len() * empty.len();
        let chunk: Vec<u8> = empty.iter().cycle().take(whole).copied().collect();
        for _ in 0..64 {
            if proto::write_data(s, 1, &chunk).is_err() {
                return;
            }
        }
    });
    assert_eq!(
        outcome(&r),
        vec![Err("the source sent more than it announced".into())]
    );
}

#[test]
fn the_cap_holds_against_a_source_that_ignores_it() {
    // Cap 1 MB; the snapshot lists two files of 600 KB: the target asks
    // only for the first. The liar starts both anyway.
    let a = vec![b'a'; 600 << 10];
    let offered = [entry("~/a", &a), entry("~/b", &a)];
    let d = tmpdir("cap");
    let mut ix = Index::at(None);
    let plan = check(&offered, &d, "liar", 1 << 20, true, &mut ix);
    assert!(matches!(plan[0].action, Action::Fetch { .. }));
    assert!(matches!(&plan[1].action, Action::Skip(w) if w.contains("--max-size")));
    let (addr, t) = liar(move |s, get| {
        assert_eq!(get.files.len(), 1);
        assert_eq!(get.max_bytes, 600 << 10);
        let c = compress(&a);
        proto::write_frame(s, &start(1, "~/a", a.len() as u64)).unwrap();
        proto::write_data(s, 1, &c).unwrap();
        proto::write_frame(s, &end(1)).unwrap();
        let _ = proto::write_frame(s, &start(2, "~/b", a.len() as u64));
        let _ = proto::write_data(s, 2, &c);
    });
    let mut s = connect(addr);
    let r = fetch(&mut s, &plan, 1 << 20, &mut ix, &mut |_| {}).unwrap();
    drop(s);
    t.join().unwrap();
    assert_eq!(outcome(&r), vec![Ok(())]);
    assert!(!d.join("b").exists());
    assert!(parts(&d).is_empty());
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_broken_stream_fails_its_file_and_a_lost_connection_leaves_nothing_half() {
    let offered = [
        entry("~/one", b"first file"),
        entry("~/two", b"second file"),
        entry("~/three", b"third file"),
    ];
    let (d, r) = run_liar("broken", &offered, DEFAULT_MAX_BYTES, |s, _| {
        let w = |s: &mut TcpStream, m: &Message| proto::write_frame(s, m).unwrap();
        // 1: garbage instead of zstd. 2: fine, interleaved with 1 and 3.
        // 3: half a stream, then the connection drops.
        w(s, &start(1, "~/one", 10));
        w(s, &start(2, "~/two", 11));
        proto::write_data(s, 1, b"this is not zstd at all").unwrap();
        let c2 = compress(b"second file");
        proto::write_data(s, 2, &c2[..4]).unwrap();
        w(s, &start(3, "~/three", 10));
        let c3 = compress(b"third file");
        proto::write_data(s, 3, &c3[..c3.len() / 2]).unwrap();
        proto::write_data(s, 2, &c2[4..]).unwrap();
        w(s, &end(1));
        w(s, &end(2));
        // Dropping the stream here: the connection is lost mid-file.
    });
    let o = outcome(&r);
    assert!(
        o[0].as_ref().unwrap_err().starts_with("broken stream"),
        "{o:?}"
    );
    assert_eq!(o[1], Ok(()));
    assert!(o[2].as_ref().unwrap_err().contains("connection"), "{o:?}");
    assert!(!d.join("one").exists() && !d.join("three").exists());
    assert_eq!(std::fs::read(d.join("two")).unwrap(), b"second file");

    // Data for a file that was never started ends the transfer; the
    // files already done stay.
    let (d, r) = run_liar("unknown", &offered[..2], DEFAULT_MAX_BYTES, |s, _| {
        proto::write_frame(s, &start(1, "~/one", 10)).unwrap();
        proto::write_data(s, 1, &compress(b"first file")).unwrap();
        proto::write_frame(s, &end(1)).unwrap();
        proto::write_data(s, 99, b"x").unwrap();
    });
    let o = outcome(&r);
    assert_eq!(o[0], Ok(()));
    assert!(o[1].as_ref().unwrap_err().contains("not started"), "{o:?}");
    assert_eq!(std::fs::read(d.join("one")).unwrap(), b"first file");

    // A file that appears at the destination while it arrives is kept,
    // and the new one is not forced over it.
    let (d, r) = run_liar("race", &offered[..1], DEFAULT_MAX_BYTES, |s, _| {
        proto::write_frame(s, &start(1, "~/one", 10)).unwrap();
        proto::write_data(s, 1, &compress(b"first file")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        proto::write_frame(s, &end(1)).unwrap();
        proto::write_frame(s, &Message::FilesDone(FilesDone { v: 1 })).unwrap();
    });
    // (the race itself is played below, without a source)
    assert_eq!(outcome(&r), vec![Ok(())]);
    let start_msg = FileStart {
        id: 9,
        size: 1,
        mode: 0o644,
        ..Default::default()
    };
    let mut sink = Sink::create(&d.join("raced"), 9, &start_msg, &sha(b"z")).unwrap();
    sink.feed(&compress(b"z")).unwrap();
    std::fs::write(d.join("raced"), b"someone else's").unwrap();
    let why = sink.finish().expect_err("replaced a file");
    sink.discard();
    assert!(why.contains("appeared"), "{why}");
    assert_eq!(std::fs::read(d.join("raced")).unwrap(), b"someone else's");
    assert!(parts(&d).is_empty());
}

#[test]
fn a_source_serves_only_its_snapshot() {
    let d = tmpdir("only");
    std::fs::write(d.join("listed"), b"listed").unwrap();
    std::fs::write(d.join("secret"), b"not listed").unwrap();
    let offered = vec![entry("~/listed", b"listed")];
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let home = d.clone();
    let t = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let get = Get {
            v: 1,
            max_bytes: 1 << 20,
            files: vec![
                GetFile {
                    id: 1,
                    path: "~/secret".into(),
                },
                GetFile {
                    id: 2,
                    path: "~/../etc/passwd".into(),
                },
                GetFile {
                    id: 3,
                    path: "~/listed".into(),
                },
                GetFile {
                    id: 4,
                    path: "~/listed".into(),
                },
            ],
        };
        serve_get(&s, &get, &offered, &home).unwrap()
    });
    let mut s = connect(addr);
    let mut ends = Vec::new();
    let mut data = 0;
    loop {
        match proto::read_any(&mut s, 1 << 20).unwrap() {
            Frame::Message(Message::FileEnd(e)) => ends.push((e.id, e.ok, e.error)),
            Frame::Message(Message::FilesDone(_)) => break,
            Frame::Data { id, .. } => {
                assert_eq!(id, 3);
                data += 1;
            }
            Frame::Message(Message::FileStart(f)) => assert_eq!(f.id, 3),
            m => panic!("{m:?}"),
        }
    }
    let stats = t.join().unwrap();
    assert!(data >= 1);
    ends.sort();
    assert_eq!(
        ends,
        vec![
            (1, false, "not in the snapshot".to_string()),
            (2, false, "not in the snapshot".to_string()),
            (3, true, String::new()),
            (4, false, "not in the snapshot".to_string()),
        ]
    );
    assert_eq!((stats.sent, stats.refused), (1, 3));
    std::fs::remove_dir_all(&d).unwrap();
}
