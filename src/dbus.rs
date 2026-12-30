//! Just enough D-Bus for one notification with an action: the session bus
//! over its Unix socket, `AUTH EXTERNAL`, method calls, and reading the
//! replies and signals that come back. No library and no thread: the caller
//! blocks on its own socket while the notification is up.
//!
//! Only the little-endian wire format is written; both are read. Message
//! bodies are built and read with [`Writer`] and [`Reader`], which know the
//! basic types, arrays of strings and an empty `a{sv}` (all a notification
//! needs), so a test can play the notification server with the same code.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub const METHOD_CALL: u8 = 1;
pub const METHOD_RETURN: u8 = 2;
pub const ERROR: u8 = 3;
pub const SIGNAL: u8 = 4;

/// The largest message read.
const MAX_MESSAGE: usize = 1 << 20;

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("D-Bus: {msg}"))
}

/// A message body (or a whole message) being written, little-endian.
#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn align(&mut self, n: usize) {
        while self.buf.len() % n != 0 {
            self.buf.push(0);
        }
    }
    pub fn byte(&mut self, b: u8) {
        self.buf.push(b);
    }
    pub fn u32(&mut self, v: u32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i32(&mut self, v: i32) {
        self.u32(v as u32);
    }
    /// `s` and `o`.
    pub fn string(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }
    pub fn signature(&mut self, s: &str) {
        self.buf.push(s.len() as u8);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }
    pub fn strings(&mut self, items: &[&str]) {
        self.align(4);
        let at = self.buf.len();
        self.u32(0);
        let start = self.buf.len();
        for s in items {
            self.string(s);
        }
        let len = (self.buf.len() - start) as u32;
        self.buf[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
    /// An empty `a{sv}`: the length, then the padding to the entries.
    pub fn empty_dict(&mut self) {
        self.u32(0);
        self.align(8);
    }
}

/// Reading a body, either byte order. Offsets count from the start of the
/// body, which D-Bus aligns to 8 within the message, so alignment holds.
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    le: bool,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8], le: bool) -> Self {
        Self { data, pos: 0, le }
    }
    pub fn align(&mut self, n: usize) {
        self.pos = self.pos.div_ceil(n) * n;
    }
    pub fn byte(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }
    pub fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let b: [u8; 4] = self.data.get(self.pos..self.pos + 4)?.try_into().ok()?;
        self.pos += 4;
        Some(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }
    pub fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let s = self.data.get(self.pos..self.pos.checked_add(len)?)?;
        self.pos += len + 1;
        Some(String::from_utf8_lossy(s).into_owned())
    }
    pub fn signature(&mut self) -> Option<String> {
        let len = self.byte()? as usize;
        let s = self.data.get(self.pos..self.pos + len)?;
        self.pos += len + 1;
        Some(String::from_utf8_lossy(s).into_owned())
    }
    pub fn strings(&mut self) -> Option<Vec<String>> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let mut out = Vec::new();
        while self.pos < end {
            out.push(self.string()?);
        }
        Some(out)
    }
}

/// One message as read.
#[derive(Clone, Debug, Default)]
pub struct Message {
    pub kind: u8,
    pub serial: u32,
    pub reply_serial: Option<u32>,
    pub path: String,
    pub interface: String,
    pub member: String,
    pub sender: String,
    pub signature: String,
    pub le: bool,
    pub body: Vec<u8>,
}

impl Message {
    pub fn reader(&self) -> Reader<'_> {
        Reader::new(&self.body, self.le)
    }
}

/// What goes out.
pub struct Outgoing<'a> {
    pub kind: u8,
    pub path: &'a str,
    pub interface: &'a str,
    pub member: &'a str,
    pub destination: &'a str,
    pub reply_serial: Option<u32>,
    pub signature: &'a str,
    pub body: &'a [u8],
}

impl Default for Outgoing<'_> {
    fn default() -> Self {
        Self {
            kind: METHOD_CALL,
            path: "",
            interface: "",
            member: "",
            destination: "",
            reply_serial: None,
            signature: "",
            body: &[],
        }
    }
}

/// Encode a message with `serial`.
pub fn encode(m: &Outgoing, serial: u32) -> Vec<u8> {
    let mut w = Writer::default();
    w.byte(b'l');
    w.byte(m.kind);
    w.byte(0);
    w.byte(1);
    w.u32(m.body.len() as u32);
    w.u32(serial);
    // The header fields: an array of (code, variant).
    let at = w.buf.len();
    w.u32(0);
    w.align(8);
    let start = w.buf.len();
    let field = |w: &mut Writer, code: u8, sig: &str, put: &dyn Fn(&mut Writer)| {
        w.align(8);
        w.byte(code);
        w.signature(sig);
        put(w);
    };
    if !m.path.is_empty() {
        field(&mut w, 1, "o", &|w| w.string(m.path));
    }
    if !m.interface.is_empty() {
        field(&mut w, 2, "s", &|w| w.string(m.interface));
    }
    if !m.member.is_empty() {
        field(&mut w, 3, "s", &|w| w.string(m.member));
    }
    if let Some(r) = m.reply_serial {
        field(&mut w, 5, "u", &|w| w.u32(r));
    }
    if !m.destination.is_empty() {
        field(&mut w, 6, "s", &|w| w.string(m.destination));
    }
    if !m.signature.is_empty() {
        field(&mut w, 8, "g", &|w| w.signature(m.signature));
    }
    let len = (w.buf.len() - start) as u32;
    w.buf[at..at + 4].copy_from_slice(&len.to_le_bytes());
    w.align(8);
    w.buf.extend_from_slice(m.body);
    w.buf
}

/// Decode one whole message (`data` holds exactly it).
pub fn decode(data: &[u8]) -> io::Result<Message> {
    let le = match data.first() {
        Some(b'l') => true,
        Some(b'B') => false,
        _ => return Err(bad("bad byte order")),
    };
    let mut r = Reader::new(data, le);
    r.pos = 1;
    let kind = r.byte().ok_or_else(|| bad("short header"))?;
    r.pos = 4;
    let body_len = r.u32().ok_or_else(|| bad("short header"))? as usize;
    let serial = r.u32().ok_or_else(|| bad("short header"))?;
    let fields_len = r.u32().ok_or_else(|| bad("short header"))? as usize;
    let fields_end = 16 + fields_len;
    let mut m = Message {
        kind,
        serial,
        le,
        ..Default::default()
    };
    r.pos = 16;
    while r.pos < fields_end {
        r.align(8);
        if r.pos >= fields_end {
            break;
        }
        let code = r.byte().ok_or_else(|| bad("short field"))?;
        let sig = r.signature().ok_or_else(|| bad("short field"))?;
        match sig.as_str() {
            "s" | "o" => {
                let v = r.string().ok_or_else(|| bad("short field"))?;
                match code {
                    1 => m.path = v,
                    2 => m.interface = v,
                    3 => m.member = v,
                    7 => m.sender = v,
                    _ => {}
                }
            }
            "g" => {
                let v = r.signature().ok_or_else(|| bad("short field"))?;
                if code == 8 {
                    m.signature = v;
                }
            }
            "u" => {
                let v = r.u32().ok_or_else(|| bad("short field"))?;
                if code == 5 {
                    m.reply_serial = Some(v);
                }
            }
            _ => return Err(bad("unknown header field type")),
        }
    }
    let body_at = fields_end.div_ceil(8) * 8;
    m.body = data
        .get(body_at..body_at + body_len)
        .ok_or_else(|| bad("short body"))?
        .to_vec();
    Ok(m)
}

/// The total length of the message whose first 16 bytes are `head`.
fn message_len(head: &[u8; 16]) -> io::Result<usize> {
    let read = |b: [u8; 4]| match head[0] {
        b'l' => Ok(u32::from_le_bytes(b) as usize),
        b'B' => Ok(u32::from_be_bytes(b) as usize),
        _ => Err(bad("bad byte order")),
    };
    let body = read(head[4..8].try_into().unwrap())?;
    let fields = read(head[12..16].try_into().unwrap())?;
    let len = (16 + fields).div_ceil(8) * 8 + body;
    if len > MAX_MESSAGE {
        return Err(bad("message too large"));
    }
    Ok(len)
}

/// A connection to a bus.
pub struct Bus {
    s: UnixStream,
    serial: u32,
    pub unique_name: String,
}

/// The session bus address: `DBUS_SESSION_BUS_ADDRESS`, else
/// `$XDG_RUNTIME_DIR/bus`.
pub fn session_address() -> Option<String> {
    std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .filter(|a| !a.is_empty())
        .or_else(|| {
            let run = std::env::var_os("XDG_RUNTIME_DIR")?;
            let p = std::path::Path::new(&run).join("bus");
            p.exists().then(|| format!("unix:path={}", p.display()))
        })
}

fn connect_address(address: &str) -> io::Result<UnixStream> {
    for a in address.split(';') {
        let Some(rest) = a.strip_prefix("unix:") else {
            continue;
        };
        for kv in rest.split(',') {
            if let Some(p) = kv.strip_prefix("path=") {
                if let Ok(s) = UnixStream::connect(unescape(p)) {
                    return Ok(s);
                }
            } else if let Some(name) = kv.strip_prefix("abstract=") {
                use std::os::linux::net::SocketAddrExt;
                let addr = std::os::unix::net::SocketAddr::from_abstract_name(unescape(name))?;
                if let Ok(s) = UnixStream::connect_addr(&addr) {
                    return Ok(s);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no usable D-Bus address in {address:?}"),
    ))
}

/// `%xx` escapes of a D-Bus address value.
fn unescape(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(n) = u8::from_str_radix(hex, 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Bus {
    /// Connect to the session bus and say Hello.
    pub fn session() -> io::Result<Self> {
        let address = session_address()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no session bus"))?;
        Self::connect(&address)
    }

    pub fn connect(address: &str) -> io::Result<Self> {
        let mut s = connect_address(address)?;
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        s.set_write_timeout(Some(Duration::from_secs(3)))?;
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() }.to_string();
        let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        s.write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            if s.read(&mut b)? == 0 || line.len() > 512 {
                return Err(bad("authentication failed"));
            }
            line.push(b[0]);
        }
        if !line.starts_with(b"OK ") {
            return Err(bad("authentication refused"));
        }
        s.write_all(b"BEGIN\r\n")?;
        let mut bus = Self {
            s,
            serial: 0,
            unique_name: String::new(),
        };
        let reply = bus.call(&Outgoing {
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            member: "Hello",
            destination: "org.freedesktop.DBus",
            ..Default::default()
        })?;
        bus.unique_name = reply.reader().string().unwrap_or_default();
        Ok(bus)
    }

    /// A second handle on the same connection that numbers its messages
    /// from `serial` (one thread reads while another sends).
    pub fn try_clone(&self, serial: u32) -> io::Result<Self> {
        Ok(Self {
            s: self.s.try_clone()?,
            serial,
            unique_name: self.unique_name.clone(),
        })
    }

    pub fn set_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.s.set_read_timeout(t)
    }

    /// Send a message; returns its serial.
    pub fn send(&mut self, m: &Outgoing) -> io::Result<u32> {
        self.serial += 1;
        self.s.write_all(&encode(m, self.serial))?;
        Ok(self.serial)
    }

    /// Read the next message.
    pub fn read(&mut self) -> io::Result<Message> {
        let mut head = [0u8; 16];
        self.s.read_exact(&mut head)?;
        let len = message_len(&head)?;
        let mut data = head.to_vec();
        data.resize(len, 0);
        self.s.read_exact(&mut data[16..])?;
        decode(&data)
    }

    /// A method call and its answer (messages in between are dropped).
    pub fn call(&mut self, m: &Outgoing) -> io::Result<Message> {
        let serial = self.send(m)?;
        loop {
            let r = self.read()?;
            if r.reply_serial != Some(serial) {
                continue;
            }
            if r.kind == ERROR {
                return Err(io::Error::other(format!(
                    "D-Bus: {} failed: {}",
                    m.member,
                    r.reader().string().unwrap_or_default()
                )));
            }
            return Ok(r);
        }
    }

    /// Hear the signals that match `rule`.
    pub fn add_match(&mut self, rule: &str) -> io::Result<()> {
        let mut w = Writer::default();
        w.string(rule);
        self.call(&Outgoing {
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            member: "AddMatch",
            destination: "org.freedesktop.DBus",
            signature: "s",
            body: &w.buf,
            ..Default::default()
        })
        .map(|_| ())
    }
}

// ----------------------------------------------------------- notifications

pub const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
pub const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

/// How a notification ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The user picked this action.
    Action(String),
    /// Closed, expired or dismissed.
    Closed,
    /// Nothing happened within the time given; it was closed.
    TimedOut,
}

/// The body of a `Notify` call.
pub fn notify_body(
    app: &str,
    summary: &str,
    body: &str,
    actions: &[&str],
    timeout_ms: i32,
) -> Vec<u8> {
    let mut w = Writer::default();
    w.string(app);
    w.u32(0);
    w.string("");
    w.string(summary);
    w.string(body);
    w.strings(actions);
    w.empty_dict();
    w.i32(timeout_ms);
    w.buf
}

/// Show a notification with `actions` (`key`, `label` pairs) and wait at
/// most `wait` for the user. The notification server decides how long the
/// popup stays; after `wait` it is closed.
pub fn notify_and_wait(
    app: &str,
    summary: &str,
    body: &str,
    actions: &[&str],
    wait: Duration,
) -> io::Result<Outcome> {
    let mut bus = Bus::session()?;
    bus.add_match(&format!(
        "type='signal',interface='{NOTIFICATIONS}',path='{NOTIFICATIONS_PATH}'"
    ))?;
    let body = notify_body(app, summary, body, actions, -1);
    let reply = bus.call(&Outgoing {
        path: NOTIFICATIONS_PATH,
        interface: NOTIFICATIONS,
        member: "Notify",
        destination: NOTIFICATIONS,
        signature: "susssasa{sv}i",
        body: &body,
        ..Default::default()
    })?;
    let id = reply
        .reader()
        .u32()
        .ok_or_else(|| bad("Notify returned no id"))?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            let mut w = Writer::default();
            w.u32(id);
            let _ = bus.send(&Outgoing {
                path: NOTIFICATIONS_PATH,
                interface: NOTIFICATIONS,
                member: "CloseNotification",
                destination: NOTIFICATIONS,
                signature: "u",
                body: &w.buf,
                ..Default::default()
            });
            return Ok(Outcome::TimedOut);
        }
        bus.set_timeout(Some(left))?;
        let m = match bus.read() {
            Ok(m) => m,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
        };
        if m.kind != SIGNAL || m.interface != NOTIFICATIONS {
            continue;
        }
        let mut r = m.reader();
        if r.u32() != Some(id) {
            continue;
        }
        match m.member.as_str() {
            "ActionInvoked" => return Ok(Outcome::Action(r.string().unwrap_or_default())),
            "NotificationClosed" => return Ok(Outcome::Closed),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notify_call_encodes_and_decodes() {
        let body = notify_body(
            "NIRULINK",
            "Continue from void3",
            "Tab",
            &["continue", "Continue"],
            -1,
        );
        let data = encode(
            &Outgoing {
                path: NOTIFICATIONS_PATH,
                interface: NOTIFICATIONS,
                member: "Notify",
                destination: NOTIFICATIONS,
                signature: "susssasa{sv}i",
                body: &body,
                ..Default::default()
            },
            7,
        );
        let head: [u8; 16] = data[..16].try_into().unwrap();
        assert_eq!(message_len(&head).unwrap(), data.len());
        let m = decode(&data).unwrap();
        assert_eq!((m.kind, m.serial), (METHOD_CALL, 7));
        assert_eq!(m.member, "Notify");
        assert_eq!(m.path, NOTIFICATIONS_PATH);
        assert_eq!(m.signature, "susssasa{sv}i");
        let mut r = m.reader();
        assert_eq!(r.string().unwrap(), "NIRULINK");
        assert_eq!(r.u32(), Some(0));
        assert_eq!(r.string().unwrap(), "");
        assert_eq!(r.string().unwrap(), "Continue from void3");
        assert_eq!(r.string().unwrap(), "Tab");
        assert_eq!(r.strings().unwrap(), vec!["continue", "Continue"]);
        assert_eq!(r.u32(), Some(0), "empty hints");
        r.align(8);
        assert_eq!(r.u32(), Some(u32::MAX), "timeout -1");
    }

    #[test]
    fn a_big_endian_signal_reads_too() {
        // ActionInvoked(5, "continue"), as a big-endian sender writes it.
        let mut d = vec![b'B', SIGNAL, 0, 1];
        let body: Vec<u8> = [&5u32.to_be_bytes()[..], &8u32.to_be_bytes(), b"continue\0"].concat();
        d.extend_from_slice(&(body.len() as u32).to_be_bytes());
        d.extend_from_slice(&9u32.to_be_bytes());
        let mut f = Vec::new();
        f.extend_from_slice(&[3, 1, b's', 0]);
        f.extend_from_slice(&13u32.to_be_bytes());
        f.extend_from_slice(b"ActionInvoked\0");
        d.extend_from_slice(&(f.len() as u32).to_be_bytes());
        d.extend_from_slice(&f);
        while d.len() % 8 != 0 {
            d.push(0);
        }
        d.extend_from_slice(&body);
        let m = decode(&d).unwrap();
        assert!(!m.le);
        assert_eq!(m.member, "ActionInvoked");
        let mut r = m.reader();
        assert_eq!(r.u32(), Some(5));
        assert_eq!(r.string().unwrap(), "continue");
        // Junk is an error, not a panic.
        assert!(decode(b"x").is_err());
        assert!(decode(&d[..20]).is_err());
    }

    #[test]
    fn addresses_unescape() {
        assert_eq!(unescape("/run/user/1000/bus"), "/run/user/1000/bus");
        assert_eq!(unescape("/tmp/a%20b"), "/tmp/a b");
        assert_eq!(unescape("/tmp/x%2"), "/tmp/x%2");
    }
}
