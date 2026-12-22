//! A process-wide owner of serial ports: one reader per port, teed to every
//! consumer, with a bounded backlog.
//!
//! A serial device cannot be read by two consumers at once — each read takes the
//! bytes away from the other. So one `SerialHub` opens a port, reads it **once**,
//! keeps a bounded backlog of recent output, and fans each chunk out to every
//! subscriber (a terminal tab, the bridge's HTTP stream, a second tab). Ports open
//! on the first subscriber and close when the last one leaves; the backlog survives
//! a close so history is not lost across an unplug.
//!
//! It is deliberately UI-independent: a terminal session can drive its
//! `SessionEventQueue` from a subscription exactly as it drives it from a device
//! read, and the bridge streams a subscription to a socket. When no hub is
//! attached a serial session opens the device itself as before, so nothing changes
//! for anyone who does not opt in.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};

use serialport::SerialPort;

use crate::SerialSessionConfig;

/// Opens a device for the hub. The default opens the OS device (the same
/// parameters a serial session uses); a test supplies a pseudo-terminal pair.
pub type DeviceOpener =
    Arc<dyn Fn(&SerialSessionConfig) -> serialport::Result<Box<dyn SerialPort>> + Send + Sync>;

/// How much of each port's recent output the hub keeps for `history`.
pub const DEFAULT_BACKLOG_BYTES: usize = 512 * 1024;
/// Live output buffered per subscriber before the reader drops the oldest for it.
const SUBSCRIBER_QUEUE_EVENTS: usize = 1024;
/// Most subscribers one port fans out to.
const MAX_SUBSCRIBERS: usize = 64;
const READ_CHUNK: usize = 8192;

/// What a subscriber receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerialHubEvent {
    Output(Vec<u8>),
    /// The device went away (unplugged, read error); the subscription is over.
    Lost(String),
}

/// What the hub knows about one port.
#[derive(Debug, Clone)]
pub struct SerialHubPortState {
    pub port_name: String,
    /// The device is open and being read right now.
    pub open: bool,
    /// Why it is not open, when a recent open failed.
    pub note: Option<String>,
    pub baud_rate: u32,
    /// How the driver identifies it, one line (`USB 0403:6001 · FT232R`).
    pub detail: Option<String>,
    pub subscribers: u32,
}

/// The serial parameters one device is opened with. Every subscriber to an open
/// port shares them (one device has one mode); a subscription asking for another
/// baud is refused rather than silently mismatched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialPortMode {
    pub baud_rate: u32,
    pub data_bits: u8,
    pub parity: String,
    pub stop_bits: String,
    pub flow_control: nyaterm_core::models::connection::SerialFlowControl,
}

impl SerialPortMode {
    pub fn from_config(config: &SerialSessionConfig) -> Self {
        Self {
            baud_rate: config.baud_rate,
            data_bits: config.data_bits,
            parity: config.parity.clone(),
            stop_bits: config.stop_bits.clone(),
            flow_control: config.flow_control,
        }
    }
}

/// A subscription or write that the hub refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialHubError {
    pub message: String,
}

impl SerialHubError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SerialHubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SerialHubError {}

struct Subscriber {
    id: u64,
    sender: SyncSender<SerialHubEvent>,
}

struct PortRuntime {
    mode: SerialPortMode,
    open: bool,
    note: Option<String>,
    detail: Option<String>,
    subscribers: Vec<Subscriber>,
    /// Set to stop the reader worker; it owns the read half and drops it on exit.
    stop: Arc<AtomicBool>,
    /// The write half, shared by every writer. Present only while open.
    writer: Option<Arc<Mutex<Box<dyn SerialPort + Send>>>>,
    backlog: Arc<Mutex<Backlog>>,
}

impl PortRuntime {
    fn state(&self, port_name: &str) -> SerialHubPortState {
        SerialHubPortState {
            port_name: port_name.to_string(),
            open: self.open,
            note: self.note.clone(),
            baud_rate: self.mode.baud_rate,
            detail: self.detail.clone(),
            subscribers: self.subscribers.len() as u32,
        }
    }

    /// The subscribers and backlog as the reader sees them this tick; `None` when
    /// nobody is listening (the reader keeps draining the device, dropping bytes).
    fn delivery(&self) -> Delivery {
        Delivery {
            subscribers: self
                .subscribers
                .iter()
                .map(|subscriber| (subscriber.id, subscriber.sender.clone()))
                .collect(),
            history: self.backlog.clone(),
        }
    }
}

/// What the reader fans bytes out to, copied out of the map so it never holds the
/// hub's lock while reading or delivering.
struct Delivery {
    subscribers: Vec<(u64, SyncSender<SerialHubEvent>)>,
    history: Arc<Mutex<Backlog>>,
}

impl Delivery {
    /// Append to the backlog and push to every subscriber, dropping the oldest
    /// output for a full one instead of stalling the reader.
    fn deliver(&self, data: &[u8]) {
        if let Ok(mut backlog) = self.history.lock() {
            backlog.push(data);
        }
        for (_, sender) in &self.subscribers {
            match sender.try_send(SerialHubEvent::Output(data.to_vec())) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {}
                Err(TrySendError::Full(_)) => {}
            }
        }
    }

    fn lost(&self, reason: &str) {
        for (_, sender) in &self.subscribers {
            // The subscriber's queue may be full of output it has not drained
            // yet; give it a moment to make room rather than dropping the one
            // event that says the device is gone. If it still cannot be
            // delivered the sender is dropped, so the receiver sees the end of
            // the channel instead of waiting forever for output that will
            // never come.
            let mut event = SerialHubEvent::Lost(reason.to_string());
            let mut attempts = 0;
            loop {
                match sender.try_send(event) {
                    Ok(()) | Err(TrySendError::Disconnected(_)) => break,
                    Err(TrySendError::Full(returned)) => {
                        attempts += 1;
                        if attempts >= 50 {
                            break;
                        }
                        event = returned;
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            }
        }
    }
}

/// A bounded byte ring per port, read as lines for `history`.
#[derive(Debug)]
struct Backlog {
    bytes: Vec<u8>,
    capacity: usize,
    /// The ring dropped bytes from the front, so the first line is a fragment.
    trimmed: bool,
}

impl Backlog {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity.min(64 * 1024)),
            capacity,
            trimmed: false,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if self.capacity == 0 {
            return;
        }
        if data.len() >= self.capacity {
            self.bytes.clear();
            self.bytes
                .extend_from_slice(&data[data.len() - self.capacity..]);
            self.trimmed = true;
            return;
        }
        self.bytes.extend_from_slice(data);
        let excess = self.bytes.len().saturating_sub(self.capacity);
        if excess > 0 {
            self.bytes.drain(..excess);
            self.trimmed = true;
        }
    }

    /// Recent output as whole lines, oldest first, at most `max_lines`.
    fn lines(&self, max_lines: usize) -> Vec<String> {
        let text = String::from_utf8_lossy(&self.bytes);
        let mut lines: Vec<&str> = text.split('\n').collect();
        // A line still being written is not history yet, and the ring's first
        // fragment (when it dropped bytes) is not a whole line.
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.pop();
        }
        if self.trimmed && lines.first().is_some_and(|line| !line.is_empty()) {
            lines.remove(0);
        }
        let start = lines.len().saturating_sub(max_lines);
        lines[start..]
            .iter()
            .filter_map(|line| {
                let line = line.trim_end_matches('\r');
                (!line.is_empty()).then(|| line.to_string())
            })
            .collect()
    }
}

struct HubShared {
    ports: Mutex<HashMap<String, PortRuntime>>,
    next_subscription: AtomicU64,
    /// Where persistent day logs are written (`<root>/<port>/YYYY-MM-DD.log`).
    /// `None` keeps logs in memory only, as before.
    log_root: Mutex<Option<std::path::PathBuf>>,
}

/// One owner of serial devices for the whole process. Clone it freely; every
/// clone shares the same ports.
#[derive(Clone)]
pub struct SerialHub {
    shared: Arc<HubShared>,
    backlog_bytes: usize,
    open: DeviceOpener,
}

impl Default for SerialHub {
    fn default() -> Self {
        Self::new(DEFAULT_BACKLOG_BYTES)
    }
}

impl SerialHub {
    pub fn new(backlog_bytes: usize) -> Self {
        Self::with_opener(
            backlog_bytes,
            Arc::new(crate::transport_io::open_serial_port),
        )
    }

    /// A hub whose devices come from `open` — a pseudo-terminal in tests, so the
    /// hub's fan-out, backlog and lifecycle can be driven without hardware.
    pub fn with_opener(backlog_bytes: usize, open: DeviceOpener) -> Self {
        Self {
            shared: Arc::new(HubShared {
                ports: Mutex::new(HashMap::new()),
                next_subscription: AtomicU64::new(1),
                log_root: Mutex::new(None),
            }),
            backlog_bytes,
            open,
        }
    }

    /// Persist every port's output under `root` (`<root>/<port>/YYYY-MM-DD.log`).
    /// `None` turns persistence off; the in-memory backlog is unaffected.
    pub fn set_log_root(&self, root: Option<std::path::PathBuf>) {
        if let Ok(mut slot) = self.shared.log_root.lock() {
            *slot = root;
        }
    }

    fn log_root(&self) -> Option<std::path::PathBuf> {
        self.shared
            .log_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, PortRuntime>> {
        self.shared
            .ports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Every port the hub has seen, open or not, in natural order.
    pub fn states(&self) -> Vec<SerialHubPortState> {
        let mut states: Vec<SerialHubPortState> = self
            .lock()
            .iter()
            .map(|(name, runtime)| runtime.state(name))
            .collect();
        states.sort_by(|left, right| {
            nyaterm_core::natural_order::natural_compare(
                left.port_name.as_str(),
                right.port_name.as_str(),
            )
        });
        states
    }

    pub fn state(&self, port_name: &str) -> Option<SerialHubPortState> {
        self.lock()
            .get(port_name)
            .map(|runtime| runtime.state(port_name))
    }

    /// Subscribe to `config.port_name`, opening it if this is the first subscriber.
    ///
    /// `history_lines` caps the backlog captured at subscribe time — what a terminal
    /// tab shows when it opens and what `GET .../console?history=1` seeds with.
    pub fn subscribe(
        &self,
        config: &SerialSessionConfig,
        history_lines: usize,
    ) -> Result<SerialSubscription, SerialHubError> {
        let port_name = config.port_name.trim().to_string();
        if port_name.is_empty() {
            return Err(SerialHubError::new("缺少串口设备名"));
        }
        let mode = SerialPortMode::from_config(config);
        let id = self
            .shared
            .next_subscription
            .fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::sync_channel(SUBSCRIBER_QUEUE_EVENTS);

        // Cheap checks first, then open outside the lock, then re-check under it:
        // opening a device can be slow, and two first-callers must not both open
        // the same tty.
        {
            let ports = self.lock();
            check_subscribable(ports.get(&port_name), &mode)?;
        }
        let needs_open = self
            .lock()
            .get(&port_name)
            .is_none_or(|runtime| !runtime.open);
        if needs_open {
            let device = (self.open)(config);
            let mut ports = self.lock();
            if ports.get(&port_name).is_none_or(|runtime| !runtime.open) {
                match device {
                    Ok(device) => self.install_reader(&mut ports, &port_name, mode.clone(), device),
                    Err(error) => {
                        let message = error.to_string();
                        let entry = ports
                            .entry(port_name.clone())
                            .or_insert_with(|| PortRuntime {
                                mode: mode.clone(),
                                open: false,
                                note: None,
                                detail: None,
                                subscribers: Vec::new(),
                                stop: Arc::new(AtomicBool::new(true)),
                                writer: None,
                                backlog: Arc::new(Mutex::new(Backlog::new(self.backlog_bytes))),
                            });
                        entry.note = Some(message.clone());
                        return Err(SerialHubError::new(message));
                    }
                }?;
            }
        }

        let mut ports = self.lock();
        let runtime = ports
            .get_mut(&port_name)
            .ok_or_else(|| SerialHubError::new(format!("{port_name} 打不开")))?;
        check_subscribable(Some(runtime), &mode)?;
        let history = runtime
            .backlog
            .lock()
            .map(|backlog| backlog.lines(history_lines))
            .unwrap_or_default();
        runtime.subscribers.push(Subscriber { id, sender });
        Ok(SerialSubscription {
            history,
            core: Arc::new(SerialPortLease {
                receiver: Mutex::new(Some(receiver)),
                port_name,
                id,
                hub: self.clone(),
                mode,
            }),
        })
    }

    /// Install a freshly opened device and its reader worker. The map guard is
    /// held so the open and the reader live together in one entry.
    fn install_reader(
        &self,
        ports: &mut HashMap<String, PortRuntime>,
        port_name: &str,
        mode: SerialPortMode,
        device: Box<dyn SerialPort>,
    ) -> Result<(), SerialHubError> {
        let mut reader = device
            .try_clone()
            .map_err(|error| SerialHubError::new(error.to_string()))?;
        let writer: Arc<Mutex<Box<dyn SerialPort + Send>>> = Arc::new(Mutex::new(device));
        let detail = crate::session::serial_port_info_of(port_name).and_then(|info| info.detail());
        let stop = Arc::new(AtomicBool::new(false));
        let backlog = ports.remove(port_name).map_or_else(
            || Arc::new(Mutex::new(Backlog::new(self.backlog_bytes))),
            |runtime| runtime.backlog,
        );
        ports.insert(
            port_name.to_string(),
            PortRuntime {
                mode,
                open: true,
                note: None,
                detail,
                subscribers: Vec::new(),
                stop: stop.clone(),
                writer: Some(writer),
                backlog,
            },
        );

        let shared = Arc::clone(&self.shared);
        let worker_stop = stop.clone();
        let name = port_name.to_string();
        let initial_log_root = self.log_root();
        nyaterm_core::runtime::worker::spawn(format!("serial-hub-reader-{name}"), move || {
            let mut buffer = vec![0_u8; READ_CHUNK];
            let mut log_root_seen = initial_log_root.clone();
            let mut log_writer =
                initial_log_root.map(|root| crate::serial_log::SerialLogWriter::new(root, &name));
            while !worker_stop.load(Ordering::Relaxed) {
                match reader.read(&mut buffer) {
                    Ok(0) => continue,
                    Ok(read) => {
                        let root = shared.log_root.lock().ok().and_then(|slot| slot.clone());
                        if root != log_root_seen {
                            if let Some(writer) = log_writer.as_mut() {
                                writer.finish();
                            }
                            log_writer = root
                                .clone()
                                .map(|root| crate::serial_log::SerialLogWriter::new(root, &name));
                            log_root_seen = root;
                        }
                        if let Some(writer) = log_writer.as_mut() {
                            writer.push(&buffer[..read]);
                        }
                        // Read the subscribers *after* the read: one that joined
                        // while this read was parked must still get the bytes.
                        // (A closed one is skipped — it is gone from the list.)
                        let delivery = shared
                            .ports
                            .lock()
                            .ok()
                            .and_then(|ports| ports.get(&name).map(PortRuntime::delivery));
                        if let Some(delivery) = delivery {
                            delivery.deliver(&buffer[..read]);
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        let reason = format!("串口读取失败：{error}");
                        let delivery = shared
                            .ports
                            .lock()
                            .ok()
                            .and_then(|ports| ports.get(&name).map(PortRuntime::delivery));
                        if let Some(delivery) = delivery {
                            delivery.lost(&reason);
                        }
                        if let Ok(mut ports) = shared.ports.lock()
                            && let Some(runtime) = ports.get_mut(&name)
                        {
                            runtime.open = false;
                            runtime.note = Some(reason);
                            runtime.writer = None;
                            // The device is gone: every subscription ends here.
                            // Dropping the senders closes the channels of any
                            // subscriber that could not take the `lost` event
                            // (a full queue), so nothing waits for output that
                            // will never come.
                            runtime.subscribers.clear();
                        }
                        break;
                    }
                }
            }
            if let Some(writer) = log_writer.as_mut() {
                writer.finish();
            }
        })
        .map_err(|error| SerialHubError::new(format!("起不了串口读线程：{error}")))?;
        Ok(())
    }

    /// Remove one subscriber; closes the device when it was the last.
    fn unsubscribe(&self, port_name: &str, id: u64) {
        let mut ports = self.lock();
        let Some(runtime) = ports.get_mut(port_name) else {
            return;
        };
        runtime.subscribers.retain(|subscriber| subscriber.id != id);
        if runtime.subscribers.is_empty() && runtime.open {
            runtime.stop.store(true, Ordering::Relaxed);
            runtime.open = false;
            runtime.writer = None;
        }
    }

    /// Write bytes to a port the hub holds open.
    pub fn write(&self, port_name: &str, data: &[u8]) -> Result<(), SerialHubError> {
        // Clone the writer handle and let the map go before touching the
        // device: a write can wait on hardware flow control, and holding the
        // hub's map lock there would stall every reader's fan-out and every
        // subscriber lookup for as long as the board does not drain.
        let writer = {
            let ports = self.lock();
            let Some(runtime) = ports.get(port_name) else {
                return Err(SerialHubError::new(format!("{port_name} 没有打开")));
            };
            let Some(writer) = runtime.writer.as_ref() else {
                return Err(SerialHubError::new(format!("{port_name} 没有打开")));
            };
            Arc::clone(writer)
        };
        let mut writer = writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writer
            .write_all(data)
            .map_err(|error| SerialHubError::new(error.to_string()))
    }

    /// A subscription for a terminal session: the hub opens the port if needed,
    /// `history` seeds the session's first lines, and every output chunk is
    /// handed to `on_output` (a `Lost` to `on_lost`, then the loop ends). The
    /// returned lease keeps the port open for the session's life; dropping it
    /// closes the device when no other subscriber remains.
    pub fn attach_session<OnOutput>(
        &self,
        config: &SerialSessionConfig,
        session_id: &str,
        history_lines: usize,
        on_output: OnOutput,
        on_lost: impl FnOnce(String) + Send + 'static,
        stop: Arc<AtomicBool>,
    ) -> Result<(Arc<SerialPortLease>, Vec<String>), SerialHubError>
    where
        OnOutput: Fn(Vec<u8>) + Send + 'static,
    {
        let subscription = self.subscribe(config, history_lines)?;
        let history = subscription.history().to_vec();
        let lease = subscription.lease();
        let receiver = subscription
            .take_receiver()
            .ok_or_else(|| SerialHubError::new("这个串口已经接管"))?;
        nyaterm_core::runtime::worker::spawn(
            format!("serial-hub-session-{session_id}"),
            move || {
                while !stop.load(Ordering::Relaxed) {
                    match receiver.recv_timeout(std::time::Duration::from_millis(50)) {
                        Ok(SerialHubEvent::Output(data)) => on_output(data),
                        Ok(SerialHubEvent::Lost(reason)) => {
                            on_lost(reason);
                            break;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            },
        )
        .map_err(|error| SerialHubError::new(format!("起不了串口会话线程：{error}")))?;
        Ok((lease, history))
    }

    /// The backlog of a port the hub has seen, as lines, even while closed.
    pub fn history(&self, port_name: &str, max_lines: usize) -> Vec<String> {
        self.lock()
            .get(port_name)
            .and_then(|runtime| {
                runtime
                    .backlog
                    .lock()
                    .ok()
                    .map(|backlog| backlog.lines(max_lines))
            })
            .unwrap_or_default()
    }
}

fn check_subscribable(
    runtime: Option<&PortRuntime>,
    mode: &SerialPortMode,
) -> Result<(), SerialHubError> {
    match runtime {
        Some(runtime) if runtime.open && &runtime.mode != mode => {
            Err(SerialHubError::new(format!(
                "已经以 {} baud 打开（另一个窗口在用），不能同时用 {} baud",
                runtime.mode.baud_rate, mode.baud_rate
            )))
        }
        Some(runtime) if runtime.subscribers.len() >= MAX_SUBSCRIBERS => {
            Err(SerialHubError::new("这个串口的订阅者太多"))
        }
        _ => Ok(()),
    }
}

/// The unsubscribe-on-drop half of a subscription, shared so a worker can keep the
/// port open while the caller's handle is alive and close it only when nothing
/// holds it any more.
pub struct SerialPortLease {
    receiver: Mutex<Option<Receiver<SerialHubEvent>>>,
    port_name: String,
    id: u64,
    hub: SerialHub,
    mode: SerialPortMode,
}

impl Drop for SerialPortLease {
    fn drop(&mut self) {
        self.hub.unsubscribe(&self.port_name, self.id);
    }
}

/// One subscriber's handle. Dropping it unsubscribes.
pub struct SerialSubscription {
    history: Vec<String>,
    core: Arc<SerialPortLease>,
}

impl SerialSubscription {
    pub fn port_name(&self) -> &str {
        &self.core.port_name
    }

    pub fn mode(&self) -> &SerialPortMode {
        &self.core.mode
    }

    /// The backlog from when this subscription started, as whole lines.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// The live channel: `Output` chunks until `Lost`. The channel is single
    /// consumer: take it once, from one thread; a second call is `None`.
    pub fn take_receiver(&self) -> Option<Receiver<SerialHubEvent>> {
        self.core
            .receiver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// A shared handle that keeps the port open while a worker owns it.
    pub fn lease(&self) -> Arc<SerialPortLease> {
        Arc::clone(&self.core)
    }
}

#[cfg(test)]
mod fixture_tests {
    use super::{SerialHub, SerialHubEvent};
    use crate::SerialSessionConfig;
    use serialport::SerialPort;
    use std::collections::VecDeque;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    /// An in-memory serial device: the test feeds it bytes and reads what the hub
    /// writes. Every clone shares the same queues, the way one tty's fds do.
    #[derive(Clone, Default)]
    struct FakePort(Arc<FakeInner>);

    #[derive(Default)]
    struct FakeInner {
        incoming: Mutex<VecDeque<u8>>,
        ready: Condvar,
        written: Mutex<Vec<u8>>,
        broken: std::sync::atomic::AtomicBool,
    }

    impl FakePort {
        fn feed(&self, data: &[u8]) {
            self.0.incoming.lock().unwrap().extend(data.iter().copied());
            self.0.ready.notify_all();
        }
        fn written(&self) -> Vec<u8> {
            self.0.written.lock().unwrap().clone()
        }
        fn break_device(&self) {
            self.0
                .broken
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.0.ready.notify_all();
        }
    }

    impl std::io::Read for FakePort {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let mut incoming = self.0.incoming.lock().unwrap();
            while incoming.is_empty() {
                if self.0.broken.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(std::io::Error::other("adapter unplugged"));
                }
                let (guard, timeout) = self
                    .0
                    .ready
                    .wait_timeout(incoming, Duration::from_millis(20))
                    .unwrap();
                incoming = guard;
                if timeout.timed_out() && incoming.is_empty() {
                    if self.0.broken.load(std::sync::atomic::Ordering::SeqCst) {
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

    impl std::io::Write for FakePort {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.written.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SerialPort for FakePort {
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

    fn fake_hub() -> (SerialHub, FakePort) {
        let port = FakePort::default();
        let opened = port.clone();
        let hub = SerialHub::with_opener(
            1024,
            Arc::new(move |_config| Ok(Box::new(opened.clone()) as Box<dyn SerialPort>)),
        );
        (hub, port)
    }

    fn config() -> SerialSessionConfig {
        SerialSessionConfig {
            port_name: "FAKE0".to_string(),
            ..SerialSessionConfig::default()
        }
    }

    fn drain_until(receiver: &std::sync::mpsc::Receiver<SerialHubEvent>, needle: &str) -> String {
        let mut text = String::new();
        while !text.contains(needle) {
            match receiver.recv_timeout(Duration::from_secs(3)) {
                Ok(SerialHubEvent::Output(data)) => text.push_str(&String::from_utf8_lossy(&data)),
                Ok(SerialHubEvent::Lost(reason)) => panic!("lost: {reason}"),
                Err(_) => break,
            }
        }
        text
    }

    #[test]
    fn two_subscribers_see_the_same_bytes_and_one_owner_reads_the_device() {
        let (hub, port) = fake_hub();
        let first = hub.subscribe(&config(), 100).expect("first subscribe");
        let second = hub.subscribe(&config(), 100).expect("second subscribe");
        let first_rx = first.take_receiver().expect("first receiver");
        let second_rx = second.take_receiver().expect("second receiver");

        port.feed(b"boot line 1\nboot line 2\n");
        for text in [
            drain_until(&first_rx, "boot line 2"),
            drain_until(&second_rx, "boot line 2"),
        ] {
            assert!(
                text.contains("boot line 1") && text.contains("boot line 2"),
                "{text:?}"
            );
        }

        // Input goes through the single writer to the board.
        hub.write("FAKE0", b"ls\r").expect("write");
        assert_eq!(port.written(), b"ls\r");

        // The backlog is visible to a late subscriber.
        let late = hub.subscribe(&config(), 100).expect("late subscribe");
        assert!(
            late.history()
                .iter()
                .any(|line| line.contains("boot line 1")),
            "{:?}",
            late.history()
        );

        let state = hub.state("FAKE0").expect("state");
        assert!(state.open);
        assert_eq!(state.subscribers, 3);
        drop(first);
        drop(second);
        drop(late);
        for _ in 0..100 {
            if !hub.state("FAKE0").expect("state").open {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the last unsubscribe closes the device");
    }

    #[test]
    fn a_second_subscriber_with_another_baud_is_refused() {
        let (hub, _port) = fake_hub();
        let _held = hub.subscribe(&config(), 10).expect("first");
        let mut other = config();
        other.baud_rate = 9600;
        let error = match hub.subscribe(&other, 10) {
            Ok(_) => panic!("a different baud is refused"),
            Err(error) => error,
        };
        assert!(error.message.contains("115200"), "{}", error.message);
    }

    /// An unplugged adapter ends *every* subscriber with a reason, and closes
    /// their channels so no reader waits forever for output that will never
    /// come (the bridge's HTTP stream must see `lost` and end).
    #[test]
    fn a_device_that_goes_away_ends_every_subscription_with_a_reason() {
        let port = FakePort::default();
        let opened = port.clone();
        let hub = SerialHub::with_opener(
            1024,
            Arc::new(move |_config| Ok(Box::new(opened.clone()) as Box<dyn SerialPort>)),
        );
        let first = hub.subscribe(&config(), 10).expect("first subscribe");
        let second = hub.subscribe(&config(), 10).expect("second subscribe");
        let first_rx = first.take_receiver().expect("first receiver");
        let second_rx = second.take_receiver().expect("second receiver");
        // Present until unplugged.
        port.feed(b"still alive\n");
        assert!(drain_until(&first_rx, "still alive").contains("still alive"));

        port.break_device();
        for (name, receiver) in [("first", first_rx), ("second", second_rx)] {
            let mut saw_lost = None;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(SerialHubEvent::Output(_)) => continue,
                    Ok(SerialHubEvent::Lost(reason)) => {
                        saw_lost = Some(reason);
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
            let reason = saw_lost.unwrap_or_else(|| panic!("{name} subscriber saw no lost event"));
            assert!(reason.contains("adapter unplugged"), "{name}: {reason}");
            // The channel ends after lost, so a reader loop finishes.
            assert!(matches!(
                receiver.recv_timeout(Duration::from_secs(3)),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
            ));
        }
        assert!(!hub.state("FAKE0").expect("state").open);
    }

    /// A subscriber whose queue is full of undelivered output still learns the
    /// device went away (the lost event is retried, not dropped), and one that
    /// never drains still gets its channel closed.
    #[test]
    fn a_full_subscriber_queue_still_learns_the_device_went_away() {
        use super::Delivery;
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        sender.send(SerialHubEvent::Output(b"a".to_vec())).unwrap();
        sender.send(SerialHubEvent::Output(b"b".to_vec())).unwrap();
        let delivery = Delivery {
            subscribers: vec![(1, sender)],
            history: Arc::new(Mutex::new(super::Backlog::new(16))),
        };
        let drainer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let mut seen = Vec::new();
            while let Ok(event) = receiver.recv_timeout(Duration::from_secs(3)) {
                match event {
                    SerialHubEvent::Output(data) => {
                        seen.push(String::from_utf8_lossy(&data).into_owned())
                    }
                    SerialHubEvent::Lost(_) => {
                        seen.push("lost".into());
                        break;
                    }
                }
            }
            seen
        });
        delivery.lost("adapter unplugged");
        let seen = drainer.join().expect("drainer");
        assert_eq!(seen, vec!["a", "b", "lost"]);
    }
}
