//! The NIRULINK handoff protocol: the messages two NIRUX machines exchange
//! when one takes over the session of the other, and their framing.
//!
//! Every message is one frame: a `u32` big-endian length, then that many
//! bytes of JSON. The JSON is an object with an `"op"` field naming the
//! message. Unknown fields are ignored and an unknown `op` decodes as
//! [`Message::Unknown`], so an older peer can talk to a newer one; `v` in
//! [`Hello`] and [`Snapshot`] says which version each side speaks.
//!
//! The crate has no I/O policy of its own (no threads, no daemon) so that
//! apps can implement the app contract without the daemon; [`browser`] adds
//! a std-only client for the browser host's socket.

pub mod browser;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Read, Write};

/// The protocol version this crate speaks.
pub const VERSION: u32 = 1;
/// The TCP port `nirulink serve` listens on (Tailscale addresses only).
pub const PORT: u16 = 47832;
/// The largest frame either side accepts. A snapshot is usually far below
/// 64 KiB; this bounds what a broken or hostile peer can make us allocate.
pub const MAX_FRAME: usize = 16 << 20;
/// The largest HELLO a server reads before the identity is settled.
pub const MAX_HELLO: usize = 64 << 10;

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
    /// A message this version does not know.
    #[serde(other)]
    Unknown,
}

/// What the target asks for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hello {
    pub v: u32,
    /// Layers wanted: `"layout"` (this version) and later `"apps"`, `"files"`.
    pub want: Vec<String>,
    /// App categories to include or leave out (later versions).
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
    /// App-layer state (later versions).
    pub apps: Vec<serde_json::Value>,
    /// Files the app layer refers to (later versions).
    pub paths: Vec<PathEntry>,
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
            Message::Snapshot(Snapshot {
                v: VERSION,
                source: SourceInfo {
                    host: "void3".into(),
                    wm: "NIRUWM 0.39.0".into(),
                    nirulink: "0.1.0".into(),
                    locked: false,
                },
                layout: sample_layout(),
                apps: vec![],
                paths: vec![PathEntry {
                    path: "~/x.md".into(),
                    sha256: "ab".into(),
                    size: 3,
                }],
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
            }),
            Message::error("busy", "try again"),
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
