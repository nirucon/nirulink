//! `nirulink handoff HOST`: take the session of HOST (layout, app and
//! clipboard layers).
//!
//! 1. Find HOST through the LocalAPI and check it with `whois` like `serve`
//!    checks us: same user, untagged, paired.
//! 2. Connect to its `nirulink serve`, say HELLO, read the SNAPSHOT.
//! 3. Plan: one launch per distinct command line, windows mapped onto this
//!    machine's screens and workspaces; programs that are not installed or
//!    have no command line are skipped and listed.
//!    `--only`/`--except` leave out whole categories.
//! 4. Fork every program behind a gate, register one NIRUWM placement per
//!    window (process id, class, instance, workspace, rectangle), open the
//!    gate. Each window maps straight into its place. A program whose
//!    source process (or a program inside it) implements the app contract
//!    starts with `NIRULINK_RESTORE` naming its state (see
//!    `nirulink_proto::contract`), so it opens as it was.
//! 5. Put the clipboard in place, wait for the windows (bounded), tell the
//!    source DONE with the apps whose state was taken (they pause media
//!    unless `--keep`), exit 0 (all), 2 (partly) or 1 (nothing).

use crate::launch::{self, Gate};
use crate::localapi;
use crate::trust::{self, Trusted};
use crate::wm::{self, Wm};
use crate::Result;
use nirulink_proto::contract::{self, RestoreFile};
use nirulink_proto::{
    self as proto, AppState, Done, Hello, Layout, Message, Skipped, Snapshot, Window,
};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: nirulink handoff [HOST [--dry-run] [--json] [--workspace N] [--keep] [--only LIST] [--except LIST] [--detach-remote] [--timeout SECONDS]]";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    pub host: Option<String>,
    pub dry_run: bool,
    pub json: bool,
    /// 1-based, as typed.
    pub workspace: Option<u32>,
    pub keep: bool,
    pub timeout: Duration,
    /// Categories (`nirulink_proto::CATEGORIES`).
    pub only: Vec<String>,
    pub except: Vec<String>,
    /// Terminals that ran tmux on the source open in the folder only,
    /// instead of attaching to the session over SSH.
    pub detach_remote: bool,
}

fn categories(flag: &str, list: Option<&String>) -> Result<Vec<String>> {
    let list = list.ok_or_else(|| format!("{flag} takes a list such as music,terminal"))?;
    let mut out = Vec::new();
    for c in list.split(',').map(str::trim).filter(|c| !c.is_empty()) {
        let c = c.to_ascii_lowercase();
        if !proto::CATEGORIES.contains(&c.as_str()) {
            return Err(format!(
                "{flag}: unknown category {c:?} (one of {})",
                proto::CATEGORIES.join(", ")
            )
            .into());
        }
        out.push(c);
    }
    if out.is_empty() {
        return Err(format!("{flag} takes a list such as music,terminal").into());
    }
    Ok(out)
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
            "--only" => o.only = categories(a, it.next())?,
            "--except" => o.except = categories(a, it.next())?,
            "--detach-remote" => o.detach_remote = true,
            "--lock-source" | "--back" | "--allow-locked" | "--with-theme" => {
                return Err(format!(
                    "{a} is not available yet: this NIRULINK hands off the layout, the apps' content and the clipboard"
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
    /// The source process it stands for, when known: windows of one source
    /// process share a launch, two processes with the same command line
    /// (two terminals) get one each.
    pub source_pid: Option<u32>,
    /// The contract apps' states for it, outermost first.
    pub apps: Vec<AppState>,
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

/// The category of a window: its program's, else its class's.
pub fn window_category(w: &Window) -> &'static str {
    let by_program = w
        .command
        .as_ref()
        .and_then(|c| c.first())
        .map(|p| proto::category(p))
        .unwrap_or("other");
    if by_program != "other" {
        return by_program;
    }
    let by_class = proto::category(&w.class);
    if by_class != "other" {
        return by_class;
    }
    proto::category(&w.instance)
}

/// Map the source's windows onto this machine. `resolve` finds a program.
/// `apps` are the snapshot's app states; `only`/`except` filter categories.
pub fn plan(
    source: &Layout,
    local: &Layout,
    o: &Options,
    apps: &[AppState],
    resolve: impl Fn(&str) -> Option<PathBuf>,
) -> Plan {
    let workspace = o.workspace;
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
        if !proto::wanted(window_category(w), &o.only, &o.except) {
            continue;
        }
        let Some(argv) = w.command.as_ref().filter(|c| !c.is_empty()) else {
            plan.skipped.push(Skipped {
                what: label(w),
                reason: "no command line to start it".into(),
            });
            continue;
        };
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
        let same = |l: &Launch| {
            &l.argv == argv
                && match (l.source_pid, w.pid) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
        };
        match plan.launches.iter_mut().find(|l| same(l)) {
            Some(l) => l.windows.push(mapped),
            None => {
                let mut states: Vec<AppState> = w
                    .pid
                    .map(|pid| {
                        apps.iter()
                            .filter(|a| a.window_pid == pid)
                            .filter(|a| {
                                let c = proto::category(&a.app);
                                c == "other" || proto::wanted(c, &o.only, &o.except)
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                states.sort_by_key(|a| (a.depth, a.pid));
                plan.launches.push(Launch {
                    exe,
                    argv: argv.clone(),
                    windows: vec![mapped],
                    source_pid: w.pid,
                    apps: states,
                })
            }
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
            want: vec!["layout".into(), "apps".into(), "clipboard".into()],
            only: o.only.clone(),
            except: o.except.clone(),
            target: status.self_.display_name(),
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

    // 3. Plan against this machine's screens.
    let local_wm = Wm::connect()?;
    let local = local_wm.dump()?;
    let app_states = snapshot.app_states();
    let plan = plan(&snapshot.layout, &local, &o, &app_states, launch::resolve);
    let clip = snapshot
        .clipboard
        .clone()
        .map(|c| *c)
        .filter(|_| proto::wanted("clipboard", &o.only, &o.except));
    if let Some(c) = clip.as_ref().filter(|c| !c.withheld.is_empty()) {
        r.event(
            "clipboard",
            &format!("clipboard: held back on {host} ({})", c.withheld),
            serde_json::json!({ "set": false, "withheld": c.withheld }),
        );
    }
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
            for a in &l.apps {
                r.event(
                    "would-restore",
                    &format!("  with its content: {}", a.app),
                    serde_json::json!({ "app": a.app, "argv": l.argv }),
                );
            }
        }
        if let Some(c) = clip.as_ref().filter(|c| c.withheld.is_empty()) {
            r.event(
                "would-restore",
                &format!(
                    "would set the clipboard ({})",
                    if c.image.is_some() {
                        "a picture"
                    } else {
                        "text"
                    }
                ),
                serde_json::json!({ "app": "clipboard" }),
            );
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
    let restore_dir = contract::restore_dir();
    forget_stale(&restore_dir);
    let mut options = serde_json::Map::new();
    options.insert("detach_remote".into(), o.detach_remote.into());
    // Spawned process → the source app processes whose state it carries.
    let mut carries: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
    let mut placements = Vec::new();
    // (pid, class, instance, label) still expected to map.
    let mut expected: Vec<(u32, String, String, String)> = Vec::new();
    let mut skipped = plan.skipped.clone();
    for (n, l) in plan.launches.iter().enumerate() {
        let mut env: Vec<(&str, std::ffi::OsString)> = Vec::new();
        if !l.apps.is_empty() {
            let file = RestoreFile {
                source: host.clone(),
                created: contract::now_secs(),
                options: options.clone(),
                files: Default::default(),
                apps: l
                    .apps
                    .iter()
                    .map(|a| (a.app.clone(), a.state.clone()))
                    .collect(),
            };
            match file.write(&restore_dir, &format!("{}-{n}.json", std::process::id())) {
                Ok(path) => env.push((contract::RESTORE_ENV, path.into_os_string())),
                Err(e) => skipped.push(Skipped {
                    what: l.apps[0].app.clone(),
                    reason: format!("its content could not be handed over: {e}"),
                }),
            }
        }
        let env_refs: Vec<(&str, &std::ffi::OsStr)> =
            env.iter().map(|(k, v)| (*k, v.as_os_str())).collect();
        let pid = match gate.spawn(&l.exe, &l.argv, &home, &env_refs) {
            Ok(pid) => pid,
            Err(e) => {
                skipped.push(Skipped {
                    what: l.argv[0].clone(),
                    reason: format!("could not start: {e}"),
                });
                continue;
            }
        };
        if !env.is_empty() {
            carries.insert(pid, l.apps.iter().map(|a| (a.pid, a.app.clone())).collect());
        }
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
    // The clipboard, once the programs are on their way.
    if let Some(c) = clip.as_ref().filter(|c| c.withheld.is_empty()) {
        match crate::clipboard::set(c) {
            Ok(Some(what)) => r.event(
                "clipboard",
                &format!("clipboard: {what} from {host}"),
                serde_json::json!({ "set": true, "what": what }),
            ),
            Ok(None) => {}
            Err(e) => skipped.push(Skipped {
                what: "clipboard".into(),
                reason: e.to_string(),
            }),
        }
    }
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

    // 5. Wait for the windows.
    let deadline = Instant::now() + o.timeout;
    let mut restored: Vec<String> = Vec::new();
    let mut restored_apps: Vec<u32> = Vec::new();
    let mut restored_app_names: Vec<String> = Vec::new();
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
                if let Some(states) = carries.remove(&e.0) {
                    for (source_pid, app) in states {
                        r.event(
                            "app-restored",
                            &format!("  with its content: {app}"),
                            serde_json::json!({ "app": app, "source_pid": source_pid }),
                        );
                        restored_apps.push(source_pid);
                        restored_app_names.push(app);
                    }
                }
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
        restored_apps: restored_apps.clone(),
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
        serde_json::json!({ "restored": restored, "apps": restored_app_names, "skipped": skipped, "exit": exit, "total_ms": r.ms() }),
    );
    Ok(exit)
}

/// Restore files nobody took (a program that did not start) go after
/// their time is up.
fn forget_stale(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let ttl = contract::RESTORE_TTL;
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > ttl);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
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
        let p = plan(&source, &local, &Options::default(), &[], installed);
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
    fn each_source_process_gets_its_launch_and_its_app_states() {
        let mut t1 = window(Some(&["niruterm"]), "niruterm", 0, 0);
        t1.pid = Some(10);
        t1.wid = 1;
        let mut t2 = window(Some(&["niruterm", "-e", "nplay"]), "niruterm", 0, 1);
        t2.pid = Some(20);
        t2.wid = 2;
        let mut t3 = window(Some(&["niruterm"]), "niruterm", 0, 2);
        t3.pid = Some(30);
        t3.wid = 3;
        let mut note = window(Some(&["nirunote"]), "nirunote", 0, 3);
        note.pid = Some(40);
        let source = Layout {
            monitors: vec![monitor(0, 10, 0)],
            windows: vec![t1, t2, t3, note],
            ..Default::default()
        };
        let state = |app: &str, pid, window_pid, depth| AppState {
            app: app.into(),
            pid,
            window_pid,
            depth,
            state: serde_json::json!({ "from": pid }),
            ..Default::default()
        };
        let apps = vec![
            state("nplay", 22, 20, 2),
            state("niruterm", 20, 20, 0),
            state("niruterm", 10, 10, 0),
            state("nirunote", 40, 40, 0),
        ];
        let local = Layout {
            monitors: vec![monitor(0, 10, 0)],
            ..Default::default()
        };
        let p = plan(&source, &local, &Options::default(), &apps, installed);
        // Two terminals with one command line are two programs.
        assert_eq!(p.launches.len(), 4);
        let names = |l: &Launch| l.apps.iter().map(|a| a.app.clone()).collect::<Vec<_>>();
        assert_eq!(names(&p.launches[0]), vec!["niruterm"]);
        // The terminal first, the player inside it after.
        assert_eq!(names(&p.launches[1]), vec!["niruterm", "nplay"]);
        assert!(p.launches[2].apps.is_empty());
        // --only terminal: the notes window stays behind, and so does the
        // player's state inside the terminal.
        let o = Options {
            only: vec!["terminal".into()],
            ..Default::default()
        };
        let p = plan(&source, &local, &o, &apps, installed);
        assert_eq!(p.launches.len(), 3);
        assert_eq!(names(&p.launches[1]), vec!["niruterm"]);
        assert!(p.skipped.is_empty());
        let o = Options {
            except: vec!["notes".into()],
            ..Default::default()
        };
        assert_eq!(
            plan(&source, &local, &o, &apps, installed).launches.len(),
            3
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
        let o = Options {
            workspace: Some(5),
            ..Default::default()
        };
        let p = plan(&source, &local, &o, &[], installed);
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
        let o = parse_args(&[
            "void3".into(),
            "--only".into(),
            "music,Terminal".into(),
            "--except".into(),
            "clipboard".into(),
            "--detach-remote".into(),
        ])
        .unwrap();
        assert_eq!(o.only, vec!["music", "terminal"]);
        assert_eq!(o.except, vec!["clipboard"]);
        assert!(o.detach_remote);
        assert!(parse_args(&["void3".into(), "--only".into(), "musik".into()]).is_err());
        assert!(parse_args(&["void3".into(), "--only".into()]).is_err());
        let e = parse_args(&["void3".into(), "--lock-source".into()]).unwrap_err();
        assert!(e.to_string().contains("not available yet"));
        assert!(parse_args(&["void3".into(), "--bogus".into()]).is_err());
    }
}
