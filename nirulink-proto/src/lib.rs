//! The NIRULINK handoff protocol: the messages two NIRUX machines exchange
//! when one takes over the session of the other, and their framing.
//!
//! Every message is one frame: a `u32` big-endian length, then that many
//! bytes of JSON. The JSON is an object with an `"op"` field naming the
//! message. Unknown fields are ignored and an unknown `op` decodes as
//! [`Message::Unknown`], so an older peer can talk to a newer one; `v` in
//! [`Hello`] and [`Snapshot`] says which version each side speaks.
//!
//! Files (protocol addition "files", version [`FILES_VERSION`], optional):
//! a source that offers them says so in [`Snapshot::files`]; the target may
//! then send one [`Get`] for paths of the snapshot. The source answers each
//! with [`FileStart`], the file as one raw zstd stream cut into data frames
//! (see [`Frame`]), and [`FileEnd`]; several files are interleaved. A
//! [`FilesDone`] ends the answer. A peer without files never sends or asks
//! for any of this, so phase-1 peers keep working.
//!
//! Pinned tabs (optional, [`pins::VERSION`]): a connection may begin with
//! [`Message::Pins`] instead of a HELLO; the other side merges it and
//! answers with its own. An older peer answers "expected hello".
//!
//! Fleet pairing and continue (optional, [`presence::VERSION`]): a
//! connection may begin with [`Message::Fleet`], [`Message::Ask`] or
//! [`Message::Take`] instead of a HELLO (see [`presence`]).
//!
//! The crate has no I/O policy of its own for the machine-to-machine side
//! (no sockets, no threads). The app contract, which apps implement without
//! the daemon, is in [`contract`]: one self-contained file apps may copy.
//! [`browser`] adds the browser's part of the contract and a std-only
//! client for the browser host's socket.

pub mod browser;
pub mod pins;
pub mod presence;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Read, Write};

pub mod contract;

/// The protocol version this crate speaks.
pub const VERSION: u32 = 1;
/// The TCP port `nirulink serve` listens on (Tailscale addresses only).
pub const PORT: u16 = 47832;
/// The largest frame either side accepts. A snapshot is usually far below
/// 64 KiB; this bounds what a broken or hostile peer can make us allocate.
pub const MAX_FRAME: usize = 16 << 20;
/// The largest HELLO a server reads before the identity is settled.
pub const MAX_HELLO: usize = 64 << 10;
/// The version of the "files" addition (0: not offered).
pub const FILES_VERSION: u32 = 1;
/// The first body byte of a data frame. A JSON body never starts with it.
pub const DATA_MARK: u8 = 0;
/// Bytes before the payload in a data frame body: the mark and the file id.
pub const DATA_HEADER: usize = 5;

/// One message between target (the machine you sit at) and source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Message {
    /// Target to source: what the target wants.
    Hello(Hello),
    /// Source to target: the session.
    Snapshot(Snapshot),
    /// Target to source: what was restored and skipped.
    Done(Done),
    /// Either way: the request cannot be served.
    Error(ErrorMsg),
    /// Target to source: send these files of the snapshot ("files" v1).
    Get(Get),
    /// Source to target: a file's data follows in data frames.
    FileStart(FileStart),
    /// Source to target: a file is complete, or it failed.
    FileEnd(FileEnd),
    /// Source to target: every file of the [`Get`] has been answered.
    FilesDone(FilesDone),
    /// Either way: the whole pinned-tab state. The side that connects sends
    /// it instead of a HELLO; the other answers with its own (see [`pins`]).
    Pins(pins::Pins),
    /// Pair with the owner's other machine (`nirulink trust --fleet`).
    Fleet(presence::Fleet),
    /// The answer to [`Message::Fleet`].
    FleetReply(presence::FleetReply),
    /// Continue: when was this machine last used, and what does it show.
    Ask(presence::Ask),
    /// The answer to [`Message::Ask`].
    Presence(presence::Presence),
    /// Continue: send these app states and files (answered with a
    /// [`Snapshot`], then GET and DONE as in a handoff).
    Take(presence::Take),
    /// A message this version does not know.
    #[serde(other)]
    Unknown,
}

/// What the target asks for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hello {
    pub v: u32,
    /// Layers wanted: `"layout"`, `"apps"`, `"clipboard"`, `"files"`,
    /// `"browser"`. A source sends only what is asked for (a 0.1.0 target
    /// asks for the layout only).
    pub want: Vec<String>,
    /// Categories to include or leave out ([`category`]).
    pub only: Vec<String>,
    pub except: Vec<String>,
    /// The target's own name, for the source's log. Informational only: the
    /// source identifies the target through Tailscale, never through this.
    pub target: String,
}

/// The session of the source.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub v: u32,
    pub source: SourceInfo,
    pub layout: Layout,
    /// App-layer state: one [`AppState`] per window of a contract app, and
    /// one [`browser::BrowserApp`] (`"app": "browser"`) per browser with the
    /// extension. Kept as raw values so one odd entry cannot spoil the
    /// snapshot; read them with [`Snapshot::app_states`].
    pub apps: Vec<serde_json::Value>,
    /// Files the app layer refers to, `~`-relative, each with its size and
    /// sha256 (empty for a file too large to hash).
    pub paths: Vec<PathEntry>,
    /// The source's clipboard, after the secret filter (optional, newer
    /// sources only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<Box<Clipboard>>,
    /// The "files" version the source serves ([`FILES_VERSION`]); 0 or
    /// absent: it serves none (a phase-1 source).
    pub files: u32,
}

impl Snapshot {
    /// The app states that parse; others are skipped.
    pub fn app_states(&self) -> Vec<AppState> {
        self.apps
            .iter()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .filter(|a: &AppState| !a.app.is_empty())
            .collect()
    }
}

/// The state of one window of a contract app on the source.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    /// The app's contract name (`nplay`, `niruterm`, …).
    pub app: String,
    /// The process that answered (informational; the source's `DONE`
    /// handling refers to it).
    pub pid: u32,
    /// The process of the window it belongs to (the same, or a terminal
    /// the app runs in).
    pub window_pid: u32,
    /// The window, when the app named one.
    pub wid: u32,
    /// How many processes below the window's process the app runs (0: it
    /// is the window's own process). Restore order: outermost first.
    pub depth: u32,
    pub state: serde_json::Value,
}

/// The clipboard (`CLIPBOARD` selection) of the source.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Clipboard {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// MIME type and base64 data of an image (PNG), when cheap to send.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ClipImage>,
    /// Why the clipboard was held back (the secret filter), for the log.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub withheld: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipImage {
    pub mime: String,
    pub base64: String,
}

/// The category a program belongs to, for `--only` and `--except`.
/// `program` is a command's first word (any path) or a window class.
pub fn category(program: &str) -> &'static str {
    let name = program
        .rsplit('/')
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    match name.as_str() {
        "nplay" | "niruamp" | "mpv" | "spotify" => "music",
        "niruterm" | "kitty" | "xterm" | "alacritty" | "foot" | "st" | "urxvt" | "wezterm" => {
            "terminal"
        }
        "nirunote" => "notes",
        "nirufm" | "pcmanfm" | "thunar" | "nautilus" => "files",
        "helium" | "chromium" | "google-chrome" | "firefox" | "brave" | "brave-browser" => {
            "browser"
        }
        "nirueditview" => "documents",
        "nirupres" => "presentations",
        _ => "other",
    }
}

/// Every category name `--only` and `--except` accept.
pub const CATEGORIES: &[&str] = &[
    "music",
    "terminal",
    "notes",
    "files",
    "browser",
    "documents",
    "presentations",
    "clipboard",
    "other",
];

/// Whether `--only`/`--except` let a category through.
pub fn wanted(category: &str, only: &[String], except: &[String]) -> bool {
    (only.is_empty() || only.iter().any(|o| o == category)) && !except.iter().any(|e| e == category)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Decode standard base64; `None` on anything else.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in s.bytes() {
        let v = B64.iter().position(|&c| c == b)? as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// About the source machine. Informational.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceInfo {
    pub host: String,
    pub wm: String,
    pub nirulink: String,
    pub locked: bool,
}

/// A file named by an app dump, `~`-relative.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathEntry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

/// The layout layer: NIRUWM's `session-dump` (version 1), as it comes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub v: u32,
    pub wm: String,
    pub focused_monitor: usize,
    pub focus: Option<u32>,
    pub monitors: Vec<Monitor>,
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Monitor {
    pub index: usize,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub active_tag: u32,
    pub tags: Vec<Tag>,
}

/// One workspace of a monitor.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tag {
    pub name: String,
    pub layout: String,
    pub master_ratio: Option<f32>,
    pub nmaster: Option<usize>,
}

/// One program window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    pub wid: u32,
    pub class: String,
    pub instance: String,
    pub title: String,
    pub pid: Option<u32>,
    /// The command line to start it again, where the source could read one.
    pub command: Option<Vec<String>>,
    pub exe: Option<String>,
    pub desktop_id: Option<String>,
    pub monitor: usize,
    pub tag: u32,
    pub floating: bool,
    pub fullscreen: bool,
    pub sticky: bool,
    pub focused: bool,
    /// Relative to its monitor, border included.
    pub geometry: Geometry,
    /// Order on its workspace.
    pub stack: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Geometry {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// The target's report, sent when it has finished.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Done {
    pub v: u32,
    pub restored: Vec<String>,
    pub skipped: Vec<Skipped>,
    /// Leave the source as it is (no media pause).
    pub keep: bool,
    /// Lock the source now that the handoff succeeded.
    pub lock_source: bool,
    /// Source processes (`AppState::pid`) whose state the target restored:
    /// these get `handoff.done` (and pause, unless `keep`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restored_apps: Vec<u32>,
    /// What became of each file of the snapshot ("files" v1, optional).
    pub files: Vec<FileResult>,
}

/// The fate of one file of the snapshot on the target.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileResult {
    /// As the snapshot named it (`~/…`).
    pub path: String,
    /// `same` (already there), `fetched` (written at its own place),
    /// `conflict` (written to the handoff folder, the original kept),
    /// `skipped` or `failed`.
    pub status: String,
    /// Where the app finds the file on the target, `~`-relative; empty when
    /// it is not there.
    pub location: String,
    pub reason: String,
}

/// Target to source: the files wanted, each with an id for the stream.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Get {
    pub v: u32,
    /// The most uncompressed bytes the target accepts in all.
    pub max_bytes: u64,
    pub files: Vec<GetFile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GetFile {
    pub id: u32,
    /// A path of the snapshot, as it was named there.
    pub path: String,
}

/// A file's data follows: `size` bytes once decompressed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileStart {
    pub id: u32,
    pub path: String,
    pub size: u64,
    /// Permission bits (`0o777` at most).
    pub mode: u32,
    /// Modification time, seconds and nanoseconds since the epoch.
    pub mtime: i64,
    pub mtime_nsec: u32,
    /// `zstd`.
    pub compression: String,
}

/// The end of a file: `ok`, or why it could not be sent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileEnd {
    pub id: u32,
    pub ok: bool,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilesDone {
    pub v: u32,
}

/// One frame of either kind: a message, or file data. One lives at a time,
/// so the size difference of the variants does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Message(Message),
    /// A piece of the zstd stream of file `id`.
    Data {
        id: u32,
        data: Vec<u8>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Skipped {
    pub what: String,
    pub reason: String,
}

/// Why a request cannot be served.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ErrorMsg {
    /// Stable code: `not-trusted`, `busy`, `no-session`, `bad-request`.
    pub code: String,
    pub message: String,
}

impl Message {
    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Message::Error(ErrorMsg {
            code: code.into(),
            message: message.into(),
        })
    }
}

/// Encode one value as a frame.
pub fn encode<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let body =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Write one value as a frame.
pub fn write_frame<W: Write, T: Serialize>(w: &mut W, value: &T) -> io::Result<()> {
    w.write_all(&encode(value)?)?;
    w.flush()
}

/// The 9 bytes in front of a data payload: the frame length, [`DATA_MARK`]
/// and the file id. The body is the mark, the id and the payload.
pub fn data_header(id: u32, payload: usize) -> io::Result<[u8; 4 + DATA_HEADER]> {
    let len = DATA_HEADER + payload;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut h = [0u8; 4 + DATA_HEADER];
    h[..4].copy_from_slice(&(len as u32).to_be_bytes());
    h[4] = DATA_MARK;
    h[5..].copy_from_slice(&id.to_be_bytes());
    Ok(h)
}

/// Write one data frame.
pub fn write_data<W: Write>(w: &mut W, id: u32, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(4 + DATA_HEADER + payload.len());
    frame.extend_from_slice(&data_header(id, payload.len())?);
    frame.extend_from_slice(payload);
    w.write_all(&frame)
}

/// Read one frame of either kind, of at most `max` bytes.
pub fn read_any<R: Read>(r: &mut R, max: usize) -> io::Result<Frame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max.min(MAX_FRAME) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes is over the limit of {max}"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    if body.first() == Some(&DATA_MARK) {
        if body.len() < DATA_HEADER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short data frame",
            ));
        }
        let id = u32::from_be_bytes(body[1..DATA_HEADER].try_into().unwrap());
        body.drain(..DATA_HEADER);
        return Ok(Frame::Data { id, data: body });
    }
    serde_json::from_slice(&body)
        .map(Frame::Message)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Read one frame of at most `max` bytes and decode it.
pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R, max: usize) -> io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max.min(MAX_FRAME) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes is over the limit of {max}"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(m: &Message) -> Message {
        let bytes = encode(m).unwrap();
        assert_eq!(
            u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize,
            bytes.len() - 4
        );
        read_frame(&mut &bytes[..], MAX_FRAME).unwrap()
    }

    fn sample_layout() -> Layout {
        Layout {
            v: 1,
            wm: "NIRUWM 0.39.0".into(),
            focused_monitor: 0,
            focus: Some(0x40000a),
            monitors: vec![Monitor {
                index: 0,
                name: "eDP-1".into(),
                w: 1920,
                h: 1080,
                active_tag: 2,
                tags: vec![Tag {
                    name: "1".into(),
                    layout: "tile".into(),
                    master_ratio: Some(0.55),
                    nmaster: Some(1),
                }],
                ..Default::default()
            }],
            windows: vec![Window {
                wid: 0x40000a,
                class: "XTerm".into(),
                instance: "xterm".into(),
                title: "~".into(),
                pid: Some(42),
                command: Some(vec!["xterm".into(), "-name".into(), "a b".into()]),
                tag: 2,
                floating: true,
                focused: true,
                geometry: Geometry {
                    x: 10,
                    y: 20,
                    w: 300,
                    h: 200,
                },
                ..Default::default()
            }],
        }
    }

    #[test]
    fn every_message_survives_a_round_trip() {
        let messages = vec![
            Message::Hello(Hello {
                v: VERSION,
                want: vec!["layout".into()],
                target: "othala".into(),
                ..Default::default()
            }),
            Message::Pins(pins::Pins {
                v: pins::VERSION,
                host: "void3".into(),
                entries: vec![pins::PinEntry {
                    url: "https://mail.example/#inbox".into(),
                    live: true,
                    at: pins::Hlc {
                        t: 1_700_000_000_000,
                        n: 2,
                        node: "a1".into(),
                    },
                    added: pins::Hlc::default(),
                    host: "void3".into(),
                }],
            }),
            Message::Fleet(presence::Fleet {
                v: presence::VERSION,
                host: "othala".into(),
                dry_run: true,
            }),
            Message::FleetReply(presence::FleetReply {
                v: presence::VERSION,
                ok: true,
                already: false,
                host: "void3".into(),
                nirulink: "0.4.0".into(),
                ..Default::default()
            }),
            Message::Ask(presence::Ask {
                v: presence::VERSION,
                host: "othala".into(),
            }),
            Message::Presence(presence::Presence {
                v: presence::VERSION,
                host: "void3".into(),
                idle_ms: 4200,
                locked: false,
                tab: Some(presence::Tab {
                    url: "https://example.org/".into(),
                    title: "Example".into(),
                }),
                music: Some(presence::Music {
                    app: "niruamp".into(),
                    title: "Song".into(),
                    artist: "Band".into(),
                    position: 83.5,
                    playing: true,
                    key: "navidrome:42".into(),
                }),
                document: Some(presence::Document {
                    app: "nirunote".into(),
                    path: "~/Notes/a.md".into(),
                }),
            }),
            Message::Take(presence::Take {
                v: presence::VERSION,
                host: "othala".into(),
                music: true,
                document: "~/Notes/a.md".into(),
            }),
            Message::Snapshot(Snapshot {
                v: VERSION,
                source: SourceInfo {
                    host: "void3".into(),
                    wm: "NIRUWM 0.39.0".into(),
                    nirulink: "0.1.0".into(),
                    locked: false,
                },
                layout: sample_layout(),
                apps: vec![serde_json::to_value(AppState {
                    app: "nplay".into(),
                    pid: 7,
                    window_pid: 6,
                    depth: 1,
                    state: serde_json::json!({"position": 42.0}),
                    ..Default::default()
                })
                .unwrap()],
                clipboard: Some(Box::new(Clipboard {
                    text: Some("hello".into()),
                    ..Default::default()
                })),
                paths: vec![PathEntry {
                    path: "~/x.md".into(),
                    sha256: "ab".into(),
                    size: 3,
                }],
                files: FILES_VERSION,
            }),
            Message::Done(Done {
                v: VERSION,
                restored: vec!["XTerm".into()],
                skipped: vec![Skipped {
                    what: "nirusid".into(),
                    reason: "not installed".into(),
                }],
                keep: true,
                lock_source: false,
                restored_apps: vec![7],
                files: vec![FileResult {
                    path: "~/x.md".into(),
                    status: "conflict".into(),
                    location: "~/Downloads/handoff/void3/x.md".into(),
                    reason: String::new(),
                }],
            }),
            Message::error("busy", "try again"),
            Message::Get(Get {
                v: FILES_VERSION,
                max_bytes: 200 << 20,
                files: vec![GetFile {
                    id: 1,
                    path: "~/x.md".into(),
                }],
            }),
            Message::FileStart(FileStart {
                id: 1,
                path: "~/x.md".into(),
                size: 3,
                mode: 0o644,
                mtime: 1_700_000_000,
                mtime_nsec: 5,
                compression: "zstd".into(),
            }),
            Message::FileEnd(FileEnd {
                id: 1,
                ok: false,
                error: "gone".into(),
            }),
            Message::FilesDone(FilesDone { v: 1 }),
        ];
        for m in &messages {
            assert_eq!(&round_trip(m), m);
        }
    }

    #[test]
    fn the_wire_format_is_tagged_json() {
        let bytes = encode(&Message::error("busy", "x")).unwrap();
        let text = std::str::from_utf8(&bytes[4..]).unwrap();
        assert_eq!(text, r#"{"op":"error","code":"busy","message":"x"}"#);
    }

    #[test]
    fn unknown_fields_and_ops_are_tolerated() {
        let frame = |json: &str| {
            let mut v = (json.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(json.as_bytes());
            v
        };
        let m: Message = read_frame(
            &mut &frame(r#"{"op":"hello","v":7,"want":["layout","apps"],"future":{"x":1}}"#)[..],
            MAX_FRAME,
        )
        .unwrap();
        match m {
            Message::Hello(h) => {
                assert_eq!(h.v, 7);
                assert_eq!(h.want, vec!["layout", "apps"]);
            }
            other => panic!("{other:?}"),
        }
        let m: Message =
            read_frame(&mut &frame(r#"{"op":"teleport","v":2}"#)[..], MAX_FRAME).unwrap();
        assert_eq!(m, Message::Unknown);
        let m: Message = read_frame(
            &mut &frame(r#"{"op":"pins","v":9,"entries":[{"url":"https://a/","live":true,"at":{"t":5,"n":0,"node":"x"},"future":1}]}"#)[..],
            MAX_FRAME,
        )
        .unwrap();
        match m {
            Message::Pins(p) => assert!(p.entries[0].live && p.entries[0].at.t == 5),
            other => panic!("{other:?}"),
        }
        // A NIRUWM dump with fields this version does not know.
        let layout: Layout = serde_json::from_str(
            r#"{"v":1,"windows":[{"wid":5,"class":"A","geometry":{"x":1,"y":2,"w":3,"h":4},"new":true}],"extra":[]}"#,
        )
        .unwrap();
        assert_eq!(layout.windows[0].geometry.h, 4);
    }

    #[test]
    fn oversized_and_truncated_frames_are_errors() {
        let mut big = (1_000_000u32).to_be_bytes().to_vec();
        big.extend_from_slice(b"{}");
        let e = read_frame::<_, Message>(&mut &big[..], MAX_HELLO).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let bytes = encode(&Message::error("a", "b")).unwrap();
        let e = read_frame::<_, Message>(&mut &bytes[..bytes.len() - 1], MAX_FRAME).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        let mut junk = 3u32.to_be_bytes().to_vec();
        junk.extend_from_slice(b"{x}");
        assert!(read_frame::<_, Message>(&mut &junk[..], MAX_FRAME).is_err());
        let missing_op = {
            let mut v = 2u32.to_be_bytes().to_vec();
            v.extend_from_slice(b"{}");
            v
        };
        assert!(read_frame::<_, Message>(&mut &missing_op[..], MAX_FRAME).is_err());
    }

    #[test]
    fn app_states_parse_leniently_and_old_snapshots_still_read() {
        let s: Snapshot = serde_json::from_str(
            r#"{"v":1,"apps":[{"app":"nplay","pid":3,"state":{"a":1},"new":1},{"pid":4},7],"paths":[]}"#,
        )
        .unwrap();
        let a = s.app_states();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].app, "nplay");
        assert_eq!(a[0].state["a"], 1);
        assert!(s.clipboard.is_none());
        // A snapshot without the new fields still serialises as before.
        let text = serde_json::to_string(&Snapshot::default()).unwrap();
        assert!(!text.contains("clipboard"));
        let text = serde_json::to_string(&Done::default()).unwrap();
        assert!(!text.contains("restored_apps"));
    }

    #[test]
    fn categories_and_filters() {
        assert_eq!(category("/usr/bin/nplay"), "music");
        assert_eq!(category("NIRUTERM"), "terminal");
        assert_eq!(category("nirunote"), "notes");
        assert_eq!(category("Helium"), "browser");
        assert_eq!(category("gimp"), "other");
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(wanted("music", &[], &[]));
        assert!(wanted("music", &v(&["music", "notes"]), &[]));
        assert!(!wanted("terminal", &v(&["music"]), &[]));
        assert!(!wanted("browser", &[], &v(&["browser"])));
        for c in CATEGORIES {
            assert!(wanted(c, &[], &[]));
        }
    }

    #[test]
    fn base64_round_trips() {
        for data in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            &[0, 255, 128, 7],
        ] {
            let e = base64_encode(data);
            assert_eq!(base64_decode(&e).unwrap(), data);
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert!(base64_decode("a$b").is_none());
    }

    #[test]
    fn data_frames_and_messages_share_one_stream() {
        let mut stream = Vec::new();
        write_frame(&mut stream, &Message::FilesDone(FilesDone { v: 1 })).unwrap();
        write_data(&mut stream, 7, b"\x28\xb5\x2f\xfd").unwrap();
        write_data(&mut stream, 8, b"").unwrap();
        let mut r = &stream[..];
        assert_eq!(
            read_any(&mut r, MAX_FRAME).unwrap(),
            Frame::Message(Message::FilesDone(FilesDone { v: 1 }))
        );
        assert_eq!(
            read_any(&mut r, MAX_FRAME).unwrap(),
            Frame::Data {
                id: 7,
                data: b"\x28\xb5\x2f\xfd".to_vec()
            }
        );
        assert_eq!(
            read_any(&mut r, MAX_FRAME).unwrap(),
            Frame::Data {
                id: 8,
                data: vec![]
            }
        );
        assert!(r.is_empty());
        // A data frame shorter than its header is an error, not a panic.
        let short = [0u8, 0, 0, 2, DATA_MARK, 1];
        assert!(read_any(&mut &short[..], MAX_FRAME).is_err());
        // A phase-1 snapshot (no "files") reads as files 0.
        let s: Snapshot = serde_json::from_str(r#"{"v":1}"#).unwrap();
        assert_eq!(s.files, 0);
        let d: Done = serde_json::from_str(r#"{"v":1,"restored":["a"]}"#).unwrap();
        assert!(d.files.is_empty());
    }

    #[test]
    fn several_frames_follow_each_other_on_one_stream() {
        let mut stream = Vec::new();
        write_frame(&mut stream, &Message::error("a", "1")).unwrap();
        write_frame(&mut stream, &Message::error("b", "2")).unwrap();
        let mut r = &stream[..];
        assert_eq!(
            read_frame::<_, Message>(&mut r, MAX_FRAME).unwrap(),
            Message::error("a", "1")
        );
        assert_eq!(
            read_frame::<_, Message>(&mut r, MAX_FRAME).unwrap(),
            Message::error("b", "2")
        );
        assert!(r.is_empty());
    }
}
