use crate::state::State;
use anyhow::{Context, Result, bail, ensure};
use percent_encoding::{AsciiSet, CONTROLS, percent_encode};
use std::{
    env,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    sync::Semaphore,
    time::{sleep, timeout},
};

pub const TEXT: &str = "kdeconnect.clipboard";
pub const CONNECT: &str = "kdeconnect.clipboard.connect";
pub const FILE: &str = "kdeconnect.clipboard.file";
pub const LIMIT: usize = 8192;
const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
const POLL: Duration = Duration::from_millis(400);
const READ_TIMEOUT: Duration = Duration::from_secs(4);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const FILE_LIMIT: u64 = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
const CLIPBOARD_KEEP: usize = 8;
const CLIPBOARD_MAX_BYTES: u64 = 128 * 1024 * 1024;
const WATCH_HEADER_LIMIT: usize = 64;
static FILE_DOWNLOADS: Semaphore = Semaphore::const_new(2);
static FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

const WATCH_SCRIPT: &str = r#"if [ "$CLIPBOARD_STATE" = nil ] || [ "$CLIPBOARD_STATE" = clear ]; then
  cat >/dev/null 2>&1
  printf 'E 0\n'
  exit 0
fi
types=$(wl-paste --list-types 2>/dev/null) || {
  cat >/dev/null 2>&1
  printf 'E 0\n'
  exit 0
}
case "$CLIPBOARD_STATE:$types" in
  sensitive:*|*x-kde-passwordManagerHint*) flag=P ;;
  *) flag=N ;;
esac
if ! printf '%s\n' "$types" | grep -q '^text/'; then
  cat >/dev/null 2>&1
  printf 'E 0\n'
  exit 0
fi
tmp=$(mktemp 2>/dev/null) || {
  cat >/dev/null 2>&1
  printf 'E 0\n'
  exit 0
}
trap 'rm -f "$tmp"' EXIT
cat > "$tmp"
size=$(wc -c < "$tmp" | tr -d '[:space:]')
printf '%s %s\n' "$flag" "$size"
cat "$tmp"
"#;

#[derive(Clone, Copy)]
pub enum SendPolicy {
    Manual,
    Automatic { password: bool },
}

#[derive(Clone)]
pub struct Write {
    pub generation: u64,
    pub text: String,
}

#[derive(Default)]
pub struct Sync {
    pub text: String,
    pub timestamp: u64,
    pub password: bool,
    pub generation: u64,
    pub sequence: u64,
    pub writing: bool,
    pub ignore_text: Option<String>,
}

#[derive(Clone, Copy)]
pub enum Clipboard {
    Wayland,
    X11,
}

fn installed(binary: &str) -> bool {
    env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| {
            dir.join(binary)
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}

fn wayland_display_in(runtime: &Path) -> Option<String> {
    let mut names = std::fs::read_dir(runtime)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with("wayland-") || name.ends_with(".lock") {
                return None;
            }
            entry.file_type().ok()?.is_socket().then_some(name)
        })
        .collect::<Vec<_>>();
    names.sort();
    names.into_iter().next()
}

fn wayland_display() -> Option<String> {
    env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|display| !display.is_empty())
        .or_else(|| {
            let runtime = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
            wayland_display_in(&runtime)
        })
}

fn x11_display() -> Option<String> {
    env::var("DISPLAY")
        .ok()
        .filter(|display| !display.is_empty())
        .or_else(|| {
            let mut numbers = std::fs::read_dir("/tmp/.X11-unix")
                .ok()?
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let number = name.strip_prefix('X')?.parse::<u32>().ok()?;
                    entry.file_type().ok()?.is_socket().then_some(number)
                })
                .collect::<Vec<_>>();
            numbers.sort_unstable();
            numbers
                .into_iter()
                .next()
                .map(|number| format!(":{number}"))
        })
}

fn backend_command(kind: Clipboard, binary: &str) -> Command {
    let mut command = Command::new(binary);
    match kind {
        Clipboard::Wayland => {
            if env::var_os("WAYLAND_DISPLAY").is_none_or(|display| display.is_empty())
                && let Some(display) = wayland_display()
            {
                command.env("WAYLAND_DISPLAY", display);
            }
        }
        Clipboard::X11 => {
            if env::var_os("DISPLAY").is_none_or(|display| display.is_empty())
                && let Some(display) = x11_display()
            {
                command.env("DISPLAY", display);
            }
        }
    }
    command
}

impl Clipboard {
    pub fn detect() -> Option<Self> {
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
            || wayland_display().is_some();
        let x11 = env::var_os("DISPLAY").is_some_and(|display| !display.is_empty())
            || x11_display().is_some();
        if wayland && installed("wl-copy") && installed("wl-paste") {
            Some(Self::Wayland)
        } else if x11 && installed("xclip") {
            Some(Self::X11)
        } else {
            None
        }
    }

    pub async fn read(self) -> Result<String> {
        let mut command = match self {
            Self::Wayland => {
                let mut cmd = backend_command(self, "wl-paste");
                cmd.args(["--no-newline", "--type", "text"]);
                cmd
            }
            Self::X11 => {
                let mut cmd = backend_command(self, "xclip");
                cmd.args(["-selection", "clipboard", "-o"]);
                cmd
            }
        };
        timeout(READ_TIMEOUT, async {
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
        let mime = match self {
            Self::Wayland => "text/plain;charset=utf-8",
            Self::X11 => "UTF8_STRING",
        };
        self.write_bytes(mime, text.as_bytes()).await
    }

    async fn write_bytes(self, mime: &str, data: &[u8]) -> Result<()> {
        let mut command = match self {
            Self::Wayland => {
                let mut cmd = backend_command(self, "wl-copy");
                cmd.args(["--type", mime]);
                cmd
            }
            Self::X11 => {
                let mut cmd = backend_command(self, "xclip");
                cmd.args(["-selection", "clipboard", "-t", mime, "-i"]);
                cmd
            }
        };
        timeout(WRITE_TIMEOUT, async {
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

async fn x11_password_present() -> bool {
    let result = timeout(Duration::from_secs(2), async {
        let mut child = backend_command(Clipboard::X11, "xclip")
            .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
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
        let status = child.wait().await.ok()?;
        status.success().then_some(output)
    })
    .await;
    match result {
        Ok(Some(types)) => types.lines().any(|kind| {
            let kind = kind.trim().to_ascii_lowercase();
            kind == PASSWORD_HINT.to_ascii_lowercase()
                || kind.ends_with(&format!("/{}", PASSWORD_HINT.to_ascii_lowercase()))
        }),
        // Fail closed if the selection disappeared or its targets could not be inspected.
        _ => true,
    }
}

#[derive(Debug, PartialEq)]
enum WatchRecord {
    Text { text: String, password: bool },
    Empty,
}

struct PendingRecord {
    flag: u8,
    remaining: usize,
    discard: bool,
    buffer: Vec<u8>,
}

impl PendingRecord {
    fn finish(self) -> Option<WatchRecord> {
        if self.discard {
            return Some(WatchRecord::Empty);
        }
        match self.flag {
            b'E' => Some(WatchRecord::Empty),
            b'P' | b'N' => {
                if self.buffer.len() > LIMIT {
                    return Some(WatchRecord::Empty);
                }
                let Ok(text) = String::from_utf8(self.buffer) else {
                    return Some(WatchRecord::Empty);
                };
                if text.is_empty() {
                    Some(WatchRecord::Empty)
                } else {
                    Some(WatchRecord::Text {
                        text,
                        password: self.flag == b'P',
                    })
                }
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct WatchParser {
    header: Vec<u8>,
    pending: Option<PendingRecord>,
}

impl WatchParser {
    fn push(&mut self, mut data: &[u8]) -> Vec<WatchRecord> {
        let mut records = Vec::new();
        while !data.is_empty() || self.pending.as_ref().is_some_and(|p| p.remaining == 0) {
            if let Some(pending) = self.pending.as_mut() {
                let take = pending.remaining.min(data.len());
                if !pending.discard {
                    pending.buffer.extend_from_slice(&data[..take]);
                }
                pending.remaining -= take;
                data = &data[take..];
                if pending.remaining == 0 {
                    let pending = self.pending.take().unwrap();
                    if let Some(record) = pending.finish() {
                        records.push(record);
                    }
                }
                continue;
            }
            if let Some(position) = data.iter().position(|&byte| byte == b'\n') {
                self.header.extend_from_slice(&data[..position]);
                data = &data[position + 1..];
                let header = std::mem::take(&mut self.header);
                if let Some(pending) = parse_watch_header(&header) {
                    if pending.remaining == 0 {
                        if let Some(record) = pending.finish() {
                            records.push(record);
                        }
                    } else {
                        self.pending = Some(pending);
                    }
                }
            } else {
                let room = WATCH_HEADER_LIMIT.saturating_sub(self.header.len());
                let take = data.len().min(room);
                self.header.extend_from_slice(&data[..take]);
                data = &data[take..];
                if data.is_empty() {
                    break;
                }
                // An oversized header is malformed; skip it up to the next newline.
                self.header.clear();
                if let Some(position) = data.iter().position(|&byte| byte == b'\n') {
                    data = &data[position + 1..];
                } else {
                    break;
                }
            }
        }
        records
    }
}

fn parse_watch_header(header: &[u8]) -> Option<PendingRecord> {
    let space = header.iter().position(|&byte| byte == b' ')?;
    let flag = &header[..space];
    let size = std::str::from_utf8(&header[space + 1..])
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()?;
    if flag.len() != 1 || !matches!(flag[0], b'P' | b'N' | b'E') {
        return None;
    }
    let discard = flag[0] == b'E' && size > 0 || size > LIMIT;
    Some(PendingRecord {
        flag: flag[0],
        remaining: size,
        discard,
        buffer: if discard {
            Vec::new()
        } else {
            Vec::with_capacity(size)
        },
    })
}

async fn process_watch_record(state: &Arc<State>, record: WatchRecord) {
    match record {
        WatchRecord::Text { text, password } => {
            if !state.clipboard_should_update(&text, password) {
                return;
            }
            let generation = state.clipboard_generation();
            match Clipboard::Wayland.read().await {
                Ok(current) if current == text => {
                    state
                        .local_clipboard_changed(text, password, generation)
                        .await;
                }
                _ => {}
            }
        }
        WatchRecord::Empty => {
            if !state.clipboard_should_clear() {
                return;
            }
            let generation = state.clipboard_generation();
            match Clipboard::Wayland.read().await {
                Ok(text) if !text.is_empty() => {}
                _ => {
                    state
                        .local_clipboard_changed(String::new(), false, generation)
                        .await;
                }
            }
        }
    }
}

async fn watch(state: &Arc<State>) {
    loop {
        let child = backend_command(Clipboard::Wayland, "wl-paste")
            .args(["--no-newline", "--watch", "sh", "-c", WATCH_SCRIPT])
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
            let _ = child.kill().await;
            let _ = child.wait().await;
            sleep(Duration::from_secs(2)).await;
            continue;
        };
        let mut parser = WatchParser::default();
        let mut chunk = [0_u8; 4096];
        loop {
            match stdout.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    for record in parser.push(&chunk[..count]) {
                        process_watch_record(state, record).await;
                    }
                }
            }
        }
        drop(stdout);
        let _ = child.kill().await;
        let _ = child.wait().await;
        sleep(Duration::from_secs(2)).await;
    }
}

async fn poll(state: &Arc<State>) {
    loop {
        let generation = state.clipboard_generation();
        let result = Clipboard::X11.read().await;
        if state.clipboard_generation() != generation || state.clipboard_writing() {
            sleep(POLL).await;
            continue;
        }
        match result {
            Ok(text) if text.is_empty() => {
                state
                    .local_clipboard_changed(String::new(), false, generation)
                    .await;
            }
            Ok(text) => {
                if state.clipboard_text_differs(&text) {
                    let password = x11_password_present().await;
                    state
                        .local_clipboard_changed(text, password, generation)
                        .await;
                }
            }
            Err(_) => {
                state
                    .local_clipboard_changed(String::new(), false, generation)
                    .await;
            }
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
    let Ok(permit) = FILE_DOWNLOADS.try_acquire() else {
        return;
    };
    let ticket = state.clipboard_file_ticket();
    let name = file_name(name);
    let state = Arc::clone(state);
    let id = id.to_owned();
    tokio::spawn(async move {
        let _permit = permit;
        if let Err(error) = fetch(&state, &id, serial, &packet, &name, ticket).await {
            eprintln!("Could not receive clipboard file: {error:#}");
        }
    });
}

async fn remove_file(target: &Path) {
    let _ = tokio::fs::remove_file(target).await;
    if let Some(parent) = target.parent() {
        let _ = tokio::fs::remove_dir(parent).await;
    }
}

async fn clipboard_entry_size(path: &Path) -> u64 {
    let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0_u64;
    let Ok(mut entries) = tokio::fs::read_dir(path).await else {
        return 0;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Ok(meta) = entry.metadata().await
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

async fn prune_clipboard_directory(directory: &Path, keep: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
        return;
    };
    let mut candidates = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
            continue;
        };
        let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let bytes = clipboard_entry_size(&path).await;
        candidates.push((modified, bytes, path, meta.is_dir()));
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    let mut kept = 1_usize;
    let mut total = clipboard_entry_size(keep).await;
    for (_, bytes, path, is_dir) in candidates {
        if kept < CLIPBOARD_KEEP && total.saturating_add(bytes) <= CLIPBOARD_MAX_BYTES {
            kept += 1;
            total = total.saturating_add(bytes);
        } else if is_dir {
            let _ = tokio::fs::remove_dir_all(&path).await;
        } else {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

async fn fetch(
    state: &Arc<State>,
    id: &str,
    serial: u64,
    packet: &crate::wire::Packet,
    name: &str,
    ticket: u64,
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
    let sequence = FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let target_dir = directory.join(format!("{}-{sequence}", crate::wire::timestamp_ms()));
    tokio::fs::create_dir_all(&target_dir).await?;
    let temporary = target_dir.join(format!(".{name}.part"));
    let mut file = match tokio::fs::File::create(&temporary).await {
        Ok(file) => file,
        Err(error) => {
            let _ = tokio::fs::remove_dir(&target_dir).await;
            return Err(error.into());
        }
    };
    let transfer = timeout(FILE_TOTAL_TIMEOUT, async {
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
    })
    .await;
    let result = match transfer {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("clipboard payload transfer timed out")),
    };
    file.sync_all().await.ok();
    if let Err(error) = result {
        remove_file(&temporary).await;
        return Err(error);
    }
    if state.clipboard_sequence() != ticket || state.clipboard_target(id, serial).is_err() {
        remove_file(&temporary).await;
        bail!("clipboard changed or device was disconnected while receiving file");
    }
    let _io = state.clipboard_io.lock().await;
    if state.clipboard_sequence() != ticket || state.clipboard_target(id, serial).is_err() {
        remove_file(&temporary).await;
        bail!("clipboard changed or device was disconnected while receiving file");
    }
    let path = target_dir.join(name);
    if let Err(error) = tokio::fs::rename(&temporary, &path).await {
        remove_file(&temporary).await;
        return Err(error.into());
    }
    let generation = state.clipboard_write_start();
    let write_result = match image_mime(name) {
        Some(mime) => {
            let data = match tokio::fs::read(&path).await {
                Ok(data) => data,
                Err(error) => {
                    state.clipboard_write_failed(generation);
                    let _ = tokio::fs::remove_dir_all(&target_dir).await;
                    return Err(error.into());
                }
            };
            kind.write_bytes(mime, &data).await
        }
        None => {
            kind.write_bytes("text/uri-list", file_uri(&path).as_bytes())
                .await
        }
    };
    match write_result {
        Ok(()) => {
            let ignore = image_mime(name).is_none().then(|| file_uri(&path));
            state.clipboard_file_written(generation, ignore);
            prune_clipboard_directory(&directory, &target_dir).await;
            Ok(())
        }
        Err(error) => {
            state.clipboard_write_failed(generation);
            let _ = tokio::fs::remove_dir_all(&target_dir).await;
            Err(error)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_handles_split_frames_and_flags() {
        let mut parser = WatchParser::default();
        assert!(parser.push(b"P 5\nhel").is_empty());
        assert_eq!(
            parser.push(b"loN 3\nbyeE 0\n"),
            vec![
                WatchRecord::Text {
                    text: "hello".to_owned(),
                    password: true
                },
                WatchRecord::Text {
                    text: "bye".to_owned(),
                    password: false
                },
                WatchRecord::Empty,
            ]
        );
    }

    #[test]
    fn parser_rejects_oversized_and_invalid_records_without_corrupting_next() {
        let mut parser = WatchParser::default();
        let oversized = format!("N {}\n", LIMIT + 1);
        let mut input = oversized.into_bytes();
        input.extend(std::iter::repeat_n(b'x', LIMIT + 1));
        input.extend_from_slice(b"N 2\nok");
        assert_eq!(
            parser.push(&input),
            vec![
                WatchRecord::Empty,
                WatchRecord::Text {
                    text: "ok".to_owned(),
                    password: false
                }
            ]
        );

        let mut parser = WatchParser::default();
        let mut invalid = b"N 2\n".to_vec();
        invalid.extend_from_slice(&[0xff, 0xfe]);
        invalid.extend_from_slice(b"P 2\nok");
        assert_eq!(
            parser.push(&invalid),
            vec![
                WatchRecord::Empty,
                WatchRecord::Text {
                    text: "ok".to_owned(),
                    password: true
                }
            ]
        );
    }

    #[test]
    fn parser_handles_multibyte_text_by_byte_length() {
        let mut parser = WatchParser::default();
        let text = "héllo";
        let input = format!("N {}\n{text}", text.len());
        assert_eq!(
            parser.push(input.as_bytes()),
            vec![WatchRecord::Text {
                text: text.to_owned(),
                password: false
            }]
        );
    }

    #[test]
    fn parser_discards_trailing_partial_frame() {
        let mut parser = WatchParser::default();
        assert!(parser.push(b"N 4\nab").is_empty());
        parser = WatchParser::default();
        assert_eq!(
            parser.push(b"P 1\nx"),
            vec![WatchRecord::Text {
                text: "x".to_owned(),
                password: true
            }]
        );
    }

    #[test]
    fn finds_wayland_socket_without_environment() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(wayland_display_in(directory.path()), None);
        std::fs::write(directory.path().join("wayland-0.lock"), b"").unwrap();
        assert_eq!(wayland_display_in(directory.path()), None);
        let _listener =
            std::os::unix::net::UnixListener::bind(directory.path().join("wayland-7")).unwrap();
        assert_eq!(
            wayland_display_in(directory.path()),
            Some("wayland-7".to_owned())
        );
    }
}
