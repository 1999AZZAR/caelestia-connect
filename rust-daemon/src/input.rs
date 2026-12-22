//! Turns a paired device's touchpad, keyboard, pen and presentation remote into desktop input.

mod device;
mod layout;

use crate::state::State;
use device::{Device, Kind};
use layout::Layout;
use serde_json::{Value, json};
use std::{collections::BTreeMap, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, Command},
    sync::mpsc,
    time::{Instant, sleep, sleep_until, timeout},
};

pub use device::unavailable_reason;

pub const MOUSEPAD: &str = "mousepad";
pub const DIGITIZER: &str = "digitizer";
pub const PRESENTER: &str = "presenter";
pub const PEN_SESSION: &str = "kdeconnect.digitizer.session";
pub const PEN: &str = "kdeconnect.digitizer";
pub const PRESENTATION: &str = "kdeconnect.presenter";
const OVERLAY_IDLE: Duration = Duration::from_secs(30);
const OVERLAY_WRITE: Duration = Duration::from_millis(500);
const TEXT_LIMIT: usize = 4096;
const PASTE_LIMIT: usize = 16;
const MOTION_LIMIT: f64 = 10_000.0;
const MODIFIERS: [(&str, u16); 4] = [("ctrl", 29), ("alt", 56), ("shift", 42), ("super", 125)];
const KEY_V: u16 = 47;
const LEFT: u16 = 0x110;
const RIGHT: u16 = 0x111;
const MIDDLE: u16 = 0x112;

pub struct Job {
    pub plugin: &'static str,
    pub device: String,
    pub serial: u64,
    pub kind: String,
    pub body: Value,
}

/// Splits on character boundaries into pieces of at most `limit` bytes.
fn chunks(mut text: &str, limit: usize) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut end = text.len().min(limit);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (chunk, rest) = text.split_at(end);
        text = rest;
        Some(chunk)
    })
}

/// KDE Connect "specialKey" numbers as evdev key codes.
fn special_key(special: u64) -> Option<u16> {
    const KEYS: [u16; 20] = [
        14, 15, 101, 105, 103, 106, 108, 104, 109, 102, 107, 28, 111, 1, 99, 70, 29, 56, 42, 125,
    ];
    const FUNCTION_KEYS: [u16; 12] = [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88];
    let index = usize::try_from(special.checked_sub(1)?).ok()?;
    KEYS.iter().chain(&FUNCTION_KEYS).nth(index).copied()
}

struct Overlay {
    child: Child,
    input: ChildStdin,
    until: Instant,
}

#[derive(Default)]
struct Desktop {
    pointer: Option<Device>,
    remainder: (f64, f64),
    /// Loaded once per link, so reconnecting picks up a changed keyboard layout.
    layout: Option<(u64, Layout)>,
    pointer_failed: bool,
    /// The device and link holding the left button down.
    held: Option<(String, u64)>,
    tablets: BTreeMap<String, (u64, Device)>,
    overlays: BTreeMap<String, Overlay>,
}

impl Desktop {
    fn pointer(&mut self) -> Option<&mut Device> {
        if self.pointer.is_none() {
            match Device::open(Kind::Pointer) {
                Ok(device) => self.pointer = Some(device),
                Err(error) => eprintln!("Virtual input unavailable: {error:#}"),
            }
        }
        self.pointer.as_mut()
    }

    /// The compositor needs a moment to notice a new device, so it is created ahead of input.
    fn prepare(&mut self, state: &State) {
        if self.pointer.is_none()
            && !self.pointer_failed
            && device::unavailable_reason().is_none()
            && state.wants_pointer()
        {
            self.pointer_failed = self.pointer().is_none();
        }
    }

    fn button(&mut self, code: u16, down: bool) {
        if let Some(pointer) = self.pointer() {
            pointer.key(code, down);
        }
    }

    fn click(&mut self, code: u16, count: usize) {
        for _ in 0..count {
            self.button(code, true);
            self.button(code, false);
        }
    }

    fn tap(&mut self, code: u16, modifiers: &[u16]) {
        let Some(pointer) = self.pointer() else {
            return;
        };
        for modifier in modifiers {
            pointer.key(*modifier, true);
        }
        pointer.key(code, true);
        pointer.key(code, false);
        for modifier in modifiers.iter().rev() {
            pointer.key(*modifier, false);
        }
    }

    async fn paste(&mut self, state: &State, job: &Job, text: &str) {
        for chunk in chunks(text, crate::clipboard::LIMIT) {
            let Some(previous) = state.borrow_clipboard(chunk).await else {
                eprintln!("Could not paste typed text through the clipboard");
                return;
            };
            sleep(Duration::from_millis(50)).await;
            // Writing the clipboard takes time, so the permission may be gone by now.
            let allowed = state.input_allowed(&job.device, Some(job.serial), MOUSEPAD);
            if allowed {
                self.tap(KEY_V, &[29]);
                sleep(Duration::from_millis(150)).await;
            }
            state.return_clipboard(chunk, previous).await;
            if !allowed {
                return;
            }
        }
    }

    /// Types text on the active layout; characters it lacks go through the clipboard.
    async fn type_text(&mut self, state: &State, job: &Job, text: &str, held: &[u16]) {
        if self
            .layout
            .as_ref()
            .is_none_or(|(serial, _)| *serial != job.serial)
        {
            self.layout = Some((job.serial, Layout::current().await));
        }
        let mut pasted = String::new();
        let mut pastes = 0;
        for ch in text.chars().take(TEXT_LIMIT) {
            // Long text must stop as soon as the permission is gone.
            if !state.input_allowed(&job.device, Some(job.serial), MOUSEPAD) {
                return;
            }
            // Text that keeps switching to the clipboard goes through it in one piece.
            if pastes >= PASTE_LIMIT {
                pasted.push(ch);
                continue;
            }
            let Some((_, layout)) = self.layout.as_ref() else {
                return;
            };
            let strokes = layout.strokes(ch).or_else(|| {
                (!held.is_empty() && ch.is_ascii())
                    .then(|| layout.strokes(ch.to_ascii_lowercase()))
                    .flatten()
            });
            let Some(strokes) = strokes else {
                pasted.push(ch);
                continue;
            };
            if !pasted.is_empty() {
                self.paste(state, job, &pasted).await;
                pasted.clear();
                pastes += 1;
            }
            for (code, modifiers) in strokes {
                let mut all = held.to_vec();
                all.extend(modifiers.iter().filter(|key| !held.contains(key)));
                self.tap(code, &all);
            }
        }
        if !pasted.is_empty() {
            self.paste(state, job, &pasted).await;
        }
    }

    async fn mousepad(&mut self, state: &State, job: &Job) {
        let body = &job.body;
        let flag = |key: &str| body.get(key).and_then(Value::as_bool).unwrap_or(false);
        let motion = |key: &str| {
            body.get(key)
                .and_then(Value::as_f64)
                .unwrap_or_default()
                .clamp(-MOTION_LIMIT, MOTION_LIMIT)
        };
        let (dx, dy) = (motion("dx"), motion("dy"));
        let text = body.get("key").and_then(Value::as_str).unwrap_or_default();
        let special = body
            .get("specialKey")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        if flag("singleclick") {
            self.click(LEFT, 1);
        } else if flag("doubleclick") {
            self.click(LEFT, 2);
        } else if flag("middleclick") {
            self.click(MIDDLE, 1);
        } else if flag("rightclick") {
            self.click(RIGHT, 1);
        } else if flag("singlehold") {
            self.button(LEFT, true);
            self.held = Some((job.device.clone(), job.serial));
        } else if flag("singlerelease") {
            self.button(LEFT, false);
            self.held = None;
        } else if flag("scroll") {
            if let Some(pointer) = self.pointer() {
                pointer.scroll(dx, dy);
            }
        } else if !text.is_empty() || special != 0 {
            let held: Vec<u16> = MODIFIERS
                .iter()
                .filter(|(name, _)| flag(name))
                .map(|(_, code)| *code)
                .collect();
            if special == 0 {
                self.type_text(state, job, text, &held).await;
            } else if let Some(code) = special_key(special) {
                self.tap(code, &held);
            }
            if flag("sendAck") {
                let mut echo = json!({"isAck": true});
                for key in ["key", "specialKey", "shift", "ctrl", "alt", "super"] {
                    if let Some(value) = body.get(key) {
                        echo[key] = value.clone();
                    }
                }
                state.send_input_echo(&job.device, job.serial, echo);
            }
        } else if dx != 0.0 || dy != 0.0 {
            let x = self.remainder.0 + dx;
            let y = self.remainder.1 + dy;
            self.remainder = (x.fract(), y.fract());
            if let Some(pointer) = self.pointer() {
                pointer.motion(x.trunc() as i32, y.trunc() as i32);
            }
        }
    }

    fn pen(&mut self, state: &State, job: &Job) {
        let number = |key: &str| job.body.get(key).and_then(Value::as_i64);
        if job.kind == PEN_SESSION {
            match job.body.get("action").and_then(Value::as_str) {
                Some("start") => {
                    self.tablets.remove(&job.device);
                    let size = |key: &str| {
                        number(key)
                            .and_then(|value| i32::try_from(value).ok())
                            .filter(|value| (1..=100_000).contains(value))
                    };
                    if let (Some(width), Some(height), Some(x), Some(y)) = (
                        size("width"),
                        size("height"),
                        size("resolutionX"),
                        size("resolutionY"),
                    ) {
                        match Device::open(Kind::Tablet {
                            width,
                            height,
                            resolution: (x, y),
                        }) {
                            Ok(tablet) => {
                                self.tablets
                                    .insert(job.device.clone(), (job.serial, tablet));
                            }
                            Err(error) => {
                                eprintln!("Could not create a virtual drawing tablet: {error:#}");
                                crate::desktop::notify(
                                    "Drawing tablet".to_owned(),
                                    "Could not create a virtual drawing tablet".to_owned(),
                                    "dialog-error",
                                );
                            }
                        }
                    }
                }
                Some("end") => {
                    self.tablets.remove(&job.device);
                }
                _ => return,
            }
            state.set_tablet_active(
                &job.device,
                job.serial,
                self.tablets.contains_key(&job.device),
            );
        } else if let Some((_, tablet)) = self.tablets.get_mut(&job.device) {
            tablet.pen(&job.body);
        }
    }

    async fn present(&mut self, job: &Job) {
        let stop = job.body.get("stop").and_then(Value::as_bool) == Some(true);
        let running = self
            .overlays
            .get_mut(&job.device)
            .is_some_and(|overlay| matches!(overlay.child.try_wait(), Ok(None)));
        if !running {
            self.overlays.remove(&job.device);
            if stop {
                return;
            }
            match start_overlay() {
                Ok(overlay) => {
                    self.overlays.insert(job.device.clone(), overlay);
                }
                Err(error) => {
                    eprintln!("Could not show the presentation pointer: {error}");
                    return;
                }
            }
        }
        let Some(overlay) = self.overlays.get_mut(&job.device) else {
            return;
        };
        overlay.until = Instant::now() + OVERLAY_IDLE;
        let delta = |key: &str| {
            job.body
                .get(key)
                .and_then(Value::as_f64)
                .unwrap_or_default()
        };
        let message = if stop {
            json!({"stop": true})
        } else {
            json!({"dx": delta("dx"), "dy": delta("dy")})
        };
        let line = format!("{message}\n");
        let written = timeout(OVERLAY_WRITE, overlay.input.write_all(line.as_bytes())).await;
        if !matches!(written, Ok(Ok(()))) {
            self.overlays.remove(&job.device);
        }
    }

    /// Releases whatever belongs to devices that left or lost the permission.
    fn revoke(&mut self, state: &State) {
        if self
            .held
            .as_ref()
            .is_some_and(|(id, serial)| !state.input_allowed(id, Some(*serial), MOUSEPAD))
        {
            self.button(LEFT, false);
            self.held = None;
        }
        let tablets = &mut self.tablets;
        tablets.retain(|id, (serial, _)| state.input_allowed(id, Some(*serial), DIGITIZER));
        self.overlays
            .retain(|id, _| state.input_allowed(id, None, PRESENTER));
    }

    fn close_idle_overlays(&mut self) {
        let now = Instant::now();
        self.overlays.retain(|_, overlay| overlay.until > now);
    }
}

/// Closing the overlay's input makes it quit.
fn start_overlay() -> std::io::Result<Overlay> {
    let mut child = Command::new(crate::tray::client_program())
        .arg("--presenter")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let input = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("overlay input unavailable"))?;
    Ok(Overlay {
        child,
        input,
        until: Instant::now() + OVERLAY_IDLE,
    })
}

pub async fn run(state: &Arc<State>, mut jobs: mpsc::Receiver<Job>) {
    let mut desktop = Desktop::default();
    let mut changed = state.subscribe();
    loop {
        let idle = desktop.overlays.values().map(|overlay| overlay.until).min();
        tokio::select! {
            biased;
            _ = changed.changed() => {
                desktop.revoke(state);
                desktop.prepare(state);
            }
            job = jobs.recv() => {
                let Some(job) = job else { return };
                if !state.input_allowed(&job.device, Some(job.serial), job.plugin) {
                    continue;
                }
                match job.plugin {
                    MOUSEPAD => desktop.mousepad(state, &job).await,
                    DIGITIZER => desktop.pen(state, &job),
                    _ => desktop.present(&job).await,
                }
            }
            _ = sleep_until(idle.unwrap_or_else(Instant::now)), if idle.is_some() => {
                desktop.close_idle_overlays();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_keys_map_to_evdev_codes() {
        assert_eq!(special_key(1), Some(14));
        assert_eq!(special_key(12), Some(28));
        assert_eq!(special_key(21), Some(59));
        assert_eq!(special_key(32), Some(88));
        assert_eq!(special_key(0), None);
        assert_eq!(special_key(33), None);
    }

    #[test]
    fn chunks_respect_the_limit_and_character_boundaries() {
        let pieces: Vec<_> = chunks("abécd", 3).collect();
        assert_eq!(pieces, ["ab", "éc", "d"]);
        assert_eq!(chunks("", 3).count(), 0);
    }
}
