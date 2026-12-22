use super::{Link, Links, Peer, State};
use crate::{
    config::{Trusted, expand_home},
    forward::{self, Notice, PACKET, PLUGIN},
    share::{accept_payload, payload_listener},
    wire::{Packet, PayloadTransferInfo},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::Read,
    net::Ipv4Addr,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::Semaphore, time::timeout};

const ICON_LIMIT: u64 = 2 * 1024 * 1024;
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
static ICONS: Semaphore = Semaphore::const_new(4);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> String {
    format!("cc{}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

fn read_icon(path: &str) -> Option<Vec<u8>> {
    let path = expand_home(path.strip_prefix("file://").unwrap_or(path));
    let png = Path::new(&path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("png"));
    if !path.is_absolute() || !png {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut data = Vec::new();
    file.take(ICON_LIMIT + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= ICON_LIMIT && data.starts_with(PNG_MAGIC)).then_some(data)
}

struct IconTarget {
    id: String,
    serial: u64,
    address: Ipv4Addr,
    local_address: Ipv4Addr,
    certificate: Vec<u8>,
    body: Value,
}

impl Peer {
    pub(super) fn supports_forwarding(&self) -> bool {
        self.accepts(PACKET)
    }
}

impl Links {
    pub(super) fn forward_link(&self, id: &str, serial: Option<u64>) -> Option<(&Link, &Trusted)> {
        let trusted = self
            .trust
            .get(id)
            .filter(|entry| entry.enabled(PLUGIN) && !self.blocked.contains(id))?;
        let link = self.active.get(id).filter(|link| {
            serial.is_none_or(|serial| link.serial == serial) && link.peer.supports_forwarding()
        })?;
        Some((link, trusted))
    }
}

impl State {
    pub fn wants_desktop_notifications(&self) -> bool {
        let links = self.links.lock().unwrap();
        links
            .active
            .keys()
            .any(|id| links.forward_link(id, None).is_some())
    }

    pub fn forward_notification(self: &Arc<Self>, notice: &Notice) {
        let replaced = (notice.replaces != 0).then(|| notice.replaces.to_string());
        let id = replaced.clone().unwrap_or_else(next_id);
        let mut with_icon = Vec::new();
        let links = self.links.lock().unwrap();
        for device in links.active.keys() {
            let Some((link, trusted)) = links.forward_link(device, None) else {
                continue;
            };
            let Some((title, text)) = trusted.forward.select(notice) else {
                continue;
            };
            let app = if notice.app.is_empty() {
                "Notification"
            } else {
                &notice.app
            };
            let mut body = json!({"id": id, "appName": app, "title": title, "ticker": title,
                "isClearable": true, "silent": false});
            if !text.is_empty() {
                body["ticker"] = json!(format!("{title}: {text}"));
                body["text"] = json!(text);
            }
            if trusted.forward.sync_icons && replaced.is_none() {
                with_icon.push(IconTarget {
                    id: device.clone(),
                    serial: link.serial,
                    address: link.peer.address,
                    local_address: link.peer.local_address,
                    certificate: trusted.certificate.clone(),
                    body,
                });
            } else {
                link.queue(Packet::new(PACKET, body));
            }
        }
        drop(links);
        let source = notice.image_path.as_ref().unwrap_or(&notice.icon);
        for target in with_icon {
            let state = Arc::clone(self);
            let source = source.clone();
            tokio::spawn(async move {
                if let Err(error) = state.send_with_icon(target, source).await {
                    eprintln!("Could not forward a notification: {error:#}");
                }
            });
        }
    }

    async fn send_with_icon(&self, target: IconTarget, source: String) -> Result<()> {
        let permit = ICONS.try_acquire();
        let icon = match permit {
            Ok(_) => tokio::task::spawn_blocking(move || read_icon(&source)).await?,
            Err(_) => None,
        };
        let mut packet = Packet::new(PACKET, target.body);
        let Some(icon) = icon else {
            return self.send_on(&target.id, Some(target.serial), packet).await;
        };
        let listener = payload_listener(target.local_address).await?;
        packet.payload_size = Some(icon.len() as i64);
        packet.payload_transfer_info = Some(PayloadTransferInfo {
            port: listener.local_addr()?.port(),
        });
        self.send_on(&target.id, Some(target.serial), packet)
            .await?;
        let mut tls = accept_payload(
            self,
            &target.id,
            target.address,
            &target.certificate,
            listener,
        )
        .await?;
        ensure!(
            self.links
                .lock()
                .unwrap()
                .forward_link(&target.id, Some(target.serial))
                .is_some(),
            "notification forwarding was disabled"
        );
        timeout(Duration::from_secs(10), tls.write_all(&icon))
            .await
            .context("notification icon transfer timed out")??;
        let _ = timeout(Duration::from_secs(5), tls.shutdown()).await;
        Ok(())
    }

    pub fn test_notification(&self, id: &str) -> Result<bool> {
        let title = "Test notification";
        let body = json!({"id": next_id(), "appName": "Caelestia Connect", "title": title, "ticker": title,
            "text": "Notifications from this computer will appear here", "isClearable": true, "silent": false});
        let links = self.links.lock().unwrap();
        let (link, _) = links
            .forward_link(id, None)
            .context("sending notifications is unavailable for this device")?;
        ensure!(
            link.queue(Packet::new(forward::PACKET, body)),
            "device is busy or disconnected"
        );
        Ok(true)
    }
}
