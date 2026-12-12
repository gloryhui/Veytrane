//! Adapts a node session to the TCP forwarding listener runtime.

use super::settings::NodeSettings;
use crate::error::{Error, Result};
use crate::node::core::control::NodeControl;
use crate::transport::diagnostic::history::{self, Metrics, Outcome, Stage};
use std::sync::Arc;
use veytrane_tcp::forwarding::{
    ForwardEvent, ForwardObserver, ForwardOutcome, ForwardStage, PeerConnection, Prepared,
};

pub(crate) use veytrane_tcp::forwarding::{ForwardManager, PrepareMode};

fn record(event: ForwardEvent<'_>) {
    let generation = event
        .peer
        .zip(event.stable_id)
        .and_then(|(peer, stable_id)| history::transport_generation(peer, stable_id));
    history::note(
        event.peer,
        generation,
        match event.stage {
            ForwardStage::Listener => Stage::Listener,
            ForwardStage::Wait => Stage::ForwardWait,
            ForwardStage::Open => Stage::ForwardOpen,
            ForwardStage::Bridge => Stage::ForwardBridge,
        },
        match event.outcome {
            ForwardOutcome::Ready => Outcome::Ready,
            ForwardOutcome::Failed => Outcome::Failed,
            ForwardOutcome::Timeout => Outcome::Timeout,
            ForwardOutcome::Unavailable => Outcome::Unavailable,
        },
        Metrics {
            rule: event.rule.map(history::rule_key),
            elapsed_ms: event
                .elapsed
                .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64),
            os_error: event.os_error,
            count: event.count,
            ..Default::default()
        },
    );
}

pub(crate) async fn prepare(
    manager: &ForwardManager,
    settings: &NodeSettings,
    control: &NodeControl,
    mode: PrepareMode<'_>,
) -> Result<Prepared> {
    let rules = if settings.enable_tcp {
        settings.forwards.as_slice()
    } else {
        &[]
    };
    let observer: Arc<ForwardObserver> = Arc::new(record);
    manager
        .prepare(rules, &settings.service_ids, mode, |peer| {
            let observer = observer.clone();
            async move {
                let updates = control
                    .connection_updates(peer)
                    .await
                    .map_err(Error::Protocol)?;
                let control = control.clone();
                Ok(PeerConnection::new(updates, move || {
                    control
                        .request_peer_connection(peer)
                        .map_err(Error::Protocol)
                })
                .with_diagnostic(peer, observer))
            }
        })
        .await
}
