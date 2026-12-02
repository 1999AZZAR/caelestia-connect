use crate::{audio, config::expand_home, desktop, state::State};
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    process::Command,
    sync::watch,
    time::{Instant, sleep, sleep_until},
};

pub const PLUGIN: &str = "findthisdevice";
const DURATION: Duration = Duration::from_secs(60);
const GAP: Duration = Duration::from_millis(200);
const SOUND_DIRS: [&str; 2] = [
    "/usr/share/sounds/freedesktop/stereo",
    "/usr/share/sounds/ocean/stereo",
];
const SOUND_NAMES: [&str; 3] = [
    "phone-incoming-call.oga",
    "alarm-clock-elapsed.oga",
    "bell.oga",
];
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

pub struct Ring {
    pub token: u64,
    stop: watch::Sender<bool>,
}

impl Ring {
    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

fn which(name: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn sound(custom: &str) -> Option<PathBuf> {
    if !custom.is_empty() {
        let path = expand_home(custom);
        if path.is_file() {
            return Some(path);
        }
    }
    SOUND_DIRS.iter().find_map(|dir| {
        SOUND_NAMES
            .iter()
            .map(|name| Path::new(dir).join(name))
            .find(|path| path.is_file())
    })
}

fn player() -> Option<(PathBuf, bool)> {
    if let Some(path) = which("pw-play") {
        return Some((path, false));
    }
    if let Some(path) = which("paplay") {
        return Some((path, false));
    }
    which("canberra-gtk-play").map(|path| (path, true))
}

pub fn start(state: &Arc<State>, id: String, serial: u64, name: String, custom: &str) -> Ring {
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    let (stop, stopped) = watch::channel(false);
    let sound = sound(custom);
    let state = Arc::clone(state);
    let owned = stop.clone();
    tokio::spawn(async move {
        ring(&name, sound, &owned, stopped).await;
        state.ring_finished(&id, serial, token);
    });
    Ring { token, stop }
}

async fn ring(
    name: &str,
    sound: Option<PathBuf>,
    stop: &watch::Sender<bool>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut muted = Vec::new();
    if let Ok(sinks) = audio::read_sinks().await {
        for sink in sinks.values().filter(|sink| sink.muted) {
            if audio::set_mute(&sink.name, false).await {
                muted.push(sink.name.clone());
            }
        }
    }
    desktop::notify_action(
        format!("{name} is looking for this computer"),
        "Click to stop ringing".to_owned(),
        "audio-volume-high",
        "Stop",
        stop.clone(),
        stopped.clone(),
    );
    let deadline = Instant::now() + DURATION;
    while !*stopped.borrow() && Instant::now() < deadline {
        if let (Some((program, canberra)), Some(sound)) = (player(), sound.as_deref()) {
            let mut command = Command::new(program);
            if canberra {
                command.arg("-f");
            }
            command
                .arg(sound)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if let Ok(mut child) = command.spawn() {
                tokio::select! {
                    _ = stopped.changed() => break,
                    _ = child.wait() => (),
                    _ = sleep_until(deadline) => break,
                }
            }
        }
        tokio::select! {
            _ = stopped.changed() => break,
            _ = sleep(GAP) => (),
        }
    }
    let _ = stop.send(true);
    for name in muted {
        audio::set_mute(&name, true).await;
    }
}
