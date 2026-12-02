use crate::state::State;
use anyhow::{Context, Result, ensure};
use percent_encoding::{AsciiSet, CONTROLS, percent_encode};
use std::{env, path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    time::{sleep, timeout},
};

pub const TEXT: &str = "kdeconnect.clipboard";
pub const CONNECT: &str = "kdeconnect.clipboard.connect";
pub const FILE: &str = "kdeconnect.clipboard.file";
pub const LIMIT: usize = 8192;
const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
const RECORD_SEPARATOR: &[u8] = b"\x1e\x1f";
const POLL: Duration = Duration::from_millis(400);

#[derive(Default)]
pub struct Sync {
    pub text: String,
    pub timestamp: u64,
    pub password: bool,
}

#[derive(Clone, Copy)]
pub enum Clipboard {
    Wayland,
    X11,
}

fn installed(binary: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join(binary).is_file()))
}

impl Clipboard {
    pub fn detect() -> Option<Self> {
        if env::var_os("WAYLAND_DISPLAY").is_some() && installed("wl-copy") && installed("wl-paste")
        {
            Some(Self::Wayland)
        } else if env::var_os("DISPLAY").is_some() && installed("xclip") {
            Some(Self::X11)
        } else {
            None
        }
    }

    pub async fn read(self) -> Result<String> {
        let mut command = match self {
            Self::Wayland => {
                let mut cmd = Command::new("wl-paste");
                cmd.args(["--no-newline", "--type", "text"]);
                cmd
            }
            Self::X11 => {
                let mut cmd = Command::new("xclip");
                cmd.args(["-selection", "clipboard", "-o"]);
                cmd
            }
        };
        timeout(Duration::from_secs(4), async {
            let mut child = command
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let mut buffer = Vec::new();
            child
                .stdout
                .take()
                .context("clipboard output unavailable")?
                .take((LIMIT + 1) as u64)
                .read_to_end(&mut buffer)
                .await?;
            ensure!(buffer.len() <= LIMIT, "clipboard text exceeds 8192 bytes");
            ensure!(child.wait().await?.success(), "could not read clipboard");
            String::from_utf8(buffer).context("clipboard text is not valid UTF-8")
        })
        .await
        .context("clipboard read timed out")?
    }

    pub async fn write(self, text: &str) -> Result<()> {
        ensure!(text.len() <= LIMIT, "clipboard text exceeds 8192 bytes");
        self.write_bytes("text/plain;charset=utf-8", text.as_bytes())
            .await
    }

    async fn write_bytes(self, mime: &str, data: &[u8]) -> Result<()> {
        let mut command = match self {
            Self::Wayland => {
                let mut cmd = Command::new("wl-copy");
                cmd.args(["--type", mime]);
                cmd
            }
            Self::X11 => {
                let mut cmd = Command::new("xclip");
                cmd.args(["-selection", "clipboard", "-t", mime, "-i"]);
                cmd
            }
        };
        timeout(Duration::from_secs(4), async {
            let mut child = command
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            let mut input = child.stdin.take().context("clipboard input unavailable")?;
            input.write_all(data).await?;
            drop(input);
            ensure!(child.wait().await?.success(), "could not write clipboard");
            Ok(())
        })
        .await
        .context("clipboard write timed out")?
    }
}

async fn password_present() -> bool {
    timeout(Duration::from_secs(2), async {
        let mut child = Command::new("wl-paste")
            .arg("--list-types")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut output = String::new();
        child
            .stdout
            .take()?
            .take(64 * 1024)
            .read_to_string(&mut output)
            .await
            .ok()?;
        let _ = child.wait().await;
        Some(output)
    })
    .await
    .ok()
    .flatten()
    .is_some_and(|types| types.lines().any(|kind| kind.trim() == PASSWORD_HINT))
}

async fn watch(state: &Arc<State>) {
    loop {
        let child = Command::new("wl-paste")
            .args([
                "--no-newline",
                "--type",
                "text",
                "--watch",
                "sh",
                "-c",
                "cat; printf '\\036\\037'",
            ])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            sleep(Duration::from_secs(5)).await;
            continue;
        };
        let Some(mut stdout) = child.stdout.take() else {
            return;
        };
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match stdout.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
            while let Some(position) = buffer
                .windows(RECORD_SEPARATOR.len())
                .position(|window| window == RECORD_SEPARATOR)
            {
                let record = buffer.drain(..position).collect::<Vec<_>>();
                buffer.drain(..RECORD_SEPARATOR.len());
                if let Ok(text) = String::from_utf8(record) {
                    let password = password_present().await;
                    state.local_clipboard_changed(text, password).await;
                }
            }
            if buffer.len() > LIMIT + 4096 {
                buffer.clear();
            }
        }
        drop(stdout);
        let _ = child.kill().await;
        sleep(Duration::from_secs(2)).await;
    }
}

async fn poll(state: &Arc<State>) {
    loop {
        if let Ok(text) = Clipboard::X11.read().await
            && !text.is_empty()
        {
            state.local_clipboard_changed(text, false).await;
        }
        sleep(POLL).await;
    }
}

pub async fn run(state: Arc<State>) {
    let Some(kind) = state.config.clipboard else {
        return std::future::pending().await;
    };
    match kind {
        Clipboard::Wayland => watch(&state).await,
        Clipboard::X11 => poll(&state).await,
    }
}

const FILE_LIMIT: u64 = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

fn file_name(name: &str) -> String {
    let component = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    let cleaned: String = component
        .chars()
        .filter(|letter| !letter.is_control())
        .take(200)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "clipboard".to_owned()
    } else {
        cleaned
    }
}

fn image_mime(name: &str) -> Option<&'static str> {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

const URI_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

fn file_uri(path: &Path) -> String {
    format!(
        "file://{}\r\n",
        percent_encode(path.as_os_str().as_encoded_bytes(), URI_SET)
    )
}

/// Save a file offered through the clipboard plugin and put it on the desktop clipboard.
pub fn receive(state: &Arc<State>, id: &str, serial: u64, packet: crate::wire::Packet) {
    let Some(name) = packet
        .body
        .get("filename")
        .and_then(serde_json::Value::as_str)
    else {
        return;
    };
    let length = packet.payload_size.unwrap_or(-1);
    if length > i64::try_from(FILE_LIMIT).unwrap_or(i64::MAX)
        || state.clipboard_target(id, serial).is_err()
    {
        return;
    }
    let name = file_name(name);
    let state = Arc::clone(state);
    let id = id.to_owned();
    tokio::spawn(async move {
        if let Err(error) = fetch(&state, &id, serial, &packet, &name).await {
            eprintln!("Could not receive clipboard file: {error:#}");
        }
    });
}

async fn fetch(
    state: &Arc<State>,
    id: &str,
    serial: u64,
    packet: &crate::wire::Packet,
    name: &str,
) -> Result<()> {
    let kind = state.config.clipboard.context("clipboard is unavailable")?;
    let length = packet.payload_size.unwrap_or(-1);
    ensure!(length >= -1, "clipboard file size is invalid");
    let size = if length == -1 {
        None
    } else {
        Some(u64::try_from(length)?)
    };
    ensure!(
        size.is_none_or(|size| size <= FILE_LIMIT),
        "clipboard file is too large"
    );
    let port = packet
        .payload_transfer_info
        .as_ref()
        .map(|info| info.port)
        .context("clipboard payload port is missing")?;
    let (address, certificate) = state.clipboard_target(id, serial)?;
    let directory = state.clipboard_directory();
    tokio::fs::create_dir_all(&directory).await?;
    let temporary = directory.join(format!(".{name}.{}.part", crate::wire::timestamp_ms()));
    let mut file = tokio::fs::File::create(&temporary).await?;
    let result = async {
        ensure!(port != 0, "invalid clipboard payload port");
        let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect((address, port)))
            .await
            .context("clipboard payload connection timed out")??;
        let mut tls = timeout(
            CONNECT_TIMEOUT,
            crate::lan::authenticated_stream(&state.config.tls, tcp, id, Some(certificate), false),
        )
        .await
        .context("clipboard payload handshake timed out")??;
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut total = 0_u64;
        while size.is_none_or(|size| total < size) {
            let wanted = size.map_or(buffer.len(), |size| {
                usize::try_from((size - total).min(buffer.len() as u64)).unwrap_or(buffer.len())
            });
            let received = timeout(IDLE_TIMEOUT, tls.read(&mut buffer[..wanted]))
                .await
                .context("clipboard payload read timed out")??;
            if received == 0 {
                ensure!(size.is_none(), "clipboard payload is incomplete");
                break;
            }
            file.write_all(&buffer[..received]).await?;
            total += received as u64;
            ensure!(total <= FILE_LIMIT, "clipboard file is too large");
        }
        file.flush().await?;
        let _ = timeout(CONNECT_TIMEOUT, tls.shutdown()).await;
        Ok(())
    }
    .await;
    file.sync_all().await.ok();
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error);
    }
    let path = directory.join(name);
    tokio::fs::rename(&temporary, &path).await?;
    let data = tokio::fs::read(&path).await?;
    match image_mime(name) {
        Some(mime) => kind.write_bytes(mime, &data).await,
        None => {
            kind.write_bytes("text/uri-list", file_uri(&path).as_bytes())
                .await
        }
    }
}

pub fn open(path: &Path) -> Result<()> {
    let mut child = Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}
