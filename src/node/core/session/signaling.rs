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
        let result = time::timeout_at(self.last_pong + self.timeout, client.next_event()).await;
        match result {
            Ok(Ok(SignalMessage::Pong)) => {
                self.last_pong = time::Instant::now();
                Ok(SignalMessage::Pong)
            }
            Ok(message) => message,
            Err(_) => {
                note(
                    None,
                    Some(generation),
                    Stage::Heartbeat,
                    Outcome::Timeout,
                    Metrics {
                        elapsed_ms: Some(self.last_pong.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                Err(Error::Discovery("信令心跳响应超时".into()))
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
