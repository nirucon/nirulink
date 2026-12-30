//! End to end, "continue where you were": two `nirulink serve` on loopback,
//! each on its own private Xvfb with its own fake LocalAPI (the other is a
//! paired, online peer), home and runtime directory.
//!
//! Machine A (the source) runs a fake NIRUAMP and a fake NIRUNOTE (contract
//! sockets) and a fake browser host with one tab. Machine B (the target)
//! has a private D-Bus with a fake notification server, a fake player, and
//! fake `xdg-open`, `nirunote` and `niruamp` programs on its PATH that write
//! down how they were started. Input is made with `xdotool` on each Xvfb;
//! the idle threshold is 1.5 s (`NIRULINK_TEST_IDLE_MS`, loopback only).
//!
//!   NIRULINK_CONTINUE_DISPLAYS=":118 :119" cargo test --release --test continue_e2e -- --ignored --nocapture
#[path = "../nirulink-browser/tests/common/mod.rs"]
mod browser_common;
mod common;

use browser_common::{kill_leftovers, wait, xvfb, Group, Profile};
use common::*;
use nirulink::dbus::{self, Bus, Outgoing, Writer};
use nirulink_proto::browser::{
    self as pb, BrowserApp, BrowserTab, BrowserWindow, Request, WindowEntry,
};
use nirulink_proto::contract::{self, Dump, Handler, Restore, WindowState};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IDLE_MS: u64 = 1500;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn proc_status(pid: u32, key: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(0)
}

fn root(name: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("nirulink-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Move the pointer on `display`: input, as far as the X server goes.
fn input(display: &str) {
    static N: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(10);
    let n = N.fetch_add(7, std::sync::atomic::Ordering::SeqCst) % 500 + 10;
    let st = Command::new("xdotool")
        .args(["mousemove", &n.to_string(), &(n + 3).to_string()])
        .env("DISPLAY", display)
        .status()
        .expect("xdotool");
    assert!(st.success());
}

// ------------------------------------------------------------- fake apps

/// A contract app whose dump the test sets; it records what it is told.
#[derive(Clone, Default)]
struct FakeApp {
    dump: Arc<Mutex<Dump>>,
    restores: Arc<Mutex<Vec<Restore>>>,
    dones: Arc<Mutex<Vec<bool>>>,
}

impl Handler for FakeApp {
    fn dump(&self) -> Dump {
        self.dump.lock().unwrap().clone()
    }
    fn restore(&self, r: Restore) -> Result<Vec<u32>, String> {
        self.restores.lock().unwrap().push(r);
        Ok(Vec::new())
    }
    fn done(&self, d: &contract::Done) {
        self.dones.lock().unwrap().push(d.pause);
    }
}

fn player(title: &str, path: &str, position: f64) -> Dump {
    Dump {
        app: "niruamp".into(),
        windows: vec![WindowState {
            wid: 0,
            state: json!({
                "v": 1,
                "current": {"source": "local", "path": path, "url": path, "id": path,
                            "title": title, "artist": "Band"},
                "position": position, "playing": true, "volume": 80,
                "queue": [], "later_queue": [], "play_context": [], "context_index": 0,
            }),
        }],
        paths: vec![path.to_string()],
    }
}

/// The fake browser host: one window with the tabs the test sets.
fn fake_browser(run: &Path, tabs: Arc<Mutex<Vec<BrowserTab>>>) {
    let dir = run.join("nirulink-browser");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join(format!("{}.sock", std::process::id()));
    let l = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { break };
            let Ok(req) = nirulink_proto::read_frame::<_, Request>(&mut s, 1 << 20) else {
                continue;
            };
            if let Request::Dump { .. } = req {
                let app = BrowserApp {
                    app: "browser".into(),
                    v: pb::VERSION,
                    browser: "Helium 0.23".into(),
                    pid: std::process::id(),
                    windows: vec![WindowEntry {
                        wid: None,
                        state: BrowserWindow {
                            state: "normal".into(),
                            focused: true,
                            title: "x".into(),
                            tabs: tabs.lock().unwrap().clone(),
                            ..Default::default()
                        },
                    }],
                    error: None,
                };
                let _ = nirulink_proto::write_frame(&mut s, &app);
            }
        }
    });
}

fn tab(url: &str, title: &str) -> BrowserTab {
    BrowserTab {
        url: url.into(),
        title: title.into(),
        active: true,
        ..Default::default()
    }
}

// ------------------------------------------------- fake notification server

#[derive(Clone, Debug)]
struct Note {
    id: u32,
    summary: String,
    body: String,
    actions: Vec<String>,
}

/// Owns `org.freedesktop.Notifications` on the private bus and records
/// every notification; the test plays the user with `invoke` and `close`.
struct Notifier {
    notes: Arc<Mutex<Vec<Note>>>,
    out: Mutex<Bus>,
}

impl Notifier {
    fn start(address: &str) -> Self {
        let mut bus = Bus::connect(address).unwrap();
        let mut w = Writer::default();
        w.string(dbus::NOTIFICATIONS);
        w.u32(4);
        bus.call(&Outgoing {
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            member: "RequestName",
            destination: "org.freedesktop.DBus",
            signature: "su",
            body: &w.buf,
            ..Default::default()
        })
        .unwrap();
        let out = bus.try_clone(1_000_000).unwrap();
        let notes: Arc<Mutex<Vec<Note>>> = Arc::default();
        let n = Arc::clone(&notes);
        let mut reply = bus.try_clone(2_000_000).unwrap();
        bus.set_timeout(None).unwrap();
        std::thread::spawn(move || {
            while let Ok(m) = bus.read() {
                if m.kind == dbus::METHOD_CALL {
                    answer(&mut reply, &n, &m);
                }
            }
        });
        Self {
            notes,
            out: Mutex::new(out),
        }
    }

    fn signal(&self, member: &str, id: u32, action: Option<&str>) {
        let mut w = Writer::default();
        w.u32(id);
        let sig = match action {
            Some(a) => {
                w.string(a);
                "us"
            }
            None => {
                w.u32(2);
                "uu"
            }
        };
        self.out
            .lock()
            .unwrap()
            .send(&Outgoing {
                kind: dbus::SIGNAL,
                path: dbus::NOTIFICATIONS_PATH,
                interface: dbus::NOTIFICATIONS,
                member,
                signature: sig,
                body: &w.buf,
                ..Default::default()
            })
            .unwrap();
    }

    fn invoke(&self, id: u32) {
        self.signal("ActionInvoked", id, Some("continue"));
    }

    fn close(&self, id: u32) {
        self.signal("NotificationClosed", id, None);
    }

    fn all(&self) -> Vec<Note> {
        self.notes.lock().unwrap().clone()
    }
}

/// The fake server's answer to a method call: `Notify` is recorded.
fn answer(reply: &mut Bus, n: &Mutex<Vec<Note>>, m: &dbus::Message) {
    let mut body = Writer::default();
    let mut sig = "";
    if m.member == "Notify" {
        let mut r = m.reader();
        let _app = r.string();
        let _replaces = r.u32();
        let _icon = r.string();
        let summary = r.string().unwrap_or_default();
        let text = r.string().unwrap_or_default();
        let actions = r.strings().unwrap_or_default();
        let id = {
            let mut notes = n.lock().unwrap();
            let id = notes.len() as u32 + 1;
            notes.push(Note {
                id,
                summary,
                body: text,
                actions,
            });
            id
        };
        body.u32(id);
        sig = "u";
    }
    let _ = reply.send(&Outgoing {
        kind: dbus::METHOD_RETURN,
        destination: &m.sender,
        reply_serial: Some(m.serial),
        signature: sig,
        body: &body.buf,
        ..Default::default()
    });
}

fn private_bus(root: &Path) -> (Group, String) {
    use std::os::unix::process::CommandExt;
    let sock = root.join("bus");
    let conf = root.join("bus.conf");
    std::fs::write(
        &conf,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            sock.display()
        ),
    )
    .unwrap();
    let child = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", conf.display()))
        .arg("--nofork")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("dbus-daemon");
    wait("the private bus", 10, || sock.exists());
    (Group(child), format!("unix:path={}", sock.display()))
}

// ------------------------------------------------------------------- sides

struct Side {
    p: Profile,
    port: u16,
    peer_port: u16,
    api: FakeLocalApi,
    bus: String,
    bin: PathBuf,
    serve: Option<Group>,
    log: PathBuf,
}

impl Side {
    fn new(root: &Path, name: &str, display: &str, ids: (&'static str, &'static str)) -> Self {
        let p = Profile::new(root, name, display);
        let api_dir = root.join(name).join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        let (id, peer) = ids;
        let api = FakeLocalApi::start(
            &api_dir,
            Answers {
                status: status_json(id, &[(peer, peer, "100.64.0.2", true)]),
                whois: Some(whois_json(peer, LOGIN, &[])),
            },
        );
        let cfg = p.home.join(".config/nirulink");
        std::fs::create_dir_all(&cfg).unwrap();
        let short = if peer == "nSIDEA" { "a" } else { "b" };
        std::fs::write(cfg.join("trusted"), format!("{peer} name={short}\n")).unwrap();
        let bin = root.join(name).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        Self {
            log: root.join(format!("{name}-serve.log")),
            p,
            port: free_port(),
            peer_port: 0,
            api,
            bus: "disabled:".into(),
            bin,
            serve: None,
        }
    }

    /// A program on this side's PATH that writes how it was started (its
    /// arguments, and the restore file it was handed) to `<name>.log`.
    fn fake_program(&self, name: &str) {
        let path = self.bin.join(name);
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\n{{ echo \"$*\"; [ -n \"$NIRULINK_RESTORE\" ] && cat \"$NIRULINK_RESTORE\"; echo; }} >> '{}'\n",
                self.bin.join(format!("{name}.log")).display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn ran(&self, name: &str) -> String {
        std::fs::read_to_string(self.bin.join(format!("{name}.log"))).unwrap_or_default()
    }

    fn start(&mut self) {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new(env!("CARGO_BIN_EXE_nirulink"));
        c.arg("serve");
        self.p.env(&mut c);
        c.env("XDG_STATE_HOME", self.p.home.join(".local/state"))
            .env("NIRULINK_LOCALAPI_SOCKET", &self.api.path)
            .env("NIRULINK_TEST_BIND", format!("127.0.0.1:{}", self.port))
            .env(
                "NIRULINK_TEST_PEER",
                format!("127.0.0.1:{}", self.peer_port),
            )
            .env("NIRULINK_TEST_IDLE_MS", IDLE_MS.to_string())
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()));
        let log = std::fs::File::create(&self.log).unwrap();
        c.stdout(Stdio::null()).stderr(log).process_group(0);
        self.serve = Some(Group(c.spawn().unwrap()));
        wait("serve listening", 10, || {
            self.says().contains("listening on")
        });
    }

    fn pid(&self) -> u32 {
        self.serve.as_ref().unwrap().0.id()
    }

    fn says(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn app_socket(&self, pid: u32) -> PathBuf {
        self.p.run.join("nirulink/app").join(format!("{pid}.sock"))
    }

    fn config(&self, text: &str) {
        std::fs::write(self.p.home.join(".config/nirulink/config"), text).unwrap();
    }
}

fn displays() -> (String, String) {
    let d = std::env::var("NIRULINK_CONTINUE_DISPLAYS").unwrap_or_else(|_| ":118 :119".into());
    let mut d = d.split_whitespace().map(String::from);
    (d.next().unwrap(), d.next().unwrap())
}

#[test]
#[ignore = "needs Xvfb, xdotool and dbus-daemon"]
fn the_target_offers_to_continue_and_continues_on_request() {
    let (da, db) = displays();
    let root = root("continue-e2e");
    let marker = root.to_string_lossy().into_owned();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _xa = xvfb(&da);
        let _xb = xvfb(&db);
        let (_bus, address) = private_bus(&root);
        let notifier = Notifier::start(&address);
        let mut a = Side::new(&root, "a", &da, ("nSIDEA", "nSIDEB"));
        let mut b = Side::new(&root, "b", &db, ("nSIDEB", "nSIDEA"));
        a.peer_port = b.port;
        b.peer_port = a.port;
        b.bus = address.clone();
        for p in ["xdg-open", "nirunote", "niruamp"] {
            b.fake_program(p);
        }

        // A: a track, a note and a tab, with their files.
        std::fs::create_dir_all(a.p.home.join("Music")).unwrap();
        std::fs::create_dir_all(a.p.home.join("Notes")).unwrap();
        std::fs::write(a.p.home.join("Music/song.flac"), vec![7u8; 300_000]).unwrap();
        std::fs::write(a.p.home.join("Music/other.flac"), vec![9u8; 1000]).unwrap();
        std::fs::write(a.p.home.join("Notes/plan.md"), "# Plan\n\nship it\n").unwrap();
        let amp = FakeApp::default();
        *amp.dump.lock().unwrap() = player("Song", "~/Music/song.flac", 83.0);
        let _amp_sock =
            contract::serve_at(a.app_socket(std::process::id()), Arc::new(amp.clone())).unwrap();
        // The note app needs a process of its own (sockets are named by
        // process id).
        let sleeper = {
            use std::os::unix::process::CommandExt;
            Group(
                Command::new("sleep")
                    .arg("600")
                    .env("NIRULINK_MARK", &marker)
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            )
        };
        let note = FakeApp::default();
        *note.dump.lock().unwrap() = Dump::one("nirunote", json!({"path": "~/Notes/plan.md"}));
        let _note_sock =
            contract::serve_at(a.app_socket(sleeper.0.id()), Arc::new(note.clone())).unwrap();
        let tabs: Arc<Mutex<Vec<BrowserTab>>> = Arc::new(Mutex::new(vec![tab(
            "https://board.example/plan",
            "Plan board",
        )]));
        fake_browser(&a.p.run, Arc::clone(&tabs));
        // B: a player with nothing on.
        let bamp = FakeApp::default();
        *bamp.dump.lock().unwrap() = Dump {
            app: "niruamp".into(),
            ..Default::default()
        };
        let bamp_sock =
            contract::serve_at(b.app_socket(std::process::id()), Arc::new(bamp.clone())).unwrap();

        a.start();
        b.start();

        // The user leaves B (idle past the threshold) and works on A.
        let away = |side: &Side| {
            std::thread::sleep(Duration::from_millis(IDLE_MS + 700));
            let _ = side;
        };
        let back = |from: &Side, to: &Side| {
            away(to);
            input(&from.p.display);
            std::thread::sleep(Duration::from_millis(200));
            input(&to.p.display);
        };
        let notes = || notifier.all();

        // 1. Back on B after working on A: one notification with all three.
        back(&a, &b);
        let t = Instant::now();
        wait("B offers to continue", 10, || !notes().is_empty());
        println!(
            "offered {} ms after the input on B",
            t.elapsed().as_millis()
        );
        let n = notes()[0].clone();
        println!("notification: {} / {} / {:?}", n.summary, n.body, n.actions);
        assert_eq!(n.summary, "Continue from a");
        assert_eq!(n.body, "Plan board / Band - Song at 01:23 / plan.md");
        assert_eq!(n.actions, vec!["continue", "Continue"]);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(notes().len(), 1, "one notification");
        // Nothing happened yet: it never acts by itself.
        assert!(b.ran("xdg-open").is_empty());
        assert!(bamp.restores.lock().unwrap().is_empty());

        // 2. Continue: the tab opens, the player takes the track (its file
        // fetched), the note opens (fetched), and A's player pauses.
        *amp.dump.lock().unwrap() = player("Song", "~/Music/song.flac", 91.5);
        notifier.invoke(n.id);
        wait("the note opens on B", 10, || !b.ran("nirunote").is_empty());
        wait("A hears it", 10, || !amp.dones.lock().unwrap().is_empty());
        assert_eq!(b.ran("xdg-open").trim(), "https://board.example/plan");
        let note_path = b.p.home.join("Notes/plan.md");
        assert_eq!(b.ran("nirunote").trim(), note_path.display().to_string());
        assert_eq!(
            std::fs::read_to_string(&note_path).unwrap(),
            "# Plan\n\nship it\n"
        );
        let r = bamp.restores.lock().unwrap()[0].clone();
        assert_eq!(r.app, "niruamp");
        assert_eq!(r.source, "a");
        assert_eq!(r.state["current"]["title"], "Song");
        assert_eq!(r.state["position"], 91.5, "the second it is at now");
        let song = b.p.home.join("Music/song.flac");
        assert_eq!(
            r.files.get("~/Music/song.flac").map(String::as_str),
            Some(song.to_str().unwrap())
        );
        assert_eq!(std::fs::metadata(&song).unwrap().len(), 300_000);
        assert_eq!(*amp.dones.lock().unwrap(), vec![true], "A's player pauses");
        assert!(note.dones.lock().unwrap().is_empty());
        wait("A logs it", 5, || a.says().contains("continue to "));
        println!(
            "B: {}",
            b.says()
                .lines()
                .filter(|l| l.contains("continue"))
                .collect::<Vec<_>>()
                .join("\n   ")
        );

        // 3. Back on B again with nothing new on A: no notification.
        back(&a, &b);
        wait("B says nothing is new", 10, || {
            b.says().contains("nothing new there")
        });
        assert_eq!(notes().len(), 1);

        // 4. A new tab on A: offered alone; dismissed, nothing happens.
        tabs.lock().unwrap()[0] = tab("https://news.example/today", "News");
        back(&a, &b);
        wait("the new tab is offered", 10, || notes().len() == 2);
        assert_eq!(notes()[1].body, "News");
        notifier.close(notes()[1].id);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            b.ran("xdg-open").lines().filter(|l| !l.is_empty()).count(),
            1
        );

        // 5. Locked: input while NIRULOCK holds the screen offers nothing
        // until the unlock.
        let lock = Locker::up(&b.p.display);
        tabs.lock().unwrap()[0] = tab("https://mail.example/inbox", "Inbox");
        back(&a, &b);
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(notes().len(), 2, "nothing while locked");
        assert!(!b.says().contains("Inbox"));
        drop(lock);
        wait("offered after the unlock", 10, || notes().len() == 3);
        assert_eq!(notes()[2].body, "Inbox");
        notifier.close(notes()[2].id);

        // 6. No player running on B: NIRUAMP starts with the state.
        drop(bamp_sock);
        *amp.dump.lock().unwrap() = player("Other song", "~/Music/other.flac", 12.0);
        back(&a, &b);
        wait("the new track is offered", 10, || notes().len() == 4);
        assert_eq!(notes()[3].body, "Band - Other song at 00:12");
        notifier.invoke(notes()[3].id);
        wait("NIRUAMP starts on B", 10, || {
            b.ran("niruamp").contains("Other song")
        });
        let started = b.ran("niruamp");
        assert!(started.contains(r#""app":"niruamp""#), "{started}");
        assert!(started.contains(r#""position":12.0"#), "{started}");

        // 7. Idle: serve wakes up for nothing.
        std::thread::sleep(Duration::from_millis(IDLE_MS + 1000));
        let pid = b.pid();
        let sw = || {
            proc_status(pid, "voluntary_ctxt_switches")
                + proc_status(pid, "nonvoluntary_ctxt_switches")
        };
        let before = sw();
        std::thread::sleep(Duration::from_secs(3));
        let idle = sw() - before;
        println!(
            "serve B idle: {idle} wakeups in 3 s, RSS {} kB",
            proc_status(pid, "VmRSS")
        );
        assert_eq!(idle, 0, "serve woke up while idle");

        // 8. continue = off on B: nothing is offered; off on A: A says
        // nothing.
        b.config("continue = off\n");
        tabs.lock().unwrap()[0] = tab("https://wiki.example/", "Wiki");
        back(&a, &b);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(notes().len(), 4, "off on B");
        b.config("continue = on\n");
        a.config("continue = off\n");
        std::thread::sleep(Duration::from_millis(300));
        back(&a, &b);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(notes().len(), 4, "off on A");
        println!("--- A's log\n{}--- B's log\n{}", a.says(), b.says());
        drop(sleeper);
    }));
    let left = kill_leftovers(&marker);
    if let Err(e) = result {
        eprintln!("kept {} for a look", root.display());
        std::panic::resume_unwind(e);
    }
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(left, 0, "processes outlived the test");
}

/// NIRULOCK as far as the root goes: a mapped window named by
/// `_NIRU_LOCK_READY`. Dropping it unlocks (the window goes, the property
/// is deleted).
struct Locker {
    c: x11rb::rust_connection::RustConnection,
    root: u32,
    atom: u32,
    win: u32,
}

impl Locker {
    fn up(display: &str) -> Self {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::*;
        use x11rb::wrapper::ConnectionExt as _;
        let (c, screen) = x11rb::connect(Some(display)).unwrap();
        let root = c.setup().roots[screen].root;
        let win = c.generate_id().unwrap();
        c.create_window(
            0,
            win,
            root,
            0,
            0,
            50,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )
        .unwrap();
        c.map_window(win).unwrap();
        let atom = c
            .intern_atom(false, b"_NIRU_LOCK_READY")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        c.change_property32(PropMode::REPLACE, root, atom, AtomEnum::WINDOW, &[win])
            .unwrap();
        c.sync().unwrap();
        Self { c, root, atom, win }
    }
}

impl Drop for Locker {
    fn drop(&mut self) {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt as _;
        let _ = self.c.delete_property(self.root, self.atom);
        let _ = self.c.destroy_window(self.win);
        let _ = self.c.flush();
    }
}
