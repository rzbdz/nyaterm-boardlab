//! The serial bridge: the console service a boardlab lab wears, over `SerialHub`.
//!
//! It speaks the fixed HTTP API boardlab's console lab documents
//! (`docs/backends/console` in boardlab): list ports, stream one port's console as
//! newline-delimited JSON (a `hello`, an optional `history`, `o` output frames, a
//! final `lost`), take input as a POST, and answer health. Every read is a
//! `SerialHub` subscription, so the bridge and the desktop's own terminal tabs read
//! the **same** device through one owner — boardlab remote and a person at the
//! nyaterm window see one console.
//!
//! On top of the documented API it adds a small *presence* extension: a remote
//! client that is looking at or typing on a port says who it is
//! (`PUT /v1/ports/<port>/presence`, `DELETE ...`), and the desktop shows that on
//! its serial panel — "boardlab: alice is using this port" — the way boardlab's web
//! page warns about a held lock. Presence is advisory: it never blocks a local
//! writer.
//!
//! The crate is UI-independent, like `nyaterm-mcp-host`: desktop owns the settings,
//! the listener lifecycle and the presence display; this crate owns the wire.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use nyaterm_transport::SerialSessionConfig;
use nyaterm_transport::serial_hub::{SerialHub, SerialHubEvent};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub mod upnp;

/// The bearer token header boardlab's console-lab contract uses (§3).
pub const CONSOLE_TOKEN_HEADER: &str = "x-console-token";
/// How a remote client says who it is.
pub const PRESENCE_HEADER: &str = "x-nyaterm-presence";
/// The presence entry a `DELETE` withdraws (`PUT` returned it).
pub const PRESENCE_ID_HEADER: &str = "x-nyaterm-presence-id";

/// A remote reader whose console stream is open is refreshed this often (and on
/// every output frame), so a busy or idle stream stays listed.
const PRESENCE_HEARTBEAT: Duration = Duration::from_secs(10);
/// How many history lines a `?history=1` open returns by default.
const HISTORY_LINES: usize = 2000;
/// A presence entry without a heartbeat for this long is forgotten.
const PRESENCE_TTL: Duration = Duration::from_secs(30);

type Body = BoxBody<Bytes, std::io::Error>;

/// What the bridge answers on `/v1/health`.
#[derive(Debug, Clone, Serialize)]
pub struct BridgeHealth {
    pub ok: bool,
    pub service: &'static str,
    pub version: String,
    /// The lab contract's `hosts`; this service fronts one machine.
    pub hosts: usize,
    pub ports: usize,
    pub detail: String,
}

/// One remote holder of a port, as the desktop shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PresenceEntry {
    pub id: String,
    /// Who it is, for a person (`boardlab: alice`, `远程（在看）`).
    pub label: String,
    /// Typing (may interleave with local input) or only watching.
    pub typing: bool,
    #[serde(skip)]
    pub seen: Option<Instant>,
}

/// Where and how the bridge listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeBind {
    pub addr: IpAddr,
    /// 0 asks the OS for a free port (the bound one is in `BridgeEndpoint`).
    pub port: u16,
    /// A bearer token every request must carry. Empty: no authentication.
    pub token: String,
    /// The machine's title, as `GET /v1/hosts` shows it.
    pub host_title: String,
    /// Port ids as a person renamed them (`COM3` → `bench-a`), for display and
    /// board binding; the hardware name stays the id.
    pub aliases: HashMap<String, String>,
    /// Where this program writes its own diagnostics log, so `/v1/debug/log`
    /// can hand it back without the remote side knowing the machine's layout.
    pub log_dir: Option<std::path::PathBuf>,
    /// Ask the router for a UPnP port mapping to this bridge when the machine
    /// is behind NAT and the bridge is reachable from the LAN.
    pub upnp_enabled: bool,
}

impl Default for BridgeBind {
    fn default() -> Self {
        Self {
            addr: IpAddr::from([127, 0, 0, 1]),
            port: 0,
            token: String::new(),
            host_title: "nyaterm".to_string(),
            aliases: HashMap::new(),
            log_dir: None,
            upnp_enabled: upnp::SETTING_DEFAULT,
        }
    }
}

/// Where a running bridge is reachable.
#[derive(Debug, Clone)]
pub struct BridgeEndpoint {
    pub addr: SocketAddr,
    pub host_title: String,
}

/// A running bridge. Dropping it stops the listener.
pub struct SerialBridge {
    cancel: CancellationToken,
    endpoint: BridgeEndpoint,
    presence: Arc<PresenceBook>,
    stopped: Arc<AtomicBool>,
    bind: Arc<Mutex<BridgeBind>>,
    alias_requests: Arc<Mutex<Vec<(String, String)>>>,
    upnp_status: Arc<Mutex<upnp::UpnpStatus>>,
    upnp_stop: Arc<AtomicBool>,
    upnp_done: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
}

impl SerialBridge {
    pub fn endpoint(&self) -> &BridgeEndpoint {
        &self.endpoint
    }

    pub fn is_running(&self) -> bool {
        !self.stopped.load(Ordering::Relaxed)
    }

    /// The ports someone remote is using right now, by port id.
    pub fn presence(&self) -> HashMap<String, Vec<PresenceEntry>> {
        self.presence.live()
    }

    /// The presence book, shared so a host can keep reading it after a restart.
    pub fn presence_handle(&self) -> Arc<PresenceBook> {
        Arc::clone(&self.presence)
    }

    /// Renames remote clients asked for since the last call, as
    /// `(port id or "@host", new name)`. The desktop owns the settings; it
    /// drains this and saves them.
    pub fn take_alias_requests(&self) -> Vec<(String, String)> {
        let mut requests = self
            .alias_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *requests)
    }

    /// Update the token/aliases of a running bridge without rebinding.
    pub fn update(&self, bind: BridgeBind) {
        // The service reads these through the shared slot; the listener address is
        // fixed at start, so a new address takes a restart.
        if let Ok(mut slot) = self.bind.lock() {
            *slot = bind;
        }
    }

    /// The UPnP port-mapping state, for `/v1/debug` and the desktop panel.
    pub fn upnp_status(&self) -> upnp::UpnpStatus {
        self.upnp_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Stop the listener and the UPnP supervisor. The mapping is withdrawn by
    /// the supervisor thread; this waits briefly for that to happen (a router
    /// call has its own timeout).
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.cancel.cancel();
        self.upnp_stop.store(true, Ordering::Relaxed);
        if let Ok(mut done) = self.upnp_done.lock()
            && let Some(receiver) = done.take()
        {
            let _ = receiver.recv_timeout(Duration::from_secs(4));
        }
    }
}

impl Drop for SerialBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Bind and start serving. The listener is bound before this returns, so the
/// endpoint is real; the accept loop runs detached on the caller's runtime.
pub async fn start(hub: SerialHub, bind: BridgeBind) -> std::io::Result<SerialBridge> {
    let listener = TcpListener::bind((bind.addr, bind.port)).await?;
    let addr = listener.local_addr()?;
    let endpoint = BridgeEndpoint {
        addr,
        host_title: bind.host_title.clone(),
    };
    let cancel = CancellationToken::new();
    let presence = Arc::new(PresenceBook::default());
    let stopped = Arc::new(AtomicBool::new(false));
    let bind_slot = Arc::new(Mutex::new(bind));

    let alias_requests = Arc::new(Mutex::new(Vec::new()));
    // UPnP port mapping runs on its own thread: it may call the router for up
    // to a few seconds, which must never hold up the listener or the desktop's
    // reconcile. The policy starts from the bind values; the bound port (when
    // the OS chose one) is the real target.
    let upnp_enabled = bind_slot
        .lock()
        .map(|bind| bind.upnp_enabled)
        .unwrap_or(upnp::SETTING_DEFAULT);
    let upnp_policy = upnp::UpnpPolicy::new(upnp_enabled, addr.ip(), addr.port());
    let upnp_status = Arc::new(Mutex::new(upnp::UpnpStatus::initial(&upnp_policy)));
    let upnp_stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let upnp_done = Arc::new(Mutex::new(Some(done_rx)));
    if upnp_enabled {
        let status_slot = Arc::clone(&upnp_status);
        let stop_flag = Arc::clone(&upnp_stop);
        let policy = upnp_policy.clone();
        // A plain thread rather than `spawn_blocking`: a router call can take
        // seconds, and dropping the bridge's runtime must not wait for it (the
        // desktop stops the bridge on the UI thread). The thread is detached;
        // `stop` waits for it only as long as it is quick to finish.
        let spawned = std::thread::Builder::new()
            .name("nyaterm-upnp".to_string())
            .spawn(move || {
                run_upnp_supervisor(policy, status_slot, stop_flag);
                let _ = done_tx.try_send(());
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start the UPnP supervisor thread");
            if let Ok(mut status) = upnp_status.lock() {
                status.state = "retrying".to_string();
                status.detail = format!("起不了 UPnP 线程（桥照常工作）：{error}");
            }
        }
    } else {
        let _ = done_tx.try_send(());
    }
    let service = Service {
        hub,
        bind: Arc::clone(&bind_slot),
        presence: Arc::clone(&presence),
        endpoint: endpoint.clone(),
        alias_requests: Arc::clone(&alias_requests),
        upnp_status: Arc::clone(&upnp_status),
    };
    let accept_cancel = cancel.clone();
    let accept_stopped = Arc::clone(&stopped);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = accept_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let service = service.clone();
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |request| {
                                    let service = service.clone();
                                    async move { Ok::<_, Infallible>(service.handle(request).await) }
                                }),
                            )
                            .await;
                    });
                }
            }
        }
        accept_stopped.store(true, Ordering::Relaxed);
    });

    Ok(SerialBridge {
        cancel,
        endpoint,
        presence,
        stopped,
        bind: bind_slot,
        alias_requests,
        upnp_status,
        upnp_stop,
        upnp_done,
    })
}

/// The UPnP supervisor loop: decide whether a mapping is needed, add it,
/// renew/verify it on the orchestrator's schedule, withdraw it on stop.
fn run_upnp_supervisor(
    policy: upnp::UpnpPolicy,
    status: Arc<Mutex<upnp::UpnpStatus>>,
    stop: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let mut orchestrator =
        upnp::UpnpOrchestrator::new(policy, upnp::platform_backend(), upnp::probe_host_network);
    let publish = |orchestrator: &upnp::UpnpOrchestrator| {
        if let Ok(mut slot) = status.lock() {
            *slot = orchestrator.status();
        }
    };
    publish(&orchestrator);
    tracing::info!(
        state = %orchestrator.status().state,
        detail = %orchestrator.status().detail,
        "upnp port mapping"
    );
    loop {
        if stop.load(Ordering::Relaxed) {
            orchestrator.stop(started.elapsed());
            publish(&orchestrator);
            let final_status = orchestrator.status();
            tracing::info!(state = %final_status.state, detail = %final_status.detail, "upnp port mapping stopped");
            break;
        }
        if orchestrator.tick(started.elapsed()) {
            publish(&orchestrator);
            let current = orchestrator.status();
            tracing::info!(state = %current.state, detail = %current.detail, "upnp port mapping");
        }
        std::thread::sleep(upnp::TICK);
    }
}

#[derive(Clone)]
struct Service {
    hub: SerialHub,
    bind: Arc<Mutex<BridgeBind>>,
    presence: Arc<PresenceBook>,
    endpoint: BridgeEndpoint,
    alias_requests: Arc<Mutex<Vec<(String, String)>>>,
    upnp_status: Arc<Mutex<upnp::UpnpStatus>>,
}

impl Service {
    async fn handle(&self, request: Request<Incoming>) -> Response<Body> {
        match self.route(request).await {
            Ok(response) => response,
            Err(failure) => failure.into_response(),
        }
    }

    fn bind(&self) -> BridgeBind {
        self.bind
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn route(&self, request: Request<Incoming>) -> Result<Response<Body>, Failure> {
        let bind = self.bind();
        if !bind.token.is_empty() {
            // `PUT /v1/aliases` is the one write a lab makes without the bearer
            // token: it is a display name, it writes nothing to disk by itself,
            // and boardlab's lab settings do not carry the bridge's token for it.
            // The listening address is the trust boundary, as with console reads.
            let alias_put =
                request.method() == Method::PUT && request.uri().path() == "/v1/aliases";
            // The console-lab contract sends `X-Console-Token: <token>`; the
            // desktop's own tooling and tests also send `Authorization: Bearer`.
            // Either carries the same shared token.
            let console_token = request
                .headers()
                .get(CONSOLE_TOKEN_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::trim);
            let bearer = request
                .headers()
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "));
            let authorized =
                console_token == Some(bind.token.as_str()) || bearer == Some(bind.token.as_str());
            if !alias_put && !authorized {
                return Err(Failure::status(StatusCode::UNAUTHORIZED, "token 不对"));
            }
        }
        let path = request.uri().path().to_string();
        let query = request.uri().query().unwrap_or_default().to_string();
        // A port id is an OS device path (`/dev/ttyUSB0`), so it is percent-encoded
        // in the URL and may itself contain `/`. Segments are percent-decoded here;
        // a port segment is always the fourth one.
        let raw: Vec<&str> = path.trim_matches('/').split('/').collect();
        let segments: Vec<String> = raw.iter().map(|segment| percent_decode(segment)).collect();
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        match (request.method(), segments.as_slice()) {
            (&Method::GET, ["v1", "health"]) => Ok(self.health()),
            (&Method::GET, ["v1", "hosts"]) => Ok(self.hosts()),
            (&Method::GET, ["v1", "ports"]) => Ok(self.ports(bind.clone()).await),
            (&Method::GET, ["v1", "ports", port, "console"]) => {
                self.console(request, port, query.contains("history=1"), &bind)
                    .await
            }
            (&Method::GET, ["v1", "ports", port, "logs"]) => {
                Self::port_logs(port, &query, &bind).await
            }
            (&Method::POST, ["v1", "ports", port, "input"]) => self.input(request, port).await,
            (&Method::PUT, ["v1", "aliases"]) => self.set_aliases(request).await,
            (&Method::GET, ["v1", "debug"]) => Ok(self.debug(&bind)),
            (&Method::GET, ["v1", "debug", "log"]) => self.debug_log(&bind, &query),
            (&Method::PUT, ["v1", "ports", port, "presence"]) => self.announce(request, port).await,
            (&Method::GET, ["v1", "ports", port, "presence"]) => Ok(self.presence_of(port)),
            (&Method::DELETE, ["v1", "ports", port, "presence"]) => {
                self.withdraw(request, port);
                Ok(Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(empty())
                    .expect("empty response"))
            }
            _ => Err(Failure::status(
                StatusCode::NOT_FOUND,
                format!("没有 {path}"),
            )),
        }
    }

    /// `PUT /v1/aliases` with `{ "<port id>": "<name>", … }`: a remote side names
    /// this machine (`"@host"`) or one of its ports (boardlab's slot name), applied
    /// to the running bind and queued for the desktop, which saves the settings.
    /// It never renames a boardlab board.
    async fn set_aliases(&self, request: Request<Incoming>) -> Result<Response<Body>, Failure> {
        let body = request
            .into_body()
            .collect()
            .await
            .map_err(|error| Failure::status(StatusCode::BAD_REQUEST, error.to_string()))?
            .to_bytes();
        let wanted: HashMap<String, String> = serde_json::from_slice(&body).map_err(|error| {
            Failure::status(
                StatusCode::BAD_REQUEST,
                format!("别名不是 {{串口: 名字}}：{error}"),
            )
        })?;
        let mut applied = HashMap::new();
        for (port, name) in wanted {
            let port = port.trim().to_string();
            let name = name.trim().to_string();
            if port.is_empty() || name.is_empty() {
                continue;
            }
            if port == "@host" {
                // A lab's name for this machine: the title `GET /v1/hosts` (and
                // so boardlab's page) shows.
                if let Ok(mut bind) = self.bind.lock() {
                    bind.host_title = name.clone();
                }
            } else if let Ok(mut bind) = self.bind.lock() {
                bind.aliases.insert(port.clone(), name.clone());
            }
            applied.insert(port.clone(), name.clone());
            if let Ok(mut requests) = self.alias_requests.lock() {
                requests.push((port, name));
            }
        }
        Ok(json(
            StatusCode::OK,
            &serde_json::json!({ "aliases": applied }),
        ))
    }

    /// `GET /v1/debug`: what the bridge is, what the hub holds, who is remote.
    /// Deliberately JSON a person can paste: this is the surface a remote
    /// engineer debugs a Windows machine with, where no shell is available.
    fn debug(&self, bind: &BridgeBind) -> Response<Body> {
        let ports: Vec<serde_json::Value> = self
            .hub
            .states()
            .into_iter()
            .map(|state| {
                serde_json::json!({
                    "port": state.port_name,
                    "alias": bind.aliases.get(&state.port_name),
                    "open": state.open,
                    "baud": state.baud_rate,
                    "subscribers": state.subscribers,
                    "note": state.note,
                    "detail": state.detail,
                })
            })
            .collect();
        let presence: HashMap<String, Vec<PresenceEntry>> = self
            .presence
            .live()
            .into_iter()
            .map(|(port, entries)| {
                (
                    port,
                    entries
                        .into_iter()
                        .map(|mut entry| {
                            entry.seen = None;
                            entry
                        })
                        .collect(),
                )
            })
            .collect();
        let upnp = self
            .upnp_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        json(
            StatusCode::OK,
            &serde_json::json!({
                "service": "nyaterm-serial-bridge",
                "version": env!("CARGO_PKG_VERSION"),
                "addr": self.endpoint.addr.to_string(),
                "host_title": if bind.host_title.trim().is_empty() {
                    self.endpoint.host_title.clone()
                } else {
                    bind.host_title.clone()
                },
                "token": if bind.token.is_empty() { "none" } else { "set" },
                "log_dir": bind.log_dir.as_ref().map(|dir| dir.display().to_string()),
                "serial_log_dir": bind.log_dir.as_ref().map(|dir| {
                    nyaterm_transport::serial_log::serial_log_root(dir)
                        .display()
                        .to_string()
                }),
                "ports": ports,
                "presence": presence,
                "upnp": upnp,
            }),
        )
    }

    /// `GET /v1/debug/log?lines=N&file=<name>`: the tail of this program's own
    /// diagnostics log. The newest day's file by default; `file` picks one of
    /// the names `GET /v1/debug` lists. Remote debugging without a shell.
    fn debug_log(&self, bind: &BridgeBind, query: &str) -> Result<Response<Body>, Failure> {
        let Some(dir) = bind.log_dir.as_ref() else {
            return Err(Failure::status(
                StatusCode::NOT_FOUND,
                "这个程序没有配置日志目录",
            ));
        };
        let mut lines = 400usize;
        let mut wanted_file: Option<String> = None;
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("lines=") {
                lines = value.parse::<usize>().unwrap_or(lines).clamp(1, 5000);
            } else if let Some(value) = pair.strip_prefix("file=") {
                let name = percent_decode(value);
                if !name.is_empty() && !name.contains(['/', '\\']) {
                    wanted_file = Some(name);
                }
            }
        }
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .map_err(|error| {
                Failure::status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("读日志目录失败：{error}"),
                )
            })?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
            .collect();
        files.sort();
        let listing: Vec<String> = files
            .iter()
            .filter_map(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string)
            })
            .collect();
        let file = match wanted_file {
            Some(name) => dir.join(name),
            None => files
                .last()
                .cloned()
                .ok_or_else(|| Failure::status(StatusCode::NOT_FOUND, "日志目录里还没有文件"))?,
        };
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string);
        let tail = read_tail(&file, lines, 2 * 1024 * 1024).map_err(|error| {
            Failure::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("读日志失败：{error}"),
            )
        })?;
        Ok(json(
            StatusCode::OK,
            &serde_json::json!({
                "file": name,
                "files": listing,
                "lines": tail,
            }),
        ))
    }

    fn health(&self) -> Response<Body> {
        json(
            StatusCode::OK,
            &BridgeHealth {
                ok: true,
                service: "nyaterm-serial-bridge",
                version: env!("CARGO_PKG_VERSION").to_string(),
                hosts: 1,
                ports: self.hub.states().len(),
                detail: String::new(),
            },
        )
    }

    fn hosts(&self) -> Response<Body> {
        // The title follows a remote rename; the endpoint's copy is the start.
        let title = self
            .bind
            .lock()
            .map(|bind| bind.host_title.clone())
            .unwrap_or_default();
        let title = if title.trim().is_empty() {
            self.endpoint.host_title.clone()
        } else {
            title
        };
        json(
            StatusCode::OK,
            &serde_json::json!({ "hosts": [{ "id": "nyaterm", "title": title }] }),
        )
    }

    async fn ports(&self, bind: BridgeBind) -> Response<Body> {
        let known: HashMap<String, _> = self
            .hub
            .states()
            .into_iter()
            .map(|state| (state.port_name.clone(), state))
            .collect();
        // Enumerate the machine, not only the ports already open: a lab lists its
        // boards before anyone attaches. Enumeration touches the OS device stack
        // (slow on Windows when a USB adapter is unplugging), so it runs on the
        // blocking pool rather than on the bridge's request runtime, where it
        // would stall every console stream and health check until it finished.
        let listed = tokio::task::spawn_blocking(|| {
            nyaterm_transport::SessionManager::new()
                .list_serial_ports()
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        let mut ports = Vec::new();
        for info in listed {
            let state = known.get(&info.port_name);
            ports.push(serde_json::json!({
                "id": info.port_name,
                "device": info.port_name,
                "alias": bind.aliases.get(&info.port_name),
                "baud": state.map_or(115_200, |state| state.baud_rate),
                "state": match state {
                    Some(state) if state.open => "open",
                    Some(state) if state.note.is_some() => "error",
                    _ => "closed",
                },
                // The lab contract's `usb` is the USB path (`usb:1-2.3`), which
                // this service does not resolve; `uid` carries the adapter identity.
                "usb": serde_json::Value::Null,
                // A stable identity across re-enumeration: the same adapter keeps its
                // USB serial number (some boards' bridges report the model there, so
                // the port name is the last fallback). `id` stays the port name.
                "uid": device_identity(&info),
                "detail": info.detail(),
                "note": state.and_then(|state| state.note.clone()),
                "subscribers": state.map_or(0, |state| state.subscribers),
            }));
        }
        json(StatusCode::OK, &serde_json::json!({ "ports": ports }))
    }

    /// `GET /v1/ports/<port>/logs`: the port's saved day logs, queried as
    /// boardlab's optional log capability asks (`meta`, `at` windows, `grep`/
    /// `regex`/`since`/`until`/`hits`, `fromLine`, `marks` and `boot=N`).
    ///
    /// Reading the day files is blocking file I/O, so it runs on the blocking
    /// pool rather than on the bridge's request runtime. A bridge without a
    /// configured log directory answers 404, which boardlab treats as an older
    /// bridge and falls back from to the bounded console history.
    async fn port_logs(
        port: &str,
        query: &str,
        bind: &BridgeBind,
    ) -> Result<Response<Body>, Failure> {
        let Some(log_dir) = bind.log_dir.as_ref() else {
            return Err(Failure::status(
                StatusCode::NOT_FOUND,
                "这个桥没有配置串口日志目录",
            ));
        };
        let parsed = nyaterm_transport::serial_log::parse_query_string(query)
            .map_err(|error| Failure::status(StatusCode::BAD_REQUEST, error.to_string()))?;
        let root = nyaterm_transport::serial_log::serial_log_root(log_dir);
        let port = port.to_string();
        let answer = tokio::task::spawn_blocking(move || {
            nyaterm_transport::serial_log::query_logs(&root, &port, &parsed)
        })
        .await
        .map_err(|error| {
            Failure::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("读串口日志失败：{error}"),
            )
        })?
        .map_err(|error| match error {
            nyaterm_transport::serial_log::LogError::Invalid(message) => {
                Failure::status(StatusCode::BAD_REQUEST, message)
            }
            nyaterm_transport::serial_log::LogError::Io(message) => {
                Failure::status(StatusCode::INTERNAL_SERVER_ERROR, message)
            }
        })?;
        Ok(json(StatusCode::OK, &answer))
    }

    async fn console(
        &self,
        request: Request<Incoming>,
        port_name: &str,
        history: bool,
        bind: &BridgeBind,
    ) -> Result<Response<Body>, Failure> {
        let port_name = port_name.to_string();
        let identity = identity_of(&request);
        let presence_id = self.presence.announce(&port_name, identity, false);
        let config = SerialSessionConfig {
            name: port_name.clone(),
            port_name: port_name.clone(),
            // A port already open keeps the mode it was opened with (the
            // desktop's tab may be at another baud); a closed one opens at the
            // boardlab default.
            baud_rate: self
                .hub
                .state(&port_name)
                .filter(|state| state.open)
                .map_or(115_200, |state| state.baud_rate),
            ..SerialSessionConfig::default()
        };
        let subscription = self
            .hub
            .subscribe(&config, if history { HISTORY_LINES } else { 0 })
            .map_err(|error| Failure::status(StatusCode::SERVICE_UNAVAILABLE, error.message))?;
        let lease = subscription.lease();
        let receiver = subscription.take_receiver().ok_or_else(|| {
            Failure::status(StatusCode::INTERNAL_SERVER_ERROR, "这个控制台已经打开")
        })?;

        let mut hello = serde_json::json!({
            "t": "hello",
            "port": port_name,
            "device": port_name,
            "baud": subscription.mode().baud_rate,
        });
        if let Some(alias) = bind.aliases.get(&port_name) {
            hello["alias"] = serde_json::Value::String(alias.clone());
        }
        let mut seed: Vec<Result<Frame<Bytes>, std::io::Error>> = vec![Ok(frame(&hello))];
        if history {
            let lines = subscription.history().to_vec();
            if !lines.is_empty() {
                seed.push(Ok(frame(
                    &serde_json::json!({ "t": "history", "lines": lines }),
                )));
            }
        }

        // The hub's channel is a std (blocking) channel; a forwarding thread keeps
        // it off the async runtime and ends when the client or the device does.
        let (forward, events) = tokio::sync::mpsc::unbounded_channel::<SerialHubEvent>();
        nyaterm_core::runtime::worker::spawn(format!("serial-bridge-{port_name}"), move || {
            while let Ok(event) = receiver.recv() {
                if forward.send(event).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| Failure::status(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;

        let presence = Arc::clone(&self.presence);
        let presence_port = port_name.clone();
        // After `lost` the stream ends: the contract says the service sends the
        // last line and closes, and the hub lease is dropped so the device closes.
        // While the stream is open the watcher's presence is refreshed, so an
        // idle console does not fall out of the presence list after the TTL.
        let mut heartbeat = tokio::time::interval(PRESENCE_HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let live = futures::stream::unfold(
            (
                presence,
                presence_port,
                presence_id,
                events,
                lease,
                heartbeat,
                false,
            ),
            |(presence, presence_port, presence_id, mut events, lease, mut heartbeat, finished)| async move {
                if finished {
                    return None;
                }
                let event = loop {
                    tokio::select! {
                        event = events.recv() => break event?,
                        _ = heartbeat.tick() => presence.touch(&presence_port, &presence_id),
                    }
                };
                let (item, done) = match event {
                    SerialHubEvent::Output(data) => {
                        presence.touch(&presence_port, &presence_id);
                        let payload = base64::engine::general_purpose::STANDARD.encode(&data);
                        (frame(&serde_json::json!({ "t": "o", "d": payload })), false)
                    }
                    SerialHubEvent::Lost(reason) => (
                        frame(&serde_json::json!({ "t": "lost", "reason": reason })),
                        true,
                    ),
                };
                Some((
                    Ok(item),
                    (
                        presence,
                        presence_port,
                        presence_id,
                        events,
                        lease,
                        heartbeat,
                        done,
                    ),
                ))
            },
        );

        let seeded = futures::stream::iter(seed);
        let body = BodyExt::boxed(StreamBody::new(futures::StreamExt::chain(seeded, live)));
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/x-ndjson")
            .body(body)
            .expect("stream response"))
    }

    async fn input(
        &self,
        request: Request<Incoming>,
        port_name: &str,
    ) -> Result<Response<Body>, Failure> {
        let identity = identity_of(&request);
        self.presence.announce(port_name, identity, true);
        let body = request
            .collect()
            .await
            .map_err(|error| Failure::status(StatusCode::BAD_REQUEST, error.to_string()))?
            .to_bytes();
        for line in body.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let frame: InputFrame = serde_json::from_slice(line)
                .map_err(|error| Failure::status(StatusCode::BAD_REQUEST, error.to_string()))?;
            if frame.t != "i" {
                continue;
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(frame.d.as_bytes())
                .map_err(|error| Failure::status(StatusCode::BAD_REQUEST, error.to_string()))?;
            self.hub
                .write(port_name, &bytes)
                .map_err(|error| Failure::status(StatusCode::SERVICE_UNAVAILABLE, error.message))?;
        }
        Ok(Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(empty())
            .expect("empty response"))
    }

    /// A client saying it is still there. The body says what it is doing:
    /// `{"typing": true}` for someone sending input, `{}` (or watching) for a
    /// reader, which is what a heartbeat carries — so a watcher's heartbeat does
    /// not turn it into a writer on the desktop's warning line.
    async fn announce(
        &self,
        request: Request<Incoming>,
        port_name: &str,
    ) -> Result<Response<Body>, Failure> {
        let identity = identity_of(&request);
        let body = request
            .collect()
            .await
            .map_err(|error| Failure::status(StatusCode::BAD_REQUEST, error.to_string()))?
            .to_bytes();
        let typing = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value.get("typing").and_then(serde_json::Value::as_bool))
            .unwrap_or(false);
        let id = self.presence.announce(port_name, identity, typing);
        let mut response = json(StatusCode::OK, &serde_json::json!({ "id": id }));
        if let Ok(value) = hyper::header::HeaderValue::from_str(&id) {
            response.headers_mut().insert(PRESENCE_ID_HEADER, value);
        }
        Ok(response)
    }

    fn presence_of(&self, port_name: &str) -> Response<Body> {
        json(
            StatusCode::OK,
            &serde_json::json!({ "entries": self.presence.live_for(port_name) }),
        )
    }

    fn withdraw(&self, request: Request<Incoming>, port_name: &str) {
        match request
            .headers()
            .get(PRESENCE_ID_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            Some(id) => self.presence.withdraw(port_name, id),
            None => self
                .presence
                .withdraw_label(port_name, &identity_of(&request)),
        }
    }
}

#[derive(Debug, Deserialize)]
struct InputFrame {
    t: String,
    #[serde(default)]
    d: String,
}

/// What the same USB device is called after it re-enumerates: vendor/product and
/// USB serial number when the driver gives one, product string next, the port
/// name last (a device that repeats itself in all of those is matched by nothing
/// better, and that is still the honest answer). Renaming a port does not change
/// this; unplugging and replugging does not either.
fn device_identity(info: &nyaterm_transport::SerialPortInfo) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let (Some(vid), Some(pid)) = (info.usb_vid, info.usb_pid) {
        parts.push(format!("{vid:04x}:{pid:04x}"));
    }
    if let Some(serial) = info.usb_serial.as_deref() {
        let serial = serial.trim();
        if !serial.is_empty() {
            parts.push(serial.to_string());
        }
    }
    if parts.len() < 2
        && let Some(product) = info.product.as_deref()
    {
        let product = product.trim();
        if !product.is_empty() {
            parts.push(product.to_string());
        }
    }
    if parts.is_empty() {
        return format!("port:{}", info.port_name);
    }
    parts.join(":")
}

/// The last `lines` lines of `file`, reading at most `max_bytes` from its end.
/// A truncated first line is dropped: it is not a whole record.
fn read_tail(file: &std::path::Path, lines: usize, max_bytes: u64) -> std::io::Result<Vec<String>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut handle = std::fs::File::open(file)?;
    let length = handle.metadata()?.len();
    let start = length.saturating_sub(max_bytes);
    handle.seek(SeekFrom::Start(start))?;
    let mut text = String::new();
    handle.read_to_string(&mut text)?;
    let mut collected: Vec<&str> = text.lines().collect();
    if start > 0 && !collected.is_empty() {
        collected.remove(0);
    }
    let from = collected.len().saturating_sub(lines);
    Ok(collected[from..]
        .iter()
        .map(|line| line.to_string())
        .collect())
}

/// Decode `%XX` escapes in one URL path segment (`/` stays literal for a port id).
fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                at += 3;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn identity_of(request: &Request<Incoming>) -> String {
    request
        .headers()
        .get(PRESENCE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "远程".to_string())
}

fn frame(value: &serde_json::Value) -> Frame<Bytes> {
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    Frame::data(Bytes::from(line))
}

fn empty() -> Body {
    boxed(Full::new(Bytes::new()))
}

fn json(status: StatusCode, value: &impl Serialize) -> Response<Body> {
    let body = serde_json::to_vec(value).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(boxed(Full::new(Bytes::from(body))))
        .expect("json response")
}

fn boxed(body: Full<Bytes>) -> Body {
    body.map_err(|error| match error {}).boxed()
}

struct Failure {
    status: StatusCode,
    message: String,
}

impl Failure {
    fn status(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn into_response(self) -> Response<Body> {
        json(self.status, &serde_json::json!({ "error": self.message }))
    }
}

/// The ports remote clients say they are using, per port, with a TTL.
#[derive(Default)]
pub struct PresenceBook {
    entries: Mutex<HashMap<String, Vec<PresenceEntry>>>,
    next: std::sync::atomic::AtomicU64,
}

impl PresenceBook {
    /// One entry per identity: the same name watching and typing is one person, whose
    /// `typing` flag is what they are doing now — a heartbeat every ten seconds must
    /// not stack a second "in use" line on the window.
    fn announce(&self, port: &str, label: String, typing: bool) -> String {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let list = entries.entry(port.to_string()).or_default();
        list.retain(|entry| entry.seen.is_some_and(|seen| seen.elapsed() < PRESENCE_TTL));
        if let Some(existing) = list.iter_mut().find(|entry| entry.label == label) {
            existing.typing = typing;
            existing.seen = Some(Instant::now());
            return existing.id.clone();
        }
        let id = format!(
            "p{}",
            self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        list.push(PresenceEntry {
            id: id.clone(),
            label,
            typing,
            seen: Some(Instant::now()),
        });
        id
    }

    /// Refresh a live entry's heartbeat, keeping it in the list while its stream
    /// is open.
    fn touch(&self, port: &str, id: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(list) = entries.get_mut(port)
            && let Some(entry) = list.iter_mut().find(|entry| entry.id == id)
        {
            entry.seen = Some(Instant::now());
        }
    }

    fn withdraw(&self, port: &str, id: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(list) = entries.get_mut(port) {
            list.retain(|entry| entry.id != id);
        }
    }

    fn withdraw_label(&self, port: &str, label: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(list) = entries.get_mut(port) {
            list.retain(|entry| entry.label != label);
        }
    }

    pub fn live(&self) -> HashMap<String, Vec<PresenceEntry>> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries
            .iter()
            .filter_map(|(port, list)| {
                let fresh = fresh(list);
                (!fresh.is_empty()).then(|| (port.clone(), fresh))
            })
            .collect()
    }

    pub fn live_for(&self, port: &str) -> Vec<PresenceEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(port)
            .map(|list| fresh(list))
            .unwrap_or_default()
    }
}

fn fresh(list: &[PresenceEntry]) -> Vec<PresenceEntry> {
    list.iter()
        .filter(|entry| entry.seen.is_some_and(|seen| seen.elapsed() < PRESENCE_TTL))
        .cloned()
        .collect()
}

/// A desktop-side handle that owns the bridge's runtime thread.
///
/// The desktop is a GPUI process with no async runtime of its own to spare for a
/// listener; this starts one named thread with a current-thread Tokio runtime,
/// binds the bridge there, and hands the bound endpoint back. `start`, `stop` and
/// `presence` are ordinary blocking calls the desktop can make off a render path.
pub struct BridgeHost {
    shared: Arc<HostShared>,
}

struct HostShared {
    state: Mutex<HostState>,
    commands: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Command>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct HostState {
    endpoint: Option<BridgeEndpoint>,
    error: Option<String>,
    presence: Option<Arc<PresenceBook>>,
    upnp: Option<upnp::UpnpStatus>,
    /// Renames remote clients asked for, drained by the desktop (`BridgeHost::take_alias_requests`).
    alias_requests: Vec<(String, String)>,
}

enum Command {
    Update(BridgeBind),
    Stop,
}

impl BridgeHost {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(HostShared {
                state: Mutex::new(HostState::default()),
                commands: Mutex::new(None),
                thread: Mutex::new(None),
            }),
        }
    }

    /// Start the bridge on a new thread. Blocks only until the listener is bound
    /// (a few milliseconds), never for the life of the bridge.
    pub fn start(&self, hub: SerialHub, bind: BridgeBind) -> Result<BridgeEndpoint, String> {
        self.stop();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = Arc::clone(&self.shared);
        let thread = std::thread::Builder::new()
            .name("nyaterm-serial-bridge".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let bridge = match start(hub, bind).await {
                        Ok(bridge) => bridge,
                        Err(error) => {
                            let _ = ready_tx.send(Err(error.to_string()));
                            return;
                        }
                    };
                    if let Ok(mut state) = shared.state.lock() {
                        state.endpoint = Some(bridge.endpoint().clone());
                        state.presence = Some(Arc::clone(&bridge.presence_handle()));
                        state.upnp = Some(bridge.upnp_status());
                        state.error = None;
                    }
                    let _ = ready_tx.send(Ok(bridge.endpoint().clone()));
                    let mut commands = command_rx;
                    // Renames arrive on HTTP threads; fold them into the host
                    // state a poll at a time so the desktop can save them.
                    let mut alias_tick =
                        tokio::time::interval(std::time::Duration::from_millis(250));
                    loop {
                        tokio::select! {
                            command = commands.recv() => match command {
                                Some(Command::Update(bind)) => bridge.update(bind),
                                Some(Command::Stop) | None => break,
                            },
                            _ = alias_tick.tick() => {
                                let requests = bridge.take_alias_requests();
                                let upnp = bridge.upnp_status();
                                if let Ok(mut state) = shared.state.lock() {
                                    state.alias_requests.extend(requests);
                                    if state.upnp.as_ref() != Some(&upnp) {
                                        state.upnp = Some(upnp);
                                    }
                                }
                            }
                        }
                    }
                    bridge.stop();
                    let upnp = bridge.upnp_status();
                    if let Ok(mut state) = shared.state.lock() {
                        state.endpoint = None;
                        state.presence = None;
                        state.upnp = Some(upnp);
                    }
                });
            })
            .map_err(|error| error.to_string())?;
        *self
            .shared
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(command_tx);
        *self
            .shared
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(thread);
        let result = ready_rx
            .recv()
            .unwrap_or_else(|_| Err("bridge 线程没有起来".to_string()));
        if let Err(error) = &result
            && let Ok(mut state) = self.shared.state.lock()
        {
            state.error = Some(error.clone());
        }
        result
    }

    /// Apply a new token or alias map to a running bridge; the listener address
    /// stays as it was bound.
    pub fn update(&self, bind: BridgeBind) {
        if let Some(commands) = self
            .shared
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            let _ = commands.send(Command::Update(bind));
        }
    }

    pub fn stop(&self) {
        let commands = self
            .shared
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(commands) = commands {
            let _ = commands.send(Command::Stop);
        }
        let thread = self
            .shared
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }

    /// The address the bridge is listening on, when it is: a window joining a
    /// bridge another window started compares against this.
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.endpoint().map(|endpoint| endpoint.addr)
    }

    pub fn endpoint(&self) -> Option<BridgeEndpoint> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .clone()
    }

    pub fn error(&self) -> Option<String> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .error
            .clone()
    }

    pub fn is_running(&self) -> bool {
        self.endpoint().is_some()
    }

    /// Renames remote clients asked for since the last call (`PUT /v1/aliases`),
    /// as `(port id, new name)`; the desktop saves them to its settings.
    pub fn take_alias_requests(&self) -> Vec<(String, String)> {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut state.alias_requests)
    }

    /// The ports someone remote is using now, by port id.
    pub fn presence(&self) -> HashMap<String, Vec<PresenceEntry>> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .presence
            .as_ref()
            .map(|presence| presence.live())
            .unwrap_or_default()
    }

    /// The UPnP port-mapping state of the running (or last) bridge.
    pub fn upnp_status(&self) -> Option<upnp::UpnpStatus> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .upnp
            .clone()
    }
}

impl Default for BridgeHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BridgeHost {
    fn drop(&mut self) {
        self.stop();
    }
}
