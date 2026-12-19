//! The end-to-end proof of the lab's core requirement, through the **real** code
//! paths rather than a mock shortcut: a genuine `SessionManager` serial tab (what
//! the desktop opens when a person double-clicks a port) and the genuine HTTP
//! bridge, both routed through one `SerialHub` the way `SerialShared::attach`
//! wires them in the app. The device is a real pseudo-terminal, so the OS open is
//! real; only the wire is a pty instead of a USB UART.
//!
//! What it pins down is the exact thing that produced Windows' `拒绝访问`: with one
//! holder the bridge must *join* the port the tab already opened, never open the
//! device a second time. The fake USB device counts opens, so a second open is a
//! failing assertion, not a comment.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use nyaterm_serial_bridge::{BridgeBind, BridgeHost};
use nyaterm_transport::serial_hub::SerialHub;
use nyaterm_transport::{SerialSessionConfig, SessionManager};
use serialport::SerialPort;

/// A pseudo-terminal the hub opens: reads and writes take the pty *master* over
/// libc (so no async runtime is bound to the fd and the hub's own reader thread
/// owns the reads), and every open is counted so a second open of the same port
/// fails the test rather than silently succeeding.
struct PtyPort {
    master: OwnedFd,
    opens: Arc<AtomicUsize>,
}

impl PtyPort {
    /// A fresh pty; returns the port and a handle to write to its slave (what a
    /// board would print).
    fn new(opens: Arc<AtomicUsize>) -> (Self, OwnedFd) {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        // SAFETY: openpty fills both descriptors or fails; we own what it returns
        // and turn each into an OwnedFd exactly once below.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
        // SAFETY: the two fds are freshly opened and owned by nothing else.
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        (Self { master, opens }, slave)
    }

    fn read_master(&self, buffer: &mut [u8]) -> std::io::Result<usize> {
        // SAFETY: `buffer` is valid for `buffer.len()` writes.
        let count = unsafe {
            libc::read(
                std::os::fd::AsRawFd::as_raw_fd(&self.master),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if count < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(count as usize)
        }
    }

    fn write_master(&self, data: &[u8]) -> std::io::Result<()> {
        // SAFETY: `data` is valid for `data.len()` reads.
        let count = unsafe {
            libc::write(
                std::os::fd::AsRawFd::as_raw_fd(&self.master),
                data.as_ptr().cast(),
                data.len(),
            )
        };
        if count < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Clone for PtyPort {
    /// A clone shares the one master descriptor (the hub clones the port to
    /// separate its reader and writer); it never opens the device again.
    fn clone(&self) -> Self {
        let fd = unsafe { libc::dup(std::os::fd::AsRawFd::as_raw_fd(&self.master)) };
        assert!(fd >= 0, "dup master failed: {}", std::io::Error::last_os_error());
        // SAFETY: `fd` is a fresh duplicate we own.
        let master = unsafe { OwnedFd::from_raw_fd(fd) };
        Self {
            master,
            opens: Arc::clone(&self.opens),
        }
    }
}

impl std::io::Read for PtyPort {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.read_master(buffer)
    }
}

impl std::io::Write for PtyPort {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.write_master(data)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SerialPort for PtyPort {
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

/// A hub over one fake pty "adapter", plus the number of times a device was
/// opened (must stay 1 no matter how many readers join).
fn pty_hub() -> (SerialHub, Arc<AtomicUsize>, std::fs::File) {
    let opens = Arc::new(AtomicUsize::new(0));
    let (port, peer) = PtyPort::new(Arc::clone(&opens));
    // The slave side as a non-blocking file the test writes to (what a board
    // prints) and reads from (what the remote sends). Non-blocking so a read
    // waiting for input returns WouldBlock instead of parking the test.
    let peer = std::fs::File::from(peer);
    let fd = std::os::fd::AsRawFd::as_raw_fd(&peer);
    // SAFETY: `peer` owns the fd; we only change its flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: same fd, setting O_NONBLOCK.
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    let counter = Arc::clone(&opens);
    let hub = SerialHub::with_opener(
        64 * 1024,
        // This is the DeviceOpener: the one place a real device would be opened.
        // Count it, so a second open by the bridge is caught.
        Arc::new(move |_config: &SerialSessionConfig| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(port.clone()) as Box<dyn SerialPort>)
        }),
    );
    (hub, opens, peer)
}

fn bind() -> BridgeBind {
    BridgeBind {
        addr: IpAddr::from([127, 0, 0, 1]),
        port: 0,
        token: String::new(),
        host_title: "bench".to_string(),
        aliases: HashMap::new(),
        log_dir: None,
                upnp_enabled: false,
    }
}

fn get(endpoint: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(endpoint).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
    let body = text.split("\r\n\r\n").nth(1).unwrap_or_default().to_string();
    (status, body)
}

/// The end-to-end proof: one real tab, the real bridge, one OS open.
#[test]
fn a_real_tab_and_the_http_bridge_share_one_open_device() {
    let (hub, opens, peer) = pty_hub();

    // The app's wiring: `SerialShared::attach` sets the hub on the app's one
    // SessionManager, so every serial tab opens through this hub. Do the same.
    let manager = SessionManager::new();
    manager.set_serial_hub(Some(hub.clone()));

    // The tab: a real serial session, the same call the desktop makes when a
    // person opens a port. This is the first subscriber and opens the device once.
    let info = manager
        .create_serial_session(SerialSessionConfig {
            name: "tab".to_string(),
            port_name: "PTY0".to_string(),
            ..SerialSessionConfig::default()
        })
        .expect("the tab opens the port");
    assert_eq!(opens.load(Ordering::SeqCst), 1, "the tab opened the device once");

    // The bridge, on the same hub, over real HTTP.
    let host = BridgeHost::new();
    let endpoint = host.start(hub.clone(), bind()).expect("bridge starts").addr;

    // A remote console joins the already-open port: 200, not 503/拒绝访问.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let hello = runtime.block_on(async {
        let response = reqwest::Client::new()
            .get(format!("http://{endpoint}/v1/ports/PTY0/console?history=0"))
            .send()
            .await
            .expect("console opens");
        assert_eq!(response.status(), 200, "the bridge joins, it does not re-open");
        let mut lines = response.bytes_stream();
        match tokio::time::timeout(Duration::from_secs(5), lines.next()).await {
            Ok(Some(Ok(chunk))) => String::from_utf8_lossy(&chunk).into_owned(),
            other => panic!("no hello frame: {other:?}"),
        }
    });
    assert!(hello.contains("\"t\":\"hello\""), "{hello}");
    assert!(hello.contains("\"port\":\"PTY0\""), "{hello}");

    // The device was opened exactly once: the tab's open, and the bridge joined it.
    // This is the whole requirement — a second open is Windows' `拒绝访问`.
    assert_eq!(
        opens.load(Ordering::SeqCst),
        1,
        "the bridge must join the tab's handle, never open the device a second time"
    );

    // The bridge reports the port open with two subscribers: the tab and the
    // remote console, one device between them.
    let (status, debug) = get(endpoint, "/v1/debug");
    assert_eq!(status, 200, "{debug}");
    assert!(debug.contains("\"open\":true"), "the port stays open: {debug}");
    assert!(
        debug.contains("\"subscribers\":2"),
        "the tab and the remote share it: {debug}"
    );

    // What the device prints reaches the hub's shared backlog — one stream the tab
    // and the remote both read, not a copy each.
    (&peer).write_all(b"boot: shared\r\n").expect("feed the pty");    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut backlog = hub.history("PTY0", 50);
    while std::time::Instant::now() < deadline
        && !backlog.iter().any(|line| line.contains("boot: shared"))
    {
        std::thread::sleep(Duration::from_millis(20));
        backlog = hub.history("PTY0", 50);
    }
    assert!(
        backlog.iter().any(|line| line.contains("boot: shared")),
        "the device output is shared, not copied: {backlog:?}"
    );

    // Input the remote sends is written through the same handle the tab holds.
    let body = serde_json::json!({ "t": "i", "d": base64("ls\r") }).to_string();
    let status = runtime.block_on(async {
        reqwest::Client::new()
            .post(format!("http://{endpoint}/v1/ports/PTY0/input"))
            .body(body)
            .send()
            .await
            .expect("input")
            .status()
            .as_u16()
    });
    assert_eq!(status, 204);
    let mut seen = [0_u8; 32];
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut got = Vec::new();
    while std::time::Instant::now() < deadline {
        match (&peer).read(&mut seen) {
            Ok(n) if n > 0 => {
                got.extend_from_slice(&seen[..n]);
                if got.windows(2).any(|window| window == b"ls") {
                    break;
                }
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
    assert!(
        got.windows(2).any(|window| window == b"ls"),
        "the remote's input is written to the shared device: {:?}",
        String::from_utf8_lossy(&got)
    );

    let _ = info;
}

fn base64(text: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}
