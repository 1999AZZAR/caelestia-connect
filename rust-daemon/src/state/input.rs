use super::{Links, Peer, State};
use crate::{
    input::{self, DIGITIZER, Job, MOUSEPAD, PEN, PEN_SESSION, PRESENTATION, PRESENTER},
    state::remote,
    wire::Packet,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::sleep;

const BODY_LIMIT: usize = 32 * 1024;

impl Peer {
    pub(super) fn supports_input(&self, plugin: &str) -> bool {
        match plugin {
            MOUSEPAD => self.sends(remote::REQUEST),
            DIGITIZER => self.sends(PEN_SESSION) || self.sends(PEN),
            PRESENTER => self.sends(PRESENTATION),
            _ => false,
        }
    }
}

impl Links {
    fn input_permitted(&self, id: &str, serial: Option<u64>, plugin: &str) -> bool {
        !self.blocked.contains(id)
            && self
                .trust
                .get(id)
                .is_some_and(|entry| entry.enabled(plugin))
            && self.active.get(id).is_some_and(|link| {
                serial.is_none_or(|serial| link.serial == serial)
                    && link.peer.supports_input(plugin)
            })
    }
}

impl State {
    pub fn input_allowed(&self, id: &str, serial: Option<u64>, plugin: &str) -> bool {
        self.links
            .lock()
            .unwrap()
            .input_permitted(id, serial, plugin)
    }

    pub fn receive_input(&self, id: &str, serial: u64, packet: Packet) {
        let plugin = match packet.kind.as_str() {
            remote::REQUEST => MOUSEPAD,
            PEN | PEN_SESSION => DIGITIZER,
            PRESENTATION => PRESENTER,
            _ => return,
        };
        // Input packets are tiny; larger ones would only pile up in the queue.
        if self.input_allowed(id, Some(serial), plugin)
            && packet.body.to_string().len() <= BODY_LIMIT
        {
            let _ = self.input.try_send(Job {
                plugin,
                device: id.to_owned(),
                serial,
                kind: packet.kind,
                body: packet.body,
            });
        }
    }

    /// Tells a device whether this computer accepts its keyboard.
    pub(super) fn start_input(&self, id: &str) {
        let links = self.links.lock().unwrap();
        if links.input_permitted(id, None, MOUSEPAD)
            && let Some(link) = links.active.get(id)
        {
            link.queue(Packet::new(
                remote::KEYBOARD_STATE,
                json!({"state": input::unavailable_reason().is_none()}),
            ));
        }
    }

    pub fn send_input_echo(&self, id: &str, serial: u64, body: Value) {
        let links = self.links.lock().unwrap();
        if links.input_permitted(id, Some(serial), MOUSEPAD)
            && let Some(link) = links.active.get(id)
        {
            link.queue(Packet::new(remote::ECHO, body));
        }
    }

    pub fn set_tablet_active(&self, id: &str, serial: u64, active: bool) {
        let mut links = self.links.lock().unwrap();
        let Some(link) = links
            .active
            .get_mut(id)
            .filter(|link| link.serial == serial)
        else {
            return;
        };
        if std::mem::replace(&mut link.tablet_active, active) != active {
            drop(links);
            self.changed();
        }
    }

    /// Waits until the clipboard holds this exact text, so that a paste cannot insert older content.
    async fn put_on_clipboard(&self, text: &str) -> bool {
        if text.is_empty() {
            let Some(clipboard) = self.config.clipboard else {
                return false;
            };
            let _io = self.clipboard_io.lock().await;
            self.clipboard.lock().unwrap().text.clear();
            return clipboard.write("").await.is_ok();
        }
        self.copy_text_with_timestamp(text, None);
        for _ in 0..150 {
            {
                let sync = self.clipboard.lock().unwrap();
                if !sync.writing {
                    return sync.text == text;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// Puts text on the clipboard for a paste and returns what was there before.
    pub async fn borrow_clipboard(&self, text: &str) -> Option<(String, bool)> {
        let clipboard = self.config.clipboard?;
        // The sync state can lag behind, or be empty when nothing has watched the clipboard.
        let current = {
            let _io = self.clipboard_io.lock().await;
            clipboard.read().await.unwrap_or_default()
        };
        let password = {
            let sync = self.clipboard.lock().unwrap();
            sync.password && sync.text == current
        };
        let previous = (current, password);
        if self.put_on_clipboard(text).await {
            Some(previous)
        } else {
            None
        }
    }

    pub async fn return_clipboard(&self, borrowed: &str, (text, password): (String, bool)) {
        // Something copied in the meantime stays.
        if self.clipboard.lock().unwrap().text != borrowed {
            return;
        }
        self.put_on_clipboard(&text).await;
        self.clipboard.lock().unwrap().password = password;
    }

    /// Whether a connected device may currently use the pointer and keyboard.
    pub fn wants_pointer(&self) -> bool {
        let links = self.links.lock().unwrap();
        links
            .active
            .keys()
            .any(|id| links.input_permitted(id, None, MOUSEPAD))
    }
}
