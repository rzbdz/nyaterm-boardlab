//! Automatic UPnP port mapping for the serial bridge.
//!
//! A bench behind a router (Windows `192.168.1.100`, router WAN `10.0.90.75`)
//! shares its bridge port to another subnet through a port mapping. Router
//! mappings expire or get removed, so the bridge keeps one alive: it decides
//! whether a mapping is needed at all, asks the router (UPnP IGD through
//! `HNetCfg.NATUPnP` on Windows) to forward the TCP port to this machine,
//! renews it before the lease runs out, re-creates it when it disappears, and
//! removes it when sharing stops. A mapping failure never stops the bridge;
//! the state is kept for `GET /v1/debug` and logged in words a person reads.
//!
//! The decision and the scheduling are plain state machines over an injected
//! clock and backend, so they are tested without a router or PowerShell.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

/// Description a mapping carries on the router, as the owner's Windows script
/// uses (`OCD-57223`). It identifies a mapping as this program's.
pub const MAPPING_DESCRIPTION_PREFIX: &str = "OCD-";

/// Default UPnP lease asked of the router: one hour.
pub const DEFAULT_LEASE_SECONDS: u32 = 3600;
/// How often a live mapping is checked for having been deleted on the router.
pub const DEFAULT_VERIFY_INTERVAL: Duration = Duration::from_secs(60);

/// Set by the user's bridge settings: whether automatic mapping is allowed.
pub const SETTING_DEFAULT: bool = true;

/// Where the bridge listens and whether mapping may be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpnpPolicy {
    pub enabled: bool,
    /// The address the bridge bound (`0.0.0.0` when it listens on every
    /// interface; a loopback address means only this machine can reach it).
    pub bind_addr: IpAddr,
    /// The TCP port the bridge actually listens on (never 0 here).
    pub port: u16,
    pub lease_seconds: u32,
    pub verify_interval: Duration,
}

impl UpnpPolicy {
    pub fn new(enabled: bool, bind_addr: IpAddr, port: u16) -> Self {
        Self {
            enabled,
            bind_addr,
            port,
            lease_seconds: DEFAULT_LEASE_SECONDS,
            verify_interval: DEFAULT_VERIFY_INTERVAL,
        }
    }
}

/// The one port mapping asked of the router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingTarget {
    pub local_ip: Ipv4Addr,
    pub port: u16,
    pub description: String,
}

impl MappingTarget {
    pub fn new(local_ip: Ipv4Addr, port: u16) -> Self {
        Self {
            local_ip,
            port,
            description: format!("{MAPPING_DESCRIPTION_PREFIX}{port}"),
        }
    }
}

/// What the network probe saw: the address that reaches the LAN and the
/// default gateway, when there is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostNetwork {
    pub local_ip: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
}

/// Why mapping is or is not needed, from the machine's own view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingDecision {
    /// The user turned automatic mapping off.
    Disabled,
    /// The bridge only listens on loopback; nothing outside this machine can
    /// reach it, so there is nothing to forward.
    LoopbackOnly,
    /// The machine's LAN address is public (no NAT between it and the
    /// network), or there is no default gateway / the gateway is this
    /// machine: other networks reach the port directly.
    DirectlyReachable { reason: String },
    /// Could not tell the machine's network; skipped, with the reason.
    Unknown { reason: String },
    /// The machine sits behind a NAT/router that must forward the port.
    Needed {
        local_ip: Ipv4Addr,
        gateway: Ipv4Addr,
    },
}

/// Whether `ip` is a private (or carrier-grade NAT) IPv4 address: an address a
/// router hands out behind NAT.
pub fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || (ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
}

/// Decide whether the bridge port needs a UPnP mapping.
pub fn decide(enabled: bool, bind_addr: IpAddr, network: Option<HostNetwork>) -> MappingDecision {
    if !enabled {
        return MappingDecision::Disabled;
    }
    if bind_addr.is_loopback() {
        return MappingDecision::LoopbackOnly;
    }
    let Some(network) = network else {
        return MappingDecision::Unknown {
            reason: "检测不到本机网络和网关，不自动映射（可在路由器上手动映射这个端口）"
                .to_string(),
        };
    };
    let local_ip = match bind_addr {
        IpAddr::V4(ip) if !ip.is_unspecified() => ip,
        _ => match network.local_ip {
            Some(ip) => ip,
            None => {
                return MappingDecision::Unknown {
                    reason: "检测不到本机内网 IP，不自动映射（可在路由器上手动映射这个端口）"
                        .to_string(),
                };
            }
        },
    };
    if local_ip.is_loopback() {
        return MappingDecision::LoopbackOnly;
    }
    if !is_private_ipv4(local_ip) {
        return MappingDecision::DirectlyReachable {
            reason: format!("本机地址 {local_ip} 是公网地址，不需要端口映射"),
        };
    }
    if local_ip.is_link_local() {
        return MappingDecision::Unknown {
            reason: format!("本机地址 {local_ip} 是链路本地地址（没有网关），不自动映射"),
        };
    }
    let Some(gateway) = network.gateway else {
        return MappingDecision::DirectlyReachable {
            reason: "没有默认网关，本机在内网里直接可达，不需要端口映射".to_string(),
        };
    };
    if gateway.is_loopback() || gateway == local_ip || gateway.is_unspecified() {
        return MappingDecision::DirectlyReachable {
            reason: "网关就是本机，本机直接可达，不需要端口映射".to_string(),
        };
    }
    MappingDecision::Needed { local_ip, gateway }
}

/// How a mapping attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingAdded {
    /// The router's WAN address, when it reports one.
    pub external_ip: Option<String>,
}

/// The router interface the supervisor drives. Implementations are blocking
/// and must bound their own time (a router that does not answer must not hang
/// the supervisor).
pub trait UpnpBackend: Send {
    /// Short name for `/v1/debug` (`windows-natupnp`, `none`).
    fn name(&self) -> &'static str;
    /// Whether this platform has a backend at all.
    fn supported(&self) -> bool {
        true
    }
    /// Add or renew the mapping. Must be safe to call repeatedly.
    fn add(&self, target: &MappingTarget) -> Result<MappingAdded, String>;
    /// Whether the mapping is present on the router right now.
    fn exists(&self, target: &MappingTarget) -> Result<bool, String>;
    /// Remove the mapping (best effort; absent is success).
    fn remove(&self, target: &MappingTarget) -> Result<(), String>;
}

/// The state a person reads on the serial panel and in `/v1/debug`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpnpStatus {
    pub enabled: bool,
    pub backend: String,
    /// `disabled`, `not_needed`, `unsupported`, `pending`, `mapped`,
    /// `retrying`, `stopped`.
    pub state: String,
    /// One line for a person: why it is not mapped, or what went wrong.
    pub detail: String,
    pub port: Option<u16>,
    pub description: Option<String>,
    pub local_ip: Option<String>,
    pub gateway: Option<String>,
    pub external_ip: Option<String>,
    pub lease_seconds: Option<u32>,
    /// Seconds since the supervisor started when the current mapping was made.
    pub mapped_at_secs: Option<u64>,
    pub renewals: u32,
    pub rebuilds: u32,
    pub failures: u32,
}

impl UpnpStatus {
    /// The placeholder `/v1/debug` reports until the supervisor publishes its
    /// first decision.
    pub fn initial(policy: &UpnpPolicy) -> Self {
        Self::with_backend(policy, "pending")
    }

    fn new(policy: &UpnpPolicy, backend: &dyn UpnpBackend) -> Self {
        Self::with_backend(policy, backend.name())
    }

    fn with_backend(policy: &UpnpPolicy, backend: &str) -> Self {
        Self {
            enabled: policy.enabled,
            backend: backend.to_string(),
            state: if policy.enabled {
                "pending"
            } else {
                "disabled"
            }
            .to_string(),
            detail: if policy.enabled {
                "正在检查是否需要 UPnP 端口映射…".to_string()
            } else {
                "自动端口映射已关闭".to_string()
            },
            port: (policy.port != 0).then_some(policy.port),
            description: (policy.port != 0)
                .then(|| format!("{MAPPING_DESCRIPTION_PREFIX}{}", policy.port)),
            local_ip: None,
            gateway: None,
            external_ip: None,
            lease_seconds: Some(policy.lease_seconds),
            mapped_at_secs: None,
            renewals: 0,
            rebuilds: 0,
            failures: 0,
        }
    }
}

/// A mapping the supervisor believes is installed on the router.
#[derive(Debug, Clone)]
struct LiveMapping {
    target: MappingTarget,
    /// Supervisor time at which the mapping is renewed, ahead of the lease so
    /// a failed renewal still has the old lease covering the retry.
    renew_at: Duration,
    /// Supervisor time of the next existence check.
    verify_at: Duration,
}

/// The UPnP mapping supervisor: decides whether to map, adds the mapping,
/// renews it before the lease expires, rebuilds it when the router lost it,
/// and cleans up on stop. All I/O goes through `backend`; all time is passed in
/// by the caller.
pub struct UpnpOrchestrator {
    policy: UpnpPolicy,
    backend: Box<dyn UpnpBackend>,
    status: UpnpStatus,
    decision: MappingDecision,
    live: Option<LiveMapping>,
    /// Before this time, no operation is attempted (failure backoff).
    retry_at: Option<Duration>,
    /// Backoff for the next failure, growing to a cap.
    backoff: Duration,
}

/// First retry wait after a failed mapping call.
const FIRST_RETRY: Duration = Duration::from_secs(10);
/// Longest wait between retries of a failing router.
const MAX_RETRY: Duration = Duration::from_secs(300);

impl UpnpOrchestrator {
    /// Build the supervisor and decide whether mapping is needed. The probe
    /// runs here (not in a render path; the supervisor thread calls this).
    pub fn new(
        policy: UpnpPolicy,
        backend: Box<dyn UpnpBackend>,
        probe: impl FnOnce() -> Option<HostNetwork> + 'static,
    ) -> Self {
        Self::with_probe(policy, backend, Some(Box::new(probe)))
    }

    /// [`UpnpOrchestrator::new`] with the probe optional: a test that only cares
    /// whether the router is called can leave it out, and a backend that cannot
    /// map never needs it. This is the probe `new` uses — either way the probe
    /// runs at most once, here on the supervisor thread.
    pub fn with_probe(
        policy: UpnpPolicy,
        backend: Box<dyn UpnpBackend>,
        probe: Option<Box<dyn FnOnce() -> Option<HostNetwork> + 'static>>,
    ) -> Self {
        let mut status = UpnpStatus::new(&policy, backend.as_ref());
        let decision = if !policy.enabled {
            MappingDecision::Disabled
        } else if policy.bind_addr.is_loopback() {
            // A loopback bind is unreachable from outside regardless of the
            // backend, so this decision does not need a router probe.
            MappingDecision::LoopbackOnly
        } else if !backend.supported() {
            // No backend can act on the answer, so do not spend a probe (which
            // is a PowerShell call on Windows) on it.
            MappingDecision::Unknown {
                reason: format!(
                    "{} 上还没有自动 UPnP 端口映射；可在路由器上手动映射 TCP {} 端口到本机",
                    std::env::consts::OS,
                    policy.port
                ),
            }
        } else {
            decide(true, policy.bind_addr, probe.and_then(|probe| probe()))
        };
        match &decision {
            MappingDecision::Disabled => {
                status.state = "disabled".to_string();
                status.detail = "自动端口映射已关闭".to_string();
            }
            MappingDecision::LoopbackOnly => {
                status.state = "not_needed".to_string();
                status.detail =
                    "串口桥只监听本机地址（回环），外部网络访问不到，不需要端口映射".to_string();
            }
            MappingDecision::DirectlyReachable { reason } => {
                status.state = "not_needed".to_string();
                status.detail = reason.clone();
            }
            MappingDecision::Unknown { reason } => {
                status.state = if backend.supported() {
                    "not_needed".to_string()
                } else {
                    "unsupported".to_string()
                };
                status.detail = reason.clone();
            }
            MappingDecision::Needed { local_ip, gateway } => {
                status.local_ip = Some(local_ip.to_string());
                status.gateway = Some(gateway.to_string());
                status.state = "pending".to_string();
                status.detail = format!("正在请求路由器把 TCP {} 转发到 {local_ip}…", policy.port);
            }
        }
        Self {
            policy,
            backend,
            status,
            decision,
            live: None,
            retry_at: None,
            backoff: FIRST_RETRY,
        }
    }

    pub fn status(&self) -> UpnpStatus {
        self.status.clone()
    }

    fn needed_target(&self) -> Option<MappingTarget> {
        match &self.decision {
            MappingDecision::Needed { local_ip, .. } if self.policy.port != 0 => {
                Some(MappingTarget::new(*local_ip, self.policy.port))
            }
            _ => None,
        }
    }

    /// Advance the supervisor to `now` (time since it started). Performs at
    /// most one router operation. Returns whether the status changed.
    pub fn tick(&mut self, now: Duration) -> bool {
        let Some(target) = self.needed_target() else {
            return false;
        };
        let before = self.status.clone();
        if self.live.is_none() {
            if self.retry_at.is_some_and(|at| now < at) {
                return false;
            }
            self.attempt_add(&target, now, false);
        } else {
            let renew_due = self.live.as_ref().is_some_and(|live| now >= live.renew_at);
            let verify_due = self.live.as_ref().is_some_and(|live| now >= live.verify_at);
            let retry_due = self.retry_at.is_none_or(|at| now >= at);
            if renew_due && retry_due {
                // The lease is running out: renew with a fresh add (the
                // router treats it as an update).
                self.attempt_add(&target, now, false);
            } else if verify_due && retry_due {
                match self.backend.exists(&target) {
                    Ok(true) => {
                        self.set_verify_at(now);
                    }
                    Ok(false) => {
                        // Someone deleted the mapping (or the router rebooted
                        // and forgot it): rebuild it.
                        self.attempt_add(&target, now, true);
                    }
                    Err(error) => {
                        self.status.detail =
                            format!("检查路由器端口映射失败，稍后重试：{}", one_line(&error));
                        self.retry_at = Some(now + self.backoff);
                        self.backoff = (self.backoff * 2).min(MAX_RETRY);
                    }
                }
            }
        }
        before != self.status
    }

    fn set_verify_at(&mut self, now: Duration) {
        if let Some(live) = self.live.as_mut() {
            live.verify_at = now + self.policy.verify_interval.max(MIN_VERIFY);
        }
    }

    fn attempt_add(&mut self, target: &MappingTarget, now: Duration, rebuild: bool) {
        match self.backend.add(target) {
            Ok(added) => {
                let was_live = self.live.is_some();
                let lease = Duration::from_secs(u64::from(self.policy.lease_seconds.max(60)));
                // Renew a minute before the lease ends (or a quarter of it
                // early for very short leases), leaving room for a retry.
                let lead = Duration::from_secs(60).min(lease / 4);
                self.live = Some(LiveMapping {
                    target: target.clone(),
                    renew_at: now + lease - lead,
                    verify_at: now + self.policy.verify_interval.max(MIN_VERIFY),
                });
                let external = added
                    .external_ip
                    .map(|ip| ip.trim().to_string())
                    .filter(|ip| !ip.is_empty() && ip != "0.0.0.0");
                self.status.external_ip = external.clone().or(self.status.external_ip.clone());
                self.retry_at = None;
                self.backoff = FIRST_RETRY;
                if rebuild {
                    self.status.rebuilds = self.status.rebuilds.saturating_add(1);
                } else if was_live {
                    self.status.renewals = self.status.renewals.saturating_add(1);
                } else {
                    self.status.mapped_at_secs = Some(now.as_secs());
                }
                self.status.state = "mapped".to_string();
                self.status.detail = match external {
                    Some(ip) if was_live => format!(
                        "路由器已把 TCP {} 转发到 {}（外网 {ip}）",
                        target.port, target.local_ip
                    ),
                    Some(ip) => format!(
                        "路由器已把 TCP {} 转发到 {}（外网 {ip}）",
                        target.port, target.local_ip
                    ),
                    None if was_live => format!(
                        "路由器已把 TCP {} 转发到 {}（已续期）",
                        target.port, target.local_ip
                    ),
                    None => format!("路由器已把 TCP {} 转发到 {}", target.port, target.local_ip),
                };
            }
            Err(error) => {
                self.status.failures = self.status.failures.saturating_add(1);
                self.status.state = "retrying".to_string();
                self.status.detail = format!(
                    "UPnP 端口映射失败（桥照常工作，可直接用内网地址 http://{}:{}）：{}",
                    target.local_ip,
                    target.port,
                    one_line(&error)
                );
                self.retry_at = Some(now + self.backoff);
                self.backoff = (self.backoff * 2).min(MAX_RETRY);
                // A failed renewal means the lease likely lapsed: forget the
                // live mapping so the next attempt is a fresh add.
                if !rebuild {
                    self.live = None;
                }
            }
        }
    }

    /// Withdraw the mapping when the bridge stops or mapping is turned off.
    /// Errors are recorded in the status, never propagated: the bridge is
    /// already stopping.
    pub fn stop(&mut self, now: Duration) {
        if let Some(live) = self.live.take() {
            match self.backend.remove(&live.target) {
                Ok(()) => {
                    self.status.state = "stopped".to_string();
                    self.status.detail =
                        format!("已移除路由器上的 TCP {} 端口映射", live.target.port);
                }
                Err(error) => {
                    self.status.state = "stopped".to_string();
                    self.status.failures = self.status.failures.saturating_add(1);
                    self.status.detail = format!(
                        "移除路由器端口映射失败（映射会随租约到期）：{}",
                        one_line(&error)
                    );
                }
            }
        } else if let Some(target) = self.needed_target() {
            // A previous attempt may have reached the router without us
            // knowing (a timeout after the router accepted): remove by name.
            if self.backend.remove(&target).is_ok() {
                self.status.state = "stopped".to_string();
                self.status.detail =
                    format!("已确保路由器上没有残留的 TCP {} 端口映射", target.port);
            }
        }
        let _ = now;
    }
}

fn one_line(text: &str) -> String {
    let text = text.trim();
    let line: String = text
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .take(240)
        .collect();
    line
}

/// How often the supervisor wakes to look at its deadlines.
pub const TICK: Duration = Duration::from_millis(500);

/// The platform's UPnP backend: Windows uses the same `HNetCfg.NATUPnP` COM
/// interface the owner's reference script uses; other platforms have none yet
/// (the supervisor then reports `unsupported` and the bridge works without a
/// mapping).
pub fn platform_backend() -> Box<dyn UpnpBackend> {
    #[cfg(target_os = "windows")]
    return Box::new(windows_natupnp::WindowsNatUpnp);
    #[cfg(not(target_os = "windows"))]
    return Box::new(UnsupportedBackend);
}

/// A backend for platforms without automatic mapping: every call fails with a
/// human sentence, which the supervisor turns into an `unsupported` status.
pub struct UnsupportedBackend;

impl UpnpBackend for UnsupportedBackend {
    fn name(&self) -> &'static str {
        "none"
    }
    fn supported(&self) -> bool {
        false
    }
    fn add(&self, _target: &MappingTarget) -> Result<MappingAdded, String> {
        Err("这个系统还没有实现 UPnP 自动端口映射".to_string())
    }
    fn exists(&self, _target: &MappingTarget) -> Result<bool, String> {
        Err("这个系统还没有实现 UPnP 自动端口映射".to_string())
    }
    fn remove(&self, _target: &MappingTarget) -> Result<(), String> {
        Err("这个系统还没有实现 UPnP 自动端口映射".to_string())
    }
}

/// Probe the machine's LAN address and default gateway.
pub fn probe_host_network() -> Option<HostNetwork> {
    #[cfg(target_os = "windows")]
    {
        windows_natupnp::probe_host_network()
    }
    #[cfg(not(target_os = "windows"))]
    {
        probe_unix_host_network()
    }
}

/// A default-gateway probe for Unix-like systems: `/proc/net/route` on Linux
/// and a routing-table command elsewhere, with the local outbound address
/// found by asking the kernel which source a route to a public address uses
/// (no packet is sent for a UDP `connect`).
#[cfg(not(target_os = "windows"))]
fn probe_unix_host_network() -> Option<HostNetwork> {
    let local_ip = local_outbound_ip();
    let gateway = default_gateway();
    (local_ip.is_some() || gateway.is_some()).then_some(HostNetwork { local_ip, gateway })
}

#[cfg(not(target_os = "windows"))]
fn local_outbound_ip() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0))).ok()?;
    // Connecting a UDP socket performs a route lookup and sends nothing.
    socket.connect(SocketAddr::from(([8, 8, 8, 8], 80))).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn default_gateway() -> Option<Ipv4Addr> {
    parse_proc_net_route(&std::fs::read_to_string("/proc/net/route").ok()?)
}

#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
fn default_gateway() -> Option<Ipv4Addr> {
    // macOS/BSD: `route -n get default` prints `gateway: 192.168.1.1`.
    let output = std::process::Command::new("route")
        .args(["-n", "get", "default"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("gateway:")?.trim();
        value.parse::<Ipv4Addr>().ok()
    })
}

/// Parse Linux's `/proc/net/route` for the IPv4 default gateway (a row whose
/// destination and mask are both zero, up, with a nonzero gateway).
pub fn parse_proc_net_route(text: &str) -> Option<Ipv4Addr> {
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 {
            continue;
        }
        let (destination, gateway, flags, mask) = (fields[1], fields[2], fields[3], fields[7]);
        if destination != "00000000" || mask != "00000000" {
            continue;
        }
        let flags = u32::from_str_radix(flags, 16).ok().unwrap_or(0);
        if flags & 1 == 0 {
            continue;
        }
        let raw = u32::from_str_radix(gateway, 16).ok()?;
        if raw == 0 {
            continue;
        }
        // `/proc/net/route` prints the address as the host's 32-bit value in
        // hex; on little-endian Linux that is the network-order bytes read as
        // little-endian.
        let bytes = raw.to_ne_bytes();
        if bytes.iter().all(|byte| *byte == 0) {
            continue;
        }
        return Some(Ipv4Addr::from(bytes));
    }
    None
}

/// Windows backend: drives the NAT's UPnP static port mapping collection
/// through PowerShell, the same `HNetCfg.NATUPnP` COM interface the owner's
/// reference script uses. Every call starts a hidden PowerShell process with a
/// bounded wait; no console window is shown.
#[cfg(target_os = "windows")]
pub mod windows_natupnp {
    use super::{HostNetwork, MappingAdded, MappingTarget, UpnpBackend};
    use std::io::Read as _;
    use std::net::Ipv4Addr;
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CALL_TIMEOUT: Duration = Duration::from_secs(15);

    pub struct WindowsNatUpnp;

    /// Run one PowerShell command hidden, with a bounded wait, returning
    /// stdout on success and a trimmed stderr/stdout sentence on failure.
    fn run_powershell(script: &str) -> Result<String, String> {
        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("起不了 PowerShell：{error}"))?;
        let deadline = Instant::now() + CALL_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("PowerShell 调用超时（路由器 UPnP 没有响应？）".to_string());
                }
                Err(error) => {
                    let _ = child.kill();
                    return Err(format!("等待 PowerShell 失败：{error}"));
                }
            }
        }
        let mut stdout = String::new();
        let mut stderr = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut stdout);
        }
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut stderr);
        }
        let status = child
            .wait()
            .map_err(|error| format!("等待 PowerShell 失败：{error}"))?;
        if status.success() {
            Ok(stdout.trim().to_string())
        } else {
            let reason = stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .or_else(|| {
                    stdout
                        .lines()
                        .map(str::trim)
                        .rev()
                        .find(|line| !line.is_empty())
                })
                .unwrap_or("PowerShell 返回失败");
            Err(reason.to_string())
        }
    }

    /// The mapping collection, or a human sentence about why it is not
    /// available (SSDP/UPnP service off, router UPnP off, no default gateway).
    fn collection_preamble() -> &'static str {
        // Messages go to stderr, not stdout: stdout carries the machine-read
        // result (`ok|…`, `yes`/`no`), and an error line there could be taken
        // for it. `run_powershell` reads stderr to explain a failure.
        "$ErrorActionPreference='Stop'; try { $n=New-Object -ComObject HNetCfg.NATUPnP; $m=$n.StaticPortMappingCollection } catch { [Console]::Error.WriteLine('UPnP 映射不可用（SSDP/UPnP 服务或路由器 UPnP 未开启）：' + $_.Exception.Message); exit 2 }; if ($null -eq $m) { [Console]::Error.WriteLine('路由器没有提供 UPnP 端口映射（路由器 UPnP 可能没开）'); exit 2 };"
    }

    /// Add (or renew) `TCP <port>` → `local_ip:<port>` with `description`.
    /// Returns the router's WAN address (`""` when it reports none).
    pub fn add_mapping(target: &MappingTarget) -> Result<String, String> {
        // `target` is numeric (IP and port) and the description is generated
        // (OCD-<port>) or sanitized by the constructor, so nothing user-typed
        // reaches the script.
        let description = target
            .description
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
            .collect::<String>();
        // Adding over an existing mapping of our own is the renew. `Add` on
        // `HNetCfg.NATUPnP` also refreshes the lease when the mapping exists,
        // so the port is not removed first (that would leave a window with no
        // mapping if the add then failed).
        let script = format!(
            "{} try {{ $e=$m.Add({port},'TCP',{port},'{ip}',$true,'{description}'); if ($null -eq $e) {{ [Console]::Error.WriteLine('路由器拒绝了端口映射'); exit 3 }}; $wan=$e.ExternalIPAddress; Write-Output ('ok|' + $wan) }} catch {{ [Console]::Error.WriteLine('添加失败：' + $_.Exception.Message); exit 3 }}",
            collection_preamble(),
            port = target.port,
            ip = target.local_ip,
            description = description,
        );
        let output = run_powershell(&script)?;
        let line = output.lines().last().unwrap_or("").trim();
        let Some(wan) = line.strip_prefix("ok|") else {
            return Err(line.to_string());
        };
        Ok(wan.trim().to_string())
    }

    /// Whether the mapping exists with the right internal target.
    pub fn mapping_exists(target: &MappingTarget) -> Result<bool, String> {
        let script = format!(
            "{} $found=$false; foreach ($e in $m) {{ try {{ if ($e.ExternalPort -eq {port} -and $e.Protocol -eq 'TCP' -and $e.InternalPort -eq {port} -and $e.InternalClient -eq '{ip}') {{ $found=$true }} }} catch {{}} }}; if ($found) {{ Write-Output 'yes' }} else {{ Write-Output 'no' }}",
            collection_preamble(),
            port = target.port,
            ip = target.local_ip,
        );
        let output = run_powershell(&script)?;
        match output.lines().last().unwrap_or("").trim() {
            "yes" => Ok(true),
            "no" => Ok(false),
            other if other.is_empty() => Err("检查端口映射时 PowerShell 没有回答".to_string()),
            other => Err(format!("检查端口映射时路由器回答意外：{other}")),
        }
    }

    /// Remove `TCP <port>` if present.
    pub fn remove_mapping(target: &MappingTarget) -> Result<(), String> {
        let script = format!(
            "{} try {{ $m.Remove({port},'TCP') }} catch {{ }}; Write-Output 'ok'",
            collection_preamble(),
            port = target.port,
        );
        run_powershell(&script).map(|_| ())
    }

    /// The LAN address that reaches the default gateway, and that gateway, as
    /// the reference script reads it (`Win32_NetworkAdapterConfiguration`).
    pub fn probe_host_network() -> Option<HostNetwork> {
        let script = "$ErrorActionPreference='SilentlyContinue'; $w=Get-WmiObject Win32_NetworkAdapterConfiguration | Where-Object { $_.IPEnabled -and $_.DefaultIPGateway } | Select-Object -First 1; if ($w) { $ip=$w.IPAddress | Where-Object { $_ -match '^\\d+\\.\\d+\\.\\d+\\.\\d+$' } | Select-Object -First 1; $gw=$w.DefaultIPGateway | Where-Object { $_ -match '^\\d+\\.\\d+\\.\\d+\\.\\d+$' } | Select-Object -First 1; if ($ip -or $gw) { Write-Output ([string]$ip + '|' + [string]$gw) } }";
        let output = run_powershell(script).ok()?;
        let line = output
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())?;
        let (ip, gateway) = line.split_once('|')?;
        let local_ip = ip.trim().parse::<Ipv4Addr>().ok();
        let gateway = gateway.trim().parse::<Ipv4Addr>().ok();
        (local_ip.is_some() || gateway.is_some()).then_some(HostNetwork { local_ip, gateway })
    }

    impl UpnpBackend for WindowsNatUpnp {
        fn name(&self) -> &'static str {
            "windows-natupnp"
        }
        fn add(&self, target: &MappingTarget) -> Result<MappingAdded, String> {
            add_mapping(target).map(|external_ip| MappingAdded {
                external_ip: (!external_ip.is_empty()).then_some(external_ip),
            })
        }
        fn exists(&self, target: &MappingTarget) -> Result<bool, String> {
            mapping_exists(target)
        }
        fn remove(&self, target: &MappingTarget) -> Result<(), String> {
            remove_mapping(target)
        }
    }
}

/// Minimum spacing between existence checks, so a tiny verify interval from a
/// caller cannot hammer the router.
const MIN_VERIFY: Duration = Duration::from_secs(10);

/// Render the status as JSON for `/v1/debug`.
pub fn status_json(status: &UpnpStatus) -> Value {
    serde_json::to_value(status).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::{
        HostNetwork, MappingAdded, MappingDecision, MappingTarget, UpnpBackend, UpnpOrchestrator,
        UpnpPolicy, decide, parse_proc_net_route,
    };
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const LOCAL: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 100);
    const GATEWAY: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    #[derive(Default)]
    struct FakeState {
        added: Vec<MappingTarget>,
        removed: Vec<MappingTarget>,
        exists_calls: usize,
        fail_add: bool,
        fail_exists: bool,
        fail_remove: bool,
        exists: bool,
        external_ip: Option<String>,
    }

    #[derive(Clone, Default)]
    struct FakeBackend {
        state: Arc<Mutex<FakeState>>,
        adds: Arc<AtomicUsize>,
        supported: Arc<AtomicBool>,
    }

    impl FakeBackend {
        fn new() -> Self {
            let backend = Self::default();
            backend.state.lock().unwrap().exists = true;
            backend.supported.store(true, Ordering::SeqCst);
            backend
        }
        fn with_external(ip: &str) -> Self {
            let backend = Self::new();
            backend.state.lock().unwrap().external_ip = Some(ip.to_string());
            backend
        }
        fn failing_add() -> Self {
            let backend = Self::new();
            backend.state.lock().unwrap().fail_add = true;
            backend
        }
        fn set_exists(&self, value: bool) {
            self.state.lock().unwrap().exists = value;
        }
        fn snapshot(&self) -> (Vec<MappingTarget>, Vec<MappingTarget>, usize) {
            let state = self.state.lock().unwrap();
            (
                state.added.clone(),
                state.removed.clone(),
                state.exists_calls,
            )
        }
    }

    impl UpnpBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn supported(&self) -> bool {
            self.supported.load(Ordering::SeqCst)
        }
        fn add(&self, target: &MappingTarget) -> Result<MappingAdded, String> {
            self.adds.fetch_add(1, Ordering::SeqCst);
            let mut state = self.state.lock().unwrap();
            if state.fail_add {
                return Err("router said no".to_string());
            }
            state.added.push(target.clone());
            state.exists = true;
            Ok(MappingAdded {
                external_ip: state.external_ip.clone(),
            })
        }
        fn exists(&self, _target: &MappingTarget) -> Result<bool, String> {
            let mut state = self.state.lock().unwrap();
            state.exists_calls += 1;
            if state.fail_exists {
                return Err("no answer".to_string());
            }
            Ok(state.exists)
        }
        fn remove(&self, target: &MappingTarget) -> Result<(), String> {
            let mut state = self.state.lock().unwrap();
            if state.fail_remove {
                return Err("remove failed".to_string());
            }
            state.removed.push(target.clone());
            Ok(())
        }
    }

    fn needed_network() -> Option<HostNetwork> {
        Some(HostNetwork {
            local_ip: Some(LOCAL),
            gateway: Some(GATEWAY),
        })
    }

    fn policy() -> UpnpPolicy {
        let mut policy = UpnpPolicy::new(true, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 57223);
        policy.lease_seconds = 3600;
        policy.verify_interval = Duration::from_secs(60);
        policy
    }

    #[test]
    fn a_nat_behind_a_router_with_a_private_address_needs_mapping() {
        assert_eq!(
            decide(true, IpAddr::V4(Ipv4Addr::UNSPECIFIED), needed_network()),
            MappingDecision::Needed {
                local_ip: LOCAL,
                gateway: GATEWAY,
            }
        );
        // An explicit LAN address on the bind is the target, not the probed one.
        let other = Ipv4Addr::new(10, 0, 1, 20);
        assert_eq!(
            decide(true, IpAddr::V4(other), needed_network()),
            MappingDecision::Needed {
                local_ip: other,
                gateway: GATEWAY,
            }
        );
    }

    #[test]
    fn mapping_is_not_needed_for_loopback_public_or_gatewayless_hosts() {
        // Only loopback: nothing outside this machine can reach the bridge.
        assert_eq!(
            decide(true, IpAddr::V4(Ipv4Addr::LOCALHOST), needed_network()),
            MappingDecision::LoopbackOnly
        );
        // The user turned it off.
        assert_eq!(
            decide(false, IpAddr::V4(Ipv4Addr::UNSPECIFIED), needed_network()),
            MappingDecision::Disabled
        );
        // Public address: directly reachable, no NAT.
        let public = HostNetwork {
            local_ip: Some(Ipv4Addr::new(8, 8, 4, 4)),
            gateway: Some(GATEWAY),
        };
        let decision = decide(true, IpAddr::V4(Ipv4Addr::UNSPECIFIED), Some(public));
        assert!(
            matches!(decision, MappingDecision::DirectlyReachable { .. }),
            "{decision:?}"
        );
        // No default gateway: the machine is on the LAN and directly reachable.
        let no_gateway = HostNetwork {
            local_ip: Some(LOCAL),
            gateway: None,
        };
        assert!(matches!(
            decide(true, IpAddr::V4(Ipv4Addr::UNSPECIFIED), Some(no_gateway)),
            MappingDecision::DirectlyReachable { .. }
        ));
        // The gateway is this machine itself.
        let self_gateway = HostNetwork {
            local_ip: Some(LOCAL),
            gateway: Some(LOCAL),
        };
        assert!(matches!(
            decide(true, IpAddr::V4(Ipv4Addr::UNSPECIFIED), Some(self_gateway)),
            MappingDecision::DirectlyReachable { .. }
        ));
        // Carrier-grade NAT (100.64.0.0/10) is behind a router too.
        let cgnat = HostNetwork {
            local_ip: Some(Ipv4Addr::new(100, 70, 1, 5)),
            gateway: Some(GATEWAY),
        };
        assert!(matches!(
            decide(true, IpAddr::V4(Ipv4Addr::UNSPECIFIED), Some(cgnat)),
            MappingDecision::Needed { .. }
        ));
        // Unknown network: skipped with a reason, not a crash.
        assert!(matches!(
            decide(true, IpAddr::V4(Ipv4Addr::UNSPECIFIED), None),
            MappingDecision::Unknown { .. }
        ));
    }

    #[test]
    fn a_needed_mapping_is_added_renewed_before_expiry_and_removed_on_stop() {
        let backend = FakeBackend::with_external("10.0.90.75");
        let observed = backend.clone();
        let mut orchestrator = UpnpOrchestrator::new(policy(), Box::new(backend), needed_network);
        assert_eq!(orchestrator.status().state, "pending");
        assert_eq!(
            orchestrator.status().local_ip.as_deref(),
            Some("192.168.1.100")
        );
        assert_eq!(
            orchestrator.status().gateway.as_deref(),
            Some("192.168.1.1")
        );

        // First tick adds TCP 57223 -> 192.168.1.100 with the OCD description.
        assert!(orchestrator.tick(Duration::ZERO));
        let status = orchestrator.status();
        assert_eq!(status.state, "mapped");
        assert_eq!(status.port, Some(57223));
        assert_eq!(status.description.as_deref(), Some("OCD-57223"));
        assert_eq!(status.external_ip.as_deref(), Some("10.0.90.75"));
        let (added, removed, _) = observed.snapshot();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].local_ip, LOCAL);
        assert_eq!(added[0].port, 57223);
        assert_eq!(added[0].description, "OCD-57223");
        assert!(removed.is_empty());

        // Before the lease runs out and before the verify interval: nothing.
        assert!(!orchestrator.tick(Duration::from_secs(30)));
        assert_eq!(observed.snapshot().0.len(), 1);

        // At the verify interval the mapping is still there: no new add.
        assert!(!orchestrator.tick(Duration::from_secs(61)));
        assert_eq!(observed.snapshot().0.len(), 1);
        assert_eq!(observed.snapshot().2, 1);

        // Just before the lease expires: renew.
        assert!(orchestrator.tick(Duration::from_secs(3599)));
        let status = orchestrator.status();
        assert_eq!(status.state, "mapped");
        assert_eq!(status.renewals, 1);
        assert_eq!(observed.snapshot().0.len(), 2);

        // Stop withdraws the mapping from the router.
        orchestrator.stop(Duration::from_secs(3600));
        let status = orchestrator.status();
        assert_eq!(status.state, "stopped");
        let (_, removed, _) = observed.snapshot();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].port, 57223);
    }

    #[test]
    fn a_mapping_deleted_on_the_router_is_rebuilt() {
        let backend = FakeBackend::new();
        let observed = backend.clone();
        let mut orchestrator = UpnpOrchestrator::new(policy(), Box::new(backend), needed_network);
        orchestrator.tick(Duration::ZERO);
        assert_eq!(observed.snapshot().0.len(), 1);

        // The router lost the mapping (reboot, or someone removed it).
        observed.set_exists(false);
        let changed = orchestrator.tick(Duration::from_secs(61));
        assert!(changed);
        let status = orchestrator.status();
        assert_eq!(status.state, "mapped");
        assert_eq!(status.rebuilds, 1);
        assert_eq!(observed.snapshot().0.len(), 2);
        assert_eq!(observed.snapshot().2, 1);
    }

    #[test]
    fn a_failing_router_does_not_stop_the_bridge_and_backs_off() {
        let backend = FakeBackend::failing_add();
        let observed = backend.clone();
        let mut orchestrator = UpnpOrchestrator::new(policy(), Box::new(backend), needed_network);
        assert!(orchestrator.tick(Duration::ZERO));
        let status = orchestrator.status();
        assert_eq!(status.state, "retrying");
        assert_eq!(status.failures, 1);
        assert!(status.detail.contains("桥照常工作"), "{}", status.detail);
        assert!(
            status.detail.contains("router said no"),
            "{}",
            status.detail
        );
        assert_eq!(observed.adds.load(Ordering::SeqCst), 1);

        // Within the first backoff window (10s) nothing is retried.
        assert!(!orchestrator.tick(Duration::from_secs(5)));
        assert_eq!(observed.adds.load(Ordering::SeqCst), 1);
        // After it, a retry is made and the wait doubles (20s).
        assert!(orchestrator.tick(Duration::from_secs(10)));
        assert_eq!(observed.adds.load(Ordering::SeqCst), 2);
        assert_eq!(orchestrator.status().failures, 2);
        assert!(!orchestrator.tick(Duration::from_secs(20)));
        assert!(orchestrator.tick(Duration::from_secs(30)));
        assert_eq!(observed.adds.load(Ordering::SeqCst), 3);
        // Stopping while failing still returns promptly; if an earlier attempt
        // may have reached the router after a timeout, it is removed by name.
        let backend = FakeBackend::failing_add();
        let observed = backend.clone();
        let mut orchestrator = UpnpOrchestrator::new(policy(), Box::new(backend), needed_network);
        orchestrator.tick(Duration::ZERO);
        orchestrator.stop(Duration::from_secs(1));
        assert_eq!(orchestrator.status().state, "stopped");
        assert_eq!(observed.snapshot().1.len(), 1);
    }

    #[test]
    fn a_disabled_or_unsupported_platform_never_calls_the_backend() {
        let backend = FakeBackend::new();
        let observed = backend.clone();
        let mut disabled = UpnpPolicy::new(false, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 57223);
        disabled.enabled = false;
        let mut orchestrator = UpnpOrchestrator::new(disabled, Box::new(backend), needed_network);
        assert_eq!(orchestrator.status().state, "disabled");
        assert!(!orchestrator.tick(Duration::from_secs(1000)));
        assert_eq!(observed.adds.load(Ordering::SeqCst), 0);

        let backend = FakeBackend::new();
        backend.supported.store(false, Ordering::SeqCst);
        let observed = backend.clone();
        let mut orchestrator = UpnpOrchestrator::new(policy(), Box::new(backend), needed_network);
        assert_eq!(orchestrator.status().state, "unsupported");
        assert!(!orchestrator.tick(Duration::from_secs(1000)));
        assert_eq!(observed.adds.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_loopback_bridge_reports_not_needed_and_does_not_map() {
        let backend = FakeBackend::new();
        let observed = backend.clone();
        let policy = UpnpPolicy::new(true, IpAddr::V4(Ipv4Addr::LOCALHOST), 57223);
        let mut orchestrator = UpnpOrchestrator::new(policy, Box::new(backend), needed_network);
        assert_eq!(orchestrator.status().state, "not_needed");
        assert!(
            orchestrator.status().detail.contains("回环"),
            "{}",
            orchestrator.status().detail
        );
        assert!(!orchestrator.tick(Duration::from_secs(100)));
        assert_eq!(observed.adds.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn linux_route_table_parsing_finds_the_default_gateway() {
        let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";
        // Gateway bytes in /proc/net/route are little-endian: 01 01 A8 C0 = 192.168.1.1.
        assert_eq!(
            parse_proc_net_route(table),
            Some(Ipv4Addr::new(192, 168, 1, 1))
        );
        assert_eq!(parse_proc_net_route("Iface\tDestination\n"), None);
        // A row that is not up is not a gateway.
        let down = "eth0\t00000000\t0101A8C0\t0002\t0\t0\t0\t00000000\t0\t0\t0\n";
        assert_eq!(parse_proc_net_route(down), None);
    }
}
