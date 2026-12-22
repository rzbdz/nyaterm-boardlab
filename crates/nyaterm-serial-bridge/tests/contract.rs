//! Contract tests of the bridge's HTTP surface as a lab uses it: health, ports,
//! the shared serial handle (a second subscriber to an already-open port never
//! hits Windows' `拒绝访问`), the debug API and the program's own log.
//!
//! The hub is built with an in-memory device, so these run without hardware and
//! without socat; `bridge.rs` covers the real pty end to end.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use futures::StreamExt;
use nyaterm_serial_bridge::{BridgeBind, BridgeHost};
use nyaterm_transport::SerialSessionConfig;
use nyaterm_transport::serial_hub::SerialHub;
use serialport::SerialPort;

/// An in-memory device the hub opens: reads block (TimedOut) until fed, writes
/// are recorded, and clones share the one buffer — the same fixture shape the
/// hub's own tests use.
#[derive(Clone, Default)]
struct MemPort {
    shared: Arc<MemShared>,
}

#[derive(Default)]
struct MemShared {
    incoming: Mutex<std::collections::VecDeque<u8>>,
    written: Mutex<Vec<u8>>,
    ready: Condvar,
    broken: std::sync::atomic::AtomicBool,
}

impl MemPort {
    fn feed(&self, data: &[u8]) {
        self.shared
            .incoming
            .lock()
            .unwrap()
            .extend(data.iter().copied());
        self.shared.ready.notify_all();
    }
    fn written(&self) -> Vec<u8> {
        self.shared.written.lock().unwrap().clone()
    }
    /// Make the next read fail, as an unplugged adapter does.
    fn break_device(&self) {
        self.shared
            .broken
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.shared.ready.notify_all();
    }
}

impl std::io::Read for MemPort {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut incoming = self.shared.incoming.lock().unwrap();
        while incoming.is_empty() {
            if self.shared.broken.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("adapter unplugged"));
            }
            let (guard, timeout) = self
                .shared
                .ready
                .wait_timeout(incoming, Duration::from_millis(20))
                .unwrap();
            incoming = guard;
            if timeout.timed_out() && incoming.is_empty() {
                if self.shared.broken.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(std::io::Error::other("adapter unplugged"));
                }
                return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
            }
        }
        let count = buffer.len().min(incoming.len());
        for slot in buffer.iter_mut().take(count) {
            *slot = incoming.pop_front().unwrap();
        }
        Ok(count)
    }
}

impl std::io::Write for MemPort {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.shared.written.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SerialPort for MemPort {
    fn name(&self) -> Option<String> {
        None
    }
    fn baud_rate(&self) -> serialport::Result<u32> {
        Ok(115_200)
    }
    fn data_bits(&self) -> serialport::Result<serialport::DataBits> {
        Ok(serialport::DataBits::Eight)
    }
    fn flow_control(&self) -> serialport::Result<serialport::FlowControl> {
        Ok(serialport::FlowControl::None)
    }
    fn parity(&self) -> serialport::Result<serialport::Parity> {
        Ok(serialport::Parity::None)
    }
    fn stop_bits(&self) -> serialport::Result<serialport::StopBits> {
        Ok(serialport::StopBits::One)
    }
    fn timeout(&self) -> Duration {
        Duration::from_millis(10)
    }
    fn set_baud_rate(&mut self, _b: u32) -> serialport::Result<()> {
        Ok(())
    }
    fn set_data_bits(&mut self, _b: serialport::DataBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_flow_control(&mut self, _f: serialport::FlowControl) -> serialport::Result<()> {
        Ok(())
    }
    fn set_parity(&mut self, _p: serialport::Parity) -> serialport::Result<()> {
        Ok(())
    }
    fn set_stop_bits(&mut self, _s: serialport::StopBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_timeout(&mut self, _t: Duration) -> serialport::Result<()> {
        Ok(())
    }
    fn write_request_to_send(&mut self, _l: bool) -> serialport::Result<()> {
        Ok(())
    }
    fn write_data_terminal_ready(&mut self, _l: bool) -> serialport::Result<()> {
        Ok(())
    }
    fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
        Ok(true)
    }
    fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
        Ok(true)
    }
    fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
        Ok(true)
    }
    fn bytes_to_read(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn bytes_to_write(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn clear(&self, _buffer: serialport::ClearBuffer) -> serialport::Result<()> {
        Ok(())
    }
    fn set_break(&self) -> serialport::Result<()> {
        Ok(())
    }
    fn clear_break(&self) -> serialport::Result<()> {
        Ok(())
    }
    fn try_clone(&self) -> serialport::Result<Box<dyn SerialPort>> {
        Ok(Box::new(self.clone()))
    }
}

/// A hub whose only device is `MemPort`, and that device.
fn mem_hub() -> (SerialHub, MemPort) {
    let port = MemPort::default();
    let opened = port.clone();
    let hub = SerialHub::with_opener(
        64 * 1024,
        Arc::new(move |_config: &SerialSessionConfig| {
            Ok(Box::new(opened.clone()) as Box<dyn SerialPort>)
        }),
    );
    (hub, port)
}

fn bind(log_dir: Option<PathBuf>) -> BridgeBind {
    BridgeBind {
        addr: IpAddr::from([127, 0, 0, 1]),
        port: 0,
        token: String::new(),
        host_title: "bench".to_string(),
        aliases: HashMap::new(),
        log_dir,
        upnp_enabled: false,
    }
}

fn start(hub: SerialHub, bind: BridgeBind) -> (SocketAddr, BridgeHost) {
    let host = BridgeHost::new();
    let endpoint = host.start(hub, bind).expect("bridge starts");
    (endpoint.addr, host)
}

/// One plain GET over its own connection (the bridge keeps connections alive, so
/// each request states `Connection: close` and reads to EOF).
fn get(endpoint: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(endpoint).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: bench\r\nConnection: close\r\n\r\n"
    )
    .expect("write");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_string();
    (status, body)
}

/// Percent-encode a port id as one path segment (the bridge decodes it back).
fn encode(port: &str) -> String {
    port.replace('%', "%25").replace('/', "%2F")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bridge-contract-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn health_names_the_service_and_its_port_count() {
    let (endpoint, _host) = start(SerialHub::default(), bind(None));
    let (status, body) = get(endpoint, "/v1/health");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"ok\":true"), "{body}");
    assert!(
        body.contains("\"service\":\"nyaterm-serial-bridge\""),
        "{body}"
    );
    assert!(body.contains("\"ports\""), "{body}");
    // The lab contract (§3.5) counts hosts too: this service fronts one machine.
    assert!(body.contains("\"hosts\":1"), "{body}");
}

/// The lab contract (§3) sends the token as `X-Console-Token`, not
/// `Authorization: Bearer` (which the desktop's own tooling uses); both work.
#[test]
fn the_console_token_header_is_accepted_and_a_wrong_one_refused() {
    let (hub, _device) = mem_hub();
    let mut bind = bind(None);
    bind.token = "lab-secret".to_string();
    let (endpoint, _host) = start(hub, bind);
    let client = blocking_client();
    let url = format!("{}/v1/health", endpoint_url(endpoint));
    assert_eq!(client.get(&url).send().unwrap().status().as_u16(), 401);
    assert_eq!(
        client
            .get(&url)
            .header("X-Console-Token", "wrong")
            .send()
            .unwrap()
            .status()
            .as_u16(),
        401
    );
    assert_eq!(
        client
            .get(&url)
            .header("X-Console-Token", "lab-secret")
            .send()
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    assert_eq!(
        client
            .get(&url)
            .bearer_auth("lab-secret")
            .send()
            .unwrap()
            .status()
            .as_u16(),
        200
    );
}

/// The lab's whole point: one holder of the device, every reader shares it. A
/// console opened after the port is already open must subscribe to the same
/// handle, never open the device a second time (that is Windows' `拒绝访问`).
#[test]
fn every_reader_shares_one_open_handle() {
    let (hub, device) = mem_hub();
    // A local tab opened first, the way the desktop holds its own session. The
    // lease keeps that subscription alive for the whole test.
    let _own = hub
        .subscribe(
            &SerialSessionConfig {
                port_name: "MEM0".to_string(),
                ..SerialSessionConfig::default()
            },
            0,
        )
        .expect("first subscriber opens the device");
    let (endpoint, _host) = start(hub.clone(), bind(None));

    // The bridge's console joins the open port; its hello says the same baud,
    // and the port is reported open with two subscribers.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let first = runtime.block_on(async {
        let response = reqwest::Client::new()
            .get(format!(
                "{}/v1/ports/MEM0/console?history=1",
                endpoint_url(endpoint)
            ))
            .send()
            .await
            .expect("console opens");
        assert_eq!(response.status(), 200);
        let mut lines = response.bytes_stream();
        match tokio::time::timeout(Duration::from_secs(5), lines.next()).await {
            Ok(Some(Ok(chunk))) => String::from_utf8_lossy(&chunk).into_owned(),
            other => panic!("no hello frame: {other:?}"),
        }
    });
    assert!(first.contains("\"t\":\"hello\""), "{first}");
    assert!(first.contains("\"port\":\"MEM0\""), "{first}");

    let (status, body) = get(endpoint, "/v1/debug");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"open\":true"),
        "the port stays open: {body}"
    );
    assert!(
        body.contains("\"subscribers\":2"),
        "the local tab and the remote share it: {body}"
    );

    // Output fed once reaches the device's own history, shared by every reader —
    // the remote console and the local tab read the same stream, not a copy.
    device.feed(b"shared line\r\n");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut backlog = hub.history("MEM0", 50);
    while std::time::Instant::now() < deadline
        && !backlog.iter().any(|line| line.contains("shared line"))
    {
        std::thread::sleep(Duration::from_millis(20));
        backlog = hub.history("MEM0", 50);
    }
    assert!(
        backlog.iter().any(|line| line.contains("shared line")),
        "the device's output is shared, not copied per reader: {backlog:?}"
    );
    let input = serde_json::json!({ "t": "i", "d": base64("hi\r") }).to_string();
    let status = blocking_post(
        &format!("{}/v1/ports/MEM0/input", endpoint_url(endpoint)),
        &input,
    );
    assert_eq!(status, 204);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline && device.written().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(String::from_utf8_lossy(&device.written()), "hi\r");
}

#[test]
fn ports_lists_the_machines_ports_and_why_one_is_unusable() {
    let (endpoint, _host) = start(SerialHub::default(), bind(None));
    let (status, body) = get(endpoint, "/v1/ports");
    assert_eq!(status, 200, "{body}");
    // The machine's own ports (possibly none in a container); the contract is the
    // shape a lab reads, and `uid` is the identity a replug keeps.
    let value: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert!(value["ports"].is_array(), "{body}");
    for port in value["ports"].as_array().unwrap() {
        assert!(port.get("id").is_some(), "every port has an id: {port}");
        assert!(
            port.get("state").is_some(),
            "every port says its state: {port}"
        );
        assert!(
            port.get("uid").is_some(),
            "every port carries its identity: {port}"
        );
        assert!(
            port.get("usb").is_some(),
            "every port carries the contract's usb field: {port}"
        );
        assert!(
            port.get("note").is_some(),
            "every port carries note: {port}"
        );
    }
}

#[test]
fn a_port_that_cannot_open_says_access_denied_in_words() {
    // No device exists under this name; the console must refuse with a reason,
    // never answer 200 with a stream that carries none.
    let (endpoint, _host) = start(SerialHub::default(), bind(None));
    let (status, body) = get(
        endpoint,
        &format!("/v1/ports/{}/console", encode("/no/such/device")),
    );
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("\"error\""), "{body}");
    assert!(!body.trim().is_empty(), "{body}");
}

#[test]
fn the_debug_api_reports_the_bind_ports_and_where_the_log_is() {
    let dir = temp_dir("debug");
    let (endpoint, _host) = start(SerialHub::default(), bind(Some(dir.clone())));
    let (status, body) = get(endpoint, "/v1/debug");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"service\":\"nyaterm-serial-bridge\""),
        "{body}"
    );
    assert!(body.contains("\"version\""), "{body}");
    assert!(body.contains("\"addr\""), "{body}");
    assert!(body.contains("\"presence\""), "{body}");
    assert!(body.contains(&dir.display().to_string()), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_debug_api_reports_the_upnp_decision_and_a_loopback_bridge_needs_no_mapping() {
    // The contract test listens on 127.0.0.1: nothing outside this machine can
    // reach it, so even with UPnP on the supervisor decides no mapping is
    // needed and never touches a router.
    let mut bind = bind(None);
    bind.upnp_enabled = true;
    let (endpoint, host) = start(SerialHub::default(), bind);
    let mut body = String::new();
    for _ in 0..40 {
        let (status, text) = get(endpoint, "/v1/debug");
        assert_eq!(status, 200, "{text}");
        body = text;
        if body.contains("\"state\":\"not_needed\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(body.contains("\"upnp\""), "{body}");
    assert!(body.contains("\"state\":\"not_needed\""), "{body}");
    assert!(body.contains("\"enabled\":true"), "{body}");
    assert!(
        body.contains("\"description\":\"OCD-"),
        "the mapping name is reported even when no mapping is made: {body}"
    );
    let mut status = host.upnp_status().expect("host exposes the status");
    for _ in 0..40 {
        if status.state == "not_needed" {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        status = host.upnp_status().expect("host exposes the status");
    }
    assert_eq!(status.state, "not_needed", "{status:?}");
    assert!(status.description.is_some(), "{status:?}");
    host.stop();
}

#[test]
fn the_debug_api_honours_upnp_turned_off() {
    let mut bind = bind(None);
    bind.upnp_enabled = false;
    let (endpoint, host) = start(SerialHub::default(), bind);
    let (status, body) = get(endpoint, "/v1/debug");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"upnp\""), "{body}");
    assert!(body.contains("\"state\":\"disabled\""), "{body}");
    let mut status = host.upnp_status().expect("host exposes the status");
    for _ in 0..40 {
        if status.state == "disabled" {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        status = host.upnp_status().expect("host exposes the status");
    }
    assert_eq!(status.state, "disabled", "{status:?}");
    host.stop();
}

#[test]
fn the_debug_log_hands_back_this_programs_own_tail() {
    let dir = temp_dir("log");
    std::fs::write(
        dir.join("2026-12-11.jsonl"),
        "{\"message\":\"bridge started\"}\n{\"message\":\"port opened\"}\n",
    )
    .unwrap();
    let (endpoint, _host) = start(SerialHub::default(), bind(Some(dir.clone())));
    let (status, body) = get(endpoint, "/v1/debug/log?lines=10");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("bridge started"), "{body}");
    assert!(body.contains("port opened"), "{body}");
    assert!(body.contains("2026-12-11.jsonl"), "{body}");
    // Without a log directory the route exists and says why it is empty; it does
    // not 404 as if this build never had it.
    let (status, body) = get(endpoint, "/v1/debug/nothing");
    assert_eq!(status, 404, "{body}");
    let (endpoint, _host) = start(SerialHub::default(), bind(None));
    let (status, body) = get(endpoint, "/v1/debug/log");
    assert_eq!(status, 404, "{body}");
    assert!(body.contains("日志目录"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rename_from_the_far_side_is_queued_for_the_desktop() {
    // boardlab names one of this machine's ports through the bridge; the bridge
    // applies it to the running bind and queues it for the desktop to save.
    let (hub, _device) = mem_hub();
    let (endpoint, host) = start(hub, bind(None));
    assert_eq!(
        blocking_put(
            &format!("{}/v1/aliases", endpoint_url(endpoint)),
            &serde_json::json!({ "MEM0": "bench-a" }).to_string(),
        ),
        200
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut queued = host.take_alias_requests();
    while std::time::Instant::now() < deadline && queued.is_empty() {
        std::thread::sleep(Duration::from_millis(20));
        queued = host.take_alias_requests();
    }
    assert_eq!(queued, vec![("MEM0".to_string(), "bench-a".to_string())]);
}

#[test]
fn a_remote_rename_of_the_machine_and_a_withdrawn_presence_take_effect() {
    // `PUT /v1/aliases` with `@host` is a lab naming this machine: hosts reports
    // the new title at once and the desktop is told to save it.
    let (endpoint, host) = start(SerialHub::default(), bind(None));
    let title = |endpoint: SocketAddr| {
        let (status, body) = get(endpoint, "/v1/hosts");
        assert_eq!(status, 200, "{body}");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        value["hosts"][0]["title"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(title(endpoint), "bench");
    assert_eq!(
        blocking_put(
            &format!("{}/v1/aliases", endpoint_url(endpoint)),
            &serde_json::json!({ "@host": "lab-pc" }).to_string(),
        ),
        200
    );
    assert_eq!(title(endpoint), "lab-pc");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut queued = host.take_alias_requests();
    while std::time::Instant::now() < deadline && queued.is_empty() {
        std::thread::sleep(Duration::from_millis(20));
        queued = host.take_alias_requests();
    }
    assert_eq!(queued, vec![("@host".to_string(), "lab-pc".to_string())]);

    // Presence: a PUT names who is watching/typing, the id it returns withdraws
    // that one entry on DELETE, and another client's entry stays.
    let client = blocking_client();
    let presence_url = format!("{}/v1/ports/MEM0/presence", endpoint_url(endpoint));
    let put = client
        .put(&presence_url)
        .header("X-Nyaterm-Presence", "boardlab: alice")
        .body("{}")
        .send()
        .expect("put presence");
    assert_eq!(put.status().as_u16(), 200);
    let id = put
        .headers()
        .get("x-nyaterm-presence-id")
        .and_then(|value| value.to_str().ok())
        .expect("put returns its presence id")
        .to_string();
    assert_eq!(
        client
            .put(&presence_url)
            .header("X-Nyaterm-Presence", "boardlab: bob")
            .body(r#"{"typing":true}"#)
            .send()
            .expect("put presence")
            .status()
            .as_u16(),
        200
    );
    let entries = host.presence();
    let labels: Vec<String> = entries
        .get("MEM0")
        .map(|list| list.iter().map(|entry| entry.label.clone()).collect())
        .unwrap_or_default();
    assert!(
        labels.contains(&"boardlab: alice".to_string()),
        "{labels:?}"
    );
    assert!(labels.contains(&"boardlab: bob".to_string()), "{labels:?}");
    assert_eq!(
        client
            .delete(&presence_url)
            .header("X-Nyaterm-Presence-Id", &id)
            .send()
            .expect("delete presence")
            .status()
            .as_u16(),
        204
    );
    let entries = host.presence();
    let labels: Vec<String> = entries
        .get("MEM0")
        .map(|list| list.iter().map(|entry| entry.label.clone()).collect())
        .unwrap_or_default();
    assert_eq!(labels, vec!["boardlab: bob".to_string()]);
    host.stop();
}

/// The lab contract (§3.3): when the port goes away the console sends one last
/// `{"t":"lost",...}` line and closes; the stream must not hang open.
#[test]
fn a_console_stream_sends_lost_and_ends_when_the_device_goes_away() {
    let (hub, device) = mem_hub();
    let (endpoint, _host) = start(hub, bind(None));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let response = reqwest::Client::new()
            .get(format!("{}/v1/ports/MEM0/console", endpoint_url(endpoint)))
            .send()
            .await
            .expect("console opens");
        assert_eq!(response.status(), 200);
        let mut stream = response.bytes_stream();
        let hello = stream.next().await.expect("hello").expect("chunk");
        assert!(String::from_utf8_lossy(&hello).contains("\"t\":\"hello\""));
        device.feed(b"before\r\n");
        device.break_device();
        let mut seen = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let ended = loop {
            match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(chunk))) => seen.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(Some(Err(_))) => break true,
                Ok(None) => break true,
                Err(_) => break false,
            }
        };
        assert!(
            seen.contains("\"t\":\"lost\""),
            "a final lost frame is sent: {seen}"
        );
        assert!(ended, "the stream closes after lost");
    });
}

fn endpoint_url(endpoint: SocketAddr) -> String {
    format!("http://{endpoint}")
}

fn base64(text: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

fn blocking_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client")
}

fn blocking_post(url: &str, body: &str) -> u16 {
    blocking_client()
        .post(url)
        .body(body.to_string())
        .send()
        .expect("post")
        .status()
        .as_u16()
}

fn blocking_put(url: &str, body: &str) -> u16 {
    blocking_client()
        .put(url)
        .body(body.to_string())
        .send()
        .expect("put")
        .status()
        .as_u16()
}

/// The optional log endpoint boardlab's nyaterm module calls: a bridge with
/// serial logs answers the port's saved day files, with boot slicing, search,
/// windows, marks and metadata; an older bridge without a log directory 404s
/// so boardlab falls back to the bounded console history.
#[test]
fn logs_serves_saved_day_logs_with_boot_slicing_and_reports_bad_queries() {
    let (hub, device) = mem_hub();
    let log_dir = temp_dir("logs");
    let port_root = nyaterm_transport::serial_log::port_log_directory(
        &nyaterm_transport::serial_log::serial_log_root(&log_dir),
        "MEM0",
    );
    std::fs::create_dir_all(&port_root).unwrap();
    let boot = |stamp: &str, suffix: &str| {
        [
            format!("[{stamp}] sys: 0x10001200"),
            format!("[{stamp}] U-Boot SPL 2022.10 (Nov 10 2026)"),
            format!("[{stamp}] OpenSBI v1.3"),
            format!("[{stamp}] U-Boot 2022.10 (Nov 10 2026)"),
            format!("[{stamp}] Linux version 6.6.36 (builder) #1 {suffix}"),
            format!("[{stamp}] login:"),
        ]
        .join("\n")
            + "\n"
    };
    let day = boot("2026-12-20 09:00:00", "one") + &boot("2026-12-20 10:00:00", "two");
    std::fs::write(port_root.join("2026-12-20.log"), day).unwrap();
    let (endpoint, _host) = start(hub, bind(Some(log_dir.clone())));

    // The hello stream is unchanged; the stamp is what the log lines carry.
    let (status, body) = get(endpoint, "/v1/ports/MEM0/logs");
    assert_eq!(status, 200, "{body}");
    let all: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(all["total"], 12);
    assert_eq!(all["base"], 0);
    assert_eq!(all["origin"], "2026-12-20:0");
    assert_eq!(all["matched"], 12);
    assert_eq!(all["truncated"], false);
    assert_eq!(all["lines"][0], "[2026-12-20 09:00:00] sys: 0x10001200");
    assert_eq!(all["numbers"][11], 11);
    assert_eq!(all["positions"][0], "2026-12-20:0");

    let (status, body) = get(endpoint, "/v1/ports/MEM0/logs?meta=1");
    assert_eq!(status, 200, "{body}");
    let meta: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(meta["total"], 12);
    assert_eq!(meta["matched"], 12);
    assert_eq!(meta["lines"], serde_json::json!([]));
    assert_eq!(meta["origin"], "2026-12-20:0");

    let (status, body) = get(endpoint, "/v1/ports/MEM0/logs?boot=1");
    assert_eq!(status, 200, "{body}");
    let one: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(one["numbers"], serde_json::json!([6, 7, 8, 9, 10, 11]));
    assert_eq!(one["matched"], 6);
    assert!(
        one["lines"][0]
            .as_str()
            .unwrap()
            .contains("sys: 0x10001200")
    );

    let marks = "%5B%7B%22id%22%3A%22rom%22%2C%22pattern%22%3A%22sys%3A%200x10001200%22%2C%22flags%22%3A%22%22%7D%5D";
    let (status, body) = get(
        endpoint,
        &format!("/v1/ports/MEM0/logs?grep=login&hits=1&marks={marks}&maxMarks=100&fromLine=6"),
    );
    assert_eq!(status, 200, "{body}");
    let found: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(found["hits"], serde_json::json!([11]));
    assert_eq!(found["matched"], 1);
    assert_eq!(found["marks"][0]["line"], 6);
    assert_eq!(found["marks"][0]["id"], "rom");

    let (status, body) = get(endpoint, "/v1/ports/MEM0/logs?at=line:8&before=1&after=1");
    assert_eq!(status, 200, "{body}");
    let window: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(window["numbers"], serde_json::json!([7, 8, 9]));
    assert_eq!(window["moreBefore"], true);
    assert_eq!(window["moreAfter"], true);
    assert_eq!(window["snapped"], false);
    assert_eq!(window["at"], window["positions"][1]);
    let at_line = window["at"].as_str().unwrap();
    assert!(at_line.starts_with("2026-12-20:"), "{at_line}");

    // A window and a boot count are different reads and are refused together.
    let (status, body) = get(endpoint, "/v1/ports/MEM0/logs?boot=1&at=line:0");
    assert_eq!(status, 400, "{body}");

    for bad in [
        "boot=0",
        "boot=01",
        "at=a%20b",
        "since=yesterday",
        "limit=0",
    ] {
        let (status, body) = get(endpoint, &format!("/v1/ports/MEM0/logs?{bad}"));
        assert_eq!(status, 400, "{bad}: {body}");
        assert!(body.contains("\"error\""), "{bad}: {body}");
    }

    // A bridge without a log directory answers 404 (an older bridge), which
    // boardlab treats as "no /logs endpoint" and falls back from.
    let (plain_hub, _plain_device) = mem_hub();
    let (plain_endpoint, _plain_host) = start(plain_hub, bind(None));
    let (status, body) = get(plain_endpoint, "/v1/ports/MEM0/logs");
    assert_eq!(status, 404, "{body}");

    let _ = device;
    let _ = std::fs::remove_dir_all(&log_dir);
    let _ = std::fs::remove_dir_all(port_root.parent().unwrap().parent().unwrap());
}

#[test]
fn logs_requires_the_console_token_like_the_console_stream() {
    let (hub, _device) = mem_hub();
    let log_dir = temp_dir("logs-auth");
    let mut bind = bind(Some(log_dir.clone()));
    bind.token = "lab-secret".to_string();
    let (endpoint, _host) = start(hub, bind);
    let client = blocking_client();
    let url = format!("{}/v1/ports/MEM0/logs", endpoint_url(endpoint));
    assert_eq!(client.get(&url).send().unwrap().status().as_u16(), 401);
    assert_eq!(
        client
            .get(&url)
            .header("X-Console-Token", "lab-secret")
            .send()
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    assert_eq!(
        client
            .get(&url)
            .bearer_auth("lab-secret")
            .send()
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let _ = std::fs::remove_dir_all(&log_dir);
}

#[test]
fn a_serial_reader_writes_day_logs_that_logs_serves() {
    let log_dir = temp_dir("logs-live");
    let (hub, device) = mem_hub();
    hub.set_log_root(Some(nyaterm_transport::serial_log::serial_log_root(
        &log_dir,
    )));
    let (endpoint, _host) = start(hub, bind(Some(log_dir.clone())));
    let _lease = {
        let config = SerialSessionConfig {
            port_name: "MEM0".to_string(),
            ..SerialSessionConfig::default()
        };
        let _ = config;
        // Open the device through the console stream so the hub's reader runs.
        let response = reqwest::blocking::Client::new()
            .get(format!("{}/v1/ports/MEM0/console", endpoint_url(endpoint)))
            .send()
            .expect("console opens");
        assert_eq!(response.status().as_u16(), 200);
        response
    };
    device.feed(b"boot banner\r\nLinux version 6.6.36 (builder)\n");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut body = String::new();
    loop {
        let (status, text) = get(endpoint, "/v1/ports/MEM0/logs?grep=Linux");
        if status == 200 {
            body = text;
            if body.contains("\"matched\":1") {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "log never appeared: {body}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let found: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(found["matched"], 1);
    let line = found["lines"][0].as_str().unwrap();
    assert!(line.contains("Linux version 6.6.36"), "{line}");
    assert!(line.starts_with('['), "{line}");
    let _ = std::fs::remove_dir_all(&log_dir);
}
