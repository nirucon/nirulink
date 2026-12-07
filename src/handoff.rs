//! `nirulink handoff HOST`: take the session of HOST (layout layer).
//!
//! 1. Find HOST through the LocalAPI and check it with `whois` like `serve`
//!    checks us: same user, untagged, paired.
//! 2. Connect to its `nirulink serve`, say HELLO, read the SNAPSHOT.
//! 3. Plan: one launch per distinct command line, windows mapped onto this
//!    machine's screens and workspaces; programs that are not installed or
//!    have no command line are skipped and listed.
//! 4. Fork every program behind a gate, register one NIRUWM placement per
//!    window (process id, class, instance, workspace, rectangle), open the
//!    gate. Each window maps straight into its place.
//! 5. Browsers with the NIRULINK extension: their windows are opened by the
//!    browser itself, with their tabs, each placed by NIRUWM (`browser`).
//! 6. Wait for the windows (bounded), tell the source DONE, exit 0 (all),
//!    2 (partly) or 1 (nothing).

use crate::browser;
use crate::launch::{self, Gate};
use crate::localapi;
use crate::trust::{self, Trusted};
use crate::wm::{self, Wm};
use crate::Result;
use nirulink_proto::{self as proto, Done, Hello, Layout, Message, Skipped, Snapshot, Window};
use std::collections::HashSet;
use std::io::Write as _;
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: nirulink handoff [HOST [--dry-run] [--json] [--workspace N] [--keep] [--timeout SECONDS]]";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    pub host: Option<String>,
    pub dry_run: bool,
    pub json: bool,
    /// 1-based, as typed.
    pub workspace: Option<u32>,
    pub keep: bool,
    pub timeout: Duration,
}

pub fn parse_args(args: &[String]) -> Result<Options> {
    let mut o = Options {
        timeout: Duration::from_secs(10),
        ..Default::default()
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dry-run" => o.dry_run = true,
            "--json" => o.json = true,
            "--keep" => o.keep = true,
            "--workspace" => {
                let n: u32 = it
                    .next()
                    .and_then(|n| n.parse().ok())
                    .filter(|n| *n >= 1)
                    .ok_or("--workspace takes a workspace number (1 or more)")?;
                o.workspace = Some(n);
            }
            "--timeout" => {
                let s: u64 = it
                    .next()
                    .and_then(|n| n.parse().ok())
                    .filter(|n| (1..=60).contains(n))
                    .ok_or("--timeout takes 1 to 60 seconds")?;
                o.timeout = Duration::from_secs(s);
            }
            "--only" | "--except" | "--lock-source" | "--back" | "--allow-locked"
            | "--detach-remote" | "--with-theme" => {
                return Err(format!(
                    "{a} is not available yet: this NIRULINK hands off the window layout only"
                )
                .into())
            }
            "-h" | "--help" => return Err(USAGE.into()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n{USAGE}").into()),
            host if o.host.is_none() => o.host = Some(host.to_string()),
            _ => return Err(USAGE.into()),
        }
    }
    Ok(o)
}

/// One program to start and the windows it should open.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub exe: PathBuf,
    pub argv: Vec<String>,
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub launches: Vec<Launch>,
    pub skipped: Vec<Skipped>,
    pub view: Vec<wm::View>,
    pub focus_monitor: Option<usize>,
}

fn label(w: &Window) -> String {
    for s in [&w.class, &w.instance, &w.title] {
        if !s.is_empty() {
            return s.clone();
        }
    }
    format!("window {:#x}", w.wid)
}

/// Chromium-based browsers rewrite their process title, so their
/// `/proc/PID/cmdline` is one string holding every argument. Such a
/// command is split at its spaces when it does not name a program as it is.
fn retitled(argv: &[String], resolve: impl Fn(&str) -> Option<PathBuf>) -> Vec<String> {
    match argv {
        [one] if one.contains(' ') && resolve(one).is_none() => {
            one.split_whitespace().map(str::to_string).collect()
        }
        _ => argv.to_vec(),
    }
}

/// Map the source's windows onto this machine. `resolve` finds a program.
pub fn plan(
    source: &Layout,
    local: &Layout,
    workspace: Option<u32>,
    resolve: impl Fn(&str) -> Option<PathBuf>,
) -> Plan {
    let monitors = local.monitors.len().max(1);
    let tags_on = |m: usize| -> u32 {
        local
            .monitors
            .get(m)
            .map(|m| m.tags.len() as u32)
            .filter(|n| *n > 0)
            .unwrap_or(10)
    };
    let map_monitor = |m: usize| m.min(monitors - 1);
    let map_tag = |m: usize, t: u32| {
        let t = workspace.map(|n| n - 1).unwrap_or(t);
        t.min(tags_on(m) - 1)
    };
    let mut plan = Plan::default();
    for w in &source.windows {
        let Some(argv) = w.command.as_ref().filter(|c| !c.is_empty()) else {
            plan.skipped.push(Skipped {
                what: label(w),
                reason: "no command line to start it".into(),
            });
            continue;
        };
        let argv = &retitled(argv, &resolve);
        let Some(exe) = resolve(&argv[0]) else {
            let program = argv[0].rsplit('/').next().unwrap_or(&argv[0]).to_string();
            plan.skipped.push(Skipped {
                what: program,
                reason: "not installed".into(),
            });
            continue;
        };
        let monitor = map_monitor(w.monitor);
        let mapped = Window {
            monitor,
            tag: map_tag(monitor, w.tag),
            ..w.clone()
        };
        match plan.launches.iter_mut().find(|l| &l.argv == argv) {
            Some(l) => l.windows.push(mapped),
            None => plan.launches.push(Launch {
                exe,
                argv: argv.clone(),
                windows: vec![mapped],
            }),
        }
    }
    // The shown workspace per screen; the source's focused screen last, so
    // it wins when two screens land on one.
    let mut order: Vec<&proto::Monitor> = source.monitors.iter().collect();
    order.sort_by_key(|m| m.index == source.focused_monitor);
    for m in order {
        let monitor = map_monitor(m.index);
        let tag = map_tag(monitor, m.active_tag);
        plan.view.retain(|v| v.monitor != monitor);
        plan.view.push(wm::View { monitor, tag });
    }
    if !source.monitors.is_empty() {
        plan.focus_monitor = Some(map_monitor(source.focused_monitor));
    }
    plan
}

/// Map each browser's windows onto this machine's screens and workspaces,
/// the same way as every other window.
fn map_browsers(
    source: &Layout,
    local: &Layout,
    workspace: Option<u32>,
    browsers: Vec<browser::Restore>,
) -> Vec<browser::Restore> {
    browsers
        .into_iter()
        .map(|mut b| {
            let only = Layout {
                monitors: source.monitors.clone(),
                focused_monitor: source.focused_monitor,
                windows: b
                    .windows
                    .iter()
                    .map(|(_, w)| Window {
                        command: Some(vec!["browser".into()]),
                        ..w.clone()
                    })
                    .collect(),
                ..Default::default()
            };
            let p = plan(&only, local, workspace, |_| Some(PathBuf::from("/")));
            let mapped = p.launches.into_iter().flat_map(|l| l.windows);
            for ((_, w), m) in b.windows.iter_mut().zip(mapped) {
                w.monitor = m.monitor;
                w.tag = m.tag;
            }
            b
        })
        .collect()
}

/// Progress, as text or as JSON lines.
struct Report {
    json: bool,
    start: Instant,
}

impl Report {
    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn event(&self, event: &str, text: &str, mut extra: serde_json::Value) {
        if self.json {
            if let Some(map) = extra.as_object_mut() {
                map.insert("event".into(), event.into());
                map.insert("ms".into(), self.ms().into());
                map.insert("message".into(), text.into());
            }
            println!("{extra}");
        } else if !text.is_empty() {
            println!("{text}");
        }
        let _ = std::io::stdout().flush();
    }
}

fn list() -> Result<i32> {
    let trusted = Trusted::load();
    if trusted.is_empty() {
        println!("No paired machines. Pair one with: nirulink trust HOST (on both machines)");
        return Ok(0);
    }
    let status = localapi::status().ok();
    for e in &trusted.entries {
        let peer = status
            .as_ref()
            .and_then(|s| s.peers().find(|p| p.id == e.stable_id));
        let name = peer
            .map(|p| p.display_name())
            .unwrap_or_else(|| e.name.clone());
        let state = match peer {
            Some(p) if p.online => "online",
            Some(_) => "offline",
            None => "unknown",
        };
        println!("{name:<20} {state}");
    }
    Ok(0)
}

pub fn run(args: &[String]) -> Result<i32> {
    let o = parse_args(args)?;
    let Some(host) = o.host.clone() else {
        return list();
    };
    let r = Report {
        json: o.json,
        start: Instant::now(),
    };
    let fail = |r: &Report, code: &str, text: String| -> Result<i32> {
        r.event("error", &text, serde_json::json!({ "code": code }));
        if !r.json {
            eprintln!("nirulink: {text}");
        }
        Ok(1)
    };

    // 1. Who is HOST, and do we trust it?
    let status = localapi::status()?;
    let peer = match status.find_peer(&host) {
        Ok(p) => p.clone(),
        Err(e) => return fail(&r, "unknown-host", e.to_string()),
    };
    if !peer.online {
        return fail(&r, "offline", format!("{host} is offline"));
    }
    let addrs = crate::net::peer_addrs(&peer, proto::PORT)?;
    let own = status.own_login();
    let who = localapi::whois(addrs[0])?;
    if let Err(reason) = trust::decide(who.as_ref(), own.as_deref(), &Trusted::load()) {
        return fail(
            &r,
            "not-trusted",
            format!(
                "{host} is not trusted ({reason}): run `nirulink trust {host}` here and `nirulink trust {}` on {host}",
                status.self_.display_name()
            ),
        );
    }

    // 2. Ask for the session.
    let mut stream = None;
    for addr in &addrs {
        if let Ok(s) = TcpStream::connect_timeout(addr, Duration::from_secs(1)) {
            stream = Some(s);
            break;
        }
    }
    let Some(mut stream) = stream else {
        return fail(
            &r,
            "no-session",
            format!("no NIRUX session on {host} (nirulink serve is not running there, or nothing is paired there)"),
        );
    };
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let _ = stream.set_nodelay(true);
    r.event(
        "connected",
        &format!("Connected to {host}."),
        serde_json::json!({ "host": host }),
    );
    proto::write_frame(
        &mut stream,
        &Message::Hello(Hello {
            v: proto::VERSION,
            want: vec!["layout".into(), "browser".into()],
            target: status.self_.display_name(),
            ..Default::default()
        }),
    )?;
    let snapshot: Snapshot = match proto::read_frame(&mut stream, proto::MAX_FRAME) {
        Ok(Message::Snapshot(s)) => s,
        Ok(Message::Error(e)) => {
            let text = match e.code.as_str() {
                "not-trusted" => format!(
                    "{host} does not trust this machine: run `nirulink trust {}` on {host}",
                    status.self_.display_name()
                ),
                "busy" => format!("{host} is busy with another handoff; try again"),
                "no-session" => format!("no NIRUX session on {host}: {}", e.message),
                _ => format!("{host}: {}", e.message),
            };
            return fail(&r, &e.code, text);
        }
        Ok(other) => return Err(format!("{host} answered {other:?}").into()),
        Err(e) => return fail(&r, "no-session", format!("{host} did not answer: {e}")),
    };
    let snapshot_ms = r.ms();
    r.event(
        "snapshot",
        &format!(
            "{} window(s) on {} ({}).",
            snapshot.layout.windows.len(),
            if snapshot.source.host.is_empty() {
                &host
            } else {
                &snapshot.source.host
            },
            snapshot.source.wm
        ),
        serde_json::json!({ "windows": snapshot.layout.windows.len(), "source": snapshot.source }),
    );

    // 3. Plan against this machine's screens. Browser windows the
    // browser restores itself leave the layout layer.
    let local_wm = Wm::connect()?;
    let local = local_wm.dump()?;
    let (layout, browsers, browser_skipped) = browser::split(&snapshot);
    let mut plan = plan(&layout, &local, o.workspace, launch::resolve);
    plan.skipped.extend(browser_skipped);
    let browsers = map_browsers(&snapshot.layout, &local, o.workspace, browsers);
    for s in &plan.skipped {
        r.event(
            "skipped",
            &format!("skipped: {} ({})", s.what, s.reason),
            serde_json::json!({ "what": s.what, "reason": s.reason }),
        );
    }
    if o.dry_run {
        for l in &plan.launches {
            for w in &l.windows {
                r.event(
                    "would-start",
                    &format!(
                        "would start {} on screen {} workspace {}{}",
                        l.argv.join(" "),
                        w.monitor + 1,
                        w.tag + 1,
                        if w.floating { " (floating)" } else { "" }
                    ),
                    serde_json::json!({ "argv": l.argv, "monitor": w.monitor, "tag": w.tag, "floating": w.floating }),
                );
            }
        }
        for b in &browsers {
            for (state, w) in &b.windows {
                r.event(
                    "would-open",
                    &format!(
                        "would open {} on screen {} workspace {}",
                        browser::label(&b.browser, state),
                        w.monitor + 1,
                        w.tag + 1
                    ),
                    serde_json::json!({ "browser": b.browser, "tabs": state.tabs.len(), "monitor": w.monitor, "tag": w.tag }),
                );
            }
        }
        r.event(
            "done",
            "Dry run: nothing changed.",
            serde_json::json!({ "exit": 0 }),
        );
        return Ok(0);
    }

    // 4. Fork behind the gate, place, open.
    local_wm.watch_clients()?;
    let before: HashSet<u32> = local_wm.client_list()?.into_iter().collect();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut gate = Gate::new()?;
    let mut placements = Vec::new();
    // (pid, class, instance, label) still expected to map.
    let mut expected: Vec<(u32, String, String, String)> = Vec::new();
    let mut skipped = plan.skipped.clone();
    for l in &plan.launches {
        let pid = match gate.spawn(&l.exe, &l.argv, &home) {
            Ok(pid) => pid,
            Err(e) => {
                skipped.push(Skipped {
                    what: l.argv[0].clone(),
                    reason: format!("could not start: {e}"),
                });
                continue;
            }
        };
        for w in &l.windows {
            placements.push(wm::Placement {
                pid: Some(pid),
                class: (!w.class.is_empty()).then(|| w.class.clone()),
                instance: (!w.instance.is_empty()).then(|| w.instance.clone()),
                monitor: w.monitor,
                tag: w.tag,
                floating: w.floating,
                fullscreen: w.fullscreen,
                geometry: w.floating.then_some(w.geometry),
                focused: w.focused,
            });
            expected.push((pid, w.class.clone(), w.instance.clone(), label(w)));
        }
    }
    let req = wm::PlaceRequest {
        v: 1,
        timeout_ms: o.timeout.as_millis() as u64,
        placements,
        view: plan.view.clone(),
        focus_monitor: plan.focus_monitor,
    };
    let accepted = local_wm.place(&req)?;
    gate.open()?;
    let placed_ms = r.ms();
    r.event(
        "started",
        &format!(
            "Started {} program(s) for {} window(s) in {placed_ms} ms (snapshot after {snapshot_ms} ms).",
            plan.launches.len(),
            accepted
        ),
        serde_json::json!({
            "programs": plan.launches.len(),
            "placements": accepted,
            "snapshot_ms": snapshot_ms,
            "placed_ms": placed_ms,
        }),
    );

    // 5. Browsers open their own windows, with their tabs.
    for b in &browsers {
        let outcome = match browser::restore(&local_wm, b, o.timeout) {
            Ok(outcome) => outcome,
            Err(e) => {
                for (state, _) in &b.windows {
                    skipped.push(Skipped {
                        what: browser::label(&b.browser, state),
                        reason: e.to_string(),
                    });
                }
                continue;
            }
        };
        for note in &outcome.notes {
            r.event("note", note, serde_json::json!({}));
        }
        r.event(
            "browser",
            &format!(
                "{}: {} window(s) asked for after {} ms.",
                if b.browser.is_empty() {
                    "browser"
                } else {
                    &b.browser
                },
                outcome.expected.len(),
                r.ms()
            ),
            serde_json::json!({
                "browser": b.browser,
                "windows": outcome.expected.len(),
                "tabs": b.windows.iter().map(|(s, _)| s.tabs.len()).sum::<usize>(),
                "browser_ms": r.ms(),
            }),
        );
        expected.extend(outcome.expected);
        skipped.extend(outcome.skipped);
    }

    // 6. Wait for the windows.
    let deadline = Instant::now() + o.timeout;
    let mut restored: Vec<String> = Vec::new();
    let mut seen = before;
    while !expected.is_empty() && Instant::now() < deadline {
        for w in local_wm.client_list()? {
            if !seen.insert(w) {
                continue;
            }
            let Some((pid, instance, class, desktop)) = local_wm.describe(w) else {
                continue;
            };
            let hit = expected.iter().position(|e| pid == Some(e.0)).or_else(|| {
                expected.iter().position(|e| {
                    (e.1.is_empty() || e.1.eq_ignore_ascii_case(&class))
                        && (e.2.is_empty() || e.2 == instance)
                })
            });
            if let Some(i) = hit {
                let e = expected.remove(i);
                r.event(
                    "placed",
                    &format!("placed: {}", e.3),
                    serde_json::json!({ "what": e.3, "window": w, "desktop": desktop }),
                );
                restored.push(e.3);
            }
        }
        if expected.is_empty() {
            break;
        }
        local_wm.wait(deadline.saturating_duration_since(Instant::now()))?;
    }
    for e in &expected {
        skipped.push(Skipped {
            what: e.3.clone(),
            reason: "its window did not open in time".into(),
        });
    }
    launch::reap();

    let done = Done {
        v: proto::VERSION,
        restored: restored.clone(),
        skipped: skipped.clone(),
        keep: o.keep,
        lock_source: false,
    };
    let _ = proto::write_frame(&mut stream, &Message::Done(done));
    let total = restored.len() + skipped.len();
    let exit = if skipped.is_empty() {
        0
    } else if restored.is_empty() && total > 0 {
        1
    } else {
        2
    };
    r.event(
        "done",
        &format!(
            "{} of {total} window(s) restored from {host} in {} ms.",
            restored.len(),
            r.ms()
        ),
        serde_json::json!({ "restored": restored, "skipped": skipped, "exit": exit, "total_ms": r.ms() }),
    );
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nirulink_proto::{Geometry, Monitor, Tag};

    fn monitor(index: usize, tags: usize, active: u32) -> Monitor {
        Monitor {
            index,
            active_tag: active,
            tags: (0..tags)
                .map(|i| Tag {
                    name: (i + 1).to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn window(cmd: Option<&[&str]>, class: &str, monitor: usize, tag: u32) -> Window {
        Window {
            class: class.into(),
            command: cmd.map(|c| c.iter().map(|s| s.to_string()).collect()),
            monitor,
            tag,
            geometry: Geometry {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            },
            ..Default::default()
        }
    }

    fn installed(p: &str) -> Option<PathBuf> {
        (p != "nirusid").then(|| PathBuf::from("/usr/bin").join(p))
    }

    #[test]
    fn windows_map_onto_the_screens_and_workspaces_that_exist() {
        let source = Layout {
            focused_monitor: 1,
            monitors: vec![monitor(0, 10, 3), monitor(1, 10, 7)],
            windows: vec![
                window(Some(&["xterm"]), "XTerm", 0, 2),
                window(Some(&["browser", "--x"]), "Browser", 1, 9),
                window(Some(&["xterm"]), "XTerm", 1, 4),
                window(None, "Gimp", 0, 0),
                window(Some(&["nirusid"]), "Nirusid", 0, 1),
            ],
            ..Default::default()
        };
        let local = Layout {
            monitors: vec![monitor(0, 5, 0)],
            ..Default::default()
        };
        let p = plan(&source, &local, None, installed);
        // One launch per command; its windows keep their own places.
        assert_eq!(p.launches.len(), 2);
        assert_eq!(p.launches[0].argv, vec!["xterm"]);
        assert_eq!(
            p.launches[0]
                .windows
                .iter()
                .map(|w| (w.monitor, w.tag))
                .collect::<Vec<_>>(),
            vec![(0, 2), (0, 4)]
        );
        // Screen 2 folds onto screen 1, workspace 10 onto the last (5).
        assert_eq!(
            (
                p.launches[1].windows[0].monitor,
                p.launches[1].windows[0].tag
            ),
            (0, 4)
        );
        assert_eq!(
            p.skipped,
            vec![
                Skipped {
                    what: "Gimp".into(),
                    reason: "no command line to start it".into()
                },
                Skipped {
                    what: "nirusid".into(),
                    reason: "not installed".into()
                },
            ]
        );
        // The focused screen's workspace wins on the shared screen.
        assert_eq!(p.view, vec![wm::View { monitor: 0, tag: 4 }]);
        assert_eq!(p.focus_monitor, Some(0));
    }

    #[test]
    fn a_rewritten_process_title_still_starts_the_program() {
        let source = Layout {
            monitors: vec![monitor(0, 10, 0)],
            windows: vec![window(
                Some(&["/usr/bin/helium --user-data-dir=/x --flag"]),
                "Helium",
                0,
                1,
            )],
            ..Default::default()
        };
        let on_path = |p: &str| (!p.contains(' ')).then(|| PathBuf::from(p));
        let p = plan(&source, &source, None, on_path);
        assert_eq!(
            p.launches[0].argv,
            vec!["/usr/bin/helium", "--user-data-dir=/x", "--flag"]
        );
        // A program whose path has a space stays as it is.
        let spaced = |p: &str| (p == "/opt/my app/run").then(|| PathBuf::from(p));
        assert_eq!(
            retitled(&["/opt/my app/run".to_string()], spaced),
            vec!["/opt/my app/run"]
        );
    }

    #[test]
    fn workspace_puts_everything_on_one() {
        let source = Layout {
            monitors: vec![monitor(0, 10, 3)],
            windows: vec![
                window(Some(&["a"]), "A", 0, 2),
                window(Some(&["b"]), "B", 0, 8),
            ],
            ..Default::default()
        };
        let local = Layout {
            monitors: vec![monitor(0, 10, 0), monitor(1, 10, 0)],
            ..Default::default()
        };
        let p = plan(&source, &local, Some(5), installed);
        assert!(p
            .launches
            .iter()
            .all(|l| l.windows.iter().all(|w| w.tag == 4)));
        assert_eq!(p.view, vec![wm::View { monitor: 0, tag: 4 }]);
    }

    #[test]
    fn arguments_parse_and_later_features_are_refused_plainly() {
        let o = parse_args(&[
            "void3".into(),
            "--json".into(),
            "--workspace".into(),
            "3".into(),
        ])
        .unwrap();
        assert_eq!(o.host.as_deref(), Some("void3"));
        assert!(o.json);
        assert_eq!(o.workspace, Some(3));
        assert_eq!(o.timeout, Duration::from_secs(10));
        assert!(parse_args(&[]).unwrap().host.is_none());
        assert!(parse_args(&["--workspace".into(), "0".into()]).is_err());
        assert!(parse_args(&["a".into(), "b".into()]).is_err());
        let e = parse_args(&["void3".into(), "--only".into(), "music".into()]).unwrap_err();
        assert!(e.to_string().contains("not available yet"));
        assert!(parse_args(&["void3".into(), "--bogus".into()]).is_err());
    }
}
