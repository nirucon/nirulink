//! `nirulink-browser install`: register the host and the extension with
//! Helium (and Chromium) for this user, without sudo and without the
//! browser's developer mode.
//!
//! Two small files in the browser's user data directory do it:
//!
//! - `NativeMessagingHosts/net.nirucon.nirulink.json` names this program
//!   as the host and allows only the NIRULINK extension's id.
//! - `External Extensions/<id>.json` points at the packed extension (a CRX
//!   signed with the key that pins the id) and its version. The browser
//!   installs it at its next start, enabled, and updates it when the
//!   version changes. The owner can still remove it in the browser; an
//!   external extension removed there stays removed.
//!
//! Writing is idempotent: a file whose content is already right is left
//! alone, so running it on every NIRUX update costs nothing.

use nirulink_proto::browser::{EXTENSION_ID, HOST_NAME};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: nirulink-browser install [--browser helium|chromium|auto] [--host PATH] [--crx PATH] [--dry-run] [--remove]";

/// A browser's user data directory, relative to `$XDG_CONFIG_HOME`.
fn config_name(browser: &str) -> Option<&'static str> {
    match browser {
        "helium" => Some("net.imput.helium"),
        "chromium" => Some("chromium"),
        _ => None,
    }
}

fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
}

/// The native-messaging host manifest.
pub fn host_manifest(host: &Path) -> String {
    let v = serde_json::json!({
        "name": HOST_NAME,
        "description": "NIRULINK: hands this browser's windows and tabs to nirux handoff",
        "path": host,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
    });
    format!("{}\n", serde_json::to_string_pretty(&v).unwrap_or_default())
}

/// The external-extension file.
pub fn external_extension(crx: &Path, version: &str) -> String {
    let v = serde_json::json!({ "external_crx": crx, "external_version": version });
    format!("{}\n", serde_json::to_string_pretty(&v).unwrap_or_default())
}

/// The files to write for one browser's user data directory.
pub fn files(data_dir: &Path, host: &Path, crx: Option<&Path>) -> Vec<(PathBuf, String)> {
    let mut out = vec![(
        data_dir
            .join("NativeMessagingHosts")
            .join(format!("{HOST_NAME}.json")),
        host_manifest(host),
    )];
    if let Some(crx) = crx {
        out.push((
            data_dir
                .join("External Extensions")
                .join(format!("{EXTENSION_ID}.json")),
            external_extension(crx, env!("CARGO_PKG_VERSION")),
        ));
    }
    out
}

/// Write `content` to `path` unless it is already there. Returns whether
/// anything changed.
pub fn write_if_changed(path: &Path, content: &str) -> std::io::Result<bool> {
    if std::fs::read_to_string(path).is_ok_and(|c| c == content) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.nirulink-tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(true)
}

pub fn run(args: &[String]) -> Result<i32, String> {
    let mut browsers = "auto".to_string();
    let mut host: Option<PathBuf> = None;
    let mut crx: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut remove = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--browser" => browsers = it.next().ok_or(USAGE)?.clone(),
            "--host" => host = Some(PathBuf::from(it.next().ok_or(USAGE)?)),
            "--crx" => crx = Some(PathBuf::from(it.next().ok_or(USAGE)?)),
            "--dry-run" => dry_run = true,
            "--remove" => remove = true,
            _ => return Err(USAGE.into()),
        }
    }
    let host = match host {
        Some(h) => h,
        None => std::env::current_exe().map_err(|e| format!("own path: {e}"))?,
    };
    for p in std::iter::once(&host).chain(crx.as_ref()) {
        if !p.is_absolute() {
            return Err(format!("{} must be an absolute path", p.display()));
        }
    }
    if !remove && !host.is_file() {
        return Err(format!("{} does not exist", host.display()));
    }
    if crx.as_ref().is_some_and(|c| !remove && !c.is_file()) {
        return Err(format!("{} does not exist", crx.unwrap().display()));
    }
    let config = config_home().ok_or("neither XDG_CONFIG_HOME nor HOME is set")?;
    // Helium always (its directory may not exist before its first start);
    // Chromium only where it has been used.
    let chosen: Vec<&str> = match browsers.as_str() {
        "auto" => {
            let mut v = vec!["helium"];
            if config.join("chromium").is_dir() {
                v.push("chromium");
            }
            v
        }
        "helium" | "chromium" => vec![browsers.as_str()],
        _ => return Err(USAGE.into()),
    };
    for b in chosen {
        let dir = config.join(config_name(b).ok_or(USAGE)?);
        // On remove, the extension file goes too, whatever --crx says.
        let crx_for = if remove {
            Some(crx.as_deref().unwrap_or(Path::new("/")))
        } else {
            crx.as_deref()
        };
        for (path, content) in files(&dir, &host, crx_for) {
            if remove {
                if path.exists() {
                    if !dry_run {
                        std::fs::remove_file(&path)
                            .map_err(|e| format!("{}: {e}", path.display()))?;
                    }
                    println!("removed {}", path.display());
                }
            } else if dry_run {
                println!("{}:\n{content}", path.display());
            } else if write_if_changed(&path, &content)
                .map_err(|e| format!("{}: {e}", path.display()))?
            {
                println!("wrote {}", path.display());
            } else {
                println!("up to date: {}", path.display());
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifests_name_the_host_and_only_the_extension() {
        let m: serde_json::Value =
            serde_json::from_str(&host_manifest(Path::new("/opt/x/nirulink-browser"))).unwrap();
        assert_eq!(m["name"], HOST_NAME);
        assert_eq!(m["type"], "stdio");
        assert_eq!(m["path"], "/opt/x/nirulink-browser");
        assert_eq!(
            m["allowed_origins"],
            serde_json::json!([format!("chrome-extension://{EXTENSION_ID}/")])
        );
        let e: serde_json::Value =
            serde_json::from_str(&external_extension(Path::new("/a/b.crx"), "1.2.3")).unwrap();
        assert_eq!(e["external_crx"], "/a/b.crx");
        assert_eq!(e["external_version"], "1.2.3");
        let f = files(
            Path::new("/h/.config/net.imput.helium"),
            Path::new("/bin/h"),
            Some(Path::new("/c.crx")),
        );
        assert_eq!(
            f[0].0,
            Path::new("/h/.config/net.imput.helium/NativeMessagingHosts/net.nirucon.nirulink.json")
        );
        assert_eq!(
            f[1].0,
            Path::new(&format!(
                "/h/.config/net.imput.helium/External Extensions/{EXTENSION_ID}.json"
            ))
        );
    }

    #[test]
    fn writing_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("nlb-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("a/b.json");
        assert!(write_if_changed(&p, "x").unwrap());
        assert!(!write_if_changed(&p, "x").unwrap());
        assert!(write_if_changed(&p, "y").unwrap());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "y");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
