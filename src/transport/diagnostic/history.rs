use super::{NodeId, timestamp_ms, validate_directory_chain};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use veytrane_transport::identity::diagnostic_key;

const SLOTS: usize = 8;
const ROWS: usize = 256;
const DAY_MS: u64 = 86_400_000;
const MAX_FILE: u64 = 256 * 1024;
const SCHEMA: u32 = 1;
const MAX_ID: u64 = (1 << 53) - 1;
static WRITER: Mutex<Option<SyncSender<Entry>>> = Mutex::new(None);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicBool = AtomicBool::new(false);
static SESSION: AtomicU64 = AtomicU64::new(0);
static TRANSPORTS: LazyLock<Mutex<HashMap<(NodeId, usize), u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    Network,
    UdpBind,
    StunDns,
    StunProbe,
    Candidates,
    Signal,
    SignalDns,
    SignalTcp,
    SignalTls,
    Register,
    Heartbeat,
    Lookup,
    Punch,
    UdpSend,
    UdpReceive,
    Dial,
    Accept,
    Relay,
    Identity,
    Negotiation,
    HelloSent,
    HelloReceived,
    ReadySent,
    ReadyReceived,
    Authorization,
    Session,
    Transport,
    PortRotation,
    Republish,
    Recovery,
    Tunnel,
    Listener,
    ForwardWait,
    ForwardOpen,
    ForwardBridge,
    HttpProbe,
    Overflow,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cause {
    LookupTimeout,
    PunchTimeout,
    IncomingTimeout,
    IdentityFailed,
    ProtocolRejected,
    NegotiationTimeout,
    AuthorizationFailed,
    AuthorizationUnconfigured,
    ConnectionLost,
    LocalClose,
    PeerClose,
    TransportError,
    IdleTimeout,
    NoPath,
    UnknownService,
    ServiceBusy,
    TargetUnavailable,
    ServiceTimeout,
    ServiceUnauthorized,
    ServiceUnsupported,
    ServiceInvalidRequest,
    ServiceInternal,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Start,
    Ready,
    Failed,
    Timeout,
    Unavailable,
    Reconnecting,
    Waiting,
    Rejected,
    PacketLoss,
    Closed,
    Direct,
    Relay,
    Queued,
    Cancelled,
}

#[derive(Default, Clone, Copy, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Metrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<veytrane_transport::udp::AddressFamily>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_configured: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_error: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost_packets: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_packets: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry {
    id: u64,
    timestamp_ms: u64,
    peer: Option<u64>,
    generation: Option<u64>,
    connection_id: Option<u64>,
    stage: Stage,
    outcome: Outcome,
    metrics: Metrics,
}

pub(crate) fn begin_session() {
    SESSION.store(rand::random(), Ordering::Relaxed);
}

pub(crate) struct TransportLink(NodeId, usize);

pub(crate) fn track_transport(peer: NodeId, id: usize, generation: u64) -> TransportLink {
    if let Ok(mut transports) = TRANSPORTS.lock() {
        transports.insert((peer, id), generation);
    }
    TransportLink(peer, id)
}

impl Drop for TransportLink {
    fn drop(&mut self) {
        if let Ok(mut transports) = TRANSPORTS.lock() {
            transports.remove(&(self.0, self.1));
        }
    }
}

pub(crate) fn transport_generation(peer: NodeId, id: usize) -> Option<u64> {
    TRANSPORTS.lock().ok()?.get(&(peer, id)).copied()
}

pub(crate) fn peer_key(peer: NodeId) -> u64 {
    diagnostic_key(peer.as_bytes())
}

pub(crate) fn rule_key(rule: &str) -> u64 {
    diagnostic_key(rule.as_bytes())
}

pub(crate) fn connection_id(peer: NodeId, generation: u64) -> u64 {
    let mut input = Vec::from(peer.as_bytes().as_slice());
    input.extend_from_slice(&SESSION.load(Ordering::Relaxed).to_le_bytes());
    input.extend_from_slice(&generation.to_le_bytes());
    diagnostic_key(&input)
}

impl Entry {
    fn new(
        peer: Option<NodeId>,
        generation: Option<u64>,
        stage: Stage,
        outcome: Outcome,
        metrics: Metrics,
    ) -> Self {
        Self {
            id: 0,
            timestamp_ms: timestamp_ms() as u64,
            peer: peer.map(peer_key),
            generation,
            connection_id: peer
                .zip(generation)
                .map(|(peer, generation)| connection_id(peer, generation)),
            stage,
            outcome,
            metrics,
        }
    }
}

pub(crate) fn note(
    peer: Option<NodeId>,
    generation: Option<u64>,
    stage: Stage,
    outcome: Outcome,
    metrics: Metrics,
) {
    if super::enabled() {
        super::write_record(
            serde_json::json!({
                "ts_unix_ms": timestamp_ms(),
                "event": "network_stage",
                "peer": peer.map(|id| id.to_hex()),
                "generation": generation,
                "connection_id": peer.zip(generation).map(|(peer, generation)| connection_id(peer, generation)),
                "stage": stage,
                "outcome": outcome,
                "metrics": metrics
            })
            .to_string(),
        );
    }
    if let Ok(slot) = WRITER.lock()
        && let Some(sender) = slot.as_ref()
        && sender
            .try_send(Entry::new(peer, generation, stage, outcome, metrics))
            .is_err()
    {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Segment {
    schema: u32,
    entries: Vec<Entry>,
}

impl Segment {
    fn empty() -> Self {
        Self {
            schema: SCHEMA,
            entries: Vec::new(),
        }
    }

    fn rotate(&self, entry: &Entry) -> bool {
        self.entries.len() >= ROWS
            || self
                .entries
                .first()
                .is_some_and(|first| first.timestamp_ms / DAY_MS != entry.timestamp_ms / DAY_MS)
    }

    fn last_id(&self) -> u64 {
        self.entries.last().map_or(0, |entry| entry.id)
    }
}

fn slot_path(directory: &Path, index: usize) -> PathBuf {
    directory.join(format!("history-{index}.json"))
}

fn read_segment(path: &Path) -> io::Result<Option<Segment>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if crate::storage::atomic::regular_file(&metadata) => {
            if metadata.len() > MAX_FILE {
                return Ok(None);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Some(Segment::empty())),
        _ => return Err(io::Error::other("诊断历史文件不可用")),
    }
    let Ok(segment) = serde_json::from_slice::<Segment>(&fs::read(path)?) else {
        return Ok(None);
    };
    if segment.schema != SCHEMA
        || segment.entries.len() > ROWS
        || segment
            .entries
            .iter()
            .any(|entry| entry.id == 0 || entry.id >= MAX_ID)
        || !segment
            .entries
            .windows(2)
            .all(|pair| pair[0].id < pair[1].id)
    {
        return Ok(None);
    }
    Ok(Some(segment))
}

struct Store {
    directory: PathBuf,
    segment: Segment,
    slot: usize,
    next_id: u64,
    skipped: [bool; SLOTS],
}

pub(super) fn directory(root: &Path) -> io::Result<PathBuf> {
    let root = root.canonicalize()?;
    validate_directory_chain(&root)?;
    let directory = root.join("diagnostics");
    crate::storage::permissions::ensure_directory(&directory)?;
    Ok(directory)
}

impl Store {
    fn open(root: &Path) -> io::Result<Self> {
        let directory = directory(root)?;
        let mut store = Self {
            directory,
            segment: Segment::empty(),
            slot: 0,
            next_id: 1,
            skipped: [false; SLOTS],
        };
        for index in 0..SLOTS {
            let Some(segment) = read_segment(&slot_path(&store.directory, index))? else {
                store.skipped[index] = true;
                tracing::warn!(index, "跳过损坏的网络诊断历史分段");
                continue;
            };
            if segment.last_id() >= store.next_id {
                store.next_id = segment.last_id() + 1;
                store.slot = index;
                store.segment = segment;
            }
        }
        if store.skipped[store.slot] {
            store.slot = store.next_slot()?;
        }
        Ok(store)
    }

    fn next_slot(&self) -> io::Result<usize> {
        (1..=SLOTS)
            .map(|offset| (self.slot + offset) % SLOTS)
            .find(|index| !self.skipped[*index])
            .ok_or_else(|| io::Error::other("没有可写的诊断历史分段"))
    }

    fn push(&mut self, mut entry: Entry) -> io::Result<()> {
        if self.segment.rotate(&entry) {
            self.flush()?;
            self.slot = self.next_slot()?;
            self.segment = Segment::empty();
        }
        entry.id = self.next_id;
        self.next_id += 1;
        self.segment.entries.push(entry);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        validate_directory_chain(&self.directory)?;
        let path = loop {
            let path = slot_path(&self.directory, self.slot);
            if read_segment(&path)?.is_some() {
                break path;
            }
            self.skipped[self.slot] = true;
            self.slot = self.next_slot()?;
        };
        let bytes = serde_json::to_vec(&self.segment)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(io::Error::other("诊断历史超过单文件上限"));
        }
        veytrane_transport::atomic::write_bytes(&path, &bytes)?;
        Ok(())
    }

    fn run(mut self, receiver: Receiver<Entry>) -> io::Result<()> {
        let mut reported = 0;
        while let Ok(first) = receiver.recv() {
            self.push(first)?;
            let deadline = Instant::now() + Duration::from_millis(250);
            for _ in 1..ROWS {
                let Ok(entry) =
                    receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                else {
                    break;
                };
                self.push(entry)?;
            }
            let dropped = DROPPED.load(Ordering::Relaxed);
            if dropped > reported {
                self.push(Entry::new(
                    None,
                    None,
                    Stage::Overflow,
                    Outcome::Failed,
                    Metrics {
                        count: Some(dropped - reported),
                        ..Default::default()
                    },
                ))?;
                reported = dropped;
            }
            self.flush()?;
        }
        Ok(())
    }
}

pub(crate) struct Guard(Option<JoinHandle<()>>);

impl Drop for Guard {
    fn drop(&mut self) {
        WRITER
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(writer) = self.0.take() {
            let _ = writer.join();
        }
    }
}

pub(crate) fn start(root: &Path) -> Option<Guard> {
    let mut slot = WRITER.lock().ok()?;
    if slot.is_some() {
        return None;
    }
    let result = Store::open(root).and_then(|store| {
        let (sender, receiver) = mpsc::sync_channel(super::QUEUE_SIZE);
        let handle = std::thread::Builder::new()
            .name("network-history".into())
            .spawn(move || {
                if let Err(error) = store.run(receiver) {
                    FAILED.store(true, Ordering::Relaxed);
                    tracing::warn!(kind = ?error.kind(), "无法继续写入网络诊断历史");
                }
            })?;
        *slot = Some(sender);
        Ok(Guard(Some(handle)))
    });
    FAILED.store(result.is_err(), Ordering::Relaxed);
    DROPPED.store(0, Ordering::Relaxed);
    result
        .map_err(|error| tracing::warn!(kind = ?error.kind(), "网络诊断历史不可用"))
        .ok()
}

#[cfg(feature = "agent-base")]
pub(crate) fn status() -> serde_json::Value {
    serde_json::json!({
        "failed": FAILED.load(Ordering::Relaxed),
        "dropped": DROPPED.load(Ordering::Relaxed),
    })
}

#[cfg(any(feature = "agent-base", test))]
pub(crate) fn page(root: &Path, before: Option<u64>) -> io::Result<serde_json::Value> {
    if before.is_some_and(|cursor| !(1..=MAX_ID).contains(&cursor)) {
        return Err(io::Error::other("诊断历史游标无效"));
    }
    let directory = root.canonicalize()?.join("diagnostics");
    validate_directory_chain(&directory)?;
    let mut entries = Vec::new();
    let mut skipped = 0;
    for index in 0..SLOTS {
        let Some(segment) = read_segment(&slot_path(&directory, index))? else {
            skipped += 1;
            continue;
        };
        entries.extend(
            segment
                .entries
                .into_iter()
                .filter(|entry| entry.id < before.unwrap_or(MAX_ID)),
        );
    }
    entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.id));
    let more = entries.len() > ROWS;
    entries.truncate(ROWS);
    Ok(serde_json::json!({"entries":entries, "more":more, "skippedSegments":skipped}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn forwarding_uses_the_actual_transport_during_reconnect() {
        let peer = Identity::generate().node_id();
        let previous = track_transport(peer, 101, 1);
        let current = track_transport(peer, 102, 2);
        assert_eq!(transport_generation(peer, 101), Some(1));
        assert_eq!(transport_generation(peer, 102), Some(2));
        drop(previous);
        assert_eq!(transport_generation(peer, 101), None);
        assert_eq!(transport_generation(peer, 102), Some(2));
        drop(current);
        assert_eq!(transport_generation(peer, 102), None);
    }

    #[test]
    fn damaged_segments_survive_restart_and_rotation_without_hiding_healthy_entries() {
        let scope = super::super::tests::TestScope::new("history-damaged");
        let root = scope.path("node");
        crate::storage::permissions::ensure_directory(&root).unwrap();
        let directory = directory(&root).unwrap();
        let broken = slot_path(&directory, 0);
        fs::write(&broken, b"{").unwrap();
        let mut store = Store::open(&root).unwrap();
        for day in 1..=SLOTS as u64 + 1 {
            let mut entry = Entry::new(
                None,
                None,
                Stage::Signal,
                Outcome::Ready,
                Metrics::default(),
            );
            entry.timestamp_ms = day * DAY_MS;
            store.push(entry).unwrap();
        }
        store.flush().unwrap();
        assert_eq!(fs::read(&broken).unwrap(), b"{");
        let page = page(&root, None).unwrap();
        assert_eq!(page["skippedSegments"], 1);
        assert_eq!(page["entries"].as_array().unwrap().len(), SLOTS - 1);
        let mut restarted = Store::open(&root).unwrap();
        assert_eq!(restarted.next_id, SLOTS as u64 + 2);
        let newly_broken = slot_path(&directory, restarted.slot);
        fs::write(&newly_broken, b"truncated").unwrap();
        restarted.flush().unwrap();
        assert_eq!(fs::read(newly_broken).unwrap(), b"truncated");
        for index in 1..SLOTS {
            fs::write(slot_path(&directory, index), b"{").unwrap();
        }
        assert!(Store::open(&root).is_err());
    }

    #[test]
    fn history_is_private_rotates_by_date_and_count_and_resumes_after_restart() {
        let scope = super::super::tests::TestScope::new("history");
        let root = scope.path("node");
        crate::storage::permissions::ensure_directory(&root).unwrap();
        let peer = Identity::generate().node_id();
        let mut store = Store::open(&root).unwrap();
        for index in 0..=ROWS {
            let mut entry = Entry::new(
                Some(peer),
                Some(1),
                Stage::Authorization,
                Outcome::Failed,
                Metrics::default(),
            );
            entry.timestamp_ms = DAY_MS;
            store.push(entry).unwrap();
            if index == ROWS {
                assert_eq!(store.slot, 1);
            }
        }
        store.flush().unwrap();
        let mut restarted = Store::open(&root).unwrap();
        assert_eq!(restarted.next_id, ROWS as u64 + 2);
        restarted
            .push(Entry::new(
                None,
                None,
                Stage::Signal,
                Outcome::Ready,
                Metrics::default(),
            ))
            .unwrap();
        assert_eq!(restarted.slot, 2);
        restarted.flush().unwrap();
        let latest = page(&root, None).unwrap();
        assert_eq!(latest["more"], true);
        assert!(!latest.to_string().contains(&peer.to_hex()));
        assert_eq!(latest["entries"][0]["stage"], "signal");
        assert_eq!(
            latest["entries"][1]["connectionId"],
            latest["entries"][2]["connectionId"]
        );
        assert_eq!(
            page(&root, Some(3)).unwrap()["entries"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}
