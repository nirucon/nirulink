//! Talking to NIRUWM over X: `session-dump` (`_NIRUWM_COMMAND` 25) and
//! pending placements (`_NIRUWM_COMMAND` 26), the same requests `niructl
//! session-dump` and `niructl handoff-place` send. Answers are awaited with
//! `PropertyNotify` and `poll(2)`, not by polling the property.

use crate::Result;
use nirulink_proto::Layout;
use serde::Serialize;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// What NIRUWM's `_NIRUWM_HANDOFF_CONTROL` must at least say.
const HANDOFF_CONTROL: u32 = 1;

/// One placement for `_NIRUWM_PLACE` (NIRUWM 0.39, version 1).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Placement {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub monitor: usize,
    pub tag: u32,
    pub floating: bool,
    pub fullscreen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geometry: Option<nirulink_proto::Geometry>,
    pub focused: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct View {
    pub monitor: usize,
    pub tag: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PlaceRequest {
    pub v: u32,
    pub timeout_ms: u64,
    pub placements: Vec<Placement>,
    pub view: Vec<View>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_monitor: Option<usize>,
}

/// A connection to the X display and its window manager.
pub struct Wm {
    pub c: RustConnection,
    pub root: Window,
    check: Window,
}

fn atom(c: &RustConnection, name: &str) -> Result<Atom> {
    Ok(c.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

fn first_u32(c: &RustConnection, w: Window, a: Atom) -> Option<u32> {
    c.get_property(false, w, a, AtomEnum::ANY, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
}

impl Wm {
    /// Connect to `$DISPLAY` and make sure NIRUWM can do handoff.
    pub fn connect() -> Result<Self> {
        let (c, screen) = x11rb::connect(None)
            .map_err(|e| format!("no X display ({e}); is a session running?"))?;
        let root = c.setup().roots[screen].root;
        let check = first_u32(&c, root, atom(&c, "_NET_SUPPORTING_WM_CHECK")?)
            .ok_or("no window manager is running")?;
        let control = first_u32(&c, check, atom(&c, "_NIRUWM_HANDOFF_CONTROL")?).unwrap_or(0);
        if control < HANDOFF_CONTROL {
            return Err("the running window manager cannot do handoff (NIRUWM 0.39 or later; log out and in after updating)".into());
        }
        Ok(Self { c, root, check })
    }

    /// Send command `command` with an optional request property and wait for
    /// the answer in `result` on a window of our own.
    fn exchange(
        &self,
        command: u32,
        request: Option<(&str, &[u8])>,
        result: &str,
        timeout: Duration,
    ) -> Result<String> {
        let c = &self.c;
        let win = c.generate_id()?;
        c.create_window(
            0,
            win,
            self.root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let result = atom(c, result)?;
        if let Some((name, bytes)) = request {
            c.change_property8(
                PropMode::REPLACE,
                win,
                atom(c, name)?,
                atom(c, "UTF8_STRING")?,
                bytes,
            )?;
        }
        c.send_event(
            false,
            self.check,
            EventMask::NO_EVENT,
            ClientMessageEvent::new(
                32,
                self.check,
                atom(c, "_NIRUWM_COMMAND")?,
                [command, win, 0, 0, 0],
            ),
        )?;
        c.flush()?;
        let deadline = Instant::now() + timeout;
        let answer = loop {
            let mut seen = false;
            while let Some(event) = c.poll_for_event()? {
                if let Event::PropertyNotify(e) = event {
                    if e.window == win && e.atom == result && e.state == Property::NEW_VALUE {
                        seen = true;
                    }
                }
            }
            if seen {
                let reply = c
                    .get_property(true, win, result, AtomEnum::ANY, 0, 1 << 22)?
                    .reply()?;
                break Some(String::from_utf8_lossy(&reply.value).to_string());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break None;
            }
            wait_readable(c.stream().as_raw_fd(), left);
        };
        let _ = c.destroy_window(win);
        let _ = c.flush();
        answer.ok_or_else(|| "the window manager did not answer".into())
    }

    /// The session layout.
    pub fn dump(&self) -> Result<Layout> {
        let text = self.exchange(25, None, "_NIRUWM_SESSION_DUMP", Duration::from_secs(2))?;
        Ok(serde_json::from_str(&text)?)
    }

    /// Register placements; returns how many NIRUWM accepted.
    pub fn place(&self, req: &PlaceRequest) -> Result<usize> {
        let body = serde_json::to_vec(req)?;
        let answer = self.exchange(
            26,
            Some(("_NIRUWM_PLACE", &body)),
            "_NIRUWM_PLACE_RESULT",
            Duration::from_secs(2),
        )?;
        answer
            .strip_prefix("ok ")
            .and_then(|n| n.trim().parse().ok())
            .ok_or_else(|| format!("the window manager refused the placements: {answer}").into())
    }

    /// Watch `_NET_CLIENT_LIST` changes on the root.
    pub fn watch_clients(&self) -> Result<()> {
        self.c.change_window_attributes(
            self.root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        self.c.flush()?;
        Ok(())
    }

    pub fn client_list(&self) -> Result<Vec<Window>> {
        let a = atom(&self.c, "_NET_CLIENT_LIST")?;
        Ok(self
            .c
            .get_property(false, self.root, a, AtomEnum::WINDOW, 0, 4096)?
            .reply()?
            .value32()
            .map(|v| v.collect())
            .unwrap_or_default())
    }

    /// `_NET_WM_PID`, WM_CLASS (instance, class) and `_NET_WM_DESKTOP`.
    pub fn describe(&self, w: Window) -> Option<(Option<u32>, String, String, Option<u32>)> {
        let c = &self.c;
        let pid = first_u32(c, w, atom(c, "_NET_WM_PID").ok()?);
        let desktop = first_u32(c, w, atom(c, "_NET_WM_DESKTOP").ok()?);
        let class = c
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        let text = String::from_utf8_lossy(&class.value).to_string();
        let mut parts = text.split('\0');
        let instance = parts.next().unwrap_or("").to_string();
        let class = parts.next().unwrap_or("").to_string();
        Some((pid, instance, class, desktop))
    }

    /// Wait up to `timeout` for X events; true when something arrived.
    pub fn wait(&self, timeout: Duration) -> Result<bool> {
        let mut any = false;
        while let Some(_e) = self.c.poll_for_event()? {
            any = true;
        }
        if any {
            return Ok(true);
        }
        wait_readable(self.c.stream().as_raw_fd(), timeout);
        let mut any = false;
        while let Some(_e) = self.c.poll_for_event()? {
            any = true;
        }
        Ok(any)
    }
}

/// Block until `fd` is readable or `timeout` passes.
pub fn wait_readable(fd: i32, timeout: Duration) {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid pollfd for the duration of the call.
    unsafe {
        libc::poll(&mut pfd, 1, ms.max(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_request_is_what_niruwm_reads() {
        let req = PlaceRequest {
            v: 1,
            timeout_ms: 10_000,
            placements: vec![Placement {
                pid: Some(7),
                class: Some("XTerm".into()),
                instance: None,
                monitor: 0,
                tag: 2,
                floating: true,
                fullscreen: false,
                geometry: Some(nirulink_proto::Geometry {
                    x: 1,
                    y: 2,
                    w: 3,
                    h: 4,
                }),
                focused: true,
            }],
            view: vec![View { monitor: 0, tag: 2 }],
            focus_monitor: Some(0),
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"v":1,"timeout_ms":10000,"placements":[{"pid":7,"class":"XTerm","monitor":0,"tag":2,"floating":true,"fullscreen":false,"geometry":{"x":1,"y":2,"w":3,"h":4},"focused":true}],"view":[{"monitor":0,"tag":2}],"focus_monitor":0}"#
        );
    }
}
