//! `nirulink-browser`: the native-messaging host of the NIRULINK browser
//! extension, and its installer. See README.md ("Browser").

mod host;
mod install;

use nirulink_proto::browser::{self, BrowserApp, BrowserState, Request, RestoreReply};
use std::io::Read as _;
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "usage: nirulink-browser install [--browser helium|chromium|auto] [--host PATH] [--crx PATH] [--dry-run] [--remove]
       nirulink-browser status | dump [--pid PID] | restore [--pid PID] FILE|-
       (the browser starts it as chrome-extension://ID/ itself)";

/// The socket of the browser with `pid`, or the newest one that answers.
fn pick(pid: Option<u32>) -> Result<(u32, PathBuf), String> {
    let all = browser::sockets();
    match pid {
        Some(p) => all
            .into_iter()
            .find(|(q, _)| *q == p)
            .ok_or_else(|| format!("no NIRULINK extension is connected in browser {p}")),
        None => all
            .into_iter()
            .rev()
            .find(|(_, path)| std::os::unix::net::UnixStream::connect(path).is_ok())
            .ok_or_else(|| "no browser with the NIRULINK extension is running".into()),
    }
}

fn pid_arg(args: &[String]) -> Result<(Option<u32>, Vec<String>), String> {
    let mut pid = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--pid" {
            pid = Some(
                it.next()
                    .and_then(|p| p.parse().ok())
                    .ok_or("--pid takes a process id")?,
            );
        } else {
            rest.push(a.clone());
        }
    }
    Ok((pid, rest))
}

fn run(args: &[String]) -> Result<i32, String> {
    match args.first().map(String::as_str) {
        Some(o) if o.starts_with("chrome-extension://") => Ok(host::run(o)),
        Some("--version") | Some("-V") => {
            println!("nirulink-browser {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some("install") => install::run(&args[1..]),
        Some("status") => {
            let all = browser::sockets();
            if all.is_empty() {
                println!("no browser with the NIRULINK extension is running");
            }
            for (pid, path) in all {
                let live = std::os::unix::net::UnixStream::connect(&path).is_ok();
                println!(
                    "{pid:<8} {} {}",
                    if live { "connected" } else { "stale    " },
                    path.display()
                );
            }
            Ok(0)
        }
        Some("dump") => {
            let (pid, rest) = pid_arg(&args[1..])?;
            if !rest.is_empty() {
                return Err(USAGE.into());
            }
            let (_, path) = pick(pid)?;
            let app: BrowserApp = browser::call(
                &path,
                &Request::Dump {
                    v: browser::VERSION,
                },
                Duration::from_secs(5),
            )
            .map_err(|e| format!("{}: {e}", path.display()))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&app).map_err(|e| e.to_string())?
            );
            Ok(if app.error.is_some() { 1 } else { 0 })
        }
        Some("restore") => {
            let (pid, rest) = pid_arg(&args[1..])?;
            let [file] = rest.as_slice() else {
                return Err(USAGE.into());
            };
            let mut text = String::new();
            if file == "-" {
                std::io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|e| e.to_string())?;
            } else {
                text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
            }
            // Either a dump (as `dump` prints it) or a plain state.
            let state = match serde_json::from_str::<BrowserApp>(&text) {
                Ok(app) if app.app == "browser" => BrowserState {
                    windows: app.windows.into_iter().map(|w| w.state).collect(),
                    adopt_first: false,
                },
                _ => serde_json::from_str::<BrowserState>(&text)
                    .map_err(|e| format!("{file}: {e}"))?,
            };
            let (_, path) = pick(pid)?;
            let reply: RestoreReply = browser::call(
                &path,
                &Request::Restore {
                    v: browser::VERSION,
                    state,
                },
                Duration::from_secs(30),
            )
            .map_err(|e| format!("{}: {e}", path.display()))?;
            println!(
                "{}",
                serde_json::to_string(&reply).map_err(|e| e.to_string())?
            );
            Ok(if reply.ok { 0 } else { 1 })
        }
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => {
            eprintln!("{USAGE}");
            Ok(1)
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("nirulink-browser: {e}");
            std::process::exit(1);
        }
    }
}
