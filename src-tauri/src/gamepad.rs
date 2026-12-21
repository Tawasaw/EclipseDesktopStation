use crate::debug_log::SessionLog;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A gamepad state with the named buttons down (automation's `press`).
pub fn buttons_state(buttons: &[String]) -> Result<GamepadState, String> {
    if buttons.is_empty() {
        return Err("press requires at least one button".to_string());
    }
    let mut state = GamepadState::default();
    for button in buttons {
        let field = match button.as_str() {
            "a" => &mut state.a,
            "b" => &mut state.b,
            "x" => &mut state.x,
            "y" => &mut state.y,
            "dpad_up" => &mut state.dpad_up,
            "dpad_down" => &mut state.dpad_down,
            "dpad_left" => &mut state.dpad_left,
            "dpad_right" => &mut state.dpad_right,
            "left_bumper" => &mut state.left_bumper,
            "right_bumper" => &mut state.right_bumper,
            "back" => &mut state.back,
            "start" => &mut state.start,
            "guide" => &mut state.guide,
            "left_stick_button" => &mut state.left_stick_button,
            "right_stick_button" => &mut state.right_stick_button,
            other => return Err(format!("unknown button '{other}'")),
        };
        *field = true;
    }
    Ok(state)
}

/// Gamepad wire format, mirroring `Gamepad.toByteArray()` in FTC SDK 12.0
/// (ROBOCOL_GAMEPAD_VERSION 5, 60-byte payload).
const GAMEPAD_VERSION: u8 = 5;
const GAMEPAD_PAYLOAD_SIZE: usize = 60;
/// `Gamepad.Type` / `Gamepad.LegacyType` ordinals. The SDK 12.0 Driver Station
/// reports PS4-compatible gamepads as SONY_PS4 and everything else (F310
/// included) as XBOX_360.
const GAMEPAD_TYPE_XBOX_360: u8 = 2;
const GAMEPAD_TYPE_SONY_PS4: u8 = 3;
/// The DS stops resending a gamepad that has been at rest this long
/// (SendOnceRunnable.GAMEPAD_UPDATE_THRESHOLD).
const AT_REST_RESEND_MS: i64 = 1000;
/// How many zeroed packets to send for a user slot that loses its gamepad, so
/// the robot doesn't keep acting on the last stick position.
const NEUTRAL_REPEATS: u8 = 3;
/// Name shown for the on-screen, keyboard-driven gamepad.
const VIRTUAL_NAME: &str = "Virtual F310 (keyboard)";
/// The UI refreshes the virtual gamepad several times a second while it is
/// open. If it goes quiet this long (window hung, webview reloaded), zero the
/// gamepad so the robot doesn't keep driving on a held key.
const VIRTUAL_TIMEOUT_MS: i64 = 500;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadState {
    pub left_stick_x: f32,
    pub left_stick_y: f32,
    pub right_stick_x: f32,
    pub right_stick_y: f32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub dpad_up: bool,
    pub dpad_down: bool,
    pub dpad_left: bool,
    pub dpad_right: bool,
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    pub guide: bool,
    pub start: bool,
    pub back: bool,
    pub left_bumper: bool,
    pub right_bumper: bool,
    pub left_stick_button: bool,
    pub right_stick_button: bool,
}

impl GamepadState {
    /// Same axes-only check as `Gamepad.atRest()`.
    fn at_rest(&self) -> bool {
        self.left_stick_x == 0.0
            && self.left_stick_y == 0.0
            && self.right_stick_x == 0.0
            && self.right_stick_y == 0.0
            && self.left_trigger == 0.0
            && self.right_trigger == 0.0
    }

    /// Clamp values from untrusted sources (the UI) to the ranges the SDK
    /// expects; non-finite values become 0.
    fn sanitized(mut self) -> Self {
        let clamp = |value: f32, min: f32| {
            if value.is_finite() {
                value.clamp(min, 1.0)
            } else {
                0.0
            }
        };
        self.left_stick_x = clamp(self.left_stick_x, -1.0);
        self.left_stick_y = clamp(self.left_stick_y, -1.0);
        self.right_stick_x = clamp(self.right_stick_x, -1.0);
        self.right_stick_y = clamp(self.right_stick_y, -1.0);
        self.left_trigger = clamp(self.left_trigger, 0.0);
        self.right_trigger = clamp(self.right_trigger, 0.0);
        self
    }

    /// Button bitfield in `toByteArray()` order: right_bumper is bit 0, the
    /// (unused here) touchpad bits sit above left_stick_button.
    fn button_bits(&self) -> i32 {
        [
            self.left_stick_button,
            self.right_stick_button,
            self.dpad_up,
            self.dpad_down,
            self.dpad_left,
            self.dpad_right,
            self.a,
            self.b,
            self.x,
            self.y,
            self.guide,
            self.start,
            self.back,
            self.left_bumper,
            self.right_bumper,
        ]
        .iter()
        .fold(0, |bits, &pressed| (bits << 1) | pressed as i32)
    }
}

/// Encode a Gamepad payload (without the 5-byte Robocol header).
fn encode_gamepad(
    id: i32,
    timestamp_ms: i64,
    user: u8,
    gamepad_type: u8,
    state: &GamepadState,
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(GAMEPAD_PAYLOAD_SIZE);
    payload.push(GAMEPAD_VERSION);
    payload.extend_from_slice(&id.to_be_bytes());
    payload.extend_from_slice(&timestamp_ms.to_be_bytes());
    for value in [
        state.left_stick_x,
        state.left_stick_y,
        state.right_stick_x,
        state.right_stick_y,
        state.left_trigger,
        state.right_trigger,
    ] {
        payload.extend_from_slice(&value.to_be_bytes());
    }
    payload.extend_from_slice(&state.button_bits().to_be_bytes());
    payload.push(user);
    // LegacyType and Type share ordinals for these two types.
    payload.push(gamepad_type);
    payload.push(gamepad_type);
    // Touchpad finger 1/2 x/y: not reported.
    payload.extend_from_slice(&[0; 16]);
    debug_assert_eq!(payload.len(), GAMEPAD_PAYLOAD_SIZE);
    payload
}

/// `MathUtil.cleanMotionValues`: zero inside the deadzone, clamp to [-1, 1],
/// and rescale so the output still spans the full range.
fn clean_motion_value(value: f32, deadzone: f32) -> f32 {
    if value < deadzone && value > -deadzone {
        0.0
    } else if value > 1.0 {
        1.0
    } else if value < -1.0 {
        -1.0
    } else if value > 0.0 {
        (value - deadzone) / (1.0 - deadzone)
    } else {
        (value + deadzone) / (1.0 - deadzone)
    }
}

/// Parse an XInput input report (20 bytes, type 0x00). Matches the DS's
/// XboxControlSurfacePacket: Y axes are inverted so pushing up is negative.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_xinput_report(report: &[u8], deadzone: f32) -> Option<GamepadState> {
    if report.len() < 14 || report[0] != 0x00 {
        return None;
    }
    let buttons = u16::from_be_bytes([report[2], report[3]]);
    let pressed = |mask: u16| buttons & mask != 0;
    let axis = |offset: usize| i16::from_le_bytes([report[offset], report[offset + 1]]) as f32;
    Some(GamepadState {
        dpad_up: pressed(0x0100),
        dpad_down: pressed(0x0200),
        dpad_left: pressed(0x0400),
        dpad_right: pressed(0x0800),
        start: pressed(0x1000),
        back: pressed(0x2000),
        left_stick_button: pressed(0x4000),
        right_stick_button: pressed(0x8000),
        left_bumper: pressed(0x0001),
        right_bumper: pressed(0x0002),
        guide: pressed(0x0004),
        a: pressed(0x0010),
        b: pressed(0x0020),
        x: pressed(0x0040),
        y: pressed(0x0080),
        left_trigger: report[4] as f32 / 255.0,
        right_trigger: report[5] as f32 / 255.0,
        left_stick_x: clean_motion_value(axis(6) / 32767.0, deadzone),
        left_stick_y: clean_motion_value(axis(8) / -32767.0, deadzone),
        right_stick_x: clean_motion_value(axis(10) / 32767.0, deadzone),
        right_stick_y: clean_motion_value(axis(12) / -32767.0, deadzone),
    })
}

#[derive(Debug, Clone, Copy)]
struct Model {
    name: &'static str,
    /// Stick deadzone from the DS's KnownGamepads table.
    deadzone: f32,
    ps4: bool,
}

/// The DS's deadzone for gamepads it doesn't recognize.
const UNKNOWN_DEADZONE: f32 = 0.2;

/// Gamepads the SDK 12.0 Driver Station knows (KnownGamepads.Model).
fn known_model(vendor: u16, product: u16) -> Option<Model> {
    let (name, deadzone, ps4) = match (vendor, product) {
        (0x054c, 0x05c4) | (0x054c, 0x09cc) => ("Sony DualShock 4", 0.08, true),
        (0x054c, 0x0ce6) => ("Sony DualSense", 0.05, true),
        (0x046d, 0xc21d) => ("Logitech F310", 0.06, false),
        (0x046d, 0xc216) => ("Logitech F310 (D mode)", 0.06, false),
        (0x7545, 0x0104) => ("Etpark gamepad", 0.05, true),
        (0x0c12, 0x2e18) => ("REV USB PS4-compatible gamepad", 0.0, true),
        (0x045e, 0x028e) => ("Xbox 360 Controller", 0.15, false),
        _ => return None,
    };
    Some(Model {
        name,
        deadzone,
        ps4,
    })
}

struct Pad {
    id: i32,
    name: String,
    user: Option<u8>,
    gamepad_type: u8,
    state: GamepadState,
    /// Monotonic ms of the last state change; sent as the Gamepad timestamp.
    changed_ms: i64,
}

struct NeutralPacket {
    id: i32,
    user: u8,
    gamepad_type: u8,
    remaining: u8,
}

struct VirtualPad {
    id: i32,
    /// Monotonic ms of the last update from the UI.
    seen_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GamepadInfo {
    pub id: i32,
    pub name: String,
    /// 1 = gamepad1, 2 = gamepad2, None = not sending to the robot.
    pub user: Option<u8>,
    pub state: GamepadState,
    /// True for the on-screen keyboard gamepad.
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GamepadStatus {
    pub notice: Option<String>,
    pub pads: Vec<GamepadInfo>,
}

pub struct GamepadManager {
    pads: Mutex<Vec<Pad>>,
    neutral: Mutex<Vec<NeutralPacket>>,
    /// User-facing problems, keyed by the backend that reported them.
    notices: Mutex<BTreeMap<&'static str, String>>,
    virtual_pad: Mutex<Option<VirtualPad>>,
    next_id: AtomicI32,
    log: Arc<SessionLog>,
}

impl GamepadManager {
    pub fn start(log: Arc<SessionLog>) -> Arc<Self> {
        let manager = Arc::new(Self::new(log));
        system::spawn(Arc::clone(&manager));
        #[cfg(target_os = "macos")]
        xinput_usb::spawn(Arc::clone(&manager));
        manager
    }

    fn new(log: Arc<SessionLog>) -> Self {
        Self {
            pads: Mutex::new(Vec::new()),
            neutral: Mutex::new(Vec::new()),
            notices: Mutex::new(BTreeMap::new()),
            virtual_pad: Mutex::new(None),
            next_id: AtomicI32::new(1),
            log,
        }
    }

    /// Attach the on-screen keyboard gamepad (or return the one already
    /// attached). It takes a free gamepad1/gamepad2 slot like a USB gamepad.
    pub fn open_virtual(&self) -> i32 {
        let mut slot = self.virtual_pad.lock().expect("virtual lock");
        if let Some(pad) = slot.as_mut() {
            pad.seen_ms = monotonic_ms();
            return pad.id;
        }
        let id = self.add_pad(VIRTUAL_NAME, false);
        *slot = Some(VirtualPad {
            id,
            seen_ms: monotonic_ms(),
        });
        id
    }

    /// Set the virtual gamepad's state. The UI calls this on every change and
    /// as a heartbeat while the virtual gamepad is open.
    pub fn update_virtual(&self, state: GamepadState) -> Result<(), String> {
        let id = {
            let mut slot = self.virtual_pad.lock().expect("virtual lock");
            let pad = slot
                .as_mut()
                .ok_or_else(|| "virtual gamepad is not open".to_string())?;
            pad.seen_ms = monotonic_ms();
            pad.id
        };
        self.update_pad(id, state.sanitized());
        Ok(())
    }

    /// Automation: hold `buttons` on the virtual gamepad, as gamepad `user`, for `hold`, then release
    /// them. Buttons only (no sticks or triggers), so automation can't drive the robot by itself. Refuses
    /// a slot held by a USB gamepad. The hold stays under VIRTUAL_TIMEOUT_MS, since nothing refreshes it.
    pub fn press(self: &Arc<Self>, user: u8, buttons: &[String], hold: Duration) -> Result<(), String> {
        if user != 1 && user != 2 {
            return Err("user must be 1 or 2".to_string());
        }
        if hold.as_millis() < 50 || hold.as_millis() >= VIRTUAL_TIMEOUT_MS as u128 {
            return Err(format!("hold_ms must be 50 to {}", VIRTUAL_TIMEOUT_MS - 1));
        }
        let state = buttons_state(buttons)?;
        let id = self.open_virtual();
        {
            let mut pads = self.pads.lock().expect("pads lock");
            if pads.iter().any(|pad| pad.id != id && pad.user == Some(user)) {
                return Err(format!("gamepad{user} is a USB gamepad; unassign it to press buttons from automation"));
            }
            self.assign(&mut pads, id, Some(user));
        }
        self.update_virtual(state)?;
        self.log.record("automation_press", json!({ "user": user, "buttons": buttons, "hold_ms": hold.as_millis() as u64 }));
        let manager = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(hold);
            let _ = manager.update_virtual(GamepadState::default());
        });
        Ok(())
    }

    /// Detach the virtual gamepad; its slot gets the usual neutral packets.
    pub fn close_virtual(&self) {
        let pad = self.virtual_pad.lock().expect("virtual lock").take();
        if let Some(pad) = pad {
            self.remove_pad(pad.id);
        }
    }

    /// Zero the virtual gamepad if the UI stopped refreshing it.
    fn expire_virtual(&self, now: i64) {
        let stale = {
            let slot = self.virtual_pad.lock().expect("virtual lock");
            slot.as_ref()
                .filter(|pad| now - pad.seen_ms > VIRTUAL_TIMEOUT_MS)
                .map(|pad| pad.id)
        };
        if let Some(id) = stale {
            self.update_pad(id, GamepadState::default());
        }
    }

    pub fn status(&self) -> GamepadStatus {
        let virtual_id = self
            .virtual_pad
            .lock()
            .expect("virtual lock")
            .as_ref()
            .map(|pad| pad.id);
        let notices = self.notices.lock().expect("notices lock");
        let pads = self.pads.lock().expect("pads lock");
        GamepadStatus {
            notice: (!notices.is_empty())
                .then(|| notices.values().cloned().collect::<Vec<_>>().join(" ")),
            pads: pads
                .iter()
                .map(|pad| GamepadInfo {
                    id: pad.id,
                    name: pad.name.clone(),
                    user: pad.user,
                    state: pad.state,
                    is_virtual: Some(pad.id) == virtual_id,
                })
                .collect(),
        }
    }

    /// Assign a gamepad to gamepad1/gamepad2 (or unassign with `None`). Any
    /// other gamepad holding that slot is unassigned, like the DS's Start+A /
    /// Start+B binding.
    pub fn set_user(&self, id: i32, user: Option<u8>) -> Result<(), String> {
        if matches!(user, Some(u) if u != 1 && u != 2) {
            return Err("user must be 1 or 2".to_string());
        }
        let mut pads = self.pads.lock().expect("pads lock");
        if !pads.iter().any(|pad| pad.id == id) {
            return Err("gamepad not found".to_string());
        }
        self.assign(&mut pads, id, user);
        Ok(())
    }

    /// Gamepad payloads to send this tick, following the DS rule: send every
    /// tick unless the gamepad has been at rest for over a second.
    pub fn take_transmissions(&self) -> Vec<Vec<u8>> {
        let now = monotonic_ms();
        self.expire_virtual(now);
        let mut payloads = Vec::new();
        {
            let mut neutral = self.neutral.lock().expect("neutral lock");
            for packet in neutral.iter_mut() {
                payloads.push(encode_gamepad(
                    packet.id,
                    now,
                    packet.user,
                    packet.gamepad_type,
                    &GamepadState::default(),
                ));
                packet.remaining -= 1;
            }
            neutral.retain(|packet| packet.remaining > 0);
        }
        let pads = self.pads.lock().expect("pads lock");
        for pad in pads.iter() {
            let Some(user) = pad.user else { continue };
            if now - pad.changed_ms > AT_REST_RESEND_MS && pad.state.at_rest() {
                continue;
            }
            payloads.push(encode_gamepad(
                pad.id,
                pad.changed_ms,
                user,
                pad.gamepad_type,
                &pad.state,
            ));
        }
        payloads
    }

    /// Register a newly attached gamepad and return its id.
    fn add_pad(&self, name: &str, ps4: bool) -> i32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut pads = self.pads.lock().expect("pads lock");
        pads.push(Pad {
            id,
            name: name.to_string(),
            user: None,
            gamepad_type: if ps4 {
                GAMEPAD_TYPE_SONY_PS4
            } else {
                GAMEPAD_TYPE_XBOX_360
            },
            state: GamepadState::default(),
            changed_ms: monotonic_ms(),
        });
        self.log
            .record("gamepad_added", json!({ "id": id, "name": name }));
        // Convenience over the official DS: take the first free slot so a
        // single plugged-in controller drives gamepad1 without Start+A.
        let free = [1, 2]
            .into_iter()
            .find(|slot| !pads.iter().any(|pad| pad.user == Some(*slot)));
        if let Some(slot) = free {
            self.assign(&mut pads, id, Some(slot));
        }
        id
    }

    fn remove_pad(&self, id: i32) {
        let mut pads = self.pads.lock().expect("pads lock");
        if let Some(index) = pads.iter().position(|pad| pad.id == id) {
            let pad = pads.remove(index);
            self.log.record("gamepad_removed", json!({ "id": id }));
            if let Some(user) = pad.user {
                self.queue_neutral(id, user, pad.gamepad_type);
            }
        }
    }

    fn update_pad(&self, id: i32, state: GamepadState) {
        let mut pads = self.pads.lock().expect("pads lock");
        let Some(pad) = pads.iter_mut().find(|pad| pad.id == id) else {
            return;
        };
        if pad.state == state {
            return;
        }
        let previous = pad.state;
        pad.state = state;
        pad.changed_ms = monotonic_ms();
        // DS binding gestures: Start+A -> gamepad1, Start+B -> gamepad2.
        if state.start && state.a && !previous.a {
            self.assign(&mut pads, id, Some(1));
        } else if state.start && state.b && !previous.b {
            self.assign(&mut pads, id, Some(2));
        }
    }

    fn set_notice(&self, source: &'static str, notice: Option<String>) {
        let mut notices = self.notices.lock().expect("notices lock");
        match notice {
            Some(message) => notices.insert(source, message),
            None => notices.remove(source),
        };
    }

    fn assign(&self, pads: &mut [Pad], id: i32, user: Option<u8>) {
        if let Some(user) = user {
            for other in pads.iter_mut().filter(|pad| pad.id != id) {
                if other.user == Some(user) {
                    other.user = None;
                }
            }
        }
        let Some(pad) = pads.iter_mut().find(|pad| pad.id == id) else {
            return;
        };
        if pad.user == user {
            return;
        }
        if let Some(previous) = pad.user {
            self.queue_neutral(id, previous, pad.gamepad_type);
        }
        pad.user = user;
        pad.changed_ms = monotonic_ms();
        self.log
            .record("gamepad_assigned", json!({ "id": id, "user": user }));
    }

    fn queue_neutral(&self, id: i32, user: u8, gamepad_type: u8) {
        let mut neutral = self.neutral.lock().expect("neutral lock");
        neutral.retain(|packet| packet.user != user);
        neutral.push(NeutralPacket {
            id,
            user,
            gamepad_type,
            remaining: NEUTRAL_REPEATS,
        });
    }
}

fn monotonic_ms() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    // Offset so timestamps are never zero, which the SDK treats as "unset".
    START.get_or_init(Instant::now).elapsed().as_millis() as i64 + 1
}

/// Gamepads the OS already recognizes, via gilrs: XInput/Windows.Gaming.Input
/// on Windows, evdev on Linux, HID on macOS (PS4/PS5, F310 in D mode, ...).
mod system {
    use super::{clean_motion_value, known_model, GamepadManager, GamepadState, UNKNOWN_DEADZONE};
    use gilrs::ev::filter::{axis_dpad_to_button, Filter};
    use gilrs::{Axis, Button, EventType, Gamepad, GamepadId, GilrsBuilder};
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    const NOTICE: &str = "system";
    const POLL_TIMEOUT: Duration = Duration::from_millis(50);

    struct Tracked {
        id: i32,
        deadzone: f32,
    }

    pub fn spawn(manager: Arc<GamepadManager>) {
        thread::spawn(move || {
            // Default filters include gilrs's own deadzone; apply the DS's
            // per-model deadzone instead, keeping only the hat-to-dpad mapping.
            let builder = GilrsBuilder::new()
                .with_default_filters(false)
                .set_update_state(false);
            let mut gilrs = match builder.build() {
                Ok(gilrs) => gilrs,
                Err(err) => {
                    manager.set_notice(NOTICE, Some(format!("Gamepad input unavailable: {err}")));
                    return;
                }
            };
            let mut tracked: HashMap<GamepadId, Tracked> = HashMap::new();
            let initial = gilrs.gamepads().map(|(gid, _)| gid).collect::<Vec<_>>();
            for gid in initial {
                connect(&manager, &mut tracked, gid, &gilrs.gamepad(gid));
            }
            loop {
                let mut changed = HashSet::new();
                let mut next = gilrs.next_event_blocking(Some(POLL_TIMEOUT));
                while let Some(event) = next.filter_ev(&axis_dpad_to_button, &mut gilrs) {
                    if !event.is_dropped() {
                        gilrs.update(&event);
                        match event.event {
                            EventType::Connected => {
                                connect(&manager, &mut tracked, event.id, &gilrs.gamepad(event.id));
                            }
                            EventType::Disconnected => {
                                if let Some(pad) = tracked.remove(&event.id) {
                                    manager.remove_pad(pad.id);
                                }
                            }
                            _ => {
                                changed.insert(event.id);
                            }
                        }
                    }
                    next = gilrs.next_event();
                }
                for gid in changed {
                    if let Some(pad) = tracked.get(&gid) {
                        manager.update_pad(pad.id, read_state(&gilrs.gamepad(gid), pad.deadzone));
                    }
                }
            }
        });
    }

    fn connect(
        manager: &GamepadManager,
        tracked: &mut HashMap<GamepadId, Tracked>,
        gid: GamepadId,
        gamepad: &Gamepad<'_>,
    ) {
        if tracked.contains_key(&gid) {
            return;
        }
        let model = gamepad
            .vendor_id()
            .zip(gamepad.product_id())
            .and_then(|(vendor, product)| known_model(vendor, product));
        let (name, deadzone, ps4) = match model {
            Some(model) => (model.name.to_string(), model.deadzone, model.ps4),
            None => (gamepad.name().to_string(), UNKNOWN_DEADZONE, false),
        };
        let id = manager.add_pad(&name, ps4);
        tracked.insert(gid, Tracked { id, deadzone });
    }

    fn read_state(gamepad: &Gamepad<'_>, deadzone: f32) -> GamepadState {
        let stick = |axis| clean_motion_value(gamepad.value(axis), deadzone);
        let trigger = |button| gamepad.button_data(button).map_or(0.0, |data| data.value());
        let pressed = |button| gamepad.is_pressed(button);
        GamepadState {
            // gilrs reports up as positive; FTC wants up negative.
            left_stick_x: stick(Axis::LeftStickX),
            left_stick_y: -stick(Axis::LeftStickY),
            right_stick_x: stick(Axis::RightStickX),
            right_stick_y: -stick(Axis::RightStickY),
            left_trigger: trigger(Button::LeftTrigger2),
            right_trigger: trigger(Button::RightTrigger2),
            dpad_up: pressed(Button::DPadUp),
            dpad_down: pressed(Button::DPadDown),
            dpad_left: pressed(Button::DPadLeft),
            dpad_right: pressed(Button::DPadRight),
            a: pressed(Button::South),
            b: pressed(Button::East),
            x: pressed(Button::West),
            y: pressed(Button::North),
            guide: pressed(Button::Mode),
            start: pressed(Button::Start),
            back: pressed(Button::Select),
            left_bumper: pressed(Button::LeftTrigger),
            right_bumper: pressed(Button::RightTrigger),
            left_stick_button: pressed(Button::LeftThumb),
            right_stick_button: pressed(Button::RightThumb),
        }
    }
}

/// XInput gamepads over raw USB. macOS has no driver for them, so they never
/// show up as HID devices (and gilrs can't see them).
#[cfg(target_os = "macos")]
mod xinput_usb {
    use super::{known_model, parse_xinput_report, GamepadManager};
    use nusb::transfer::{In, Interrupt};
    use nusb::{DeviceId, DeviceInfo, MaybeFuture};
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    const NOTICE: &str = "xinput";
    const XINPUT_DEVICES: &[(u16, u16)] = &[(0x046d, 0xc21d), (0x045e, 0x028e)];
    const XINPUT_INTERFACE: u8 = 0;
    const XINPUT_ENDPOINT_IN: u8 = 0x81;
    const SCAN_INTERVAL: Duration = Duration::from_secs(1);
    const READ_TIMEOUT: Duration = Duration::from_millis(250);

    type Endpoint = nusb::Endpoint<Interrupt, In>;

    pub fn spawn(manager: Arc<GamepadManager>) {
        thread::spawn(move || {
            let open: Arc<Mutex<HashSet<DeviceId>>> = Arc::default();
            loop {
                let notice = scan(&manager, &open);
                manager.set_notice(NOTICE, notice);
                thread::sleep(SCAN_INTERVAL);
            }
        });
    }

    /// Open any newly attached XInput gamepads. Returns a user-facing notice
    /// for gamepads that are present but unusable.
    fn scan(manager: &Arc<GamepadManager>, open: &Arc<Mutex<HashSet<DeviceId>>>) -> Option<String> {
        let devices = match nusb::list_devices().wait() {
            Ok(devices) => devices,
            Err(err) => return Some(format!("USB scan failed: {err}")),
        };
        let mut notice = None;
        for info in devices {
            let key = (info.vendor_id(), info.product_id());
            if !XINPUT_DEVICES.contains(&key)
                || open.lock().expect("open lock").contains(&info.id())
            {
                continue;
            }
            let Some(model) = known_model(key.0, key.1) else {
                continue;
            };
            match open_endpoint(&info) {
                Ok(endpoint) => {
                    open.lock().expect("open lock").insert(info.id());
                    let id = manager.add_pad(model.name, model.ps4);
                    spawn_reader(
                        endpoint,
                        id,
                        model.deadzone,
                        info.id(),
                        Arc::clone(manager),
                        Arc::clone(open),
                    );
                }
                Err(err) => notice = Some(format!("Could not open {}: {err}", model.name)),
            }
        }
        notice
    }

    fn open_endpoint(info: &DeviceInfo) -> Result<Endpoint, nusb::Error> {
        let device = info.open().wait()?;
        // With no driver attached, macOS leaves the device unconfigured.
        if device.active_configuration().is_err() {
            device.set_configuration(1).wait()?;
        }
        let interface = device.claim_interface(XINPUT_INTERFACE).wait()?;
        interface.endpoint::<Interrupt, In>(XINPUT_ENDPOINT_IN)
    }

    fn spawn_reader(
        mut endpoint: Endpoint,
        id: i32,
        deadzone: f32,
        device: DeviceId,
        manager: Arc<GamepadManager>,
        open: Arc<Mutex<HashSet<DeviceId>>>,
    ) {
        thread::spawn(move || {
            loop {
                while endpoint.pending() < 2 {
                    let buffer = endpoint.allocate(endpoint.max_packet_size());
                    endpoint.submit(buffer);
                }
                let Some(completion) = endpoint.wait_next_complete(READ_TIMEOUT) else {
                    continue;
                };
                // Any transfer error here means unplugged or a stalled pipe;
                // drop the gamepad and let the next scan reopen it.
                if completion.status.is_err() {
                    break;
                }
                if let Some(state) = parse_xinput_report(&completion.buffer, deadzone) {
                    manager.update_pad(id, state);
                }
                endpoint.submit(completion.buffer);
            }
            manager.remove_pad(id);
            open.lock().expect("open lock").remove(&device);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_matches_sdk_layout() {
        let state = GamepadState {
            left_stick_y: -1.0,
            a: true,
            right_bumper: true,
            ..GamepadState::default()
        };
        let payload = encode_gamepad(7, 1234, 1, GAMEPAD_TYPE_XBOX_360, &state);
        assert_eq!(payload.len(), GAMEPAD_PAYLOAD_SIZE);
        assert_eq!(payload[0], 5);
        assert_eq!(&payload[1..5], &7_i32.to_be_bytes());
        assert_eq!(&payload[5..13], &1234_i64.to_be_bytes());
        assert_eq!(&payload[17..21], &(-1.0_f32).to_be_bytes());
        // a = bit 8, right_bumper = bit 0.
        assert_eq!(&payload[37..41], &0x101_i32.to_be_bytes());
        assert_eq!(&payload[41..44], &[1, 2, 2]);
    }

    #[test]
    fn xinput_report_parses_like_the_ds() {
        // Left stick fully up, A + left bumper, right trigger full.
        let mut report = [0_u8; 20];
        report[1] = 0x14;
        report[3] = 0x11;
        report[5] = 0xff;
        report[8..10].copy_from_slice(&32767_i16.to_le_bytes());
        let state = parse_xinput_report(&report, 0.06).unwrap();
        assert!(state.a && state.left_bumper && !state.b);
        assert_eq!(state.left_stick_y, -1.0);
        assert_eq!(state.right_trigger, 1.0);
        assert_eq!(state.left_stick_x, 0.0);
    }

    #[test]
    fn automation_press_buttons_only() {
        let state = buttons_state(&["a".into(), "dpad_up".into()]).unwrap();
        assert!(state.a && state.dpad_up && !state.b);
        assert!(state.at_rest(), "buttons never move the sticks");
        assert!(buttons_state(&[]).is_err());
        assert!(buttons_state(&["left_stick_y".into()]).is_err());
    }

    #[test]
    fn automation_press_refuses_a_usb_gamepads_slot() {
        let manager = Arc::new(GamepadManager::new(Arc::new(SessionLog::new())));
        let usb = manager.add_pad("USB F310", false);
        assert_eq!(manager.status().pads[0].user, Some(1));
        let hold = Duration::from_millis(100);
        assert!(manager.press(1, &["a".into()], hold).is_err());
        assert_eq!(manager.status().pads.iter().find(|p| p.id == usb).unwrap().user, Some(1));
        manager.press(2, &["y".into()], hold).unwrap();
        let virtual_pad = manager.status().pads.into_iter().find(|p| p.is_virtual).unwrap();
        assert_eq!(virtual_pad.user, Some(2));
        assert!(virtual_pad.state.y);
        assert!(manager.press(2, &["a".into()], Duration::from_millis(600)).is_err());
        assert!(manager.press(3, &["a".into()], hold).is_err());
    }

    #[test]
    fn virtual_gamepad_lifecycle() {
        let manager = GamepadManager::new(Arc::new(SessionLog::new()));
        assert!(manager.update_virtual(GamepadState::default()).is_err());
        let id = manager.open_virtual();
        assert_eq!(manager.open_virtual(), id, "opening twice reuses the pad");
        let status = manager.status();
        assert_eq!(status.pads.len(), 1);
        assert!(status.pads[0].is_virtual);
        assert_eq!(status.pads[0].user, Some(1));

        let driving = GamepadState {
            left_stick_y: -3.0,
            right_trigger: f32::NAN,
            a: true,
            ..GamepadState::default()
        };
        manager.update_virtual(driving).unwrap();
        let state = manager.status().pads[0].state;
        assert_eq!(state.left_stick_y, -1.0);
        assert_eq!(state.right_trigger, 0.0);
        assert!(state.a);
        assert_eq!(manager.take_transmissions().len(), 1);

        // No heartbeat from the UI: the pad is zeroed.
        manager.expire_virtual(monotonic_ms() + VIRTUAL_TIMEOUT_MS + 1);
        assert_eq!(manager.status().pads[0].state, GamepadState::default());

        manager.close_virtual();
        assert!(manager.status().pads.is_empty());
        // Neutral packets for the freed gamepad1 slot.
        let sent = manager.take_transmissions();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0][41], 1);
    }

    #[test]
    fn deadzone_rescales() {
        assert_eq!(clean_motion_value(0.05, 0.06), 0.0);
        assert_eq!(clean_motion_value(-1.2, 0.06), -1.0);
        assert!((clean_motion_value(0.53, 0.06) - 0.5).abs() < 1e-6);
    }
}
