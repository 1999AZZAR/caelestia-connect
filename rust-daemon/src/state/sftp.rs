use super::{Peer, State};
use crate::{
    sftp::{self, Offer, PLUGIN, REQUEST},
    wire::Packet,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct Host {
    pub address: Ipv4Addr,
    pub name: String,
    pub key: PathBuf,
}

impl Peer {
    pub(super) fn supports_sftp(&self) -> bool {
        self.accepts(REQUEST)
    }
}

impl State {
    pub fn runtime_directory(&self) -> &Path {
        &self.artwork_directory
    }

    /// Present while the device is connected and allowed to be browsed.
    pub fn sftp_host(&self, id: &str) -> Option<Host> {
        let links = self.links.lock().unwrap();
        links
            .trust
            .get(id)
            .filter(|entry| entry.enabled(PLUGIN) && !links.blocked.contains(id))?;
        let link = links
            .active
            .get(id)
            .filter(|link| link.peer.supports_sftp())?;
        Some(Host {
            address: link.peer.address,
            name: link.peer.name.clone(),
            key: self.config.private_key_path(),
        })
    }

    pub fn sftp_action(
        self: &Arc<Self>,
        id: &str,
        action: &str,
        args: Option<&Map<String, Value>>,
    ) -> Result<bool> {
        if action == "unmount" {
            self.sftp.stop(id);
            return Ok(true);
        }
        let browse = match action {
            "mount" => None,
            "browse" => Some(
                args.and_then(|args| args.get("path"))
                    .map(|path| path.as_str().context("expected a folder"))
                    .transpose()?
                    .unwrap_or_default()
                    .to_owned(),
            ),
            _ => bail!("unknown file browser action"),
        };
        ensure!(
            self.sftp_host(id).is_some(),
            "file browsing is unavailable for this device"
        );
        ensure!(sftp::available(), "sshfs is not installed");
        if self.sftp.start(self, id, browse) {
            let links = self.links.lock().unwrap();
            let link = links.active.get(id).context("device is disconnected")?;
            ensure!(
                link.queue(Packet::new(REQUEST, json!({"startBrowsing": true}))),
                "device is busy or disconnected"
            );
        }
        self.changed();
        Ok(true)
    }

    pub fn receive_sftp(&self, id: &str, serial: u64, packet: &Packet) {
        let allowed = self
            .links
            .lock()
            .unwrap()
            .active
            .get(id)
            .is_some_and(|link| link.serial == serial)
            && self.sftp_host(id).is_some();
        if !allowed {
            return;
        }
        if let Some(running) = packet.body.get("serverRunning").and_then(Value::as_bool) {
            if !running {
                self.sftp.stop(id);
            }
        } else if let Some(error) = packet.body.get("errorMessage").and_then(Value::as_str) {
            self.sftp.answer(id, Err(error.chars().take(256).collect()));
        } else if packet.body.get("user").is_some() {
            self.sftp.answer(
                id,
                Offer::parse(&packet.body).map_err(|error| error.to_string()),
            );
        }
    }
}
