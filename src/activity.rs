//! Is the user at this machine? The X server's `IDLETIME` counter (the
//! SYNC extension) answers without polling: one alarm fires when input has
//! stopped for [`IDLE_MS`], then the same alarm, changed, fires at the next
//! keyboard or pointer input. A KVM switch looks exactly like that: the
//! machine it left gets no input, the one it went to gets some.
//!
//! When that input comes while NIRULOCK holds the screen (`_NIRU_LOCK_READY`
//! on the root names a viewable window), "the user is back" waits for the
//! unlock: `serve` then watches the root's properties until the lock window
//! is gone, and only then.

use crate::Result;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::sync::{
    self, ChangeAlarmAux, ConnectionExt as _, CreateAlarmAux, Int64, TESTTYPE, VALUETYPE,
};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, MapState, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// No input for this long is "away"; the next input is "back".
pub const IDLE_MS: u64 = 30_000;

/// [`IDLE_MS`], or `NIRULINK_TEST_IDLE_MS` with the tests' loopback bind.
pub fn threshold_ms() -> u64 {
    if std::env::var_os("NIRULINK_TEST_BIND").is_some() {
        if let Some(ms) = std::env::var("NIRULINK_TEST_IDLE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms >= 100)
        {
            return ms;
        }
    }
    IDLE_MS
}

fn int64(v: u64) -> Int64 {
    Int64 {
        hi: (v >> 32) as i32,
        lo: v as u32,
    }
}

fn value(v: Int64) -> u64 {
    ((v.hi as i64) << 32 | v.lo as i64).max(0) as u64
}

/// The `IDLETIME` system counter.
fn idle_counter(c: &RustConnection) -> Result<sync::Counter> {
    c.sync_initialize(3, 1)?.reply()?;
    c.sync_list_system_counters()?
        .reply()?
        .counters
        .into_iter()
        .find(|s| s.name == b"IDLETIME")
        .map(|s| s.counter)
        .ok_or_else(|| "the X server has no IDLETIME counter".into())
}

/// The window `_NIRU_LOCK_READY` names, if it is there and viewable: a
/// killed locker leaves the property, not its window.
fn lock_window(c: &RustConnection, root: Window, atom: u32) -> Option<Window> {
    if atom == x11rb::NONE {
        return None;
    }
    let window = c
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|r| r.value32().and_then(|mut v| v.next()))?;
    c.get_window_attributes(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|a| a.map_state == MapState::VIEWABLE)
        .then_some(window)
}

fn locked_with(c: &RustConnection, root: Window, atom: u32) -> bool {
    lock_window(c, root, atom).is_some()
}

/// One look from a connection of its own (for a worker thread): the
/// milliseconds since the last input, and whether the screen is locked.
pub fn now() -> Result<(u64, bool)> {
    let (c, screen) = x11rb::connect(None).map_err(|e| format!("no X display ({e})"))?;
    let root = c.setup().roots[screen].root;
    let counter = idle_counter(&c)?;
    let idle = value(c.sync_query_counter(counter)?.reply()?.counter_value);
    let atom = c.intern_atom(true, b"_NIRU_LOCK_READY")?.reply()?.atom;
    Ok((idle, locked_with(&c, root, atom)))
}

/// The alarm on `serve`'s own connection.
pub struct Activity {
    counter: sync::Counter,
    alarm: sync::Alarm,
    threshold: u64,
    /// Since when the user has been away (the alarm now waits for input).
    away_since: Option<Instant>,
    root: Window,
    lock_atom: u32,
    /// Back while locked: how long the user was away, until the unlock.
    pending: Option<u64>,
    /// The lock window watched meanwhile (its unmap or end is the unlock
    /// too, in case the property stays).
    lock_win: Option<Window>,
}

impl Activity {
    pub fn new(c: &RustConnection, root: Window) -> Result<Self> {
        let counter = idle_counter(c)?;
        let threshold = threshold_ms();
        let alarm = c.generate_id()?;
        c.sync_create_alarm(
            alarm,
            &CreateAlarmAux::new()
                .counter(counter)
                .value_type(VALUETYPE::ABSOLUTE)
                .value(int64(threshold))
                .test_type(TESTTYPE::POSITIVE_COMPARISON)
                .delta(int64(0))
                .events(1),
        )?
        .check()?;
        let lock_atom = c.intern_atom(false, b"_NIRU_LOCK_READY")?.reply()?.atom;
        Ok(Self {
            counter,
            alarm,
            threshold,
            away_since: None,
            root,
            lock_atom,
            pending: None,
            lock_win: None,
        })
    }

    /// Remove the alarm (continue was turned off).
    pub fn stop(mut self, c: &RustConnection) {
        let _ = c.sync_destroy_alarm(self.alarm);
        if self.pending.is_some() {
            self.watch_root(c, false);
        }
        let _ = c.flush();
    }

    /// Watch the root's properties and the lock window while waiting for
    /// the unlock; nothing otherwise.
    fn watch_root(&mut self, c: &RustConnection, on: bool) {
        let mask = if on {
            EventMask::PROPERTY_CHANGE
        } else {
            EventMask::NO_EVENT
        };
        let _ = c.change_window_attributes(
            self.root,
            &ChangeWindowAttributesAux::new().event_mask(mask),
        );
        if let Some(w) = self.lock_win.take() {
            let _ = c.change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            );
        }
        if on {
            self.lock_win = lock_window(c, self.root, self.lock_atom);
            if let Some(w) = self.lock_win {
                let _ = c.change_window_attributes(
                    w,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                );
            }
        }
    }

    /// The lock may be gone: if so, the user is back.
    fn unlocked(&mut self, c: &RustConnection) -> Option<u64> {
        if self.locked(c) {
            return None;
        }
        self.watch_root(c, false);
        let _ = c.flush();
        self.pending.take()
    }

    fn arm(&self, c: &RustConnection, away: bool) {
        // Away: wait for input (the counter drops below the threshold);
        // here: wait for the threshold again.
        let (test, at) = if away {
            (TESTTYPE::NEGATIVE_COMPARISON, self.threshold - 1)
        } else {
            (TESTTYPE::POSITIVE_COMPARISON, self.threshold)
        };
        let _ = c.sync_change_alarm(
            self.alarm,
            &ChangeAlarmAux::new()
                .counter(self.counter)
                .value_type(VALUETYPE::ABSOLUTE)
                .value(int64(at))
                .test_type(test)
                .delta(int64(0))
                .events(1),
        );
        let _ = c.flush();
    }

    pub fn locked(&self, c: &RustConnection) -> bool {
        locked_with(c, self.root, self.lock_atom)
    }

    /// An X event. Returns how long the user was away (milliseconds) when
    /// they are back: input after the threshold, and the screen unlocked.
    pub fn handle(&mut self, c: &RustConnection, ev: &Event) -> Option<u64> {
        match ev {
            Event::SyncAlarmNotify(e) if e.alarm == self.alarm => match self.away_since {
                None => {
                    let idle = value(e.counter_value);
                    self.away_since = Some(
                        Instant::now()
                            .checked_sub(Duration::from_millis(idle))
                            .unwrap_or_else(Instant::now),
                    );
                    self.arm(c, true);
                    None
                }
                Some(since) => {
                    self.away_since = None;
                    self.arm(c, false);
                    let away = since.elapsed().as_millis() as u64;
                    if self.locked(c) {
                        if self.pending.is_none() {
                            self.watch_root(c, true);
                            let _ = c.flush();
                        }
                        self.pending = Some(self.pending.unwrap_or(0).max(away));
                        None
                    } else {
                        Some(self.pending.take().unwrap_or(0).max(away))
                    }
                }
            },
            Event::PropertyNotify(p)
                if p.window == self.root && p.atom == self.lock_atom && self.pending.is_some() =>
            {
                self.unlocked(c)
            }
            Event::UnmapNotify(u) if Some(u.window) == self.lock_win && self.pending.is_some() => {
                self.unlocked(c)
            }
            Event::DestroyNotify(d)
                if Some(d.window) == self.lock_win && self.pending.is_some() =>
            {
                self.unlocked(c)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_values_convert() {
        for v in [0u64, 1, 29_999, 30_000, u32::MAX as u64 + 5] {
            assert_eq!(value(int64(v)), v);
        }
        assert_eq!(value(Int64 { hi: -1, lo: 0 }), 0, "never negative");
    }
}
