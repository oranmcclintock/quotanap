use std::fmt;
use std::fs;
#[cfg(windows)]
use std::io::ErrorKind;
use std::io::{self, Write};
#[cfg(any(unix, test))]
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
#[cfg(unix)]
use interprocess::local_socket::GenericFilePath;
#[cfg(not(unix))]
use interprocess::local_socket::GenericNamespaced;
#[cfg(unix)]
use interprocess::local_socket::ToFsName;
#[cfg(not(unix))]
use interprocess::local_socket::ToNsName;
#[cfg(unix)]
use interprocess::local_socket::traits::Stream as _;
use interprocess::local_socket::{
    ConnectOptions, Listener as SyncLocalListener, ListenerOptions, Name,
    Stream as SyncLocalStream, traits::Listener as _,
};
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
use interprocess::os::unix::local_socket::ListenerOptionsExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const RUNTIME_DIR_ENV: &str = "QUOTANAP_RUNTIME_DIR";
pub const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_millis(200);
pub const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub const MAX_UNIX_SOCKET_PATH_LEN: usize = 103;

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
pub const MAX_UNIX_SOCKET_PATH_LEN: usize = 107;

const FNV_OFFSET_BASIS_128: u128 = 0x6c62272e07bb014262b821756295c58d;
const FNV_PRIME_128: u128 = 0x0000000001000000000000000000013b;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum HookEventKind {
    PreInvocation,
    PreToolUse,
    PostToolUse,
    PostInvocation,
    Stop,
}

impl fmt::Display for HookEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PreInvocation => f.write_str("PreInvocation"),
            Self::PreToolUse => f.write_str("PreToolUse"),
            Self::PostToolUse => f.write_str("PostToolUse"),
            Self::PostInvocation => f.write_str("PostInvocation"),
            Self::Stop => f.write_str("Stop"),
        }
    }
}

impl FromStr for HookEventKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let normalized: String = s
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        match normalized.as_str() {
            "preinvocation" => Ok(Self::PreInvocation),
            "pretooluse" => Ok(Self::PreToolUse),
            "posttooluse" => Ok(Self::PostToolUse),
            "postinvocation" => Ok(Self::PostInvocation),
            "stop" => Ok(Self::Stop),
            _ => bail!(
                "invalid hook event '{s}' (expected PreInvocation, PreToolUse, PostToolUse, PostInvocation, or Stop)"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ControlAction {
    Checkpoint,
    Poll,
    Status,
    Detach,
}

impl fmt::Display for ControlAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Checkpoint => f.write_str("checkpoint"),
            Self::Poll => f.write_str("poll"),
            Self::Status => f.write_str("status"),
            Self::Detach => f.write_str("detach"),
        }
    }
}

impl FromStr for ControlAction {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "checkpoint" => Ok(Self::Checkpoint),
            "poll" => Ok(Self::Poll),
            "status" => Ok(Self::Status),
            "detach" => Ok(Self::Detach),
            _ => {
                bail!("invalid control action '{s}' (expected checkpoint, poll, status, or detach)")
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum IpcRequest {
    Hook {
        event: HookEventKind,
        payload: Value,
    },
    Control {
        action: ControlAction,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlResponse {
    pub ok: bool,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    #[serde(default)]
    pub manual_checkpoint: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WatcherMetadata {
    pub pid: u32,
    pub repo_root: String,
    pub started_at: String,
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = fs::metadata("/proc/self") {
            return meta.uid();
        }
    }
    std::env::var("UID")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

/// Resolves the runtime directory for watcher sockets and metadata:
/// `--runtime-dir` > `QUOTANAP_RUNTIME_DIR` > `$XDG_RUNTIME_DIR/quotanap` > `/tmp/quotanap-<uid>` (macOS) / `<temp_dir>/quotanap-<uid>`.
pub fn resolve_runtime_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit
        && !dir.as_os_str().is_empty()
    {
        return dir.to_path_buf();
    }
    if let Some(val) = std::env::var_os(RUNTIME_DIR_ENV)
        && !val.to_string_lossy().trim().is_empty()
    {
        return PathBuf::from(val);
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
        && !xdg.to_string_lossy().trim().is_empty()
    {
        return PathBuf::from(xdg).join("quotanap");
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/tmp").join(format!("quotanap-{}", current_uid()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::temp_dir().join(format!("quotanap-{}", current_uid()))
    }
}

/// Deterministic 128-bit FNV-1a hex digest.
pub fn fnv1a_128_hex(bytes: &[u8]) -> String {
    let mut hash = FNV_OFFSET_BASIS_128;
    for &b in bytes {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(FNV_PRIME_128);
    }
    format!("{hash:032x}")
}

/// Canonicalizes `repo_root` when possible, falling back to an absolute normalized path.
pub fn canonical_repo_path(repo_root: &Path) -> PathBuf {
    let abs = if repo_root.is_absolute() {
        repo_root.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(repo_root)
    } else {
        repo_root.to_path_buf()
    };
    fs::canonicalize(&abs).unwrap_or(abs)
}

/// Computes the deterministic 128-bit FNV-1a hex hash of the canonicalized repo root.
pub fn repo_hash(repo_root: &Path) -> String {
    let canonical = canonical_repo_path(repo_root);
    fnv1a_128_hex(canonical.as_os_str().as_encoded_bytes())
}

pub fn watch_socket_path(runtime_dir: &Path, repo_root: &Path) -> PathBuf {
    let canonical = canonical_repo_path(repo_root);
    watch_socket_path_canonical(runtime_dir, &canonical)
}

pub fn watch_metadata_path(runtime_dir: &Path, repo_root: &Path) -> PathBuf {
    runtime_dir.join(format!("watch-{}.json", repo_hash(repo_root)))
}

pub fn global_watch_socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("watch-global.sock")
}

pub fn global_watch_metadata_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("watch-global.json")
}

fn watch_socket_path_canonical(runtime_dir: &Path, canonical_dir: &Path) -> PathBuf {
    let hash = fnv1a_128_hex(canonical_dir.as_os_str().as_encoded_bytes());
    let full = runtime_dir.join(format!("watch-{hash}.sock"));
    #[cfg(unix)]
    if full.as_os_str().len() > MAX_UNIX_SOCKET_PATH_LEN {
        let short = runtime_dir.join(format!("watch-{}.sock", &hash[..16]));
        if short.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_LEN {
            return short;
        }
    }
    full
}

#[cfg_attr(unix, allow(dead_code))]
fn normalize_dir_for_cmp(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

#[cfg_attr(unix, allow(dead_code))]
pub(crate) fn windows_pipe_name_for_path(socket_path: &Path) -> String {
    let raw_stem = socket_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("default");
    let stripped = raw_stem.strip_prefix("watch-").unwrap_or(raw_stem);
    let sanitized: String = stripped
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let id = if sanitized.is_empty() {
        "default"
    } else {
        sanitized.as_str()
    };

    let parent_dir = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(normalize_dir_for_cmp);

    match parent_dir {
        Some(ref p) => {
            let rt_hash = fnv1a_128_hex(p.as_os_str().as_encoded_bytes());
            format!("quotanap-{id}-{}", &rt_hash[..8])
        }
        None => format!("quotanap-{id}"),
    }
}

pub fn local_socket_name_for_path(socket_path: &Path) -> Result<Name<'static>> {
    #[cfg(unix)]
    {
        let len = socket_path.as_os_str().len();
        if len > MAX_UNIX_SOCKET_PATH_LEN {
            bail!(
                "IPC socket path '{}' exceeds Unix sun_path limit ({len} > {MAX_UNIX_SOCKET_PATH_LEN})",
                socket_path.display()
            );
        }
        Ok(socket_path
            .to_fs_name::<GenericFilePath>()
            .with_context(|| format!("invalid local socket path '{}'", socket_path.display()))?
            .into_owned())
    }
    #[cfg(not(unix))]
    {
        let pipe_name = windows_pipe_name_for_path(socket_path);
        Ok(pipe_name
            .as_str()
            .to_ns_name::<GenericNamespaced>()
            .with_context(|| format!("invalid local pipe name '{pipe_name}'"))?
            .into_owned())
    }
}

fn resolve_existing_canonical_dir(raw: &Path) -> Option<PathBuf> {
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(raw)
    };
    let mut cur: &Path = abs.as_path();
    loop {
        if cur.exists() {
            let canonical = fs::canonicalize(cur).ok()?;
            if canonical.is_dir() {
                return Some(canonical);
            }
            return canonical.parent().map(Path::to_path_buf);
        }
        cur = cur.parent()?;
    }
}

/// Returns `true` iff `runtime_dir` exists and contains at least one `watch-*.sock` entry.
pub fn has_any_watcher_socket(runtime_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("watch-") && name.ends_with(".sock"))
        {
            return true;
        }
    }
    false
}

/// Walks upward from `cwd` (and then `workspace_paths`) to find the nearest git
/// repository root containing a `.git` directory or `.git` file (worktree).
pub fn resolve_git_repo_root(cwd: Option<&str>, workspace_paths: &[String]) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(c) = cwd
        && !c.trim().is_empty()
    {
        candidates.push(PathBuf::from(c));
    }
    for wp in workspace_paths {
        if !wp.trim().is_empty() {
            candidates.push(PathBuf::from(wp));
        }
    }

    for candidate in candidates {
        let Some(mut dir) = resolve_existing_canonical_dir(&candidate) else {
            continue;
        };
        loop {
            if dir.join(".git").exists() {
                return Some(dir);
            }
            match dir.parent() {
                Some(parent) => dir = parent.to_path_buf(),
                None => break,
            }
        }
    }

    None
}

/// Performs `.git`-bounded ancestor discovery across `cwd` and `workspace_paths`
/// (falling back to `current_dir()` only when both are empty/absent).
/// Stops walking upward immediately after checking a directory containing `.git`.
/// If no per-repo watcher socket is found, falls back to `watch-global.sock` if present.
pub fn discover_watcher_socket(
    runtime_dir: &Path,
    cwd: Option<&str>,
    workspace_paths: &[String],
) -> Option<PathBuf> {
    if !runtime_dir.exists() {
        return None;
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(c) = cwd
        && !c.trim().is_empty()
    {
        candidates.push(PathBuf::from(c));
    }
    for wp in workspace_paths {
        if !wp.trim().is_empty() {
            candidates.push(PathBuf::from(wp));
        }
    }
    if candidates.is_empty()
        && let Ok(cd) = std::env::current_dir()
    {
        candidates.push(cd);
    }

    for candidate in candidates {
        let Some(mut dir) = resolve_existing_canonical_dir(&candidate) else {
            continue;
        };
        loop {
            let sock = watch_socket_path_canonical(runtime_dir, &dir);
            if sock.exists() {
                return Some(sock);
            }
            if dir.join(".git").exists() {
                break;
            }
            match dir.parent() {
                Some(parent) => dir = parent.to_path_buf(),
                None => break,
            }
        }
    }

    let global_sock = global_watch_socket_path(runtime_dir);
    if global_sock.exists() {
        return Some(global_sock);
    }

    None
}

#[cfg(windows)]
fn is_pipe_busy_error(err: &io::Error) -> bool {
    err.kind() == ErrorKind::WouldBlock || err.raw_os_error() == Some(231)
}

pub fn connect_sync(socket_path: &Path) -> Result<SyncLocalStream> {
    connect_sync_with_options(socket_path, false, Duration::from_millis(50))
}

pub fn connect_sync_with_options(
    socket_path: &Path,
    nonblocking: bool,
    busy_timeout: Duration,
) -> Result<SyncLocalStream> {
    let name = local_socket_name_for_path(socket_path)?;
    #[cfg(unix)]
    {
        let _ = busy_timeout;
        ConnectOptions::new()
            .name(name)
            .nonblocking_stream(nonblocking)
            .connect_sync()
            .with_context(|| {
                format!(
                    "failed to connect to watcher socket {}",
                    socket_path.display()
                )
            })
    }
    #[cfg(windows)]
    {
        use std::time::Instant;
        let deadline = Instant::now() + busy_timeout;
        loop {
            match ConnectOptions::new()
                .name(name.clone())
                .nonblocking_stream(nonblocking)
                .connect_sync()
            {
                Ok(stream) => return Ok(stream),
                Err(err) if is_pipe_busy_error(&err) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_micros(500));
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!(
                            "failed to connect to watcher socket {}",
                            socket_path.display()
                        )
                    });
                }
            }
        }
    }
}

pub async fn connect_tokio(
    socket_path: &Path,
) -> Result<interprocess::local_socket::tokio::Stream> {
    let name = local_socket_name_for_path(socket_path)?;
    #[cfg(unix)]
    {
        ConnectOptions::new()
            .name(name)
            .connect_tokio()
            .await
            .with_context(|| {
                format!(
                    "failed to connect to watcher socket {}",
                    socket_path.display()
                )
            })
    }
    #[cfg(windows)]
    {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        loop {
            match ConnectOptions::new()
                .name(name.clone())
                .connect_tokio()
                .await
            {
                Ok(stream) => return Ok(stream),
                Err(err) if is_pipe_busy_error(&err) && tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_micros(500)).await;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!(
                            "failed to connect to watcher socket {}",
                            socket_path.display()
                        )
                    });
                }
            }
        }
    }
}

pub(crate) fn bind_tokio_listener(
    socket_path: &Path,
) -> io::Result<interprocess::local_socket::tokio::Listener> {
    let name = local_socket_name_for_path(socket_path).map_err(io::Error::other)?;
    #[allow(unused_mut)]
    let mut opts = ListenerOptions::new().name(name);
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
    {
        opts = opts.mode(0o600);
    }
    let listener = opts.create_tokio()?;
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    }
    Ok(listener)
}

#[derive(Debug)]
pub struct LocalIpcListener {
    inner: SyncLocalListener,
    marker_path: PathBuf,
    reclaim_on_drop: bool,
}

impl LocalIpcListener {
    pub fn bind(socket_path: &Path) -> Result<Self> {
        #[cfg(not(unix))]
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let name = local_socket_name_for_path(socket_path)?;
        #[allow(unused_mut)]
        let mut opts = ListenerOptions::new().name(name);
        #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
        {
            opts = opts.mode(0o600);
        }
        let inner = opts.create_sync().with_context(|| {
            format!(
                "failed to bind local IPC listener at {}",
                socket_path.display()
            )
        })?;
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        {
            fs::write(socket_path, b"")?;
        }
        Ok(Self {
            inner,
            marker_path: socket_path.to_path_buf(),
            reclaim_on_drop: true,
        })
    }

    pub fn accept(&self) -> Result<SyncLocalStream> {
        self.inner.accept().context("local IPC accept failed")
    }

    pub fn do_not_reclaim_on_drop(&mut self) {
        self.inner.do_not_reclaim_name_on_drop();
        self.reclaim_on_drop = false;
    }
}

impl Drop for LocalIpcListener {
    fn drop(&mut self) {
        #[cfg(not(unix))]
        if self.reclaim_on_drop {
            let _ = fs::remove_file(&self.marker_path);
        }
        #[cfg(unix)]
        let _ = (&self.marker_path, self.reclaim_on_drop);
    }
}

fn parse_ipc_response_json(line: &str) -> Result<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        bail!("watcher closed IPC connection without a response");
    }
    let val: Value = serde_json::from_str(trimmed).context("invalid JSON response from watcher")?;
    if !val.is_object() {
        bail!("watcher IPC response must be a JSON object");
    }
    Ok(val)
}

#[cfg(windows)]
fn write_all_nonblocking(
    stream: &mut SyncLocalStream,
    bytes: &[u8],
    deadline: std::time::Instant,
) -> Result<()> {
    use std::time::Instant;
    let mut written = 0usize;
    while written < bytes.len() {
        match stream.write(&bytes[written..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "watcher closed IPC connection during write",
                )
                .into());
            }
            Ok(n) => written += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "IPC write timed out waiting for watcher",
                    )
                    .into());
                }
                std::thread::sleep(Duration::from_micros(500).min(deadline - now));
            }
            Err(err) => return Err(err.into()),
        }
    }
    let _ = stream.flush();
    Ok(())
}

#[cfg(windows)]
fn read_line_nonblocking(
    stream: &mut SyncLocalStream,
    deadline: std::time::Instant,
) -> Result<String> {
    use std::io::Read;
    use std::time::Instant;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                let now = Instant::now();
                if now >= deadline {
                    if !buf.is_empty() {
                        break;
                    }
                    bail!("watcher closed IPC connection without a response");
                }
                std::thread::sleep(Duration::from_micros(500).min(deadline - now));
            }
            Ok(n) => {
                if buf.len() + n > MAX_IPC_LINE_BYTES + 1 {
                    bail!("IPC response exceeds 1 MiB limit");
                }
                if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
                    buf.extend_from_slice(&chunk[..=pos]);
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == ErrorKind::BrokenPipe => {
                if buf.is_empty() {
                    bail!("watcher closed IPC connection without a response");
                }
                break;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "IPC read timed out waiting for watcher",
                    )
                    .into());
                }
                std::thread::sleep(Duration::from_micros(500).min(deadline - now));
            }
            Err(err) => return Err(err.into()),
        }
    }
    String::from_utf8(buf).context("invalid UTF-8 in watcher IPC response")
}

/// Synchronously sends a single-line NDJSON `IpcRequest` over a cross-platform local socket
/// with read/write timeouts and returns the parsed JSON object response.
pub fn query_watcher_sync(
    socket_path: &Path,
    request: &IpcRequest,
    timeout: Duration,
) -> Result<Value> {
    let mut payload = serde_json::to_string(request)?;
    payload.push('\n');

    #[cfg(unix)]
    {
        let mut stream = connect_sync_with_options(socket_path, false, Duration::ZERO)?;
        stream.set_recv_timeout(Some(timeout))?;
        stream.set_send_timeout(Some(timeout))?;
        stream.write_all(payload.as_bytes())?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            bail!("watcher closed IPC connection without a response");
        }
        parse_ipc_response_json(&line)
    }

    #[cfg(windows)]
    {
        let mut stream =
            connect_sync_with_options(socket_path, true, timeout.min(Duration::from_millis(50)))?;
        let deadline = std::time::Instant::now() + timeout;
        write_all_nonblocking(&mut stream, payload.as_bytes(), deadline)?;
        let line = read_line_nonblocking(&mut stream, deadline)?;
        parse_ipc_response_json(&line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::thread;
    use tempfile::TempDir;

    fn ipc_test_tempdir() -> TempDir {
        #[cfg(unix)]
        {
            tempfile::Builder::new()
                .prefix("qnap-")
                .tempdir_in("/tmp")
                .unwrap()
        }
        #[cfg(not(unix))]
        {
            TempDir::new().unwrap()
        }
    }

    #[test]
    fn fnv1a_128_is_deterministic_and_32_hex_chars() {
        let a = fnv1a_128_hex(b"/tmp/repo-alpha");
        let b = fnv1a_128_hex(b"/tmp/repo-alpha");
        let c = fnv1a_128_hex(b"/tmp/repo-beta");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 32);
        assert!(
            a.chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );
    }

    #[test]
    fn runtime_dir_precedence_explicit_then_env_fallback() {
        let explicit = PathBuf::from("/tmp/explicit-rt");
        assert_eq!(resolve_runtime_dir(Some(&explicit)), explicit);
        // Empty explicit path falls through
        assert_ne!(resolve_runtime_dir(Some(Path::new(""))), PathBuf::from(""));
    }

    #[test]
    fn git_bounded_discovery_matches_subdir_and_isolates_nested_or_sibling_repos() {
        let tmp = ipc_test_tempdir();
        let rt_dir = tmp.path().join("rt");
        fs::create_dir_all(&rt_dir).unwrap();

        let parent_dir = tmp.path().join("workspace");
        let watched_repo = parent_dir.join("watched");
        let watched_sub = watched_repo.join("src").join("nested");
        let sibling_repo = parent_dir.join("sibling");
        let nested_git_repo = watched_repo.join("vendor").join("subrepo");

        fs::create_dir_all(watched_repo.join(".git")).unwrap();
        fs::create_dir_all(&watched_sub).unwrap();
        fs::create_dir_all(sibling_repo.join(".git")).unwrap();
        fs::create_dir_all(nested_git_repo.join(".git")).unwrap();

        let sock_path = watch_socket_path(&rt_dir, &watched_repo);
        let _listener = LocalIpcListener::bind(&sock_path).unwrap();

        // Direct repo root matches
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(watched_repo.to_str().unwrap()), &[]),
            Some(sock_path.clone())
        );

        // Existing subdirectory inside watched repo walks up and matches
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(watched_sub.to_str().unwrap()), &[]),
            Some(sock_path.clone())
        );

        // Non-existent subdirectory inside watched repo walks up to existing ancestor and matches
        let future_sub = watched_sub.join("future").join("leaf");
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(future_sub.to_str().unwrap()), &[]),
            Some(sock_path.clone())
        );

        // workspacePaths matches when cwd is absent/empty
        assert_eq!(
            discover_watcher_socket(
                &rt_dir,
                None,
                &[
                    sibling_repo.display().to_string(),
                    watched_sub.display().to_string()
                ]
            ),
            Some(sock_path.clone())
        );

        // Sibling repo is isolated (never matches)
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(sibling_repo.to_str().unwrap()), &[]),
            None
        );

        // Nested repo with its own .git boundary stops at its own .git and does NOT inherit parent watch
        let nested_inner = nested_git_repo.join("lib");
        fs::create_dir_all(&nested_inner).unwrap();
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(nested_inner.to_str().unwrap()), &[]),
            None
        );
    }

    #[test]
    fn ipc_request_and_control_response_serde_wire_format() {
        let hook_req = IpcRequest::Hook {
            event: HookEventKind::PostToolUse,
            payload: json!({"cwd": "/tmp/r"}),
        };
        let hook_val: Value = serde_json::to_value(&hook_req).unwrap();
        assert_eq!(hook_val["type"], "hook");
        assert_eq!(hook_val["event"], "PostToolUse");
        assert_eq!(hook_val["payload"]["cwd"], "/tmp/r");

        let ctrl_req = IpcRequest::Control {
            action: ControlAction::Checkpoint,
        };
        let ctrl_val: Value = serde_json::to_value(&ctrl_req).unwrap();
        assert_eq!(ctrl_val["type"], "control");
        assert_eq!(ctrl_val["action"], "checkpoint");

        let resp: ControlResponse = serde_json::from_value(json!({
            "ok": true,
            "action": "status",
            "zone": "YELLOW",
            "manual_checkpoint": false,
            "extra_field": 42
        }))
        .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.zone.as_deref(), Some("YELLOW"));
        assert_eq!(resp.extra.get("extra_field"), Some(&json!(42)));
    }

    #[test]
    fn query_watcher_sync_roundtrips_ndjson_and_times_out_on_stalled_server() {
        let tmp = ipc_test_tempdir();
        let sock = tmp.path().join("watch-test.sock");
        let listener = LocalIpcListener::bind(&sock).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let server = thread::spawn(move || {
            // Connection 1: immediate NDJSON response
            let mut s1 = listener.accept().unwrap();
            let mut line = String::new();
            let mut r1 = BufReader::new(&s1);
            r1.read_line(&mut line).unwrap();
            let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
            assert!(matches!(
                req,
                IpcRequest::Hook {
                    event: HookEventKind::PreInvocation,
                    ..
                }
            ));
            s1.write_all(b"{\"injectSteps\":[{\"systemMessage\":{\"systemMessage\":\"warn\"}}]}\n")
                .unwrap();
            s1.flush().unwrap();

            // Connection 2: hold socket open until client timeout is observed
            let _s2 = listener.accept().unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let req = IpcRequest::Hook {
            event: HookEventKind::PreInvocation,
            payload: json!({"conversationId": "c1"}),
        };
        let ok_resp = query_watcher_sync(&sock, &req, Duration::from_secs(2)).unwrap();
        assert!(ok_resp.get("injectSteps").is_some());

        let timeout_err = query_watcher_sync(&sock, &req, Duration::from_millis(50));
        assert!(timeout_err.is_err());
        let _ = done_tx.send(());

        server.join().unwrap();
    }

    #[test]
    fn has_any_watcher_socket_checks_missing_empty_and_present_sockets() {
        let tmp = ipc_test_tempdir();
        let missing = tmp.path().join("does-not-exist");
        assert!(!has_any_watcher_socket(&missing));

        let rt_dir = tmp.path().join("rt");
        fs::create_dir_all(&rt_dir).unwrap();
        assert!(!has_any_watcher_socket(&rt_dir));

        // Unrelated files do not count
        fs::write(rt_dir.join("watch-abc.json"), "{}").unwrap();
        fs::write(rt_dir.join("other.sock"), "").unwrap();
        assert!(!has_any_watcher_socket(&rt_dir));

        // Present watch-*.sock returns true
        let sock = rt_dir.join("watch-0123456789abcdef0123456789abcdef.sock");
        let _listener = LocalIpcListener::bind(&sock).unwrap();
        assert!(has_any_watcher_socket(&rt_dir));
    }

    #[cfg(unix)]
    #[test]
    fn watch_socket_path_respects_unix_sun_path_limit_with_short_hash_fallback() {
        let tmp = ipc_test_tempdir();
        // Construct a runtime_dir long enough that watch-<32hex>.sock (43 chars) exceeds
        // MAX_UNIX_SOCKET_PATH_LEN, while watch-<16hex>.sock (27 chars) fits within it.
        let target_rt_len = MAX_UNIX_SOCKET_PATH_LEN - 30;
        let base_len = tmp.path().as_os_str().len() + 1;
        let pad_len = target_rt_len.saturating_sub(base_len).max(4);
        let long_rt = tmp.path().join("r".repeat(pad_len));
        fs::create_dir_all(&long_rt).unwrap();

        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        let sock = watch_socket_path(&long_rt, &repo);
        let fname = sock.file_name().unwrap().to_str().unwrap();
        assert!(fname.starts_with("watch-") && fname.ends_with(".sock"));
        assert_eq!(
            fname.len(),
            "watch-".len() + 16 + ".sock".len(),
            "expected 16-hex fallback for long runtime dir, got {fname}"
        );
        assert!(sock.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_LEN);

        let _listener = LocalIpcListener::bind(&sock).unwrap();
        assert!(has_any_watcher_socket(&long_rt));
        assert_eq!(
            discover_watcher_socket(&long_rt, Some(repo.to_str().unwrap()), &[]),
            Some(sock)
        );
    }

    #[test]
    fn local_socket_name_for_path_maps_default_and_custom_runtime_dirs() {
        let default_rt = resolve_runtime_dir(None);
        let default_sock = default_rt.join("watch-0123456789abcdef0123456789abcdef.sock");
        let default_pipe = windows_pipe_name_for_path(&default_sock);
        assert!(
            default_pipe.starts_with("quotanap-0123456789abcdef0123456789abcdef-"),
            "expected 8-hex runtime dir suffix for default runtime dir: {default_pipe}"
        );
        assert_eq!(default_pipe.len(), "quotanap-".len() + 32 + 1 + 8);

        let tmp = TempDir::new().unwrap();
        let custom_sock = tmp
            .path()
            .join("watch-0123456789abcdef0123456789abcdef.sock");
        let custom_pipe = windows_pipe_name_for_path(&custom_sock);
        assert!(
            custom_pipe.starts_with("quotanap-0123456789abcdef0123456789abcdef-"),
            "unexpected custom pipe name: {custom_pipe}"
        );
        assert_eq!(
            custom_pipe.len(),
            "quotanap-".len() + 32 + 1 + 8,
            "expected 8-hex runtime dir suffix: {custom_pipe}"
        );
        assert_ne!(default_pipe, custom_pipe);

        let bare_sock = Path::new("watch-0123456789abcdef0123456789abcdef.sock");
        assert_eq!(
            windows_pipe_name_for_path(bare_sock),
            "quotanap-0123456789abcdef0123456789abcdef"
        );

        #[cfg(unix)]
        {
            let too_long = PathBuf::from(format!("/{}/watch.sock", "a".repeat(120)));
            let err = local_socket_name_for_path(&too_long).unwrap_err();
            assert!(
                err.to_string().contains("sun_path"),
                "unexpected error: {err:#}"
            );
        }
    }

    #[test]
    fn windows_pipe_name_for_path_is_invariant_across_runtime_dir_env() {
        if let Some(probe_path) = std::env::var_os("QUOTANAP_IPC_PROBE_PATH") {
            let pipe = windows_pipe_name_for_path(Path::new(&probe_path));
            println!("PIPE_NAME={pipe}");
            return;
        }

        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        fs::create_dir_all(&rt_dir).unwrap();
        let sock = rt_dir.join("watch-0123456789abcdef0123456789abcdef.sock");
        let expected = windows_pipe_name_for_path(&sock);

        let exe = std::env::current_exe().unwrap();
        let run_probe = |set_quotanap_rt: bool, set_xdg_rt: bool| -> String {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--exact",
                "ipc::tests::windows_pipe_name_for_path_is_invariant_across_runtime_dir_env",
                "--nocapture",
            ])
            .env("QUOTANAP_IPC_PROBE_PATH", &sock);
            if set_quotanap_rt {
                cmd.env("QUOTANAP_RUNTIME_DIR", &rt_dir);
            } else {
                cmd.env_remove("QUOTANAP_RUNTIME_DIR");
            }
            if set_xdg_rt {
                cmd.env("XDG_RUNTIME_DIR", tmp.path());
            } else {
                cmd.env_remove("XDG_RUNTIME_DIR");
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "probe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            stdout
                .lines()
                .find_map(|line| line.strip_prefix("PIPE_NAME="))
                .map(str::to_owned)
                .unwrap_or_else(|| panic!("missing PIPE_NAME= in probe output: {stdout}"))
        };

        assert_eq!(run_probe(false, false), expected);
        assert_eq!(run_probe(true, false), expected);
        assert_eq!(run_probe(false, true), expected);
    }

    #[test]
    fn query_watcher_sync_handles_eof_and_malformed_response_without_hanging() {
        let tmp = ipc_test_tempdir();
        let sock = tmp.path().join("watch-eof.sock");
        let listener = LocalIpcListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            // Connection 1: immediate EOF without writing
            let s1 = listener.accept().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&s1).read_line(&mut line);
            drop(s1);

            // Connection 2: malformed JSON
            let mut s2 = listener.accept().unwrap();
            let mut line2 = String::new();
            let _ = BufReader::new(&s2).read_line(&mut line2);
            let _ = s2.write_all(b"not-json\n");
            let _ = s2.flush();
        });

        let req = IpcRequest::Control {
            action: ControlAction::Status,
        };
        let eof_err = query_watcher_sync(&sock, &req, Duration::from_secs(2)).unwrap_err();
        assert!(
            eof_err.to_string().contains("without a response"),
            "unexpected EOF err: {eof_err:#}"
        );

        let bad_err = query_watcher_sync(&sock, &req, Duration::from_secs(2)).unwrap_err();
        assert!(
            bad_err.to_string().contains("invalid JSON response"),
            "unexpected malformed err: {bad_err:#}"
        );

        server.join().unwrap();
    }

    #[test]
    fn global_socket_recognized_and_per_repo_takes_precedence() {
        let tmp = ipc_test_tempdir();
        let rt_dir = tmp.path().join("rt");
        fs::create_dir_all(&rt_dir).unwrap();

        let repo_a = tmp.path().join("repo-a");
        let repo_a_sub = repo_a.join("src");
        let repo_b = tmp.path().join("repo-b");
        let repo_b_sub = repo_b.join("lib");
        let worktree = tmp.path().join("repo-wt");
        let worktree_sub = worktree.join("pkg");
        let non_git = tmp.path().join("scratch");

        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(&repo_a_sub).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();
        fs::create_dir_all(&repo_b_sub).unwrap();
        fs::create_dir_all(&worktree_sub).unwrap();
        // Git worktrees use a `.git` file pointing to the main repo's worktrees dir.
        fs::write(
            worktree.join(".git"),
            "gitdir: /tmp/fake-main/.git/worktrees/repo-wt\n",
        )
        .unwrap();
        fs::create_dir_all(&non_git).unwrap();

        assert!(!has_any_watcher_socket(&rt_dir));

        // Create global socket only.
        let global_sock = global_watch_socket_path(&rt_dir);
        fs::write(&global_sock, b"").unwrap();
        assert!(has_any_watcher_socket(&rt_dir));

        // All repos (including worktree) fall back to global socket.
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(repo_a_sub.to_str().unwrap()), &[]),
            Some(global_sock.clone())
        );
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(repo_b_sub.to_str().unwrap()), &[]),
            Some(global_sock.clone())
        );
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(worktree_sub.to_str().unwrap()), &[]),
            Some(global_sock.clone())
        );

        // Now add a per-repo socket for repo_a: repo_a must prefer its per-repo socket,
        // while repo_b and worktree still fall back to global_sock.
        let repo_a_sock = watch_socket_path(&rt_dir, &repo_a);
        fs::write(&repo_a_sock, b"").unwrap();

        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(repo_a_sub.to_str().unwrap()), &[]),
            Some(repo_a_sock)
        );
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(repo_b_sub.to_str().unwrap()), &[]),
            Some(global_sock.clone())
        );
        assert_eq!(
            discover_watcher_socket(&rt_dir, Some(worktree_sub.to_str().unwrap()), &[]),
            Some(global_sock)
        );

        // Verify resolve_git_repo_root for normal repo, worktree (.git file), and non-git dir.
        assert_eq!(
            resolve_git_repo_root(Some(repo_a_sub.to_str().unwrap()), &[]),
            Some(fs::canonicalize(&repo_a).unwrap())
        );
        assert_eq!(
            resolve_git_repo_root(Some(worktree_sub.to_str().unwrap()), &[]),
            Some(fs::canonicalize(&worktree).unwrap())
        );
        assert_eq!(
            resolve_git_repo_root(Some(non_git.to_str().unwrap()), &[]),
            None
        );
    }
}
