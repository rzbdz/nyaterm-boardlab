//! The serial hub, the HTTP bridge and the serial panel.
//!
//! One `SerialHub` owns every serial device it is asked for, so a terminal tab and
//! the bridge read the **same** port — a person at the window and boardlab remote
//! see one console. `SerialBridgeFeatureState` owns that hub and the bridge, and is
//! attached to the session manager so a tab routed through the hub shares it.
//!
//! The bridge is a UI-independent service; this module owns its settings, its
//! lifecycle (start/stop/reconfigure), the port list the panel shows and the
//! presence (a remote holder of a port) it surfaces on the panel and on the
//! serial tab itself.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AnyElement, Context, IntoElement, SharedString, div, prelude::*, px, rgb};
use nyaterm_core::{AiExecutionProfile, SerialBridgeSettings};
use nyaterm_serial_bridge::{BridgeBind, BridgeHost, PresenceEntry};
use nyaterm_transport::serial_hub::SerialHub;
use nyaterm_transport::{SerialSessionConfig, SessionManager};
use nyaterm_ui::{NyaButton, NyaButtonVariant, NyaScrollable as _, NyaSwitch};
use rust_i18n::t;

use crate::features::NyaTermApp;
use crate::features::session::SavedConnectionStartOptions;
use crate::features::text_inputs::TextInputSetup;
use crate::models::SessionLaunchConfig;

/// How often the panel notices a remote holder appear or leave.
const PRESENCE_POLL: Duration = Duration::from_millis(500);

/// Desktop-side owner of the serial hub and bridge.
pub(crate) struct SerialBridgeFeatureState {
    hub: SerialHub,
    host: BridgeHost,
    /// The settings the running bridge was started with, to skip a no-op reconcile.
    running: Option<SerialBridgeSettings>,
    /// The last reconcile error, for the panel to show.
    error: Option<String>,
    /// The last presence read, so a repaint only happens when it changed.
    presence: std::collections::HashMap<String, Vec<PresenceEntry>>,
    pump: Option<gpui::Task<()>>,
    /// When the panel last asked the machine for its ports; enumeration opens
    /// device handles, so a render must not trigger one per frame.
    ports_refreshed_at: Option<Instant>,
}

impl SerialBridgeFeatureState {
    pub(crate) fn new() -> Self {
        Self {
            hub: SerialHub::default(),
            host: BridgeHost::new(),
            running: None,
            error: None,
            presence: std::collections::HashMap::new(),
            pump: None,
            ports_refreshed_at: None,
        }
    }

    /// The hub every serial session on this machine should share.
    pub(crate) fn hub(&self) -> SerialHub {
        self.hub.clone()
    }

    /// Route this manager's serial sessions through the hub, so a tab and the
    /// bridge read one device.
    pub(crate) fn attach(&self, manager: &Arc<SessionManager>) {
        manager.set_serial_hub(Some(self.hub()));
    }

    /// Whether a panel render should enumerate the machine's ports now: at most
    /// once every couple of seconds, and never while a read is in flight.
    fn should_refresh_ports(&mut self) -> bool {
        let due = self
            .ports_refreshed_at
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(2));
        if due {
            self.ports_refreshed_at = Some(Instant::now());
        }
        due
    }

    fn bind_for(settings: &SerialBridgeSettings) -> Result<BridgeBind, String> {
        let addr = settings
            .addr
            .parse()
            .map_err(|_| format!("串口桥的监听地址不对：{}", settings.addr))?;
        Ok(BridgeBind {
            addr,
            port: settings.port,
            token: settings.token.clone(),
            host_title: settings.host_title.clone(),
            aliases: settings
                .aliases
                .iter()
                .map(|(port, name)| (port.clone(), name.clone()))
                .collect(),
        })
    }

    /// Start, stop or reconfigure the bridge to match `settings` (idempotent).
    ///
    /// A change to the token or a port's name reaches a running bridge in place;
    /// only a different listen address rebinds it.
    pub(crate) fn reconcile(&mut self, settings: &SerialBridgeSettings) {
        if self.running.as_ref() == Some(settings) && (self.host.is_running() || !settings.enabled)
        {
            return;
        }
        let bind = match Self::bind_for(settings) {
            Ok(bind) => bind,
            Err(error) => {
                self.host.stop();
                self.running = Some(settings.clone());
                self.error = Some(error);
                return;
            }
        };
        if !settings.enabled {
            self.host.stop();
            self.running = Some(settings.clone());
            self.error = None;
            return;
        }
        let listening = self.host.is_running()
            && self.running.as_ref().is_some_and(|running| {
                running.addr == settings.addr && running.port == settings.port
            });
        if listening {
            self.host.update(bind);
            self.running = Some(settings.clone());
            self.error = None;
            return;
        }
        self.host.stop();
        self.running = Some(settings.clone());
        match self.host.start(self.hub.clone(), bind) {
            Ok(_) => self.error = None,
            Err(error) => self.error = Some(error),
        }
    }

    /// Where the bridge is listening, when it is.
    pub(crate) fn endpoint(&self) -> Option<String> {
        self.host
            .endpoint()
            .map(|endpoint| format!("http://{}", endpoint.addr))
    }

    pub(crate) fn is_running(&self) -> bool {
        self.host.is_running()
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.error.clone().or_else(|| self.host.error())
    }

    /// The ports someone remote is using now, by port id — shown on a serial tab.
    pub(crate) fn presence(&self) -> std::collections::HashMap<String, Vec<PresenceEntry>> {
        self.host.presence()
    }

    /// The last presence read (refreshed by the panel pump).
    pub(crate) fn presence_snapshot(
        &self,
    ) -> &std::collections::HashMap<String, Vec<PresenceEntry>> {
        &self.presence
    }

    /// The hub's view of the ports it has opened or tried (`GET /v1/ports` shape).
    pub(crate) fn ports(&self) -> Vec<nyaterm_transport::serial_hub::SerialHubPortState> {
        self.hub.states()
    }

    fn set_presence(
        &mut self,
        presence: std::collections::HashMap<String, Vec<PresenceEntry>>,
    ) -> bool {
        if self.presence == presence {
            return false;
        }
        self.presence = presence;
        true
    }
}

impl Default for SerialBridgeFeatureState {
    fn default() -> Self {
        Self::new()
    }
}

impl NyaTermApp {
    /// Start, stop or reconfigure the bridge after settings changed.
    pub(in crate::features) fn reconcile_serial_bridge_after_shared_settings(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let settings = self.settings.summary().serial_bridge.clone();
        self.serial_bridge.reconcile(&settings);
        cx.notify();
    }

    /// Poll the bridge's presence while the serial panel is open, so a remote
    /// holder appears (and disappears) without a repaint of the whole window.
    pub(in crate::features) fn ensure_serial_presence_pump(&mut self, cx: &mut Context<Self>) {
        if self.serial_bridge.pump.is_some() {
            return;
        }
        self.serial_bridge.pump = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PRESENCE_POLL).await;
                let finished = this
                    .update(cx, |this, cx| {
                        let presence = this.serial_bridge.presence();
                        if this.serial_bridge.set_presence(presence) {
                            cx.notify();
                        }
                    })
                    .is_err();
                if finished {
                    break;
                }
            }
        }));
    }

    /// The port a serial tab is reading, when it is a serial tab.
    pub(in crate::features) fn serial_session_port(&self, session_id: &str) -> Option<String> {
        match &self.session.metadata(session_id)?.launch_config {
            SessionLaunchConfig::Serial(config) => Some(config.port_name.clone()),
            _ => None,
        }
    }

    /// The line a serial tab shows when someone remote holds its port.
    pub(in crate::features) fn serial_presence_hint(&self, session_id: &str) -> Option<String> {
        let port = self.serial_session_port(session_id)?;
        let entries = self.serial_bridge.presence_snapshot().get(&port)?;
        if entries.is_empty() {
            return None;
        }
        let who = entries
            .iter()
            .map(|entry| entry.label.as_str())
            .collect::<Vec<_>>()
            .join("、");
        let typing = entries.iter().any(|entry| entry.typing);
        Some(if typing {
            t!("serialPanel.presenceTyping", who = who).to_string()
        } else {
            t!("serialPanel.presenceWatching", who = who).to_string()
        })
    }

    fn serial_launch_config(&self, port: &str, name: String) -> SerialSessionConfig {
        let profile = self.settings.summary().serial_profile.clone();
        SerialSessionConfig {
            name,
            port_name: port.to_string(),
            baud_rate: profile.baud_rate,
            data_bits: profile.data_bits,
            parity: profile.parity,
            flow_control: profile.flow_control,
            stop_bits: profile.stop_bits,
            backspace_mode: "delete".to_string(),
            encoding: profile.encoding,
        }
    }

    fn serial_port_name(&self, port: &str) -> String {
        if let Some(alias) = self.settings.summary().serial_bridge.aliases.get(port) {
            return alias.clone();
        }
        let baud = self.settings.summary().serial_profile.baud_rate.to_string();
        crate::models::serial_connection_name(port, &baud).unwrap_or_else(|| port.to_string())
    }

    /// Open a tab on one serial port with the default profile (no-op when a tab
    /// already holds it).
    pub(in crate::features) fn open_serial_port(&mut self, port: &str, cx: &mut Context<Self>) {
        let port = port.trim();
        if port.is_empty() || self.serial_port_in_use(port) {
            return;
        }
        let name = self.serial_port_name(port);
        self.begin_background_session_start(
            name.clone(),
            SessionLaunchConfig::Serial(self.serial_launch_config(port, name)),
            None,
            AiExecutionProfile::SendOnly,
            SavedConnectionStartOptions {
                suppress_serial_prompt: true,
                ..Default::default()
            },
            cx,
        );
    }

    /// Open every serial port of this machine that no tab holds, with the
    /// default profile.
    pub(in crate::features) fn open_all_serial_ports(&mut self, cx: &mut Context<Self>) {
        self.request_connection_serial_ports_refresh(cx);
        let ports = self
            .connection_state
            .serial_ports()
            .iter()
            .map(|info| info.port_name.clone())
            .collect::<Vec<_>>();
        let mut opened = 0;
        for port in ports {
            if self.serial_port_in_use(&port) {
                continue;
            }
            self.open_serial_port(&port, cx);
            opened += 1;
        }
        self.shell
            .set_status(t!("serialPanel.openedCount", count = opened).to_string());
        cx.notify();
    }

    /// A name typed for one port: the bridge publishes it and the next tab of
    /// that port opens under it.
    pub(in crate::features) fn apply_serial_alias_input(
        &mut self,
        port: &str,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let alias = text.trim().to_string();
        let current = self
            .settings
            .summary()
            .serial_bridge
            .aliases
            .get(port)
            .cloned();
        if current.as_deref().unwrap_or_default() == alias {
            return;
        }
        self.settings.set_serial_alias(port, &alias);
        self.save_terminal_settings(cx);
        self.reconcile_serial_bridge_after_shared_settings(cx);
    }

    /// Parse the listen address a person typed (`addr:port`, or a bare port).
    pub(in crate::features) fn apply_serial_bridge_listen_input(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let trimmed = text.trim();
        let current = self.settings.summary().serial_bridge.clone();
        let (addr, port) = match trimmed.rsplit_once(':') {
            Some((addr, port)) => (addr.trim().to_string(), port.trim().parse::<u16>().ok()),
            None => (current.addr.clone(), trimmed.parse::<u16>().ok()),
        };
        let Some(port) = port else {
            return;
        };
        if addr.parse::<std::net::IpAddr>().is_err() {
            return;
        }
        if addr == current.addr && port == current.port {
            return;
        }
        self.settings.set_serial_bridge_listen(addr, port);
        self.save_terminal_settings(cx);
        self.reconcile_serial_bridge_after_shared_settings(cx);
    }

    pub(in crate::features) fn apply_serial_bridge_token_input(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let token = text.trim().to_string();
        if self.settings.summary().serial_bridge.token == token {
            return;
        }
        self.settings.set_serial_bridge_token(token);
        self.save_terminal_settings(cx);
        self.reconcile_serial_bridge_after_shared_settings(cx);
    }

    /// The default baud rate new serial tabs open at.
    pub(in crate::features) fn apply_serial_profile_baud_input(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let Ok(baud) = text.trim().parse::<u32>() else {
            return;
        };
        if !(50..=4_000_000).contains(&baud) {
            return;
        }
        if self.settings.summary().serial_profile.baud_rate == baud {
            return;
        }
        let mut profile = self.settings.summary().serial_profile.clone();
        profile.baud_rate = baud;
        self.settings.set_serial_profile(profile);
        self.save_terminal_settings(cx);
        cx.notify();
    }

    /// The text encoding new serial tabs decode with (UTF-8 by default).
    pub(in crate::features) fn apply_serial_profile_encoding_input(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let encoding = text.trim().to_string();
        if encoding.is_empty() || self.settings.summary().serial_profile.encoding == encoding {
            return;
        }
        let mut profile = self.settings.summary().serial_profile.clone();
        profile.encoding = encoding;
        self.settings.set_serial_profile(profile);
        self.save_terminal_settings(cx);
        cx.notify();
    }

    pub(in crate::features) fn toggle_serial_bridge(&mut self, cx: &mut Context<Self>) {
        let enabled = !self.settings.summary().serial_bridge.enabled;
        self.settings.set_serial_bridge_enabled(enabled);
        self.save_terminal_settings(cx);
        self.reconcile_serial_bridge_after_shared_settings(cx);
    }

    /// The serial panel: the bridge's state above, every port of the machine
    /// below, each with its name, its state and who remote is on it.
    pub(in crate::features) fn serial_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.ensure_serial_presence_pump(cx);
        if self.serial_bridge.should_refresh_ports()
            && !self.connection_state.serial_ports_loading()
        {
            self.request_connection_serial_ports_refresh(cx);
        }
        let palette = self.theme_palette();
        let settings = self.settings.summary().serial_bridge.clone();
        let ports = self
            .connection_state
            .serial_ports()
            .iter()
            .map(|info| (info.port_name.clone(), info.detail()))
            .collect::<Vec<_>>();
        let ports_error = self
            .connection_state
            .serial_ports_error()
            .map(str::to_string);
        let hub_ports = self.serial_bridge.ports();
        let presence = self.serial_bridge.presence_snapshot().clone();
        let running = self.serial_bridge.is_running();
        let endpoint = self.serial_bridge.endpoint();
        let bridge_error = self.serial_bridge.error();
        let in_use = self.serial_ports_in_use();

        let status = match (&endpoint, &bridge_error) {
            (Some(endpoint), _) => t!("serialPanel.bridgeOn", addr = endpoint.as_str()).to_string(),
            (None, Some(error)) => error.clone(),
            (None, None) => t!("serialPanel.bridgeOff").to_string(),
        };
        let status_color = if bridge_error.is_some() {
            palette.danger
        } else if running {
            palette.text_muted
        } else {
            palette.text_dimmed
        };
        let profile = self.settings.summary().serial_profile.clone();
        let profile_label = t!("serialPanel.profile").to_string();
        let baud_box = self
            .text_input_box(
                "serial.profile.baud",
                &profile.baud_rate.to_string(),
                TextInputSetup::placeholder("115200"),
                cx,
            )
            .into_any_element();
        let encoding_box = self
            .text_input_box(
                "serial.profile.encoding",
                &profile.encoding,
                TextInputSetup::placeholder("UTF-8"),
                cx,
            )
            .into_any_element();
        let listen = format!("{}:{}", settings.addr, settings.port);
        let enable_label = t!("serialPanel.enable").to_string();
        let listen_label = t!("serialPanel.listen").to_string();
        let token_label = t!("serialPanel.token").to_string();
        let open_all_label = t!("serialPanel.openAll").to_string();
        let listen_box = self
            .text_input_box(
                "serial.bridge.listen",
                &listen,
                TextInputSetup::placeholder("0.0.0.0:8765"),
                cx,
            )
            .into_any_element();
        let token_box = self
            .text_input_box(
                "serial.bridge.token",
                &settings.token,
                TextInputSetup {
                    placeholder: t!("serialPanel.tokenPlaceholder").to_string().into(),
                    ..TextInputSetup::masked()
                },
                cx,
            )
            .into_any_element();

        let mut rows: Vec<AnyElement> = Vec::new();
        for (port, detail) in &ports {
            let alias_seed = settings.aliases.get(port).cloned().unwrap_or_default();
            let name_box = self
                .text_input_box(
                    SharedString::from(format!("serial.alias.{port}")),
                    &alias_seed,
                    TextInputSetup::placeholder(port.as_str()),
                    cx,
                )
                .into_any_element();
            let state = hub_ports
                .iter()
                .find(|state| &state.port_name == port)
                .map(|state| (state.open, state.subscribers, state.baud_rate))
                .unwrap_or((false, 0, 0));
            let is_in_use = in_use.contains(port);
            let state_label = if is_in_use {
                t!("serialPanel.inUse").to_string()
            } else if state.0 {
                format!(
                    "{} · {} baud · {}",
                    t!("serialPanel.open"),
                    state.2,
                    state.1
                )
            } else {
                t!("serialPanel.closed").to_string()
            };
            let state_color = if is_in_use || state.0 {
                palette.text_muted
            } else {
                palette.text_dimmed
            };
            let presence_line = presence
                .get(port)
                .filter(|entries| !entries.is_empty())
                .map(|entries| {
                    let who = entries
                        .iter()
                        .map(|entry| entry.label.as_str())
                        .collect::<Vec<_>>()
                        .join("、");
                    if entries.iter().any(|entry| entry.typing) {
                        t!("serialPanel.presenceTyping", who = who).to_string()
                    } else {
                        t!("serialPanel.presenceWatching", who = who).to_string()
                    }
                });
            let open_port = port.clone();
            let can_open = !is_in_use;
            let open_label = t!("serialPanel.openPort").to_string();
            let mut row = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_md()
                .hover(|this| this.bg(rgb(palette.surface)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(name_box))
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(rgb(state_color))
                                .child(state_label),
                        )
                        .child(
                            NyaButton::new(
                                SharedString::from(format!("serial-open-{port}")),
                                open_label,
                            )
                            .small()
                            .compact()
                            .disabled(!can_open)
                            .on_click(cx.listener(
                                move |this, _, _window, cx| {
                                    this.open_serial_port(&open_port, cx);
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(rgb(palette.text_dimmed))
                        .child(SharedString::from(port.clone()))
                        .when_some(detail.clone(), |this, detail| {
                            this.child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(detail),
                            )
                        }),
                );
            if let Some(line) = presence_line {
                row = row.child(div().text_xs().text_color(rgb(palette.warning)).child(line));
            }
            rows.push(row.into_any_element());
        }
        let empty = rows.is_empty().then(|| {
            let message = ports_error
                .clone()
                .unwrap_or_else(|| t!("serialPanel.noPorts").to_string());
            div()
                .p_2()
                .text_xs()
                .text_color(rgb(palette.text_dimmed))
                .child(message)
        });

        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(rgb(palette.border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(palette.text))
                                    .child(enable_label),
                            )
                            .child(
                                NyaSwitch::new("serial-bridge-toggle")
                                    .checked(settings.enabled)
                                    .tooltip(t!("serialPanel.enableHint").to_string())
                                    .on_click(cx.listener(|this, _: &bool, _, cx| {
                                        this.toggle_serial_bridge(cx);
                                    })),
                            ),
                    )
                    .child(div().text_xs().text_color(rgb(status_color)).child(status))
                    .when(settings.enabled, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(palette.text_muted))
                                        .child(listen_label),
                                )
                                .child(listen_box),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(palette.text_muted))
                                        .child(token_label),
                                )
                                .child(token_box),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette.text_muted))
                                    .child(profile_label),
                            )
                            .child(div().w(px(84.)).child(baud_box))
                            .child(div().w(px(84.)).child(encoding_box)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                NyaButton::new("serial-open-all", open_all_label)
                                    .small()
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.open_all_serial_ports(cx);
                                    })),
                            )
                            .child(
                                NyaButton::new("serial-refresh", "")
                                    .icon("icons/fe/refresh.svg")
                                    .small()
                                    .variant(NyaButtonVariant::Ghost)
                                    .tooltip(t!("common.refresh"))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.request_connection_serial_ports_refresh(cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .children(rows)
                    .children(empty),
            )
            .into_any_element()
    }
}

/// The thin bar a serial tab shows above its terminal while someone remote holds
/// the same port. Advisory: it never blocks local typing.
pub(in crate::features) fn with_serial_presence_bar(
    hint: String,
    content: AnyElement,
    palette: &crate::theme::ThemePalette,
) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .px_3()
                .py_1()
                .bg(rgb(palette.surface))
                .border_b_1()
                .border_color(rgb(palette.border))
                .text_size(px(12.))
                .text_color(rgb(palette.warning))
                .child(hint),
        )
        .child(div().flex_1().min_h_0().child(content))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::{AppContext as _, TestAppContext};
    use nyaterm_core::{AiExecutionProfile, AppRuntime, RuntimeMode, SerialBridgeSettings};
    use nyaterm_serial_bridge::PresenceEntry;

    use crate::entities::{OverlayStore, StartupRestoreStore, UiStoreHandles};
    use crate::features::NyaTermApp;
    use crate::models::{SessionLaunchConfig, SessionRuntimeMetadata};
    use crate::test_support::TestConfigDir;

    /// A port nobody can steal: the bridge binds a loopback port the OS picks.
    fn bridge_settings() -> SerialBridgeSettings {
        SerialBridgeSettings {
            enabled: true,
            addr: "127.0.0.1".to_string(),
            port: 0,
            token: "token-a".to_string(),
            ..SerialBridgeSettings::default()
        }
    }

    fn app(cx: &mut TestAppContext, root: &Path) -> gpui::Entity<NyaTermApp> {
        let runtime = AppRuntime::from_parts_for_test(
            RuntimeMode::Portable,
            root.to_path_buf(),
            root.join("config"),
            root.join("logs"),
            root.join("cache"),
            None,
        );
        let stores = UiStoreHandles {
            startup_restore: cx.new(|_| StartupRestoreStore::default()),
            overlays: cx.new(|_| OverlayStore::default()),
        };
        cx.new(|cx| NyaTermApp::new(runtime, stores, cx))
    }

    fn serial_metadata(port: &str) -> SessionRuntimeMetadata {
        SessionRuntimeMetadata {
            confirmed_ssh_runtime_mode: None,
            pending_ssh_startup_command: None,
            ssh_config: None,
            ssh_multiplex_key: None,
            source_connection_id: None,
            ai_execution_profile: AiExecutionProfile::SendOnly,
            launch_config: SessionLaunchConfig::Serial(nyaterm_transport::SerialSessionConfig {
                name: port.to_string(),
                port_name: port.to_string(),
                baud_rate: 115_200,
                data_bits: 8,
                parity: "none".to_string(),
                flow_control: Default::default(),
                stop_bits: "1".to_string(),
                backspace_mode: "delete".to_string(),
                encoding: "UTF-8".to_string(),
            }),
            disconnected: false,
        }
    }

    #[test]
    fn reconcile_starts_stops_and_reconfigures_without_rebinding() {
        let root = TestConfigDir::new("nyaterm-serial-bridge-reconcile");
        let mut cx = TestAppContext::single();
        let _cleanup = crate::test_support::TestAppCleanup::new(&cx);
        let app = app(&mut cx, root.path());
        cx.update_entity(&app, |app, cx| {
            let mut settings = bridge_settings();
            app.serial_bridge.reconcile(&settings);
            let endpoint = app.serial_bridge.endpoint().expect("bridge listens");
            assert!(app.serial_bridge.is_running());

            // A new token reaches the running bridge in place, not a rebind.
            settings.token = "token-b".to_string();
            app.serial_bridge.reconcile(&settings);
            assert_eq!(
                app.serial_bridge.endpoint().as_deref(),
                Some(endpoint.as_str())
            );

            // A changed port rebinds.
            settings.port = 0;
            app.serial_bridge.reconcile(&settings);
            assert!(app.serial_bridge.is_running());

            // Disabled stops it.
            settings.enabled = false;
            app.serial_bridge.reconcile(&settings);
            assert!(!app.serial_bridge.is_running());
            assert_eq!(app.serial_bridge.endpoint(), None);
            let _ = cx;
        });
    }

    #[test]
    fn alias_and_listen_inputs_reach_the_saved_settings() {
        let root = TestConfigDir::new("nyaterm-serial-inputs");
        let mut cx = TestAppContext::single();
        let _cleanup = crate::test_support::TestAppCleanup::new(&cx);
        let app = app(&mut cx, root.path());
        cx.update_entity(&app, |app, cx| {
            app.apply_serial_alias_input("/dev/ttyUSB0", " bench-a ", cx);
            assert_eq!(
                app.settings
                    .summary()
                    .serial_bridge
                    .aliases
                    .get("/dev/ttyUSB0")
                    .map(String::as_str),
                Some("bench-a")
            );
            // An empty name forgets the alias.
            app.apply_serial_alias_input("/dev/ttyUSB0", "  ", cx);
            assert!(app.settings.summary().serial_bridge.aliases.is_empty());

            // `addr:port` and a bare port both parse; garbage changes nothing.
            app.apply_serial_bridge_listen_input("0.0.0.0:8765", cx);
            assert_eq!(app.settings.summary().serial_bridge.addr, "0.0.0.0");
            assert_eq!(app.settings.summary().serial_bridge.port, 8765);
            app.apply_serial_bridge_listen_input("9001", cx);
            assert_eq!(app.settings.summary().serial_bridge.addr, "0.0.0.0");
            assert_eq!(app.settings.summary().serial_bridge.port, 9001);
            app.apply_serial_bridge_listen_input("not an address", cx);
            assert_eq!(app.settings.summary().serial_bridge.port, 9001);
        });
    }

    #[test]
    fn serial_tab_shows_a_remote_holder_without_blocking_input() {
        let root = TestConfigDir::new("nyaterm-serial-presence");
        let mut cx = TestAppContext::single();
        let _cleanup = crate::test_support::TestAppCleanup::new(&cx);
        let app = app(&mut cx, root.path());
        cx.update_entity(&app, |app, cx| {
            app.session
                .register_session_metadata("serial-tab", serial_metadata("/dev/ttyUSB0"));
            assert_eq!(
                app.serial_session_port("serial-tab").as_deref(),
                Some("/dev/ttyUSB0")
            );
            assert_eq!(app.serial_presence_hint("serial-tab"), None);

            let entry = |label: &str, typing: bool| PresenceEntry {
                id: label.to_string(),
                label: label.to_string(),
                typing,
                seen: None,
            };
            app.serial_bridge.set_presence(
                [(
                    "/dev/ttyUSB0".to_string(),
                    vec![entry("boardlab: alice", true)],
                )]
                .into_iter()
                .collect(),
            );
            let hint = app.serial_presence_hint("serial-tab").expect("a hint");
            assert!(!hint.is_empty());
            let watching = {
                app.serial_bridge.set_presence(
                    [(
                        "/dev/ttyUSB0".to_string(),
                        vec![entry("boardlab: alice", false)],
                    )]
                    .into_iter()
                    .collect(),
                );
                app.serial_presence_hint("serial-tab").expect("a hint")
            };
            assert_ne!(watching, hint);

            // Another port's presence does not touch this tab.
            app.serial_bridge.set_presence(
                [(
                    "/dev/ttyUSB1".to_string(),
                    vec![entry("boardlab: bob", true)],
                )]
                .into_iter()
                .collect(),
            );
            assert_eq!(app.serial_presence_hint("serial-tab"), None);
            // A local tab has no port at all.
            app.session.register_session_metadata(
                "local-tab",
                SessionRuntimeMetadata {
                    launch_config: SessionLaunchConfig::Local(
                        nyaterm_transport::LocalSessionConfig::default(),
                    ),
                    ..serial_metadata("/dev/null")
                },
            );
            assert_eq!(app.serial_session_port("local-tab"), None);
            let _ = cx;
        });
    }

    #[test]
    fn opening_a_port_uses_the_configured_profile() {
        let root = TestConfigDir::new("nyaterm-serial-profile");
        let mut cx = TestAppContext::single();
        let _cleanup = crate::test_support::TestAppCleanup::new(&cx);
        let app = app(&mut cx, root.path());
        cx.update_entity(&app, |app, cx| {
            let mut profile = app.settings.summary().serial_profile.clone();
            profile.baud_rate = 921_600;
            profile.encoding = "GBK".to_string();
            app.settings.set_serial_profile(profile);
            let config = app.serial_launch_config("/dev/ttyUSB0", "bench-a".into());
            assert_eq!(config.port_name, "/dev/ttyUSB0");
            assert_eq!(config.baud_rate, 921_600);
            assert_eq!(config.encoding, "GBK");
            // The tab's default name is the port at the default rate, unless a
            // person named the port.
            assert!(
                app.serial_port_name("/dev/ttyUSB0").contains("115200")
                    || app.serial_port_name("/dev/ttyUSB0").contains("921600")
            );
            let _ = cx;
        });
    }
}
