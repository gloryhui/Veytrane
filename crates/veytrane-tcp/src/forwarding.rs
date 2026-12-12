//! Transactional TCP listeners. Accepted flows outlive individual rule stops.

use crate::{
    DEFAULT_MAX_NODE_TCP_STREAMS, DEFAULT_MAX_TUNNEL_STREAMS, ForwardStreamOwner, bridge_tcp,
    rules::TunnelRule,
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
    task::JoinHandle,
};
use veytrane_transport::{
    error::{Error, Result},
    identity::NodeId,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForwardStage {
    Listener,
    Wait,
    Open,
    Bridge,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForwardOutcome {
    Ready,
    Failed,
    Timeout,
    Unavailable,
    Rejected(veytrane_node::wire::NodeErrorCode),
}

impl From<&crate::services::ServiceError> for ForwardOutcome {
    fn from(error: &crate::services::ServiceError) -> Self {
        use crate::services::ServiceError;
        match error {
            ServiceError::Rejected(code) => Self::Rejected(*code),
            ServiceError::Timeout => Self::Timeout,
            ServiceError::Other(_) => Self::Failed,
        }
    }
}

pub struct ForwardEvent<'a> {
    pub peer: Option<NodeId>,
    pub stable_id: Option<usize>,
    pub rule: Option<&'a str>,
    pub stage: ForwardStage,
    pub outcome: ForwardOutcome,
    pub elapsed: Option<Duration>,
    pub os_error: Option<i32>,
    pub count: Option<u64>,
}

pub type ForwardObserver = dyn for<'a> Fn(ForwardEvent<'a>) + Send + Sync;

#[derive(Clone)]
struct PeerDiagnostic {
    peer: NodeId,
    observer: Arc<ForwardObserver>,
}

#[allow(clippy::too_many_arguments)]
fn notify(
    diagnostic: Option<&PeerDiagnostic>,
    rule: &str,
    stable_id: Option<usize>,
    stage: ForwardStage,
    outcome: ForwardOutcome,
    elapsed: Option<Duration>,
    os_error: Option<i32>,
    count: Option<u64>,
) {
    if let Some(diagnostic) = diagnostic {
        (diagnostic.observer)(ForwardEvent {
            peer: Some(diagnostic.peer),
            stable_id,
            rule: Some(rule),
            stage,
            outcome,
            elapsed,
            os_error,
            count,
        });
    }
}

fn os_error(error: &Error) -> Option<i32> {
    match error {
        Error::Io(error) => error.raw_os_error(),
        _ => None,
    }
}

#[derive(Clone)]
pub struct PeerConnection {
    updates: watch::Receiver<Option<quinn::Connection>>,
    reconnect: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    diagnostic: Option<PeerDiagnostic>,
}

impl PeerConnection {
    pub fn new(
        updates: watch::Receiver<Option<quinn::Connection>>,
        reconnect: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            updates,
            reconnect: Arc::new(reconnect),
            diagnostic: None,
        }
    }

    pub fn with_diagnostic(mut self, peer: NodeId, observer: Arc<ForwardObserver>) -> Self {
        self.diagnostic = Some(PeerDiagnostic { peer, observer });
        self
    }

    fn stable_id(&self) -> Option<usize> {
        self.updates
            .borrow()
            .as_ref()
            .filter(|connection| connection.close_reason().is_none())
            .map(|connection| connection.stable_id())
    }
}

#[derive(Serialize)]
pub struct ForwardSnapshot {
    active_streams: usize,
    manually_stopped: HashSet<String>,
    rules: Vec<RuleStatus>,
}

#[derive(Serialize)]
struct RuleStatus {
    id: String,
    listen: SocketAddr,
    listening: bool,
    peer_ready: bool,
    last_error: Option<String>,
}

#[derive(Clone)]
struct Route {
    peer: PeerConnection,
    service: String,
    rule: String,
}
struct Running {
    listen: SocketAddr,
    route: watch::Sender<Route>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    error: Arc<std::sync::Mutex<Option<String>>>,
    bind_error: Arc<std::sync::Mutex<Option<String>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PrepareMode<'rule> {
    Restore,
    Apply,
    Start(&'rule str),
}

pub struct Prepared {
    known: HashSet<String>,
    forced_start: Option<String>,
    desired: HashMap<String, (SocketAddr, Route)>,
    additions: HashMap<String, std::io::Result<TcpListener>>,
}
pub struct ForwardManager {
    suppressed: HashSet<String>,
    active: HashMap<String, Running>,
    owner: Arc<ForwardStreamOwner>,
}
impl Default for ForwardManager {
    fn default() -> Self {
        Self {
            active: HashMap::new(),
            suppressed: HashSet::new(),
            owner: Arc::new(ForwardStreamOwner::new(DEFAULT_MAX_NODE_TCP_STREAMS)),
        }
    }
}
impl ForwardManager {
    pub async fn prepare<Resolve, ResolveFuture>(
        &self,
        rules: &[TunnelRule],
        service_ids: &HashMap<String, String>,
        mode: PrepareMode<'_>,
        resolve: Resolve,
    ) -> Result<Prepared>
    where
        Resolve: Fn(NodeId) -> ResolveFuture,
        ResolveFuture: Future<Output = Result<PeerConnection>>,
    {
        let start = match mode {
            PrepareMode::Start(rule) => Some(rule),
            _ => None,
        };
        let mut plan = Prepared {
            known: rules.iter().map(|r| r.id.clone()).collect(),
            forced_start: start.map(str::to_owned),
            desired: HashMap::new(),
            additions: HashMap::new(),
        };
        for rule in rules.iter().filter(|r| {
            r.enabled
                && (start == Some(r.id.as_str())
                    || (!self.suppressed.contains(&r.id)
                        && (r.auto_start || self.active.contains_key(&r.id))))
        }) {
            let peer = resolve(NodeId::from_hex(&rule.peer_node_id)?).await?;
            let diagnostic = peer.diagnostic.clone();
            let service = service_ids
                .get(&rule.id)
                .ok_or_else(|| Error::Protocol("转发缺少服务 ID".into()))?
                .clone();
            let route = Route {
                peer,
                service,
                rule: rule.id.clone(),
            };
            if self.active.get(&rule.id).is_none_or(|old| {
                old.listen != rule.listen
                    || old.task.is_finished()
                    || (start == Some(rule.id.as_str()) && old.bind_error.lock().unwrap().is_some())
            }) {
                // A port swap cannot be prepared while its previous listener owns it.
                let listener = bind_listener(rule.listen, diagnostic.as_ref(), &rule.id).await;
                if mode != PrepareMode::Restore {
                    plan.additions.insert(rule.id.clone(), Ok(listener?));
                } else {
                    plan.additions.insert(rule.id.clone(), listener);
                }
            }
            plan.desired.insert(rule.id.clone(), (rule.listen, route));
        }
        Ok(plan)
    }
    pub fn commit(&mut self, mut plan: Prepared) -> Vec<JoinHandle<()>> {
        self.suppressed.retain(|id| plan.known.contains(id));
        if let Some(id) = &plan.forced_start {
            self.suppressed.remove(id);
        }
        let mut retired = vec![];
        let removed = self
            .active
            .keys()
            .filter(|id| !plan.desired.contains_key(*id) || plan.additions.contains_key(*id))
            .cloned()
            .collect::<Vec<_>>();
        for id in removed {
            if let Some(old) = self.active.remove(&id) {
                old.stop.send_replace(true);
                retired.push(old.task);
            }
        }
        for (id, (listen, route)) in plan.desired {
            if let Some(old) = self.active.get(&id) {
                old.route.send_replace(route);
                *old.error.lock().unwrap() = None;
                continue;
            }
            let initial = plan
                .additions
                .remove(&id)
                .expect("all new listeners are prepared");
            let bind_error = Arc::new(std::sync::Mutex::new(
                initial.as_ref().err().map(ToString::to_string),
            ));
            let bind_status = bind_error.clone();
            let mut listener = initial.ok();
            let (routes, mut current) = watch::channel(route);
            let (stop, mut stopped) = watch::channel(false);
            let error = Arc::new(std::sync::Mutex::new(None));
            let errors = error.clone();
            let owner = self.owner.clone();
            let slots = Arc::new(Semaphore::new(DEFAULT_MAX_TUNNEL_STREAMS));
            let rule = id.clone();
            let task = tokio::spawn(async move {
                let mut delay = Duration::from_millis(500);
                loop {
                    let Some(socket) = listener.as_ref() else {
                        tokio::select! {
                            biased;
                            _ = stopped.changed() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                        let diagnostic = current.borrow().peer.diagnostic.clone();
                        match bind_listener(listen, diagnostic.as_ref(), &rule).await {
                            Ok(socket) => {
                                listener = Some(socket);
                                *bind_status.lock().unwrap() = None;
                            }
                            Err(error) => {
                                *bind_status.lock().unwrap() = Some(error.to_string());
                            }
                        }
                        delay = (delay * 2).min(Duration::from_secs(30));
                        continue;
                    };
                    tokio::select! {
                        biased;
                        _ = stopped.changed() => break,
                        changed = current.changed() => {
                            if changed.is_err() {
                                break;
                            }
                        }
                        accepted = socket.accept() => {
                            let (tcp, _) = match accepted {
                                Ok(connection) => {
                                    delay = Duration::from_millis(500);
                                    connection
                                }
                                Err(error) => {
                                    let stable_id = current.borrow().peer.stable_id();
                                    let diagnostic = current.borrow().peer.diagnostic.clone();
                                    notify(
                                        diagnostic.as_ref(),
                                        &rule,
                                        stable_id,
                                        ForwardStage::Listener,
                                        ForwardOutcome::Failed,
                                        None,
                                        error.raw_os_error(),
                                        None,
                                    );
                                    use std::io::ErrorKind;
                                    if matches!(error.kind(), ErrorKind::ConnectionAborted
                                        | ErrorKind::ConnectionReset | ErrorKind::Interrupted
                                        | ErrorKind::WouldBlock)
                                    {
                                        tokio::select! {
                                            _ = stopped.changed() => break,
                                            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                                        }
                                    } else {
                                        *bind_status.lock().unwrap() = Some(error.to_string());
                                        listener = None;
                                    }
                                    continue;
                                }
                            };
                            let Ok(permit) = slots.clone().try_acquire_owned() else {
                                let stable_id = current.borrow().peer.stable_id();
                                let diagnostic = current.borrow().peer.diagnostic.clone();
                                notify(
                                    diagnostic.as_ref(),
                                    &rule,
                                    stable_id,
                                    ForwardStage::Wait,
                                    ForwardOutcome::Unavailable,
                                    None,
                                    None,
                                    None,
                                );
                                *errors.lock().unwrap() = Some("单规则TCP并发已满".into());
                                continue;
                            };
                            let route = current.borrow().clone();
                            let flow_errors = errors.clone();
                            let diagnostic = route.peer.diagnostic.clone();
                            let stable_id = route.peer.stable_id();
                            if !owner.spawn(async move {
                                let _permit = permit;
                                if let Err(error) = open(tcp, route).await {
                                    *flow_errors.lock().unwrap() =
                                        Some(error.to_string().chars().take(256).collect());
                                }
                            }) {
                                notify(
                                    diagnostic.as_ref(),
                                    &rule,
                                    stable_id,
                                    ForwardStage::Wait,
                                    ForwardOutcome::Unavailable,
                                    None,
                                    None,
                                    Some(owner.active() as u64),
                                );
                                *errors.lock().unwrap() = Some("节点TCP并发已满或正在退出".into());
                            }
                        }
                    }
                }
            });
            self.active.insert(
                id,
                Running {
                    listen,
                    route: routes,
                    stop,
                    task,
                    error,
                    bind_error,
                },
            );
        }
        retired
    }
    pub async fn stop(&mut self, id: &str) -> Result<()> {
        self.suppressed.insert(id.to_owned());
        if let Some(old) = self.active.remove(id) {
            old.stop.send_replace(true);
            old.task.await.map_err(|e| Error::Protocol(e.to_string()))?;
        }
        Ok(())
    }
    pub fn snapshot(&self) -> ForwardSnapshot {
        ForwardSnapshot {
            active_streams: self.owner.active(),
            manually_stopped: self.suppressed.clone(),
            rules: self
                .active
                .iter()
                .map(|(id, running)| {
                    let bind_error = running.bind_error.lock().unwrap().clone();
                    RuleStatus {
                        id: id.clone(),
                        listen: running.listen,
                        listening: bind_error.is_none() && !running.task.is_finished(),
                        peer_ready: running
                            .route
                            .borrow()
                            .peer
                            .updates
                            .borrow()
                            .as_ref()
                            .is_some_and(|connection| connection.close_reason().is_none()),
                        last_error: bind_error.or_else(|| running.error.lock().unwrap().clone()),
                    }
                })
                .collect(),
        }
    }
    pub async fn shutdown(&mut self) {
        for (_, old) in self.active.drain() {
            old.stop.send_replace(true);
            let _ = old.task.await;
        }
        self.owner.shutdown().await;
    }
}
async fn bind_listener(
    listen: SocketAddr,
    diagnostic: Option<&PeerDiagnostic>,
    rule: &str,
) -> std::io::Result<TcpListener> {
    let started = Instant::now();
    let result = TcpListener::bind(listen).await;
    notify(
        diagnostic,
        rule,
        None,
        ForwardStage::Listener,
        if result.is_ok() {
            ForwardOutcome::Ready
        } else {
            ForwardOutcome::Failed
        },
        Some(started.elapsed()),
        result.as_ref().err().and_then(std::io::Error::raw_os_error),
        None,
    );
    result
}

async fn open(tcp: tokio::net::TcpStream, route: Route) -> Result<()> {
    let diagnostic = route.peer.diagnostic.clone();
    let wait_started = Instant::now();
    let mut updates = route.peer.updates;
    let needs_reconnect = updates
        .borrow()
        .as_ref()
        .is_none_or(|c| c.close_reason().is_some());
    if needs_reconnect && let Err(error) = (route.peer.reconnect)() {
        notify(
            diagnostic.as_ref(),
            &route.rule,
            None,
            ForwardStage::Wait,
            ForwardOutcome::Failed,
            Some(wait_started.elapsed()),
            os_error(&error),
            None,
        );
        return Err(error);
    }
    let connection = match tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(connection) = updates
                .borrow()
                .as_ref()
                .filter(|c| c.close_reason().is_none())
                .cloned()
            {
                return Ok::<_, Error>(connection);
            }
            updates
                .changed()
                .await
                .map_err(|_| Error::Transport("节点连接已停止".into()))?;
        }
    })
    .await
    {
        Ok(Ok(connection)) => connection,
        Ok(Err(error)) => {
            notify(
                diagnostic.as_ref(),
                &route.rule,
                None,
                ForwardStage::Wait,
                ForwardOutcome::Failed,
                Some(wait_started.elapsed()),
                os_error(&error),
                None,
            );
            return Err(error);
        }
        Err(_) => {
            notify(
                diagnostic.as_ref(),
                &route.rule,
                None,
                ForwardStage::Wait,
                ForwardOutcome::Timeout,
                Some(wait_started.elapsed()),
                None,
                None,
            );
            return Err(Error::Transport("等待对端认证超时，请先连接设备".into()));
        }
    };
    let stable_id = Some(connection.stable_id());
    let open_started = Instant::now();
    let stream = match crate::services::open_tcp_detailed(&connection, &route.service).await {
        Ok(stream) => stream,
        Err(error) => {
            let outcome = ForwardOutcome::from(&error);
            let error = Error::from(error);
            notify(
                diagnostic.as_ref(),
                &route.rule,
                stable_id,
                ForwardStage::Open,
                outcome,
                Some(open_started.elapsed()),
                os_error(&error),
                None,
            );
            return Err(error);
        }
    };
    let bridge_started = Instant::now();
    match bridge_tcp(tcp, stream.send, stream.recv).await {
        Ok(()) => Ok(()),
        Err(error) => {
            notify(
                diagnostic.as_ref(),
                &route.rule,
                stable_id,
                ForwardStage::Bridge,
                ForwardOutcome::Failed,
                Some(bridge_started.elapsed()),
                os_error(&error),
                None,
            );
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listener_bind_failure_reports_the_rule_and_os_error_without_a_connection() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = occupied.local_addr().unwrap();
        let peer = veytrane_transport::identity::Identity::generate().node_id();
        let mut rule = TunnelRule::new("test", peer.to_hex(), address.port(), address);
        rule.auto_start = true;
        let services = HashMap::from([(rule.id.clone(), "test".to_owned())]);
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let manager = ForwardManager::default();
        let rules = std::slice::from_ref(&rule);
        let result = manager
            .prepare(rules, &services, PrepareMode::Apply, |peer| {
                let sender = sender.clone();
                async move {
                    let observer = Arc::new(move |event: ForwardEvent<'_>| {
                        assert_eq!(event.peer, Some(peer));
                        assert!(event.stable_id.is_none());
                        assert_eq!(event.stage, ForwardStage::Listener);
                        assert_eq!(event.outcome, ForwardOutcome::Failed);
                        assert!(event.os_error.is_some() && event.elapsed.is_some());
                        sender.try_send(event.rule.unwrap().to_owned()).unwrap();
                    });
                    Ok(PeerConnection::new(watch::channel(None).1, || Ok(()))
                        .with_diagnostic(peer, observer))
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(receiver.try_recv().unwrap(), rule.id);
        assert!(manager.snapshot().rules.is_empty());
    }
}
