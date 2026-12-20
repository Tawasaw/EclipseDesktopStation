use crate::debug_log::SessionLog;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::{SocketAddr, UdpSocket};
use std::str;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub const ROBOCOL_PORT: u16 = 20884;
pub const ROBOCOL_VERSION: u8 = 124;
const SDK_MAJOR_VERSION: u8 = 12;
const SDK_MINOR_VERSION: u8 = 0;
const SDK_BUILD_YEAR: u16 = 2026;
const SDK_BUILD_MONTH: u8 = 9;
pub const DEFAULT_OP_MODE_NAME: &str = "$Stop$Robot$";
const ROBOT_BATTERY_KEY: &str = "$Robot$Battery$Level$";
// System status keys from RobotCore's EventLoopManager. refreshSystemTelemetry
// sends one of these in its own telemetry packet (tag == key, a single entry
// with the same key) whenever the global error/warning changes, and every 5 s
// otherwise. `$System$None$` with an empty value means "nothing to report".
const SYSTEM_NONE_KEY: &str = "$System$None$";
const SYSTEM_ERROR_KEY: &str = "$System$Error$";
const SYSTEM_WARNING_KEY: &str = "$System$Warning$";

const CMD_REQUEST_OP_MODE_LIST: &str = "CMD_REQUEST_OP_MODE_LIST";
const CMD_NOTIFY_OP_MODE_LIST: &str = "CMD_NOTIFY_OP_MODE_LIST";
const CMD_REQUEST_ACTIVE_CONFIG: &str = "CMD_REQUEST_ACTIVE_CONFIG";
const CMD_NOTIFY_ACTIVE_CONFIGURATION: &str = "CMD_NOTIFY_ACTIVE_CONFIGURATION";
const CMD_NOTIFY_INIT_OP_MODE: &str = "CMD_NOTIFY_INIT_OP_MODE";
const CMD_NOTIFY_RUN_OP_MODE: &str = "CMD_NOTIFY_RUN_OP_MODE";
const CMD_INIT_OP_MODE: &str = "CMD_INIT_OP_MODE";
const CMD_RUN_OP_MODE: &str = "CMD_RUN_OP_MODE";
const CMD_REQUEST_CONFIGURATIONS: &str = "CMD_REQUEST_CONFIGURATIONS";
const CMD_REQUEST_CONFIGURATIONS_RESP: &str = "CMD_REQUEST_CONFIGURATIONS_RESP";
const CMD_REQUEST_PARTICULAR_CONFIGURATION: &str = "CMD_REQUEST_PARTICULAR_CONFIGURATION";
const CMD_REQUEST_PARTICULAR_CONFIGURATION_RESP: &str = "CMD_REQUEST_PARTICULAR_CONFIGURATION_RESP";
const CMD_ACTIVATE_CONFIGURATION: &str = "CMD_ACTIVATE_CONFIGURATION";
const CMD_RESTART_ROBOT: &str = "CMD_RESTART_ROBOT";
const CMD_NOTIFY_ROBOT_STATE: &str = "CMD_NOTIFY_ROBOT_STATE";
const CMD_SAVE_CONFIGURATION: &str = "CMD_SAVE_CONFIGURATION";
const CMD_DELETE_CONFIGURATION: &str = "CMD_DELETE_CONFIGURATION";
const CMD_SHOW_STACKTRACE: &str = "CMD_SHOW_STACKTRACE";
const CMD_SHOW_TOAST: &str = "CMD_SHOW_TOAST";

#[derive(Debug, Error)]
pub enum RobocolError {
    #[error("invalid robot address")]
    InvalidAddress,
    #[error("network error: {0}")]
    Network(#[from] std::io::Error),
    #[error("Cannot connect: UDP port {0} is already in use. Close other EclipseDesktopStation or Driver Station instances, then try Connect again. FTC robot replies require this port.")]
    PortInUse(u16),
    #[error("timed out waiting for robot response")]
    Timeout,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RobotSnapshot {
    pub connected: bool,
    pub peer: Option<String>,
    pub peer_conflict: bool,
    /// Robocol version and SDK version ("12.0 (2026-09)") the Robot Controller
    /// advertises in its PeerDiscovery packets.
    pub robot_robocol_version: Option<u8>,
    pub robot_sdk: Option<String>,
    pub local_port: Option<u16>,
    pub last_packet_ms: Option<u128>,
    pub last_error: Option<String>,
    pub robot_state: String,
    pub config_applying: bool,
    pub active_config: Option<RobotConfigFile>,
    pub configs: Vec<RobotConfigFile>,
    pub op_modes: Vec<OpModeMeta>,
    pub selected_op_mode: Option<String>,
    /// OpMode the RC reports as active (CMD_NOTIFY_INIT_OP_MODE), and whether
    /// it has been started (CMD_NOTIFY_RUN_OP_MODE). `$Stop$Robot$` == idle.
    pub active_op_mode: Option<String>,
    pub op_mode_running: bool,
    pub telemetry: Vec<TelemetryLine>,
    /// Robot Controller system warning/error (e.g. low battery, hardware
    /// faults). Kept apart from the OpMode telemetry and held until the RC
    /// sends `$System$None$`, like the official Driver Station's status area.
    pub system_status: Option<SystemStatus>,
    pub robot_battery: Option<String>,
    pub robot_error: Option<String>,
    pub robot_notice: Option<String>,
    pub log_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemStatus {
    /// "warning" or "error".
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryLine {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpModeMeta {
    pub name: String,
    #[serde(default)]
    pub flavor: String,
    #[serde(default)]
    pub group: String,
    #[serde(default, rename = "autoTransition")]
    pub auto_transition: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// Set by `@Utility(description = ...)` OpModes (FTC SDK 11.2+).
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RobotConfigFile {
    pub name: String,
    #[serde(default, rename = "resourceId")]
    pub resource_id: i32,
    #[serde(default)]
    pub location: String,
    #[serde(default, rename = "isDirty")]
    pub is_dirty: bool,
}

impl RobotConfigFile {
    pub fn local(name: &str) -> Self {
        Self {
            name: strip_xml_extension(name),
            resource_id: 0,
            location: "LOCAL_STORAGE".to_string(),
            is_dirty: false,
        }
    }
}

// Command timestamps let us reject cached/retransmitted notifications when
// waiting for a new configuration or a hardware-runtime restart.
#[derive(Clone, Copy, Default)]
struct RuntimeObservations {
    active_config: i64,
    op_modes: i64,
    configs: i64,
    state: i64,
    restart_started: i64,
    restart_completed: i64,
}

impl RuntimeObservations {
    fn observe_state(&mut self, timestamp: i64, state: i8) {
        if timestamp <= self.state {
            return;
        }
        self.state = timestamp;
        if state != 2 {
            self.restart_started = timestamp;
        } else if self.restart_started > 0 {
            self.restart_completed = timestamp;
        }
    }

    fn restarted_since(&self, baseline: Self) -> bool {
        self.restart_started > baseline.state && self.restart_completed > self.restart_started
    }
}

pub struct RobocolClient {
    socket: Mutex<Option<UdpSocket>>,
    peer: SocketAddr,
    sequence: AtomicU16,
    running: AtomicBool,
    snapshot: Arc<RwLock<RobotSnapshot>>,
    last_config_xml: Mutex<Option<(u64, String)>>,
    observations: Mutex<RuntimeObservations>,
    operation: Mutex<()>,
    log: Arc<SessionLog>,
}

impl RobocolClient {
    pub fn connect(peer_ip: &str, log: Arc<SessionLog>) -> Result<Arc<Self>, RobocolError> {
        let peer_addr = format!("{peer_ip}:{ROBOCOL_PORT}")
            .parse::<SocketAddr>()
            .map_err(|_| RobocolError::InvalidAddress)?;
        let socket = bind_socket()?;
        socket.set_nonblocking(true)?;

        let local_port = socket.local_addr().ok().map(|addr| addr.port());
        log.record(
            "connect",
            json!({
                "peer": peer_addr.to_string(),
                "local_port": local_port,
            }),
        );
        let client = Arc::new(Self {
            socket: Mutex::new(Some(socket)),
            peer: peer_addr,
            sequence: AtomicU16::new(0x4000),
            running: AtomicBool::new(true),
            snapshot: Arc::new(RwLock::new(RobotSnapshot {
                connected: true,
                peer: Some(peer_addr.to_string()),
                local_port,
                log_path: Some(log.path_string()),
                robot_state: "Unknown".to_string(),
                ..RobotSnapshot::default()
            })),
            last_config_xml: Mutex::new(None),
            observations: Mutex::new(RuntimeObservations::default()),
            operation: Mutex::new(()),
            log,
        });

        client.send_peer_discovery()?;
        client.spawn_receive_loop();
        client.spawn_heartbeat_loop();
        client.refresh_metadata();
        Ok(client)
    }

    pub fn snapshot(&self) -> RobotSnapshot {
        let mut snapshot = self.snapshot.read().expect("snapshot lock").clone();
        snapshot.connected = self.is_fresh();
        snapshot.config_applying = self.operation.try_lock().is_err();
        snapshot
    }

    pub fn disconnect(&self) {
        self.log
            .record("disconnect", json!({ "peer": self.peer.to_string() }));
        self.running.store(false, Ordering::Relaxed);
        // Worker threads retain the client Arc. Close the socket explicitly so
        // reconnect can bind the required port before those threads exit.
        self.socket.lock().expect("socket lock").take();
        if let Ok(mut snapshot) = self.snapshot.write() {
            snapshot.connected = false;
            snapshot.system_status = None;
        }
    }

    pub fn refresh_metadata(&self) {
        self.log.record("refresh_metadata", json!({}));
        let _ = self.send_command(CMD_REQUEST_ACTIVE_CONFIG, "");
        let _ = self.send_command(CMD_REQUEST_OP_MODE_LIST, "");
        let _ = self.send_command(CMD_REQUEST_CONFIGURATIONS, "");
    }

    pub fn clear_robot_messages(&self) {
        if let Ok(mut snapshot) = self.snapshot.write() {
            snapshot.robot_error = None;
            snapshot.robot_notice = None;
        }
    }

    pub fn init_op_mode(&self, name: &str) -> Result<(), RobocolError> {
        let _operation = self.operation.try_lock().map_err(|_| {
            RobocolError::Protocol("configuration change already in progress".to_string())
        })?;
        self.log.record("init_op_mode", json!({ "name": name }));
        self.send_command(CMD_INIT_OP_MODE, name)?;
        if let Ok(mut snapshot) = self.snapshot.write() {
            snapshot.selected_op_mode = Some(name.to_string());
            snapshot.robot_error = None;
            snapshot.robot_notice = None;
        }
        Ok(())
    }

    pub fn run_op_mode(&self, name: &str) -> Result<(), RobocolError> {
        let _operation = self.operation.try_lock().map_err(|_| {
            RobocolError::Protocol("configuration change already in progress".to_string())
        })?;
        self.log.record("run_op_mode", json!({ "name": name }));
        self.send_command(CMD_RUN_OP_MODE, name)
    }

    pub fn stop_op_mode(&self) -> Result<(), RobocolError> {
        self.log
            .record("stop_op_mode", json!({ "name": DEFAULT_OP_MODE_NAME }));
        self.send_command(CMD_INIT_OP_MODE, DEFAULT_OP_MODE_NAME)
    }

    pub fn download_config_xml(&self, config_name: &str) -> Result<String, RobocolError> {
        self.log
            .record("download_config_xml", json!({ "config_name": config_name }));
        let config = self
            .snapshot
            .read()
            .expect("snapshot lock")
            .configs
            .iter()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(config_name))
            .cloned()
            .unwrap_or_else(|| RobotConfigFile::local(config_name));
        let config_json = serde_json::to_string(&config)?;
        let start_seq = self
            .last_config_xml
            .lock()
            .expect("config xml lock")
            .as_ref()
            .map(|(seq, _)| *seq)
            .unwrap_or(0);

        self.send_command(CMD_REQUEST_PARTICULAR_CONFIGURATION, &config_json)?;

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some((seq, xml)) = self
                .last_config_xml
                .lock()
                .expect("config xml lock")
                .clone()
            {
                if seq > start_seq {
                    return Ok(xml);
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err(RobocolError::Timeout)
    }

    /// Save (upload) a config to the Robot Controller. The RC activates any
    /// config it saves (FtcEventLoopBase.handleCommandSaveConfiguration calls
    /// setActiveConfigAndUpdateUI), so a successful upload also makes this the
    /// active config. Restart the runtime to rebuild its hardware map, then
    /// wait for fresh metadata before reporting success.
    pub fn save_config_xml(&self, config_name: &str, xml: &str) -> Result<(), RobocolError> {
        let _operation = self.operation.try_lock().map_err(|_| {
            RobocolError::Protocol("configuration change already in progress".to_string())
        })?;
        self.log.record(
            "save_config_xml",
            json!({
                "config_name": config_name,
                "xml_bytes": xml.len(),
            }),
        );
        let config = RobotConfigFile::local(config_name);
        let config_json = serde_json::to_string(&config)?;
        let payload = format!("{config_json};{xml}");
        let baseline = *self.observations.lock().expect("observations lock");
        self.clear_robot_messages();
        self.send_command(CMD_SAVE_CONFIGURATION, &payload)?;
        self.wait_for_config_selection(&config.name, baseline)?;
        self.restart_for_config(&config.name)?;
        Ok(())
    }

    /// Delete a config from the Robot Controller, selected by name.
    pub fn delete_config(&self, config_name: &str) -> Result<(), RobocolError> {
        let _operation = self.operation.try_lock().map_err(|_| {
            RobocolError::Protocol("configuration change already in progress".to_string())
        })?;
        self.log
            .record("delete_config", json!({ "config_name": config_name }));
        let config = self
            .snapshot
            .read()
            .expect("snapshot lock")
            .configs
            .iter()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(config_name))
            .cloned()
            .unwrap_or_else(|| RobotConfigFile::local(config_name));
        let config_json = serde_json::to_string(&config)?;
        self.send_command(CMD_DELETE_CONFIGURATION, &config_json)?;
        thread::sleep(Duration::from_millis(150));
        self.refresh_metadata();
        Ok(())
    }

    /// Activate a config that already exists on the Robot Controller, selected
    /// by name. Uses the RC's own metadata for the config when available.
    pub fn activate_config(&self, config_name: &str) -> Result<RobotSnapshot, RobocolError> {
        let _operation = self.operation.try_lock().map_err(|_| {
            RobocolError::Protocol("configuration change already in progress".to_string())
        })?;
        self.log
            .record("activate_config", json!({ "config_name": config_name }));
        let config = self
            .snapshot
            .read()
            .expect("snapshot lock")
            .configs
            .iter()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(config_name))
            .cloned()
            .unwrap_or_else(|| RobotConfigFile::local(config_name));
        let config_json = serde_json::to_string(&config)?;
        let baseline = *self.observations.lock().expect("observations lock");
        self.clear_robot_messages();
        self.send_command(CMD_ACTIVATE_CONFIGURATION, &config_json)?;
        self.wait_for_config_selection(&config.name, baseline)?;
        self.restart_for_config(&config.name)
    }

    fn wait_for_config_selection(
        &self,
        name: &str,
        baseline: RuntimeObservations,
    ) -> Result<(), RobocolError> {
        self.wait_for(
            "configuration selection",
            Duration::from_secs(5),
            || {
                let observations = *self.observations.lock().expect("observations lock");
                observations.active_config > baseline.active_config && self.has_active_config(name)
            },
            || self.send_command(CMD_REQUEST_ACTIVE_CONFIG, ""),
        )
    }

    fn has_active_config(&self, name: &str) -> bool {
        self.snapshot
            .read()
            .expect("snapshot lock")
            .active_config
            .as_ref()
            .map(|config| config.name.eq_ignore_ascii_case(name))
            .unwrap_or(false)
    }

    fn restart_for_config(&self, name: &str) -> Result<RobotSnapshot, RobocolError> {
        let baseline = *self.observations.lock().expect("observations lock");
        self.log
            .record("restart_robot", json!({ "config_name": name }));
        self.send_command(CMD_RESTART_ROBOT, "")?;
        // The SDK reliably sends CMD_NOTIFY_ROBOT_STATE on each transition.
        // A cached Running heartbeat or matching config name proves nothing
        // about the new hardware map; require a new non-running -> Running cycle.
        self.wait_for(
            "robot runtime restart",
            Duration::from_secs(25),
            || {
                let current = *self.observations.lock().expect("observations lock");
                current.restarted_since(baseline)
            },
            || Ok(()),
        )?;
        let metadata = *self.observations.lock().expect("observations lock");
        self.wait_for(
            "configuration metadata after restart",
            Duration::from_secs(5),
            || {
                let current = *self.observations.lock().expect("observations lock");
                current.active_config > metadata.active_config
                    && current.op_modes > metadata.op_modes
                    && current.configs > metadata.configs
                    && self.has_active_config(name)
            },
            || {
                self.send_command(CMD_REQUEST_ACTIVE_CONFIG, "")?;
                self.send_command(CMD_REQUEST_OP_MODE_LIST, "")?;
                self.send_command(CMD_REQUEST_CONFIGURATIONS, "")
            },
        )?;
        let mut snapshot = self.snapshot.write().expect("snapshot lock");
        snapshot.selected_op_mode = None;
        snapshot.active_op_mode = Some(DEFAULT_OP_MODE_NAME.to_string());
        snapshot.op_mode_running = false;
        snapshot.telemetry.clear();
        Ok(snapshot.clone())
    }

    fn wait_for(
        &self,
        stage: &str,
        timeout: Duration,
        ready: impl Fn() -> bool,
        refresh: impl Fn() -> Result<(), RobocolError>,
    ) -> Result<(), RobocolError> {
        let deadline = Instant::now() + timeout;
        let mut next_refresh = Instant::now();
        loop {
            let snapshot = self.snapshot();
            if !self.running.load(Ordering::Relaxed) || snapshot.peer_conflict {
                return Err(RobocolError::Protocol(format!(
                    "{stage}: robot disconnected or peer conflict"
                )));
            }
            if let Some(error) = snapshot
                .robot_error
                .filter(|error| !error.trim().is_empty())
            {
                return Err(RobocolError::Protocol(format!("{stage}: {error}")));
            }
            if ready() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(RobocolError::Protocol(format!(
                    "timed out waiting for {stage}; configuration may be selected but hardware reload is unconfirmed"
                )));
            }
            if Instant::now() >= next_refresh {
                refresh()?;
                next_refresh = Instant::now() + Duration::from_millis(250);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn is_fresh(&self) -> bool {
        let snapshot = self.snapshot.read().expect("snapshot lock");
        snapshot
            .last_packet_ms
            .map(|last| now_ms().saturating_sub(last) < 4_000)
            .unwrap_or(false)
    }

    fn spawn_receive_loop(self: &Arc<Self>) {
        let client = Arc::clone(self);
        thread::spawn(move || {
            let mut buf = vec![0_u8; 65_520];
            while client.running.load(Ordering::Relaxed) {
                let received = {
                    let socket = client.socket.lock().expect("socket lock");
                    let Some(socket) = socket.as_ref() else { break };
                    socket.recv_from(&mut buf)
                };
                match received {
                    Ok((len, addr)) => {
                        if addr.ip() == client.peer.ip() {
                            client.handle_datagram(&buf[..len]);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => {
                        client.set_error(err.to_string());
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
    }

    fn spawn_heartbeat_loop(self: &Arc<Self>) {
        let client = Arc::clone(self);
        thread::spawn(move || {
            while client.running.load(Ordering::Relaxed) {
                let _ = client.send_peer_discovery();
                let _ = client.send_heartbeat();
                let _ = client.send_keepalive();
                thread::sleep(Duration::from_millis(500));
            }
        });
    }

    fn handle_datagram(&self, data: &[u8]) {
        if data.len() < 3 {
            return;
        }
        if let Ok(mut snapshot) = self.snapshot.write() {
            snapshot.last_packet_ms = Some(now_ms());
            snapshot.connected = true;
        }

        match data[0] {
            1 => {
                self.log
                    .record("rx_heartbeat", json!({ "bytes": data.len() }));
                self.handle_heartbeat(data);
            }
            3 => self.handle_peer_discovery(data),
            4 => self.handle_command(data),
            5 => self.handle_telemetry(data),
            other => self
                .log
                .record("rx_packet", json!({ "type": other, "bytes": data.len() })),
        }
    }

    fn handle_peer_discovery(&self, data: &[u8]) {
        // PeerDiscovery wire layout (FTC SDK 12.0):
        //   [0] msg type  [1..3] payload size  [3] robocol version
        //   [4] peer type  [5..7] sequence  [7] sdk build month
        //   [8..10] sdk build year  [10] sdk major  [11] sdk minor
        // peer type 3 == NOT_CONNECTED_DUE_TO_PREEXISTING_CONNECTION: the Robot
        // Controller already has another Driver Station / Driver Hub connected.
        if data.len() < 5 {
            return;
        }
        let conflict = data[4] == 3;
        let robocol_version = data[3];
        let sdk = (data.len() >= 12).then(|| {
            let year = u16::from_be_bytes([data[8], data[9]]);
            format!("{}.{} ({year}-{:02})", data[10], data[11], data[7])
        });
        let changed = match self.snapshot.write() {
            Ok(mut snapshot) => {
                let changed = snapshot.peer_conflict != conflict || snapshot.robot_sdk != sdk;
                snapshot.peer_conflict = conflict;
                snapshot.robot_robocol_version = Some(robocol_version);
                snapshot.robot_sdk = sdk.clone();
                changed
            }
            Err(_) => return,
        };
        if changed {
            self.log.record(
                "peer_discovery",
                json!({
                    "peer_type": data[4],
                    "conflict": conflict,
                    "robocol_version": robocol_version,
                    "sdk": sdk,
                }),
            );
        }
    }

    fn handle_heartbeat(&self, data: &[u8]) {
        if data.len() < 14 {
            return;
        }
        let robot_state = robot_state_name(data[13] as i8);
        if let Ok(mut snapshot) = self.snapshot.write() {
            snapshot.robot_state = robot_state;
        }
    }

    fn handle_command(&self, data: &[u8]) {
        let Ok(command) = decode_command(data) else {
            self.log
                .record("decode_command_error", json!({ "bytes": data.len() }));
            return;
        };
        self.log.record(
            "rx_command",
            json!({
                "name": &command.name,
                "acknowledged": command.acknowledged,
                "extra_bytes": command.extra.len(),
            }),
        );
        if command.acknowledged {
            return;
        }
        let _ = self.send_command_ack(&command);
        {
            let observations = self.observations.lock().expect("observations lock");
            let last = match command.name.as_str() {
                CMD_NOTIFY_ACTIVE_CONFIGURATION => observations.active_config,
                CMD_NOTIFY_OP_MODE_LIST => observations.op_modes,
                CMD_REQUEST_CONFIGURATIONS_RESP => observations.configs,
                CMD_NOTIFY_ROBOT_STATE => observations.state,
                _ => -1,
            };
            if command.timestamp <= last {
                return;
            }
        }

        match command.name.as_str() {
            CMD_NOTIFY_ROBOT_STATE => {
                if let Ok(state) = command.extra.parse::<i8>() {
                    self.observations
                        .lock()
                        .expect("observations lock")
                        .observe_state(command.timestamp, state);
                    if let Ok(mut snapshot) = self.snapshot.write() {
                        snapshot.robot_state = robot_state_name(state);
                        if state == 4 {
                            snapshot.robot_error = Some("robot emergency stop".to_string());
                        }
                    }
                }
            }
            CMD_NOTIFY_ACTIVE_CONFIGURATION => {
                if let Ok(config) = serde_json::from_str::<RobotConfigFile>(&command.extra) {
                    self.log.record(
                        "active_config",
                        json!({ "name": config.name, "location": config.location }),
                    );
                    if let Ok(mut snapshot) = self.snapshot.write() {
                        snapshot.active_config = Some(config);
                        self.observations
                            .lock()
                            .expect("observations lock")
                            .active_config = command.timestamp;
                    }
                }
            }
            CMD_NOTIFY_OP_MODE_LIST => {
                if let Ok(op_modes) = serde_json::from_str::<Vec<OpModeMeta>>(&command.extra) {
                    self.log
                        .record("op_mode_list", json!({ "count": op_modes.len() }));
                    let mut op_modes = op_modes
                        .into_iter()
                        .filter(|mode| mode.flavor != "SYSTEM")
                        .collect::<Vec<_>>();
                    // The official DS keeps UTILITY OpModes (SDK 11.2+) in a
                    // separate menu; list them after the match OpModes.
                    op_modes.sort_by_key(|mode| mode.flavor == "UTILITY");
                    if let Ok(mut snapshot) = self.snapshot.write() {
                        snapshot.op_modes = op_modes;
                        self.observations
                            .lock()
                            .expect("observations lock")
                            .op_modes = command.timestamp;
                    }
                }
            }
            CMD_NOTIFY_INIT_OP_MODE => {
                if let Ok(mut snapshot) = self.snapshot.write() {
                    snapshot.active_op_mode = Some(command.extra);
                    snapshot.op_mode_running = false;
                }
            }
            CMD_NOTIFY_RUN_OP_MODE => {
                if let Ok(mut snapshot) = self.snapshot.write() {
                    snapshot.active_op_mode = Some(command.extra);
                    snapshot.op_mode_running = true;
                }
            }
            CMD_REQUEST_CONFIGURATIONS_RESP => {
                if let Ok(configs) = serde_json::from_str::<Vec<RobotConfigFile>>(&command.extra) {
                    self.log
                        .record("config_list", json!({ "count": configs.len() }));
                    if let Ok(mut snapshot) = self.snapshot.write() {
                        snapshot.configs = configs;
                        self.observations.lock().expect("observations lock").configs =
                            command.timestamp;
                    }
                }
            }
            CMD_REQUEST_PARTICULAR_CONFIGURATION_RESP => {
                let seq = now_ms() as u64;
                self.log.record(
                    "config_xml_received",
                    json!({ "xml_bytes": command.extra.len() }),
                );
                if let Ok(mut latest) = self.last_config_xml.lock() {
                    *latest = Some((seq, command.extra));
                }
            }
            CMD_SHOW_STACKTRACE => {
                self.log
                    .record("robot_stacktrace", json!({ "text": &command.extra }));
                if let Ok(mut snapshot) = self.snapshot.write() {
                    snapshot.robot_error = Some(command.extra);
                }
            }
            CMD_SHOW_TOAST => {
                let message = parse_toast_message(&command.extra);
                self.log.record("robot_toast", json!({ "text": &message }));
                if let Ok(mut snapshot) = self.snapshot.write() {
                    snapshot.robot_notice = Some(message);
                }
            }
            _ => {}
        }
    }

    fn handle_telemetry(&self, data: &[u8]) {
        let Ok(packet) = decode_telemetry(data) else {
            self.log
                .record("decode_telemetry_error", json!({ "bytes": data.len() }));
            return;
        };
        self.log.record(
            "rx_telemetry",
            json!({
                "tag": &packet.tag,
                "entries": packet.entries.iter().map(|(key, value)| {
                    json!({
                        "key": key,
                        "value": value.chars().take(160).collect::<String>(),
                    })
                }).collect::<Vec<_>>(),
            }),
        );
        if let Ok(mut snapshot) = self.snapshot.write() {
            apply_telemetry(&mut snapshot, packet);
        }
    }

    /// Advertise ourselves as an SDK 12.0 Driver Station built 2026-09. The RC
    /// compares the build month against the FTC season (and flags any peer
    /// built before August once October arrives) and shows a "mismatched apps"
    /// warning if major/minor differ, so keep these in step with the SDK.
    fn send_peer_discovery(&self) -> Result<(), RobocolError> {
        let seq = self.next_seq();
        let mut packet = Vec::with_capacity(13);
        packet.push(3);
        packet.extend_from_slice(&(10_u16).to_be_bytes());
        packet.push(ROBOCOL_VERSION);
        packet.push(1);
        packet.extend_from_slice(&seq.to_be_bytes());
        packet.push(SDK_BUILD_MONTH);
        packet.extend_from_slice(&SDK_BUILD_YEAR.to_be_bytes());
        packet.push(SDK_MAJOR_VERSION);
        packet.push(SDK_MINOR_VERSION);
        packet.push(0);
        self.send_raw(&packet)
    }

    fn send_heartbeat(&self) -> Result<(), RobocolError> {
        let mut payload = Vec::with_capacity(8 + 1 + 8 * 3 + 1 + 3);
        let wall_ms = now_ms() as i64;
        payload.extend_from_slice(&monotonic_nanos().to_be_bytes());
        payload.push(0);
        payload.extend_from_slice(&wall_ms.to_be_bytes());
        payload.extend_from_slice(&0_i64.to_be_bytes());
        payload.extend_from_slice(&0_i64.to_be_bytes());
        payload.push(3);
        payload.extend_from_slice(b"UTC");
        self.send_packet(1, &payload)
    }

    /// Send an encoded Gamepad payload (Robocol msg type 2).
    pub fn send_gamepad(&self, payload: &[u8]) -> Result<(), RobocolError> {
        self.send_packet(2, payload)
    }

    fn send_keepalive(&self) -> Result<(), RobocolError> {
        self.send_packet(6, &[0])
    }

    fn send_command(&self, name: &str, extra: &str) -> Result<(), RobocolError> {
        self.log.record(
            "tx_command",
            json!({
                "name": name,
                "extra_bytes": extra.len(),
            }),
        );
        let packet = encode_command(self.next_seq(), now_nanos(), false, name, extra);
        self.send_raw(&packet)
    }

    fn send_command_ack(&self, command: &CommandPacket) -> Result<(), RobocolError> {
        let packet = encode_command(self.next_seq(), command.timestamp, true, &command.name, "");
        self.send_raw(&packet)
    }

    fn send_packet(&self, msg_type: u8, payload: &[u8]) -> Result<(), RobocolError> {
        let mut packet = Vec::with_capacity(5 + payload.len());
        packet.push(msg_type);
        packet.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        packet.extend_from_slice(&self.next_seq().to_be_bytes());
        packet.extend_from_slice(payload);
        self.send_raw(&packet)
    }

    fn send_raw(&self, packet: &[u8]) -> Result<(), RobocolError> {
        let socket = self.socket.lock().expect("socket lock");
        let socket = socket.as_ref().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotConnected, "robot disconnected")
        })?;
        socket.send_to(packet, self.peer)?;
        Ok(())
    }

    fn next_seq(&self) -> u16 {
        self.sequence.fetch_add(1, Ordering::Relaxed)
    }

    fn set_error(&self, message: String) {
        self.log.record("error", json!({ "message": message }));
        if let Ok(mut snapshot) = self.snapshot.write() {
            snapshot.last_error = Some(message);
        }
    }
}

fn bind_socket() -> Result<UdpSocket, RobocolError> {
    bind_required_socket(SocketAddr::from(([0, 0, 0, 0], ROBOCOL_PORT)))
}

fn bind_required_socket(address: SocketAddr) -> Result<UdpSocket, RobocolError> {
    // The RC sends replies to the fixed Robocol port, not the source port.
    // Falling back to an ephemeral port creates a session that cannot receive.
    match UdpSocket::bind(address) {
        Ok(socket) => Ok(socket),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            Err(RobocolError::PortInUse(address.port()))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug)]
struct CommandPacket {
    timestamp: i64,
    acknowledged: bool,
    name: String,
    extra: String,
}

fn encode_command(
    seq: u16,
    timestamp: i64,
    acknowledged: bool,
    name: &str,
    extra: &str,
) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let extra_bytes = extra.as_bytes();
    let payload_len = if acknowledged {
        8 + 1 + 2 + name_bytes.len()
    } else {
        8 + 1 + 2 + name_bytes.len() + 2 + extra_bytes.len()
    };
    let mut packet = Vec::with_capacity(5 + payload_len);
    packet.push(4);
    packet.extend_from_slice(&(payload_len as u16).to_be_bytes());
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.push(if acknowledged { 1 } else { 0 });
    packet.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes());
    packet.extend_from_slice(name_bytes);
    if !acknowledged {
        packet.extend_from_slice(&(extra_bytes.len() as u16).to_be_bytes());
        packet.extend_from_slice(extra_bytes);
    }
    packet
}

fn decode_command(data: &[u8]) -> Result<CommandPacket, RobocolError> {
    let mut offset = 5;
    let timestamp = read_i64(data, &mut offset)?;
    let acknowledged = read_u8(data, &mut offset)? != 0;
    let name_len = read_u16(data, &mut offset)? as usize;
    let name = read_string(data, &mut offset, name_len)?;
    let extra = if acknowledged {
        String::new()
    } else {
        let extra_len = read_u16(data, &mut offset)? as usize;
        read_string(data, &mut offset, extra_len)?
    };
    Ok(CommandPacket {
        timestamp,
        acknowledged,
        name,
        extra,
    })
}

struct TelemetryPacket {
    tag: String,
    entries: Vec<(String, String)>,
}

fn is_system_key(key: &str) -> bool {
    matches!(key, SYSTEM_NONE_KEY | SYSTEM_ERROR_KEY | SYSTEM_WARNING_KEY)
}

/// Merge one telemetry packet into the snapshot. The RC interleaves three
/// kinds of packet: OpMode telemetry (empty tag), battery level, and system
/// status. Only OpMode packets replace the telemetry list; system status is
/// tracked separately so neither kind wipes out the other.
fn apply_telemetry(snapshot: &mut RobotSnapshot, packet: TelemetryPacket) {
    let system_packet = is_system_key(&packet.tag);
    let mut saw_system_key = false;
    let mut lines = Vec::new();
    for (key, value) in packet.entries {
        if key == ROBOT_BATTERY_KEY {
            snapshot.robot_battery = Some(value);
        } else if is_system_key(&key) {
            saw_system_key = true;
            let message = value.trim();
            snapshot.system_status = match key.as_str() {
                SYSTEM_ERROR_KEY if !message.is_empty() => Some(SystemStatus {
                    level: "error".to_string(),
                    message: message.to_string(),
                }),
                SYSTEM_WARNING_KEY if !message.is_empty() => Some(SystemStatus {
                    level: "warning".to_string(),
                    message: message.to_string(),
                }),
                _ => None,
            };
        } else if system_packet {
            // Not expected from the SDK; never show it as OpMode telemetry.
        } else if key.starts_with('\0') {
            if !value.trim().is_empty() {
                lines.push(TelemetryLine {
                    key: String::new(),
                    value,
                });
            }
        } else if !(key.trim().is_empty() && value.trim().is_empty()) {
            lines.push(TelemetryLine { key, value });
        }
    }
    if packet.tag == SYSTEM_NONE_KEY && !saw_system_key {
        snapshot.system_status = None;
    }
    if !lines.is_empty() {
        snapshot.telemetry = lines;
    }
}

fn decode_telemetry(data: &[u8]) -> Result<TelemetryPacket, RobocolError> {
    let mut offset = 5;
    let _timestamp = read_i64(data, &mut offset)?;
    let _sorted = read_u8(data, &mut offset)?;
    let _robot_state = read_u8(data, &mut offset)?;
    let tag_len = read_u8(data, &mut offset)? as usize;
    let tag = read_string(data, &mut offset, tag_len)?;

    let mut result = Vec::new();
    let string_count = read_u8(data, &mut offset)? as usize;
    for _ in 0..string_count {
        let key_len = read_u16(data, &mut offset)? as usize;
        let key = read_string(data, &mut offset, key_len)?;
        let value_len = read_u16(data, &mut offset)? as usize;
        let value = read_string(data, &mut offset, value_len)?;
        result.push((key, value));
    }

    let number_count = read_u8(data, &mut offset)? as usize;
    for _ in 0..number_count {
        let key_len = read_u16(data, &mut offset)? as usize;
        let key = read_string(data, &mut offset, key_len)?;
        let value = read_f32(data, &mut offset)?;
        result.push((key, format!("{value:.3}")));
    }
    Ok(TelemetryPacket {
        tag,
        entries: result,
    })
}

fn read_u8(data: &[u8], offset: &mut usize) -> Result<u8, RobocolError> {
    if *offset >= data.len() {
        return Err(RobocolError::Protocol("short packet".to_string()));
    }
    let value = data[*offset];
    *offset += 1;
    Ok(value)
}

fn read_u16(data: &[u8], offset: &mut usize) -> Result<u16, RobocolError> {
    if *offset + 2 > data.len() {
        return Err(RobocolError::Protocol("short packet".to_string()));
    }
    let value = u16::from_be_bytes([data[*offset], data[*offset + 1]]);
    *offset += 2;
    Ok(value)
}

fn read_i64(data: &[u8], offset: &mut usize) -> Result<i64, RobocolError> {
    if *offset + 8 > data.len() {
        return Err(RobocolError::Protocol("short packet".to_string()));
    }
    let value = i64::from_be_bytes([
        data[*offset],
        data[*offset + 1],
        data[*offset + 2],
        data[*offset + 3],
        data[*offset + 4],
        data[*offset + 5],
        data[*offset + 6],
        data[*offset + 7],
    ]);
    *offset += 8;
    Ok(value)
}

fn read_f32(data: &[u8], offset: &mut usize) -> Result<f32, RobocolError> {
    if *offset + 4 > data.len() {
        return Err(RobocolError::Protocol("short packet".to_string()));
    }
    let value = f32::from_be_bytes([
        data[*offset],
        data[*offset + 1],
        data[*offset + 2],
        data[*offset + 3],
    ]);
    *offset += 4;
    Ok(value)
}

fn read_string(data: &[u8], offset: &mut usize, len: usize) -> Result<String, RobocolError> {
    if *offset + len > data.len() {
        return Err(RobocolError::Protocol("short packet".to_string()));
    }
    let value = str::from_utf8(&data[*offset..*offset + len])
        .map_err(|err| RobocolError::Protocol(err.to_string()))?
        .to_string();
    *offset += len;
    Ok(value)
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64
}

fn monotonic_nanos() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .min(i64::MAX as u128) as i64
}

fn robot_state_name(value: i8) -> String {
    match value {
        0 => "Not started",
        1 => "Init",
        2 => "Running",
        3 => "Stopped",
        4 => "Emergency stop",
        _ => "Unknown",
    }
    .to_string()
}

fn strip_xml_extension(name: &str) -> String {
    name.trim()
        .strip_suffix(".xml")
        .or_else(|| name.trim().strip_suffix(".XML"))
        .unwrap_or_else(|| name.trim())
        .to_string()
}

/// CMD_SHOW_TOAST carries a JSON `ShowToast` payload in newer SDKs and a plain
/// string in older ones. Extract the human-readable message either way.
fn parse_toast_message(extra: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(extra) {
        if let Some(message) = value.get("message").and_then(|m| m.as_str()) {
            return message.to_string();
        }
    }
    extra.trim().to_string()
}

#[cfg(test)]
mod configuration_tests {
    use super::*;

    fn client() -> (Arc<RobocolClient>, UdpSocket) {
        let robot = UdpSocket::bind("127.0.0.1:0").unwrap();
        robot
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let client = Arc::new(RobocolClient {
            socket: Mutex::new(Some(UdpSocket::bind("127.0.0.1:0").unwrap())),
            peer: robot.local_addr().unwrap(),
            sequence: AtomicU16::new(1),
            running: AtomicBool::new(true),
            snapshot: Arc::new(RwLock::new(RobotSnapshot::default())),
            last_config_xml: Mutex::new(None),
            observations: Mutex::new(RuntimeObservations::default()),
            operation: Mutex::new(()),
            log: Arc::new(SessionLog::new()),
        });
        (client, robot)
    }

    fn notify(client: &RobocolClient, timestamp: i64, name: &str, extra: &str) {
        client.handle_command(&encode_command(1, timestamp, false, name, extra));
    }

    #[test]
    fn occupied_port_returns_actionable_error_instead_of_falling_back() {
        let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = occupied.local_addr().unwrap();
        let error = bind_required_socket(address).unwrap_err();
        assert!(matches!(error, RobocolError::PortInUse(port) if port == address.port()));
        assert!(error.to_string().contains("already in use"));
        assert!(error.to_string().contains("try Connect again"));
        drop(occupied);
        assert_eq!(
            bind_required_socket(address).unwrap().local_addr().unwrap(),
            address
        );
    }

    #[test]
    fn disconnect_releases_socket_even_while_workers_retain_client() {
        let (client, _robot) = client();
        let address = client
            .socket
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();
        let worker_reference = Arc::clone(&client);
        client.disconnect();
        let rebound = bind_required_socket(address).unwrap();
        assert_eq!(rebound.local_addr().unwrap(), address);
        assert!(worker_reference.send_raw(&[1, 2, 3]).is_err());
        client.disconnect(); // Closing twice is harmless.
    }

    #[test]
    fn restart_requires_new_transition_and_ignores_duplicates_and_reordering() {
        let mut states = RuntimeObservations::default();
        states.observe_state(10, 2);
        let baseline = states;
        states.observe_state(11, 2);
        assert!(!states.restarted_since(baseline));
        states.observe_state(12, 1);
        states.observe_state(11, 2);
        assert!(!states.restarted_since(baseline));
        states.observe_state(13, 2);
        assert!(states.restarted_since(baseline));
        let next = states;
        states.observe_state(12, 1);
        states.observe_state(13, 2);
        assert!(!states.restarted_since(next));
    }

    #[test]
    fn invalid_or_duplicate_metadata_is_not_fresh() {
        let (client, _) = client();
        notify(&client, 10, CMD_NOTIFY_ACTIVE_CONFIGURATION, "invalid");
        assert_eq!(client.observations.lock().unwrap().active_config, 0);
        notify(
            &client,
            11,
            CMD_NOTIFY_ACTIVE_CONFIGURATION,
            r#"{"name":"Test"}"#,
        );
        notify(
            &client,
            10,
            CMD_NOTIFY_ACTIVE_CONFIGURATION,
            r#"{"name":"Old"}"#,
        );
        assert!(client.has_active_config("Test"));
        assert_eq!(client.observations.lock().unwrap().active_config, 11);
    }

    #[test]
    fn timeout_and_robot_errors_are_failures() {
        let (client, _) = client();
        let error = client
            .wait_for(
                "runtime restart",
                Duration::from_millis(1),
                || false,
                || Ok(()),
            )
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("timed out waiting for runtime restart"));
        client.snapshot.write().unwrap().robot_error = Some("Hardware unavailable".into());
        let error = client
            .wait_for(
                "runtime restart",
                Duration::from_secs(1),
                || true,
                || Ok(()),
            )
            .unwrap_err();
        assert!(error.to_string().contains("Hardware unavailable"));
    }

    #[test]
    fn config_change_blocks_init_start_and_concurrent_changes() {
        let (client, _) = client();
        let _operation = client.operation.lock().unwrap();
        assert!(client.snapshot().config_applying);
        assert!(client.init_op_mode("Drive").is_err());
        assert!(client.run_op_mode("Drive").is_err());
        assert!(client.activate_config("Test").is_err());
        assert!(client.save_config_xml("Test", "<Robot/>").is_err());
    }

    #[test]
    fn fresh_emergency_stop_and_disconnect_fail_wait() {
        let (client, _) = client();
        notify(&client, 1, CMD_NOTIFY_ROBOT_STATE, "4");
        let error = client
            .wait_for("restart", Duration::from_secs(1), || true, || Ok(()))
            .unwrap_err();
        assert!(error.to_string().contains("emergency stop"));
        client.clear_robot_messages();
        client.disconnect();
        let error = client
            .wait_for("restart", Duration::from_secs(1), || true, || Ok(()))
            .unwrap_err();
        assert!(error.to_string().contains("disconnected"));
    }

    fn config_flow(save: bool) {
        let (client, robot) = client();
        // Deliberately cache the same name/Running: neither proves application.
        notify(
            &client,
            1,
            CMD_NOTIFY_ACTIVE_CONFIGURATION,
            r#"{"name":"Test"}"#,
        );
        notify(&client, 2, CMD_NOTIFY_ROBOT_STATE, "2");
        let responder = client.clone();
        let worker = thread::spawn(move || {
            let mut timestamp = 10;
            let mut restarted = false;
            let mut saw_change = false;
            let mut fresh = (false, false, false);
            loop {
                let mut buffer = [0; 8192];
                let count = robot.recv(&mut buffer).unwrap();
                let command = decode_command(&buffer[..count]).unwrap();
                if command.acknowledged {
                    continue;
                }
                timestamp += 1;
                match command.name.as_str() {
                    CMD_SAVE_CONFIGURATION | CMD_ACTIVATE_CONFIGURATION => {
                        assert_eq!(command.name == CMD_SAVE_CONFIGURATION, save);
                        saw_change = true;
                    }
                    CMD_RESTART_ROBOT => {
                        assert!(saw_change);
                        assert!(!restarted, "restart must only be requested once");
                        notify(&responder, timestamp, CMD_NOTIFY_ROBOT_STATE, "1");
                        timestamp += 1;
                        notify(&responder, timestamp, CMD_NOTIFY_ROBOT_STATE, "2");
                        restarted = true;
                    }
                    CMD_REQUEST_ACTIVE_CONFIG => {
                        notify(
                            &responder,
                            timestamp,
                            CMD_NOTIFY_ACTIVE_CONFIGURATION,
                            r#"{"name":"Test"}"#,
                        );
                        if restarted {
                            fresh.0 = true;
                        }
                    }
                    CMD_REQUEST_OP_MODE_LIST => {
                        assert!(restarted);
                        notify(
                            &responder,
                            timestamp,
                            CMD_NOTIFY_OP_MODE_LIST,
                            r#"[{"name":"Drive"}]"#,
                        );
                        fresh.1 = true;
                    }
                    CMD_REQUEST_CONFIGURATIONS => {
                        assert!(restarted);
                        notify(
                            &responder,
                            timestamp,
                            CMD_REQUEST_CONFIGURATIONS_RESP,
                            r#"[{"name":"Test"}]"#,
                        );
                        fresh.2 = true;
                    }
                    _ => panic!("unexpected command {}", command.name),
                }
                if fresh == (true, true, true) {
                    break;
                }
            }
        });
        if save {
            client.save_config_xml("Test", "<Robot/>").unwrap();
        } else {
            client.activate_config("Test").unwrap();
        }
        worker.join().unwrap();
        let snapshot = client.snapshot();
        assert_eq!(snapshot.op_modes[0].name, "Drive");
        assert_eq!(
            snapshot.active_op_mode.as_deref(),
            Some(DEFAULT_OP_MODE_NAME)
        );
        assert!(!snapshot.op_mode_running);
    }

    #[test]
    fn activation_restarts_and_refreshes_hardware_metadata() {
        config_flow(false);
    }

    #[test]
    fn upload_restarts_even_when_overwriting_active_config() {
        config_flow(true);
    }
}

#[cfg(test)]
mod telemetry_tests {
    use super::*;

    const LOW_BATTERY: &str =
        "Control Hub temporarily reported that the battery was too low to run motors and servos";

    /// Encode a TelemetryMessage the way RobotCore does (type 5).
    fn encode_telemetry(tag: &str, strings: &[(&str, &str)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0i64.to_be_bytes());
        payload.push(0); // sorted
        payload.push(2); // robot state
        payload.push(tag.len() as u8);
        payload.extend_from_slice(tag.as_bytes());
        payload.push(strings.len() as u8);
        for (key, value) in strings {
            payload.extend_from_slice(&(key.len() as u16).to_be_bytes());
            payload.extend_from_slice(key.as_bytes());
            payload.extend_from_slice(&(value.len() as u16).to_be_bytes());
            payload.extend_from_slice(value.as_bytes());
        }
        payload.push(0); // numeric entries
        let mut packet = vec![5];
        packet.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        packet.extend_from_slice(&1u16.to_be_bytes());
        packet.extend_from_slice(&payload);
        packet
    }

    fn apply(snapshot: &mut RobotSnapshot, tag: &str, strings: &[(&str, &str)]) {
        apply_telemetry(
            snapshot,
            decode_telemetry(&encode_telemetry(tag, strings)).unwrap(),
        );
    }

    fn system(snapshot: &mut RobotSnapshot, key: &str, message: &str) {
        apply(snapshot, key, &[(key, message)]);
    }

    fn keys(snapshot: &RobotSnapshot) -> Vec<&str> {
        snapshot
            .telemetry
            .iter()
            .map(|line| line.key.as_str())
            .collect()
    }

    #[test]
    fn decode_exposes_tag() {
        let packet =
            decode_telemetry(&encode_telemetry(SYSTEM_WARNING_KEY, &[("a", "b")])).unwrap();
        assert_eq!(packet.tag, SYSTEM_WARNING_KEY);
        assert_eq!(packet.entries, vec![("a".to_string(), "b".to_string())]);
    }

    #[test]
    fn warning_persists_across_opmode_packets_and_stays_out_of_telemetry() {
        let mut snapshot = RobotSnapshot::default();
        system(&mut snapshot, SYSTEM_WARNING_KEY, LOW_BATTERY);
        assert!(snapshot.telemetry.is_empty());
        apply(&mut snapshot, "", &[("Status", "Running")]);
        apply(&mut snapshot, "", &[("Status", "Still running")]);
        assert_eq!(
            snapshot.system_status,
            Some(SystemStatus {
                level: "warning".into(),
                message: LOW_BATTERY.into(),
            })
        );
        assert_eq!(keys(&snapshot), vec!["Status"]);
        assert_eq!(snapshot.telemetry[0].value, "Still running");
    }

    #[test]
    fn system_none_clears_status() {
        let mut snapshot = RobotSnapshot::default();
        system(&mut snapshot, SYSTEM_ERROR_KEY, "Hardware fault");
        assert_eq!(snapshot.system_status.as_ref().unwrap().level, "error");
        system(&mut snapshot, SYSTEM_WARNING_KEY, LOW_BATTERY);
        assert_eq!(snapshot.system_status.as_ref().unwrap().level, "warning");
        system(&mut snapshot, SYSTEM_NONE_KEY, "");
        assert_eq!(snapshot.system_status, None);
        assert!(snapshot.telemetry.is_empty());
    }

    #[test]
    fn opmode_lines_persist_across_status_and_battery_packets() {
        let mut snapshot = RobotSnapshot::default();
        apply(
            &mut snapshot,
            "",
            &[("Status", "Running"), ("Heading", "90")],
        );
        system(&mut snapshot, SYSTEM_WARNING_KEY, LOW_BATTERY);
        system(&mut snapshot, SYSTEM_NONE_KEY, "");
        apply(
            &mut snapshot,
            ROBOT_BATTERY_KEY,
            &[(ROBOT_BATTERY_KEY, "12.81")],
        );
        assert_eq!(keys(&snapshot), vec!["Status", "Heading"]);
        assert_eq!(snapshot.robot_battery.as_deref(), Some("12.81"));
    }

    #[test]
    fn system_key_without_system_tag_is_still_routed_to_status() {
        let mut snapshot = RobotSnapshot::default();
        apply(
            &mut snapshot,
            "",
            &[("Status", "Running"), (SYSTEM_WARNING_KEY, LOW_BATTERY)],
        );
        assert_eq!(keys(&snapshot), vec!["Status"]);
        assert_eq!(
            snapshot.system_status.as_ref().unwrap().message,
            LOW_BATTERY
        );
    }

    #[test]
    fn handle_telemetry_updates_client_and_disconnect_clears_status() {
        let robot = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = RobocolClient {
            socket: Mutex::new(Some(UdpSocket::bind("127.0.0.1:0").unwrap())),
            peer: robot.local_addr().unwrap(),
            sequence: AtomicU16::new(1),
            running: AtomicBool::new(true),
            snapshot: Arc::new(RwLock::new(RobotSnapshot::default())),
            last_config_xml: Mutex::new(None),
            observations: Mutex::new(RuntimeObservations::default()),
            operation: Mutex::new(()),
            log: Arc::new(SessionLog::new()),
        };
        client.handle_telemetry(&encode_telemetry(
            SYSTEM_WARNING_KEY,
            &[(SYSTEM_WARNING_KEY, LOW_BATTERY)],
        ));
        client.handle_telemetry(&encode_telemetry("", &[("Status", "Running")]));
        let snapshot = client.snapshot();
        assert_eq!(snapshot.system_status.unwrap().message, LOW_BATTERY);
        assert_eq!(snapshot.telemetry.len(), 1);
        client.disconnect();
        assert_eq!(client.snapshot().system_status, None);
    }
}
