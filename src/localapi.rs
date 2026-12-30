//! The Tailscale LocalAPI over its Unix socket: who we are, who the peers
//! are, and who is behind a remote address (`whois`). No `tailscale`
//! process is started; one request is one short HTTP/1.0 exchange.

use crate::Result;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// Where tailscaled listens. `NIRULINK_LOCALAPI_SOCKET` points elsewhere
/// (the tests' fake LocalAPI); it can only change which LocalAPI is asked,
/// and every answer still goes through the checks in `trust::decide`.
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("NIRULINK_LOCALAPI_SOCKET") {
        return PathBuf::from(path);
    }
    for path in [
        "/var/run/tailscale/tailscaled.sock",
        "/run/tailscale/tailscaled.sock",
    ] {
        if std::path::Path::new(path).exists() {
            return PathBuf::from(path);
        }
    }
    PathBuf::from("/var/run/tailscale/tailscaled.sock")
}

/// `GET path` on the LocalAPI: status code and body.
pub fn get(path: &str) -> Result<(u16, Vec<u8>)> {
    let socket = socket_path();
    let mut s = UnixStream::connect(&socket)
        .map_err(|e| format!("Tailscale is not running here ({}: {e})", socket.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.set_write_timeout(Some(Duration::from_secs(3)))?;
    write!(
        s,
        "GET {path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\nUser-Agent: nirulink\r\n\r\n"
    )?;
    let mut raw = Vec::new();
    s.take(8 << 20).read_to_end(&mut raw)?;
    parse_response(&raw)
}

/// Split an HTTP response into its status and its (de-chunked) body.
pub fn parse_response(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("LocalAPI: malformed response")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or("LocalAPI: malformed status line")?;
    let chunked = lines.any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let body = &raw[end + 4..];
    Ok((
        status,
        if chunked {
            dechunk(body)?
        } else {
            body.to_vec()
        },
    ))
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("LocalAPI: bad chunk")?;
        let size = std::str::from_utf8(&body[..eol])
            .ok()
            .and_then(|s| usize::from_str_radix(s.split(';').next()?.trim(), 16).ok())
            .ok_or("LocalAPI: bad chunk size")?;
        body = &body[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size {
            return Err("LocalAPI: short chunk".into());
        }
        out.extend_from_slice(&body[..size]);
        body = body.get(size + 2..).unwrap_or(&[]);
    }
}

/// `ipnstate.Status`, the parts used here.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Status {
    #[serde(rename = "BackendState")]
    pub backend_state: String,
    #[serde(rename = "Self")]
    pub self_: PeerStatus,
    #[serde(rename = "Peer")]
    pub peer: Option<HashMap<String, PeerStatus>>,
    #[serde(rename = "User")]
    pub user: Option<HashMap<String, UserProfile>>,
}

/// `ipnstate.PeerStatus`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PeerStatus {
    /// The StableNodeID.
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "PublicKey")]
    pub public_key: String,
    /// What the node calls itself. Only for finding a peer by name; never
    /// part of a trust decision.
    #[serde(rename = "HostName")]
    pub host_name: String,
    #[serde(rename = "DNSName")]
    pub dns_name: String,
    #[serde(rename = "TailscaleIPs")]
    pub tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "UserID")]
    pub user_id: i64,
    #[serde(rename = "Tags")]
    pub tags: Option<Vec<String>>,
    #[serde(rename = "Online")]
    pub online: bool,
    /// A node another user shared into this tailnet.
    #[serde(rename = "ShareeNode")]
    pub sharee_node: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct UserProfile {
    #[serde(rename = "LoginName")]
    pub login_name: String,
}

/// `apitype.WhoIsResponse`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct WhoIs {
    #[serde(rename = "Node")]
    pub node: Option<Node>,
    #[serde(rename = "UserProfile")]
    pub user_profile: Option<UserProfile>,
}

/// `tailcfg.Node`, the parts used here. `Hostinfo` is deliberately not read:
/// the node reports it about itself.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Node {
    #[serde(rename = "StableID")]
    pub stable_id: String,
    #[serde(rename = "Key")]
    pub key: String,
    /// The MagicDNS name the coordination server assigned, for logs.
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Tags")]
    pub tags: Option<Vec<String>>,
}

impl Status {
    /// Our own login name.
    pub fn own_login(&self) -> Option<String> {
        self.user
            .as_ref()?
            .get(&self.self_.user_id.to_string())
            .map(|u| u.login_name.clone())
            .filter(|l| !l.is_empty())
    }

    pub fn peers(&self) -> impl Iterator<Item = &PeerStatus> {
        self.peer.iter().flat_map(|m| m.values())
    }

    /// The peer called `name`: its host name or the first label of its
    /// MagicDNS name (any case), its full MagicDNS name or one of its
    /// Tailscale addresses. A name two peers share is an error, not a guess.
    pub fn find_peer(&self, name: &str) -> Result<&PeerStatus> {
        let name = name.trim_end_matches('.');
        let matches: Vec<&PeerStatus> = self
            .peers()
            .filter(|p| {
                let dns = p.dns_name.trim_end_matches('.');
                p.host_name.eq_ignore_ascii_case(name)
                    || dns.eq_ignore_ascii_case(name)
                    || dns
                        .split('.')
                        .next()
                        .is_some_and(|l| l.eq_ignore_ascii_case(name))
                    || p.ips().any(|ip| ip == name)
            })
            .collect();
        match matches.as_slice() {
            [one] => Ok(one),
            [] => Err(format!("{name} is not a machine in this tailnet").into()),
            _ => Err(format!(
                "{name} names {} machines; use the full MagicDNS name or the Tailscale address",
                matches.len()
            )
            .into()),
        }
    }
}

impl PeerStatus {
    pub fn ips(&self) -> impl Iterator<Item = &str> {
        self.tailscale_ips.iter().flatten().map(String::as_str)
    }

    /// The short name to show.
    pub fn display_name(&self) -> String {
        let dns = self.dns_name.split('.').next().unwrap_or("");
        if dns.is_empty() {
            self.host_name.clone()
        } else {
            dns.to_string()
        }
    }
}

pub fn status() -> Result<Status> {
    let (code, body) = get("/localapi/v0/status")?;
    if code != 200 {
        return Err(format!("LocalAPI status answered {code}").into());
    }
    Ok(serde_json::from_slice(&body)?)
}

/// Who is behind `addr`. `None` when the address belongs to no node of the
/// tailnet (the LocalAPI answers 404).
pub fn whois(addr: SocketAddr) -> Result<Option<WhoIs>> {
    let (code, body) = get(&format!("/localapi/v0/whois?addr={addr}"))?;
    match code {
        200 => Ok(Some(serde_json::from_slice(&body)?)),
        404 => Ok(None),
        _ => Err(format!("LocalAPI whois answered {code}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_chunked_responses_parse() {
        let (code, body) =
            parse_response(b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}")
                .unwrap();
        assert_eq!((code, body.as_slice()), (200, &b"{\"a\":1}"[..]));
        let (code, body) = parse_response(
            b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nno m\r\n5\r\natch.\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!((code, body.as_slice()), (404, &b"no match."[..]));
        assert!(parse_response(b"garbage").is_err());
    }

    #[test]
    fn peers_are_found_by_name_dns_or_address_never_by_guess() {
        let status: Status = serde_json::from_str(
            r#"{"Self":{"ID":"nSELF","UserID":1},"User":{"1":{"LoginName":"me@x"}},
               "Peer":{"k1":{"ID":"nA","HostName":"void3","DNSName":"void3.tail.ts.net.","TailscaleIPs":["100.64.0.3"]},
                       "k2":{"ID":"nB","HostName":"laptop","DNSName":"laptop-1.tail.ts.net.","TailscaleIPs":["100.64.0.4"]},
                       "k3":{"ID":"nC","HostName":"laptop","DNSName":"laptop-2.tail.ts.net.","TailscaleIPs":["100.64.0.5"]}}}"#,
        )
        .unwrap();
        assert_eq!(status.own_login().as_deref(), Some("me@x"));
        assert_eq!(status.find_peer("VOID3").unwrap().id, "nA");
        assert_eq!(status.find_peer("void3.tail.ts.net.").unwrap().id, "nA");
        assert_eq!(status.find_peer("100.64.0.4").unwrap().id, "nB");
        assert_eq!(status.find_peer("laptop-2").unwrap().id, "nC");
        assert!(status.find_peer("laptop").is_err());
        assert!(status.find_peer("nowhere").is_err());
    }
}
