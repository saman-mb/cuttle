use anyhow::{anyhow, Result};
use async_trait::async_trait;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt;
use std::io::{BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::process::Stdio;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::oneshot;

pub const DEFAULT_CONTROLLER_PORT: u16 = 8099;
pub const UDP_DISCOVERY_PORT: u16 = 8098;
pub const MDNS_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_PORT: u16 = 5353;
pub const MDNS_SERVICE_TYPE: &str = "_cuttle._tcp";
pub const MDNS_SERVICE_FQDN: &str = "_cuttle._tcp.local.";
pub const UDP_PROBE_MAGIC: &str = "cuttle-discover-v1";

/// Unambiguous 31-character alphabet (no 0/O/1/I/L) for human-transcribable pairing codes.
const PAIRING_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
const PAIRING_CODE_CHARS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiscoveryMethod {
    Explicit,
    Tailscale,
    Mdns,
    Udp,
    Prompt,
}

impl DiscoveryMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Tailscale => "tailscale",
            Self::Mdns => "mdns",
            Self::Udp => "udp",
            Self::Prompt => "prompt",
        }
    }
}

impl fmt::Display for DiscoveryMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredCoordinator {
    pub url: String,
    pub method: DiscoveryMethod,
    pub name: Option<String>,
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn loopback_only_discovery() -> bool {
    env_truthy("CUTTLE_DISCOVERY_LOOPBACK_ONLY")
}

#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub controller_port: u16,
    pub udp_port: u16,
    pub timeout: Duration,
    pub allow_prompt: bool,
    pub explicit_url: Option<String>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        let udp_port = std::env::var("CUTTLE_DISCOVERY_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(UDP_DISCOVERY_PORT);
        Self {
            controller_port: DEFAULT_CONTROLLER_PORT,
            udp_port,
            timeout: Duration::from_millis(1500),
            allow_prompt: true,
            explicit_url: None,
        }
    }
}

/// Generate a random 8-character pairing code formatted as `XXXX-XXXX` (~40 bits of entropy).
pub fn generate_pairing_code() -> String {
    let mut rng = rand::thread_rng();
    let alphabet_len = PAIRING_ALPHABET.len() as u8;
    let limit = (u8::MAX / alphabet_len) * alphabet_len;
    let mut out = String::with_capacity(PAIRING_CODE_CHARS + 1);
    let mut buf = [0u8; 16];
    let mut count = 0;
    while count < PAIRING_CODE_CHARS {
        rng.fill_bytes(&mut buf);
        for b in buf {
            if b >= limit {
                continue;
            }
            if count == 4 {
                out.push('-');
            }
            out.push(PAIRING_ALPHABET[(b % alphabet_len) as usize] as char);
            count += 1;
            if count == PAIRING_CODE_CHARS {
                break;
            }
        }
    }
    out
}

/// Normalize and validate a pairing code (`k7m3p9qx`, `K7M3-P9QX`, `k7m3 p9qx` -> `K7M3-P9QX`).
/// Returns `None` if the code has invalid length or characters outside the pairing alphabet.
pub fn normalize_pairing_code(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, '-' | ' ' | '\t' | '_'))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if cleaned.len() != PAIRING_CODE_CHARS {
        return None;
    }
    if !cleaned
        .bytes()
        .all(|b| PAIRING_ALPHABET.contains(&b))
    {
        return None;
    }
    Some(format!("{}-{}", &cleaned[..4], &cleaned[4..]))
}

/// Check whether `raw` looks like a legacy `cuttle-join-<base64>` token.
pub fn is_legacy_join_token(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("cuttle-join-") && trimmed.len() > 16 && !trimmed.contains(char::is_whitespace)
}

/// Validate and normalize either a short pairing code or a legacy join token.
pub fn validate_join_secret(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Some(code) = normalize_pairing_code(trimmed) {
        return Ok(code);
    }
    if is_legacy_join_token(trimmed) {
        return Ok(trimmed.to_string());
    }
    Err(anyhow!(
        "invalid pairing code '{trimmed}' — expected an 8-character code from `cuttle node add` (e.g. K7M3-P9QX)"
    ))
}

/// Normalize a user-supplied coordinator URL or host[:port] into `http(s)://host:port`.
pub fn normalize_coordinator_url(raw: &str, default_port: u16) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(anyhow!("coordinator URL cannot be empty or contain whitespace"));
    }
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        ("http", r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else if trimmed.contains("://") {
        return Err(anyhow!(
            "unsupported scheme in coordinator URL '{trimmed}' (use http:// or https://)"
        ));
    } else {
        ("http", trimmed)
    };

    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{}", p.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err(anyhow!("missing host in coordinator URL '{trimmed}'"));
    }

    let formatted_authority = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return Err(anyhow!("unclosed IPv6 bracket in '{trimmed}'"));
        };
        let host_part = &authority[..=end];
        let after = &authority[end + 1..];
        if after.is_empty() {
            format!("{host_part}:{default_port}")
        } else if let Some(port_str) = after.strip_prefix(':') {
            let port: u16 = port_str
                .parse()
                .map_err(|_| anyhow!("invalid port '{port_str}' in '{trimmed}'"))?;
            format!("{host_part}:{port}")
        } else {
            return Err(anyhow!("invalid authority '{authority}' in '{trimmed}'"));
        }
    } else if authority.matches(':').count() > 1 {
        // Bare IPv6 address without brackets
        let ip: std::net::Ipv6Addr = authority
            .parse()
            .map_err(|_| anyhow!("invalid IPv6 address '{authority}'"))?;
        format!("[{ip}]:{default_port}")
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(anyhow!("missing host in coordinator URL '{trimmed}'"));
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| anyhow!("invalid port '{port_str}' in '{trimmed}'"))?;
        format!("{host}:{port}")
    } else {
        format!("{authority}:{default_port}")
    };

    let clean_path = if path == "/" { String::new() } else { path };
    Ok(format!("{scheme}://{formatted_authority}{clean_path}"))
}

fn format_url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

// ---------------------------------------------------------------------------
// Traits for deterministic unit & integration testing
// ---------------------------------------------------------------------------

#[async_trait]
pub trait TailscalePeerSource: Send + Sync {
    async fn peer_candidates(&self, controller_port: u16) -> Vec<DiscoveredCoordinator>;
}

#[async_trait]
pub trait MdnsBrowser: Send + Sync {
    async fn browse(&self, timeout: Duration) -> Vec<DiscoveredCoordinator>;
}

#[async_trait]
pub trait UdpBroadcaster: Send + Sync {
    async fn discover(&self, timeout: Duration) -> Vec<DiscoveredCoordinator>;
}

#[async_trait]
pub trait CoordinatorProber: Send + Sync {
    async fn is_coordinator(&self, url: &str) -> bool;
}

pub trait UrlPrompter: Send + Sync {
    fn prompt_coordinator_url(&self) -> Result<Option<String>>;
}

// ---------------------------------------------------------------------------
// Stage 1: Tailscale peer discovery
// ---------------------------------------------------------------------------

/// Parse the output of `tailscale status --json` into candidate coordinator endpoints.
/// Only returns peers when `BackendState` is `"Running"` (or absent in synthetic fixtures)
/// and the peer is `Online: true`. Active peers are ordered before idle peers.
pub fn parse_tailscale_status_json(json_str: &str, controller_port: u16) -> Vec<DiscoveredCoordinator> {
    let Ok(root) = serde_json::from_str::<Value>(json_str) else {
        return Vec::new();
    };
    if let Some(state) = root.get("BackendState").and_then(|v| v.as_str()) {
        if state != "Running" {
            return Vec::new();
        }
    }
    let Some(peers) = root.get("Peer").and_then(|v| v.as_object()) else {
        return Vec::new();
    };

    let mut ranked: Vec<(bool, String, DiscoveredCoordinator)> = Vec::new();
    for peer in peers.values() {
        let online = peer.get("Online").and_then(|v| v.as_bool()).unwrap_or(false);
        if !online {
            continue;
        }
        let Some(ips) = peer.get("TailscaleIPs").and_then(|v| v.as_array()) else {
            continue;
        };
        let parsed_ips: Vec<IpAddr> = ips
            .iter()
            .filter_map(|v| v.as_str())
            .filter_map(|s| s.parse::<IpAddr>().ok())
            .collect();
        // Prefer IPv4 Tailscale address (100.64.0.0/10), fall back to IPv6.
        let Some(chosen_ip) = parsed_ips
            .iter()
            .copied()
            .find(IpAddr::is_ipv4)
            .or_else(|| parsed_ips.first().copied())
        else {
            continue;
        };
        let name = peer
            .get("HostName")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                peer.get("DNSName")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim_end_matches('.'))
                    .filter(|s| !s.is_empty())
            })
            .map(ToString::to_string);
        let active = peer.get("Active").and_then(|v| v.as_bool()).unwrap_or(false);
        let url = format_url(chosen_ip, controller_port);
        let sort_key = name.clone().unwrap_or_else(|| url.clone());
        ranked.push((
            !active, // false (active) sorts before true (idle)
            sort_key,
            DiscoveredCoordinator {
                url,
                method: DiscoveryMethod::Tailscale,
                name,
            },
        ));
    }

    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = HashSet::new();
    ranked
        .into_iter()
        .map(|(_, _, c)| c)
        .filter(|c| seen.insert(c.url.clone()))
        .collect()
}

pub struct SystemTailscalePeerSource;

#[async_trait]
impl TailscalePeerSource for SystemTailscalePeerSource {
    async fn peer_candidates(&self, controller_port: u16) -> Vec<DiscoveredCoordinator> {
        if loopback_only_discovery() {
            return Vec::new();
        }
        let fut = tokio::process::Command::new("tailscale")
            .args(["status", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(3), fut).await else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&out.stdout);
        parse_tailscale_status_json(&text, controller_port)
    }
}

// ---------------------------------------------------------------------------
// Stage 2: mDNS `_cuttle._tcp` wire protocol + OS helpers
// ---------------------------------------------------------------------------

const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_PTR: u16 = 12;
const DNS_TYPE_TXT: u16 = 16;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;
const DNS_CLASS_IN_QU: u16 = 0x8001;

fn write_dns_name(buf: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        buf.push(len as u8);
        buf.extend_from_slice(&bytes[..len]);
    }
    buf.push(0);
}

fn read_dns_name(packet: &[u8], mut offset: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut end_offset = None;
    let mut jumps = 0u8;

    loop {
        if offset >= packet.len() {
            return None;
        }
        let len = packet[offset];
        if len == 0 {
            let next = offset + 1;
            let final_off = end_offset.unwrap_or(next);
            return Some((format!("{}.", labels.join(".")), final_off));
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 1 >= packet.len() {
                return None;
            }
            if end_offset.is_none() {
                end_offset = Some(offset + 2);
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (packet[offset + 1] as usize);
            if ptr >= packet.len() || jumps >= 16 {
                return None;
            }
            offset = ptr;
            jumps += 1;
            continue;
        }
        let llen = len as usize;
        let start = offset + 1;
        let stop = start.checked_add(llen)?;
        if stop > packet.len() {
            return None;
        }
        let label = std::str::from_utf8(&packet[start..stop]).ok()?;
        labels.push(label.to_string());
        offset = stop;
    }
}

/// Encode an RFC 6762 mDNS PTR query for `_cuttle._tcp.local.`.
pub fn encode_mdns_ptr_query(service_fqdn: &str, unicast_response: bool) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    // Header: ID=0, Flags=0 (standard query), QDCOUNT=1, AN=0, NS=0, AR=0
    pkt.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    write_dns_name(&mut pkt, service_fqdn);
    pkt.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
    let qclass = if unicast_response {
        DNS_CLASS_IN_QU
    } else {
        DNS_CLASS_IN
    };
    pkt.extend_from_slice(&qclass.to_be_bytes());
    pkt
}

/// Check whether an incoming mDNS packet is a query asking for `_cuttle._tcp.local.`.
pub fn is_mdns_cuttle_query(packet: &[u8]) -> bool {
    if packet.len() < 12 {
        return false;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // QR bit == 0 means query
    if (flags & 0x8000) != 0 {
        return false;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    let mut offset = 12;
    for _ in 0..qdcount {
        let Some((name, next)) = read_dns_name(packet, offset) else {
            return false;
        };
        if next + 4 > packet.len() {
            return false;
        }
        let qtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        offset = next + 4;
        if name.eq_ignore_ascii_case(MDNS_SERVICE_FQDN) && (qtype == DNS_TYPE_PTR || qtype == 255) {
            return true;
        }
    }
    false
}

fn push_rr(pkt: &mut Vec<u8>, name: &str, rtype: u16, ttl: u32, rdata: &[u8]) {
    write_dns_name(pkt, name);
    pkt.extend_from_slice(&rtype.to_be_bytes());
    pkt.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    pkt.extend_from_slice(&ttl.to_be_bytes());
    pkt.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    pkt.extend_from_slice(rdata);
}

/// Encode an RFC 6762 mDNS response advertising `_cuttle._tcp.local.` (PTR + SRV + TXT + A).
/// Strictly carries service address metadata — never tokens or credentials.
pub fn encode_mdns_response(
    instance_name: &str,
    host_fqdn: &str,
    ip: Ipv4Addr,
    port: u16,
    txt: &[(&str, &str)],
) -> Vec<u8> {
    let instance_fqdn = format!("{instance_name}.{MDNS_SERVICE_FQDN}");
    let mut pkt = Vec::with_capacity(256);
    // Header: ID=0, Flags=0x8400 (QR=1, AA=1), QD=0, AN=1 (PTR), NS=0, AR=3 (SRV, TXT, A)
    pkt.extend_from_slice(&[0, 0, 0x84, 0x00, 0, 0, 0, 1, 0, 0, 0, 3]);

    // PTR record: _cuttle._tcp.local. -> <instance>._cuttle._tcp.local.
    let mut ptr_rdata = Vec::new();
    write_dns_name(&mut ptr_rdata, &instance_fqdn);
    push_rr(&mut pkt, MDNS_SERVICE_FQDN, DNS_TYPE_PTR, 120, &ptr_rdata);

    // SRV record: <instance>._cuttle._tcp.local. -> priority=0, weight=0, port, target
    let mut srv_rdata = Vec::new();
    srv_rdata.extend_from_slice(&0u16.to_be_bytes());
    srv_rdata.extend_from_slice(&0u16.to_be_bytes());
    srv_rdata.extend_from_slice(&port.to_be_bytes());
    write_dns_name(&mut srv_rdata, host_fqdn);
    push_rr(&mut pkt, &instance_fqdn, DNS_TYPE_SRV, 120, &srv_rdata);

    // TXT record
    let mut txt_rdata = Vec::new();
    if txt.is_empty() {
        txt_rdata.push(0);
    } else {
        for (k, v) in txt {
            let kv = format!("{k}={v}");
            let b = kv.as_bytes();
            let len = b.len().min(255);
            txt_rdata.push(len as u8);
            txt_rdata.extend_from_slice(&b[..len]);
        }
    }
    push_rr(&mut pkt, &instance_fqdn, DNS_TYPE_TXT, 120, &txt_rdata);

    // A record
    push_rr(&mut pkt, host_fqdn, DNS_TYPE_A, 120, &ip.octets());

    pkt
}

/// Decode an RFC 6762 mDNS response for `_cuttle._tcp.local.` into a `DiscoveredCoordinator`.
pub fn decode_mdns_response(packet: &[u8], fallback_ip: IpAddr) -> Option<DiscoveredCoordinator> {
    if packet.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if (flags & 0x8000) == 0 {
        return None; // Not a response
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;

    let mut offset = 12;
    for _ in 0..qdcount {
        let (_, next) = read_dns_name(packet, offset)?;
        if next + 4 > packet.len() {
            return None;
        }
        offset = next + 4;
    }

    let mut ptr_instance: Option<String> = None;
    let mut srv_port: Option<u16> = None;
    let mut srv_target: Option<String> = None;
    let mut a_records: Vec<(String, Ipv4Addr)> = Vec::new();
    let mut cluster_name: Option<String> = None;

    let total_rrs = ancount.saturating_add(nscount).saturating_add(arcount);
    for _ in 0..total_rrs {
        let (rr_name, next) = read_dns_name(packet, offset)?;
        if next + 10 > packet.len() {
            break;
        }
        let rtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        let rdlength = u16::from_be_bytes([packet[next + 8], packet[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start.checked_add(rdlength)?;
        if rdata_end > packet.len() {
            break;
        }

        match rtype {
            DNS_TYPE_PTR if rr_name.eq_ignore_ascii_case(MDNS_SERVICE_FQDN) => {
                if let Some((target, _)) = read_dns_name(packet, rdata_start) {
                    ptr_instance = Some(target);
                }
            }
            DNS_TYPE_SRV => {
                if rdlength >= 6 {
                    let port = u16::from_be_bytes([packet[rdata_start + 4], packet[rdata_start + 5]]);
                    if let Some((target, _)) = read_dns_name(packet, rdata_start + 6) {
                        let matches_cuttle = rr_name
                            .to_ascii_lowercase()
                            .ends_with(&format!(".{}", MDNS_SERVICE_FQDN));
                        if matches_cuttle || ptr_instance.as_deref() == Some(rr_name.as_str()) {
                            srv_port = Some(port);
                            srv_target = Some(target);
                        }
                    }
                }
            }
            DNS_TYPE_A if rdlength == 4 => {
                let ip = Ipv4Addr::new(
                    packet[rdata_start],
                    packet[rdata_start + 1],
                    packet[rdata_start + 2],
                    packet[rdata_start + 3],
                );
                a_records.push((rr_name, ip));
            }
            DNS_TYPE_TXT => {
                let mut pos = rdata_start;
                while pos < rdata_end {
                    let slen = packet[pos] as usize;
                    pos += 1;
                    if pos + slen > rdata_end {
                        break;
                    }
                    if let Ok(entry) = std::str::from_utf8(&packet[pos..pos + slen]) {
                        if let Some(val) = entry.strip_prefix("cluster=") {
                            if !val.is_empty() {
                                cluster_name = Some(val.to_string());
                            }
                        }
                    }
                    pos += slen;
                }
            }
            _ => {}
        }
        offset = rdata_end;
    }

    let port = srv_port?;
    if port == 0 {
        return None;
    }

    let chosen_ip = srv_target
        .as_deref()
        .and_then(|target| {
            a_records
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(target))
                .map(|(_, ip)| IpAddr::V4(*ip))
        })
        .or_else(|| a_records.first().map(|(_, ip)| IpAddr::V4(*ip)))
        .unwrap_or(fallback_ip);

    let name = cluster_name.or_else(|| {
        ptr_instance
            .as_deref()
            .and_then(|inst| inst.split('.').next())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    });

    Some(DiscoveredCoordinator {
        url: format_url(chosen_ip, port),
        method: DiscoveryMethod::Mdns,
        name,
    })
}

/// Parse `avahi-browse -r -t -p _cuttle._tcp` parseable output lines.
/// Example line: `=;eth0;IPv4;my-cluster;_cuttle._tcp;local;studio.local;10.0.0.30;8099;"role=coordinator"`
pub fn parse_avahi_browse_output(text: &str) -> Vec<DiscoveredCoordinator> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        if !line.starts_with("=;") {
            continue;
        }
        let cols: Vec<&str> = line.split(';').collect();
        if cols.len() < 9 {
            continue;
        }
        if cols[4] != MDNS_SERVICE_TYPE {
            continue;
        }
        let instance = cols[3].trim();
        let Ok(ip) = cols[7].trim().parse::<IpAddr>() else {
            continue;
        };
        let Ok(port) = cols[8].trim().parse::<u16>() else {
            continue;
        };
        if port == 0 {
            continue;
        }
        let url = format_url(ip, port);
        if seen.insert(url.clone()) {
            out.push(DiscoveredCoordinator {
                url,
                method: DiscoveryMethod::Mdns,
                name: (!instance.is_empty()).then(|| instance.to_string()),
            });
        }
    }
    out
}

/// Parse instance names from `dns-sd -B _cuttle._tcp local` output.
pub fn parse_dnssd_browse_instances(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.contains(MDNS_SERVICE_TYPE) || !trimmed.contains("Add") {
            continue;
        }
        if let Some((_, rhs)) = trimmed.split_once(MDNS_SERVICE_TYPE) {
            let inst = rhs.trim_start_matches('.').trim();
            if !inst.is_empty() && seen.insert(inst.to_string()) {
                out.push(inst.to_string());
            }
        }
    }
    out
}

/// Parse `host:port` from `dns-sd -L <instance> _cuttle._tcp local` output.
/// Matches lines like: `... can be reached at Samans-Mac-Studio.local.:8099 (interface 15)`
pub fn parse_dnssd_lookup_output(text: &str) -> Option<(String, u16)> {
    for line in text.lines() {
        let Some((_, after)) = line.split_once("can be reached at ") else {
            continue;
        };
        let host_port = after.split_whitespace().next()?;
        let (host, port_str) = host_port.rsplit_once(':')?;
        let port: u16 = port_str.parse().ok()?;
        let clean_host = host.trim_end_matches('.');
        if !clean_host.is_empty() && port > 0 {
            return Some((clean_host.to_string(), port));
        }
    }
    None
}

/// Send an RFC 6762 `_cuttle._tcp.local.` PTR query to `target_addr` and collect responses.
pub async fn mdns_query_once(
    target_addr: SocketAddr,
    timeout: Duration,
) -> Result<Vec<DiscoveredCoordinator>> {
    let bind_addr = if target_addr.ip().is_loopback() {
        "127.0.0.1:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr).await?;
    let query = encode_mdns_ptr_query(MDNS_SERVICE_FQDN, true);
    sock.send_to(&query, target_addr).await?;

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 2048];
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let rem = deadline - now;
        match tokio::time::timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) => {
                if let Some(coord) = decode_mdns_response(&buf[..n], src.ip()) {
                    if seen.insert(coord.url.clone()) {
                        found.push(coord);
                    }
                }
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }
    Ok(found)
}

/// Handle for an active mDNS responder/advertiser; stops cleanly on drop.
pub struct MdnsAdvertiserHandle {
    pub local_addr: Option<SocketAddr>,
    shutdown: Option<oneshot::Sender<()>>,
    os_child: Option<std::process::Child>,
}

impl Drop for MdnsAdvertiserHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(mut child) = self.os_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Spawn an in-process RFC 6762 mDNS responder bound to `bind_addr` (use `127.0.0.1:0` in tests).
pub async fn spawn_mdns_responder_on(
    bind_addr: &str,
    controller_port: u16,
    instance_name: String,
    advertise_ip: Ipv4Addr,
    join_multicast: bool,
) -> Result<MdnsAdvertiserHandle> {
    let sock = UdpSocket::bind(bind_addr).await?;
    if join_multicast {
        let _ = sock.join_multicast_v4(MDNS_MULTICAST_ADDR, Ipv4Addr::UNSPECIFIED);
    }
    let local_addr = sock.local_addr()?;
    let host_fqdn = format!("{instance_name}.local.");
    let response = encode_mdns_response(
        &instance_name,
        &host_fqdn,
        advertise_ip,
        controller_port,
        &[("role", "coordinator"), ("cluster", &instance_name)],
    );

    let (tx, mut rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, src)) = res else { break };
                    if is_mdns_cuttle_query(&buf[..n]) {
                        let _ = sock.send_to(&response, src).await;
                    }
                }
            }
        }
    });

    Ok(MdnsAdvertiserHandle {
        local_addr: Some(local_addr),
        shutdown: Some(tx),
        os_child: None,
    })
}

fn spawn_os_mdns_advertiser(instance_name: &str, controller_port: u16) -> Option<std::process::Child> {
    let port_str = controller_port.to_string();
    #[cfg(target_os = "macos")]
    {
        if which::which("dns-sd").is_ok() {
            return std::process::Command::new("dns-sd")
                .args([
                    "-R",
                    instance_name,
                    MDNS_SERVICE_TYPE,
                    "local",
                    &port_str,
                    "role=coordinator",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
        }
    }
    #[cfg(target_os = "linux")]
    {
        if which::which("avahi-publish-service").is_ok() {
            return std::process::Command::new("avahi-publish-service")
                .args([
                    instance_name,
                    MDNS_SERVICE_TYPE,
                    &port_str,
                    "role=coordinator",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
        }
    }
    let _ = (instance_name, port_str);
    None
}

async fn browse_os_mdns(timeout: Duration) -> Vec<DiscoveredCoordinator> {
    #[cfg(target_os = "linux")]
    {
        if which::which("avahi-browse").is_ok() {
            let fut = tokio::process::Command::new("avahi-browse")
                .args(["-r", "-t", "-p", MDNS_SERVICE_TYPE])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output();
            if let Ok(Ok(out)) = tokio::time::timeout(timeout, fut).await {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    return parse_avahi_browse_output(&text);
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if which::which("dns-sd").is_ok() {
            // `dns-sd -B` runs indefinitely; collect its stdout briefly and kill it.
            let browse_wait = timeout.min(Duration::from_millis(800));
            if let Ok(mut child) = tokio::process::Command::new("dns-sd")
                .args(["-B", MDNS_SERVICE_TYPE, "local"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                tokio::time::sleep(browse_wait).await;
                let _ = child.kill().await;
                if let Ok(out) = child.wait_with_output().await {
                    let text = String::from_utf8_lossy(&out.stdout);
                    let instances = parse_dnssd_browse_instances(&text);
                    let mut results = Vec::new();
                    for inst in instances {
                        if let Ok(mut lchild) = tokio::process::Command::new("dns-sd")
                            .args(["-L", &inst, MDNS_SERVICE_TYPE, "local"])
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null())
                            .spawn()
                        {
                            tokio::time::sleep(Duration::from_millis(400)).await;
                            let _ = lchild.kill().await;
                            if let Ok(lout) = lchild.wait_with_output().await {
                                let ltext = String::from_utf8_lossy(&lout.stdout);
                                if let Some((host, port)) = parse_dnssd_lookup_output(&ltext) {
                                    let resolved_ip = tokio::net::lookup_host((host.as_str(), port))
                                        .await
                                        .ok()
                                        .and_then(|mut addrs| {
                                            let all: Vec<SocketAddr> = addrs.by_ref().collect();
                                            all.iter()
                                                .find(|a| a.is_ipv4())
                                                .or_else(|| all.first())
                                                .map(|a| a.ip())
                                        });
                                    let url = match resolved_ip {
                                        Some(ip) => format_url(ip, port),
                                        None => format!("http://{host}:{port}"),
                                    };
                                    results.push(DiscoveredCoordinator {
                                        url,
                                        method: DiscoveryMethod::Mdns,
                                        name: Some(inst),
                                    });
                                }
                            }
                        }
                    }
                    return results;
                }
            }
        }
    }
    let _ = timeout;
    Vec::new()
}

pub struct SystemMdnsBrowser;

#[async_trait]
impl MdnsBrowser for SystemMdnsBrowser {
    async fn browse(&self, timeout: Duration) -> Vec<DiscoveredCoordinator> {
        if loopback_only_discovery() {
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut seen = HashSet::new();

        let target = SocketAddr::V4(SocketAddrV4::new(MDNS_MULTICAST_ADDR, MDNS_PORT));
        if let Ok(direct) = mdns_query_once(target, timeout.min(Duration::from_millis(900))).await {
            for c in direct {
                if seen.insert(c.url.clone()) {
                    results.push(c);
                }
            }
        }
        if results.is_empty() {
            for c in browse_os_mdns(timeout).await {
                if seen.insert(c.url.clone()) {
                    results.push(c);
                }
            }
        }
        results
    }
}

// ---------------------------------------------------------------------------
// Stage 3: UDP broadcast discovery (address resolution only — zero secrets)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UdpDiscoveryRequest {
    pub magic: String,
    pub op: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UdpDiscoveryResponse {
    pub magic: String,
    pub op: String,
    pub port: u16,
    #[serde(default)]
    pub cluster: Option<String>,
}

impl UdpDiscoveryRequest {
    pub fn probe() -> Self {
        Self {
            magic: UDP_PROBE_MAGIC.to_string(),
            op: "who-is-coordinator".to_string(),
        }
    }

    pub fn is_valid_probe(&self) -> bool {
        self.magic == UDP_PROBE_MAGIC && self.op == "who-is-coordinator"
    }
}

impl UdpDiscoveryResponse {
    pub fn coordinator(port: u16, cluster: Option<String>) -> Self {
        Self {
            magic: UDP_PROBE_MAGIC.to_string(),
            op: "coordinator".to_string(),
            port,
            cluster,
        }
    }

    pub fn is_valid_coordinator(&self) -> bool {
        self.magic == UDP_PROBE_MAGIC && self.op == "coordinator" && self.port > 0
    }
}

pub struct UdpResponderHandle {
    pub local_addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for UdpResponderHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Start a UDP discovery responder on `bind_addr` (e.g. `0.0.0.0:8098` or `127.0.0.1:0`).
pub async fn spawn_udp_responder(
    bind_addr: &str,
    controller_port: u16,
    cluster_name: Option<String>,
) -> Result<UdpResponderHandle> {
    let sock = UdpSocket::bind(bind_addr).await?;
    let local_addr = sock.local_addr()?;
    let reply_bytes = serde_json::to_vec(&UdpDiscoveryResponse::coordinator(
        controller_port,
        cluster_name,
    ))?;

    let (tx, mut rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, src)) = res else { break };
                    if let Ok(req) = serde_json::from_slice::<UdpDiscoveryRequest>(&buf[..n]) {
                        if req.is_valid_probe() {
                            let _ = sock.send_to(&reply_bytes, src).await;
                        }
                    }
                }
            }
        }
    });

    Ok(UdpResponderHandle {
        local_addr,
        shutdown: Some(tx),
    })
}

/// Send UDP discovery probes to `target` and return discovered coordinator URLs.
pub async fn udp_discover_target(
    target: SocketAddr,
    broadcast: bool,
    timeout: Duration,
) -> Result<Vec<DiscoveredCoordinator>> {
    let bind_addr = if target.ip().is_loopback() {
        "127.0.0.1:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr).await?;
    if broadcast {
        let _ = sock.set_broadcast(true);
    }
    let payload = serde_json::to_vec(&UdpDiscoveryRequest::probe())?;
    sock.send_to(&payload, target).await?;

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut resent = false;
    let mut buf = [0u8; 1024];

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let step = if !found.is_empty() {
            // Short grace window after first response to catch any second coordinator.
            Duration::from_millis(120).min(deadline - now)
        } else if !resent {
            Duration::from_millis(350).min(deadline - now)
        } else {
            deadline - now
        };

        match tokio::time::timeout(step, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) => {
                if let Ok(resp) = serde_json::from_slice::<UdpDiscoveryResponse>(&buf[..n]) {
                    if resp.is_valid_coordinator() {
                        let url = format_url(src.ip(), resp.port);
                        if seen.insert(url.clone()) {
                            found.push(DiscoveredCoordinator {
                                url,
                                method: DiscoveryMethod::Udp,
                                name: resp.cluster,
                            });
                        }
                    }
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {
                if !found.is_empty() {
                    break;
                }
                if !resent {
                    resent = true;
                    let _ = sock.send_to(&payload, target).await;
                } else {
                    break;
                }
            }
        }
    }

    Ok(found)
}

pub struct SystemUdpBroadcaster {
    pub port: u16,
}

#[async_trait]
impl UdpBroadcaster for SystemUdpBroadcaster {
    async fn discover(&self, timeout: Duration) -> Vec<DiscoveredCoordinator> {
        let mut results = Vec::new();
        let mut seen = HashSet::new();
        let loopback_only = loopback_only_discovery();

        if !loopback_only {
            // Broadcast across LAN (255.255.255.255:<port>)
            let bcast = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, self.port));
            if let Ok(found) = udp_discover_target(bcast, true, timeout).await {
                for c in found {
                    if seen.insert(c.url.clone()) {
                        results.push(c);
                    }
                }
            }
        }
        // Also check loopback when running local/same-host discovery
        if results.is_empty() {
            let loopback = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port));
            let lo_timeout = if loopback_only {
                timeout
            } else {
                Duration::from_millis(250)
            };
            if let Ok(found) = udp_discover_target(loopback, false, lo_timeout).await {
                for c in found {
                    if seen.insert(c.url.clone()) {
                        results.push(c);
                    }
                }
            }
        }
        results
    }
}

// ---------------------------------------------------------------------------
// Coordinator liveness/identity probe (`/healthz`)
// ---------------------------------------------------------------------------

pub struct HttpCoordinatorProber {
    timeout: Duration,
}

impl HttpCoordinatorProber {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

#[async_trait]
impl CoordinatorProber for HttpCoordinatorProber {
    async fn is_coordinator(&self, url: &str) -> bool {
        let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .timeout(self.timeout)
            .build()
        else {
            return false;
        };
        let health_url = format!("{}/healthz", url.trim_end_matches('/'));
        let Ok(resp) = client.get(&health_url).send().await else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        let Ok(body) = resp.json::<Value>().await else {
            return false;
        };
        let status_ok = body.get("status").and_then(|v| v.as_str()) == Some("ok");
        if !status_ok {
            return false;
        }
        // Accept explicit role == "coordinator" or legacy coordinators with no role field;
        // reject agents/routers listening on an overlapping port.
        match body.get("role").and_then(|v| v.as_str()) {
            Some("coordinator") | None => true,
            Some(_) => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Stage 4: Fallback interactive URL prompt
// ---------------------------------------------------------------------------

pub struct IoUrlPrompter<R, W> {
    reader: std::sync::Mutex<R>,
    writer: std::sync::Mutex<W>,
}

impl<R, W> IoUrlPrompter<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: std::sync::Mutex::new(reader),
            writer: std::sync::Mutex::new(writer),
        }
    }
}

impl<R: BufRead + Send, W: Write + Send> UrlPrompter for IoUrlPrompter<R, W> {
    fn prompt_coordinator_url(&self) -> Result<Option<String>> {
        {
            let mut w = self
                .writer
                .lock()
                .map_err(|_| anyhow!("prompt writer lock poisoned"))?;
            writeln!(
                w,
                "could not find a coordinator via Tailscale, mDNS ({MDNS_SERVICE_TYPE}), or UDP broadcast."
            )?;
            write!(w, "Coordinator URL (e.g. http://10.0.0.30:8099): ")?;
            w.flush()?;
        }
        let mut line = String::new();
        let n = {
            let mut r = self
                .reader
                .lock()
                .map_err(|_| anyhow!("prompt reader lock poisoned"))?;
            r.read_line(&mut line)?
        };
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(trimmed.to_string()))
    }
}

pub struct StdioUrlPrompter;

impl UrlPrompter for StdioUrlPrompter {
    fn prompt_coordinator_url(&self) -> Result<Option<String>> {
        let mut out = std::io::stderr();
        writeln!(
            out,
            "could not find a coordinator via Tailscale, mDNS ({MDNS_SERVICE_TYPE}), or UDP broadcast."
        )?;
        write!(out, "Coordinator URL (e.g. http://10.0.0.30:8099): ")?;
        out.flush()?;
        let mut line = String::new();
        let n = std::io::stdin().read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(trimmed.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Top-level ordered coordinator resolver:
//   explicit -> (1) Tailscale -> (2) mDNS _cuttle._tcp -> (3) UDP -> (4) URL prompt
// ---------------------------------------------------------------------------

async fn filter_live_coordinators(
    candidates: Vec<DiscoveredCoordinator>,
    prober: &dyn CoordinatorProber,
) -> Vec<DiscoveredCoordinator> {
    let mut futures = Vec::with_capacity(candidates.len());
    for cand in candidates {
        futures.push(async move {
            let ok = prober.is_coordinator(&cand.url).await;
            (cand, ok)
        });
    }
    let checked = futures_util::future::join_all(futures).await;
    checked
        .into_iter()
        .filter_map(|(c, ok)| ok.then_some(c))
        .collect()
}

pub async fn resolve_coordinator_with(
    cfg: &DiscoveryConfig,
    tailscale: &dyn TailscalePeerSource,
    mdns: &dyn MdnsBrowser,
    udp: &dyn UdpBroadcaster,
    prober: &dyn CoordinatorProber,
    prompter: &dyn UrlPrompter,
) -> Result<Vec<DiscoveredCoordinator>> {
    // 0. Explicit URL bypasses discovery and prompt.
    if let Some(raw) = &cfg.explicit_url {
        let url = normalize_coordinator_url(raw, cfg.controller_port)?;
        return Ok(vec![DiscoveredCoordinator {
            url,
            method: DiscoveryMethod::Explicit,
            name: None,
        }]);
    }

    // 1. Tailscale peers
    let ts_candidates = tailscale.peer_candidates(cfg.controller_port).await;
    if !ts_candidates.is_empty() {
        let live = filter_live_coordinators(ts_candidates, prober).await;
        if !live.is_empty() {
            return Ok(live);
        }
    }

    // 2. mDNS `_cuttle._tcp`
    let mdns_candidates = mdns.browse(cfg.timeout).await;
    if !mdns_candidates.is_empty() {
        let live = filter_live_coordinators(mdns_candidates, prober).await;
        if !live.is_empty() {
            return Ok(live);
        }
    }

    // 3. UDP broadcast
    let udp_candidates = udp.discover(cfg.timeout).await;
    if !udp_candidates.is_empty() {
        let live = filter_live_coordinators(udp_candidates, prober).await;
        if !live.is_empty() {
            return Ok(live);
        }
    }

    // 4. Fallback interactive URL prompt
    if cfg.allow_prompt {
        if let Some(raw) = prompter.prompt_coordinator_url()? {
            let url = normalize_coordinator_url(&raw, cfg.controller_port)?;
            return Ok(vec![DiscoveredCoordinator {
                url,
                method: DiscoveryMethod::Prompt,
                name: None,
            }]);
        }
    }

    Err(anyhow!(
        "no coordinator found via Tailscale peers, mDNS ({MDNS_SERVICE_TYPE}), or UDP broadcast — \
         pass `--coordinator http://<host>:{}` or check connectivity",
        cfg.controller_port
    ))
}

pub async fn resolve_coordinator(cfg: &DiscoveryConfig) -> Result<Vec<DiscoveredCoordinator>> {
    let tailscale = SystemTailscalePeerSource;
    let mdns = SystemMdnsBrowser;
    let udp = SystemUdpBroadcaster { port: cfg.udp_port };
    let prober = HttpCoordinatorProber::new(Duration::from_secs(2));
    let prompter = StdioUrlPrompter;
    resolve_coordinator_with(cfg, &tailscale, &mdns, &udp, &prober, &prompter).await
}

// ---------------------------------------------------------------------------
// Coordinator-side discovery advertiser bundle (started by controller server)
// ---------------------------------------------------------------------------

/// Issue #96: one `_cuttle._tcp` registration per (instance, port) per
/// process. The OS advertisers (`dns-sd -R`, `avahi-publish-service`) offer
/// no API to list the registrations they already hold on the network, so
/// records published by *other* processes cannot be seen or retired from
/// here — this only guarantees a single process never registers the same
/// coordinator twice (in-process restart of discovery).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsRegistration {
    pub instance: String,
    pub port: u16,
}

/// Pure decision helper: should `candidate` be registered given what is
/// already active? False when the same (instance, port) is already there.
pub fn should_register(existing: &[MdnsRegistration], candidate: &MdnsRegistration) -> bool {
    !existing.iter().any(|r| r == candidate)
}

fn active_mdns_registrations() -> std::sync::MutexGuard<'static, Vec<MdnsRegistration>> {
    static ACTIVE: std::sync::Mutex<Vec<MdnsRegistration>> = std::sync::Mutex::new(Vec::new());
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Test-and-set gate used by `start_coordinator_discovery`: returns true and
/// records the registration when (instance, port) was not yet active in this
/// process; false when it already is (caller must not advertise again).
pub fn claim_mdns_registration(instance: &str, port: u16) -> bool {
    let mut active = active_mdns_registrations();
    let candidate = MdnsRegistration {
        instance: instance.to_string(),
        port,
    };
    if !should_register(&active, &candidate) {
        return false;
    }
    active.push(candidate);
    true
}

pub struct CoordinatorDiscoveryHandle {
    _udp: Option<UdpResponderHandle>,
    _mdns_os: Option<MdnsAdvertiserHandle>,
    _mdns_udp: Option<MdnsAdvertiserHandle>,
}

fn detect_lan_ipv4() -> Ipv4Addr {
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("10.255.255.255:1").is_ok() {
            if let Ok(SocketAddr::V4(v4)) = sock.local_addr() {
                return *v4.ip();
            }
        }
    }
    Ipv4Addr::LOCALHOST
}

/// Start coordinator-side UDP discovery responder and mDNS `_cuttle._tcp` advertiser.
/// Failures to bind optional discovery sockets are non-fatal so controller startup never fails.
pub async fn start_coordinator_discovery(
    controller_port: u16,
    cluster_name: Option<String>,
) -> CoordinatorDiscoveryHandle {
    if env_truthy("CUTTLE_NO_DISCOVERY") {
        return CoordinatorDiscoveryHandle {
            _udp: None,
            _mdns_os: None,
            _mdns_udp: None,
        };
    }

    let udp_port = std::env::var("CUTTLE_DISCOVERY_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(UDP_DISCOVERY_PORT);
    let instance = cluster_name
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cuttle".to_string());

    // Issue #96: one registration per (instance, port) per process. Repeated
    // discovery starts in one process must not stack duplicate `dns-sd -R`
    // advertisers for the same coordinator. Cross-process duplicates are a
    // process-lifetime/reaping problem, not visible from here (no listing
    // API on the OS advertisers) — see MdnsRegistration.
    if !claim_mdns_registration(&instance, controller_port) {
        return CoordinatorDiscoveryHandle {
            _udp: None,
            _mdns_os: None,
            _mdns_udp: None,
        };
    }

    let udp = spawn_udp_responder(&format!("0.0.0.0:{udp_port}"), controller_port, cluster_name)
        .await
        .ok();

    let mdns_os = spawn_os_mdns_advertiser(&instance, controller_port).map(|child| {
        MdnsAdvertiserHandle {
            local_addr: None,
            shutdown: None,
            os_child: Some(child),
        }
    });

    let mdns_udp = spawn_mdns_responder_on(
        &format!("0.0.0.0:{MDNS_PORT}"),
        controller_port,
        instance,
        detect_lan_ipv4(),
        true,
    )
    .await
    .ok();

    CoordinatorDiscoveryHandle {
        _udp: udp,
        _mdns_os: mdns_os,
        _mdns_udp: mdns_udp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_generation_and_normalization() {
        let code = generate_pairing_code();
        assert_eq!(code.len(), 9);
        assert_eq!(&code[4..5], "-");
        assert_eq!(normalize_pairing_code(&code), Some(code.clone()));
        assert_eq!(
            normalize_pairing_code(&code.to_lowercase().replace('-', "")),
            Some(code.clone())
        );
        assert_eq!(
            normalize_pairing_code(&format!("  {} {}  ", &code[..4], &code[5..])),
            Some(code)
        );

        // Reject ambiguous / invalid characters and bad lengths
        assert_eq!(normalize_pairing_code("0000-0000"), None);
        assert_eq!(normalize_pairing_code("OOOO-OOOO"), None);
        assert_eq!(normalize_pairing_code("1111-IIII"), None);
        assert_eq!(normalize_pairing_code("LLLL-2345"), None);
        assert_eq!(normalize_pairing_code("ABCD-EFG"), None);
        assert_eq!(normalize_pairing_code("ABCD-EFGHJ"), None);
    }

    #[test]
    fn coordinator_url_normalization_cases() {
        assert_eq!(
            normalize_coordinator_url("10.0.0.30", 8099).unwrap(),
            "http://10.0.0.30:8099"
        );
        assert_eq!(
            normalize_coordinator_url("http://10.0.0.30:9000/", 8099).unwrap(),
            "http://10.0.0.30:9000"
        );
        assert_eq!(
            normalize_coordinator_url("https://coord.tailnet.ts.net", 8099).unwrap(),
            "https://coord.tailnet.ts.net:8099"
        );
        assert_eq!(
            normalize_coordinator_url("[fd7a::1]", 8099).unwrap(),
            "http://[fd7a::1]:8099"
        );
        assert!(normalize_coordinator_url("", 8099).is_err());
        assert!(normalize_coordinator_url("ftp://10.0.0.30", 8099).is_err());
    }

    #[test]
    fn two_registrations_in_one_process_produce_one_record() {
        // Pure decision: same (instance, port) twice -> only one record.
        let candidate = MdnsRegistration {
            instance: "cuttle".to_string(),
            port: 8099,
        };
        assert!(should_register(&[], &candidate));
        let active = vec![candidate.clone()];
        assert!(!should_register(&active, &candidate));
        // A different port or instance is a different record.
        assert!(should_register(
            &active,
            &MdnsRegistration {
                instance: "cuttle".to_string(),
                port: 9099,
            }
        ));

        // The process-wide gate behind start_coordinator_discovery: the
        // second claim for the same (instance, port) is refused.
        assert!(claim_mdns_registration("dedupe-test-instance", 8099));
        assert!(!claim_mdns_registration("dedupe-test-instance", 8099));
        assert!(claim_mdns_registration(
            "dedupe-test-instance",
            9099
        ));
    }
}
