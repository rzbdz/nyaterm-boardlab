//! Bringing a serial tab back by itself.
//!
//! A USB adapter is unplugged and plugged back, or the board re-enumerates to
//! another name (`COM17` → `COM3`, `/dev/ttyUSB0` → `/dev/ttyUSB1`). A person at a
//! bench expects their console to come back — not a dialog asking which device and
//! at what baud. So a serial tab that loses its device is remembered in a queue and
//! retried on a backoff; when the machine lists a port again whose USB identity is
//! the lost one (vendor/product and serial number, or the product string), the tab
//! is reopened at the framing it had.
//!
//! It is deliberately quiet: no modal, no prompt, and a failed attempt only logs.
//! `settings.serial_bridge.auto_reconnect` turns it off; a person can still pick a
//! device by hand from the failed pane, which cancels the pending retry.

use std::time::Duration;

use gpui::Context;

use crate::features::session::SerialConnectSelection;
use crate::features::NyaTermApp;
use crate::models::SessionLaunchConfig;

/// How long to wait before the next look for the lost device, growing to a cap.
/// Enumerating serial ports opens handles, so a device that stays away is not
/// polled every frame.
const FIRST_WAIT: Duration = Duration::from_millis(1_200);
const MAX_WAIT: Duration = Duration::from_secs(15);

/// A serial tab whose device went away and is waiting to be found again.
pub(in crate::features) struct SerialReconnectWait {
    /// The port's stable identity, once the port list that still knew the device
    /// arrived (see `serial_identity`); `None` until then.
    pub identity: Option<String>,
    /// The lost port's name, used when its identity is never learned.
    pub port: String,
    /// The framing the tab had; the reopened tab speaks the same mode.
    pub baud_rate: u32,
    /// Attempts made so far, for the backoff.
    pub attempts: u32,
}

impl SerialReconnectWait {
    fn next_wait(&self) -> Duration {
        let exponent = self.attempts.min(6);
        (FIRST_WAIT * 2u32.pow(exponent)).min(MAX_WAIT)
    }
}

impl NyaTermApp {
    /// Remember a serial tab whose device went away, for a quiet retry. Called on
    /// the transport's `lost` event, before the tab is marked disconnected.
    pub(in crate::features) fn queue_serial_reconnect(
        &mut self,
        session_id: &str,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.summary().serial_bridge.auto_reconnect {
            return;
        }
        let Some(metadata) = self.session.metadata(session_id) else {
            return;
        };
        let SessionLaunchConfig::Serial(config) = &metadata.launch_config else {
            return;
        };
        // The tab's own port may already be gone from the last listing. Then the
        // identity is learned from the next listing that still has it (or from
        // the bridge's `uid` via the panel); until it is, the retry matches the
        // device's old name, so a board that comes back under the same name works.
        let identity = self
            .connection_state
            .serial_ports()
            .iter()
            .find(|info| info.port_name == config.port_name)
            .map(|info| serial_identity(info));
        let baud_rate = config.baud_rate;
        self.serial_reconnect_wait.insert(
            session_id.to_string(),
            SerialReconnectWait {
                identity,
                port: config.port_name.clone(),
                baud_rate,
                attempts: 0,
            },
        );
        self.request_connection_serial_ports_refresh(cx);
        self.schedule_serial_reconnect_probe(session_id.to_string(), cx);
    }

    /// Forget a pending retry (a person chose a device, closed the tab, or the tab
    /// came back).
    pub(in crate::features) fn cancel_serial_reconnect(&mut self, session_id: &str) {
        self.serial_reconnect_wait.remove(session_id);
    }

    /// Look for the lost device once, after this attempt's wait; reopen it when it
    /// is back, otherwise look again with a longer wait.
    fn schedule_serial_reconnect_probe(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(wait) = self.serial_reconnect_wait.get(&session_id) else {
            return;
        };
        let delay = wait.next_wait();
        let app = cx.weak_entity();
        let scheduler = self.blocking_jobs.clone();
        // Enumerate on the blocking pool, then act on the result on the UI thread:
        // a device that is unplugged makes Windows answer slowly, and a blocking
        // list there would freeze the window for every retry.
        let manager = self.session.manager_handle();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(delay).await;
            let task = scheduler.submit_task("serial-auto-reconnect", move |_| {
                manager.list_serial_ports().unwrap_or_default()
            });
            let ports = crate::features::runtime_jobs::await_blocking_job(task)
                .await
                .unwrap_or_default();
            let _ = app.update(cx, |app, cx| {
                app.probe_serial_reconnect(&session_id, ports, cx);
            });
        })
        .detach();
    }

    fn probe_serial_reconnect(
        &mut self,
        session_id: &str,
        ports: Vec<nyaterm_transport::SerialPortInfo>,
        cx: &mut Context<Self>,
    ) {
        let Some(wait) = self.serial_reconnect_wait.get_mut(session_id) else {
            return;
        };
        // The tab is gone (closed) or live again (a reconnect succeeded and the
        // old id was retired): nothing left to bring back.
        if !self.session.has_session(session_id) || !self.session.is_disconnected(session_id) {
            self.serial_reconnect_wait.remove(session_id);
            return;
        }
        if !self.settings.summary().serial_bridge.auto_reconnect {
            self.serial_reconnect_wait.remove(session_id);
            return;
        }
        // A tab the person is already bringing back is not ours to touch.
        if self.session.session_is_busy(session_id)
            || self.session.start_reconnect_is_pending(session_id)
        {
            self.schedule_serial_reconnect_probe(session_id.to_string(), cx);
            return;
        }
        // The listing this probe read is the freshest knowledge of any device:
        // if the tab's own port was still there, its identity is settled now and
        // stays, so later listings match on the adapter, not the name.
        if wait.identity.is_none()
            && let Some(known) = ports.iter().find(|info| info.port_name == wait.port)
        {
            wait.identity = Some(serial_identity(known));
        }
        let identity = wait.identity.clone();
        // The same port name is always the strongest match. An adapter without a
        // USB serial number (two identical CH340s, say) has no identity that tells
        // them apart, so a rename alone cannot be followed safely: such a device
        // is only reopened under the name it had.
        let found = ports
            .iter()
            .find(|info| info.port_name == wait.port)
            .or_else(|| {
                ports.iter().find(|info| {
                    identity
                        .as_deref()
                        .is_some_and(|identity| serial_identity(info) == identity)
                        && serial_identity_is_unique(info)
                })
            })
            .map(|info| info.port_name.clone());
        let Some(found) = found else {
            wait.attempts = wait.attempts.saturating_add(1);
            self.schedule_serial_reconnect_probe(session_id.to_string(), cx);
            return;
        };
        let baud_rate = wait.baud_rate;
        wait.attempts = wait.attempts.saturating_add(1);
        // Re-open through the manual-selection path. On success the old tab id is
        // retired and the next probe drops this wait; a failed attempt leaves the
        // tab disconnected, so the next probe tries again.
        self.reopen_serial_tab(session_id, found, baud_rate, cx);
        self.schedule_serial_reconnect_probe(session_id.to_string(), cx);
    }

    /// Reopen the tab on `port` through the manual selection path, so the failure
    /// pane offers no prompt for a device that was just found.
    fn reopen_serial_tab(
        &mut self,
        session_id: &str,
        port: String,
        baud_rate: u32,
        cx: &mut Context<Self>,
    ) {
        if self.session.session_is_busy(session_id)
            || self.session.start_reconnect_is_pending(session_id)
        {
            return;
        }
        let selection = SerialConnectSelection {
            port_name: port,
            baud_rate,
        };
        let app = cx.weak_entity();
        let session_id = session_id.to_string();
        // Reconnecting needs the main window (it shows the tab); run it there.
        cx.defer(move |cx| {
            let _ = NyaTermApp::update_in_main_window(&app, cx, |app, window, cx| {
                app.reconnect_session_with_serial_selection(
                    session_id.clone(),
                    Some(selection),
                    window,
                    cx,
                );
            });
        });
    }
}

/// Whether an adapter's identity distinguishes it from every other one: only a
/// device that reports a USB serial number is guaranteed to (two adapters of the
/// same model without one are told apart only by their port name).
pub(in crate::features) fn serial_identity_is_unique(info: &nyaterm_transport::SerialPortInfo) -> bool {
    info.usb_serial
        .as_deref()
        .is_some_and(|serial| !serial.trim().is_empty())
}

/// The stable identity of a serial device across re-enumeration (the same rule
/// the HTTP bridge lists ports with, so a panel and a tab agree).
pub(in crate::features) fn serial_identity(info: &nyaterm_transport::SerialPortInfo) -> String {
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
        && !product.trim().is_empty()
    {
        parts.push(product.trim().to_string());
    }
    if parts.is_empty() {
        format!("port:{}", info.port_name)
    } else {
        parts.join(":")
    }
}

#[cfg(test)]
mod tests {
    use super::{serial_identity, serial_identity_is_unique};
    use nyaterm_transport::{SerialPortInfo, SerialPortTransport};

    fn port(name: &str, vid: u16, pid: u16, serial: Option<&str>, product: Option<&str>) -> SerialPortInfo {
        SerialPortInfo {
            port_name: name.to_string(),
            product: product.map(str::to_string),
            manufacturer: None,
            usb_vid: Some(vid),
            usb_pid: Some(pid),
            usb_serial: serial.map(str::to_string),
            transport: SerialPortTransport::Usb,
        }
    }

    /// The retry finds the device after a replug that renamed the port: the
    /// identity is the adapter's (vid:pid:serial), never the port name.
    #[test]
    fn a_replug_under_another_name_keeps_the_same_identity() {
        let before = port("COM5", 0x0403, 0x6001, Some("A50285BI"), Some("FT232R"));
        let after = port("COM17", 0x0403, 0x6001, Some("A50285BI"), Some("FT232R"));
        assert_eq!(serial_identity(&before), "0403:6001:A50285BI");
        assert_eq!(serial_identity(&after), serial_identity(&before));
        assert!(serial_identity_is_unique(&after));
    }

    /// Two identical adapters that expose no serial number are not told apart by
    /// identity alone, so a rename must not be followed across them.
    #[test]
    fn identical_adapters_without_a_serial_are_not_unique() {
        let first = port("COM5", 0x1a86, 0x7523, None, Some("USB Serial"));
        let second = port("COM17", 0x1a86, 0x7523, None, Some("USB Serial"));
        assert_eq!(serial_identity(&first), serial_identity(&second));
        assert!(!serial_identity_is_unique(&first));
    }

    /// A device the driver cannot identify still has one: its port, so a retry
    /// under the same name works.
    #[test]
    fn an_unidentified_device_falls_back_to_its_port() {
        let mut info = port("COM9", 0, 0, None, None);
        info.usb_vid = None;
        info.usb_pid = None;
        assert_eq!(serial_identity(&info), "port:COM9");
        assert!(!serial_identity_is_unique(&info));
    }
}
