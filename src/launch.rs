//! Start programs behind a gate.
//!
//! A placement must be registered with NIRUWM before the program's window
//! can map, and the best match for it is the program's process id, which
//! exists only once the program is started. So each program is forked
//! first, waits on a pipe in the child, and is let through (`exec`) only
//! after its placement is in. A program that NIRUWM would see before its
//! placement cannot exist.

use crate::Result;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Started programs waiting at the gate.
pub struct Gate {
    read_fd: i32,
    write_fd: i32,
    waiting: usize,
}

/// Find `program` the way `execvp` would, without running anything.
pub fn resolve(program: &str) -> Option<PathBuf> {
    let executable = |p: &Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if program.contains('/') {
        let p = PathBuf::from(program);
        return executable(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.join(program))
        .find(|p| executable(p))
}

impl Gate {
    pub fn new() -> Result<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: a two-element array for pipe2.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
            waiting: 0,
        })
    }

    /// Fork `argv` (its program already resolved to `exe`) in `cwd`, in a
    /// session of its own with standard input and output on /dev/null, with
    /// this process's environment plus `env` (which replaces variables of
    /// the same name; a stale `NIRULINK_RESTORE` is never passed on). It
    /// starts when the gate opens. Returns its process id.
    ///
    /// Must be called while the process has one thread: everything the child
    /// does between `fork` and `exec` is async-signal-safe, and every
    /// allocation happens before the fork.
    pub fn spawn(
        &mut self,
        exe: &Path,
        argv: &[String],
        cwd: &Path,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Result<u32> {
        let exe = CString::new(exe.as_os_str().as_bytes())?;
        let mut vars: Vec<CString> = Vec::new();
        for (k, v) in std::env::vars_os() {
            let k = k.as_bytes();
            if k == nirulink_proto::contract::RESTORE_ENV.as_bytes()
                || env.iter().any(|(e, _)| e.as_bytes() == k)
            {
                continue;
            }
            let mut kv = k.to_vec();
            kv.push(b'=');
            kv.extend_from_slice(v.as_bytes());
            if let Ok(c) = CString::new(kv) {
                vars.push(c);
            }
        }
        for (k, v) in env {
            let mut kv = k.as_bytes().to_vec();
            kv.push(b'=');
            kv.extend_from_slice(v.as_bytes());
            vars.push(CString::new(kv)?);
        }
        let mut envp: Vec<*const libc::c_char> = vars.iter().map(|v| v.as_ptr()).collect();
        envp.push(std::ptr::null());
        let args: Vec<CString> = argv
            .iter()
            .map(|a| CString::new(a.as_bytes()))
            .collect::<std::result::Result<_, _>>()?;
        let mut argp: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
        argp.push(std::ptr::null());
        let cwd = CString::new(cwd.as_os_str().as_bytes())?;
        let devnull = CString::new("/dev/null")?;
        let (read_fd, write_fd) = (self.read_fd, self.write_fd);
        // SAFETY: see the function comment; the child only calls
        // async-signal-safe functions and leaves through exec or _exit.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if pid == 0 {
            unsafe {
                libc::close(write_fd);
                libc::setsid();
                let null = libc::open(devnull.as_ptr(), libc::O_RDWR);
                if null >= 0 {
                    libc::dup2(null, 0);
                    libc::dup2(null, 1);
                    libc::dup2(null, 2);
                    if null > 2 {
                        libc::close(null);
                    }
                }
                let _ = libc::chdir(cwd.as_ptr());
                // Wait at the gate: one byte means go, end of file means the
                // handoff was abandoned.
                let mut b = 0u8;
                loop {
                    let n = libc::read(read_fd, (&mut b as *mut u8).cast(), 1);
                    if n == 1 {
                        break;
                    }
                    if n == 0 || *libc::__errno_location() != libc::EINTR {
                        libc::_exit(0);
                    }
                }
                libc::close(read_fd);
                libc::execve(exe.as_ptr(), argp.as_ptr(), envp.as_ptr());
                libc::_exit(127);
            }
        }
        self.waiting += 1;
        Ok(pid as u32)
    }

    /// Let every waiting program start.
    pub fn open(mut self) -> Result<()> {
        let go = vec![1u8; self.waiting];
        let mut done = 0;
        while done < go.len() {
            // SAFETY: writing from a live buffer to our own pipe.
            let n =
                unsafe { libc::write(self.write_fd, go[done..].as_ptr().cast(), go.len() - done) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(e.into());
                }
                continue;
            }
            done += n as usize;
        }
        self.waiting = 0;
        Ok(())
    }
}

impl Drop for Gate {
    /// Closing the gate without opening it sends every waiting program away.
    fn drop(&mut self) {
        // SAFETY: our own descriptors, closed once.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// Reap children that have exited, without blocking.
pub fn reap() {
    loop {
        // SAFETY: plain waitpid with WNOHANG.
        let r = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if r <= 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn programs_are_found_like_execvp_finds_them() {
        assert!(resolve("sh").is_some());
        assert!(resolve("/bin/sh").is_some());
        assert!(resolve("surely-not-a-program-here").is_none());
        assert!(resolve("/etc/hostname-not-executable").is_none());
    }

    #[test]
    fn nothing_runs_before_the_gate_opens_and_nothing_after_it_is_dropped() {
        let dir = std::env::temp_dir().join(format!("nirulink-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mark = |n: &str| dir.join(n);
        let touch = |n: &str| {
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("echo $$ $NIRULINK_T > {}", mark(n).display()),
            ]
        };
        let sh = resolve("sh").unwrap();

        let mut gate = Gate::new().unwrap();
        let pid = gate
            .spawn(
                &sh,
                &touch("opened"),
                &dir,
                &[("NIRULINK_T", "yes".as_ref())],
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(!mark("opened").exists(), "ran before the gate opened");
        gate.open().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !mark("opened").exists() {
            assert!(Instant::now() < end, "did not run after the gate opened");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(20));
        // The program is the forked process itself: the pid NIRUWM sees.
        let said = std::fs::read_to_string(mark("opened")).unwrap();
        let mut said = said.split_whitespace();
        let ran_as: u32 = said.next().unwrap().parse().unwrap();
        assert_eq!(ran_as, pid);
        // It got the extra environment.
        assert_eq!(said.next(), Some("yes"));

        let mut gate = Gate::new().unwrap();
        gate.spawn(&sh, &touch("dropped"), &dir, &[]).unwrap();
        drop(gate);
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !mark("dropped").exists(),
            "ran although the gate was dropped"
        );
        reap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
