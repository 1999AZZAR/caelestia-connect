//! Mirrors this computer's desktop notifications to paired devices.

use crate::state::State;
use anyhow::{Context, Result};
use dbus::{
    Message,
    arg::{PropMap, RefArg},
    blocking::Connection,
    channel::MatchingReceiver,
    message::MatchRule,
};
use serde_json::Value;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinHandle, time::sleep};

pub const PLUGIN: &str = "sendnotifications";
pub const PACKET: &str = "kdeconnect.notification";
pub const REQUEST: &str = "kdeconnect.notification.request";
const OWN_APP: &str = "Caelestia Connect";
const OWN_HINT: &str = "x-kdeconnect-source-device";
const DEADLINE: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(10);
const TITLE_LIMIT: usize = 500;
const BODY_LIMIT: usize = 4096;

#[derive(Clone)]
pub struct Settings {
    persistent_only: bool,
    include_body: bool,
    pub sync_icons: bool,
    min_urgency: u8,
    blocked_apps: String,
}

impl Settings {
    pub fn read(saved: Option<&Value>) -> Self {
        let mut settings = Self {
            persistent_only: false,
            include_body: true,
            sync_icons: true,
            min_urgency: 0,
            blocked_apps: String::new(),
        };
        if let Some(saved) = saved.and_then(Value::as_object) {
            for (key, value) in saved {
                if validate(key, value).is_ok() {
                    settings.set(key, value);
                }
            }
        }
        settings
    }

    pub fn set(&mut self, key: &str, value: &Value) {
        match key {
            "persistentOnly" => self.persistent_only = value.as_bool().unwrap_or_default(),
            "includeBody" => self.include_body = value.as_bool().unwrap_or(true),
            "syncIcons" => self.sync_icons = value.as_bool().unwrap_or(true),
            "minUrgency" => self.min_urgency = value.as_u64().unwrap_or_default() as u8,
            "blockedApps" => value
                .as_str()
                .unwrap_or_default()
                .clone_into(&mut self.blocked_apps),
            _ => (),
        }
    }

    pub fn values(&self) -> Value {
        serde_json::json!({"persistentOnly": self.persistent_only, "includeBody": self.include_body,
            "syncIcons": self.sync_icons, "minUrgency": self.min_urgency, "blockedApps": self.blocked_apps})
    }

    /// Title and body to forward, or None when the notification is filtered out.
    pub fn select(&self, notice: &Notice) -> Option<(String, String)> {
        let filtered = notice.own
            || notice.summary.is_empty()
            || self.persistent_only && notice.timeout != 0
            || notice
                .urgency
                .is_some_and(|urgency| urgency < self.min_urgency)
            || self.blocked_apps.lines().any(|app| {
                !app.trim().is_empty() && app.trim().to_lowercase() == notice.app.to_lowercase()
            });
        (!filtered).then(|| {
            let body = if self.include_body {
                plain_text(&notice.body)
            } else {
                String::new()
            };
            (notice.summary.chars().take(TITLE_LIMIT).collect(), body)
        })
    }
}

pub fn validate(key: &str, value: &Value) -> Result<()> {
    let valid = match key {
        "persistentOnly" | "includeBody" | "syncIcons" => value.is_boolean(),
        "minUrgency" => value.as_u64().is_some_and(|urgency| urgency <= 2),
        "blockedApps" => value.as_str().is_some_and(|apps| apps.len() <= BODY_LIMIT),
        _ => anyhow::bail!("unknown feature setting"),
    };
    anyhow::ensure!(valid, "invalid notification setting");
    Ok(())
}

fn plain_text(markup: &str) -> String {
    let mut text = String::new();
    let mut rest = markup;
    while let Some(start) = rest.find('<') {
        let Some(length) = rest[start + 1..].find('>').filter(|length| *length > 0) else {
            break;
        };
        text.push_str(&rest[..start]);
        rest = &rest[start + length + 2..];
    }
    text.push_str(rest);
    text.chars().take(BODY_LIMIT).collect()
}

pub struct Notice {
    pub app: String,
    pub replaces: u32,
    pub icon: String,
    summary: String,
    body: String,
    urgency: Option<u8>,
    pub image_path: Option<String>,
    timeout: i32,
    own: bool,
}

fn parse(message: &Message) -> Option<Notice> {
    if message.interface().as_deref() != Some("org.freedesktop.Notifications")
        || message.member().as_deref() != Some("Notify")
    {
        return None;
    }
    let mut args = message.iter_init();
    let app: String = args.read().ok()?;
    let replaces: u32 = args.read().ok()?;
    let icon: String = args.read().ok()?;
    let summary: String = args.read().ok()?;
    let body: String = args.read().ok()?;
    let _actions: Vec<String> = args.read().ok()?;
    let hints: PropMap = args.read().ok()?;
    let timeout: i32 = args.read().ok()?;
    let text = |key: &str| hints.get(key).and_then(|hint| hint.0.as_str());
    Some(Notice {
        own: app == OWN_APP || hints.contains_key(OWN_HINT),
        urgency: hints
            .get("urgency")
            .and_then(|hint| hint.0.as_u64().or_else(|| hint.0.as_i64()?.try_into().ok()))
            .and_then(|urgency| urgency.try_into().ok()),
        image_path: text("image-path")
            .or_else(|| text("image_path"))
            .map(str::to_owned),
        app,
        replaces,
        icon,
        summary,
        body,
        timeout,
    })
}

fn watch(notices: mpsc::Sender<Notice>, stop: &AtomicBool) -> Result<()> {
    let bus = Connection::new_session().context("connect to the session D-Bus")?;
    let (): () = bus
        .with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", DEADLINE)
        .method_call(
            "org.freedesktop.DBus.Monitoring",
            "BecomeMonitor",
            (
                vec![
                    "type='method_call',interface='org.freedesktop.Notifications',member='Notify'",
                ],
                0_u32,
            ),
        )
        .context("monitor desktop notifications")?;
    bus.start_receive(
        MatchRule::new(),
        Box::new(move |message, _| {
            if let Some(notice) = parse(&message) {
                let _ = notices.try_send(notice);
            }
            true
        }),
    );
    while !stop.load(Ordering::Relaxed) {
        bus.process(Duration::from_millis(200))?;
    }
    Ok(())
}

struct Monitor {
    stop: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Monitor {
    fn start(notices: mpsc::Sender<Notice>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let task = tokio::task::spawn_blocking(move || {
            if let Err(error) = watch(notices, &stopped) {
                eprintln!("Could not forward desktop notifications: {error:#}");
            }
        });
        Self { stop, task }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The session bus is only monitored while a connected device has the feature enabled.
pub async fn run(state: &Arc<State>) {
    let mut changed = state.subscribe();
    let (notices, mut received) = mpsc::channel(32);
    let mut monitor = None::<Monitor>;
    loop {
        if !state.wants_desktop_notifications() {
            monitor = None;
        } else if monitor
            .as_ref()
            .is_none_or(|monitor| monitor.task.is_finished())
        {
            monitor = Some(Monitor::start(notices.clone()));
        }
        tokio::select! {
            _ = changed.changed() => (),
            Some(notice) = received.recv() => {
                if monitor.is_some() {
                    state.forward_notification(&notice);
                }
            }
            _ = sleep(RETRY), if monitor.is_some() => (),
        }
    }
}
