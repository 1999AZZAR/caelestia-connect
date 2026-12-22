use crate::state::State;
use dbus::{Path as ObjectPath, arg::Variant, blocking::Connection};
use std::{env, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{MissedTickBehavior, interval, sleep, timeout},
};

const LOGIND: &str = "org.freedesktop.login1";
const DEADLINE: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_secs(2);
const SETTLE: Duration = Duration::from_millis(600);

fn locked_hint() -> Option<bool> {
    let system = Connection::new_system().ok()?;
    let session = env::var("XDG_SESSION_ID")
        .ok()
        .and_then(|id| {
            let manager = system.with_proxy(LOGIND, "/org/freedesktop/login1", DEADLINE);
            manager
                .method_call::<(ObjectPath<'static>,), _, _, _>(
                    "org.freedesktop.login1.Manager",
                    "GetSession",
                    (id,),
                )
                .ok()
        })
        .map(|(path,)| path)
        .unwrap_or_else(|| "/org/freedesktop/login1/session/auto".into());
    let (Variant(locked),): (Variant<bool>,) = system
        .with_proxy(LOGIND, session, DEADLINE)
        .method_call(
            "org.freedesktop.DBus.Properties",
            "Get",
            ("org.freedesktop.login1.Session", "LockedHint"),
        )
        .ok()?;
    Some(locked)
}

/// Runs a fixed desktop command and returns its bounded output when it succeeds.
async fn run_tool(program: &str, args: &[&str]) -> Option<String> {
    timeout(DEADLINE, async {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut output = String::new();
        child
            .stdout
            .take()?
            .take(256)
            .read_to_string(&mut output)
            .await
            .ok()?;
        child.wait().await.ok()?.success().then_some(output)
    })
    .await
    .ok()?
}

async fn shell(operation: &str) -> Option<String> {
    run_tool("qs", &["-c", "caelestia", "ipc", "call", "lock", operation]).await
}

async fn refresh(state: &State) {
    if state.lock_reported_by_shell() {
        return;
    }
    let locked = match shell("isLocked").await.as_deref().map(str::trim) {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => tokio::task::spawn_blocking(locked_hint)
            .await
            .ok()
            .flatten(),
    };
    if let Some(locked) = locked {
        state.set_local_lock(locked);
    }
}

pub async fn lock(state: &State) -> bool {
    let locked =
        run_tool("loginctl", &["lock-session"]).await.is_some() || shell("lock").await.is_some();
    sleep(SETTLE).await;
    refresh(state).await;
    locked
}

pub async fn unlock(state: &State) {
    run_tool("loginctl", &["unlock-session"]).await;
    shell("unlock").await;
    sleep(SETTLE).await;
    refresh(state).await;
}

/// Follows the session lock state while a connected device is interested in it.
pub async fn run(state: &Arc<State>) {
    let mut ticks = interval(POLL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if state.wants_lock_state() {
            refresh(state).await;
        }
    }
}
