//! Throwaway Helium profiles for the end-to-end tests: a private Xvfb, a
//! loopback page server, a temporary HOME and runtime directory per
//! profile, and a guard that kills every process it started (by process
//! group, then anything still carrying the temporary directory in its
//! environment) and checks that none is left.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub fn wait(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Like `wait`, but says whether it got there instead of failing.
pub fn wait_for(_what: &str, secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn helium_bin() -> PathBuf {
    std::env::var_os("NIRULINK_HELIUM")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/helium/helium"))
}

/// A process group of our own, killed on drop.
pub struct Group(pub Child);

impl Drop for Group {
    fn drop(&mut self) {
        let pg = self.0.id() as i32;
        // SAFETY: signalling a process group this test created.
        unsafe { libc::kill(-pg, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        unsafe { libc::kill(-pg, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

/// Processes whose environment mentions `marker` (our temporary directory).
pub fn processes_with(marker: &str) -> Vec<u32> {
    let me = std::process::id();
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        if env
            .split(|b| *b == 0)
            .any(|kv| kv.windows(marker.len()).any(|w| w == marker.as_bytes()))
        {
            out.push(pid);
        }
    }
    out
}

/// Kill whatever still carries `marker`, and say whether anything was left.
pub fn kill_leftovers(marker: &str) -> usize {
    let left = processes_with(marker);
    for pid in &left {
        // SAFETY: these processes run with our temporary HOME: ours.
        unsafe { libc::kill(*pid as i32, libc::SIGKILL) };
    }
    left.len()
}

pub struct Xvfb(Group);

pub fn xvfb(display: &str) -> Xvfb {
    let n = display.trim_start_matches(':');
    assert!(
        display != ":0" && !display.is_empty(),
        "never the live display"
    );
    let child = Command::new("Xvfb")
        .args([display, "-screen", "0", "1600x1000x24", "-nolisten", "tcp"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("Xvfb");
    let sock = format!("/tmp/.X11-unix/X{n}");
    wait("Xvfb up", 10, || Path::new(&sock).exists());
    Xvfb(Group(child))
}

/// Serve `/p/N` (title "Page N") and `/secret` on loopback; returns the base
/// address. The thread ends with the test process.
pub fn pages() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { break };
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).is_err() {
                    return;
                }
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                let title = match path.strip_prefix("/p/") {
                    Some(n) => format!("Page {n}"),
                    None if path == "/secret" => "Secret page".to_string(),
                    None => "Other".to_string(),
                };
                let body = format!(
                    "<!doctype html><html><head><title>{title}</title></head><body><h1>{title}</h1></body></html>"
                );
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    base
}

/// One throwaway profile: its own HOME, config and runtime directories.
pub struct Profile {
    pub home: PathBuf,
    pub run: PathBuf,
    pub display: String,
}

impl Profile {
    pub fn new(root: &Path, name: &str, display: &str) -> Self {
        let home = root.join(name).join("home");
        let run = root.join(name).join("run");
        std::fs::create_dir_all(home.join(".config")).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            home,
            run,
            display: display.into(),
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.home.join(".config/net.imput.helium")
    }

    pub fn env(&self, c: &mut Command) {
        c.env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &self.run)
            .env("DISPLAY", &self.display)
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    }

    /// `nirulink-browser install` for this profile.
    pub fn install(&self, host: &Path, crx: Option<&Path>) {
        let mut c = Command::new(host);
        c.args(["install", "--browser", "helium", "--host"])
            .arg(host);
        if let Some(crx) = crx {
            c.arg("--crx").arg(crx);
        }
        self.env(&mut c);
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "install: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Start Helium on this profile with one window showing `home` (a
    /// browser without windows quits). `extension` loads the unpacked
    /// extension (else it comes from the installed CRX).
    pub fn helium(&self, extension: Option<&Path>, home: &str, log: &Path) -> Group {
        let mut c = Command::new(helium_bin());
        c.arg(format!("--user-data-dir={}", self.data_dir().display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--password-store=basic",
            ]);
        if let Some(ext) = extension {
            c.arg(format!("--load-extension={}", ext.display()))
                .arg("--disable-features=DisableLoadExtensionCommandLineSwitch");
        }
        c.arg(home);
        self.env(&mut c);
        c.stdout(Stdio::null())
            .stderr(std::fs::File::create(log).unwrap())
            .process_group(0);
        Group(c.spawn().expect("helium"))
    }

    /// The connected host's socket, once there is one.
    pub fn host_socket(&self) -> Option<PathBuf> {
        let dir = self.run.join("nirulink-browser");
        std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.extension().is_some_and(|x| x == "sock")
                    && std::os::unix::net::UnixStream::connect(p).is_ok()
            })
    }
}

pub fn proc_status(pid: u32, key: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(0)
}

/// The process on the other end of a Unix socket (the host).
pub fn peer_pid(path: &Path) -> u32 {
    use std::os::unix::io::AsRawFd;
    let s = std::os::unix::net::UnixStream::connect(path).unwrap();
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a ucred-sized buffer for SO_PEERCRED.
    unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    cred.pid as u32
}
