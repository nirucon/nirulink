//! A fake Tailscale LocalAPI: a Unix socket that answers `status` and
//! `whois` with canned JSON, so identity checks run against real HTTP
//! without a tailnet.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const LOGIN: &str = "owner@example.com";

pub fn status_json(self_id: &str, peers: &[(&str, &str, &str, bool)]) -> String {
    let peers: Vec<String> = peers
        .iter()
        .map(|(id, host, ip, online)| {
            format!(
                r#""nodekey:{id}":{{"ID":"{id}","PublicKey":"nodekey:{id}","HostName":"{host}","DNSName":"{host}.test.ts.net.","TailscaleIPs":["{ip}"],"UserID":1,"Online":{online}}}"#
            )
        })
        .collect();
    format!(
        r#"{{"BackendState":"Running","Self":{{"ID":"{self_id}","PublicKey":"nodekey:{self_id}","HostName":"self","DNSName":"self.test.ts.net.","TailscaleIPs":["100.64.0.9"],"UserID":1,"Online":true}},"User":{{"1":{{"LoginName":"{LOGIN}","DisplayName":"Owner"}}}},"Peer":{{{}}}}}"#,
        peers.join(",")
    )
}

pub fn whois_json(id: &str, login: &str, tags: &[&str]) -> String {
    let tags = if tags.is_empty() {
        String::new()
    } else {
        format!(
            r#","Tags":[{}]"#,
            tags.iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    format!(
        r#"{{"Node":{{"ID":7,"StableID":"{id}","Key":"nodekey:{id}","Name":"{id}.test.ts.net.","Hostinfo":{{"Hostname":"liar"}}{tags}}},"UserProfile":{{"ID":1,"LoginName":"{login}"}},"CapMap":{{}}}}"#
    )
}

/// What the fake answers. `whois: None` answers 404 (unknown address).
#[derive(Clone, Default)]
pub struct Answers {
    pub status: String,
    pub whois: Option<String>,
}

pub struct FakeLocalApi {
    pub path: PathBuf,
    pub answers: Arc<Mutex<Answers>>,
    pub requests: Arc<Mutex<Vec<String>>>,
    /// `whois` answers for particular addresses (`127.0.0.1:PORT`); any
    /// other address gets `answers.whois`.
    pub by_addr: Arc<Mutex<HashMap<String, String>>>,
}

impl FakeLocalApi {
    pub fn start(dir: &std::path::Path, answers: Answers) -> Self {
        let path = dir.join("tailscaled.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let answers = Arc::new(Mutex::new(answers));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let by_addr: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let (a, r, b) = (
            Arc::clone(&answers),
            Arc::clone(&requests),
            Arc::clone(&by_addr),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                // Skip the headers.
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                r.lock().unwrap().push(target.clone());
                let answers = a.lock().unwrap().clone();
                let (code, body) = if target == "/localapi/v0/status" {
                    (200, answers.status)
                } else if let Some(w) = target
                    .strip_prefix("/localapi/v0/whois?addr=")
                    .and_then(|addr| b.lock().unwrap().get(addr).cloned())
                {
                    (200, w)
                } else if target.starts_with("/localapi/v0/whois?addr=") {
                    match answers.whois {
                        Some(w) => (200, w),
                        None => (404, "no match for IP:port\n".to_string()),
                    }
                } else {
                    (404, "not found\n".to_string())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.0 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            path,
            answers,
            requests,
            by_addr,
        }
    }

    /// Answer `whois` for `addr` with `json`.
    pub fn whois_for(&self, addr: &str, json: &str) {
        self.by_addr
            .lock()
            .unwrap()
            .insert(addr.to_string(), json.to_string());
    }

    pub fn set(&self, answers: Answers) {
        *self.answers.lock().unwrap() = answers;
    }
}
