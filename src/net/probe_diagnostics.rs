use std::{io, net::SocketAddr, time::Duration};

use tokio::{net::UdpSocket, time::error::Elapsed};

use crate::{
    discovery::signal::Candidate,
    error::Error,
    identity::NodeId,
    nat::{
        classify::{MappingBehavior, MappingProbe},
        stun::StunResult,
    },
    net::AddressFamily,
    transport::diagnostic::{
        self,
        history::{Metrics, Outcome, Stage, note},
    },
};

struct Observation<'a> {
    stage: Stage,
    outcome: Outcome,
    family: AddressFamily,
    elapsed: Duration,
    os_error: Option<i32>,
    resolved: &'a [SocketAddr],
    local: Option<SocketAddr>,
    mapped: Option<SocketAddr>,
    mapping: Option<MappingBehavior>,
    error_kind: Option<&'static str>,
    count: Option<usize>,
    ipv4: Option<u64>,
    ipv6: Option<u64>,
}

impl<'a> Observation<'a> {
    fn new(stage: Stage, outcome: Outcome, family: AddressFamily, elapsed: Duration) -> Self {
        Self {
            stage,
            outcome,
            family,
            elapsed,
            os_error: None,
            resolved: &[],
            local: None,
            mapped: None,
            mapping: None,
            error_kind: None,
            count: None,
            ipv4: None,
            ipv6: None,
        }
    }

    fn local(mut self, local: SocketAddr) -> Self {
        self.local = Some(local);
        self
    }

    fn resolved(mut self, resolved: &'a [SocketAddr]) -> Self {
        self.resolved = resolved;
        self.count = Some(resolved.len());
        self.ipv4 = Some(metric_count(
            resolved.iter().filter(|address| address.is_ipv4()).count(),
        ));
        self.ipv6 = Some(metric_count(
            resolved.iter().filter(|address| address.is_ipv6()).count(),
        ));
        self
    }

    fn mapped(mut self, mapped: SocketAddr) -> Self {
        self.mapped = Some(mapped);
        self
    }

    fn mapping(mut self, mapping: MappingBehavior) -> Self {
        self.mapping = Some(mapping);
        self
    }

    fn category(mut self, category: &'static str) -> Self {
        self.error_kind = Some(category);
        self
    }

    fn io_error(mut self, error: &io::Error) -> Self {
        self.error_kind = Some(io_category(error));
        self.os_error = error.raw_os_error();
        self
    }

    fn error(mut self, error: &Error) -> Self {
        let (category, os_error) = classify_error(error);
        self.error_kind = Some(category);
        self.os_error = os_error;
        self
    }

    fn candidate_counts(mut self, candidates: &[Candidate]) -> Self {
        self.count = Some(candidates.len());
        self.ipv4 = Some(metric_count(
            candidates
                .iter()
                .filter(|candidate| candidate.addr.is_ipv4())
                .count(),
        ));
        self.ipv6 = Some(metric_count(
            candidates
                .iter()
                .filter(|candidate| candidate.addr.is_ipv6())
                .count(),
        ));
        self
    }

    fn record(self, peer: Option<NodeId>) {
        note(
            peer,
            None,
            self.stage,
            self.outcome,
            Metrics {
                family: Some(self.family),
                elapsed_ms: Some(elapsed_ms(self.elapsed)),
                count: self.count.map(metric_count),
                os_error: self.os_error,
                ipv4: self.ipv4,
                ipv6: self.ipv6,
                ..Default::default()
            },
        );
        if !diagnostic::enabled() {
            return;
        }
        diagnostic::write_record(self.detail_record(peer));
    }

    fn detail_record(&self, peer: Option<NodeId>) -> String {
        serde_json::json!({
            "ts_unix_ms": diagnostic::timestamp_ms(),
            "event": "network_probe",
            "peer": peer.map(|value| value.to_hex()),
            "stage": self.stage,
            "outcome": self.outcome,
            "family": self.family.to_string(),
            "resolved": self.resolved,
            "local": self.local,
            "mapped": self.mapped,
            "mapping": self.mapping.map(mapping_label),
            "elapsed_ms": elapsed_ms(self.elapsed),
            "error_kind": self.error_kind,
            "os_error": self.os_error,
            "count": self.count,
            "ipv4": self.ipv4,
            "ipv6": self.ipv6,
        })
        .to_string()
    }
}

pub(super) fn udp_bind(
    peer: Option<NodeId>,
    family: AddressFamily,
    elapsed: Duration,
    result: &io::Result<(UdpSocket, SocketAddr)>,
) {
    match result {
        Ok((_, local_addr)) => Observation::new(Stage::UdpBind, Outcome::Ready, family, elapsed)
            .local(*local_addr)
            .record(peer),
        Err(error) => Observation::new(Stage::UdpBind, io_outcome(error), family, elapsed)
            .io_error(error)
            .record(peer),
    }
}

pub(super) fn stun_dns(
    peer: Option<NodeId>,
    family: AddressFamily,
    local: SocketAddr,
    elapsed: Duration,
    result: &Result<Result<Vec<SocketAddr>, Error>, Elapsed>,
) {
    match result {
        Ok(Ok(addresses)) => Observation::new(Stage::StunDns, Outcome::Ready, family, elapsed)
            .local(local)
            .resolved(addresses.as_slice())
            .record(peer),
        Ok(Err(error)) => {
            Observation::new(Stage::StunDns, outcome_for_error(error), family, elapsed)
                .local(local)
                .error(error)
                .record(peer)
        }
        Err(_) => Observation::new(Stage::StunDns, Outcome::Timeout, family, elapsed)
            .local(local)
            .category("timeout")
            .record(peer),
    }
}

pub(super) fn stun_binding_probe(
    peer: Option<NodeId>,
    family: AddressFamily,
    local: SocketAddr,
    server: SocketAddr,
    elapsed: Duration,
    result: &Result<StunResult, Error>,
) {
    match result {
        Ok(response) => Observation::new(Stage::StunProbe, Outcome::Ready, family, elapsed)
            .local(local)
            .resolved(std::slice::from_ref(&server))
            .mapped(response.mapped_addr)
            .record(peer),
        Err(error) => Observation::new(Stage::StunProbe, outcome_for_error(error), family, elapsed)
            .local(local)
            .resolved(std::slice::from_ref(&server))
            .error(error)
            .record(peer),
    }
}

pub(super) fn stun_mapping_probe(
    peer: Option<NodeId>,
    family: AddressFamily,
    local: SocketAddr,
    server: SocketAddr,
    elapsed: Duration,
    result: &Result<MappingProbe, Error>,
) {
    match result {
        Ok(probe) => {
            let outcome = if probe.observations.is_empty() {
                Outcome::Unavailable
            } else {
                Outcome::Ready
            };
            let mut observation = Observation::new(Stage::StunProbe, outcome, family, elapsed)
                .local(local)
                .resolved(std::slice::from_ref(&server))
                .mapping(probe.mapping);
            if let Some(mapped) = probe
                .observations
                .first()
                .map(|observation| observation.mapped_addr)
            {
                observation = observation.mapped(mapped);
            }
            observation.record(peer);
        }
        Err(error) => Observation::new(Stage::StunProbe, outcome_for_error(error), family, elapsed)
            .local(local)
            .resolved(std::slice::from_ref(&server))
            .error(error)
            .record(peer),
    }
}

pub(super) fn stun_unavailable(
    peer: Option<NodeId>,
    family: AddressFamily,
    local: SocketAddr,
    elapsed: Duration,
) {
    Observation::new(Stage::StunProbe, Outcome::Unavailable, family, elapsed)
        .local(local)
        .record(peer);
}

pub(super) fn candidates(
    peer: Option<NodeId>,
    family: AddressFamily,
    local: SocketAddr,
    mapped: Option<SocketAddr>,
    mapping: Option<MappingBehavior>,
    candidates: &[Candidate],
    elapsed: Duration,
) {
    let outcome = if candidates.is_empty() {
        Outcome::Failed
    } else {
        Outcome::Ready
    };
    let mut observation = Observation::new(Stage::Candidates, outcome, family, elapsed)
        .local(local)
        .candidate_counts(candidates);
    if let Some(mapped) = mapped {
        observation = observation.mapped(mapped);
    }
    if let Some(mapping) = mapping {
        observation = observation.mapping(mapping);
    }
    if candidates.is_empty() {
        observation = observation.category("empty");
    }
    observation.record(peer);
}

fn elapsed_ms(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn metric_count(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

fn io_outcome(error: &io::Error) -> Outcome {
    if error.kind() == io::ErrorKind::TimedOut {
        Outcome::Timeout
    } else {
        Outcome::Failed
    }
}

fn io_category(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::TimedOut => "timeout",
        io::ErrorKind::AddrInUse => "address_in_use",
        io::ErrorKind::AddrNotAvailable => "address_not_available",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::InvalidInput => "invalid_input",
        io::ErrorKind::Unsupported => "unsupported",
        _ => "io",
    }
}

fn classify_error(error: &Error) -> (&'static str, Option<i32>) {
    match error {
        Error::Io(error) => (io_category(error), error.raw_os_error()),
        Error::Encode(_) => ("encode", None),
        Error::Stun(_) => ("stun", None),
        Error::Protocol(_) => ("protocol", None),
        Error::Identity(_) => ("identity", None),
        Error::Discovery(_) => ("discovery", None),
        Error::Transport(_) => ("transport", None),
        Error::Unimplemented(_) => ("unimplemented", None),
    }
}

fn outcome_for_error(error: &Error) -> Outcome {
    match error {
        Error::Io(error) if error.kind() == io::ErrorKind::TimedOut => Outcome::Timeout,
        Error::Stun(detail) if detail.ends_with("的响应超时") => Outcome::Timeout,
        _ => Outcome::Failed,
    }
}

fn mapping_label(mapping: MappingBehavior) -> &'static str {
    match mapping {
        MappingBehavior::EndpointIndependent => "endpoint_independent",
        MappingBehavior::AddressDependent => "address_dependent",
        MappingBehavior::AddressAndPortDependent => "address_and_port_dependent",
        MappingBehavior::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detailed_record_contains_only_modeled_network_fields() {
        let resolved = ["203.0.113.10:3478".parse().unwrap()];
        let record: serde_json::Value = serde_json::from_str(
            &Observation::new(
                Stage::StunProbe,
                Outcome::Ready,
                AddressFamily::Ipv4,
                Duration::from_millis(7),
            )
            .local("192.0.2.10:9000".parse().unwrap())
            .resolved(&resolved)
            .mapped("198.51.100.10:41000".parse().unwrap())
            .mapping(MappingBehavior::EndpointIndependent)
            .detail_record(None),
        )
        .unwrap();
        assert_eq!(record["event"], "network_probe");
        assert_eq!(record["stage"], "stun_probe");
        assert_eq!(record["outcome"], "ready");
        assert_eq!(record["family"], "IPv4");
        assert_eq!(record["resolved"][0], "203.0.113.10:3478");
        assert_eq!(record["local"], "192.0.2.10:9000");
        assert_eq!(record["mapped"], "198.51.100.10:41000");
        assert_eq!(record["mapping"], "endpoint_independent");
        assert_eq!(record["elapsed_ms"], 7);
        assert_eq!(record["count"], 1);
        assert_eq!(record["ipv4"], 1);
        assert_eq!(record["ipv6"], 0);
        assert!(record["peer"].is_null());
        assert!(record["error_kind"].is_null());
        assert!(record["os_error"].is_null());
    }

    #[test]
    fn timeout_outcomes_distinguish_stun_deadlines_from_other_failures() {
        assert_eq!(
            outcome_for_error(&Error::Stun("等待 203.0.113.10:3478 的响应超时".into())),
            Outcome::Timeout
        );
        assert_eq!(
            outcome_for_error(&Error::Stun("timeout".into())),
            Outcome::Failed
        );
        assert_eq!(
            outcome_for_error(&Error::Io(io::ErrorKind::TimedOut.into())),
            Outcome::Timeout
        );
    }

    #[test]
    fn candidate_counts_keep_both_families() {
        let candidates = [
            Candidate::host("127.0.0.1:9000".parse().unwrap()),
            Candidate::host("[::1]:9000".parse().unwrap()),
        ];
        let record: serde_json::Value = serde_json::from_str(
            &Observation::new(
                Stage::Candidates,
                Outcome::Ready,
                AddressFamily::Ipv4,
                Duration::from_millis(3),
            )
            .local("127.0.0.1:9000".parse().unwrap())
            .candidate_counts(&candidates)
            .detail_record(None),
        )
        .unwrap();
        assert_eq!(record["count"], 2);
        assert_eq!(record["ipv4"], 1);
        assert_eq!(record["ipv6"], 1);
    }
}
