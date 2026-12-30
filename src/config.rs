//! `~/.config/nirulink/config`: `key = value` lines, `#` comments. Each
//! feature reads its own keys; unknown keys and values are ignored, and the
//! last line of a key wins.

use std::path::Path;

/// The value of `key` in `text`, unquoted.
pub fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut found = None;
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let line = line.split(" #").next().unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                found = Some(v.trim().trim_matches('"'));
            }
        }
    }
    found
}

/// An on/off switch; `default` when it is missing or not a switch.
pub fn switch(text: &str, key: &str, default: bool) -> bool {
    match value(text, key).map(str::to_ascii_lowercase).as_deref() {
        Some("on" | "true" | "yes" | "1") => true,
        Some("off" | "false" | "no" | "0") => false,
        _ => default,
    }
}

/// A whole number within `min..=max`; `default` otherwise.
pub fn number(text: &str, key: &str, default: u64, min: u64, max: u64) -> u64 {
    value(text, key)
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| (min..=max).contains(n))
        .unwrap_or(default)
}

/// The config file's text (empty when there is none).
pub fn read(config_dir: &Path) -> String {
    std::fs::read_to_string(config_dir.join("config")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_switches_and_numbers() {
        let text = "# continue = off\ncontinue = OFF\nfleet=on # ok\ncontinue_window = 45\nbad = \nx = \"y\"\ncontinue_window = 0\n";
        assert!(!switch(text, "continue", true));
        assert!(switch(text, "fleet", false));
        assert!(switch(text, "missing", true));
        assert!(!switch("continue = maybe", "continue", false));
        assert_eq!(value(text, "x"), Some("y"));
        // The last line wins; out of range falls back to the default.
        assert_eq!(number(text, "continue_window", 30, 1, 1440), 30);
        assert_eq!(
            number("continue_window = 45", "continue_window", 30, 1, 1440),
            45
        );
        assert_eq!(
            number("continue_window = soon", "continue_window", 30, 1, 1440),
            30
        );
    }
}
