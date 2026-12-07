//! The clipboard layer: the source reads its `CLIPBOARD` selection, passes it
//! through the secret filter and sends what is left; the target puts it on
//! its own clipboard.
//!
//! The filter runs on the source, so a secret never leaves the machine:
//! - a password manager's hint (`x-kde-passwordManagerHint`, as KeePassXC
//!   and KDE set it, and the other secret targets in [`SECRET_TARGETS`])
//!   holds the whole clipboard back;
//! - text that looks like a credential is held back: private keys, known
//!   token prefixes (GitHub, GitLab, Slack, AWS, Google, OpenAI-style `sk-`,
//!   Tailscale, npm, PyPI, JWTs), `password=…`-style assignments, and single
//!   words with high entropy and mixed character classes (generated
//!   passwords, API keys);
//! - anything over the size cap is held back.
//!
//! It is configurable in `~/.config/nirulink/config` (`key = value` lines):
//! `clipboard = off` sends nothing, `clipboard_image = off` sends no
//! pictures, `clipboard_max_kib = 1024`, `clipboard_entropy = 3.5` (bits per
//! character for the word test; `off` disables that test only) and
//! `clipboard_deny = word, word` (extra words that hold text back).

use crate::Result;
use nirulink_proto::{base64_encode, ClipImage, Clipboard};
use std::collections::HashMap;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::Instant;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// Targets that mark the clipboard as a secret.
pub const SECRET_TARGETS: &[&str] = &[
    "x-kde-passwordManagerHint",
    "application/x-kde-passwordManagerHint",
    "CLIPBOARD_SECRET",
    "x-kde-secret",
    "ExcludeClipboardContentFromMonitorProcessing",
];

/// The largest picture sent.
const MAX_IMAGE: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Filter {
    pub enabled: bool,
    pub image: bool,
    pub max_bytes: usize,
    /// Bits per character for the high-entropy word test; `None`: off.
    pub entropy: Option<f64>,
    pub deny: Vec<String>,
}

impl Default for Filter {
    fn default() -> Self {
        Filter {
            enabled: true,
            image: true,
            max_bytes: 1 << 20,
            entropy: Some(3.5),
            deny: Vec::new(),
        }
    }
}

fn on(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

impl Filter {
    /// From `config_dir/config`; defaults for anything missing or odd.
    pub fn load(config_dir: &Path) -> Self {
        let text = std::fs::read_to_string(config_dir.join("config")).unwrap_or_default();
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Self {
        let mut f = Filter::default();
        let kv: HashMap<&str, &str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim(), v.trim().trim_matches('"')))
            .collect();
        if let Some(b) = kv.get("clipboard").and_then(|v| on(v)) {
            f.enabled = b;
        }
        if let Some(b) = kv.get("clipboard_image").and_then(|v| on(v)) {
            f.image = b;
        }
        if let Some(n) = kv
            .get("clipboard_max_kib")
            .and_then(|v| v.parse::<usize>().ok())
        {
            f.max_bytes = n.clamp(1, 16 << 10) << 10;
        }
        if let Some(v) = kv.get("clipboard_entropy") {
            if on(v) == Some(false) {
                f.entropy = None;
            } else if let Ok(x) = v.parse::<f64>() {
                f.entropy = Some(x.clamp(1.0, 8.0));
            }
        }
        if let Some(v) = kv.get("clipboard_deny") {
            f.deny = v
                .split(',')
                .map(|w| w.trim().to_lowercase())
                .filter(|w| !w.is_empty())
                .collect();
        }
        f
    }

    /// Why these targets hold the clipboard back, if they do.
    pub fn check_targets(&self, targets: &[String]) -> Option<String> {
        targets
            .iter()
            .find(|t| SECRET_TARGETS.iter().any(|s| s.eq_ignore_ascii_case(t)))
            .map(|t| format!("marked secret ({t})"))
    }

    /// Why this text is held back, if it is.
    pub fn check_text(&self, text: &str) -> Option<String> {
        if text.len() > self.max_bytes {
            return Some("over the size cap".into());
        }
        let lower = text.to_lowercase();
        if let Some(w) = self.deny.iter().find(|w| lower.contains(w.as_str())) {
            return Some(format!("contains the denied word {w:?}"));
        }
        if text.contains("-----BEGIN") && text.contains("PRIVATE KEY") {
            return Some("a private key".into());
        }
        if lower.contains("begin pgp private") {
            return Some("a private key".into());
        }
        for word in text.split_whitespace() {
            if let Some(why) = token_like(word) {
                return Some(why);
            }
        }
        if assignment(&lower) {
            return Some("a password or token assignment".into());
        }
        let trimmed = text.trim();
        if let Some(min) = self.entropy {
            if !trimmed.contains(char::is_whitespace) && high_entropy(trimmed, min) {
                return Some("looks like a password or key".into());
            }
        }
        None
    }
}

const PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "gldt-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "xapp-",
    "sk-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "pk_live_",
    "akia",
    "asia",
    "aiza",
    "tskey-",
    "hvs.",
    "npm_",
    "pypi-",
    "shpat_",
    "dop_v1_",
    "sg.",
];

/// A word that is a known kind of token.
fn token_like(word: &str) -> Option<String> {
    let w = word.trim_matches(|c: char| "\"'`,;()[]{}<>".contains(c));
    if w.len() < 16 {
        return None;
    }
    let lower = w.to_ascii_lowercase();
    if let Some(p) = PREFIXES.iter().find(|p| lower.starts_with(*p)) {
        // The rest must look like a token, not like prose with a dash.
        let rest = &w[p.len()..];
        if rest.len() >= 12
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        {
            return Some(format!("a token ({p}…)"));
        }
    }
    // A JWT: three base64url parts, the first a JSON header.
    let parts: Vec<&str> = w.split('.').collect();
    if parts.len() == 3
        && w.starts_with("eyJ")
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
    {
        return Some("a JSON web token".into());
    }
    None
}

/// `password = x`, `token: x`, `API_KEY=x` and the like.
fn assignment(lower: &str) -> bool {
    const KEYS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "api_key",
        "apikey",
        "api-key",
        "access_key",
        "private_key",
        "client_secret",
    ];
    lower.lines().any(|line| {
        KEYS.iter().any(|k| {
            let mut from = 0;
            while let Some(i) = line[from..].find(k) {
                let after = line[from + i + k.len()..].trim_start();
                if let Some(v) = after.strip_prefix('=').or_else(|| after.strip_prefix(':')) {
                    let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !v.is_empty() {
                        return true;
                    }
                }
                from += i + k.len();
            }
            false
        })
    })
}

/// `log2` without libm (serve stays off the math library: a smaller
/// resident set). Exact enough for a threshold: the error is below 1e-9.
fn log2(x: f64) -> f64 {
    if x <= 0.0 || !x.is_finite() {
        return 0.0;
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i64 - 1023;
    // The mantissa in [1, 2).
    let m = f64::from_bits((bits & !(0x7ff << 52)) | (1023 << 52));
    // ln(m) = 2 atanh(z), z = (m - 1) / (m + 1) <= 1/3.
    let z = (m - 1.0) / (m + 1.0);
    let z2 = z * z;
    let mut term = z;
    let mut sum = 0.0;
    for k in 0..12 {
        sum += term / (2 * k + 1) as f64;
        term *= z2;
    }
    exp as f64 + 2.0 * sum * std::f64::consts::LOG2_E
}

/// Shannon entropy in bits per character.
pub fn entropy(s: &str) -> f64 {
    let mut counts: HashMap<char, usize> = HashMap::new();
    let mut n = 0usize;
    for c in s.chars() {
        *counts.entry(c).or_default() += 1;
        n += 1;
    }
    if n == 0 {
        return 0.0;
    }
    counts
        .values()
        .map(|&k| {
            let p = k as f64 / n as f64;
            -p * log2(p)
        })
        .sum()
}

/// One word, 12 to 256 characters, not a path or a link, with mixed
/// character classes and high entropy: a generated password or a key.
fn high_entropy(w: &str, min: f64) -> bool {
    let n = w.chars().count();
    if !(12..=256).contains(&n) || w.contains("://") || w.contains('/') || w.starts_with('~') {
        return false;
    }
    let classes = [
        w.chars().any(|c| c.is_ascii_lowercase()),
        w.chars().any(|c| c.is_ascii_uppercase()),
        w.chars().any(|c| c.is_ascii_digit()),
        w.chars().any(|c| !c.is_alphanumeric()),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    let e = entropy(w);
    if n < 20 {
        // Short: a password has three or four classes; a file name
        // (`notes-v2.txt`) is not one.
        let file_name = w.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && (1..=5).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
                && ext.chars().any(|c| c.is_ascii_alphabetic())
        });
        !file_name && classes >= 3 && e >= min - 0.5
    } else {
        // Long: hex or base64 keys have two or more.
        classes >= 2 && e >= min && w.chars().any(|c| c.is_ascii_digit())
    }
}

// ------------------------------------------------------------------ X

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    utf8: Atom,
    string: Atom,
    png: Atom,
    incr: Atom,
    prop: Atom,
}

fn intern(c: &RustConnection, names: &[&str]) -> Result<Vec<Atom>> {
    let cookies: Vec<_> = names
        .iter()
        .map(|n| c.intern_atom(false, n.as_bytes()))
        .collect::<std::result::Result<_, _>>()?;
    let mut out = Vec::new();
    for k in cookies {
        out.push(k.reply()?.atom);
    }
    Ok(out)
}

/// Wait for one event until `deadline`.
fn next_event(c: &RustConnection, deadline: Instant) -> Result<Option<Event>> {
    loop {
        if let Some(e) = c.poll_for_event()? {
            return Ok(Some(e));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        crate::wm::wait_readable(c.stream().as_raw_fd(), left);
    }
}

/// Convert the selection to `target` and read it (INCR too), at most `max`
/// bytes. `None`: no answer in time, refused, or over the cap.
fn fetch(
    c: &RustConnection,
    win: Window,
    a: &Atoms,
    target: Atom,
    max: usize,
    deadline: Instant,
) -> Result<Option<(Atom, Vec<u8>)>> {
    c.delete_property(win, a.prop)?;
    c.convert_selection(win, a.clipboard, target, a.prop, x11rb::CURRENT_TIME)?;
    c.flush()?;
    loop {
        match next_event(c, deadline)? {
            None => return Ok(None),
            Some(Event::SelectionNotify(e)) if e.requestor == win => {
                if e.property == x11rb::NONE {
                    return Ok(None);
                }
                break;
            }
            Some(_) => {}
        }
    }
    let r = c
        .get_property(true, win, a.prop, AtomEnum::ANY, 0, (max as u32 / 4) + 1)?
        .reply()?;
    if r.type_ != a.incr {
        if r.bytes_after > 0 || r.value.len() > max {
            return Ok(None);
        }
        return Ok(Some((r.type_, r.value)));
    }
    // INCR: deleting the property asked for the first chunk; each chunk
    // arrives as a new value, an empty one ends it.
    c.flush()?;
    let mut data = Vec::new();
    let mut ty = x11rb::NONE;
    loop {
        match next_event(c, deadline)? {
            None => return Ok(None),
            Some(Event::PropertyNotify(e))
                if e.window == win && e.atom == a.prop && e.state == Property::NEW_VALUE =>
            {
                let r = c
                    .get_property(true, win, a.prop, AtomEnum::ANY, 0, u32::MAX / 4)?
                    .reply()?;
                c.flush()?;
                if r.value.is_empty() {
                    return Ok(Some((ty, data)));
                }
                ty = r.type_;
                data.extend_from_slice(&r.value);
                if data.len() > max {
                    return Ok(None);
                }
            }
            Some(_) => {}
        }
    }
}

/// The source's clipboard after the filter, read before `deadline`.
/// `None`: nothing to send (empty, off, or no answer in time).
pub fn read(filter: &Filter, deadline: Instant) -> Result<Option<Clipboard>> {
    if !filter.enabled {
        return Ok(None);
    }
    let (c, screen) = x11rb::connect(None)?;
    let root = c.setup().roots[screen].root;
    let ids = intern(
        &c,
        &[
            "CLIPBOARD",
            "TARGETS",
            "UTF8_STRING",
            "STRING",
            "image/png",
            "INCR",
            "_NIRULINK_CLIP",
        ],
    )?;
    let a = Atoms {
        clipboard: ids[0],
        targets: ids[1],
        utf8: ids[2],
        string: ids[3],
        png: ids[4],
        incr: ids[5],
        prop: ids[6],
    };
    if c.get_selection_owner(a.clipboard)?.reply()?.owner == x11rb::NONE {
        return Ok(None);
    }
    let win = c.generate_id()?;
    c.create_window(
        0,
        win,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    let Some((_, raw)) = fetch(&c, win, &a, a.targets, 64 << 10, deadline)? else {
        return Ok(None);
    };
    let atoms: Vec<Atom> = raw
        .chunks_exact(4)
        .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
        .take(128)
        .collect();
    let cookies: Vec<_> = atoms
        .iter()
        .filter_map(|t| c.get_atom_name(*t).ok())
        .collect();
    let names: Vec<String> = cookies
        .into_iter()
        .filter_map(|k| k.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.name).into_owned())
        .collect();
    if let Some(why) = filter.check_targets(&names) {
        return Ok(Some(Clipboard {
            withheld: why,
            ..Default::default()
        }));
    }
    let text_target = if atoms.contains(&a.utf8) {
        Some(a.utf8)
    } else if atoms.contains(&a.string) {
        Some(a.string)
    } else {
        None
    };
    if let Some(t) = text_target {
        // One byte over the cap tells "too large" from "exactly the cap".
        let Some((_, bytes)) = fetch(&c, win, &a, t, filter.max_bytes + 1, deadline)? else {
            return Ok(Some(Clipboard {
                withheld: "no answer in time or over the size cap".into(),
                ..Default::default()
            }));
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if text.trim().is_empty() {
            return Ok(None);
        }
        if let Some(why) = filter.check_text(&text) {
            return Ok(Some(Clipboard {
                withheld: why,
                ..Default::default()
            }));
        }
        return Ok(Some(Clipboard {
            text: Some(text),
            ..Default::default()
        }));
    }
    if filter.image && atoms.contains(&a.png) {
        if let Some((_, png)) = fetch(&c, win, &a, a.png, MAX_IMAGE, deadline)? {
            if png.starts_with(b"\x89PNG") {
                return Ok(Some(Clipboard {
                    image: Some(ClipImage {
                        mime: "image/png".into(),
                        base64: base64_encode(&png),
                    }),
                    ..Default::default()
                }));
            }
        }
    }
    Ok(None)
}

/// Put the source's clipboard on this machine's, through `xclip` (or
/// `xsel` for text), which keeps owning the selection after we leave.
/// Returns what was set, for the progress report.
pub fn set(clip: &Clipboard) -> Result<Option<&'static str>> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let (data, args, what): (Vec<u8>, Vec<&str>, &str) = if let Some(t) = &clip.text {
        (
            t.clone().into_bytes(),
            vec!["-selection", "clipboard", "-i"],
            "text",
        )
    } else if let Some(img) = &clip.image {
        if img.mime != "image/png" {
            return Ok(None);
        }
        let Some(bytes) = nirulink_proto::base64_decode(&img.base64) else {
            return Ok(None);
        };
        (
            bytes,
            vec!["-selection", "clipboard", "-t", "image/png", "-i"],
            "image",
        )
    } else {
        return Ok(None);
    };
    let (program, args) = if crate::launch::resolve("xclip").is_some() {
        ("xclip", args)
    } else if clip.text.is_some() && crate::launch::resolve("xsel").is_some() {
        ("xsel", vec!["--clipboard", "--input"])
    } else {
        return Err("neither xclip nor xsel is installed".into());
    };
    let mut child = Command::new(program)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    child.stdin.take().ok_or("no stdin")?.write_all(&data)?;
    // xclip and xsel fork a child that keeps the selection; the first
    // process leaves at once.
    let end = Instant::now() + std::time::Duration::from_secs(2);
    while child.try_wait()?.is_none() && Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(Some(what))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_filter_holds_back_secrets_and_lets_ordinary_text_through() {
        let f = Filter::default();
        // (text, held back)
        let table: &[(&str, bool)] = &[
            ("Hello, world", false),
            ("cd ~/Projects/nirulink && cargo test", false),
            ("https://example.com/path?q=handoff", false),
            ("/home/niru/Music/Album/01 Track.flac", false),
            ("configuration", false),
            ("550 words of an ordinary paragraph about music and code.", false),
            ("deadbeef", false),
            ("my_file-v2.txt", false),
            ("Report-2026_v3.pdf", false),
            ("ghp_0123456789abcdefghijABCDEFGHIJ012345", true),
            ("token: glpat-xxxxxxxxxxxxxxxxxxxx", true),
            ("xoxb-1234567890-abcdefghijkl", true),
            ("AKIAIOSFODNN7EXAMPLE", true),
            ("sk-proj-abcdefghijklmnopqrstuvwxyz0123", true),
            ("tskey-auth-kAbCdEf1234CNTRL-abcdefghijk", true),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                true,
            ),
            ("-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\n-----END OPENSSH PRIVATE KEY-----", true),
            ("password = hunter2", true),
            ("export API_KEY=abc123", true),
            ("DB_PASSWORD: \"s3cret\"", true),
            ("Tr0ub4dor&3xK", true),
            ("x7Gq!pL2#vR9", true),
            ("9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08", true),
            ("the password field is empty", false),
        ];
        for (text, held) in table {
            assert_eq!(
                f.check_text(text).is_some(),
                *held,
                "{text:?}: {:?}",
                f.check_text(text)
            );
        }
    }

    #[test]
    fn password_manager_hints_hold_everything_back() {
        let f = Filter::default();
        let t = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(f
            .check_targets(&t(&["TARGETS", "UTF8_STRING", "x-kde-passwordManagerHint"]))
            .is_some());
        assert!(f.check_targets(&t(&["CLIPBOARD_SECRET"])).is_some());
        assert!(f
            .check_targets(&t(&["TARGETS", "UTF8_STRING", "text/plain"]))
            .is_none());
    }

    #[test]
    fn the_filter_is_configurable() {
        let f = Filter::parse(
            "# nirulink\nclipboard = on\nclipboard_image = off\nclipboard_max_kib = 2\nclipboard_entropy = off\nclipboard_deny = Internal, project-x\n",
        );
        assert!(f.enabled);
        assert!(!f.image);
        assert_eq!(f.max_bytes, 2048);
        assert_eq!(f.entropy, None);
        assert!(f.check_text("x7Gq!pL2#vR9").is_none(), "entropy test off");
        assert!(f
            .check_text("ghp_0123456789abcdefghijABCDEFGHIJ012345")
            .is_some());
        assert!(f.check_text("the INTERNAL roadmap").is_some());
        assert!(f.check_text(&"a".repeat(3000)).is_some());
        assert!(!Filter::parse("clipboard = off").enabled);
        assert_eq!(Filter::parse("clipboard_entropy = 4.2").entropy, Some(4.2));
        assert_eq!(Filter::parse("clipboard = maybe"), Filter::default());
    }

    #[test]
    fn log2_matches_the_math_library() {
        for x in [
            1e-6, 0.001, 0.1, 0.25, 0.3333, 0.5, 0.75, 0.999, 1.0, 2.0, 3.0, 1000.0,
        ] {
            assert!((log2(x) - x.log2()).abs() < 1e-9, "{x}");
        }
    }

    #[test]
    fn entropy_is_shannons() {
        assert_eq!(entropy(""), 0.0);
        assert_eq!(entropy("aaaa"), 0.0);
        assert!((entropy("abcd") - 2.0).abs() < 1e-9);
    }
}
