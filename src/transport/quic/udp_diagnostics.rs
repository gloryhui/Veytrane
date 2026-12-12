use std::{io, net::SocketAddr};

use crate::transport::diagnostic;

pub(super) fn record_socket(
    local: Option<SocketAddr>,
    max_tx_segments: usize,
    max_rx_segments: usize,
    may_fragment: bool,
) {
    if !diagnostic::enabled() {
        return;
    }
    diagnostic::write_record(socket_record(
        local,
        max_tx_segments,
        max_rx_segments,
        may_fragment,
    ));
}

pub(super) fn record_error(
    operation: &'static str,
    local: Option<SocketAddr>,
    transmit: Option<&quinn::udp::Transmit<'_>>,
    error: &io::Error,
    handled_as_packet_loss: bool,
) {
    if !should_report(error) {
        return;
    }
    diagnostic::socket_error(operation, error, handled_as_packet_loss);
    if !diagnostic::enabled() {
        return;
    }
    diagnostic::write_record(
        error_record(operation, local, transmit, error, handled_as_packet_loss).to_string(),
    );
}

fn should_report(error: &io::Error) -> bool {
    error.kind() != io::ErrorKind::WouldBlock
}

fn socket_record(
    local: Option<SocketAddr>,
    max_tx_segments: usize,
    max_rx_segments: usize,
    may_fragment: bool,
) -> String {
    serde_json::json!({
        "ts_unix_ms": diagnostic::timestamp_ms(),
        "event": "quic_udp_socket",
        "local": local,
        "max_tx_segments": max_tx_segments,
        "max_rx_segments": max_rx_segments,
        "may_fragment": may_fragment,
    })
    .to_string()
}

fn error_record(
    operation: &'static str,
    local: Option<SocketAddr>,
    transmit: Option<&quinn::udp::Transmit<'_>>,
    error: &io::Error,
    handled_as_packet_loss: bool,
) -> serde_json::Value {
    let remote = transmit.map(|packet| packet.destination);
    serde_json::json!({
        "ts_unix_ms": diagnostic::timestamp_ms(),
        "event": "quic_udp_error",
        "operation": operation,
        "local": local,
        "remote": remote,
        "remote_family": remote.map(|addr| if addr.is_ipv6() { "ipv6" } else { "ipv4" }),
        "source_ip": transmit.and_then(|packet| packet.src_ip),
        "udp_payload_bytes": transmit.map(|packet| packet.contents.len()),
        "segment_size": transmit.and_then(|packet| packet.segment_size),
        "error_kind": format!("{:?}", error.kind()),
        "os_error": error.raw_os_error(),
        "handled_as_packet_loss": handled_as_packet_loss,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_reporting_ignores_only_would_block() {
        assert!(!should_report(&io::ErrorKind::WouldBlock.into()));
        assert!(should_report(&io::Error::from_raw_os_error(10040)));
        assert!(should_report(&io::ErrorKind::TimedOut.into()));
    }

    #[test]
    fn udp_error_record_contains_sizes_and_os_code_without_packet_contents() {
        let transmit = quinn::udp::Transmit {
            destination: "[::1]:41001".parse().unwrap(),
            src_ip: Some("::1".parse().unwrap()),
            ecn: None,
            contents: b"opaque test packet",
            segment_size: Some(9),
        };
        let record = error_record(
            "send",
            Some("[::]:41000".parse().unwrap()),
            Some(&transmit),
            &io::Error::from_raw_os_error(10040),
            true,
        );
        assert_eq!(record["event"], "quic_udp_error");
        assert_eq!(record["local"], "[::]:41000");
        assert_eq!(record["remote"], "[::1]:41001");
        assert_eq!(record["remote_family"], "ipv6");
        assert_eq!(record["source_ip"], "::1");
        assert_eq!(record["udp_payload_bytes"], 18);
        assert_eq!(record["segment_size"], 9);
        assert_eq!(record["os_error"], 10040);
        assert_eq!(record["handled_as_packet_loss"], true);
        assert!(!record.to_string().contains("opaque test packet"));
    }

    #[test]
    fn udp_socket_record_contains_capabilities() {
        let record: serde_json::Value = serde_json::from_str(&socket_record(
            Some("[::]:41000".parse().unwrap()),
            8,
            4,
            true,
        ))
        .unwrap();
        assert_eq!(record["event"], "quic_udp_socket");
        assert_eq!(record["local"], "[::]:41000");
        assert_eq!(record["max_tx_segments"], 8);
        assert_eq!(record["max_rx_segments"], 4);
        assert_eq!(record["may_fragment"], true);
    }
}
