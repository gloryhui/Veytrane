//! Compatibility paths for the node TCP service directory.

use crate::transport::diagnostic::history::{Cause, Outcome, Stage};
use veytrane_node::wire::NodeErrorCode;
use veytrane_tcp::forwarding::ForwardOutcome;
pub use veytrane_tcp::services::{list, open_tcp, open_tcp_detailed, serve};

pub(crate) fn forward_result(stage: Stage, result: ForwardOutcome) -> (Outcome, Option<Cause>) {
    match result {
        ForwardOutcome::Ready => (Outcome::Ready, None),
        ForwardOutcome::Failed => (Outcome::Failed, None),
        ForwardOutcome::Timeout => (
            Outcome::Timeout,
            (stage == Stage::ForwardOpen).then_some(Cause::ServiceTimeout),
        ),
        ForwardOutcome::Unavailable => (Outcome::Unavailable, None),
        ForwardOutcome::Rejected(code) => {
            let cause = match code {
                NodeErrorCode::UnknownService => Cause::UnknownService,
                NodeErrorCode::Busy => Cause::ServiceBusy,
                NodeErrorCode::TargetUnavailable => Cause::TargetUnavailable,
                NodeErrorCode::Unauthorized => Cause::ServiceUnauthorized,
                NodeErrorCode::UnsupportedVersion | NodeErrorCode::UnsupportedCapability => {
                    Cause::ServiceUnsupported
                }
                NodeErrorCode::InvalidRequest => Cause::ServiceInvalidRequest,
                NodeErrorCode::Internal => Cause::ServiceInternal,
            };
            (Outcome::Failed, Some(cause))
        }
    }
}

#[test]
fn forward_open_keeps_remote_errors_and_distinguishes_local_wait_timeout() {
    use veytrane_tcp::services::ServiceError;
    for (code, cause) in [
        (NodeErrorCode::Busy, Cause::ServiceBusy),
        (NodeErrorCode::UnknownService, Cause::UnknownService),
        (NodeErrorCode::TargetUnavailable, Cause::TargetUnavailable),
    ] {
        let failure = ServiceError::Rejected(code);
        assert_eq!(
            forward_result(Stage::ForwardOpen, (&failure).into()),
            (Outcome::Failed, Some(cause))
        );
    }
    assert_eq!(
        forward_result(Stage::ForwardOpen, (&ServiceError::Timeout).into()),
        (Outcome::Timeout, Some(Cause::ServiceTimeout))
    );
    assert_eq!(
        forward_result(Stage::ForwardWait, ForwardOutcome::Timeout),
        (Outcome::Timeout, None)
    );
}
