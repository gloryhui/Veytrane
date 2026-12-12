use super::*;

#[tokio::test]
async fn first_punch_timeout_rotates_both_peers_to_reachable_ports() {
    let (signal, server) = start_local_server().await;
    let a = Identity::generate();
    let b = Identity::generate();
    let ((networks, public, _, _, _proxies), blocked) = restricted_nat_harness_with_filter().await;
    let [mut a_primary, mut a_recovery, mut b_primary, mut b_recovery]: [DesktopNetwork; 4] =
        networks.try_into().ok().unwrap();
    let a_old = loopback_address(a_primary.paths[0].local_addr);
    let a_new = loopback_address(a_recovery.paths[0].local_addr);
    let b_old = loopback_address(b_primary.paths[0].local_addr);
    let b_new = loopback_address(b_recovery.paths[0].local_addr);
    for network in [
        &mut a_primary,
        &mut a_recovery,
        &mut b_primary,
        &mut b_recovery,
    ] {
        let advertised = public[&loopback_address(network.paths[0].local_addr)];
        network.paths[0].local_candidates = vec![Candidate::reflexive(advertised)];
        network.local_candidates = network.paths[0].local_candidates.clone();
    }
    // Refreshing only one side is insufficient. Retain both original sockets
    // but drop every path that still relies on either old port.
    for (left, right) in [(a_old, b_old), (a_old, b_new), (a_new, b_old)] {
        blocked
            .lock()
            .unwrap()
            .extend([(left, right), (right, left)]);
    }
    let mut ca = local_config(signal);
    ca.test_prepared_networks = TestPreparedNetworks::new([a_primary, a_recovery]);
    let mut cb = local_config(signal);
    cb.test_prepared_networks = TestPreparedNetworks::new([b_primary, b_recovery]);

    let (ha, mut ea) = spawn(a.clone(), ca).unwrap();
    let (hb, mut eb) = spawn(b.clone(), cb).unwrap();
    tokio::join!(wait_signal_online(&mut ea), wait_signal_online(&mut eb));
    ha.connect_peer(b.node_id()).unwrap();

    let connected_on = |events: mpsc::Receiver<SessionEvent>, target| async move {
        let mut events = events;
        while let Some(event) = events.recv().await {
            if matches!(event, SessionEvent::PeerState { peer, state, .. }
                if peer == target && state.is_connected())
            {
                return events;
            }
        }
        panic!("session ended before the fresh UDP path authenticated");
    };
    let (_ea, _eb) = time::timeout(Duration::from_secs(10), async {
        tokio::join!(connected_on(ea, b.node_id()), connected_on(eb, a.node_id()))
    })
    .await
    .expect("both peers must refresh their ports before another six-second punch round");
    assert_eq!(
        inspect(&ha).await[&b.node_id()].1.remote_address(),
        public[&b_new]
    );
    assert_eq!(
        inspect(&hb).await[&a.node_id()].1.remote_address(),
        public[&a_new]
    );
    ha.shutdown();
    hb.shutdown();
    server.abort();
}

#[tokio::test]
async fn repeated_punch_timeouts_release_losing_ports_and_stop_probing_on_success() {
    let (signal, server) = start_local_server().await;
    let a = Identity::generate();
    let b = Identity::generate();
    let ((mut networks, public, _, stats, _proxies), blocked) =
        restricted_nat_harness_with_endpoints(8).await;
    let mut b_networks = networks.split_off(4);
    let private = |network: &DesktopNetwork| loopback_address(network.paths[0].local_addr);
    let a_ports: Vec<_> = networks.iter().map(private).collect();
    let b_ports: Vec<_> = b_networks.iter().map(private).collect();
    for network in networks.iter_mut().chain(&mut b_networks) {
        network.paths[0].local_candidates = vec![Candidate::reflexive(public[&private(network)])];
        network.local_candidates = network.paths[0].local_candidates.clone();
    }
    let mut unused_families = Vec::new();
    if crate::net::family::ipv6_test_available() {
        let ipv6 = DesktopNetworkConfig {
            families: crate::net::NetworkFamilies::Ipv6Only,
            stun_servers: Vec::new(),
            include_loopback: true,
            ..Default::default()
        };
        for winner in [&mut networks[3], &mut b_networks[3]] {
            let mut extra = prepare_desktop_network(&ipv6).await.unwrap();
            unused_families.push(loopback_address(extra.paths[0].local_addr));
            winner.paths.append(&mut extra.paths);
        }
    }
    for (a_round, left) in a_ports.iter().enumerate() {
        for (b_round, right) in b_ports.iter().enumerate() {
            if (a_round, b_round) != (3, 3) {
                blocked
                    .lock()
                    .unwrap()
                    .extend([(*left, *right), (*right, *left)]);
            }
        }
    }

    let mut ca = local_config(signal);
    ca.test_prepared_networks = TestPreparedNetworks::new(networks);
    let mut cb = local_config(signal);
    cb.test_prepared_networks = TestPreparedNetworks::new(b_networks);
    let (ha, mut ea) = spawn(a.clone(), ca).unwrap();
    let (hb, mut eb) = spawn(b.clone(), cb).unwrap();
    tokio::join!(wait_signal_online(&mut ea), wait_signal_online(&mut eb));
    ha.connect_peer(b.node_id()).unwrap();

    let wait_winner = |mut events: mpsc::Receiver<SessionEvent>, target| async move {
        while let Some(event) = events.recv().await {
            if matches!(event, SessionEvent::PeerState { peer, state, .. }
                if peer == target && state.is_connected())
            {
                return events;
            }
        }
        panic!("session ended before both peers reached the third temporary ports");
    };
    let (_ea, _eb) = time::timeout(Duration::from_secs(25), async {
        tokio::join!(wait_winner(ea, b.node_id()), wait_winner(eb, a.node_id()))
    })
    .await
    .expect("both devices must reach their third temporary ports without slow backoff");

    let a_connection = inspect(&ha).await.remove(&b.node_id()).unwrap().1;
    let b_connection = inspect(&hb).await.remove(&a.node_id()).unwrap().1;
    assert_eq!(a_connection.remote_address(), public[&b_ports[3]]);
    assert_eq!(b_connection.remote_address(), public[&a_ports[3]]);
    for retired in a_ports[1..3]
        .iter()
        .chain(&b_ports[1..3])
        .chain(&unused_families)
    {
        assert!(
            std::net::UdpSocket::bind(retired).is_ok(),
            "losing temporary port {retired} must have been released"
        );
    }
    assert!(std::net::UdpSocket::bind(a_ports[3]).is_err());
    assert!(std::net::UdpSocket::bind(b_ports[3]).is_err());

    let punches = || {
        stats
            .lock()
            .unwrap()
            .values()
            .map(|stat| stat.punches)
            .sum::<usize>()
    };
    time::sleep(Duration::from_millis(300)).await;
    let before = punches();
    time::sleep(Duration::from_millis(650)).await;
    assert_eq!(punches(), before, "probe bursts must stop once connected");
    assert!(a_connection.close_reason().is_none());
    assert!(b_connection.close_reason().is_none());
    ha.shutdown();
    hb.shutdown();
    server.abort();
}

#[tokio::test]
async fn port_restricted_stale_primary_recovers_with_republished_socket_and_keeps_tcp() {
    for local_initiates in [true, false] {
        let (signal, server) = start_local_server().await;
        let a = Identity::generate();
        let b = Identity::generate();
        let mut c = Identity::generate();
        while should_initiate_quic(a.node_id(), c.node_id()) != local_initiates {
            c = Identity::generate();
        }

        // Keep normal reciprocal port filtering, then blackhole only A↔C
        // after their original authenticated connection has carried traffic.
        let ((networks, public, allowed, stats, _proxies), blocked) =
            restricted_nat_harness_with_filter().await;
        let [mut primary, mut healthy, mut remote, mut recovery]: [DesktopNetwork; 4] =
            networks.try_into().ok().unwrap();
        let primary_private = loopback_address(primary.paths[0].local_addr);
        let remote_private = loopback_address(remote.paths[0].local_addr);
        let recovery_private = loopback_address(recovery.paths[0].local_addr);
        let primary_public = public[&primary_private];
        let remote_public = public[&remote_private];
        let recovery_public = public[&recovery_private];
        for network in [&mut primary, &mut healthy, &mut remote, &mut recovery] {
            let address = public[&loopback_address(network.paths[0].local_addr)];
            let candidates = vec![Candidate::reflexive(address)];
            network.paths[0].local_candidates = candidates.clone();
            network.local_candidates = candidates;
        }

        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            // Exactly one backend stream is used. Recovery must not open a new one.
            let (mut stream, _) = echo.accept().await.unwrap();
            let (mut r, mut w) = stream.split();
            tokio::io::copy(&mut r, &mut w).await.unwrap();
        });
        let reserve = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = reserve.local_addr().unwrap();
        drop(reserve);
        let mut rule = crate::node::core::config::TunnelRule::new(
            "healthy-while-republishing-candidates",
            b.node_id().to_hex(),
            listen.port(),
            target,
        );
        rule.auto_start = true;
        let mut ca = local_config(signal);
        ca.test_prepared_networks = TestPreparedNetworks::new([primary, recovery]);
        let prepared_networks = ca.test_prepared_networks.clone();
        ca.tunnel_rules.push(rule.clone());
        let mut cb = local_config(signal);
        cb.test_prepared_networks = TestPreparedNetworks::new([healthy]);
        cb.allowed_forward_targets
            .push(service_grant("echo", target, vec![a.node_id().to_hex()]));
        let mut cc = local_config(signal);
        cc.test_prepared_networks = TestPreparedNetworks::new([remote]);
        // Keep C's advertised port fixed so its own rotation cannot repair the fixture.
        cc.network.local_port = remote_private.port();
        cc.network.advertise_only = true;

        let (hb, mut eb) = spawn(b.clone(), cb).unwrap();
        wait_signal_online(&mut eb).await;
        let (hc, mut ec) = spawn(c.clone(), cc).unwrap();
        wait_signal_online(&mut ec).await;
        // Give C a healthy peer as well, so its independent recovery policy
        // cannot globally refresh the test topology after its own failures.
        hc.connect_peer(b.node_id()).unwrap();
        wait_connected(&mut ec, &[b.node_id()]).await;
        let (ha, mut ea) = spawn(a.clone(), ca).unwrap();
        wait_specific_tunnel_state(&mut ea, &rule.id, TunnelRuntimeState::Running).await;
        let healthy_a = inspect(&ha).await[&b.node_id()].1.clone();
        let healthy_b = inspect(&hb).await[&a.node_id()].1.clone();

        let mut stream = tokio::net::TcpStream::connect(rule.listen).await.unwrap();
        let ticks = Arc::new(AtomicUsize::new(0));
        let tick_count = ticks.clone();
        let (stop, mut stopping) = watch::channel(false);
        let (first_echo, first) = oneshot::channel();
        let heartbeat = tokio::spawn(async move {
            let mut first_echo = Some(first_echo);
            loop {
                let value = tick_count.load(Ordering::SeqCst).to_le_bytes();
                time::timeout(Duration::from_secs(3), async {
                    stream.write_all(&value).await.unwrap();
                    let mut received = [0; std::mem::size_of::<usize>()];
                    stream.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, value);
                })
                .await
                .expect("the same TCP stream must echo throughout candidate recovery");
                tick_count.fetch_add(1, Ordering::SeqCst);
                if let Some(first_echo) = first_echo.take() {
                    let _ = first_echo.send(());
                }
                tokio::select! {
                    _ = time::sleep(Duration::from_millis(25)) => {},
                    _ = stopping.changed() => return,
                }
            }
        });
        time::timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap();

        ha.connect_peer(c.node_id()).unwrap();
        wait_connected(&mut ea, &[c.node_id()]).await;
        wait_connected(&mut ec, &[a.node_id()]).await;
        let (old_generation, old_path) = inspect(&ha).await[&c.node_id()].clone();
        assert_eq!(
            inspect(&hc).await[&a.node_id()].1.remote_address(),
            primary_public
        );
        blocked.lock().unwrap().extend([
            (primary_private, remote_private),
            (remote_private, primary_private),
        ]);
        let lost_at = time::Instant::now();
        time::timeout(Duration::from_secs(8), async {
            while !prepared_networks.0.lock().unwrap().is_empty() {
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the alternate socket must be prepared while the old path is being probed");
        assert!(old_path.close_reason().is_none());
        let preparing_observed = lost_at.elapsed();
        let mut states = Vec::new();
        let mut advertised_after = None;
        let recovered = time::timeout(Duration::from_secs(18), async {
            while let Some(event) = ea.recv().await {
                match event {
                    SessionEvent::Diagnostic(detail) if detail.contains("转入新候选配对") => {
                        advertised_after = Some(lost_at.elapsed());
                    }
                    SessionEvent::PeerState {
                        peer,
                        generation,
                        state,
                    } if peer == c.node_id() => {
                        let connected = state.is_connected() && generation != old_generation;
                        states.push((generation, state));
                        if connected {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            false
        })
        .await;
        assert!(
            matches!(recovered, Ok(true)),
            "automatic recovery must publish a reachable UDP candidate, initiator={local_initiates}, states={states:?}"
        );
        let advertised_after = advertised_after.expect("the new endpoint must be published");
        let probing_elapsed = advertised_after.saturating_sub(preparing_observed);
        assert!(
            (Duration::from_secs(9)..=Duration::from_secs(12)).contains(&probing_elapsed),
            "re-pairing must happen after one 10-second probe window: {probing_elapsed:?}"
        );
        assert!(old_path.close_reason().is_some());
        eprintln!(
            "local_initiates={local_initiates}: suspect at {preparing_observed:?}, new pairing at {advertised_after:?}, authenticated at {:?}",
            lost_at.elapsed()
        );

        // The address seen by each Quinn peer matches the simulated NAT mapping,
        // and C actually punched the new public port to open its filter.
        assert_eq!(
            inspect(&ha).await[&c.node_id()].1.remote_address(),
            remote_public
        );
        let deadline = time::Instant::now() + Duration::from_secs(5);
        loop {
            if inspect(&hc)
                .await
                .get(&a.node_id())
                .is_some_and(|(_, connection)| connection.remote_address() == recovery_public)
            {
                break;
            }
            assert!(
                time::Instant::now() < deadline,
                "C must authenticate A on the new public endpoint"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        assert!(allowed.lock().unwrap()[&remote_private].contains(&recovery_public));
        assert!(
            stats.lock().unwrap()[&primary_public]
                .dropped_sources
                .contains(&remote_private)
        );
        assert_eq!(
            inspect(&ha).await[&b.node_id()].1.stable_id(),
            healthy_a.stable_id()
        );
        assert_eq!(
            inspect(&hb).await[&a.node_id()].1.stable_id(),
            healthy_b.stable_id()
        );
        assert!(healthy_a.close_reason().is_none());
        assert!(healthy_b.close_reason().is_none());
        let recovered_at = ticks.load(Ordering::SeqCst);
        time::timeout(Duration::from_secs(3), async {
            while ticks.load(Ordering::SeqCst) <= recovered_at {
                time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the same TCP stream must also echo after recovery");
        assert!(recovered_at > 20);
        stop.send_replace(true);
        heartbeat.await.unwrap();
        ha.shutdown();
        hb.shutdown();
        hc.shutdown();
        drop((ha, hb, hc));
        echo_task.abort();
        server.abort();
    }
}

#[tokio::test]
async fn recovery_republishes_last_temporary_port_after_same_identity_reregistration() {
    let (signal, server) = start_local_server().await;
    let [remote, local] = {
        let mut identities = [Identity::generate(), Identity::generate()];
        identities.sort_by_key(|identity| identity.node_id());
        identities
    };
    let remote_socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let remote_candidate = Candidate::host(remote_socket.local_addr().unwrap());
    let mut remote_client =
        SignalingClient::connect_with_events(&signal.to_string(), &remote, vec![remote_candidate])
            .await
            .unwrap();

    let mut session_config = local_config(signal);
    session_config.network.families = crate::net::NetworkFamilies::Ipv4Only;
    let (local_handle, mut local_events) = spawn(local.clone(), session_config).unwrap();
    wait_signal_online(&mut local_events).await;
    local_handle.connect_peer(remote.node_id()).unwrap();

    let mut ports = [0; 4];
    for port in &mut ports {
        let offer = remote_client
            .wait_for_peer(local.node_id(), Duration::from_secs(10))
            .await
            .unwrap()
            .expect("expected the primary lookup and three recovery rounds");
        *port = offer.candidates[0].addr.port();
    }
    let [primary_port, _, _, last_port] = ports;
    assert_ne!(primary_port, last_port);

    drop(remote_client);
    let mut remote_client =
        SignalingClient::connect_with_events(&signal.to_string(), &remote, vec![remote_candidate])
            .await
            .unwrap();
    let offer = remote_client
        .resolve_peer(local.node_id(), Duration::from_secs(3))
        .await
        .unwrap();
    assert!(
        offer
            .candidates
            .iter()
            .all(|candidate| candidate.addr.port() == primary_port)
    );

    time::timeout(Duration::from_secs(16), async {
        loop {
            match remote_client
                .wait_for_peer(local.node_id(), Duration::from_secs(2))
                .await
                .unwrap()
            {
                Some(offer) if offer.candidates[0].addr.port() == last_port => break,
                Some(offer) => assert_eq!(offer.candidates[0].addr.port(), primary_port),
                None => remote_client.request_lookup(local.node_id()).await.unwrap(),
            }
        }
    })
    .await
    .expect("last temporary port republished");

    let address = ("127.0.0.1", last_port);
    assert!(std::net::UdpSocket::bind(address).is_err());
    local_handle
        .disconnect_peer(remote.node_id())
        .await
        .unwrap();
    time::timeout(Duration::from_secs(5), async {
        while std::net::UdpSocket::bind(address).is_err() {
            time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("manual disconnect must release the retained socket");

    local_handle.shutdown();
    server.abort();
}
