use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::process::Command;

use crate::proc;
use crate::schema::Site;

pub const DEFAULT_NETCHECK_PORT: u16 = 8099;
pub const DEFAULT_TIMEOUT_MS: u64 = 2000;

/// An active non-loopback network interface and its CIDR prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInterface {
    pub name: String,
    pub ip: IpAddr,
    pub prefix_len: u8,
}

impl LocalInterface {
    pub fn contains(&self, target: IpAddr) -> bool {
        match (self.ip, target) {
            (IpAddr::V4(iface), IpAddr::V4(other)) => {
                let mask = ipv4_mask(self.prefix_len);
                (u32::from(iface) & mask) == (u32::from(other) & mask)
            }
            (IpAddr::V6(iface), IpAddr::V6(other)) => {
                let mask = ipv6_mask(self.prefix_len);
                (u128::from(iface) & mask) == (u128::from(other) & mask)
            }
            _ => false,
        }
    }

    pub fn subnet_cidr(&self) -> String {
        match self.ip {
            IpAddr::V4(ip) => {
                let net = Ipv4Addr::from(u32::from(ip) & ipv4_mask(self.prefix_len));
                format!("{net}/{}", self.prefix_len)
            }
            IpAddr::V6(ip) => {
                let net = Ipv6Addr::from(u128::from(ip) & ipv6_mask(self.prefix_len));
                format!("{net}/{}", self.prefix_len)
            }
        }
    }
}

fn ipv4_mask(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 32 {
        u32::MAX
    } else {
        !0u32 << (32 - prefix_len)
    }
}

fn ipv6_mask(prefix_len: u8) -> u128 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 128 {
        u128::MAX
    } else {
        !0u128 << (128 - prefix_len)
    }
}

/// Snapshot of the local host's routing and interface state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkEnv {
    pub has_default_route: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_gateway: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_interface: Option<String>,
    pub local_interfaces: Vec<LocalInterface>,
    pub tailscale_up: bool,
    /// True when this process runs under the launchd-managed cuttle daemon
    /// (macOS). Local Network Privacy applies to that context, not terminals.
    #[serde(default)]
    pub launchd_managed: bool,
}

impl NetworkEnv {
    /// Find a non-loopback local interface whose subnet contains `ip`.
    /// Point-to-point `/32` or `/128` interfaces only match themselves.
    pub fn matching_subnet(&self, ip: IpAddr) -> Option<&LocalInterface> {
        self.local_interfaces
            .iter()
            .filter(|iface| !iface.ip.is_loopback())
            .find(|iface| iface.contains(ip))
    }

    pub fn non_loopback_subnets(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for iface in &self.local_interfaces {
            if iface.ip.is_loopback() || is_tailscale_ip(iface.ip) {
                continue;
            }
            let cidr = iface.subnet_cidr();
            if seen.insert(cidr.clone()) {
                out.push(cidr);
            }
        }
        out
    }

    pub fn has_non_loopback_interface(&self) -> bool {
        self.local_interfaces
            .iter()
            .any(|iface| !iface.ip.is_loopback())
    }
}

/// A parsed target ready to probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTarget {
    pub label: String,
    pub host: String,
    pub port: u16,
}

/// Result of attempting a TCP connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TcpOutcome {
    Connected { latency_ms: u64 },
    ConnectionRefused,
    TimedOut,
    HostUnreachable,
    NetworkUnreachable,
    PermissionDenied,
    OtherError(String),
}

impl TcpOutcome {
    fn short_desc(&self) -> String {
        match self {
            TcpOutcome::Connected { latency_ms } => format!("connected in {latency_ms}ms"),
            TcpOutcome::ConnectionRefused => "TCP connection refused".to_string(),
            TcpOutcome::TimedOut => "TCP connection timed out".to_string(),
            TcpOutcome::HostUnreachable => "OS reported host unreachable".to_string(),
            TcpOutcome::NetworkUnreachable => "OS reported network unreachable".to_string(),
            TcpOutcome::PermissionDenied => "OS/firewall denied connection".to_string(),
            TcpOutcome::OtherError(e) => e.clone(),
        }
    }
}

/// Neighbor/ARP table state for an IPv4 LAN peer after probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpStatus {
    Resolved,
    Incomplete,
    Unknown,
}

/// Raw probe evidence collected for a single target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeObservation {
    DnsFailed {
        reason: String,
    },
    Probed {
        resolved_ip: IpAddr,
        tcp: TcpOutcome,
        ping_ok: Option<bool>,
        arp: ArpStatus,
    },
}

/// Canonical plain-language network diagnosis verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictKind {
    Reachable,
    NoDefaultRoute,
    DifferentSubnet,
    ApIsolation,
    FirewallRefusingPort,
    TailscaleDown,
    DnsFailure,
    LocalNetworkPrivacy,
    ControllerMismatch,
}

/// Single diagnostic result with a named cause and at most one concrete fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetcheckResult {
    pub label: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub ok: bool,
    pub verdict: VerdictKind,
    pub cause: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// Full netcheck report (printable or serializable via `--json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetcheckReport {
    pub ok: bool,
    pub network: NetworkEnv,
    pub results: Vec<NetcheckResult>,
}

/// True when the current process runs under the launchd-managed cuttle daemon.
/// The launchd plist sets CUTTLE_LAUNCH_CONTEXT=launchd; XPC_SERVICE_NAME is the
/// fallback for daemons started before the marker existed.
pub fn detect_launchd_managed() -> bool {
    launchd_managed_from_env(|k| std::env::var(k).ok())
}

/// Pure form of [`detect_launchd_managed`] for tests.
pub fn launchd_managed_from_env(get: impl Fn(&str) -> Option<String>) -> bool {
    if get("CUTTLE_LAUNCH_CONTEXT").as_deref() == Some("launchd") {
        return true;
    }
    get("XPC_SERVICE_NAME").as_deref() == Some(crate::daemon::SERVICE_ID)
}

/// Hint for controller backend probe failures that match the macOS Local
/// Network Privacy signature (issue #78): launchd context, private LAN target,
/// connection-level error (the request never got an HTTP answer).
pub fn lan_privacy_hint(control_url: &str, err: &str, launchd_managed: bool) -> Option<String> {
    if !launchd_managed {
        return None;
    }
    let parsed = parse_target(control_url, None, None).ok()?;
    let ip: IpAddr = parsed.host.parse().ok()?;
    if !is_private_lan_ip(ip) || ip.is_loopback() || is_tailscale_ip(ip) {
        return None;
    }
    connection_failure(err).then(|| format!("possible macOS Local Network Privacy block. {LAN_FIX}"))
}

const LAN_FIX: &str = "Check Cuttle in System Settings → Privacy & Security → Local Network. If already allowed, verify the service binary's signing identity. When idle, run `cuttle down && cuttle daemon install`, then `cuttle netcheck`.";

fn connection_failure(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    // An HTTP response (even a 408/504), a TLS exchange or a TCP reset
    // contradicts a blocked connection. Check these before matching "timeout".
    if ["refused", "connection reset", "certificate", "tls", "http "]
        .iter()
        .any(|s| e.contains(s))
    {
        return false;
    }
    [
        "error sending request", "timed out", "timeout", "unreachable", "host is down",
        "no route", "operation not permitted", "permission denied", "connect error",
    ]
    .iter()
    .any(|s| e.contains(s))
}

/// Compare successful direct probes with one bounded snapshot. The controller
/// may cache a failure for one backoff interval, including while a peer boots.
pub(crate) async fn controller_mismatches(site: &Site, reachable: &[ParsedTarget]) -> Vec<NetcheckResult> {
    if reachable.is_empty() {
        return Vec::new();
    }
    let Some(state) = crate::status::local_controller_state(&site.path, true).await else {
        return Vec::new();
    };
    let now = crate::controller::runtime::now_ts();
    reachable.iter().filter_map(|t| controller_mismatch(&state, t, now)).collect()
}

fn controller_mismatch(state: &serde_json::Value, target: &ParsedTarget, now: f64) -> Option<NetcheckResult> {
    let entry = &state["backends"][&target.label];
    let endpoint = parse_target(entry["control_url"].as_str()?, None, None).ok()?;
    let age = now - entry["probed_at"].as_f64()?;
    if !endpoint.host.eq_ignore_ascii_case(&target.host) || endpoint.port != target.port
        || entry["capabilities"]["supervise"] == true
        || !(0.0..=crate::controller::runtime::PROBE_BACKOFF_MAX_S).contains(&age)
        || !connection_failure(entry["error"].as_str()?)
    {
        return None;
    }
    let privacy = entry["hint"].as_str().is_some_and(|s| s.contains("Local Network"));
    let (verdict, fix) = if privacy {
        (VerdictKind::LocalNetworkPrivacy, LAN_FIX)
    } else {
        (VerdictKind::ControllerMismatch, "Check the background service's network access and firewall rules. Retry `cuttle netcheck` after the next probe.")
    };
    Some(NetcheckResult {
        label: format!("{} controller", target.label),
        target: target.host.clone(),
        resolved_ip: None,
        port: Some(target.port),
        ok: false,
        verdict,
        cause: "terminal reachable, controller probe failed".into(),
        detail: format!("Terminal connected to {}:{}. The controller's last connection failed {age:.0}s ago. It retries automatically.", target.host, target.port),
        fix: Some(fix.into()),
    })
}

/// Returns true if `ip` is in the Tailscale CGNAT (`100.64.0.0/10`) or ULA (`fd7a:115c:a1e0::/48`) range.
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 100 && (64..=127).contains(&b)
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
        }
    }
}

/// Returns true if `ip` is a private LAN or link-local address (RFC1918, link-local, IPv6 ULA).
pub fn is_private_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            // fc00::/7 (ULA) or fe80::/10 (link-local), excluding Tailscale fd7a:115c:a1e0::/48
            !is_tailscale_ip(ip) && ((first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// Parse a target string (`http://host:port/path`, `host:port`, `[::1]:port`, `host`, or IP).
pub fn parse_target(
    raw: &str,
    port_override: Option<u16>,
    label_override: Option<String>,
) -> Result<ParsedTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target cannot be empty".to_string());
    }

    let (scheme_default_port, rest) = if let Some(s) = trimmed.strip_prefix("http://") {
        (Some(80u16), s)
    } else if let Some(s) = trimmed.strip_prefix("https://") {
        (Some(443u16), s)
    } else if trimmed.contains("://") {
        return Err(format!("unsupported URL scheme in target '{trimmed}'"));
    } else {
        (None, trimmed)
    };

    // Strip path/query/fragment and optional userinfo
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map(|(_, hostport)| hostport)
        .unwrap_or(authority);
    if authority.is_empty() {
        return Err(format!("missing host in target '{trimmed}'"));
    }

    let (host, parsed_port) = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return Err(format!("unclosed IPv6 bracket in target '{trimmed}'"));
        };
        let host_part = &authority[1..end];
        let after = &authority[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p_str) = after.strip_prefix(':') {
            let p = p_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port '{p_str}' in target '{trimmed}'"))?;
            Some(p)
        } else {
            return Err(format!("invalid host/port syntax in target '{trimmed}'"));
        };
        (host_part.to_string(), port)
    } else if authority.parse::<Ipv6Addr>().is_ok() {
        (authority.to_string(), None)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{p_str}' in target '{trimmed}'"))?;
        (h.to_string(), Some(p))
    } else {
        (authority.to_string(), None)
    };

    if host.is_empty() {
        return Err(format!("missing host in target '{trimmed}'"));
    }

    let port = port_override
        .or(parsed_port)
        .or(scheme_default_port)
        .unwrap_or(DEFAULT_NETCHECK_PORT);

    let label = label_override.unwrap_or_else(|| {
        if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        }
    });

    Ok(ParsedTarget { label, host, port })
}

/// Pure classifier: turn a local `NetworkEnv` and `ProbeObservation` into a crisp verdict
/// with a named cause and at most one concrete suggested fix (never suggesting `tcpdump`).
pub fn classify_probe(
    target: &ParsedTarget,
    env: &NetworkEnv,
    obs: &ProbeObservation,
) -> NetcheckResult {
    match obs {
        ProbeObservation::DnsFailed { reason } => {
            let is_localhost = target.host.eq_ignore_ascii_case("localhost");
            if !is_localhost && !env.has_default_route {
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: None,
                    port: Some(target.port),
                    ok: false,
                    verdict: VerdictKind::NoDefaultRoute,
                    cause: "no default route".to_string(),
                    detail: format!(
                        "this machine has no default route (DNS lookup for '{}' failed: {reason})",
                        target.host
                    ),
                    fix: Some(
                        "Connect this machine to Wi-Fi or Ethernet so the OS installs a default gateway, then re-run cuttle netcheck."
                            .to_string(),
                    ),
                };
            }

            let fix = if target.host.to_ascii_lowercase().ends_with(".local") {
                "Verify mDNS/Bonjour is enabled on the target machine, or re-run cuttle netcheck with its LAN or Tailscale IP address.".to_string()
            } else {
                "Check the hostname spelling and DNS settings, or re-run cuttle netcheck with the target's IP address.".to_string()
            };
            NetcheckResult {
                label: target.label.clone(),
                target: target.host.clone(),
                resolved_ip: None,
                port: Some(target.port),
                ok: false,
                verdict: VerdictKind::DnsFailure,
                cause: "DNS resolution failed".to_string(),
                detail: format!("could not resolve '{}': {reason}", target.host),
                fix: Some(fix),
            }
        }
        ProbeObservation::Probed {
            resolved_ip,
            tcp,
            ping_ok,
            arp,
        } => {
            let ip = *resolved_ip;
            let ip_str = ip.to_string();
            let port = target.port;

            // 1. Reachable
            if let TcpOutcome::Connected { latency_ms } = tcp {
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str.clone()),
                    port: Some(port),
                    ok: true,
                    verdict: VerdictKind::Reachable,
                    cause: "reachable".to_string(),
                    detail: format!("connected to {ip_str}:{port} in {latency_ms}ms"),
                    fix: None,
                };
            }

            // 2. Active refusal (TCP RST) -> host reached, port refused
            if matches!(tcp, TcpOutcome::ConnectionRefused) {
                let (detail, fix) = if ip.is_loopback() {
                    (
                        format!(
                            "TCP connection refused on {ip_str}:{port} — no local service is listening on port {port}"
                        ),
                        format!(
                            "Start the service on port {port} (for cuttle, run `cuttle up`) or allow inbound TCP port {port} in your firewall."
                        ),
                    )
                } else {
                    (
                        format!(
                            "host {ip_str} is reachable, but TCP port {port} refused the connection (firewall REJECT or service not listening on 0.0.0.0:{port})"
                        ),
                        format!(
                            "Allow inbound TCP port {port} in the target machine's firewall and ensure the service binds to 0.0.0.0:{port}."
                        ),
                    )
                };
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::FirewallRefusingPort,
                    cause: "firewall refusing port".to_string(),
                    detail,
                    fix: Some(fix),
                };
            }

            // 3. Local firewall / OS permission denied
            if matches!(tcp, TcpOutcome::PermissionDenied) {
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str.clone()),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::FirewallRefusingPort,
                    cause: "firewall refusing port".to_string(),
                    detail: format!(
                        "local firewall or OS policy denied outbound TCP connection to {ip_str}:{port}"
                    ),
                    fix: Some(format!(
                        "Allow outbound connections to TCP port {port} (and Local Network access on macOS) in your firewall settings."
                    )),
                };
            }

            let is_loopback = ip.is_loopback();
            let is_ts = is_tailscale_ip(ip);
            let same_subnet = env.matching_subnet(ip);
            let is_private = is_private_lan_ip(ip);
            let has_iface = env.has_non_loopback_interface();

            // 4. Tailscale IP while Tailscale is down (unless the whole machine is offline with no interfaces)
            if is_ts && !env.tailscale_up && (env.has_default_route || has_iface) {
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str.clone()),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::TailscaleDown,
                    cause: "tailscale down".to_string(),
                    detail: format!(
                        "target {ip_str} is a Tailscale address, but Tailscale is not active on this machine"
                    ),
                    fix: Some(
                        "Start and authenticate Tailscale on this machine (`tailscale up`), then re-run cuttle netcheck."
                            .to_string(),
                    ),
                };
            }

            // 5. No default route (offline host or no route off-link)
            let no_route_for_target = !is_loopback
                && (!has_iface
                    || (!env.has_default_route && same_subnet.is_none())
                    || (matches!(tcp, TcpOutcome::NetworkUnreachable) && !env.has_default_route));
            if no_route_for_target {
                let detail = if !has_iface {
                    format!(
                        "this machine has no default route and no active non-loopback network interfaces ({})",
                        tcp.short_desc()
                    )
                } else {
                    format!(
                        "this machine has no default route to reach {ip_str}:{port} ({})",
                        tcp.short_desc()
                    )
                };
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::NoDefaultRoute,
                    cause: "no default route".to_string(),
                    detail,
                    fix: Some(
                        "Connect this machine to Wi-Fi or Ethernet so the OS installs a default gateway, then re-run cuttle netcheck."
                            .to_string(),
                    ),
                };
            }

            // 6. Host answered ICMP ping, or ARP resolved on LAN -> host is reachable, firewall is dropping TCP port
            if *ping_ok == Some(true) || (same_subnet.is_some() && *arp == ArpStatus::Resolved) {
                let evidence = if *ping_ok == Some(true) {
                    format!(
                        "host {ip_str} responds to ping, but TCP port {port} timed out (firewall dropping packets)"
                    )
                } else {
                    format!(
                        "host {ip_str} resolved via ARP on the local LAN, but TCP port {port} timed out (firewall dropping packets)"
                    )
                };
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::FirewallRefusingPort,
                    cause: "firewall refusing port".to_string(),
                    detail: evidence,
                    fix: Some(format!(
                        "Open inbound TCP port {port} in the target machine's firewall (macOS Firewall, ufw, or firewalld) so packets to :{port} are not dropped."
                    )),
                };
            }

            // 7a. launchd-managed daemon + same-subnet LAN peer failing before ARP
            // -> macOS Local Network Privacy is blocking the daemon (issue #78).
            // The same binary from a terminal connects fine; only the launchd
            // context is denied. Name the exact remedy instead of AP isolation.
            if env.launchd_managed && same_subnet.is_some() && !is_ts && is_private {
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str.clone()),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::LocalNetworkPrivacy,
                    cause: "possible macOS Local Network Privacy block for the daemon".to_string(),
                    detail: format!(
                        "target {ip_str} is on the local LAN, but this launchd-managed cuttle daemon cannot reach it ({}); the same probe from a terminal typically works",
                        tcp.short_desc()
                    ),
                    fix: Some(LAN_FIX.into()),
                };
            }

            // 7. Same LAN subnet, no ping, ARP unresolved -> AP / client isolation
            if let Some(iface) = same_subnet {
                if !is_ts {
                    let arp_note = match arp {
                        ArpStatus::Incomplete => "; ARP entry unresolved",
                        _ => "",
                    };
                    return NetcheckResult {
                        label: target.label.clone(),
                        target: target.host.clone(),
                        resolved_ip: Some(ip_str.clone()),
                        port: Some(port),
                        ok: false,
                        verdict: VerdictKind::ApIsolation,
                        cause: "AP isolation (same subnet, host unreachable)".to_string(),
                        detail: format!(
                            "target {ip_str} is on local subnet {} ({}), but did not respond to TCP or ping{arp_note}",
                            iface.subnet_cidr(),
                            iface.name
                        ),
                        fix: Some(
                            "Disable Wi-Fi client/AP isolation (or guest-network isolation) on your router, or connect both machines over Ethernet or Tailscale."
                                .to_string(),
                        ),
                    };
                }
            }

            // 8. Different private subnet (no route between LANs/VLANs)
            if is_private && same_subnet.is_none() {
                let local_list = env.non_loopback_subnets();
                let local_desc = if local_list.is_empty() {
                    "none".to_string()
                } else {
                    local_list.join(", ")
                };
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str.clone()),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::DifferentSubnet,
                    cause: "different subnet".to_string(),
                    detail: format!(
                        "target {ip_str} is outside local subnet(s) {local_desc}; {}",
                        tcp.short_desc()
                    ),
                    fix: Some(
                        "Move both machines onto the same LAN subnet, or connect both with Tailscale (`tailscale up`) and target the 100.x Tailscale IP."
                            .to_string(),
                    ),
                };
            }

            // 9. Tailscale IP when local Tailscale is up, but peer didn't answer ping or TCP
            if is_ts && env.tailscale_up {
                return NetcheckResult {
                    label: target.label.clone(),
                    target: target.host.clone(),
                    resolved_ip: Some(ip_str.clone()),
                    port: Some(port),
                    ok: false,
                    verdict: VerdictKind::TailscaleDown,
                    cause: "tailscale peer unreachable".to_string(),
                    detail: format!(
                        "local Tailscale is up, but peer {ip_str}:{port} did not respond ({})",
                        tcp.short_desc()
                    ),
                    fix: Some(format!(
                        "Verify Tailscale is running on the target machine (`tailscale status`) and that Tailscale ACLs allow TCP port {port}."
                    )),
                };
            }

            // 10. Default fallback: host has default route, target timed out / filtered
            NetcheckResult {
                label: target.label.clone(),
                target: target.host.clone(),
                resolved_ip: Some(ip_str.clone()),
                port: Some(port),
                ok: false,
                verdict: VerdictKind::FirewallRefusingPort,
                cause: "firewall refusing port".to_string(),
                detail: format!(
                    "TCP connection to {ip_str}:{port} failed ({}) while host has a default route",
                    tcp.short_desc()
                ),
                fix: Some(format!(
                    "Open inbound TCP port {port} on the target host and any firewall between the two machines."
                )),
            }
        }
    }
}

/// Local network health verdict when `cuttle netcheck` runs without a target or cluster config.
pub fn classify_local_env(env: &NetworkEnv) -> NetcheckResult {
    if !env.has_default_route {
        let detail = if !env.has_non_loopback_interface() {
            "no default route and no active non-loopback network interfaces".to_string()
        } else {
            format!(
                "no default route configured (local subnet(s): {})",
                env.non_loopback_subnets().join(", ")
            )
        };
        return NetcheckResult {
            label: "local network".to_string(),
            target: "default-route".to_string(),
            resolved_ip: None,
            port: None,
            ok: false,
            verdict: VerdictKind::NoDefaultRoute,
            cause: "no default route".to_string(),
            detail,
            fix: Some(
                "Connect this machine to Wi-Fi or Ethernet so the OS installs a default gateway, then re-run cuttle netcheck."
                    .to_string(),
            ),
        };
    }

    let gw = env.default_gateway.as_deref().unwrap_or("present");
    let iface = env
        .default_interface
        .as_deref()
        .map(|i| format!(" via {i}"))
        .unwrap_or_default();
    let subnets = env.non_loopback_subnets();
    let subnet_part = if subnets.is_empty() {
        String::new()
    } else {
        format!("; subnets: {}", subnets.join(", "))
    };
    let ts_part = if env.tailscale_up {
        "; tailscale up"
    } else {
        ""
    };
    NetcheckResult {
        label: "local network".to_string(),
        target: "default-route".to_string(),
        resolved_ip: None,
        port: None,
        ok: true,
        verdict: VerdictKind::Reachable,
        cause: "reachable".to_string(),
        detail: format!("default route {gw}{iface}{subnet_part}{ts_part}"),
        fix: None,
    }
}

/// Format a report in cuttle's crisp human-readable style.
pub fn format_report(report: &NetcheckReport) -> String {
    let width = report
        .results
        .iter()
        .map(|r| r.label.len())
        .max()
        .unwrap_or(0)
        + 2;
    let mut out = String::new();
    for r in &report.results {
        if r.ok {
            let _ = writeln!(out, "OK   {:<width$} {} ({})", r.label, r.cause, r.detail);
        } else {
            let _ = writeln!(out, "FAIL {:<width$} {}", r.label, r.cause);
            let _ = writeln!(out, "     detail: {}", r.detail);
            if let Some(fix) = &r.fix {
                let _ = writeln!(out, "     fix:    {fix}");
            }
        }
    }
    out
}

pub fn print_report(report: &NetcheckReport) {
    print!("{}", format_report(report));
}

/// Extract deduplicated probe targets from `cluster.yaml`.
pub fn targets_from_site(site: &Site) -> Vec<ParsedTarget> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(hosts) = site.hosts_map() {
        for (h_key, h_val) in hosts {
            let Some(host_name) = h_key.as_str() else {
                continue;
            };
            let Some(host_map) = h_val.as_mapping() else {
                continue;
            };

            if let Some(agent_url) = host_map
                .get(YamlValue::from("agent_url"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                let normalized = agent_url.replace("host.docker.internal", "127.0.0.1");
                if let Ok(t) =
                    parse_target(&normalized, None, Some(format!("{host_name}/agent")))
                {
                    if seen.insert((t.host.clone(), t.port)) {
                        out.push(t);
                    }
                }
            }

            let Some(backends) = host_map
                .get(YamlValue::from("backend"))
                .and_then(|v| v.as_mapping())
            else {
                continue;
            };
            for (b_key, b_val) in backends {
                let Some(backend_name) = b_key.as_str() else {
                    continue;
                };
                let Some(params) = b_val.as_mapping() else {
                    continue;
                };
                let is_supervised = params
                    .get(YamlValue::from("kind"))
                    .and_then(|v| v.as_str())
                    == Some("supervised");
                let raw_url = params
                    .get(YamlValue::from("control_url"))
                    .or_else(|| params.get(YamlValue::from("gateway_url")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if raw_url.is_empty() {
                    continue;
                }
                let normalized = raw_url.replace("host.docker.internal", "127.0.0.1");
                if let Ok(t) = parse_target(
                    &normalized,
                    None,
                    Some(format!("{host_name}/{backend_name}")),
                ) {
                    // Supervised backends start on demand; skip local loopback ones so idle
                    // supervised engines are not misreported as a firewall block.
                    let is_local = t.host == "localhost"
                        || t.host
                            .parse::<IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback());
                    if is_supervised && is_local {
                        continue;
                    }
                    if seen.insert((t.host.clone(), t.port)) {
                        out.push(t);
                    }
                }
            }
        }
    }
    out
}

/// Read an enrolled worker's recorded coordinator URL from `~/.cuttle/agent/node.json`
/// (with fallback to `slice.json` if `coordinator_url` is present there).
pub fn coordinator_target_from_home(home: &Path) -> Option<ParsedTarget> {
    let agent_dir = home.join(".cuttle").join("agent");
    for filename in ["node.json", "slice.json"] {
        let path = agent_dir.join(filename);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(url) = val
            .get("coordinator_url")
            .or_else(|| val.get("coordinator"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Ok(target) = parse_target(url, None, Some(format!("coordinator ({url})"))) {
            return Some(target);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// OS parsers (pure functions, unit-tested on every platform)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRoute {
    pub gateway: Option<String>,
    pub interface: Option<String>,
}

/// Parse macOS `route -n get default` output.
pub fn parse_macos_route_default(output: &str) -> Option<DefaultRoute> {
    let mut gateway = None;
    let mut interface = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("gateway:") {
            let val = rest.trim();
            if !val.is_empty() {
                gateway = Some(val.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("interface:") {
            let val = rest.trim();
            if !val.is_empty() {
                interface = Some(val.to_string());
            }
        }
    }
    if gateway.is_some() || interface.is_some() {
        Some(DefaultRoute { gateway, interface })
    } else {
        None
    }
}

/// Parse Linux `/proc/net/route` for an active IPv4 default route (Destination == 00000000, RTF_UP set).
pub fn parse_linux_proc_net_route(text: &str) -> Option<DefaultRoute> {
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let gw_hex = cols[2];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        // RTF_UP = 0x1
        if dest == "00000000" && (flags & 0x1) != 0 {
            let gateway = u32::from_str_radix(gw_hex, 16)
                .ok()
                .map(|raw| Ipv4Addr::from(u32::from_be(raw)).to_string());
            return Some(DefaultRoute {
                gateway,
                interface: Some(iface.to_string()),
            });
        }
    }
    None
}

/// Parse `ip route show default` / `ip -6 route show default` output.
pub fn parse_ip_route_default(output: &str) -> Option<DefaultRoute> {
    for line in output.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.first().copied() != Some("default") {
            continue;
        }
        let mut gateway = None;
        let mut interface = None;
        for pair in tokens.windows(2) {
            if pair[0] == "via" {
                gateway = Some(pair[1].to_string());
            } else if pair[0] == "dev" {
                interface = Some(pair[1].to_string());
            }
        }
        if gateway.is_some() || interface.is_some() {
            return Some(DefaultRoute { gateway, interface });
        }
    }
    None
}

/// Parse macOS `arp -n <ip>` output.
pub fn parse_macos_arp(output: &str) -> ArpStatus {
    let lower = output.to_ascii_lowercase();
    if lower.contains("(incomplete)") || lower.contains("no entry") {
        return ArpStatus::Incomplete;
    }
    for line in output.lines() {
        if let Some((_, after_at)) = line.split_once(" at ") {
            if let Some(mac) = after_at.split_whitespace().next() {
                if mac.contains(':')
                    && mac != "ff:ff:ff:ff:ff:ff"
                    && mac != "0:0:0:0:0:0"
                    && mac != "00:00:00:00:00:00"
                {
                    return ArpStatus::Resolved;
                }
            }
        }
    }
    ArpStatus::Unknown
}

/// Parse Linux `/proc/net/arp` for a specific IPv4 target.
pub fn parse_linux_proc_net_arp(text: &str, target: IpAddr) -> ArpStatus {
    let target_str = target.to_string();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        if cols[0] != target_str {
            continue;
        }
        let flags = u32::from_str_radix(cols[2].trim_start_matches("0x"), 16).unwrap_or(0);
        let mac = cols[3];
        // ATF_COM = 0x2 (completed ARP entry)
        if (flags & 0x2) != 0 && mac != "00:00:00:00:00:00" {
            return ArpStatus::Resolved;
        }
        return ArpStatus::Incomplete;
    }
    ArpStatus::Incomplete
}

/// Map a `std::io::Error` from `TcpStream::connect` into a `TcpOutcome`.
pub fn classify_io_error(err: &io::Error) -> TcpOutcome {
    match err.kind() {
        io::ErrorKind::ConnectionRefused => return TcpOutcome::ConnectionRefused,
        io::ErrorKind::TimedOut => return TcpOutcome::TimedOut,
        io::ErrorKind::PermissionDenied => return TcpOutcome::PermissionDenied,
        io::ErrorKind::HostUnreachable => return TcpOutcome::HostUnreachable,
        io::ErrorKind::NetworkUnreachable => return TcpOutcome::NetworkUnreachable,
        _ => {}
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        if code == libc::ECONNREFUSED {
            return TcpOutcome::ConnectionRefused;
        }
        if code == libc::ETIMEDOUT {
            return TcpOutcome::TimedOut;
        }
        if code == libc::EHOSTUNREACH {
            return TcpOutcome::HostUnreachable;
        }
        if code == libc::ENETUNREACH {
            return TcpOutcome::NetworkUnreachable;
        }
        if code == libc::EACCES || code == libc::EPERM {
            return TcpOutcome::PermissionDenied;
        }
    }
    TcpOutcome::OtherError(err.to_string())
}

// ---------------------------------------------------------------------------
// Live OS inspection & network probes
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub fn detect_local_interfaces() -> Vec<LocalInterface> {
    let mut result = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes a valid linked list head into `ifap` on success (0).
    let rc = unsafe { libc::getifaddrs(&mut ifap) };
    if rc != 0 || ifap.is_null() {
        return result;
    }

    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node in the linked list owned until `freeifaddrs`.
        let ifa = unsafe { &*cur };
        let flags = ifa.ifa_flags as i32;
        let is_up = (flags & libc::IFF_UP) != 0;
        let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;

        if is_up && !is_loopback && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            // SAFETY: `ifa_name` is a NUL-terminated C string from the kernel.
            let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `ifa_addr` is non-null.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };

            if family == libc::AF_INET {
                // SAFETY: family == AF_INET guarantees sockaddr_in layout.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let prefix_len = if !ifa.ifa_netmask.is_null() {
                    // SAFETY: netmask for AF_INET is sockaddr_in when non-null.
                    let mask_sin = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
                    u32::from_be(mask_sin.sin_addr.s_addr).leading_ones() as u8
                } else {
                    32
                };
                result.push(LocalInterface {
                    name,
                    ip: IpAddr::V4(ip),
                    prefix_len,
                });
            } else if family == libc::AF_INET6 {
                // SAFETY: family == AF_INET6 guarantees sockaddr_in6 layout.
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                let prefix_len = if !ifa.ifa_netmask.is_null() {
                    // SAFETY: netmask for AF_INET6 is sockaddr_in6 when non-null.
                    let mask_sin6 = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in6) };
                    u128::from_be_bytes(mask_sin6.sin6_addr.s6_addr).leading_ones() as u8
                } else {
                    128
                };
                result.push(LocalInterface {
                    name,
                    ip: IpAddr::V6(ip),
                    prefix_len,
                });
            }
        }
        cur = ifa.ifa_next;
    }

    // SAFETY: `ifap` was returned by `getifaddrs`.
    unsafe { libc::freeifaddrs(ifap) };
    result
}

#[cfg(not(unix))]
pub fn detect_local_interfaces() -> Vec<LocalInterface> {
    Vec::new()
}

async fn run_cmd_stdout(program: &str, args: &[&str], timeout: Duration) -> Option<(bool, String)> {
    let mut child = Command::new(program);
    child.args(args).kill_on_drop(true);
    let fut = child.output();
    let out = tokio::time::timeout(timeout, fut).await.ok()?.ok()?;
    let combined = if out.stdout.is_empty() {
        String::from_utf8_lossy(&out.stderr).into_owned()
    } else {
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    Some((out.status.success(), combined))
}

async fn detect_default_route() -> Option<DefaultRoute> {
    let cmd_timeout = Duration::from_secs(2);
    #[cfg(target_os = "macos")]
    {
        if let Some((true, out)) = run_cmd_stdout("route", &["-n", "get", "default"], cmd_timeout).await
        {
            if let Some(r) = parse_macos_route_default(&out) {
                return Some(r);
            }
        }
        if let Some((true, out)) =
            run_cmd_stdout("route", &["-n", "get", "-inet6", "default"], cmd_timeout).await
        {
            if let Some(r) = parse_macos_route_default(&out) {
                return Some(r);
            }
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/net/route") {
            if let Some(r) = parse_linux_proc_net_route(&text) {
                return Some(r);
            }
        }
        if let Some((true, out)) =
            run_cmd_stdout("ip", &["route", "show", "default"], cmd_timeout).await
        {
            if let Some(r) = parse_ip_route_default(&out) {
                return Some(r);
            }
        }
        if let Some((true, out)) =
            run_cmd_stdout("ip", &["-6", "route", "show", "default"], cmd_timeout).await
        {
            if let Some(r) = parse_ip_route_default(&out) {
                return Some(r);
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = cmd_timeout;
        None
    }
}

async fn detect_tailscale_up(interfaces: &[LocalInterface]) -> bool {
    if interfaces.iter().any(|i| is_tailscale_ip(i.ip)) {
        return true;
    }
    if let Some((true, out)) =
        run_cmd_stdout("tailscale", &["ip", "-4"], Duration::from_millis(800)).await
    {
        return out
            .lines()
            .next()
            .map(str::trim)
            .is_some_and(|s| s.parse::<IpAddr>().is_ok_and(is_tailscale_ip));
    }
    false
}

/// Inspect the local machine's routing table, interfaces, and Tailscale status.
pub async fn detect_network_env() -> NetworkEnv {
    let local_interfaces = detect_local_interfaces();
    let default_route = detect_default_route().await;
    let tailscale_up = detect_tailscale_up(&local_interfaces).await;
    NetworkEnv {
        has_default_route: default_route.is_some(),
        default_gateway: default_route.as_ref().and_then(|r| r.gateway.clone()),
        default_interface: default_route.and_then(|r| r.interface),
        local_interfaces,
        tailscale_up,
        launchd_managed: detect_launchd_managed(),
    }
}

async fn resolve_target_ip(host: &str, port: u16, timeout: Duration) -> Result<IpAddr, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    let fut = tokio::net::lookup_host((host, port));
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(addrs)) => {
            let list: Vec<SocketAddr> = addrs.collect();
            if let Some(v4) = list.iter().find(|a| a.is_ipv4()) {
                Ok(v4.ip())
            } else if let Some(first) = list.first() {
                Ok(first.ip())
            } else {
                Err("DNS returned no addresses".to_string())
            }
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("DNS lookup timed out".to_string()),
    }
}

async fn probe_tcp(ip: IpAddr, port: u16, timeout: Duration) -> TcpOutcome {
    let addr = SocketAddr::new(ip, port);
    let started = Instant::now();
    match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Ok(Ok(_stream)) => TcpOutcome::Connected {
            latency_ms: started.elapsed().as_millis() as u64,
        },
        Ok(Err(e)) => classify_io_error(&e),
        Err(_) => TcpOutcome::TimedOut,
    }
}

async fn probe_ping(ip: IpAddr, timeout: Duration) -> Option<bool> {
    let ip_str = ip.to_string();
    let wait_timeout = timeout.max(Duration::from_millis(1200));
    #[cfg(target_os = "macos")]
    let res = match ip {
        IpAddr::V4(_) => {
            let ms = timeout.as_millis().clamp(500, 3000).to_string();
            run_cmd_stdout("ping", &["-c", "1", "-W", &ms, &ip_str], wait_timeout).await
        }
        IpAddr::V6(_) => {
            let ms = timeout.as_millis().clamp(500, 3000).to_string();
            run_cmd_stdout("ping6", &["-c", "1", "-W", &ms, &ip_str], wait_timeout).await
        }
    };
    #[cfg(not(target_os = "macos"))]
    let res = {
        let secs = timeout.as_secs().clamp(1, 3).to_string();
        run_cmd_stdout("ping", &["-c", "1", "-W", &secs, &ip_str], wait_timeout).await
    };
    res.map(|(ok, _)| ok)
}

async fn probe_arp(ip: IpAddr) -> ArpStatus {
    if !ip.is_ipv4() {
        return ArpStatus::Unknown;
    }
    #[cfg(target_os = "macos")]
    {
        let ip_str = ip.to_string();
        if let Some((_, out)) =
            run_cmd_stdout("arp", &["-n", &ip_str], Duration::from_secs(1)).await
        {
            return parse_macos_arp(&out);
        }
        ArpStatus::Unknown
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/net/arp") {
            return parse_linux_proc_net_arp(&text, ip);
        }
        ArpStatus::Unknown
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = ip;
        ArpStatus::Unknown
    }
}

/// Probe a single parsed target against the live OS network and classify the outcome.
pub async fn probe_target(
    target: &ParsedTarget,
    env: &NetworkEnv,
    timeout: Duration,
) -> NetcheckResult {
    let resolved_ip = match resolve_target_ip(&target.host, target.port, timeout).await {
        Ok(ip) => ip,
        Err(reason) => {
            return classify_probe(target, env, &ProbeObservation::DnsFailed { reason });
        }
    };

    let tcp = probe_tcp(resolved_ip, target.port, timeout).await;

    let needs_secondary = !resolved_ip.is_loopback()
        && matches!(
            tcp,
            TcpOutcome::TimedOut
                | TcpOutcome::HostUnreachable
                | TcpOutcome::NetworkUnreachable
                | TcpOutcome::OtherError(_)
        )
        && (env.has_default_route || env.matching_subnet(resolved_ip).is_some());

    let (ping_ok, arp) = if needs_secondary {
        let ping = probe_ping(resolved_ip, timeout).await;
        let arp = if env.matching_subnet(resolved_ip).is_some() {
            probe_arp(resolved_ip).await
        } else {
            ArpStatus::Unknown
        };
        (ping, arp)
    } else {
        (None, ArpStatus::Unknown)
    };

    classify_probe(
        target,
        env,
        &ProbeObservation::Probed {
            resolved_ip,
            tcp,
            ping_ok,
            arp,
        },
    )
}

/// Run a full netcheck over one or more targets (or local network readiness if `targets` is empty).
pub async fn run_netcheck(targets: &[ParsedTarget], timeout: Duration) -> NetcheckReport {
    let env = detect_network_env().await;
    let results = if targets.is_empty() {
        vec![classify_local_env(&env)]
    } else {
        let mut out = Vec::with_capacity(targets.len());
        for t in targets {
            out.push(probe_target(t, &env, timeout).await);
        }
        out
    };
    let ok = results.iter().all(|r| r.ok);
    NetcheckReport {
        ok,
        network: env,
        results,
    }
}

/// Discover default targets when `cuttle netcheck` is invoked without an explicit target.
pub fn discover_default_targets(site: Option<&Site>) -> Vec<ParsedTarget> {
    if let Some(s) = site {
        let from_site = targets_from_site(s);
        if !from_site.is_empty() {
            return from_site;
        }
    }
    if let Some(coord) = coordinator_target_from_home(&proc::home_dir()) {
        return vec![coord];
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn lan_env() -> NetworkEnv {
        NetworkEnv {
            has_default_route: true,
            default_gateway: Some("10.0.0.1".to_string()),
            default_interface: Some("en0".to_string()),
            local_interfaces: vec![LocalInterface {
                name: "en0".to_string(),
                ip: "10.0.0.30".parse().unwrap(),
                prefix_len: 24,
            }],
            tailscale_up: false,
            launchd_managed: false,
        }
    }

    fn offline_env() -> NetworkEnv {
        NetworkEnv {
            has_default_route: false,
            default_gateway: None,
            default_interface: None,
            local_interfaces: vec![],
            tailscale_up: false,
            launchd_managed: false,
        }
    }

    fn assert_clean_failure(res: &NetcheckResult, expected_verdict: VerdictKind, cause_substr: &str) {
        assert!(!res.ok, "expected failure result: {res:?}");
        assert_eq!(res.verdict, expected_verdict);
        assert!(
            res.cause.to_ascii_lowercase().contains(&cause_substr.to_ascii_lowercase()),
            "expected cause '{}' to mention '{}'",
            res.cause,
            cause_substr
        );
        let fix = res
            .fix
            .as_deref()
            .expect("every failure verdict must provide one concrete fix");
        assert!(!fix.trim().is_empty(), "fix must not be empty");
        assert!(!fix.contains('\n'), "fix must be a single concise suggestion: {fix}");

        // Issue #5 invariant: never suggest tcpdump anywhere in the output.
        for field in [&res.cause, &res.detail, &fix.to_string()] {
            assert!(
                !field.to_ascii_lowercase().contains("tcpdump"),
                "must never mention tcpdump: {field}"
            );
        }
        let report = NetcheckReport {
            ok: false,
            network: lan_env(),
            results: vec![res.clone()],
        };
        let rendered = format_report(&report);
        assert!(
            !rendered.to_ascii_lowercase().contains("tcpdump"),
            "rendered report must never mention tcpdump:\n{rendered}"
        );
        assert!(rendered.contains(&res.cause));
        assert!(rendered.contains("fix:"));
        assert!(rendered.contains(fix));
    }

    fn launchd_lan_env() -> NetworkEnv {
        let mut env = lan_env();
        env.launchd_managed = true;
        env
    }

    #[test]
    fn verdict_local_network_privacy_blocks_launchd_daemon() {
        // Issue #78: launchd-run daemon blocked by macOS Local Network Privacy.
        // Signature: same-subnet LAN peer, TCP fails before ARP resolves, no ping.
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::HostUnreachable,
            ping_ok: Some(false),
            arp: ArpStatus::Incomplete,
        };
        let res = classify_probe(&target, &launchd_lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::LocalNetworkPrivacy, "local network privacy");
        let fix = res.fix.as_deref().unwrap();
        assert!(fix.contains("Privacy & Security"), "fix must name the settings pane: {fix}");
        assert!(fix.contains("Local Network"), "fix must name the permission: {fix}");
        assert!(fix.contains("cuttle down && cuttle daemon install"), "test the service context: {fix}");
        assert!(fix.contains("signing identity") && fix.contains("cuttle netcheck"));
    }

    #[test]
    fn terminal_context_never_claims_privacy_blocking() {
        // Same evidence from a terminal-run probe stays AP isolation (issue #78).
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::HostUnreachable,
            ping_ok: Some(false),
            arp: ArpStatus::Incomplete,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_eq!(res.verdict, VerdictKind::ApIsolation);
    }

    #[test]
    fn privacy_verdict_not_claimed_when_host_answers_ping() {
        // Ping works -> not the pre-ARP privacy block; keep firewall diagnosis.
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::TimedOut,
            ping_ok: Some(true),
            arp: ArpStatus::Resolved,
        };
        let res = classify_probe(&target, &launchd_lan_env(), &obs);
        assert_eq!(res.verdict, VerdictKind::FirewallRefusingPort);
    }

    #[test]
    fn lan_privacy_hint_flags_lan_connect_errors_only() {
        let err = "error sending request for url (http://10.0.0.50:8080/v1/models)";
        let hint = lan_privacy_hint("http://10.0.0.50:8080", err, true);
        assert!(hint.is_some(), "launchd + LAN connect failure must hint privacy");
        let hint = hint.unwrap();
        assert!(hint.contains("Local Network"), "hint must name the permission: {hint}");
        // Terminal context: never claim privacy.
        assert!(lan_privacy_hint("http://10.0.0.50:8080", err, false).is_none());
        // Loopback engine down is not a LAN privacy issue.
        assert!(lan_privacy_hint("http://127.0.0.1:1235", err, true).is_none());
        // HTTP-level errors mean the connection worked.
        assert!(lan_privacy_hint("http://10.0.0.50:8080", "HTTP 404 Not Found", true).is_none());
        // TCP RST (Connection refused) proves LAN packets reached the host.
        let refused = "error sending request for url (http://10.0.0.50:1235/api/v0/models): client error (Connect): tcp connect error: Connection refused (os error 61)";
        assert!(lan_privacy_hint("http://10.0.0.50:1235", refused, true).is_none());
        // Connect-level OS causes under launchd should still hint privacy.
        for os_err in [
            "error sending request for url (http://10.0.0.50:1235/api/v0/models): Operation not permitted (os error 1)",
            "error sending request for url (http://10.0.0.50:1235/api/v0/models): Host is down (os error 64)",
            "error sending request for url (http://10.0.0.50:1235/api/v0/models): No route to host (os error 65)",
            "error sending request for url (http://10.0.0.50:1235/api/v0/models): operation timed out",
        ] {
            assert!(
                lan_privacy_hint("http://10.0.0.50:1235", os_err, true).is_some(),
                "expected privacy hint for: {os_err}"
            );
        }
    }

    #[test]
    fn reconnect_controller_mismatch_requires_fresh_matching_transport_evidence() {
        let target = parse_target("http://192.168.1.22:9001", None, Some("peer/engine".into())).unwrap();
        let entry = serde_json::json!({
            "control_url":"http://192.168.1.22:9001", "probed_at":980.0,
            "error":"tcp connect error: No route to host", "hint":"possible macOS Local Network Privacy block"
        });
        let check = |backend| {
            let state = serde_json::json!({"ts":1000.0,"backends":{"peer/engine":backend}});
            controller_mismatch(&state, &target, 1000.0)
        };
        let row = check(entry.clone()).unwrap();
        assert_eq!(row.verdict, VerdictKind::LocalNetworkPrivacy);
        assert!(row.fix.unwrap().contains("Local Network"));
        for (key, value) in [
            ("control_url", serde_json::json!("http://192.168.1.22:9002")),
            ("control_url", serde_json::json!("http://192.168.1.23:9001")),
            ("error", serde_json::Value::Null),
            ("error", serde_json::json!("HTTP 401 Unauthorized")),
            ("error", serde_json::json!("HTTP 500 Internal Server Error")),
            ("error", serde_json::json!("HTTP 504 Gateway Timeout")),
            ("error", serde_json::json!("HTTP status server error (504 Gateway Timeout) for url (http://192.168.1.22:9001)")),
            ("error", serde_json::json!("HTTP status client error (408 Request Timeout)")),
            ("error", serde_json::json!("error sending request: TLS certificate problem")),
            ("error", serde_json::json!("error sending request for url (http://192.168.1.22:9001): connection reset by peer")),
            ("error", serde_json::json!("tcp connect error: Connection refused")),
            ("probed_at", serde_json::json!(100.0)),
            ("probed_at", serde_json::json!(1100.0)),
            ("probed_at", serde_json::Value::Null),
            ("capabilities", serde_json::json!({"supervise":true})),
        ] {
            let mut other = entry.clone();
            other[key] = value;
            assert!(check(other.clone()).is_none(), "{other}");
        }
    }

    #[test]
    fn launchd_managed_from_env_reads_marker_or_xpc_label() {
        assert!(launchd_managed_from_env(|k| match k {
            "CUTTLE_LAUNCH_CONTEXT" => Some("launchd".to_string()),
            _ => None,
        }));
        assert!(launchd_managed_from_env(|k| match k {
            "XPC_SERVICE_NAME" => Some("com.cuttle.daemon".to_string()),
            _ => None,
        }));
        assert!(!launchd_managed_from_env(|_| None));
        assert!(!launchd_managed_from_env(|k| match k {
            "XPC_SERVICE_NAME" => Some("application.com.apple.Terminal".to_string()),
            _ => None,
        }));
    }

    #[test]
    fn verdict_no_default_route_offline_host() {
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::NetworkUnreachable,
            ping_ok: Some(false),
            arp: ArpStatus::Unknown,
        };
        let res = classify_probe(&target, &offline_env(), &obs);
        assert_clean_failure(&res, VerdictKind::NoDefaultRoute, "no default route");
    }

    #[test]
    fn verdict_no_default_route_on_dns_failure_while_offline() {
        let target = parse_target("studio.local:8099", None, None).unwrap();
        let obs = ProbeObservation::DnsFailed {
            reason: "failed to lookup address information".to_string(),
        };
        let res = classify_probe(&target, &offline_env(), &obs);
        assert_clean_failure(&res, VerdictKind::NoDefaultRoute, "no default route");
    }

    #[test]
    fn verdict_no_default_route_local_check() {
        let res = classify_local_env(&offline_env());
        assert_clean_failure(&res, VerdictKind::NoDefaultRoute, "no default route");
    }

    #[test]
    fn verdict_different_subnet() {
        let target = parse_target("192.168.1.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "192.168.1.50".parse().unwrap(),
            tcp: TcpOutcome::TimedOut,
            ping_ok: Some(false),
            arp: ArpStatus::Unknown,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::DifferentSubnet, "different subnet");
        assert!(res.detail.contains("10.0.0.0/24"));
    }

    #[test]
    fn verdict_ap_isolation_same_subnet_arp_unresolved() {
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::TimedOut,
            ping_ok: Some(false),
            arp: ArpStatus::Incomplete,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::ApIsolation, "ap isolation");
        assert!(res.detail.contains("10.0.0.0/24"));
        assert!(res.detail.contains("ARP"));
    }

    #[test]
    fn verdict_firewall_refusing_port_econnrefused() {
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::ConnectionRefused,
            ping_ok: None,
            arp: ArpStatus::Unknown,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::FirewallRefusingPort, "firewall refusing port");
        assert!(res.fix.as_deref().unwrap().contains("8099"));
    }

    #[test]
    fn verdict_firewall_dropping_port_while_ping_succeeds() {
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::TimedOut,
            ping_ok: Some(true),
            arp: ArpStatus::Incomplete,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::FirewallRefusingPort, "firewall refusing port");
        assert!(res.detail.contains("responds to ping"));
    }

    #[test]
    fn verdict_firewall_dropping_port_when_arp_resolved_on_lan() {
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::TimedOut,
            ping_ok: Some(false),
            arp: ArpStatus::Resolved,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::FirewallRefusingPort, "firewall refusing port");
        assert!(res.detail.contains("ARP"));
    }

    #[test]
    fn verdict_tailscale_down() {
        let target = parse_target("100.64.0.30:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "100.64.0.30".parse().unwrap(),
            tcp: TcpOutcome::TimedOut,
            ping_ok: Some(false),
            arp: ArpStatus::Unknown,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::TailscaleDown, "tailscale down");
        assert!(res.fix.as_deref().unwrap().contains("tailscale up"));
    }

    #[test]
    fn verdict_dns_failure_when_online() {
        let target = parse_target("missing-host.local:8099", None, None).unwrap();
        let obs = ProbeObservation::DnsFailed {
            reason: "nodename nor servname provided".to_string(),
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert_clean_failure(&res, VerdictKind::DnsFailure, "dns resolution failed");
        assert!(res.fix.as_deref().unwrap().contains("mDNS"));
    }

    #[test]
    fn verdict_reachable_has_no_fix() {
        let target = parse_target("10.0.0.50:8099", None, None).unwrap();
        let obs = ProbeObservation::Probed {
            resolved_ip: "10.0.0.50".parse().unwrap(),
            tcp: TcpOutcome::Connected { latency_ms: 4 },
            ping_ok: None,
            arp: ArpStatus::Unknown,
        };
        let res = classify_probe(&target, &lan_env(), &obs);
        assert!(res.ok);
        assert_eq!(res.verdict, VerdictKind::Reachable);
        assert_eq!(res.cause, "reachable");
        assert!(res.fix.is_none());
    }

    #[test]
    fn parse_target_variants() {
        let t = parse_target("10.0.0.30", None, None).unwrap();
        assert_eq!(t.host, "10.0.0.30");
        assert_eq!(t.port, 8099);

        let t = parse_target("10.0.0.30", Some(8000), None).unwrap();
        assert_eq!(t.port, 8000);

        let t = parse_target("http://10.0.0.30:8100/healthz", None, None).unwrap();
        assert_eq!(t.host, "10.0.0.30");
        assert_eq!(t.port, 8100);

        let t = parse_target("https://api.example.com/v1", None, None).unwrap();
        assert_eq!(t.host, "api.example.com");
        assert_eq!(t.port, 443);

        let t = parse_target("[::1]:8099", None, None).unwrap();
        assert_eq!(t.host, "::1");
        assert_eq!(t.port, 8099);

        let t = parse_target("::1", None, None).unwrap();
        assert_eq!(t.host, "::1");
        assert_eq!(t.port, 8099);

        assert!(parse_target("", None, None).is_err());
        assert!(parse_target("10.0.0.30:notaport", None, None).is_err());
    }

    #[test]
    fn subnet_and_tailscale_helpers() {
        let iface = LocalInterface {
            name: "en0".into(),
            ip: "10.0.0.30".parse().unwrap(),
            prefix_len: 24,
        };
        assert_eq!(iface.subnet_cidr(), "10.0.0.0/24");
        assert!(iface.contains("10.0.0.50".parse().unwrap()));
        assert!(!iface.contains("10.0.1.50".parse().unwrap()));
        assert!(!iface.contains("192.168.1.50".parse().unwrap()));

        assert!(is_tailscale_ip("100.64.0.1".parse().unwrap()));
        assert!(is_tailscale_ip("100.127.255.254".parse().unwrap()));
        assert!(!is_tailscale_ip("100.63.255.255".parse().unwrap()));
        assert!(!is_tailscale_ip("10.0.0.30".parse().unwrap()));
        assert!(is_tailscale_ip("fd7a:115c:a1e0::1".parse().unwrap()));

        assert!(is_private_lan_ip("10.0.0.50".parse().unwrap()));
        assert!(is_private_lan_ip("192.168.1.10".parse().unwrap()));
        assert!(is_private_lan_ip("172.16.5.2".parse().unwrap()));
        assert!(!is_private_lan_ip("100.64.0.30".parse().unwrap()));
        assert!(!is_private_lan_ip("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn os_parsers_handle_macos_and_linux_formats() {
        let mac_route = "\
   route to: default
destination: default
       mask: default
    gateway: 10.0.0.1
  interface: en1
      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>
";
        let r = parse_macos_route_default(mac_route).unwrap();
        assert_eq!(r.gateway.as_deref(), Some("10.0.0.1"));
        assert_eq!(r.interface.as_deref(), Some("en1"));
        assert!(parse_macos_route_default("route: writing to routing socket: not in table").is_none());

        let linux_route = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0100000A\t0003\t0\t0\t100\t00000000\t0\t0\t0
eth0\t0000000A\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
";
        let lr = parse_linux_proc_net_route(linux_route).unwrap();
        assert_eq!(lr.interface.as_deref(), Some("eth0"));
        assert_eq!(lr.gateway.as_deref(), Some("10.0.0.1"));

        let no_default_linux = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t0000000A\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
";
        assert!(parse_linux_proc_net_route(no_default_linux).is_none());

        let ip_out = "default via 10.0.0.1 dev enp3s0 proto dhcp src 10.0.0.50 metric 100\n";
        let ir = parse_ip_route_default(ip_out).unwrap();
        assert_eq!(ir.gateway.as_deref(), Some("10.0.0.1"));
        assert_eq!(ir.interface.as_deref(), Some("enp3s0"));

        assert_eq!(
            parse_macos_arp("? (10.0.0.50) at aa:bb:cc:dd:ee:ff on en0 ifscope [ethernet]"),
            ArpStatus::Resolved
        );
        assert_eq!(
            parse_macos_arp("? (10.0.0.50) at (incomplete) on en0 ifscope [ethernet]"),
            ArpStatus::Incomplete
        );
        assert_eq!(
            parse_macos_arp("10.0.0.50 (10.0.0.50) -- no entry"),
            ArpStatus::Incomplete
        );

        let linux_arp = "\
IP address       HW type     Flags       HW address            Mask     Device
10.0.0.50        0x1         0x2         aa:bb:cc:dd:ee:ff     *        eth0
10.0.0.51        0x1         0x0         00:00:00:00:00:00     *        eth0
";
        assert_eq!(
            parse_linux_proc_net_arp(linux_arp, "10.0.0.50".parse().unwrap()),
            ArpStatus::Resolved
        );
        assert_eq!(
            parse_linux_proc_net_arp(linux_arp, "10.0.0.51".parse().unwrap()),
            ArpStatus::Incomplete
        );
        assert_eq!(
            parse_linux_proc_net_arp(linux_arp, "10.0.0.52".parse().unwrap()),
            ArpStatus::Incomplete
        );
    }

    #[test]
    fn coordinator_target_reads_node_json() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join(".cuttle").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("node.json"),
            r#"{"coordinator_url": "http://10.0.0.30:8099", "node_name": "framework"}"#,
        )
        .unwrap();
        let target = coordinator_target_from_home(dir.path()).unwrap();
        assert_eq!(target.host, "10.0.0.30");
        assert_eq!(target.port, 8099);
        assert!(target.label.contains("coordinator"));
    }

    #[tokio::test]
    async fn live_loopback_reachable_and_refused_port() {
        // 1. Live reachable listener on loopback
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open_port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let open_target = parse_target(&format!("127.0.0.1:{open_port}"), None, None).unwrap();
        let report = run_netcheck(&[open_target], Duration::from_secs(2)).await;
        assert!(report.ok, "expected reachable loopback port: {report:?}");
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].verdict, VerdictKind::Reachable);
        assert_eq!(report.results[0].cause, "reachable");
        assert!(report.results[0].fix.is_none());
        let _ = accept_task.await;

        // 2. Live closed port on loopback -> ECONNREFUSED -> firewall refusing port + 1 fix
        let temp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = temp_listener.local_addr().unwrap().port();
        drop(temp_listener);

        let closed_target = parse_target(&format!("127.0.0.1:{closed_port}"), None, None).unwrap();
        let refused_report = run_netcheck(&[closed_target], Duration::from_secs(2)).await;
        assert!(!refused_report.ok);
        assert_eq!(refused_report.results.len(), 1);
        assert_clean_failure(
            &refused_report.results[0],
            VerdictKind::FirewallRefusingPort,
            "firewall refusing port",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_cmd_stdout_kills_slow_child_at_deadline() {
        let timeout = Duration::from_millis(250);
        let started = Instant::now();
        // `sleep 30` far exceeds the deadline; the probe must return None at the
        // deadline instead of waiting for the child, and kill_on_drop must reap it.
        let res = run_cmd_stdout("sleep", &["30"], timeout).await;
        let elapsed = started.elapsed();
        assert!(res.is_none(), "slow child must time out, got {res:?}");
        // Wall-clock budget is deliberately generous vs the 250ms deadline:
        // it only needs to prove the child was killed long before `sleep 30`
        // could finish, while tolerating scheduler hiccups on a loaded host
        // or slow CI runner.
        assert!(
            elapsed < Duration::from_secs(5),
            "deadline should bound the probe, took {elapsed:?} for {timeout:?}"
        );
    }
}
