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
//! The crate has no I/O policy of its own (no sockets, no threads) so that
//! apps can implement the app contract later without the daemon.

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
    /// The "files" version the source serves ([`FILES_VERSION`]); 0 or
    /// absent: it serves none (a phase-1 source).
    pub files: u32,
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
