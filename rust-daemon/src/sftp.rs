//! Browses a paired device's storage by mounting its SFTP server with sshfs.

use crate::state::State;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::{oneshot, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

pub const PLUGIN: &str = "sftp";
pub const INFO: &str = "kdeconnect.sftp";
pub const REQUEST: &str = "kdeconnect.sftp.request";
const MOUNT_TIMEOUT: Duration = Duration::from_secs(15);
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(3);
const MOUNT_CHECK: Duration = Duration::from_millis(250);
const MAX_DIRECTORIES: usize = 32;

pub fn available() -> bool {
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join("sshfs").is_file()))
}

/// The device's answer to a browse request, reduced to values that are safe to pass on.
pub struct Offer {
    user: String,
    port: u16,
    path: String,
    password: String,
    directories: Vec<(String, String)>,
}

/// A path announced by the device that cannot point outside the mount.
fn remote_path(path: &str) -> Option<&str> {
    let safe = path.starts_with('/')
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && !Path::new(path)
            .components()
            .any(|component| component == Component::ParentDir);
    safe.then_some(path)
}

impl Offer {
    pub fn parse(body: &Value) -> Result<Self> {
        let text = |key: &str| body.get(key).and_then(Value::as_str);
        let user = text("user").context("missing SFTP user")?;
        ensure!(
            (1..=64).contains(&user.len())
                && !user.starts_with('-')
                && user
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
            "invalid SFTP user"
        );
        let port = body
            .get("port")
            .and_then(|port| port.as_u64().or_else(|| port.as_str()?.parse().ok()))
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .context("invalid SFTP port")?;
        let password = text("password").unwrap_or_default();
        ensure!(
            password.len() <= 256 && !password.contains(['\n', '\r', '\0']),
            "invalid SFTP password"
        );
        let roots = body.get("multiPaths").and_then(Value::as_array);
        let path = if roots.is_some() {
            "/"
        } else {
            text("path")
                .and_then(remote_path)
                .context("invalid SFTP path")?
        };
        let names = body.get("pathNames").and_then(Value::as_array);
        let directories = roots
            .into_iter()
            .flatten()
            .zip(names.into_iter().flatten())
            .filter_map(|(path, name)| {
                Some((
                    remote_path(path.as_str()?)?.to_owned(),
                    name.as_str()?.chars().take(128).collect(),
                ))
            })
            .take(MAX_DIRECTORIES)
            .collect();
        Ok(Self {
            user: user.to_owned(),
            port,
            path: path.to_owned(),
            password: password.to_owned(),
            directories,
        })
    }
}

#[derive(Clone, Default)]
pub struct Status {
    pub mounting: bool,
    pub mounted: bool,
    pub directories: Vec<(String, String)>,
    pub error: String,
}

struct Session {
    status: Status,
    offer: Option<oneshot::Sender<Result<Offer, String>>>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub struct Manager(Mutex<BTreeMap<String, Session>>);

impl Manager {
    pub fn status(&self, id: &str) -> Status {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .map(|session| session.status.clone())
            .unwrap_or_default()
    }

    /// Starts a mount unless one is running. Returns whether the device has to be asked.
    pub fn start(&self, state: &Arc<State>, id: &str, browse: Option<String>) -> bool {
        let mut sessions = self.0.lock().unwrap();
        if let Some(session) = sessions.get(id)
            && !session.task.is_finished()
        {
            if session.status.mounted {
                open(&mount_point(state, id), browse.as_deref());
            }
            return false;
        }
        let (offer, answer) = oneshot::channel();
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(run_session(
            Arc::clone(state),
            id.to_owned(),
            answer,
            stopped,
            browse,
        ));
        sessions.insert(
            id.to_owned(),
            Session {
                status: Status {
                    mounting: true,
                    ..Status::default()
                },
                offer: Some(offer),
                stop,
                task,
            },
        );
        true
    }

    /// Delivers the device's answer to the session waiting for it.
    pub fn answer(&self, id: &str, offer: Result<Offer, String>) {
        let waiting = self
            .0
            .lock()
            .unwrap()
            .get_mut(id)
            .and_then(|session| session.offer.take());
        if let Some(waiting) = waiting {
            let _ = waiting.send(offer);
        }
    }

    pub fn stop(&self, id: &str) {
        if let Some(session) = self.0.lock().unwrap().get(id) {
            let _ = session.stop.send(true);
        }
    }

    fn set_status(&self, id: &str, status: Status) {
        if let Some(session) = self.0.lock().unwrap().get_mut(id) {
            session.status = status;
        }
    }

    /// Unmounts everything before the daemon exits.
    pub async fn shutdown(&self) {
        let tasks: Vec<_> = std::mem::take(&mut *self.0.lock().unwrap())
            .into_values()
            .map(|session| {
                let _ = session.stop.send(true);
                session.task
            })
            .collect();
        for task in tasks {
            let _ = timeout(UNMOUNT_TIMEOUT * 2, task).await;
        }
    }
}

pub fn mount_point(state: &State, id: &str) -> PathBuf {
    state.runtime_directory().join("mounts").join(id)
}

fn is_mounted(target: &Path) -> bool {
    let table =
        env::var_os("CAELESTIA_CONNECT_MOUNTS").unwrap_or_else(|| "/proc/self/mounts".into());
    let Some(target) = target.to_str() else {
        return false;
    };
    fs::read_to_string(table).is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            line.split(' ')
                .nth(1)
                .is_some_and(|path| path.replace("\\040", " ") == target)
        })
    })
}

/// Opens a directory of the mount in the file manager. Anything outside the mount is ignored.
fn open(mount: &Path, target: Option<&str>) {
    let Some(target) = target else {
        return;
    };
    let target = if target.is_empty() {
        mount
    } else {
        Path::new(target)
    };
    let inside = target.starts_with(mount)
        && !target
            .components()
            .any(|component| component == Component::ParentDir);
    if inside
        && let Ok(mut child) = Command::new("xdg-open")
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
}

async fn unmount(target: &Path) {
    for (program, flags) in [
        ("fusermount3", ["-u", "-z"].as_slice()),
        ("fusermount", ["-u", "-z"].as_slice()),
        ("umount", ["-l"].as_slice()),
    ] {
        if !is_mounted(target) {
            return;
        }
        let _ = timeout(
            UNMOUNT_TIMEOUT,
            Command::new(program)
                .args(flags)
                .arg(target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await;
    }
}

async fn launch(state: &State, id: &str, offer: &Offer, target: &Path) -> Result<Child> {
    let host = state
        .sftp_host(id)
        .context("the device is no longer available")?;
    unmount(target).await;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(target)?;
    fs::set_permissions(target, fs::Permissions::from_mode(0o700))?;
    let name: String = host
        .name
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, ',' | '\\'))
        .collect();
    // SAFETY: both calls only read the process credentials and cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut command = Command::new("sshfs");
    command
        .arg(format!("{}@{}:{}", offer.user, host.address, offer.path))
        .arg(target)
        .args(["-p", &offer.port.to_string(), "-s", "-f", "-F", "/dev/null"]);
    for option in [
        format!("IdentityFile={}", host.key.display()),
        "StrictHostKeyChecking=no".to_owned(),
        "UserKnownHostsFile=/dev/null".to_owned(),
        "HostKeyAlgorithms=+ssh-rsa".to_owned(),
        "PubkeyAcceptedKeyTypes=+ssh-rsa".to_owned(),
        format!("uid={uid}"),
        format!("gid={gid}"),
        "reconnect".to_owned(),
        "ServerAliveInterval=30".to_owned(),
        "password_stdin".to_owned(),
        format!("fsname={name}"),
    ] {
        command.args(["-o", &option]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("start sshfs")?;
    let mut input = child.stdin.take().context("sshfs input unavailable")?;
    input
        .write_all(format!("{}\n", offer.password).as_bytes())
        .await?;
    Ok(child)
}

/// Waits for the mount to appear, reporting what sshfs said when it gave up instead.
async fn wait_for_mount(child: &mut Child, target: &Path) -> Result<()> {
    let appeared = timeout(MOUNT_TIMEOUT, async {
        while !is_mounted(target) {
            if child.try_wait()?.is_some() {
                let mut error = String::new();
                if let Some(stderr) = child.stderr.take() {
                    stderr.take(512).read_to_string(&mut error).await?;
                }
                let error = error.trim();
                bail!(
                    "{}",
                    if error.is_empty() {
                        "Could not mount the device"
                    } else {
                        error
                    }
                );
            }
            sleep(MOUNT_CHECK).await;
        }
        Ok(())
    })
    .await;
    appeared.context("Could not mount the device")?
}

async fn session(
    state: &State,
    id: &str,
    answer: oneshot::Receiver<Result<Offer, String>>,
    target: &Path,
    browse: Option<String>,
) -> Result<()> {
    let offer = timeout(MOUNT_TIMEOUT, answer)
        .await
        .ok()
        .and_then(Result::ok)
        .context("The device did not answer (is the storage permission granted?)")?
        .map_err(anyhow::Error::msg)?;
    let mut child = launch(state, id, &offer, target).await?;
    wait_for_mount(&mut child, target).await?;
    let base = target.display().to_string();
    let directories = if offer.directories.is_empty() {
        vec![
            (base.clone(), "All files".to_owned()),
            (format!("{base}/DCIM/Camera"), "Camera pictures".to_owned()),
        ]
    } else {
        offer
            .directories
            .iter()
            .map(|(path, name)| (format!("{base}{path}"), name.clone()))
            .collect()
    };
    let first = directories.first().map(|(path, _)| path.clone());
    state.sftp.set_status(
        id,
        Status {
            mounted: true,
            directories,
            ..Status::default()
        },
    );
    state.changed();
    let browse = browse.map(|path| {
        if path.is_empty() {
            first.unwrap_or_default()
        } else {
            path
        }
    });
    open(target, browse.as_deref());
    if let Some(mut stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });
    }
    child.wait().await?;
    Ok(())
}

async fn run_session(
    state: Arc<State>,
    id: String,
    answer: oneshot::Receiver<Result<Offer, String>>,
    mut stopped: watch::Receiver<bool>,
    browse: Option<String>,
) {
    let target = mount_point(&state, &id);
    let mut changed = state.subscribe();
    let address = state.sftp_host(&id).map(|host| host.address);
    let revoked = async {
        // `reconnect` would otherwise keep sending the password to the old address.
        while state
            .sftp_host(&id)
            .is_some_and(|host| Some(host.address) == address)
        {
            if changed.changed().await.is_err() {
                break;
            }
        }
    };
    let error = tokio::select! {
        result = session(&state, &id, answer, &target, browse) => {
            result.err().map(|error| error.to_string()).unwrap_or_default()
        }
        _ = stopped.wait_for(|stop| *stop) => String::new(),
        _ = revoked => String::new(),
    };
    unmount(&target).await;
    let _ = fs::remove_dir(&target);
    state.sftp.set_status(
        &id,
        Status {
            error,
            ..Status::default()
        },
    );
    state.changed();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn offer(change: Value) -> Result<Offer> {
        let mut body =
            json!({"user": "kdeconnect", "port": "1739", "path": "/storage", "password": "secret"});
        for (key, value) in change.as_object().unwrap() {
            body[key] = value.clone();
        }
        Offer::parse(&body)
    }

    #[test]
    fn rejects_values_that_would_change_the_sshfs_command() {
        assert!(offer(json!({})).is_ok());
        assert!(offer(json!({"user": "-oProxyCommand=sh"})).is_err());
        assert!(offer(json!({"user": "a@host"})).is_err());
        assert!(offer(json!({"port": "22 -o x"})).is_err());
        assert!(offer(json!({"port": 70000})).is_err());
        assert!(offer(json!({"password": "a\nb"})).is_err());
        assert!(offer(json!({"path": "relative"})).is_err());
        assert!(offer(json!({"path": "/a/../../etc"})).is_err());
    }

    #[test]
    fn announced_folders_cannot_leave_the_mount() {
        let offer =
            offer(json!({"multiPaths": ["/sd", "/../../home"], "pathNames": ["SD", "Escape"]}))
                .unwrap();
        assert_eq!(offer.path, "/");
        assert_eq!(offer.directories, [("/sd".to_owned(), "SD".to_owned())]);
    }
}
