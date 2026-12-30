//! Fleet pairing and "continue where you were": the messages for both.
//!
//! **Fleet pairing** (`nirulink trust --fleet`): the machine that runs it
//! connects to each of the owner's other machines and sends [`Fleet`]. The
//! other side has already checked the caller with its own `whois` (same
//! Tailscale user, untagged node) before it reads the frame; it answers
//! with [`FleetReply`], and with `dry_run` false it trusts the caller. The
//! caller trusts the other side only when that answer says so, so a pairing
//! is always mutual. It is the one message an unpaired peer may send, and
//! only a peer of the same user on an untagged node gets that far.
//!
//! **Continue** (between paired machines only): when the user becomes
//! active on a machine, it sends [`Ask`] to each paired machine that is
//! online and gets [`Presence`]: how long ago the user last touched that
//! machine and what it showed (the browser tab, the track, the document).
//! When the user picks Continue, it sends [`Take`] and gets a
//! [`crate::Snapshot`] with only the asked app states and file paths; the
//! files and DONE then follow as in a handoff.
//!
//! An older peer answers `Ask`, `Take` and `Fleet` with "expected hello"
//! (paired) or "not-trusted" (not paired); both are reported, never acted
//! on.

use serde::{Deserialize, Serialize};

/// The version of these messages.
pub const VERSION: u32 = 1;
/// The largest fleet or presence request read (the first frame of a
/// connection, before anything else is known).
pub const MAX_REQUEST: usize = 4 << 10;
/// The largest presence answer read.
pub const MAX_PRESENCE: usize = 64 << 10;
/// Titles, names and document paths are cut to this many bytes.
pub const MAX_TEXT: usize = 300;
/// Addresses longer than this are not offered.
pub const MAX_URL: usize = 2048;

/// Fleet pairing request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fleet {
    pub v: u32,
    /// The caller's name, for the other side's log (identity is `whois`).
    pub host: String,
    /// Only say whether it would pair; change nothing.
    pub dry_run: bool,
}

/// The answer to [`Fleet`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetReply {
    pub v: u32,
    /// The pairing is (or, in a dry run, would be) in place on this side.
    pub ok: bool,
    /// This side trusted the caller already.
    pub already: bool,
    /// This side's name and NIRULINK version, for the caller's list.
    pub host: String,
    pub nirulink: String,
    /// Why not (`fleet-off`, `tagged`, `error`).
    pub code: String,
    pub message: String,
}

/// "When were you last used, and what did you show?"
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ask {
    pub v: u32,
    /// The asking machine's name, for the log.
    pub host: String,
}

/// The answer to [`Ask`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Presence {
    pub v: u32,
    pub host: String,
    /// Milliseconds since the last keyboard or pointer input.
    pub idle_ms: u64,
    /// The screen is locked.
    pub locked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab: Option<Tab>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music: Option<Music>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document: Option<Document>,
}

/// The browser tab in front: the active tab of the focused window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tab {
    pub url: String,
    pub title: String,
}

/// What NIRUAMP (or NPLAY) has on.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Music {
    /// The contract app (`niruamp`, `nplay`).
    pub app: String,
    pub title: String,
    pub artist: String,
    /// Seconds into the track.
    pub position: f64,
    pub playing: bool,
    /// Tells tracks apart: the source and its stable id, or the file.
    pub key: String,
}

/// The document in front.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Document {
    /// The app that shows it (`nirunote`, `nirueditview`).
    pub app: String,
    /// `~`-relative.
    pub path: String,
}

impl Document {
    /// The file name, for the notification.
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// "Send me these to continue with."
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Take {
    pub v: u32,
    pub host: String,
    /// The player's state (and its current track's file).
    pub music: bool,
    /// This document's file (`~`-relative), when the source still shows it.
    pub document: String,
}

/// Cut `s` to at most `max` bytes on a character boundary.
pub fn cut(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

impl Presence {
    /// Bound what a peer sent: long texts are cut, odd addresses and paths
    /// dropped. Applied on both ends.
    pub fn sanitize(&mut self) {
        cut(&mut self.host, MAX_TEXT);
        if let Some(t) = self.tab.as_mut() {
            cut(&mut t.title, MAX_TEXT);
        }
        let tab_ok = self.tab.as_ref().is_some_and(|t| {
            t.url.len() <= MAX_URL
                && crate::browser::clean_url(&t.url).is_some_and(|u| !u.is_empty() && u == t.url)
        });
        if !tab_ok {
            self.tab = None;
        }
        if let Some(m) = self.music.as_mut() {
            cut(&mut m.title, MAX_TEXT);
            cut(&mut m.artist, MAX_TEXT);
            cut(&mut m.app, 64);
            cut(&mut m.key, MAX_URL);
            if !m.position.is_finite() || m.position < 0.0 {
                m.position = 0.0;
            }
        }
        if self
            .music
            .as_ref()
            .is_some_and(|m| m.title.is_empty() || m.key.is_empty())
        {
            self.music = None;
        }
        let doc_ok = self.document.as_ref().is_some_and(|d| {
            d.path.len() <= MAX_URL
                && d.path.starts_with("~/")
                && !d.path.chars().any(char::is_control)
                && d.path[2..]
                    .split('/')
                    .all(|p| !p.is_empty() && p != "." && p != "..")
        });
        if !doc_ok {
            self.document = None;
        }
    }
}

/// `mm:ss` (or `h:mm:ss`) for a position in seconds.
pub fn clock(secs: f64) -> String {
    let s = if secs.is_finite() && secs > 0.0 {
        secs as u64
    } else {
        0
    };
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_is_bounded_and_odd_items_are_dropped() {
        let mut p = Presence {
            host: "x".repeat(1000),
            tab: Some(Tab {
                url: "https://example.org/a".into(),
                title: "é".repeat(400),
            }),
            music: Some(Music {
                title: "Song".into(),
                key: "local:~/Music/a.flac".into(),
                position: f64::NAN,
                ..Default::default()
            }),
            document: Some(Document {
                app: "nirunote".into(),
                path: "~/Notes/plan.md".into(),
            }),
            ..Default::default()
        };
        p.sanitize();
        assert_eq!(p.host.len(), MAX_TEXT);
        assert!(p.tab.as_ref().unwrap().title.len() <= MAX_TEXT);
        assert_eq!(p.music.as_ref().unwrap().position, 0.0);
        assert_eq!(p.document.as_ref().unwrap().name(), "plan.md");
        for bad in [
            "javascript:alert(1)",
            "chrome://settings",
            "https://user:pw@example.org/",
            "",
        ] {
            let mut p = Presence {
                tab: Some(Tab {
                    url: bad.into(),
                    title: "t".into(),
                }),
                ..Default::default()
            };
            p.sanitize();
            assert!(p.tab.is_none(), "{bad}");
        }
        for bad in ["/etc/passwd", "~/../x", "~/a//b", "~/a/./b", "~/a\nb", "~"] {
            let mut p = Presence {
                document: Some(Document {
                    app: "nirunote".into(),
                    path: bad.into(),
                }),
                ..Default::default()
            };
            p.sanitize();
            assert!(p.document.is_none(), "{bad}");
        }
        let mut p = Presence {
            music: Some(Music::default()),
            ..Default::default()
        };
        p.sanitize();
        assert!(p.music.is_none(), "a track without a title or key");
    }

    #[test]
    fn positions_read_as_a_clock() {
        assert_eq!(clock(0.0), "00:00");
        assert_eq!(clock(83.9), "01:23");
        assert_eq!(clock(3725.0), "1:02:05");
        assert_eq!(clock(-4.0), "00:00");
    }
}
