use super::{Link, Links, Peer, State};
use crate::{desktop, session, wire::Packet};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::sync::{Arc, atomic::Ordering};
use tokio::sync::Semaphore;

pub const PLUGIN: &str = "lockdevice";
pub const STATUS: &str = "kdeconnect.lock";
pub const REQUEST: &str = "kdeconnect.lock.request";
/// Requests run one at a time in arrival order; the second limit bounds how many may wait.
static SESSION_ACTIONS: Semaphore = Semaphore::const_new(1);
static SESSION_QUEUE: Semaphore = Semaphore::const_new(8);

impl Peer {
    pub(super) fn supports_lock(&self) -> bool {
        [STATUS, REQUEST]
            .iter()
            .any(|kind| self.accepts(kind) || self.sends(kind))
    }
}

impl Links {
    pub(super) fn lock_link(&self, id: &str, serial: Option<u64>) -> Option<&Link> {
        self.trust
            .get(id)
            .filter(|entry| entry.enabled(PLUGIN) && !self.blocked.contains(id))?;
        self.active.get(id).filter(|link| {
            serial.is_none_or(|serial| link.serial == serial) && link.peer.supports_lock()
        })
    }
}

impl State {
    pub(super) fn start_lock(&self, id: &str) {
        let links = self.links.lock().unwrap();
        if let Some(link) = links.lock_link(id, None) {
            link.queue(Packet::new(REQUEST, json!({"requestLocked": null})));
            link.queue(self.lock_status());
        }
    }

    fn lock_status(&self) -> Packet {
        Packet::new(
            STATUS,
            json!({"isLocked": self.local_locked.load(Ordering::Relaxed)}),
        )
    }

    pub fn wants_lock_state(&self) -> bool {
        let links = self.links.lock().unwrap();
        links
            .active
            .keys()
            .any(|id| links.lock_link(id, None).is_some())
    }

    pub fn lock_reported_by_shell(&self) -> bool {
        self.lock_from_shell.load(Ordering::Relaxed)
    }

    pub fn report_shell_lock(&self, locked: bool) {
        self.lock_from_shell.store(true, Ordering::Relaxed);
        self.set_local_lock(locked);
    }

    pub fn set_local_lock(&self, locked: bool) {
        if self.local_locked.swap(locked, Ordering::Relaxed) == locked {
            return;
        }
        let links = self.links.lock().unwrap();
        for id in links.active.keys() {
            if let Some(link) = links.lock_link(id, None) {
                link.queue(self.lock_status());
            }
        }
    }

    pub fn receive_lock(self: &Arc<Self>, id: &str, serial: u64, packet: &Packet) {
        let mut links = self.links.lock().unwrap();
        if links.lock_link(id, Some(serial)).is_none() {
            return;
        }
        let Some(link) = links.active.get_mut(id) else {
            return;
        };
        let flag = |key: &str| packet.body.get(key).and_then(Value::as_bool);
        if let Some(ok) = flag("lockResult") {
            desktop::notify(
                link.peer.name.clone(),
                if ok {
                    "Remote lock successful"
                } else {
                    "Remote lock failed"
                }
                .to_owned(),
                if ok {
                    "system-lock-screen"
                } else {
                    "dialog-error"
                },
            );
        }
        if packet.body.get("requestLocked").is_some() {
            link.queue(self.lock_status());
        }
        let changed = flag("isLocked")
            .is_some_and(|locked| std::mem::replace(&mut link.remote_locked, locked) != locked);
        drop(links);
        if changed {
            self.changed();
        }
        let Some(lock) = flag("setLocked") else {
            return;
        };
        let Ok(queued) = SESSION_QUEUE.try_acquire() else {
            return;
        };
        let state = Arc::clone(self);
        let id = id.to_owned();
        tokio::spawn(async move {
            let _queued = queued;
            let Ok(_turn) = SESSION_ACTIONS.acquire().await else {
                return;
            };
            // The permission may have been withdrawn while this request waited.
            if state
                .links
                .lock()
                .unwrap()
                .lock_link(&id, Some(serial))
                .is_none()
            {
                return;
            }
            let result = if lock {
                Some(session::lock(&state).await)
            } else {
                session::unlock(&state).await;
                None
            };
            let links = state.links.lock().unwrap();
            if let Some(link) = links.lock_link(&id, Some(serial)) {
                if let Some(ok) = result {
                    link.queue(Packet::new(STATUS, json!({"lockResult": ok})));
                }
                link.queue(state.lock_status());
            }
        });
    }

    pub fn set_remote_lock(&self, id: &str, args: Option<&Map<String, Value>>) -> Result<bool> {
        let locked = args
            .and_then(|args| args.get("locked"))
            .map(|value| value.as_bool().context("expected an on/off value"))
            .transpose()?
            .unwrap_or(true);
        let links = self.links.lock().unwrap();
        let link = links
            .lock_link(id, None)
            .context("locking is unavailable for this device")?;
        ensure!(
            link.queue(Packet::new(REQUEST, json!({"setLocked": locked}))),
            "device is busy or disconnected"
        );
        Ok(true)
    }
}
