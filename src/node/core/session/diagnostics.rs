use super::{NetworkLifecycle, NodeId, PeerLifecycle, SessionEvent, TunnelRuntimeState, udp_diag};
use crate::transport::live_log::{Level, record};
use std::time::Instant;
use udp_diag::history::{self, Cause, Metrics, Outcome, Stage, note};
use veytrane_node::wire::NegotiationTrace;
use veytrane_transport::signal_client::{
    SignalClientEvent, SignalClientStage, SignalClientStageResult,
};

pub(super) fn signal(generation: u64, event: SignalClientEvent) {
    let (stage, name) = match event.stage {
        SignalClientStage::Dns => (Stage::SignalDns, "信令解析"),
        SignalClientStage::Tcp => (Stage::SignalTcp, "信令 TCP"),
        SignalClientStage::TlsPreparation => (Stage::SignalTls, "信令 TLS 配置"),
        SignalClientStage::Tls => (Stage::SignalTls, "信令 TLS 握手"),
        SignalClientStage::Registration => (Stage::Register, "信令登记"),
        SignalClientStage::Heartbeat => (Stage::Heartbeat, "信令心跳写入"),
    };
    let (outcome, level, label) = match event.result {
        SignalClientStageResult::Succeeded => (Outcome::Ready, Level::Info, "成功"),
        SignalClientStageResult::Failed => (Outcome::Failed, Level::Error, "失败"),
        SignalClientStageResult::TimedOut => (Outcome::Timeout, Level::Error, "超时"),
    };
    let elapsed = event.elapsed.as_millis() as u64;
    note(
        None,
        Some(generation),
        stage,
        outcome,
        Metrics {
            elapsed_ms: Some(elapsed),
            os_error: event.os_code,
            outbound: (stage == Stage::Heartbeat).then_some(true),
            ..Default::default()
        },
    );
    let code = event
        .os_code
        .map(|code| format!(" · OS {code}"))
        .unwrap_or_default();
    record(
        None,
        Some(generation),
        level,
        format_args!("{name}{label} · {elapsed} ms{code}"),
    );
}

pub(super) fn observe(event: &SessionEvent) {
    let mut metrics = Metrics::default();
    let (stage, outcome) = match event {
        SessionEvent::SignalSecurity { tls } => {
            metrics.tls = Some(*tls);
            (Stage::Network, Outcome::Start)
        }
        SessionEvent::NetworkFamilies {
            ipv4,
            ipv6,
            relay_configured,
        } => {
            metrics.ipv4 = Some(u64::from(*ipv4));
            metrics.ipv6 = Some(u64::from(*ipv6));
            metrics.relay_configured = Some(*relay_configured);
            (Stage::Network, Outcome::Ready)
        }
        SessionEvent::Lifecycle(state) => match state {
            NetworkLifecycle::ConnectingSignal => (Stage::Signal, Outcome::Start),
            NetworkLifecycle::SignalOnline => (Stage::Signal, Outcome::Ready),
            NetworkLifecycle::ReconnectingSignal { attempt, delay } => {
                metrics.count = Some((*attempt).into());
                metrics.elapsed_ms = Some(delay.as_millis() as u64);
                (Stage::Signal, Outcome::Reconnecting)
            }
            NetworkLifecycle::Failed { .. } => (Stage::Network, Outcome::Failed),
            NetworkLifecycle::Disconnected { peer: None, .. } => (Stage::Signal, Outcome::Closed),
            _ => return,
        },
        SessionEvent::PeerState {
            peer,
            generation,
            state,
        } => {
            let (stage, outcome) = match state {
                PeerLifecycle::PeerPending => (Stage::Lookup, Outcome::Start),
                PeerLifecycle::Punching => (Stage::Punch, Outcome::Start),
                PeerLifecycle::Authenticating => (Stage::Identity, Outcome::Start),
                PeerLifecycle::Connected(auth) => {
                    metrics.inbound = Some(auth.inbound_authorized());
                    metrics.outbound = Some(auth.outbound_authorized());
                    (Stage::Session, Outcome::Ready)
                }
                PeerLifecycle::Disconnected => (Stage::Session, Outcome::Closed),
                PeerLifecycle::Failed(reason) => {
                    let (stage, outcome, cause, _) = failure(reason);
                    metrics.cause = Some(cause);
                    (stage, outcome)
                }
                _ => return,
            };
            return note(Some(*peer), Some(*generation), stage, outcome, metrics);
        }
        SessionEvent::PeerCandidates {
            peer,
            generation,
            ipv4,
            ipv6,
        } => {
            metrics.ipv4 = Some(*ipv4 as u64);
            metrics.ipv6 = Some(*ipv6 as u64);
            return note(
                Some(*peer),
                Some(*generation),
                Stage::Candidates,
                Outcome::Ready,
                metrics,
            );
        }
        SessionEvent::TunnelState { rule_id, state } => {
            metrics.rule = Some(history::rule_key(rule_id));
            let outcome = match state {
                TunnelRuntimeState::WaitingAuthorization => Outcome::Waiting,
                TunnelRuntimeState::Starting => Outcome::Start,
                TunnelRuntimeState::Running => Outcome::Ready,
                TunnelRuntimeState::Stopped => Outcome::Closed,
                TunnelRuntimeState::Error(_) => Outcome::Failed,
            };
            (Stage::Tunnel, outcome)
        }
        SessionEvent::TunnelError { rule_id, .. } => {
            metrics.rule = Some(history::rule_key(rule_id));
            (Stage::Tunnel, Outcome::Failed)
        }
        _ => return,
    };
    note(None, None, stage, outcome, metrics);
}

pub(in crate::node::core) fn failure(reason: &str) -> (Stage, Outcome, Cause, &'static str) {
    if reason.starts_with("信令查询失败") {
        (
            Stage::Lookup,
            Outcome::Failed,
            Cause::ProtocolRejected,
            "信令查询被拒绝",
        )
    } else if reason.contains("候选等待超时") {
        (
            Stage::Lookup,
            Outcome::Timeout,
            Cause::LookupTimeout,
            "目标离线或候选等待超时",
        )
    } else if reason.contains("打洞超时") {
        (
            Stage::Punch,
            Outcome::Timeout,
            Cause::PunchTimeout,
            "UDP 打洞超时",
        )
    } else if reason.contains("all incoming paths timed out") {
        (
            Stage::Accept,
            Outcome::Timeout,
            Cause::IncomingTimeout,
            "入站传输路径全部超时",
        )
    } else if reason.contains("协议协商超时") {
        (
            Stage::Negotiation,
            Outcome::Timeout,
            Cause::NegotiationTimeout,
            "节点协议协商超时",
        )
    } else if reason.contains("远程访问密码尚未初始化") {
        (
            Stage::Authorization,
            Outcome::Unavailable,
            Cause::AuthorizationUnconfigured,
            "本机远程访问密码尚未初始化",
        )
    } else if reason.contains("远程访问认证失败") {
        (
            Stage::Authorization,
            Outcome::Rejected,
            Cause::AuthorizationFailed,
            "远程访问认证失败或暂时受限",
        )
    } else if reason.contains("身份") || reason.contains("identity") {
        (
            Stage::Identity,
            Outcome::Failed,
            Cause::IdentityFailed,
            "设备身份验证未完成",
        )
    } else if reason.contains("协商") || reason.contains("节点协议") {
        (
            Stage::Negotiation,
            Outcome::Failed,
            Cause::ProtocolRejected,
            "节点协议协商失败",
        )
    } else if reason.contains("候选") || reason.contains("no usable") {
        (
            Stage::Transport,
            Outcome::Unavailable,
            Cause::NoPath,
            "无可用传输路径",
        )
    } else {
        (
            Stage::Session,
            Outcome::Failed,
            Cause::TransportError,
            "节点连接失败",
        )
    }
}

pub(super) struct Attempt {
    peer: NodeId,
    generation: u64,
    route: Option<u64>,
    started: Instant,
}

impl Attempt {
    pub(super) fn new(peer: NodeId, generation: u64, route: Option<u64>) -> Self {
        Self {
            peer,
            generation,
            route,
            started: Instant::now(),
        }
    }

    pub(super) fn event(&self, stage: Stage, outcome: Outcome, cause: Option<Cause>) {
        note(
            Some(self.peer),
            Some(self.generation),
            stage,
            outcome,
            Metrics {
                route: self.route,
                elapsed_ms: Some(self.started.elapsed().as_millis() as u64),
                cause,
                ..Default::default()
            },
        );
    }

    pub(super) fn progress(&self, phase: &'static str) {
        let (stage, label) = match phase {
            "hello_sent" => (Stage::HelloSent, "已发出 Hello"),
            "hello_received" => (Stage::HelloReceived, "已收到 Hello"),
            "ready_sent" => (Stage::ReadySent, "已发出 Ready"),
            "ready_received" => (Stage::ReadyReceived, "已收到 Ready"),
            _ => return,
        };
        self.event(stage, Outcome::Ready, None);
        record(
            Some(self.peer),
            Some(self.generation),
            Level::Info,
            format_args!("{label} · {} ms", self.started.elapsed().as_millis()),
        );
    }

    pub(super) fn trace(
        &self,
        connection: &quinn::Connection,
        initiator: bool,
        trace: NegotiationTrace,
    ) {
        if !udp_diag::enabled() {
            return;
        }
        udp_diag::write_record(
            serde_json::json!({
                "ts_unix_ms": udp_diag::timestamp_ms(),
                "event": "session_quic_negotiation",
                "peer": self.peer.to_hex(),
                "generation": self.generation,
                "connection_id": history::connection_id(self.peer, self.generation),
                "initiator": initiator,
                "route": self.route,
                "remote": connection.remote_address(),
                "elapsed_us": self.started.elapsed().as_micros(),
                "trace": trace
            })
            .to_string(),
        );
    }
}

pub(super) fn quality(
    peer: NodeId,
    generation: u64,
    route: u64,
    connection: &quinn::Connection,
    outcome: Outcome,
    elapsed: Option<std::time::Duration>,
) {
    let stats = connection.stats().path;
    let cause = connection.close_reason().map(|reason| match reason {
        quinn::ConnectionError::ApplicationClosed(_)
        | quinn::ConnectionError::ConnectionClosed(_) => Cause::PeerClose,
        quinn::ConnectionError::LocallyClosed => Cause::LocalClose,
        quinn::ConnectionError::TimedOut => Cause::IdleTimeout,
        quinn::ConnectionError::Reset => Cause::ConnectionLost,
        _ => Cause::TransportError,
    });
    note(
        Some(peer),
        Some(generation),
        Stage::Transport,
        outcome,
        Metrics {
            route: Some(route),
            family: Some(crate::net::AddressFamily::of(connection.remote_address())),
            elapsed_ms: elapsed.map(|value| value.as_millis() as u64),
            cause,
            rtt_us: Some(stats.rtt.as_micros() as u64),
            mtu: Some(stats.current_mtu),
            lost_packets: Some(stats.lost_packets),
            sent_packets: Some(stats.sent_packets),
            ..Default::default()
        },
    );
    if udp_diag::enabled() {
        let phase = if outcome == Outcome::Closed {
            "closed"
        } else {
            "connected"
        };
        sample(peer, generation, route, connection, phase);
    }
}

pub(super) fn sample(
    peer: NodeId,
    generation: u64,
    route: u64,
    connection: &quinn::Connection,
    phase: &'static str,
) {
    udp_diag::write_record(
        serde_json::json!({
            "ts_unix_ms": udp_diag::timestamp_ms(),
            "event": "session_quic_quality",
            "peer": peer.to_hex(),
            "generation": generation,
            "connection_id": history::connection_id(peer, generation),
            "route": route,
            "remote": connection.remote_address(),
            "trace": NegotiationTrace::snapshot(connection, phase)
        })
        .to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_labels_are_fixed_and_never_copy_the_input() {
        for (text, stage, cause) in [
            (
                "节点协议协商超时",
                Stage::Negotiation,
                Cause::NegotiationTimeout,
            ),
            (
                "目标离线或候选等待超时",
                Stage::Lookup,
                Cause::LookupTimeout,
            ),
            (
                "远程访问认证失败或暂时受限",
                Stage::Authorization,
                Cause::AuthorizationFailed,
            ),
            ("unknown", Stage::Session, Cause::TransportError),
        ] {
            let (actual, _, reason, label) = failure(&format!("{text} 192.0.2.1 private-value"));
            assert_eq!((actual, reason), (stage, cause));
            assert!(!label.contains("192.0.2.1") && !label.contains("private-value"));
        }
    }
}
