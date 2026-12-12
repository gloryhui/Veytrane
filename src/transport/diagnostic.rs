pub(crate) mod history;
pub mod options;
use super::live_log::{Level, record};
use crate::identity::NodeId;
use crate::nat::punch::PunchToken;
use history::{Metrics, Outcome, Stage, note};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_RECORDS: u64 = 4096;
const MAX_SECONDS: u64 = 3600;

struct Sink {
    file: File,
    deadline: Instant,
    bytes: u64,
    records: u64,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CaptureEnd {
    Stopped,
    Deadline,
    RecordLimit,
    ByteLimit,
    WriteFailed,
}

#[derive(serde::Serialize)]
struct CaptureReport {
    reason: CaptureEnd,
    records: u64,
    bytes: u64,
}

impl Sink {
    fn write(&mut self, line: &str) -> Result<(), CaptureEnd> {
        if Instant::now() >= self.deadline {
            return Err(CaptureEnd::Deadline);
        }
        let length = line.len() as u64 + 1;
        if self.records >= MAX_RECORDS {
            return Err(CaptureEnd::RecordLimit);
        }
        if self.bytes.saturating_add(length) > MAX_BYTES {
            return Err(CaptureEnd::ByteLimit);
        }
        if self.file.write_all(line.as_bytes()).is_err()
            || self.file.write_all(b"\n").is_err()
            || self.file.flush().is_err()
        {
            return Err(CaptureEnd::WriteFailed);
        }
        self.bytes += length;
        self.records += 1;
        Ok(())
    }

    fn drain(&mut self, receiver: &mpsc::Receiver<String>, lost: &AtomicU64) -> CaptureEnd {
        let mut reported = 0;
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let line = match receiver.recv_timeout(remaining) {
                Ok(line) => line,
                Err(mpsc::RecvTimeoutError::Timeout) => return CaptureEnd::Deadline,
                Err(mpsc::RecvTimeoutError::Disconnected) => return CaptureEnd::Stopped,
            };
            let total = lost.load(Ordering::Relaxed);
            if total > reported {
                if let Err(reason) = self.write(&format!(
                    r#"{{"ts_unix_ms":{},"event":"diagnostic_overflow","dropped":{total}}}"#,
                    timestamp_ms()
                )) {
                    lost.fetch_add(1, Ordering::Relaxed);
                    return reason;
                }
                reported = total;
            }
            if let Err(reason) = self.write(&line) {
                lost.fetch_add(1, Ordering::Relaxed);
                return reason;
            }
            if self.records == MAX_RECORDS {
                return CaptureEnd::RecordLimit;
            }
            if self.bytes == MAX_BYTES {
                return CaptureEnd::ByteLimit;
            }
        }
    }
}

const QUEUE_SIZE: usize = 512;

struct Capture {
    sender: SyncSender<String>,
    writer: JoinHandle<CaptureReport>,
    deadline: Instant,
    dropped: Arc<AtomicU64>,
    #[cfg(feature = "agent-base")]
    managed_file: Option<String>,
}

impl Capture {
    fn start(mut sink: Sink) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<String>(QUEUE_SIZE);
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = dropped.clone();
        let deadline = sink.deadline;
        let writer = std::thread::Builder::new()
            .name("network-diagnostics".into())
            .spawn(move || {
                let reason = sink.drain(&receiver, &lost);
                lost.fetch_add(
                    receiver.try_iter().take(QUEUE_SIZE).count() as u64,
                    Ordering::Relaxed,
                );
                if reason == CaptureEnd::WriteFailed {
                    tracing::warn!("网络诊断写入失败，已停止采集");
                }
                CaptureReport {
                    reason,
                    records: sink.records,
                    bytes: sink.bytes,
                }
            })?;
        Ok(Self {
            sender,
            writer,
            deadline,
            dropped,
            #[cfg(feature = "agent-base")]
            managed_file: None,
        })
    }

    fn active(&self) -> bool {
        Instant::now() < self.deadline && !self.writer.is_finished()
    }

    fn finish(self) -> serde_json::Value {
        drop(self.sender);
        let report = self.writer.join().unwrap_or(CaptureReport {
            reason: CaptureEnd::WriteFailed,
            records: 0,
            bytes: 0,
        });
        let mut status = serde_json::json!(report);
        status["active"] = false.into();
        status["remainingSeconds"] = 0.into();
        status["dropped"] = self.dropped.load(Ordering::Relaxed).into();
        #[cfg(feature = "agent-base")]
        {
            status["file"] = self.managed_file.into();
        }
        status
    }
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);
static LAST_CAPTURE: Mutex<Option<serde_json::Value>> = Mutex::new(None);
static CONTROL: Mutex<()> = Mutex::new(());

pub fn stop() {
    let _control = CONTROL.lock().unwrap_or_else(|error| error.into_inner());
    let capture = CAPTURE.lock().ok().and_then(|mut slot| slot.take());
    if let Some(capture) = capture {
        let report = capture.finish();
        *LAST_CAPTURE.lock().unwrap_or_else(|error| error.into_inner()) = Some(report);
    }
}

pub struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        stop();
    }
}

/// Create a private, new diagnostic file and start its fixed deadline.
///
/// Existing paths are rejected so a symlink, reparse point or loosely protected
/// file cannot be reused accidentally.
pub fn configure(path: &Path, seconds: u64) -> io::Result<()> {
    let _control = CONTROL
        .lock()
        .map_err(|_| io::Error::other("diagnostic log state is unavailable"))?;
    configure_locked(path, seconds)
}

fn configure_locked(path: &Path, seconds: u64) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "diagnostic log path must be absolute",
        ));
    }
    if seconds == 0 || seconds > MAX_SECONDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("diagnostic seconds must be in 1..={MAX_SECONDS}"),
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "diagnostic log path must have a parent directory",
        )
    })?;
    validate_directory_chain(parent)?;
    if enabled() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "diagnostic log is already configured",
        ));
    }
    let file = open_new_private(path)?;
    let configured = Sink {
        file,
        deadline: Instant::now() + Duration::from_secs(seconds),
        bytes: 0,
        records: 0,
    };
    let capture = Capture::start(configured)?;
    let previous = CAPTURE
        .lock()
        .map_err(|_| io::Error::other("diagnostic log state is unavailable"))?
        .replace(capture);
    if let Some(previous) = previous {
        previous.finish();
    }
    Ok(())
}

#[cfg(feature = "agent-base")]
pub(crate) fn capture_status() -> serde_json::Value {
    let mut slot = CAPTURE.lock().unwrap_or_else(|error| error.into_inner());
    if slot
        .as_ref()
        .is_some_and(|capture| capture.writer.is_finished())
        && let Some(capture) = slot.take()
    {
        *LAST_CAPTURE.lock().unwrap_or_else(|error| error.into_inner()) = Some(capture.finish());
    }
    let Some(capture) = slot.as_ref() else {
        return LAST_CAPTURE
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .unwrap_or_else(|| {
                serde_json::json!({"active": false, "remainingSeconds": 0, "dropped": 0})
            });
    };
    let active = capture.active();
    let remaining = capture.deadline.saturating_duration_since(Instant::now());
    serde_json::json!({
        "active": active,
        "file": capture.managed_file,
        "remainingSeconds": if active { remaining.as_millis().div_ceil(1000) } else { 0 },
        "dropped": capture.dropped.load(Ordering::Relaxed)
    })
}

#[cfg(feature = "agent-base")]
pub(crate) fn start_managed(root: &Path, seconds: u64) -> Result<serde_json::Value, String> {
    let _control = CONTROL.lock().map_err(|_| "诊断状态不可用")?;
    if !(1..=MAX_SECONDS).contains(&seconds) {
        return Err("诊断时长必须在 1 到 3600 秒之间".into());
    }
    if enabled() {
        return Err("正在采集网络诊断".into());
    }
    let directory = history::directory(root).map_err(|_| "私有诊断目录不可用")?;
    let mut files = 0;
    for entry in std::fs::read_dir(&directory).map_err(|_| "无法读取私有诊断目录")? {
        let name = entry.map_err(|_| "无法读取诊断文件名")?.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("capture-") && name.ends_with(".jsonl") {
            files += 1;
            if files >= 8 {
                return Err("已有 8 份详细诊断，请先移走 diagnostics 目录中的旧采集文件".into());
            }
        }
    }
    let name = format!("capture-{}-{:08x}.jsonl", timestamp_ms(), rand::random::<u32>());
    configure_locked(&directory.join(&name), seconds).map_err(|_| "无法创建私有诊断文件")?;
    if let Some(capture) = CAPTURE.lock().map_err(|_| "诊断状态不可用")?.as_mut() {
        capture.managed_file = Some(name);
    }
    startup(seconds);
    Ok(capture_status())
}

fn validate_directory_chain(path: &Path) -> io::Result<()> {
    for current in path.ancestors() {
        let metadata = std::fs::symlink_metadata(current)?;
        if metadata.file_type().is_symlink()
            || crate::storage::atomic::is_reparse(&metadata)
            || !metadata.is_dir()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "diagnostic log parent chain must contain only normal directories",
            ));
        }
    }
    Ok(())
}

fn open_new_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(windows)]
    protect_current_user(path)?;
    Ok(file)
}

#[cfg(windows)]
fn protect_current_user(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
    };

    let descriptor = crate::storage::permissions::windows::Descriptor::new(false)?;
    let text: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if text[..text.len() - 1].contains(&0) {
        return Err(io::Error::other("diagnostic log path contains NUL"));
    }
    let result = unsafe {
        SetFileSecurityW(
            text.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor.pointer(),
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn write_record(line: String) {
    if let Ok(slot) = CAPTURE.lock()
        && let Some(active) = slot.as_ref().filter(|capture| capture.active())
        && active.sender.try_send(line).is_err()
    {
        active.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn enabled() -> bool {
    CAPTURE
        .lock()
        .is_ok_and(|slot| slot.as_ref().is_some_and(Capture::active))
}

pub(crate) fn timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn token_digest(token: &PunchToken) -> String {
    hex::encode(&Sha256::digest(token.as_bytes())[..6])
}

fn optional_peer(peer: Option<NodeId>) -> String {
    peer.map_or_else(|| "null".to_owned(), |peer| format!("\"{}\"", peer.to_hex()))
}

fn optional_generation(generation: Option<u64>) -> String {
    generation.map_or_else(|| "null".to_owned(), |value| value.to_string())
}

fn optional_addr(addr: Option<SocketAddr>) -> String {
    addr.map_or_else(|| "null".to_owned(), |addr| format!("\"{addr}\""))
}

fn format_candidates(candidates: &[SocketAddr]) -> String {
    candidates
        .iter()
        .map(|candidate| format!("\"{candidate}\""))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn startup(max_seconds: u64) {
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"diagnostic_start","schema":2,"os":"{}","arch":"{}","version":"{}","max_seconds":{},"max_bytes":{},"max_records":{}}}"#,
        timestamp_ms(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        env!("CARGO_PKG_VERSION"),
        max_seconds.min(MAX_SECONDS),
        MAX_BYTES,
        MAX_RECORDS
    ));
}

pub(crate) fn socket_error(operation: &'static str, error: &io::Error, packet_loss: bool) {
    note(
        None,
        None,
        if operation.starts_with("send") {
            Stage::UdpSend
        } else {
            Stage::UdpReceive
        },
        if packet_loss {
            Outcome::PacketLoss
        } else {
            Outcome::Failed
        },
        Metrics {
            os_error: error.raw_os_error(),
            ..Default::default()
        },
    );
    record(
        None,
        None,
        if packet_loss {
            Level::Warn
        } else {
            Level::Error
        },
        format_args!(
            "QUIC UDP {operation} · {:?} · OS {:?}{}",
            error.kind(),
            error.raw_os_error(),
            if packet_loss {
                " · 按单包丢失处理"
            } else {
                ""
            }
        ),
    );
}

pub fn punch_send_ok(local: Option<SocketAddr>, token: &PunchToken, target: SocketAddr) {
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"punch_send","outcome":"ok","local":{},"token_sha256_12":"{}","target":"{}"}}"#,
        timestamp_ms(),
        optional_addr(local),
        token_digest(token),
        target
    ));
}

pub fn punch_send_error(
    local: Option<SocketAddr>,
    token: &PunchToken,
    target: SocketAddr,
    error: &io::Error,
) {
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"punch_send","outcome":"failed","local":{},"token_sha256_12":"{}","target":"{}","error_kind":"{:?}","os_error":{}}}"#,
        timestamp_ms(),
        optional_addr(local),
        token_digest(token),
        target,
        error.kind(),
        error.raw_os_error().map_or_else(|| "null".to_owned(), |code| code.to_string())
    ));
}

#[allow(clippy::too_many_arguments)]
pub fn punch_recv(
    local: Option<SocketAddr>,
    token: &PunchToken,
    source: SocketAddr,
    outcome: &'static str,
    peer: Option<NodeId>,
    generation: Option<u64>,
    reason: Option<&'static str>,
) {
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"punch_recv","outcome":"{}","local":{},"token_sha256_12":"{}","source":"{}","peer":{},"generation":{},"reason":{}}}"#,
        timestamp_ms(),
        outcome,
        optional_addr(local),
        token_digest(token),
        source,
        optional_peer(peer),
        optional_generation(generation),
        reason.map_or_else(|| "null".to_owned(), |reason| format!("\"{reason}\""))
    ));
}

pub fn punch_claim(
    local: Option<SocketAddr>,
    source: SocketAddr,
    outcome: &'static str,
    peer: Option<NodeId>,
    generation: Option<u64>,
    active_authorizations: usize,
) {
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"punch_claim","outcome":"{}","local":{},"source":"{}","peer":{},"generation":{},"active_authorizations":{}}}"#,
        timestamp_ms(),
        outcome,
        optional_addr(local),
        source,
        optional_peer(peer),
        optional_generation(generation),
        active_authorizations
    ));
}

#[allow(clippy::too_many_arguments)]
pub fn punch_watch_register(
    local: Option<SocketAddr>,
    token: &PunchToken,
    id: Option<u64>,
    peer: Option<NodeId>,
    generation: u64,
    succeeded: bool,
) {
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"punch_watch_register","outcome":"{}","local":{},"token_sha256_12":"{}","watch_id":{},"peer":{},"generation":{}}}"#,
        timestamp_ms(),
        if succeeded { "ok" } else { "failed" },
        optional_addr(local),
        token_digest(token),
        id.map_or_else(|| "null".to_owned(), |id| id.to_string()),
        optional_peer(peer),
        generation
    ));
}

#[allow(clippy::too_many_arguments)]
pub fn punch_watch_drop(
    local: Option<SocketAddr>,
    token: &PunchToken,
    id: u64,
    peer: Option<NodeId>,
    generation: u64,
) {
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"punch_watch_drop","local":{},"token_sha256_12":"{}","watch_id":{},"peer":{},"generation":{}}}"#,
        timestamp_ms(),
        optional_addr(local),
        token_digest(token),
        id,
        optional_peer(peer),
        generation
    ));
}

pub fn session_attempt_path(
    peer: NodeId,
    generation: u64,
    route_kind: &'static str,
    route: u64,
    local: SocketAddr,
    candidates: &[SocketAddr],
) {
    record(
        Some(peer),
        Some(generation),
        Level::Info,
        format_args!("信令候选用于路径 #{route} · {local} · {candidates:?}"),
    );
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"session_attempt","peer":"{}","generation":{},"connection_id":{},"route_kind":"{}","route":{},"local":"{}","candidates":[{}]}}"#,
        timestamp_ms(),
        peer.to_hex(),
        generation,
        history::connection_id(peer, generation),
        route_kind,
        route,
        local,
        format_candidates(candidates)
    ));
}

pub(crate) struct QuicAttempt {
    peer: NodeId,
    generation: u64,
    route: Option<u64>,
    operation: &'static str,
    local: Option<SocketAddr>,
    remote: Option<SocketAddr>,
    started: Instant,
    finished: bool,
}

impl QuicAttempt {
    pub(crate) fn start(
        peer: NodeId,
        generation: u64,
        route: impl Into<Option<u64>>,
        operation: &'static str,
        local: Option<SocketAddr>,
        remote: Option<SocketAddr>,
    ) -> Self {
        let attempt = Self {
            peer,
            generation,
            route: route.into(),
            operation,
            local,
            remote,
            started: Instant::now(),
            finished: false,
        };
        session_quic(&attempt, Outcome::Start, None);
        attempt
    }

    pub(crate) fn finish(mut self, success: bool) {
        self.finished = true;
        if success {
            session_quic(&self, Outcome::Ready, None);
        } else {
            session_quic(&self, Outcome::Failed, Some(history::Cause::TransportError));
        }
    }

    pub(crate) fn finish_dial<Transport>(
        mut self,
        result: &Result<crate::error::Result<Transport>, tokio::time::error::Elapsed>,
    ) {
        self.finished = true;
        let (outcome, cause) = match result {
            Ok(Ok(_)) => (Outcome::Ready, None),
            Ok(Err(crate::error::Error::Identity(_))) => {
                (Outcome::Failed, Some(history::Cause::IdentityFailed))
            }
            Ok(Err(crate::error::Error::Protocol(_))) => {
                (Outcome::Failed, Some(history::Cause::ProtocolRejected))
            }
            Ok(Err(_)) => (Outcome::Failed, Some(history::Cause::TransportError)),
            Err(_) => (Outcome::Timeout, None),
        };
        session_quic(&self, outcome, cause);
    }
}

impl Drop for QuicAttempt {
    fn drop(&mut self) {
        if !self.finished {
            session_quic(self, Outcome::Cancelled, None);
        }
    }
}

fn session_quic(attempt: &QuicAttempt, result: Outcome, cause: Option<history::Cause>) {
    let QuicAttempt {
        peer,
        generation,
        route,
        operation,
        local,
        remote,
        ..
    } = *attempt;
    let (stage, operation_label) = match operation {
        "dial" => (Stage::Dial, "出站"),
        "accept" => (Stage::Accept, "入站"),
        "relay_wait" => (Stage::Relay, "等待中继"),
        "relay_prepare" => (Stage::Relay, "准备中继"),
        _ => (Stage::Transport, operation),
    };
    let (level, phase, outcome) = match result {
        Outcome::Start => (Level::Info, "开始", "start"),
        Outcome::Ready => (Level::Info, "已就绪", "ready"),
        Outcome::Timeout => (Level::Warn, "超时", "timeout"),
        Outcome::Cancelled => (Level::Info, "已取消", "cancelled"),
        _ => (Level::Warn, "失败", "failed"),
    };
    note(
        Some(peer),
        Some(generation),
        stage,
        result,
        Metrics {
            route,
            cause,
            elapsed_ms: (result != Outcome::Start)
                .then(|| attempt.started.elapsed().as_millis() as u64),
            family: remote.map(crate::net::AddressFamily::of),
            ..Default::default()
        },
    );
    record(
        Some(peer),
        Some(generation),
        level,
        format_args!(
            "QUIC {operation_label} · {phase} · {} · 本地 {} · 对端 {}",
            route.map_or_else(|| "IP 直连".to_owned(), |number| format!("路径 #{number}")),
            local.map_or_else(|| "未记录".to_owned(), |addr| addr.to_string()),
            remote.map_or_else(|| "未记录".to_owned(), |addr| addr.to_string()),
        ),
    );
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"session_quic","peer":"{}","generation":{},"connection_id":{},"route":{},"operation":"{}","outcome":"{}","local":{},"remote":{}}}"#,
        timestamp_ms(),
        peer.to_hex(),
        generation,
        history::connection_id(peer, generation),
        optional_generation(route),
        operation,
        outcome,
        optional_addr(local),
        optional_addr(remote)
    ));
}

#[allow(clippy::too_many_arguments)]
pub fn session_winner(
    peer: NodeId,
    generation: u64,
    route: u64,
    route_kind: &'static str,
    local: Option<SocketAddr>,
    remote: SocketAddr,
    path_kind: &'static str,
) {
    record(
        Some(peer),
        Some(generation),
        Level::Info,
        format_args!(
            "QUIC 选用路径 #{route} · {} · {} → {remote}",
            if path_kind == "relay" {
                "中继"
            } else {
                "直连"
            },
            local.map_or_else(|| "未记录".to_owned(), |addr| addr.to_string()),
        ),
    );
    if !enabled() {
        return;
    }
    write_record(format!(
        r#"{{"ts_unix_ms":{},"event":"session_winner","peer":"{}","generation":{},"connection_id":{},"route":{},"route_kind":"{}","local":{},"remote":"{}","path_kind":"{}"}}"#,
        timestamp_ms(),
        peer.to_hex(),
        generation,
        history::connection_id(peer, generation),
        route,
        route_kind,
        optional_addr(local),
        remote,
        path_kind
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_SCOPE: AtomicU64 = AtomicU64::new(0);

    pub(super) struct TestScope {
        root: PathBuf,
    }

    impl TestScope {
        pub(super) fn new(name: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let sequence = NEXT_SCOPE.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "p2p-file-diagnostic-{name}-{}-{nonce}-{sequence}",
                std::process::id()
            ));
            crate::storage::permissions::ensure_directory(&root).unwrap();
            Self { root }
        }

        pub(super) fn path(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }
    }

    impl Drop for TestScope {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn local_sink(scope: &TestScope, name: &str, deadline: Instant) -> (Sink, PathBuf) {
        let path = scope.path(name);
        let file = open_new_private(&path).unwrap();
        (
            Sink {
                file,
                deadline,
                bytes: 0,
                records: 0,
            },
            path,
        )
    }

    #[test]
    fn capture_drains_queued_records_and_reports_overflow() {
        let scope = TestScope::new("async-sink");
        let (sink, path) = local_sink(
            &scope,
            "queued.jsonl",
            Instant::now() + Duration::from_secs(30),
        );
        let capture = Capture::start(sink).unwrap();
        capture.dropped.store(3, Ordering::Relaxed);
        capture
            .sender
            .try_send(r#"{"event":"ready"}"#.into())
            .unwrap();
        let report = capture.finish();
        assert_eq!(report["reason"], "stopped");
        assert_eq!(report["records"], 2);
        assert_eq!(report["dropped"], 3);
        let lines = std::fs::read_to_string(path).unwrap();
        let entries: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries[0]["dropped"], 3);
        assert_eq!(entries[1]["event"], "ready");
    }

    #[cfg(feature = "agent-base")]
    #[test]
    fn managed_capture_has_a_private_fixed_location_and_stops_without_restarting() {
        let scope = TestScope::new("managed");
        let _guard = CaptureGuard;
        assert!(start_managed(&scope.root, 0).is_err());
        assert!(start_managed(&scope.root, MAX_SECONDS + 1).is_err());
        let status = start_managed(&scope.root, 30).unwrap();
        assert_eq!(status["active"], true);
        assert!(start_managed(&scope.root, 30).is_err());
        let name = status["file"].as_str().unwrap();
        assert!(name.starts_with("capture-") && name.ends_with(".jsonl"));
        assert_eq!(Path::new(name).components().count(), 1);
        stop();
        let report = capture_status();
        assert_eq!(report["active"], false);
        assert_eq!(report["reason"], "stopped");
        assert_eq!(report["file"], name);
        assert!(report["records"].as_u64().unwrap() >= 1);
        let path = scope.path("diagnostics").join(name);
        let lines = std::fs::read_to_string(&path).unwrap();
        assert!(lines.contains("\"diagnostic_start\""));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        for index in 1..8 {
            let path = scope.path(&format!("diagnostics/capture-{index}.jsonl"));
            open_new_private(&path).unwrap();
        }
        assert!(start_managed(&scope.root, 30).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), lines);
    }

    #[test]
    fn local_sink_stops_at_each_hard_limit() {
        let scope = TestScope::new("sink-limits");
        let line = r#"{"event":"limit-test"}"#;

        let (mut expired, _) = local_sink(
            &scope,
            "deadline.jsonl",
            Instant::now() - Duration::from_secs(1),
        );
        assert_eq!(expired.write(line), Err(CaptureEnd::Deadline));
        assert_eq!(expired.file.metadata().unwrap().len(), 0);

        let (mut records, _) = local_sink(
            &scope,
            "records.jsonl",
            Instant::now() + Duration::from_secs(30),
        );
        records.records = MAX_RECORDS - 1;
        records.write(line).unwrap();
        let written = records.file.metadata().unwrap().len();
        assert_eq!(records.write(line), Err(CaptureEnd::RecordLimit));
        assert_eq!(records.file.metadata().unwrap().len(), written);
        assert_eq!(records.records, MAX_RECORDS);

        let (mut bytes, _) = local_sink(
            &scope,
            "bytes.jsonl",
            Instant::now() + Duration::from_secs(30),
        );
        let line_len = line.len() as u64 + 1;
        bytes.bytes = MAX_BYTES - line_len;
        bytes.write(line).unwrap();
        let written = bytes.file.metadata().unwrap().len();
        assert_eq!(bytes.write(line), Err(CaptureEnd::ByteLimit));
        assert_eq!(bytes.file.metadata().unwrap().len(), written);
        assert_eq!(bytes.bytes, MAX_BYTES);
        let (mut broken, path) = local_sink(
            &scope,
            "write-failed.jsonl",
            Instant::now() + Duration::from_secs(30),
        );
        broken.file = File::open(path).unwrap();
        let capture = Capture::start(broken).unwrap();
        capture.sender.send(line.into()).unwrap();
        let report = capture.finish();
        assert_eq!(report["reason"], "write_failed");
        assert_eq!(report["records"], 0);
        assert_eq!(report["dropped"], 1);
    }

    #[test]
    fn token_digest_is_short_hex_and_not_the_raw_token() {
        let raw = [0xab; 16];
        let token = PunchToken::from_bytes(raw);
        let digest = token_digest(&token);

        assert_eq!(digest.len(), 12);
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(digest, hex::encode(raw));
        assert_ne!(digest, token.to_string());
    }

    #[test]
    fn private_file_rejects_existing_path_and_writes_parseable_jsonl() {
        let scope = TestScope::new("private-jsonl");
        let path = scope.path("events.jsonl");
        let file = open_new_private(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            open_new_private(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );

        let mut sink = Sink {
            file,
            deadline: Instant::now() + Duration::from_secs(30),
            bytes: 0,
            records: 0,
        };
        sink.write(r#"{"event":"local_sink","value":7}"#).unwrap();
        drop(sink);

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 1);
        let parsed: serde_json::Value = serde_json::from_str(contents.trim_end()).unwrap();
        assert_eq!(parsed["event"], "local_sink");
        assert_eq!(parsed["value"], 7);
    }
}
