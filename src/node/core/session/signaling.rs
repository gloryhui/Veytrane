use super::*;
use crate::discovery::signal::DEFAULT_HEARTBEAT_INTERVAL;

pub(super) struct Heartbeat {
    last_pong: time::Instant,
    timeout: Duration,
}

impl Heartbeat {
    pub(super) fn new() -> Self {
        Self {
            last_pong: time::Instant::now(),
            timeout: DEFAULT_HEARTBEAT_INTERVAL * 2 + Duration::from_secs(30),
        }
    }

    pub(super) fn registered(&mut self) {
        self.last_pong = time::Instant::now();
    }

    #[cfg(test)]
    pub(super) fn set_test_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub(super) async fn receive(
        &mut self,
        client: Option<&mut SignalingClient>,
        generation: u64,
    ) -> Result<SignalMessage> {
        let Some(client) = client else {
            return std::future::pending().await;
        };
        tokio::select! {
            biased;
            _ = time::sleep_until(self.last_pong + self.timeout) => {
                note(
                    None,
                    Some(generation),
                    Stage::Heartbeat,
                    Outcome::Timeout,
                    Metrics {
                        inbound: Some(true),
                        elapsed_ms: Some(self.last_pong.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                Err(Error::Discovery("信令心跳响应超时".into()))
            }
            message = client.next_event() => {
                if matches!(message, Ok(SignalMessage::Pong)) {
                    self.last_pong = time::Instant::now();
                    note(
                        None,
                        Some(generation),
                        Stage::Heartbeat,
                        Outcome::Ready,
                        Metrics {
                            inbound: Some(true),
                            ..Default::default()
                        },
                    );
                }
                message
            }
        }
    }
}

pub(super) fn enqueue_pending_lookups(
    peers: &PeerRegistry,
    queued_lookups: &mut VecDeque<(NodeId, u64)>,
) {
    for pending in peers.pending_peers() {
        if !queued_lookups.contains(&pending) {
            queued_lookups.push_back(pending);
        }
    }
}

pub(super) async fn schedule_reconnect(
    events: &SessionEvents,
    attempt: &mut u32,
    sleep: &mut Option<Pin<Box<Sleep>>>,
    detail: String,
) {
    let jitter = i32::from(rand::random::<u16>() % 401) - 200;
    let delay = reconnect_delay(*attempt, jitter);
    *attempt = attempt.saturating_add(1);
    *sleep = Some(Box::pin(time::sleep(delay)));
    let _ = events
        .send(SessionEvent::Diagnostic(format!(
            "信令已断开，将在 {:.1} 秒后重试：{detail}",
            delay.as_secs_f32()
        )))
        .await;
    emit_lifecycle(
        events,
        NetworkLifecycle::ReconnectingSignal {
            attempt: *attempt,
            delay,
        },
    )
    .await;
}

pub(super) fn is_current_signal_generation(current: u64, result_generation: u64) -> bool {
    current == result_generation
}

pub(super) fn request_peer_lookup(
    client: &SignalingClient,
    peer: NodeId,
    generation: u64,
    recovery: &mut HashMap<NodeId, RecoveryNetwork>,
) -> Result<()> {
    let started = time::Instant::now();
    match recovery.get_mut(&peer) {
        Some(entry) if !entry.network.local_candidates.is_empty() => {
            let candidates = &entry.network.local_candidates;
            let result = client.request_peer_candidates(peer, generation, Some(candidates));
            note(
                Some(peer),
                Some(generation),
                Stage::Republish,
                if result.is_ok() {
                    Outcome::Queued
                } else {
                    Outcome::Failed
                },
                Metrics {
                    route: Some(entry.route),
                    count: Some(candidates.len() as u64),
                    elapsed_ms: Some(started.elapsed().as_millis() as u64),
                    ..Default::default()
                },
            );
            if result.is_ok() {
                entry.last_published = Some(time::Instant::now());
                let addresses = candidates
                    .iter()
                    .map(|candidate| candidate.addr)
                    .collect::<Vec<_>>();
                record_log(
                    Some(peer),
                    Some(generation),
                    LogLevel::Info,
                    format_args!(
                        "恢复候选已交给信令发送队列 · 路径 #{} · {addresses:?}",
                        entry.route
                    ),
                );
            }
            result
        }
        _ => {
            let result = client.request_peer_candidates(peer, generation, None);
            note(
                Some(peer),
                Some(generation),
                Stage::Lookup,
                if result.is_ok() {
                    Outcome::Queued
                } else {
                    Outcome::Failed
                },
                Metrics {
                    elapsed_ms: Some(started.elapsed().as_millis() as u64),
                    ..Default::default()
                },
            );
            result
        }
    }
}

pub(super) fn start_signal_connect(
    identity: &Identity,
    target: (&str, Option<&crate::discovery::signal_tls::SignalTlsClient>),
    candidates: &[Candidate],
    generation: u64,
    inputs: mpsc::Sender<SessionInput>,
    task: &mut Option<tokio::task::AbortHandle>,
    tasks: &mut JoinSet<()>,
) {
    if target.0.trim().is_empty() {
        return;
    }
    let identity = identity.clone();
    let signal_server = target.0.to_owned();
    let signal_tls = target.1.cloned();
    let candidates = candidates.to_vec();
    *task = Some(tasks.spawn(async move {
        let candidate_count = candidates.len();
        let observer = veytrane_transport::signal_client::SignalClientObserver::new(move |event| {
            diagnostics::signal(generation, event);
        });
        let result = SignalingClient::connect_desktop_with_tls_and_observer(
            &signal_server,
            &identity,
            candidates,
            signal_tls.as_ref(),
            Some(observer),
        )
        .await
        .map(Box::new);
        if result.is_ok() {
            record_log(
                None,
                None,
                LogLevel::Info,
                format_args!("信令初始登记成功 · {candidate_count} 个候选"),
            );
        }
        let _ = inputs
            .send(SessionInput::SignalConnected { generation, result })
            .await;
    }));
}
