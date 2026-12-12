use super::*;

/// A signed IPv6 candidate is only a routing hint for a bounded pending attempt,
/// never an identity or authorization. Full TLS-bound Ed25519 authentication of
/// the expected NodeId follows. IPv4 and unknown/ambiguous sources still need a probe.
pub(super) fn pending_ipv6_route(
    remote: SocketAddr,
    local: NodeId,
    peers: &PeerRegistry,
    candidates: &HashMap<NodeId, (u64, Vec<Candidate>)>,
) -> Option<(NodeId, u64)> {
    if !remote.is_ipv6() || !crate::net::family::usable_address(remote) {
        return None;
    }
    let mut matches = candidates
        .iter()
        .filter_map(|(peer, (generation, addresses))| {
            (!should_initiate_quic(local, *peer)
                && peers.is_current(*peer, *generation)
                && matches!(
                    peers.state(*peer),
                    Some(PeerLifecycle::Punching | PeerLifecycle::Authenticating)
                )
                && addresses.iter().any(|candidate| candidate.addr == remote))
            .then_some((*peer, *generation))
        });
    let matched = matches.next()?;
    matches.next().is_none().then_some(matched)
}

pub(super) fn canonical_candidates(candidates: &[Candidate]) -> Vec<Candidate> {
    let mut result = candidates
        .iter()
        .copied()
        .filter(|c| c.kind != CandidateKind::Relay)
        .collect::<Vec<_>>();
    result.sort_by_key(|c| (c.kind, c.addr));
    result.dedup();
    result
}

pub(super) struct AttemptPath {
    pub(super) route: NetworkRoute,
    pub(super) path: NetworkPath,
    pub(super) candidates: Vec<SocketAddr>,
}

pub(super) fn peer_attempt_paths(
    route: NetworkRoute,
    network: &DesktopNetwork,
    primary: Option<(NetworkRoute, &DesktopNetwork)>,
    candidates: &[Candidate],
) -> Vec<AttemptPath> {
    let mut paths = Vec::new();
    for path in &network.paths {
        let candidates = path.reachable_candidates(candidates);
        if !candidates.is_empty() {
            paths.push(AttemptPath {
                route,
                path: path.clone(),
                candidates,
            });
        }
    }
    if let Some((primary_route, primary)) = primary {
        for path in &primary.paths {
            let candidates = path.reachable_candidates(candidates);
            if !candidates.is_empty() {
                paths.push(AttemptPath {
                    route: primary_route,
                    path: path.clone(),
                    candidates,
                });
            }
        }
    }
    paths
}

#[allow(clippy::too_many_arguments)]
#[cfg(all(test, feature = "node"))]
pub(super) async fn race_peer_paths(
    route: NetworkRoute,
    paths: Vec<AttemptPath>,
    token: PunchToken,
    peer: NodeId,
    generation: u64,
    local: NodeId,
    identity: Identity,
    inbound: mpsc::Receiver<(NetworkRoute, quinn::Incoming)>,
    relay: Option<crate::relay::client::Fallback>,
) -> Result<(NetworkRoute, ConnectionGuard)> {
    race_peer_paths_observed(
        route,
        paths,
        token,
        peer,
        generation,
        local,
        identity,
        inbound,
        relay,
        PEER_PUNCH_CONFIG,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn race_peer_paths_observed(
    route: NetworkRoute,
    paths: Vec<AttemptPath>,
    token: PunchToken,
    peer: NodeId,
    generation: u64,
    local: NodeId,
    identity: Identity,
    mut inbound: mpsc::Receiver<(NetworkRoute, quinn::Incoming)>,
    relay: Option<crate::relay::client::Fallback>,
    punch: PunchConfig,
    progress: Option<AttemptProgress>,
    cancel: Option<watch::Receiver<bool>>,
) -> Result<(NetworkRoute, ConnectionGuard)> {
    let mut cancel = cancel;
    let initiator = should_initiate_quic(local, peer);
    // Registration is synchronous and per path, before awaiting probes or any incoming connection.
    let mut routes = Vec::new();
    for AttemptPath {
        route,
        path,
        candidates,
    } in paths
    {
        let receiver = path
            .punch_socket
            .register_peer_probe(&token, peer, generation)?;
        routes.push((route, path, candidates, receiver));
    }
    if cancel.as_ref().is_some_and(|cancel| *cancel.borrow()) {
        return Err(Error::Transport("peer attempt superseded".into()));
    }
    if initiator {
        let mut tasks = JoinSet::new();
        let has_v6 = routes
            .iter()
            .any(|(_, path, _, _)| path.family == AddressFamily::Ipv6);
        for (path_route, path, candidates, mut receiver) in routes {
            let identity = identity.clone();
            let path_local = path.local_addr;
            let probe_log = PunchLog {
                peer,
                generation,
                local: path_local,
            };
            let path_progress = progress.clone();
            tasks.spawn(async move {
                if has_v6 && path.family == AddressFamily::Ipv4 {
                    time::sleep(crate::net::race::FAMILY_STAGGER).await;
                }
                let remote = if path.family == AddressFamily::Ipv6 {
                    match time::timeout(
                        crate::net::race::FAMILY_STAGGER,
                        punch_candidates(
                            &path.punch_socket,
                            &mut receiver,
                            &candidates,
                            &token,
                            punch,
                            path_progress.as_ref(),
                            probe_log,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(remote)) => remote,
                        _ => candidates[0], // IPv6 QUIC still verifies NodeId/TLS; a probe is optional.
                    }
                } else {
                    punch_candidates(
                        &path.punch_socket,
                        &mut receiver,
                        &candidates,
                        &token,
                        punch,
                        path_progress.as_ref(),
                        probe_log,
                    )
                    .await?
                };
                let mut ordered = vec![remote];
                for candidate in candidates {
                    if !ordered.contains(&candidate) {
                        ordered.push(candidate);
                    }
                }
                let mut dials = JoinSet::new();
                for (index, remote) in ordered.into_iter().enumerate() {
                    let identity = identity.clone();
                    let endpoint = path.endpoint.clone();
                    let dial_progress = path_progress.clone();
                    dials.spawn(async move {
                        time::sleep(crate::net::race::CANDIDATE_STAGGER * index as u32).await;
                        let attempt = udp_diag::QuicAttempt::start(
                            peer,
                            generation,
                            path_route,
                            "dial",
                            Some(path_local),
                            Some(remote),
                        );
                        let result = time::timeout(
                            crate::net::race::PATH_TIMEOUT,
                            PreparedTransport::dial(&endpoint, remote, &identity, peer),
                        )
                        .await;
                        if matches!(result, Ok(Ok(_)))
                            && dial_progress
                                .as_ref()
                                .is_some_and(|progress| !progress.begin_transport())
                        {
                            return Err(Error::Transport(
                                "peer attempt superseded after authenticated QUIC".into(),
                            ));
                        }
                        attempt.finish_dial(&result);
                        result.map_err(|_| {
                            Error::Transport(format!("{remote} authenticated path timeout"))
                        })?
                    });
                }
                crate::net::race::select_prepared(dials)
                    .await
                    .map(|prepared| (path_route, prepared))
            });
        }
        if let Some(relay) = relay {
            tasks.spawn(async move {
                let attempt = udp_diag::QuicAttempt::start(
                    peer,
                    generation,
                    route,
                    "relay_prepare",
                    None,
                    None,
                );
                let result = relay
                    .prepare(identity, peer, token)
                    .await
                    .map(|prepared| (route, prepared));
                attempt.finish(result.is_ok());
                result
            });
        }
        return finish_routed_prepared(tasks, cancel.as_mut()).await;
    }
    let mut probes = JoinSet::new();
    for (_, path, candidates, mut receiver) in routes {
        let progress = progress.clone();
        let probe_log = PunchLog {
            peer,
            generation,
            local: path.local_addr,
        };
        probes.spawn(async move {
            let _ = punch_candidates(
                &path.punch_socket,
                &mut receiver,
                &candidates,
                &token,
                punch,
                progress.as_ref(),
                probe_log,
            )
            .await;
            // Retain the token/source route even after a successful probe; Quinn's
            // incoming event is routed later by the generation-fenced actor.
            std::future::pending::<()>().await;
            drop(receiver);
        });
    }
    let mut authentication = JoinSet::new();
    let has_relay = relay.is_some();
    if let Some(relay) = relay {
        let relay_identity = identity.clone();
        authentication.spawn(async move {
            let attempt =
                udp_diag::QuicAttempt::start(peer, generation, route, "relay_wait", None, None);
            let result = relay
                .wait(relay_identity, peer, token)
                .await
                .map(|winner| (route, winner));
            attempt.finish(result.is_ok());
            result
        });
    }
    let deadline = time::sleep(if has_relay {
        crate::relay::RELAY_FALLBACK_DELAY
            + Duration::from_secs(3)
            + crate::relay::RELAY_ATTEMPT_TIMEOUT
            + APPLICATION_HANDSHAKE_TIMEOUT
    } else {
        QUIC_HANDSHAKE_TIMEOUT + APPLICATION_HANDSHAKE_TIMEOUT + Duration::from_secs(6)
    });
    tokio::pin!(deadline);
    let result = loop {
        tokio::select! {
            incoming = inbound.recv() => {
                let Some((incoming_route, incoming)) = incoming else { break Err(Error::Transport("incoming generation retired".into())); };
                if authentication.len() >= MAX_CANDIDATES { incoming.refuse(); continue; }
                let remote = incoming.remote_address();
                let attempt = udp_diag::QuicAttempt::start(
                    peer,
                    generation,
                    incoming_route,
                    "accept",
                    None,
                    Some(remote),
                );
                let identity = identity.clone();
                let progress = progress.clone();
                authentication.spawn(async move {
                    let result = authenticate_incoming(incoming, &identity, peer)
                        .await
                        .map(|connection| (incoming_route, ConnectionGuard::new(connection)))
                        .map_err(Error::Transport);
                    if result.is_ok()
                        && progress.as_ref().is_some_and(|progress| !progress.begin_transport())
                    {
                        return Err(Error::Transport(
                            "peer attempt superseded after authenticated incoming QUIC".into(),
                        ));
                    }
                    attempt.finish(result.is_ok());
                    result
                });
            }
            result = authentication.join_next(), if !authentication.is_empty() => {
                if let Some(Ok(Ok(winner))) = result { break Ok(winner); }
            }
            _ = wait_for_attempt_cancel(cancel.as_mut()) => {
                break Err(Error::Transport("peer attempt superseded".into()));
            }
            _ = &mut deadline => break Err(Error::Transport("all incoming paths timed out".into())),
        }
    };
    probes.abort_all();
    authentication.abort_all();
    while probes.join_next().await.is_some() {}
    while authentication.join_next().await.is_some() {}
    result
}

async fn finish_routed_prepared(
    mut tasks: JoinSet<Result<(NetworkRoute, PreparedTransport)>>,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<(NetworkRoute, ConnectionGuard)> {
    let mut failures = Vec::new();
    let selected = loop {
        tokio::select! {
            joined = tasks.join_next() => match joined {
                Some(Ok(Ok(selected))) => break Some(selected),
                Some(Ok(Err(error))) => failures.push(error.to_string()),
                Some(Err(error)) => failures.push(error.to_string()),
                None => break None,
            },
            _ = wait_for_attempt_cancel(cancel.as_deref_mut()) => {
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
                return Err(Error::Transport("peer attempt superseded".into()));
            }
        }
    };
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let (route, selected) = selected.ok_or_else(|| {
        Error::Transport(format!("no authenticated path: {}", failures.join("; ")))
    })?;
    let guard = time::timeout(crate::net::race::PATH_TIMEOUT, selected.finish())
        .await
        .map_err(|_| Error::Transport("selected identity handshake timed out".into()))??;
    let connection = guard.connection();
    tracing::info!(
        route,
        path_kind = if guard.is_relay() { "relay" } else { "direct" },
        family = %AddressFamily::of(connection.remote_address()),
        remote = %connection.remote_address(),
        "authenticated winner transport"
    );
    Ok((route, guard))
}

#[derive(Clone, Copy)]
pub(super) struct PunchLog {
    pub(super) peer: NodeId,
    pub(super) generation: u64,
    pub(super) local: SocketAddr,
}

impl PunchLog {
    fn record(self, level: LogLevel, message: std::fmt::Arguments<'_>) {
        record_log(
            Some(self.peer),
            Some(self.generation),
            level,
            format_args!("UDP {} · {message}", self.local),
        );
    }
}

pub(super) async fn punch_candidates(
    socket: &crate::transport::quic::PunchSocketHandle,
    events: &mut crate::transport::quic::PunchProbeReceiver,
    candidates: &[SocketAddr],
    token: &PunchToken,
    config: PunchConfig,
    progress: Option<&AttemptProgress>,
    log: PunchLog,
) -> Result<SocketAddr> {
    if candidates.len() > MAX_CANDIDATES {
        return Err(Error::Transport("对端候选地址超过桌面连接上限".into()));
    }
    let mut recorded_send = false;
    for attempt in 0..config.attempts {
        for candidate in candidates {
            match socket.send_probe_to(token, *candidate).await {
                Ok(()) if !recorded_send => {
                    recorded_send = true;
                    log.record(
                        LogLevel::Info,
                        format_args!("已发出首个打洞探测 → {candidate}"),
                    );
                }
                Ok(()) => {}
                Err(error) => debug!(%candidate, %error, attempt, "发送桌面打洞探测包失败"),
            }
        }
        match time::timeout(config.interval, events.recv()).await {
            Ok(Some(source)) => {
                log.record(
                    LogLevel::Info,
                    format_args!("收到令牌匹配的打洞探测 ← {source}"),
                );
                if progress.is_some_and(|progress| !progress.receive_punch()) {
                    return Err(Error::Transport(
                        "peer attempt superseded during punching".into(),
                    ));
                }
                // The first outbound probe may predate the remote token registration.
                // Reply to the validated actual source before stopping our probe loop.
                match socket.send_probe_to(token, source).await {
                    Ok(()) => log.record(LogLevel::Info, format_args!("已发送打洞回包 → {source}")),
                    Err(error) => {
                        log.record(
                            LogLevel::Warn,
                            format_args!("打洞回包发送失败 → {source} · {:?}", error.kind()),
                        );
                        return Err(error.into());
                    }
                }
                return Ok(source);
            }
            Ok(None) => return Err(Error::Transport("打洞令牌接收器已关闭".into())),
            Err(_) => {}
        }
    }
    let message = if recorded_send {
        "打洞超时，未收到令牌匹配的探测"
    } else {
        "打洞超时，无成功发送的探测，也未收到令牌匹配的探测"
    };
    log.record(LogLevel::Warn, format_args!("{message}"));
    Err(Error::Transport(format!(
        "打洞超时：未收到带正确令牌的探测回应（{} 个候选）",
        candidates.len()
    )))
}
