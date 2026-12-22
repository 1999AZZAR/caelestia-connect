//! Driving the paired device: its pointer and its keyboard.

use super::{Link, Links, Peer, State};
use crate::wire::Packet;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

pub const CONTROL: &str = "remotecontrol";
pub const KEYBOARD: &str = "remotekeyboard";
pub const REQUEST: &str = "kdeconnect.mousepad.request";
pub const ECHO: &str = "kdeconnect.mousepad.echo";
pub const KEYBOARD_STATE: &str = "kdeconnect.mousepad.keyboardstate";
const TEXT_LIMIT: usize = 4096;
const FLAGS: [&str; 11] = [
    "singleclick",
    "doubleclick",
    "middleclick",
    "rightclick",
    "singlehold",
    "singlerelease",
    "scroll",
    "shift",
    "ctrl",
    "alt",
    "super",
];

impl Peer {
    pub(super) fn supports_remote(&self, plugin: &str) -> bool {
        match plugin {
            CONTROL => self.accepts(REQUEST),
            KEYBOARD => self.accepts(REQUEST) || self.sends(KEYBOARD_STATE) || self.sends(ECHO),
            _ => false,
        }
    }
}

impl Links {
    pub(super) fn remote_link(&self, id: &str, plugin: &str) -> Option<&Link> {
        self.trust
            .get(id)
            .filter(|entry| entry.enabled(plugin) && !self.blocked.contains(id))?;
        self.active
            .get(id)
            .filter(|link| link.peer.supports_remote(plugin))
    }
}

/// Keeps only the pointer and key fields a remote client is allowed to set.
fn command_body(args: &Map<String, Value>) -> Map<String, Value> {
    args.iter()
        .filter(|(key, value)| match key.as_str() {
            "dx" | "dy" => value.is_number(),
            "key" => value.as_str().is_some_and(|key| key.len() <= TEXT_LIMIT),
            "specialKey" => value.is_u64(),
            "sendAck" => value.is_boolean(),
            key => FLAGS.contains(&key) && value.is_boolean(),
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn key_body(args: &Map<String, Value>) -> Result<Value> {
    let flag = |name: &str| args.get(name).and_then(Value::as_bool).unwrap_or(false);
    let key = args
        .get("key")
        .map(|key| key.as_str().context("expected text"))
        .transpose()?
        .unwrap_or_default();
    ensure!(key.len() <= TEXT_LIMIT, "text is too long");
    let special = args
        .get("special_key")
        .map(|key| key.as_u64().context("expected a key code"))
        .transpose()?
        .unwrap_or(0);
    Ok(
        json!({"key": key, "specialKey": special, "shift": flag("shift"), "ctrl": flag("ctrl"),
        "alt": flag("alt"), "super": flag("super"), "sendAck": false}),
    )
}

impl State {
    pub fn remote_input(
        &self,
        id: &str,
        plugin: &str,
        action: &str,
        args: Option<&Map<String, Value>>,
    ) -> Result<bool> {
        let empty = Map::new();
        let args = args.unwrap_or(&empty);
        let body = match (plugin, action) {
            (CONTROL, "move") => {
                let delta = |name: &str| {
                    args.get(name)
                        .and_then(Value::as_f64)
                        .context("expected a pointer distance")
                };
                json!({"dx": delta("dx")?, "dy": delta("dy")?})
            }
            (CONTROL, "command") => {
                let body = args
                    .get("body")
                    .and_then(Value::as_object)
                    .map(command_body)
                    .unwrap_or_default();
                if body.is_empty() {
                    return Ok(false);
                }
                Value::Object(body)
            }
            (KEYBOARD, "send_key") => key_body(args)?,
            (KEYBOARD, "send_text") => {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .context("missing text")?;
                ensure!(text.len() <= TEXT_LIMIT, "text is too long");
                if text.is_empty() {
                    return Ok(false);
                }
                json!({"key": text, "sendAck": false})
            }
            _ => bail!("unknown remote input action"),
        };
        let links = self.links.lock().unwrap();
        let link = links
            .remote_link(id, plugin)
            .context("remote input is unavailable for this device")?;
        ensure!(
            link.queue(Packet::new(REQUEST, body)),
            "device is busy or disconnected"
        );
        Ok(true)
    }

    pub fn receive_keyboard_state(&self, id: &str, serial: u64, packet: &Packet) {
        let Some(active) = packet.body.get("state").and_then(Value::as_bool) else {
            return;
        };
        let mut links = self.links.lock().unwrap();
        if links.remote_link(id, KEYBOARD).is_none() {
            return;
        }
        let Some(link) = links
            .active
            .get_mut(id)
            .filter(|link| link.serial == serial)
        else {
            return;
        };
        if std::mem::replace(&mut link.keyboard_active, active) != active {
            drop(links);
            self.changed();
        }
    }
}
