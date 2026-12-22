//! Virtual uinput devices. `CAELESTIA_CONNECT_INPUT_LOG` records events instead, for tests.

use anyhow::{Context, Result};
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, InputEvent, InputId, KeyCode, PropType,
    RelativeAxisCode, UinputAbsSetup, uinput::VirtualDevice,
};
use serde_json::Value;
use std::{env, ffi::CStr, fs::OpenOptions, io::Write, path::PathBuf};

const SINK: &str = "CAELESTIA_CONNECT_INPUT_LOG";
const UINPUT: &CStr = c"/dev/uinput";
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_PRESSURE: u16 = 24;
const TOOL_PEN: u16 = 0x140;
const TOOL_RUBBER: u16 = 0x141;
const TOUCH: u16 = 0x14a;
/// Key codes the virtual keyboard registers end below this.
pub const KEY_LIMIT: u16 = 249;
const PRESSURE_MAX: i32 = 1023;
const VENDOR: u16 = 0x1716;

#[derive(Clone, Copy)]
pub enum Kind {
    Pointer,
    Tablet {
        width: i32,
        height: i32,
        resolution: (i32, i32),
    },
}

/// Why virtual input cannot be used, or None when it can.
pub fn unavailable_reason() -> Option<&'static str> {
    // SAFETY: the path is a valid NUL-terminated string.
    let writable = unsafe { libc::access(UINPUT.as_ptr(), libc::W_OK) } == 0;
    (env::var_os(SINK).is_none() && !writable).then_some("Cannot open /dev/uinput")
}

enum Sink {
    Uinput(VirtualDevice),
    Log(PathBuf, &'static str),
}

pub struct Device(Sink);

fn create(kind: Kind) -> Result<VirtualDevice> {
    let builder = VirtualDevice::builder()?;
    let device = match kind {
        Kind::Pointer => {
            let keys: AttributeSet<KeyCode> = (1..KEY_LIMIT)
                .chain(0x110..=0x114)
                .map(KeyCode::new)
                .collect();
            let axes: AttributeSet<RelativeAxisCode> = [
                REL_X,
                REL_Y,
                REL_HWHEEL,
                REL_WHEEL,
                REL_WHEEL_HI_RES,
                REL_HWHEEL_HI_RES,
            ]
            .into_iter()
            .map(RelativeAxisCode)
            .collect();
            builder
                .name("Caelestia Connect virtual input")
                .input_id(InputId::new(BusType::BUS_USB, VENDOR, 1, 1))
                .with_keys(&keys)?
                .with_relative_axes(&axes)?
                .build()?
        }
        Kind::Tablet {
            width,
            height,
            resolution,
        } => {
            let keys: AttributeSet<KeyCode> = [TOOL_PEN, TOOL_RUBBER, TOUCH]
                .into_iter()
                .map(KeyCode::new)
                .collect();
            let properties: AttributeSet<PropType> =
                [PropType::DIRECT, PropType::POINTER].into_iter().collect();
            let axis = |code, maximum, resolution| {
                UinputAbsSetup::new(
                    AbsoluteAxisCode(code),
                    AbsInfo::new(0, 0, maximum, 0, 0, resolution),
                )
            };
            builder
                .name("Caelestia Connect drawing tablet")
                .input_id(InputId::new(BusType::BUS_USB, VENDOR, 2, 1))
                .with_keys(&keys)?
                .with_properties(&properties)?
                .with_absolute_axis(&axis(ABS_X, width - 1, resolution.0))?
                .with_absolute_axis(&axis(ABS_Y, height - 1, resolution.1))?
                .with_absolute_axis(&axis(ABS_PRESSURE, PRESSURE_MAX, 0))?
                .build()?
        }
    };
    Ok(device)
}

impl Device {
    pub fn open(kind: Kind) -> Result<Self> {
        if let Some(path) = env::var_os(SINK) {
            let label = match kind {
                Kind::Pointer => "pointer",
                Kind::Tablet { .. } => "tablet",
            };
            return Ok(Self(Sink::Log(path.into(), label)));
        }
        Ok(Self(Sink::Uinput(
            create(kind).context("cannot open /dev/uinput")?,
        )))
    }

    /// Writes one report; the kernel receives the closing SYN with it.
    fn emit(&mut self, events: &[(u16, u16, i32)]) {
        if events.is_empty() {
            return;
        }
        let result = match &mut self.0 {
            Sink::Uinput(device) => {
                let events: Vec<_> = events
                    .iter()
                    .map(|&(kind, code, value)| InputEvent::new(kind, code, value))
                    .collect();
                device.emit(&events)
            }
            Sink::Log(path, label) => OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| {
                    let report: String = events
                        .iter()
                        .map(|(kind, code, value)| format!("{label} {kind} {code} {value}\n"))
                        .collect();
                    file.write_all(report.as_bytes())
                }),
        };
        if let Err(error) = result {
            eprintln!("Could not send virtual input: {error}");
        }
    }

    pub fn key(&mut self, code: u16, down: bool) {
        self.emit(&[(EV_KEY, code, i32::from(down))]);
    }

    pub fn motion(&mut self, x: i32, y: i32) {
        let events: Vec<_> = [(REL_X, x), (REL_Y, y)]
            .into_iter()
            .filter(|(_, value)| *value != 0)
            .map(|(code, value)| (EV_REL, code, value))
            .collect();
        self.emit(&events);
    }

    pub fn scroll(&mut self, dx: f64, dy: f64) {
        let mut events = Vec::new();
        for (distance, wheel, fine) in [
            (dy, REL_WHEEL, REL_WHEEL_HI_RES),
            (dx, REL_HWHEEL, REL_HWHEEL_HI_RES),
        ] {
            if distance != 0.0 {
                let step = if distance > 0.0 { 1 } else { -1 };
                events.push((EV_REL, wheel, step));
                events.push((EV_REL, fine, step * 120));
            }
        }
        self.emit(&events);
    }

    pub fn pen(&mut self, body: &Value) {
        let flag = |key: &str| body.get(key).and_then(Value::as_bool);
        let mut events = Vec::new();
        if flag("active") == Some(false) {
            events.extend([TOOL_PEN, TOOL_RUBBER, TOUCH].map(|code| (EV_KEY, code, 0)));
            events.extend([ABS_PRESSURE, ABS_X, ABS_Y].map(|code| (EV_ABS, code, 0)));
        } else {
            let touching = flag("touching");
            if let Some(touching) = touching {
                events.push((EV_KEY, TOUCH, i32::from(touching)));
                if !touching {
                    events.push((EV_ABS, ABS_PRESSURE, 0));
                }
            }
            if let Some(tool) = body.get("tool").and_then(Value::as_str) {
                events.push((EV_KEY, TOOL_PEN, i32::from(tool == "Pen")));
                events.push((EV_KEY, TOOL_RUBBER, i32::from(tool == "Rubber")));
            }
            for (key, code) in [("x", ABS_X), ("y", ABS_Y)] {
                if let Some(position) = body.get(key).and_then(Value::as_f64) {
                    events.push((EV_ABS, code, position as i32));
                }
            }
            if let Some(pressure) = body.get("pressure").and_then(Value::as_f64)
                && touching != Some(false)
            {
                let level = pressure.clamp(0.0, 1.0) * f64::from(PRESSURE_MAX);
                events.push((EV_ABS, ABS_PRESSURE, level as i32));
            }
        }
        self.emit(&events);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "creates real input devices; needs write access to /dev/uinput"]
    fn the_kernel_accepts_both_virtual_devices() {
        let pointer = create(Kind::Pointer).expect("pointer");
        let tablet = create(Kind::Tablet {
            width: 100,
            height: 50,
            resolution: (10, 10),
        })
        .expect("tablet");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let devices = std::fs::read_to_string("/proc/bus/input/devices").expect("device list");
        assert!(devices.contains("Caelestia Connect virtual input"));
        assert!(devices.contains("Caelestia Connect drawing tablet"));
        drop((pointer, tablet));
    }
}
