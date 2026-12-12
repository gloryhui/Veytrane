//! Signal-free transport admission. All paths finish through the normal node auth gate.
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn dial(
    network: &DesktopNetwork,
    addresses: Vec<SocketAddr>,
    peer: NodeId,
    generation: u64,
    local: NodeId,
    identity: Identity,
    inputs: mpsc::Sender<SessionInput>,
    auth: AuthContext,
    verifier: Option<RemoteVerifier>,
    capabilities: u64,
    password: Option<SecretPassword>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) -> impl Future<Output = ()> + Send + 'static {
    let choices: Vec<_> = addresses
        .into_iter()
        .filter_map(|address| {
            network
                .path(AddressFamily::of(address))
                .map(|path| (path.endpoint.clone(), address))
        })
        .collect();
    async move {
        let _permit = _permit;
        let result = time::timeout(Duration::from_secs(20), async {
            let _ = inputs
                .send(SessionInput::PeerProgress {
                    peer,
                    generation,
                    state: PeerLifecycle::Authenticating,
                })
                .await;
            let mut candidates = JoinSet::new();
            for (index, (endpoint, address)) in choices.into_iter().enumerate() {
                let identity = identity.clone();
                candidates.spawn(async move {
                    time::sleep(crate::net::race::CANDIDATE_STAGGER * index as u32).await;
                    let local = endpoint.local_addr().ok();
                    udp_diag::session_quic(
                        peer,
                        generation,
                        None,
                        "dial",
                        "start",
                        local,
                        Some(address),
                    );
                    let result = time::timeout(
                        crate::net::race::PATH_TIMEOUT,
                        PreparedTransport::dial(&endpoint, address, &identity, peer),
                    )
                    .await;
                    let outcome = match &result {
                        Ok(Ok(_)) => "ready",
                        Ok(Err(_)) => "failed",
                        Err(_) => "timeout",
                    };
                    udp_diag::session_quic(
                        peer,
                        generation,
                        None,
                        "dial",
                        outcome,
                        local,
                        Some(address),
                    );
                    result.map_err(|_| Error::Transport("IP直连身份握手超时".into()))?
                });
            }
            let guard = crate::net::race::finish_prepared_guard(candidates)
                .await
                .map_err(|e| e.to_string())?;
            finish_peer_transport(
                peer,
                generation,
                local,
                guard,
                None,
                inputs.clone(),
                auth,
                verifier,
                AttemptOptions { capabilities },
                password,
                None,
            )
            .await
        })
        .await
        .map_err(|_| "IP直连认证超时".to_owned())
        .and_then(|r| r);
        report(result, inputs, peer, generation).await;
    }
}

pub(super) async fn identify(
    route: NetworkRoute,
    incoming: quinn::Incoming,
    identity: Identity,
    inputs: mpsc::Sender<SessionInput>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    // Remote address / discovery TXT records do not establish an identity. Only the
    // existing signed TLS-exporter handshake is allowed to produce a peer ID.
    let started = time::Instant::now();
    let result = time::timeout(
        crate::net::race::PATH_TIMEOUT,
        PreparedTransport::accept_identified(incoming, &identity),
    )
    .await;
    if let Ok(Ok((peer, prepared))) = result {
        let _ = inputs
            .send(SessionInput::DirectIdentified {
                route,
                peer,
                prepared,
                permit,
            })
            .await;
    } else {
        note(
            None,
            None,
            Stage::Accept,
            if result.is_err() {
                Outcome::Timeout
            } else {
                Outcome::Failed
            },
            Metrics {
                route: Some(route),
                elapsed_ms: Some(started.elapsed().as_millis() as u64),
                cause: Some(Cause::IdentityFailed),
                ..Default::default()
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn accept(
    prepared: PreparedTransport,
    peer: NodeId,
    generation: u64,
    local: NodeId,
    inputs: mpsc::Sender<SessionInput>,
    auth: AuthContext,
    verifier: Option<RemoteVerifier>,
    capabilities: u64,
    password: Option<SecretPassword>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let result = time::timeout(Duration::from_secs(20), async {
        let attempt = diagnostics::Attempt::new(peer, generation, None);
        attempt.event(Stage::Accept, Outcome::Start, None);
        let guard = prepared.wait_for_selection().await.map_err(|error| {
            attempt.event(Stage::Accept, Outcome::Failed, None);
            error.to_string()
        })?;
        attempt.event(Stage::Accept, Outcome::Ready, None);
        finish_peer_transport(
            peer,
            generation,
            local,
            guard,
            None,
            inputs.clone(),
            auth,
            verifier,
            AttemptOptions { capabilities },
            password,
            None,
        )
        .await
    })
    .await
    .map_err(|_| "入站直连授权超时".to_owned())
    .and_then(|r| r);
    report(result, inputs, peer, generation).await;
}
async fn report(
    result: std::result::Result<(), String>,
    inputs: mpsc::Sender<SessionInput>,
    peer: NodeId,
    generation: u64,
) {
    if let Err(detail) = result {
        let _ = inputs
            .send(SessionInput::PeerFailed {
                peer,
                generation,
                detail,
            })
            .await;
    }
}
