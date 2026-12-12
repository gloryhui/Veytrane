//! Distribution mode: per-device identities and a shared, service-scoped secret.
//! Neither process starts the general Agent, file store, Web UI or IPC server.
use super::runtime::{authorized_peers, log_connection_event, stop_control};
use crate::node::composition::forwarding::{self, ForwardManager};
use crate::node::composition::runtime;
use crate::node::composition::settings::NodeSettings;
use crate::node::core::config::{AllowedForwardTarget, TunnelRule};
use crate::node::core::control;
use crate::node::core::remote_auth::{RemoteVerifier, SecretPassword};
use crate::storage::permissions as private_access;
use crate::transport::diagnostic::history::{Metrics, Outcome, Stage, note, transport_generation};
use crate::{
    identity::{Identity, NodeId},
    instance_lock::InstanceLock,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub const LOCAL_URL: &str = "http://127.0.0.1:18081/";
const LISTEN: &str = "127.0.0.1:18081";
const TARGET: &str = "127.0.0.1:8080";
const SERVICE: &str = "sub2api";
const GATEWAY_MAX_PEERS: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientProfile {
    signal_server: String,
    server_node_id: String,
    password: String,
    #[serde(default)]
    signal_tls: Option<crate::discovery::signal_tls::SignalTlsClient>,
    #[serde(default)]
    relay_server: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GatewayProfile {
    signal_server: String,
    remote_auth: RemoteVerifier,
    signal_tls: Option<crate::discovery::signal_tls::SignalTlsClient>,
    relay_server: Option<String>,
}

fn error(message: impl ToString) -> io::Error {
    io::Error::other(message.to_string())
}

fn fixed_settings(root: PathBuf, signal: String) -> NodeSettings {
    let mut settings = NodeSettings::initial(root);
    settings.direct.enabled = false;
    settings.direct.lan_discovery = false;
    settings.signal_server = signal;
    settings.enable_files = false;
    settings.enable_speed = false;
    settings.enable_tcp = true;
    settings.auto_resume = false;
    settings
}

fn gateway_session(settings: &NodeSettings) -> io::Result<control::NodeSessionConfig> {
    settings
        .session()
        .map(|config| config.with_peer_capacity(GATEWAY_MAX_PEERS))
        .map_err(error)
}

impl ClientProfile {
    fn settings(&self, root: PathBuf) -> io::Result<NodeSettings> {
        let peer = NodeId::from_hex(&self.server_node_id).map_err(error)?;
        SecretPassword::new(self.password.clone()).map_err(error)?;
        let mut settings = fixed_settings(root, self.signal_server.clone());
        // The symmetric handshake requires a local challenge as well. Its
        // random secret is never shared, so it grants the gateway no incoming
        // rights on the recipient's computer and is not a second user setting.
        settings.remote_auth = Some(
            RemoteVerifier::create(&SecretPassword::generate().map_err(error)?).map_err(error)?,
        );
        settings.signal_tls = self.signal_tls.clone();
        settings.relay_server = self.relay_server.clone();
        settings.forwards = vec![TunnelRule {
            id: SERVICE.into(),
            name: "Sub2API".into(),
            peer_node_id: peer.to_hex(),
            listen: LISTEN.parse().unwrap(),
            // The node protocol uses service_ids, never a client-selected remote target.
            target: "127.0.0.1:1".parse().unwrap(),
            enabled: true,
            auto_start: true,
        }];
        settings.service_ids.insert(SERVICE.into(), SERVICE.into());
        settings.validate().map_err(error)?;
        Ok(settings)
    }
}

fn only_service(peers: &BTreeSet<String>) -> AllowedForwardTarget {
    AllowedForwardTarget {
        id: SERVICE.into(),
        name: "Sub2API".into(),
        target: TARGET.parse().unwrap(),
        allowed_peers: peers.iter().cloned().collect(),
        enabled: true,
    }
}

/// Admin-only provisioning. Existing identities/configurations are never replaced.
pub fn initialize_gateway(root: &Path, signal: String, password: String) -> io::Result<NodeId> {
    private_access::ensure_directory(root)?;
    let _lock = InstanceLock::acquire(&root.join("gateway.lock")).map_err(error)?;
    if root.join("gateway.json").exists() || root.join("identity.key").exists() {
        return Err(error("专用网关已初始化；禁止覆盖其身份或访问凭证"));
    }
    let secret = SecretPassword::new(password).map_err(error)?;
    let profile = GatewayProfile {
        signal_server: signal,
        remote_auth: RemoteVerifier::create(&secret).map_err(error)?,
        signal_tls: None,
        relay_server: None,
    };
    let mut settings = fixed_settings(root.to_owned(), profile.signal_server.clone());
    settings.remote_auth = Some(profile.remote_auth.clone());
    settings.validate().map_err(error)?;
    let identity = Identity::generate();
    identity.save(&root.join("identity.key")).map_err(error)?;
    // The enclosing directory is private; no cleartext password is saved here.
    std::fs::write(
        root.join("gateway.json"),
        serde_json::to_vec_pretty(&profile).map_err(error)?,
    )?;
    Ok(identity.node_id())
}

pub async fn run_gateway(root: &Path) -> io::Result<()> {
    private_access::ensure_directory(root)?;
    let _lock = InstanceLock::acquire(&root.join("gateway.lock")).map_err(error)?;
    let identity = Identity::load(&root.join("identity.key")).map_err(error)?;
    let _history = crate::transport::diagnostic::history::start(root);
    let profile: GatewayProfile =
        serde_json::from_slice(&std::fs::read(root.join("gateway.json"))?)
            .map_err(|_| error("专用网关配置无效"))?;
    let mut settings = fixed_settings(root.to_owned(), profile.signal_server);
    settings.remote_auth = Some(profile.remote_auth);
    settings.signal_tls = profile.signal_tls;
    settings.relay_server = profile.relay_server;
    settings.services = vec![only_service(&BTreeSet::new())];
    println!("Veytrane Gateway for Sub2API started; files/speed/management disabled");
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    let mut generation = 0u64;
    let mut last_recovery: Option<String> = None;
    loop {
        generation = generation.saturating_add(1);
        let started = Instant::now();
        let (control, mut events) = runtime::spawn(identity.clone(), gateway_session(&settings)?)?;
        let mut allowed = BTreeSet::new();
        let mut policy = crate::node::products::recovery::GatewayRecovery::default();
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let host_recovery = super::platform_recovery::wait(control.clone());
        tokio::pin!(host_recovery);
        let mut status_tick = Instant::now() - Duration::from_secs(2);
        println!("专用网关网络代次 {generation}：重新收集网络地址并登记信令。");
        let refresh = loop {
            tokio::select! {
                _ = &mut shutdown => break None,
                reason = &mut host_recovery => break Some(reason.to_string()),
                event = events.recv() => match event {
                    Some(event) => {policy.event(started.elapsed(), &event);log_connection_event(&event);},
                    None => break Some("网络核心已退出，自动重新建立连接".into()),
                },
                _ = interval.tick() => {
                    let snapshot = match control.snapshot() {Ok(s)=>s, Err(e)=>break Some(e.to_string())};
                    if status_tick.elapsed() >= Duration::from_secs(2) {
                        // Private, non-authoritative diagnostics; never a management API.
                        let status=serde_json::json!({"core_generation":generation,"node_id":identity.node_id().to_hex(),"signal":snapshot.signal,"peers":snapshot.peers,"last_recovery":last_recovery});
                        let pending=root.join("runtime.pending.json");
                        if std::fs::write(&pending,status.to_string()).and_then(|()|std::fs::rename(&pending,root.join("runtime.json"))).is_err() {
                            eprintln!("无法更新网关运行状态文件；业务连接继续运行");
                        }
                        status_tick=Instant::now();
                    }
                    if let Some(reason)=policy.reason(started.elapsed(),&snapshot) {break Some(reason.into());}
                    let next = authorized_peers(snapshot);
                    if next != allowed {
                        if let Err(e)=control.update_tunnel_settings(vec![only_service(&next)], vec![]) {break Some(e);}
                        println!("Password-authorized devices: {}", next.len());
                        allowed = next;
                    }
                }
            }
        };
        stop_control(control).await;
        let Some(reason) = refresh else {
            return Ok(());
        };
        println!("自动恢复：{reason}。身份和访问凭证保持不变。");
        last_recovery = Some(reason);
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

pub async fn run_client(embedded_profile: &str) -> io::Result<()> {
    let profile: ClientProfile = serde_json::from_str(embedded_profile)
        .map_err(|_| error("此构建没有有效的专用访问凭证，请使用正式分发包"))?;
    let root = dirs::data_local_dir()
        .ok_or_else(|| error("无法找到当前用户的数据目录"))?
        .join("Sub2API-Client");
    private_access::ensure_directory(&root)?;
    let _lock = InstanceLock::acquire(&root.join("client.lock"))
        .map_err(|_| error("程序已经启动，或无法访问本机数据目录"))?;
    let settings = profile.settings(root.clone())?;
    let identity = Identity::load_or_create(&root.join("identity.key")).map_err(error)?;
    let _history = crate::transport::diagnostic::history::start(&root);
    println!(
        "Veytrane for Sub2API\n本地地址：{LOCAL_URL}\n设备身份：{}\n保持此窗口运行；按 Ctrl+C 停止。",
        identity.node_id()
    );
    let peer = NodeId::from_hex(&profile.server_node_id).map_err(error)?;
    let password = SecretPassword::new(profile.password.clone()).map_err(error)?;
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    let mut opened = false;
    loop {
        let mut session = settings.session().map_err(error)?;
        session.tunnel_rules.clear();
        let mut waiting = session.wait_for_online(peer);
        let (control, mut events) = runtime::spawn(identity.clone(), session)?;
        let mut forwards = ForwardManager::default();
        let prepared = match forwarding::prepare(
            &forwards,
            &settings,
            &control,
            forwarding::PrepareMode::Apply,
        )
        .await
        {
            Ok(plan) => plan,
            Err(_) => {
                stop_control(control).await;
                return Err(error("本机端口 18081 已被占用。请关闭占用程序后重试。"));
            }
        };
        let _ = forwards.commit(prepared);
        let mut connection_updates = control.connection_updates(peer).await.map_err(error)?;
        control
            .connect_peer_with_password(peer, password.clone())
            .map_err(error)?;
        let recovery = super::platform_recovery::wait(control.clone());
        tokio::pin!(recovery);
        let mut interval = tokio::time::interval(Duration::from_secs(3));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous = None;
        let started = Instant::now();
        let mut watchdog = crate::node::products::recovery::ClientRecovery::default();
        let mut directory_tick = Instant::now() - Duration::from_secs(15);
        println!("正在连接；网络恢复后会自动重试…");
        let restart = loop {
            tokio::select! {
                _ = &mut shutdown => break false,
                _ = &mut recovery => break true,
                changed = waiting.changed() => {
                    if changed.is_err() { break true; }
                    if waiting.borrow().is_some() {
                        println!("专用接入节点尚未上线，上线后自动连接。");
                        watchdog = super::recovery::ClientRecovery::default();
                        previous = None;
                    }
                    interval.reset_immediately();
                }
                changed = connection_updates.changed() => {
                    if changed.is_err() { break true; }
                    interval.reset_immediately();
                }
                event = events.recv() => match event {
                    Some(event) => log_connection_event(&event),
                    None => break true,
                },
                _ = interval.tick() => {
                    if waiting.borrow().is_some() { continue; }
                    let connection = connection_updates.borrow().clone()
                        .filter(|connection| connection.close_reason().is_none());
                    let Some(connection) = connection else {
                        let _ = control.request_peer_connection(peer);
                        if previous.take().is_some() {
                            println!("设备通道中断，正在自动重连…");
                        }
                        if let Some(reason) = watchdog.sample(started.elapsed(), false, false, None) {
                            println!("自动恢复：{reason}。");
                            break true;
                        }
                        continue;
                    };
                    let probe_started = Instant::now();
                    let probe = http_probe(LISTEN).await;
                    if connection.close_reason().is_some() || connection_updates.has_changed().unwrap_or(true) {
                        continue;
                    }
                    let generation = transport_generation(peer, connection.stable_id());
                    if previous != Some((generation, probe)) {
                        probe.report(peer, generation, probe_started.elapsed());
                        previous = Some((generation, probe));
                    }
                    let directory = if !probe.responded() && directory_tick.elapsed() >= Duration::from_secs(15) {
                        directory_tick = Instant::now();
                        let result = tokio::time::timeout(Duration::from_secs(3), control.list_services(peer)).await;
                        let accessible = matches!(result, Ok(Ok(ref entries)) if entries.iter().any(|entry| entry.id == SERVICE));
                        Some(accessible)
                    } else { None };
                    if let Some(reason) = watchdog.sample(started.elapsed(), true, probe.responded(), directory) {
                        println!("自动恢复：{reason}。");
                        break true;
                    }
                    if probe.ready() && !opened {
                        if open_browser().is_err() { println!("请在浏览器打开：{LOCAL_URL}"); }
                        opened = true;
                    }
                }
            }
        };
        forwards.shutdown().await;
        stop_control(control).await;
        if !restart {
            return Ok(());
        }
        println!("正在重建网络并重新连接，设备身份保持不变…");
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpProbe {
    Unavailable,
    Timeout,
    Invalid,
    Response(u16),
}

impl HttpProbe {
    fn responded(self) -> bool {
        matches!(self, Self::Response(_))
    }

    fn ready(self) -> bool {
        matches!(self, Self::Response(200..=299 | 301..=303 | 307 | 308))
    }

    fn parse(line: &[u8]) -> Self {
        let Some(status) = line
            .strip_suffix(b"\r\n")
            .and_then(|line| {
                line.strip_prefix(b"HTTP/1.1 ")
                    .or_else(|| line.strip_prefix(b"HTTP/1.0 "))
            })
            .and_then(|rest| rest.split(|byte| *byte == b' ').next())
            .filter(|code| code.len() == 3 && code.iter().all(u8::is_ascii_digit))
            .and_then(|code| std::str::from_utf8(code).ok()?.parse::<u16>().ok())
            .filter(|code| (200..=599).contains(code))
        else {
            return Self::Invalid;
        };
        Self::Response(status)
    }

    fn report(self, peer: NodeId, generation: Option<u64>, elapsed: Duration) {
        let outcome = match self {
            Self::Response(code) if self.ready() => {
                println!("Sub2API 已就绪（HTTP {code}）：{LOCAL_URL}");
                Outcome::Ready
            }
            Self::Response(401) => {
                println!("Sub2API 需要身份验证（HTTP 401）：{LOCAL_URL}");
                Outcome::Rejected
            }
            Self::Response(403) => {
                println!("Sub2API 拒绝访问（HTTP 403）。");
                Outcome::Rejected
            }
            Self::Response(code) => {
                println!("Sub2API 暂未就绪（HTTP {code}），等待服务恢复…");
                Outcome::Failed
            }
            Self::Invalid => {
                println!("Sub2API 返回的 HTTP 状态行无效。");
                Outcome::Failed
            }
            Self::Timeout => {
                println!("Sub2API 响应超时，正在重试…");
                Outcome::Timeout
            }
            Self::Unavailable => {
                println!("设备通道已连接，等待 Sub2API 服务响应…");
                Outcome::Unavailable
            }
        };
        note(
            Some(peer),
            generation,
            Stage::HttpProbe,
            outcome,
            Metrics {
                http_status: match self {
                    Self::Response(code) => Some(code),
                    _ => None,
                },
                elapsed_ms: Some(elapsed.as_millis() as u64),
                ..Default::default()
            },
        );
    }
}

async fn http_probe(address: &str) -> HttpProbe {
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let mut tcp = tokio::net::TcpStream::connect(address).await?;
        tcp.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:18081\r\nConnection: close\r\n\r\n")
            .await?;
        let mut line = Vec::new();
        let mut reader = BufReader::new(tcp.take(1024));
        if reader.read_until(b'\n', &mut line).await? == 0 {
            return Ok(HttpProbe::Unavailable);
        }
        Ok::<_, io::Error>(HttpProbe::parse(&line))
    })
    .await;
    match result {
        Ok(Ok(probe)) => probe,
        Ok(Err(_)) => HttpProbe::Unavailable,
        Err(_) => HttpProbe::Timeout,
    }
}

fn open_browser() -> io::Result<()> {
    #[cfg(windows)]
    let result = std::process::Command::new("cmd")
        .args(["/D", "/C", "start", "", LOCAL_URL])
        .status();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(LOCAL_URL).status();
    #[cfg(not(any(windows, target_os = "macos")))]
    let result = std::process::Command::new("xdg-open")
        .arg(LOCAL_URL)
        .status();
    result.and_then(|s| {
        if s.success() {
            Ok(())
        } else {
            Err(error("browser launch failed"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::core::control::{NodeSnapshot, PeerSnapshot};

    #[test]
    fn http_probe_requires_a_complete_final_status() {
        for line in [
            &b"HTTP/1.1 200"[..],
            b"HTTP/1.1 2000 OK\r\n",
            b"HTTP/1.2 200 OK\r\n",
            b"HTTP/1.1 +20 OK\r\n",
            b"HTTP/1.1 100 Continue\r\n",
            b"HTTP/1.1 600 Invalid\r\n",
            b"HTTP/1.0 200 OK\n",
        ] {
            assert_eq!(HttpProbe::parse(line), HttpProbe::Invalid);
        }
        assert!(!HttpProbe::Invalid.responded());
        assert!(!HttpProbe::Timeout.ready());
        assert!(!HttpProbe::Unavailable.responded());
    }

    #[tokio::test]
    async fn http_probe_separates_page_readiness_from_transport_health() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        for (code, ready) in [
            (200, true),
            (302, true),
            (308, true),
            (304, false),
            (401, false),
            (403, false),
            (404, false),
            (500, false),
            (503, false),
        ] {
            let serve = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 256];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream.write_all(b"HTTP/1.0 ").await.unwrap();
                let response = format!("{code} Test\r\nConnection: close\r\n\r\n");
                stream.write_all(response.as_bytes()).await.unwrap();
            };
            let (probe, ()) = tokio::join!(http_probe(&address), serve);
            assert_eq!(probe, HttpProbe::Response(code));
            assert!(probe.responded());
            assert_eq!(probe.ready(), ready);
        }
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 256];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream.write_all(b"HTTP/1.1 200 ").await.unwrap();
            stream.write_all(&[b'a'; 1024]).await.unwrap();
            stream.write_all(b"\r\n").await.unwrap();
        };
        let (probe, ()) = tokio::join!(http_probe(&address), serve);
        assert_eq!(probe, HttpProbe::Invalid);
    }

    #[test]
    fn profile_cannot_select_ports_targets_or_management_features() {
        let server = Identity::generate().node_id().to_hex();
        let profile = serde_json::json!({"signal_server":"127.0.0.1:8900", "server_node_id":server, "password":"a7B8c9D0e1F2"});
        let parsed: ClientProfile = serde_json::from_value(profile.clone()).unwrap();
        let settings = parsed.settings(std::env::temp_dir()).unwrap();
        assert!(!settings.enable_files && !settings.enable_speed);
        assert!(settings.services.is_empty() && settings.trusted_devices.is_empty());
        assert!(!settings.direct.enabled && !settings.direct.lan_discovery);
        assert_eq!(settings.forwards.len(), 1);
        assert_eq!(settings.forwards[0].listen.to_string(), LISTEN);
        assert_eq!(settings.service_ids[&settings.forwards[0].id], SERVICE);
        for key in [
            "listen",
            "target",
            "enable_files",
            "services",
            "admin_token",
        ] {
            let mut altered = profile.clone();
            altered[key] = serde_json::json!("override");
            assert!(serde_json::from_value::<ClientProfile>(altered).is_err());
        }
    }

    #[test]
    fn gateway_gets_large_instance_capacity_while_other_sessions_keep_default() {
        let settings = fixed_settings(std::env::temp_dir(), "127.0.0.1:8900".into());
        assert_eq!(
            settings.session().unwrap().max_peers,
            crate::node::core::network_state::DEFAULT_MAX_PEERS
        );
        assert_eq!(
            gateway_session(&settings).unwrap().max_peers,
            GATEWAY_MAX_PEERS
        );
    }

    #[test]
    fn only_connected_password_authenticated_devices_receive_the_fixed_service() {
        let mut snapshot = NodeSnapshot::default();
        for (i, phase, password, trusted) in [
            (1, "connected", true, false),
            (2, "connected", false, true),
            (3, "disconnected", true, false),
            (4, "authorization_pending", false, false),
        ] {
            let id = Identity::generate().node_id().to_hex();
            snapshot.peers.insert(
                i.to_string(),
                PeerSnapshot {
                    node_id: id,
                    phase: phase.into(),
                    inbound_password: password,
                    inbound_trusted: trusted,
                    ..Default::default()
                },
            );
        }
        let allowed = snapshot.peers["1"].node_id.clone();
        let peers = authorized_peers(snapshot);
        assert_eq!(peers, BTreeSet::from([allowed.clone()]));
        let service = only_service(&peers);
        assert_eq!(service.allowed_peers, vec![allowed]);
        assert_eq!(service.id, "sub2api");
        assert_eq!(service.target.to_string(), TARGET);
    }

    #[test]
    fn initialization_refuses_to_overwrite_a_preexisting_identity() {
        let root =
            std::env::temp_dir().join(format!("sub2api-init-{:032x}", rand::random::<u128>()));
        private_access::ensure_directory(&root).unwrap();
        let identity = Identity::generate();
        identity.save(&root.join("identity.key")).unwrap();
        assert!(initialize_gateway(&root, "127.0.0.1:8900".into(), "a7B8c9D0e1F2".into()).is_err());
        assert_eq!(
            Identity::load(&root.join("identity.key"))
                .unwrap()
                .node_id(),
            identity.node_id()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn two_distinct_identities_share_only_sub2api_and_wrong_password_is_denied() {
        use crate::node::core::control::NodeSessionConfig;
        use crate::node::core::dispatch;
        use crate::node::core::services;
        use crate::node::core::wire::StreamKind;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let signal = listener.local_addr().unwrap().to_string();
        let signaling = tokio::spawn(crate::discovery::signal::run_signal_server_on(listener));
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_address = target.local_addr().unwrap();
        let echo = tokio::spawn(async move {
            while let Ok((mut tcp, _)) = target.accept().await {
                tokio::spawn(async move {
                    let mut bytes = [0; 5];
                    if tcp.read_exact(&mut bytes).await.is_ok() {
                        let _ = tcp.write_all(&bytes).await;
                    }
                });
            }
        });
        let local = || {
            let mut c = NodeSessionConfig::new(&signal);
            c.enable_files = false;
            c.enable_speed = false;
            c.remote_auth =
                Some(RemoteVerifier::create(&SecretPassword::generate().unwrap()).unwrap());
            c.network.stun_servers.clear();
            c.network.include_loopback = true;
            c
        };
        let gateway_id = Identity::generate();
        let peer = gateway_id.node_id();
        let password = SecretPassword::new("a7B8c9D0e1F2".into()).unwrap();
        let mut config = local();
        config.remote_auth = Some(RemoteVerifier::create(&password).unwrap());
        let (gateway, mut events) = runtime::spawn(gateway_id, config).unwrap();
        let authorizer = gateway.clone();
        let grants = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            let mut allowed = BTreeSet::new();
            loop {
                tokio::select! {
                    event = events.recv() => if event.is_none() { break },
                    _ = interval.tick() => {
                        let next = authorized_peers(authorizer.snapshot().unwrap());
                        if next != allowed {
                            let mut service = only_service(&next);
                            service.target = target_address;
                            authorizer.update_tunnel_settings(vec![service], vec![]).unwrap();
                            allowed = next;
                        }
                    }
                }
            }
        });
        let first = Identity::generate();
        let second = Identity::generate();
        assert_ne!(first.node_id(), second.node_id());
        let (a, mut ea) = runtime::spawn(first, local()).unwrap();
        let (b, mut eb) = runtime::spawn(second, local()).unwrap();
        let drain_a = tokio::spawn(async move { while ea.recv().await.is_some() {} });
        let drain_b = tokio::spawn(async move { while eb.recv().await.is_some() {} });
        tokio::time::timeout(Duration::from_secs(10), async {
            while [&gateway, &a, &b]
                .iter()
                .any(|c| c.snapshot().unwrap().signal != "online")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        for client in [&a, &b] {
            client
                .connect_peer_with_password(peer, password.clone())
                .unwrap();
            let mut updates = client.connection_updates(peer).await.unwrap();
            let connection = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let Some(c) = updates.borrow().clone() {
                        break c;
                    }
                    updates.changed().await.unwrap();
                }
            })
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "{e}: client={:?}, gateway={:?}",
                    client.snapshot(),
                    gateway.snapshot()
                )
            });
            let entries = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let entries = services::list(&connection).await.unwrap();
                    if !entries.is_empty() {
                        break entries;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, "sub2api");
            let mut stream = services::open_tcp(&connection, "sub2api").await.unwrap();
            stream.send.write_all(b"hello").await.unwrap();
            let mut reply = [0; 5];
            stream.recv.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"hello");
            for forbidden in ["ubuntu-admin", "samba", "streamdesk", "other-service"] {
                assert!(services::open_tcp(&connection, forbidden).await.is_err());
            }
            for kind in [StreamKind::File, StreamKind::Speed] {
                let mut stream = dispatch::open_bi(&connection, kind).await.unwrap();
                stream.send.finish().unwrap();
                let result =
                    tokio::time::timeout(Duration::from_secs(3), stream.recv.read(&mut [0; 1]))
                        .await
                        .unwrap();
                assert!(result.is_err(), "disabled file/speed stream must be reset");
            }
        }
        assert_eq!(authorized_peers(gateway.snapshot().unwrap()).len(), 2);
        let (bad, mut bad_events) = runtime::spawn(Identity::generate(), local()).unwrap();
        let drain_bad = tokio::spawn(async move { while bad_events.recv().await.is_some() {} });
        tokio::time::timeout(Duration::from_secs(10), async {
            while bad.snapshot().unwrap().signal != "online" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        bad.connect_peer_with_password(peer, SecretPassword::new("Wrong7Pass9".into()).unwrap())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if bad
                    .snapshot()
                    .unwrap()
                    .peers
                    .values()
                    .any(|p| p.phase == "failed")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert!(bad.list_services(peer).await.is_err());
        grants.abort();
        for client in [a, b, bad, gateway] {
            stop_control(client).await;
        }
        for task in [drain_a, drain_b, drain_bad] {
            task.abort();
        }
        signaling.abort();
        echo.abort();
    }

    #[tokio::test]
    #[ignore = "requires SUB2API_LIVE_PROFILE and an explicitly deployed isolated gateway"]
    async fn deployed_gateway_accepts_an_independent_identity_and_only_sub2api() {
        use crate::node::core::services;
        let path = std::env::var_os("SUB2API_LIVE_PROFILE").expect("private profile path required");
        let profile: ClientProfile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let identity = Identity::generate();
        let id = identity.node_id();
        let peer = NodeId::from_hex(&profile.server_node_id).unwrap();
        let mut session = profile
            .settings(std::env::temp_dir())
            .unwrap()
            .session()
            .unwrap();
        session.tunnel_rules.clear(); // No local listeners or existing Mac configuration.
        let (control, mut events) = runtime::spawn(identity, session).unwrap();
        let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
        let mut updates = control.connection_updates(peer).await.unwrap();
        control
            .connect_peer_with_password(peer, SecretPassword::new(profile.password).unwrap())
            .unwrap();
        let connection = tokio::time::timeout(Duration::from_secs(75), async {
            loop {
                if let Some(c) = updates.borrow().clone() { break c; }
                tokio::select! {
                    result = updates.changed() => result.unwrap(),
                    _ = tokio::time::sleep(Duration::from_secs(3)) => { let _ = control.request_peer_connection(peer); }
                }
            }
        }).await.unwrap();
        let entries = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let entries = services::list(&connection).await.unwrap();
                if !entries.is_empty() {
                    break entries;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, SERVICE);
        let forbidden = ["ubuntu-admin", "samba", "streamdesk"];
        for service in forbidden {
            assert!(services::open_tcp(&connection, service).await.is_err());
        }
        let mut stream = services::open_tcp(&connection, SERVICE).await.unwrap();
        stream
            .send
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut header = [0; 12];
        tokio::time::timeout(Duration::from_secs(10), stream.recv.read_exact(&mut header))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&header, b"HTTP/1.1 200");
        println!(
            "{}",
            serde_json::json!({"client_node_id":id.to_hex(),"gateway_node_id":peer.to_hex(),"http_status":200,"visible_services":[SERVICE],"denied_services":forbidden,"existing_mac_state_modified":false})
        );
        drop(stream);
        stop_control(control).await;
        drain.abort();
    }
}
