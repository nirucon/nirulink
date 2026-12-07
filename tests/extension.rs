//! The browser extension stays what the README promises: its id is the one
//! the host trusts, its version is NIRULINK's, it asks for `tabs` and
//! `nativeMessaging` only, has no host permissions or content scripts,
//! stays out of private windows and loads no remote code.

use nirulink_proto::browser::{EXTENSION_ID, HOST_NAME};
use sha2::{Digest, Sha256};
use std::path::Path;

fn base64(text: &str) -> Vec<u8> {
    let value = |c: u8| -> u32 {
        match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("not base64: {c}"),
        }
    };
    let bytes: Vec<u8> = text.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= value(*c) << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    out
}

#[test]
fn the_extension_is_small_and_pinned() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("extension");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();

    // The id comes from the key: the first 16 bytes of its SHA-256, as a-p.
    let key = base64(manifest["key"].as_str().unwrap());
    let digest = Sha256::digest(&key);
    let id: String = digest[..16]
        .iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|n| (b'a' + n) as char)
        .collect();
    assert_eq!(id, EXTENSION_ID);

    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["manifest_version"], 3);
    assert_eq!(
        manifest["permissions"],
        serde_json::json!(["tabs", "nativeMessaging"])
    );
    assert_eq!(manifest["incognito"], "not_allowed");
    for absent in [
        "host_permissions",
        "optional_permissions",
        "optional_host_permissions",
        "content_scripts",
        "web_accessible_resources",
        "externally_connectable",
        "content_security_policy",
        "update_url",
    ] {
        assert!(manifest.get(absent).is_none(), "{absent} in the manifest");
    }

    // Only the files the README names.
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(files, vec!["background.js", "manifest.json"]);

    let js = std::fs::read_to_string(dir.join("background.js")).unwrap();
    assert!(js.contains(&format!("\"{HOST_NAME}\"")));
    for banned in [
        "fetch(",
        "XMLHttpRequest",
        "importScripts",
        "eval(",
        "new Function",
        "WebSocket",
        "chrome.cookies",
        "chrome.history",
        "chrome.scripting",
        "executeScript",
        "https://",
        "http://",
    ] {
        assert!(!js.contains(banned), "background.js uses {banned}");
    }
}
