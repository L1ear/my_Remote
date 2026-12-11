use crate::{
    assistance::QrGrid,
    config::{local_hostname, AppConfig},
    engine::lock_unpoisoned,
};
use anyhow::{bail, ensure, Context, Result};
use my_remote_common::atomic_file::{
    read_to_string_atomic, write_atomic_preserving_acl, AtomicWriteOptions,
};
use my_remote_net::{
    assistance::bind_bridge,
    mobile::{self, hex_digest, random_credential, valid_credential},
    nic_filter::select_best_physical_nic,
    quic_transport::QuicHostServer,
};
use my_remote_proto::{
    assistance::CODE_LIFETIME_SECONDS,
    mobile::{Auth, Decision, Desktop, Invite, Relay, MAX_PHONES},
    read_framed_msg_limited, write_framed_msg,
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{interval, sleep, timeout},
};

const PORT: u16 = 21181;
const MAX_HANDSHAKES: usize = 8;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct MobileSnapshot {
    pub pairing: Option<QrGrid>,
    pub request: Option<String>,
    pub active: bool,
    pub relay_configured: bool,
    pub relay_online: bool,
    pub phones: Vec<Phone>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Phone {
    id: String,
    name: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Store {
    seed: [u8; 32],
    phones: Vec<Phone>,
}

impl Store {
    fn path() -> PathBuf {
        AppConfig::config_path().with_file_name("mobile_devices.json")
    }

    fn load(path: &Path) -> Result<Self> {
        match read_to_string_atomic(path) {
            Ok(Some(json)) => Ok(serde_json::from_str(&json)?),
            Ok(None) => {
                let mut seed = [0; 32];
                OsRng.fill_bytes(&mut seed);
                let store = Self {
                    seed,
                    phones: Vec::new(),
                };
                store.save(path)?;
                Ok(store)
            }
            Err(err) => Err(err),
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        write_atomic_preserving_acl(
            path,
            &serde_json::to_vec(self)?,
            AtomicWriteOptions::config_private(),
        )?;
        Ok(())
    }

    fn relay_secret(&self) -> String {
        let mut input = b"lucidesk mobile relay registration v1:".to_vec();
        input.extend(self.seed);
        hex_digest(&input)
    }
}

struct Pairing {
    code: String,
    expires: Instant,
    qr: QrGrid,
}

struct Approval {
    attempt: usize,
    phone: Phone,
    accepted: oneshot::Sender<()>,
}

struct Session {
    attempt: usize,
    phone: String,
    stop: watch::Sender<bool>,
}

struct State {
    store: Store,
    pairing: Option<Pairing>,
    approval: Option<Approval>,
    session: Option<Session>,
    relay_online: bool,
}

struct Host {
    store_path: PathBuf,
    state: Mutex<State>,
    server: QuicHostServer,
    relay: Option<Relay>,
    permits: watch::Sender<Vec<String>>,
    update: Arc<dyn Fn(MobileSnapshot) + Send + Sync>,
}

impl Host {
    fn publish(&self, state: &State) {
        let pairing_proof = state
            .pairing
            .as_ref()
            .map(|pair| hex_digest(pair.code.as_bytes()));
        let permits: Vec<_> = state
            .store
            .phones
            .iter()
            .map(|phone| phone.id.as_str())
            .chain(pairing_proof.as_deref())
            .map(|proof| hex_digest(proof.as_bytes()))
            .collect();
        self.permits.send_if_modified(|current| {
            if *current == permits {
                return false;
            }
            *current = permits;
            true
        });
        (self.update)(MobileSnapshot {
            pairing: state.pairing.as_ref().map(|pair| pair.qr.clone()),
            request: state
                .approval
                .as_ref()
                .map(|request| request.phone.name.clone()),
            active: state.session.is_some(),
            relay_configured: self.relay.is_some(),
            relay_online: state.relay_online,
            phones: state.store.phones.clone(),
        });
    }

    fn relay_status(&self, online: bool) {
        let mut state = lock_unpoisoned(&self.state);
        if state.relay_online != online {
            state.relay_online = online;
            self.publish(&state);
        }
    }

    fn finish(&self, attempt: usize) {
        let mut state = lock_unpoisoned(&self.state);
        if state
            .approval
            .as_ref()
            .is_some_and(|approval| approval.attempt == attempt)
        {
            state.approval = None;
        } else if state
            .session
            .as_ref()
            .is_some_and(|session| session.attempt == attempt)
        {
            state.session = None;
        }
        self.publish(&state);
    }

    async fn handle(&self, incoming: my_remote_net::quic_transport::Incoming) -> Result<()> {
        let connection = timeout(Duration::from_secs(5), incoming).await??;
        let (mut tx, auth) = timeout(Duration::from_secs(5), async {
            let (tx, mut rx) = connection.accept_bi().await?;
            let auth = read_framed_msg_limited(&mut rx, 1024).await?;
            Ok::<_, anyhow::Error>((tx, auth))
        })
        .await??;
        let attempt = connection.stable_id();
        let (credential, decision) = match self.authorize(attempt, auth) {
            Ok(result) => result,
            Err(error) => {
                write_framed_msg(&mut tx, &Decision::Rejected(error.to_string())).await?;
                tx.finish()?;
                let _ = timeout(Duration::from_secs(2), tx.stopped()).await;
                return Ok(());
            }
        };
        let result = async {
            if let Some(approval) = decision {
                write_framed_msg(&mut tx, &Decision::WaitingForApproval).await?;
                let accepted = tokio::select! {
                    result = timeout(APPROVAL_TIMEOUT, approval) => matches!(result, Ok(Ok(()))),
                    _ = connection.closed() => false,
                };
                if !accepted {
                    write_framed_msg(
                        &mut tx,
                        &Decision::Rejected("电脑取消、拒绝或确认超时".into()),
                    )
                    .await?;
                    tx.finish()?;
                    let _ = timeout(Duration::from_secs(2), tx.stopped()).await;
                    return Ok(());
                }
            }

            let shutdown = self.begin_session(attempt)?;
            write_framed_msg(&mut tx, &Decision::Accepted).await?;
            tx.finish()?;
            crate::host_session::serve_mobile(&connection, credential, shutdown).await
        }
        .await;
        self.finish(attempt);
        connection.close(0u32.into(), b"mobile session ended");
        result
    }

    fn authorize(
        &self,
        attempt: usize,
        auth: Auth,
    ) -> Result<(String, Option<oneshot::Receiver<()>>)> {
        let mut state = lock_unpoisoned(&self.state);
        ensure!(
            state.session.is_none() && state.approval.is_none(),
            "电脑正在处理其他手机连接"
        );
        match auth {
            Auth::Pair {
                code,
                phone,
                credential,
            } => {
                ensure!(valid_credential(&credential), "手机凭据无效");
                ensure!(
                    state.store.phones.len() < MAX_PHONES,
                    "已绑定手机数量达到上限"
                );
                ensure!(
                    state
                        .pairing
                        .as_ref()
                        .is_some_and(|pair| pair.code == code && Instant::now() < pair.expires),
                    "远控码已过期、已使用或已取消"
                );
                state.pairing = None;
                let id = hex_digest(credential.as_bytes());
                ensure!(
                    !state.store.phones.iter().any(|phone| phone.id == id),
                    "此手机已绑定"
                );
                let name: String = phone
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(48)
                    .collect();
                let name = if name.trim().is_empty() {
                    "Lucidesk Android".into()
                } else {
                    name
                };
                let (accepted, waiting) = oneshot::channel();
                state.approval = Some(Approval {
                    attempt,
                    phone: Phone { id, name },
                    accepted,
                });
                self.publish(&state);
                Ok((credential, Some(waiting)))
            }
            Auth::Reconnect { credential } => {
                ensure!(valid_credential(&credential), "手机凭据无效");
                let id = hex_digest(credential.as_bytes());
                ensure!(
                    state.store.phones.iter().any(|phone| phone.id == id),
                    "手机绑定已失效，请重新扫码"
                );
                // Reserve the session before releasing the lock.
                let (stop, _) = watch::channel(false);
                state.session = Some(Session {
                    attempt,
                    phone: id,
                    stop,
                });
                self.publish(&state);
                Ok((credential, None))
            }
        }
    }

    fn begin_session(&self, attempt: usize) -> Result<watch::Receiver<bool>> {
        let state = lock_unpoisoned(&self.state);
        let session = state
            .session
            .as_ref()
            .filter(|session| session.attempt == attempt)
            .context("手机远控已取消")?;
        Ok(session.stop.subscribe())
    }

    async fn relay_loop(&self, relay: &Relay, secret: &str) {
        loop {
            let result = async {
                let mut permits = self.permits.subscribe();
                let current = permits.borrow_and_update().clone();
                let mut socket = mobile::register(&relay.endpoint, secret, current).await?;
                self.relay_status(true);
                let direct =
                    mobile::negotiate_incoming(&relay.endpoint, &mut socket, &mut permits).await?;
                let target = mobile::loopback(self.server.local_addr().port());
                let relay_bridge = bind_bridge(target).await?;
                let direct_bridge = async {
                    if let (Some(direct), Ok(bridge)) = (direct, bind_bridge(target).await) {
                        let _ = direct.forward(bridge).await;
                    }
                    std::future::pending::<Result<()>>().await
                };
                tokio::select! {
                    result = socket.forward(relay_bridge) => result,
                    result = direct_bridge => result,
                }
            }
            .await;
            self.relay_status(false);
            let retry_after = match result {
                Ok(()) => Duration::from_millis(400),
                Err(err) => {
                    tracing::debug!("手机远控中继暂不可用: {err}");
                    Duration::from_secs(6)
                }
            };
            sleep(retry_after).await;
        }
    }

    async fn listen(self: Arc<Self>, secret: String, mut stop: watch::Receiver<bool>) {
        let relay = async {
            if let Some(relay) = &self.relay {
                self.relay_loop(relay, &secret).await;
            }
            std::future::pending::<()>().await
        };
        tokio::pin!(relay);
        let mut tasks = JoinSet::new();
        let mut expiry = interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = &mut relay => break,
                _ = expiry.tick() => {
                    let mut state = lock_unpoisoned(&self.state);
                    if state.pairing.as_ref().is_some_and(|pair| Instant::now() >= pair.expires) {
                        state.pairing = None;
                        self.publish(&state);
                    }
                }
                incoming = self.server.accept() => {
                    let Some(incoming) = incoming else { break };
                    if tasks.len() < MAX_HANDSHAKES {
                        let host = self.clone();
                        tasks.spawn(async move {
                            if let Err(err) = host.handle(incoming).await {
                                tracing::debug!("手机远控连接结束: {err}");
                            }
                        });
                    } else {
                        incoming.refuse();
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        {
            let mut state = lock_unpoisoned(&self.state);
            state.approval = None;
            if let Some(session) = &state.session {
                session.stop.send_replace(true);
            }
        }
        self.server.close();
        let _ = timeout(Duration::from_millis(700), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        tasks.shutdown().await;
    }
}

pub(crate) struct MobileHost {
    host: Arc<Host>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MobileHost {
    pub(crate) fn has_store() -> bool {
        Store::path().exists()
    }

    pub(crate) fn start(
        endpoint: &str,
        update: Arc<dyn Fn(MobileSnapshot) + Send + Sync>,
    ) -> Result<Self> {
        let store_path = Store::path();
        let store = Store::load(&store_path)?;
        let relay_secret = store.relay_secret();
        let relay = (!endpoint.is_empty()).then(|| Relay {
            endpoint: endpoint.into(),
            route: hex_digest(relay_secret.as_bytes()),
        });
        let server = QuicHostServer::bind_mobile((Ipv4Addr::UNSPECIFIED, PORT).into(), store.seed)
            .or_else(|_| QuicHostServer::bind_mobile((Ipv4Addr::UNSPECIFIED, 0).into(), store.seed))
            .context("无法启动手机远控监听")?;
        let host = Arc::new(Host {
            store_path,
            state: Mutex::new(State {
                store,
                pairing: None,
                approval: None,
                session: None,
                relay_online: false,
            }),
            server,
            relay,
            permits: watch::channel(Vec::new()).0,
            update,
        });
        host.publish(&lock_unpoisoned(&host.state));
        let (stop, receiver) = watch::channel(false);
        let worker = host.clone();
        let task = tokio::spawn(async move { worker.listen(relay_secret, receiver).await });
        Ok(Self { host, stop, task })
    }

    pub(crate) fn pair(&self) -> Result<()> {
        let host = &self.host;
        let mut state = lock_unpoisoned(&host.state);
        ensure!(
            state.approval.is_none() && state.session.is_none(),
            "请先结束当前手机远控"
        );
        let desktop = Desktop {
            name: local_hostname().chars().take(48).collect(),
            fingerprint: host.server.certificate_fingerprint().into(),
            direct: select_best_physical_nic()
                .ok()
                .map(|nic| SocketAddrV4::new(nic.ipv4, host.server.local_addr().port())),
            relay: host.relay.clone(),
        };
        mobile::validate_desktop(&desktop)?;
        let code = random_credential();
        let qr = QrGrid::encode(&mobile::encode_invite(&Invite {
            desktop,
            code: code.clone(),
        })?)?;
        state.pairing = Some(Pairing {
            code,
            expires: Instant::now() + Duration::from_secs(CODE_LIFETIME_SECONDS),
            qr,
        });
        host.publish(&state);
        Ok(())
    }

    pub(crate) fn approve(&self) -> Result<()> {
        let host = &self.host;
        let mut state = lock_unpoisoned(&host.state);
        let Some(approval) = state.approval.as_ref() else {
            bail!("手机绑定申请已结束")
        };
        ensure!(!approval.accepted.is_closed(), "手机绑定申请已结束");
        let mut store = state.store.clone();
        store.phones.push(approval.phone.clone());
        store.save(&host.store_path)?;
        state.store = store;
        let approval = state
            .approval
            .take()
            .expect("approval is held under the state lock");
        let (stop, _) = watch::channel(false);
        state.session = Some(Session {
            attempt: approval.attempt,
            phone: approval.phone.id,
            stop,
        });
        let _ = approval.accepted.send(());
        host.publish(&state);
        Ok(())
    }

    pub(crate) fn cancel(&self) {
        let host = &self.host;
        let mut state = lock_unpoisoned(&host.state);
        state.pairing = None;
        state.approval = None;
        if let Some(session) = &state.session {
            session.stop.send_replace(true);
        }
        host.publish(&state);
    }

    pub(crate) fn revoke(&self, id: &str) -> Result<()> {
        let host = &self.host;
        let mut state = lock_unpoisoned(&host.state);
        let mut store = state.store.clone();
        store.phones.retain(|phone| phone.id != id);
        store.save(&host.store_path)?;
        state.store = store;
        if let Some(session) = state.session.as_ref().filter(|session| session.phone == id) {
            session.stop.send_replace(true);
        }
        host.publish(&state);
        Ok(())
    }

    pub(crate) async fn stop(self) {
        self.stop.send_replace(true);
        let _ = self.task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_net::quic_transport::QuicViewerClient;

    #[tokio::test]
    async fn pairing_requires_approval_and_reconnect_is_revocable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mobile_devices.json");
        let store = Store::load(&path)?;
        let server = QuicHostServer::bind_mobile(mobile::loopback(0), store.seed)?;
        let fingerprint = server.certificate_fingerprint().to_owned();
        let host = Arc::new(Host {
            store_path: path.clone(),
            state: Mutex::new(State {
                store,
                pairing: None,
                approval: None,
                session: None,
                relay_online: false,
            }),
            server,
            relay: None,
            permits: watch::channel(Vec::new()).0,
            update: Arc::new(|_| {}),
        });
        let (stop, stop_rx) = watch::channel(false);
        let task = tokio::spawn(host.clone().listen(String::new(), stop_rx));
        let controller = MobileHost {
            host: host.clone(),
            stop,
            task,
        };
        let code = random_credential();
        lock_unpoisoned(&host.state).pairing = Some(Pairing {
            code: code.clone(),
            expires: Instant::now() + Duration::from_secs(60),
            qr: QrGrid::encode("test")?,
        });
        let credential = random_credential();
        let client = QuicViewerClient::new_pinned(&fingerprint)?;
        let conn = client.connect(host.server.local_addr()).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        write_framed_msg(
            &mut tx,
            &Auth::Pair {
                code: code.clone(),
                phone: "Test phone".into(),
                credential: credential.clone(),
            },
        )
        .await?;
        tx.finish()?;
        let waiting: Decision = read_framed_msg_limited(&mut rx, 1024).await?;
        assert!(matches!(waiting, Decision::WaitingForApproval));
        assert!(lock_unpoisoned(&host.state).pairing.is_none());
        assert!(Store::load(&path)?.phones.is_empty());
        assert!(timeout(
            Duration::from_millis(75),
            read_framed_msg_limited::<_, Decision>(&mut rx, 1024)
        )
        .await
        .is_err());

        controller.approve()?;
        assert!(matches!(
            read_framed_msg_limited(&mut rx, 1024).await?,
            Decision::Accepted
        ));
        conn.close(0u32.into(), b"test complete");
        wait_idle(&host).await?;

        let saved = Store::load(&path)?;
        let id = hex_digest(credential.as_bytes());
        assert_eq!(saved.phones[0].id, id);
        assert!(!std::fs::read_to_string(&path)?.contains(&credential));
        assert!(matches!(
            request(
                &client,
                &host,
                Auth::Pair {
                    code,
                    phone: "Second phone".into(),
                    credential: random_credential(),
                }
            )
            .await?,
            Decision::Rejected(_),
        ));
        let rebound = QuicHostServer::bind_mobile(mobile::loopback(0), saved.seed)?;
        assert_eq!(rebound.certificate_fingerprint(), fingerprint);
        assert!(matches!(
            request(
                &client,
                &host,
                Auth::Reconnect {
                    credential: credential.clone()
                }
            )
            .await?,
            Decision::Accepted,
        ));
        controller.revoke(&id)?;
        assert!(Store::load(&path)?.phones.is_empty());
        wait_idle(&host).await?;
        assert!(matches!(
            request(&client, &host, Auth::Reconnect { credential }).await?,
            Decision::Rejected(_),
        ));
        controller.stop().await;
        Ok(())
    }

    async fn wait_idle(host: &Host) -> Result<()> {
        timeout(Duration::from_secs(2), async {
            while lock_unpoisoned(&host.state).session.is_some() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    async fn request(client: &QuicViewerClient, host: &Host, auth: Auth) -> Result<Decision> {
        let conn = client.connect(host.server.local_addr()).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        write_framed_msg(&mut tx, &auth).await?;
        tx.finish()?;
        let response = timeout(
            Duration::from_secs(3),
            read_framed_msg_limited(&mut rx, 1024),
        )
        .await??;
        conn.close(0u32.into(), b"test complete");
        Ok(response)
    }
}
