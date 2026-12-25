use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use atomic_shim::AtomicU64;

use crate::proto::common::{NatType, StunInfo};
use anyhow::Context;
use chrono::Local;
use crossbeam::atomic::AtomicCell;
use rand::seq::IteratorRandom;
use socket2::{SockAddr, SockRef};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UdpSocket, lookup_host};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinSet;
use tracing::{Instrument, Level};

use bytecodec::{DecodeExt, EncodeExt};
use stun_codec::rfc5389::methods::BINDING;
use stun_codec::{Message, MessageClass, MessageDecoder, MessageEncoder};

use crate::common::error::Error;

use super::dns::resolve_txt_record;
use super::stun_codec_ext::*;

const DEFAULT_UDP_STUN_SERVERS: &[&str] = &[
    "txt:stun.easytier.cn",
    "stun.miwifi.com",
    "stun.chat.bilibili.com",
    "stun.hitv.com",
];

const DEFAULT_TCP_STUN_SERVERS: &[&str] = &[
    "stun.hot-chilli.net",
    "stun.fitauto.ru",
    "fwa.lifesizecloud.com",
    "global.turn.twilio.com",
    "turn.cloudflare.com",
    "stun.voip.blackberry.com",
    "stun.radiojar.com",
];

const DEFAULT_UDP_V6_STUN_SERVERS: &[&str] = &["txt:stun-v6.easytier.cn"];

struct HostResolverIter {
    hostnames: Vec<String>,
    ips: Vec<SocketAddr>,
    max_ip_per_domain: u32,
    use_ipv6: bool,
}

impl HostResolverIter {
    fn new(hostnames: Vec<String>, max_ip_per_domain: u32, use_ipv6: bool) -> Self {
        Self {
            hostnames,
            ips: vec![],
            max_ip_per_domain,
            use_ipv6,
        }
    }

    async fn get_txt_record(domain_name: &str) -> Result<Vec<String>, Error> {
        let txt_data = resolve_txt_record(domain_name).await?;
        Ok(txt_data.split(" ").map(|x| x.to_string()).collect())
    }

    #[async_recursion::async_recursion]
    async fn next(&mut self) -> Option<SocketAddr> {
        if self.ips.is_empty() {
            if self.hostnames.is_empty() {
                return None;
            }

            let host = self.hostnames.remove(0);
            let host = if host.contains(':') {
                host
            } else {
                format!("{}:3478", host)
            };

            if host.starts_with("txt:") {
                let domain_name = host.trim_start_matches("txt:");
                match Self::get_txt_record(domain_name).await {
                    Ok(hosts) => {
                        tracing::info!(
                            ?domain_name,
                            ?hosts,
                            "get txt record success when resolve stun server"
                        );
                        // insert hosts to the head of hostnames
                        self.hostnames.splice(0..0, hosts.into_iter());
                    }
                    Err(e) => {
                        tracing::warn!(
                            ?domain_name,
                            ?e,
                            "get txt record failed when resolve stun server"
                        );
                    }
                }
                return self.next().await;
            }

            let use_ipv6 = self.use_ipv6;

            match lookup_host(&host).await {
                Ok(ips) => {
                    self.ips = ips
                        .filter(|x| {
                            if use_ipv6 {
                                x.is_ipv6()
                            } else {
                                match x.ip() {
                                    // my_Remote patch: reject proxy Fake-IP (198.18.0.0/15) so STUN never measures Clash TUN
                                    IpAddr::V4(v4) => {
                                        let o = v4.octets();
                                        !(o[0] == 198 && (o[1] == 18 || o[1] == 19))
                                    }
                                    IpAddr::V6(_) => false,
                                }
                            }
                        })
                        .choose_multiple(&mut rand::thread_rng(), self.max_ip_per_domain as usize);

                    if self.ips.is_empty() {
                        return self.next().await;
                    }
                }
                Err(e) => {
                    tracing::warn!(?host, ?e, "lookup host for stun failed");
                    return self.next().await;
                }
            };
        }

        Some(self.ips.remove(0))
    }
}

#[derive(Debug, Clone)]
struct StunPacket {
    data: Vec<u8>,
    addr: SocketAddr,
}

type StunPacketReceiver = tokio::sync::broadcast::Receiver<StunPacket>;

#[derive(Debug, Clone, Copy)]
struct BindRequestResponse {
    local_addr: SocketAddr,
    stun_server_addr: SocketAddr,

    recv_from_addr: SocketAddr,
    mapped_socket_addr: Option<SocketAddr>,
    changed_socket_addr: Option<SocketAddr>,

    change_ip: bool,
    change_port: bool,

    real_ip_changed: bool,
    real_port_changed: bool,

    latency_us: u32,
}

impl BindRequestResponse {
    pub fn get_mapped_addr_no_check(&self) -> &SocketAddr {
        self.mapped_socket_addr.as_ref().unwrap()
    }
}

#[derive(Debug, Clone)]
struct StunClient {
    stun_server: SocketAddr,
    resp_timeout: Duration,
    req_repeat: u32,
    socket: Arc<UdpSocket>,
    stun_packet_receiver: Arc<Mutex<StunPacketReceiver>>,
}

impl StunClient {
    pub fn new(
        stun_server: SocketAddr,
        socket: Arc<UdpSocket>,
        stun_packet_receiver: StunPacketReceiver,
    ) -> Self {
        Self {
            stun_server,
            // my_Remote Patch 10b: tighten UDP STUN response timeout (3000ms -> 700ms)
            // so PortRestricted/Symmetric Change-IP/Port drops finish 4.3x faster on startup.
            resp_timeout: Duration::from_millis(700),
            req_repeat: 2,
            socket,
            stun_packet_receiver: Arc::new(Mutex::new(stun_packet_receiver)),
        }
    }

    fn encode_bind_request(
        tid: u32,
        change_ip: bool,
        change_port: bool,
    ) -> Result<Vec<u8>, Error> {
        let mut message =
            Message::<Attribute>::new(MessageClass::Request, BINDING, u32_to_tid(tid));
        message.add_attribute(ChangeRequest::new(change_ip, change_port));
        let mut encoder = MessageEncoder::new();
        let msg = encoder
            .encode_into_bytes(message)
            .with_context(|| "encode stun message")?;
        Ok(msg)
    }

    #[tracing::instrument(skip(self, buf))]
    async fn wait_stun_response<'a, const N: usize>(
        &self,
        buf: &'a mut [u8; N],
        tids: &mut Vec<u32>,
        change_ip: bool,
        change_port: bool,
        stun_host: &SocketAddr,
    ) -> Result<(Message<Attribute>, SocketAddr), Error> {
        // my_Remote Patch 13: stagger retry packets instead of sending back-to-back at t=0
        // so normal 20-50ms replies send half as many packets (avoiding STUN rate limits),
        // while dropped packets get a fresh retry 220ms later within the same 700ms deadline.
        const RETRANSMIT_INTERVAL: Duration = Duration::from_millis(220);

        let mut now = tokio::time::Instant::now();
        let deadline = now + self.resp_timeout;
        let mut remaining_retries = self.req_repeat.saturating_sub(1);
        let mut next_retransmit = if remaining_retries > 0 {
            Some(now + RETRANSMIT_INTERVAL)
        } else {
            None
        };

        while now < deadline {
            if remaining_retries > 0 && next_retransmit.is_some_and(|t| now >= t) {
                let tid = rand::random::<u32>();
                let msg = Self::encode_bind_request(tid, change_ip, change_port)?;
                tids.push(tid);
                let _ = self.socket.send_to(msg.as_slice(), stun_host).await;
                remaining_retries -= 1;
                next_retransmit = if remaining_retries > 0 {
                    Some(now + RETRANSMIT_INTERVAL)
                } else {
                    None
                };
            }

            let step_deadline = next_retransmit.map(|t| t.min(deadline)).unwrap_or(deadline);
            let wait_dur = step_deadline.saturating_duration_since(now);
            let recv_res = {
                let mut locked_receiver = self.stun_packet_receiver.lock().await;
                tokio::time::timeout(wait_dur, locked_receiver.recv()).await
            };
            now = tokio::time::Instant::now();

            let stun_packet_raw = match recv_res {
                Ok(Ok(pkt)) => pkt,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(e)) => {
                    return Err(anyhow::Error::from(e)
                        .context("recv stun packet from broadcast channel error")
                        .into());
                }
                Err(_) => {
                    // Timeout reached either for retransmit or overall deadline; loop header handles both.
                    continue;
                }
            };

            let (len, remote_addr) = (stun_packet_raw.data.len(), stun_packet_raw.addr);

            if len < 20 || len > N {
                continue;
            }

            let udp_buf = stun_packet_raw.data;

            // TODO:: we cannot borrow `buf` directly in udp recv_from, so we copy it here
            unsafe { std::ptr::copy(udp_buf.as_ptr(), buf.as_ptr() as *mut u8, len) };

            let mut decoder = MessageDecoder::<Attribute>::new();
            let Ok(msg) = decoder
                .decode_from_bytes(&buf[..len])
                .with_context(|| format!("decode stun msg {:?}", buf))?
            else {
                continue;
            };

            tracing::trace!(b = ?&udp_buf[..len], ?tids, ?remote_addr, ?stun_host, "recv stun response, msg: {:#?}", msg);

            if msg.class() != MessageClass::SuccessResponse
                || msg.method() != BINDING
                || !tids.contains(&tid_to_u32(&msg.transaction_id()))
            {
                continue;
            }

            return Ok((msg, remote_addr));
        }

        Err(Error::Unknown)
    }

    fn extrace_mapped_addr(msg: &Message<Attribute>) -> Option<SocketAddr> {
        let mut mapped_addr = None;
        for x in msg.attributes() {
            match x {
                Attribute::MappedAddress(addr) if mapped_addr.is_none() => {
                    let _ = mapped_addr.insert(addr.address());
                }
                Attribute::XorMappedAddress(addr) if mapped_addr.is_none() => {
                    let _ = mapped_addr.insert(addr.address());
                }
                _ => {}
            }
        }
        mapped_addr
    }

    fn extract_changed_addr(msg: &Message<Attribute>) -> Option<SocketAddr> {
        let mut changed_addr = None;
        for x in msg.attributes() {
            match x {
                Attribute::OtherAddress(m) if changed_addr.is_none() => {
                    let _ = changed_addr.insert(m.address());
                }
                Attribute::ChangedAddress(m) if changed_addr.is_none() => {
                    let _ = changed_addr.insert(m.address());
                }
                _ => {}
            }
        }
        changed_addr
    }

    #[tracing::instrument(ret, level = Level::TRACE)]
    pub async fn bind_request(
        self,
        change_ip: bool,
        change_port: bool,
    ) -> Result<BindRequestResponse, Error> {
        let stun_host = self.stun_server;
        let mut tids = Vec::with_capacity(self.req_repeat as usize);
        let tid = rand::random::<u32>();
        let msg = Self::encode_bind_request(tid, change_ip, change_port)?;
        tids.push(tid);
        tracing::trace!(?msg, tid, "send stun request");
        self.socket.send_to(msg.as_slice(), &stun_host).await?;

        let now = Instant::now();

        tracing::trace!("waiting stun response");
        let mut buf = [0; 1620];
        let (msg, recv_addr) = self
            .wait_stun_response(&mut buf, &mut tids, change_ip, change_port, &stun_host)
            .await?;

        let changed_socket_addr = Self::extract_changed_addr(&msg);
        let real_ip_changed = stun_host.ip() != recv_addr.ip();
        let real_port_changed = stun_host.port() != recv_addr.port();

        let resp = BindRequestResponse {
            local_addr: self.socket.local_addr()?,
            stun_server_addr: stun_host,
            recv_from_addr: recv_addr,
            mapped_socket_addr: Self::extrace_mapped_addr(&msg),
            changed_socket_addr,
            change_ip,
            change_port,

            real_ip_changed,
            real_port_changed,

            latency_us: now.elapsed().as_micros() as u32,
        };

        tracing::trace!(
            ?stun_host,
            ?recv_addr,
            ?changed_socket_addr,
            "finish stun bind request"
        );

        Ok(resp)
    }
}

struct StunClientBuilder {
    udp: Arc<UdpSocket>,
    task_set: JoinSet<()>,
    stun_packet_sender: broadcast::Sender<StunPacket>,
}

impl StunClientBuilder {
    pub fn new(udp: Arc<UdpSocket>) -> Self {
        let (stun_packet_sender, _) = broadcast::channel(1024);
        let mut task_set = JoinSet::new();

        let udp_clone = udp.clone();
        let stun_packet_sender_clone = stun_packet_sender.clone();
        task_set.spawn(
            async move {
                let mut buf = [0; 1620];
                tracing::trace!("start stun packet listener");
                loop {
                    let Ok((len, addr)) = udp_clone.recv_from(&mut buf).await else {
                        tracing::error!("udp recv_from error");
                        break;
                    };
                    let data = buf[..len].to_vec();
                    tracing::trace!(?addr, ?data, "recv udp stun packet");
                    let _ = stun_packet_sender_clone.send(StunPacket { data, addr });
                }
            }
            .instrument(tracing::info_span!("stun_packet_listener")),
        );

        Self {
            udp,
            task_set,
            stun_packet_sender,
        }
    }

    pub fn new_stun_client(&self, stun_server: SocketAddr) -> StunClient {
        StunClient::new(
            stun_server,
            self.udp.clone(),
            self.stun_packet_sender.subscribe(),
        )
    }

    pub async fn stop(&mut self) {
        self.task_set.abort_all();
        while self.task_set.join_next().await.is_some() {}
    }
}

#[derive(Debug, Clone)]
pub enum StunTransport {
    Udp,
    Tcp,
}

#[derive(Debug, Clone)]
pub struct StunNatTypeDetectResult {
    transport: StunTransport,
    source_addr: SocketAddr,
    stun_resps: Vec<BindRequestResponse>,
    // if we are easy symmetric nat, we need to test with another port to check inc or dec
    extra_bind_test: Option<BindRequestResponse>,
}

impl StunNatTypeDetectResult {
    fn new(
        transport: StunTransport,
        source_addr: SocketAddr,
        stun_resps: Vec<BindRequestResponse>,
    ) -> Self {
        Self {
            transport,
            source_addr,
            stun_resps,
            extra_bind_test: None,
        }
    }

    fn has_ip_changed_resp(&self) -> bool {
        for resp in self.stun_resps.iter() {
            if resp.real_ip_changed {
                return true;
            }
        }
        false
    }

    fn has_port_changed_resp(&self) -> bool {
        for resp in self.stun_resps.iter() {
            if resp.real_port_changed {
                return true;
            }
        }
        false
    }

    fn is_open_internet(&self) -> bool {
        for resp in self.stun_resps.iter() {
            if resp.mapped_socket_addr == Some(self.source_addr) {
                return true;
            }
        }
        false
    }

    fn is_no_pat(&self) -> bool {
        for resp in self.stun_resps.iter() {
            if resp.mapped_socket_addr.map(|x| x.port()) == Some(self.source_addr.port()) {
                return true;
            }
        }
        false
    }

    fn stun_server_count(&self) -> usize {
        // find resp with distinct stun server
        self.stun_resps
            .iter()
            .map(|x| x.recv_from_addr)
            .collect::<BTreeSet<_>>()
            .len()
    }

    fn is_cone(&self) -> bool {
        // if unique mapped addr count is less than stun server count, it is cone
        let mapped_addr_count = self
            .stun_resps
            .iter()
            .filter_map(|x| x.mapped_socket_addr)
            .collect::<BTreeSet<_>>()
            .len();
        mapped_addr_count == 1
    }

    fn nat_type_udp(&self) -> NatType {
        if self.stun_server_count() < 2 {
            return NatType::Unknown;
        }

        if self.is_cone() {
            if self.has_ip_changed_resp() {
                if self.is_open_internet() {
                    NatType::OpenInternet
                } else if self.is_no_pat() {
                    NatType::NoPat
                } else {
                    NatType::FullCone
                }
            } else if self.has_port_changed_resp() {
                NatType::Restricted
            } else {
                NatType::PortRestricted
            }
        } else if !self.stun_resps.is_empty() {
            if self.public_ips().len() != 1
                || self.usable_stun_resp_count() <= 1
                || self.max_port() - self.min_port() > 15
            {
                NatType::Symmetric
            } else if let Some(extra_bind_mapped) = self
                .extra_bind_test
                .as_ref()
                .and_then(|extra| extra.mapped_socket_addr)
            {
                let extra_port = extra_bind_mapped.port();

                let max_port_diff = extra_port.saturating_sub(self.max_port());
                let min_port_diff = self.min_port().saturating_sub(extra_port);
                if max_port_diff != 0 && max_port_diff < 100 {
                    NatType::SymmetricEasyInc
                } else if min_port_diff != 0 && min_port_diff < 100 {
                    NatType::SymmetricEasyDec
                } else {
                    NatType::Symmetric
                }
            } else {
                NatType::Symmetric
            }
        } else {
            NatType::Unknown
        }
    }

    fn nat_type_tcp(&self) -> NatType {
        if self.is_open_internet() {
            return NatType::OpenInternet;
        }

        if self.stun_server_count() < 2 || self.stun_resps.is_empty() {
            return NatType::Unknown;
        }

        if self.is_cone() {
            if self.is_no_pat() {
                NatType::NoPat
            } else {
                NatType::FullCone
            }
        } else {
            NatType::Symmetric
        }
    }

    pub fn nat_type(&self) -> NatType {
        match self.transport {
            StunTransport::Udp => self.nat_type_udp(),
            StunTransport::Tcp => self.nat_type_tcp(),
        }
    }

    pub fn public_ips(&self) -> Vec<IpAddr> {
        self.stun_resps
            .iter()
            .filter_map(|x| x.mapped_socket_addr.map(|x| x.ip()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn collect_available_stun_server(&self) -> Vec<SocketAddr> {
        let mut ret = vec![];
        for resp in self.stun_resps.iter() {
            if !ret.contains(&resp.stun_server_addr) {
                ret.push(resp.stun_server_addr);
            }
        }
        ret
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.source_addr
    }

    pub fn extend_result(&mut self, other: StunNatTypeDetectResult) {
        self.stun_resps.extend(other.stun_resps);
    }

    pub fn min_port(&self) -> u16 {
        self.stun_resps
            .iter()
            .filter_map(|x| x.mapped_socket_addr.map(|x| x.port()))
            .min()
            .unwrap_or(0)
    }

    pub fn max_port(&self) -> u16 {
        self.stun_resps
            .iter()
            .filter_map(|x| x.mapped_socket_addr.map(|x| x.port()))
            .max()
            .unwrap_or(u16::MAX)
    }

    pub fn usable_stun_resp_count(&self) -> usize {
        self.stun_resps
            .iter()
            .filter(|x| x.mapped_socket_addr.is_some())
            .count()
    }
}

pub struct UdpNatTypeDetector {
    stun_server_hosts: Vec<String>,
    max_ip_per_domain: u32,
}

impl UdpNatTypeDetector {
    pub fn new(stun_server_hosts: Vec<String>, max_ip_per_domain: u32) -> Self {
        Self {
            stun_server_hosts,
            max_ip_per_domain,
        }
    }

    async fn get_extra_bind_result(
        &self,
        source_port: u16,
        stun_server: SocketAddr,
    ) -> Result<BindRequestResponse, Error> {
        let udp = Arc::new(crate::common::network::bind_udp_v4_physical(source_port).await?);
        let client_builder = StunClientBuilder::new(udp.clone());
        client_builder
            .new_stun_client(stun_server)
            .bind_request(false, false)
            .await
    }

    pub async fn detect_nat_type(
        &self,
        source_port: u16,
    ) -> Result<StunNatTypeDetectResult, Error> {
        let udp = Arc::new(crate::common::network::bind_udp_v4_physical(source_port).await?);
        self.detect_nat_type_with_socket(udp).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn detect_nat_type_with_socket(
        &self,
        udp: Arc<UdpSocket>,
    ) -> Result<StunNatTypeDetectResult, Error> {
        let mut stun_servers = vec![];
        let mut host_resolver = HostResolverIter::new(
            self.stun_server_hosts.clone(),
            self.max_ip_per_domain,
            false,
        );
        while let Some(addr) = host_resolver.next().await {
            stun_servers.push(addr);
        }

        let client_builder = StunClientBuilder::new(udp.clone());
        let mut stun_task_set = JoinSet::new();

        for stun_server in stun_servers.iter() {
            stun_task_set.spawn(
                client_builder
                    .new_stun_client(*stun_server)
                    .bind_request(false, false),
            );
            stun_task_set.spawn(
                client_builder
                    .new_stun_client(*stun_server)
                    .bind_request(false, true),
            );
            stun_task_set.spawn(
                client_builder
                    .new_stun_client(*stun_server)
                    .bind_request(true, true),
            );
        }

        let mut bind_resps = vec![];
        while let Some(resp) = stun_task_set.join_next().await {
            if let Ok(Ok(resp)) = resp {
                bind_resps.push(resp);
            }
        }

        Ok(StunNatTypeDetectResult::new(
            StunTransport::Udp,
            udp.local_addr()?,
            bind_resps,
        ))
    }
}

#[derive(Debug, Clone)]
struct TcpStunClient {
    stun_server: SocketAddr,
    conn_timeout: Duration,
    io_timeout: Duration,
    source_port: u16,
}

impl TcpStunClient {
    pub fn new(stun_server: SocketAddr, source_port: u16) -> Self {
        Self {
            stun_server,
            conn_timeout: Duration::from_millis(1500),
            io_timeout: Duration::from_millis(3000),
            source_port,
        }
    }

    fn extract_mapped_addr(msg: &Message<Attribute>) -> Option<SocketAddr> {
        let mut mapped_addr = None;
        for x in msg.attributes() {
            match x {
                Attribute::MappedAddress(addr) if mapped_addr.is_none() => {
                    let _ = mapped_addr.insert(addr.address());
                }
                Attribute::XorMappedAddress(addr) if mapped_addr.is_none() => {
                    let _ = mapped_addr.insert(addr.address());
                }
                _ => {}
            }
        }
        mapped_addr
    }

    fn message_size_from_header(header: &[u8; 20]) -> Result<usize, Error> {
        if (header[0] & 0b1100_0000) != 0 {
            return Err(Error::MessageDecodeError(
                "invalid stun message type".to_string(),
            ));
        }
        let msg_len = u16::from_be_bytes([header[2], header[3]]) as usize;
        if !msg_len.is_multiple_of(4) {
            return Err(Error::MessageDecodeError(
                "invalid stun message length".to_string(),
            ));
        }
        let total = 20usize
            .checked_add(msg_len)
            .ok_or_else(|| Error::MessageDecodeError("invalid stun message size".to_string()))?;
        if total > 4096 {
            return Err(Error::MessageDecodeError(
                "stun message too large".to_string(),
            ));
        }
        Ok(total)
    }

    async fn tcp_read_stun_message(
        stream: &mut tokio::net::TcpStream,
        timeout: Duration,
    ) -> Result<Message<Attribute>, Error> {
        let mut header = [0u8; 20];
        tokio::time::timeout(timeout, stream.read_exact(&mut header)).await??;
        let total_size = Self::message_size_from_header(&header)?;
        let mut buf = vec![0u8; total_size];
        buf[..20].copy_from_slice(&header);
        if total_size > 20 {
            tokio::time::timeout(timeout, stream.read_exact(&mut buf[20..])).await??;
        }

        let mut decoder = MessageDecoder::<Attribute>::new();
        let Ok(msg) = decoder
            .decode_from_bytes(&buf)
            .with_context(|| "decode tcp stun message")?
        else {
            return Err(Error::MessageDecodeError(
                "invalid stun message".to_string(),
            ));
        };
        Ok(msg)
    }

    async fn connect(&self) -> Result<tokio::net::TcpStream, Error> {
        #[allow(unused_mut)]
        let mut bind_addr = match self.stun_server {
            SocketAddr::V4(_) => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), self.source_port)
            }
            SocketAddr::V6(_) => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), self.source_port)
            }
        };

        let socket2_socket = socket2::Socket::new(
            socket2::Domain::for_address(self.stun_server),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;

        if bind_addr.is_ipv6() {
            socket2_socket.set_only_v6(true)?;
        }

        if self.stun_server.is_ipv4() {
            #[cfg(target_os = "windows")]
            if let Some((iface_name, local_ip)) =
                crate::common::network::primary_physical_ipv4_iface()
            {
                let phys_bind = SocketAddr::new(IpAddr::V4(local_ip), self.source_port);
                if crate::arch::windows::setup_socket_for_win(
                    &socket2_socket,
                    &phys_bind,
                    Some(iface_name),
                    false,
                )
                .is_ok()
                {
                    bind_addr = phys_bind;
                }
            }

            #[cfg(target_os = "macos")]
            if let Some((_iface_name, if_index, local_ip)) =
                crate::common::network::primary_physical_ipv4_iface_with_index()
            {
                if let Some(nz) = std::num::NonZeroU32::new(if_index) {
                    if socket2_socket.bind_device_by_index_v4(Some(nz)).is_ok() {
                        bind_addr = SocketAddr::new(IpAddr::V4(local_ip), self.source_port);
                    }
                }
            }

            #[cfg(target_os = "linux")]
            if let Some((iface_name, _if_index, local_ip)) =
                crate::common::network::primary_physical_ipv4_iface_with_index()
            {
                let _ = socket2_socket.bind_device(Some(iface_name.as_bytes()));
                bind_addr = SocketAddr::new(IpAddr::V4(local_ip), self.source_port);
            }
        }

        socket2_socket.set_nonblocking(true)?;
        socket2_socket.set_reuse_address(true)?;

        #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
        {
            let _ = socket2_socket.set_reuse_port(true);
        }

        socket2_socket.bind(&SockAddr::from(bind_addr))?;

        let socket = tokio::net::TcpSocket::from_std_stream(socket2_socket.into());
        let stream =
            tokio::time::timeout(self.conn_timeout, socket.connect(self.stun_server)).await??;

        let _ = SockRef::from(&stream).set_linger(Some(Duration::ZERO));

        Ok(stream)
    }

    #[tracing::instrument(ret, level = Level::TRACE)]
    pub async fn bind_request(self) -> Result<BindRequestResponse, Error> {
        let mut stream = self.connect().await?;
        let local_addr = stream.local_addr()?;
        let stun_host = self.stun_server;

        let tid = rand::random::<u32>();
        let message = Message::<Attribute>::new(MessageClass::Request, BINDING, u32_to_tid(tid));
        let mut encoder = MessageEncoder::new();
        let msg = encoder
            .encode_into_bytes(message.clone())
            .with_context(|| "encode tcp stun message")?;
        tokio::time::timeout(self.io_timeout, stream.write_all(msg.as_slice())).await??;

        let now = Instant::now();
        let msg = Self::tcp_read_stun_message(&mut stream, self.io_timeout).await?;
        if msg.class() != MessageClass::SuccessResponse
            || msg.method() != BINDING
            || tid_to_u32(&msg.transaction_id()) != tid
        {
            return Err(Error::MessageDecodeError(
                "unexpected stun response".to_string(),
            ));
        }

        Ok(BindRequestResponse {
            local_addr,
            stun_server_addr: stun_host,
            recv_from_addr: stun_host,
            mapped_socket_addr: Self::extract_mapped_addr(&msg),
            changed_socket_addr: None,
            change_ip: false,
            change_port: false,
            real_ip_changed: false,
            real_port_changed: false,
            latency_us: now.elapsed().as_micros() as u32,
        })
    }
}

pub struct TcpNatTypeDetector {
    stun_server_hosts: Vec<String>,
    max_ip_per_domain: u32,
}

impl TcpNatTypeDetector {
    pub fn new(stun_server_hosts: Vec<String>, max_ip_per_domain: u32) -> Self {
        Self {
            stun_server_hosts,
            max_ip_per_domain,
        }
    }

    #[tracing::instrument(skip(self))]
    pub async fn detect_nat_type(
        &self,
        source_port: u16,
    ) -> Result<StunNatTypeDetectResult, Error> {
        let mut stun_servers = vec![];
        let mut host_resolver = HostResolverIter::new(
            self.stun_server_hosts.clone(),
            self.max_ip_per_domain,
            false,
        );
        while let Some(addr) = host_resolver.next().await {
            stun_servers.push(addr);
        }

        let mut bind_resps = vec![];
        let mut source_addr = None;
        let mut selected_source_port = if source_port == 0 {
            None
        } else {
            Some(source_port)
        };
        for server in stun_servers.iter() {
            let resp = TcpStunClient::new(*server, selected_source_port.unwrap_or(0))
                .bind_request()
                .await;
            if let Ok(resp) = resp {
                if selected_source_port.is_none() {
                    selected_source_port = Some(resp.local_addr.port());
                }
                source_addr.get_or_insert(resp.local_addr);
                bind_resps.push(resp);
                if bind_resps.len() >= 3 {
                    break;
                }
            }
        }

        let Some(source_addr) = source_addr else {
            return Err(Error::NotFound);
        };
        Ok(StunNatTypeDetectResult::new(
            StunTransport::Tcp,
            source_addr,
            bind_resps,
        ))
    }
}

#[async_trait::async_trait]
#[auto_impl::auto_impl(&, Arc, Box)]
pub trait StunInfoCollectorTrait: Send + Sync {
    fn get_stun_info(&self) -> StunInfo;
    async fn get_udp_port_mapping(&self, local_port: u16) -> Result<SocketAddr, Error>;
    async fn get_udp_port_mapping_with_socket(
        &self,
        udp: Arc<UdpSocket>,
    ) -> Result<SocketAddr, Error>;
    async fn get_tcp_port_mapping(&self, local_port: u16) -> Result<SocketAddr, Error>;
    /// Called when local IPv4 interfaces change (e.g. Wi-Fi switch) to drop stale NAT/public IP
    /// state and trigger immediate re-detection instead of waiting for the 600s refresh timer.
    fn on_network_changed(&self) {}
}

#[path = "tcp_probe_policy.rs"]
mod tcp_probe_policy;

pub struct StunInfoCollector {
    stun_servers: Arc<RwLock<Vec<String>>>,
    tcp_stun_servers: Arc<RwLock<Vec<String>>>,
    stun_servers_v6: Arc<RwLock<Vec<String>>>,
    udp_nat_test_result: Arc<RwLock<Option<StunNatTypeDetectResult>>>,
    tcp_nat_test_result: Arc<RwLock<Option<StunNatTypeDetectResult>>>,
    public_ipv6: Arc<AtomicCell<Option<Ipv6Addr>>>,
    nat_test_result_time: Arc<AtomicCell<chrono::DateTime<Local>>>,
    redetect_notify: Arc<tokio::sync::Notify>,
    redetect_epoch: Arc<AtomicU64>,
    tasks: std::sync::Mutex<JoinSet<()>>,
    started: AtomicBool,
}

#[async_trait::async_trait]
impl StunInfoCollectorTrait for StunInfoCollector {
    fn get_stun_info(&self) -> StunInfo {
        self.start_stun_routine();

        // Read the cache and configuration together, in the same order as the probes.
        let (require_udp, udp_result) = {
            let cache = self.udp_nat_test_result.read().unwrap();
            let enabled = !self.stun_servers.read().unwrap().is_empty();
            (enabled, if enabled { cache.clone() } else { None })
        };
        let tcp_result = self.tcp_nat_test_result.read().unwrap().clone();
        if udp_result.is_none() && tcp_result.is_none() {
            return Default::default();
        }

        // Patch 12d: when UDP is enabled, never publish unverified TCP exits.
        let udp_ips = udp_result.as_ref().map(|r| r.public_ips()).unwrap_or_default();
        let tcp_ips = tcp_result.as_ref().map(|r| r.public_ips()).unwrap_or_default();
        let tcp_allowed = tcp_probe_policy::batch_allowed(require_udp, &udp_ips, &tcp_ips);
        let ports = if require_udp { &udp_result } else { &tcp_result };
        let ips = if require_udp { udp_ips } else { tcp_ips };
        let mut public_ip: BTreeSet<String> = ips.iter().map(ToString::to_string).collect();
        if let Some(v6) = self.public_ipv6.load() {
            public_ip.insert(v6.to_string());
        }

        StunInfo {
            udp_nat_type: udp_result
                .as_ref()
                .map(|x| x.nat_type() as i32)
                .unwrap_or(NatType::Unknown as i32),
            tcp_nat_type: if tcp_allowed {
                tcp_result
                    .as_ref()
                    .map(|x| x.nat_type() as i32)
                    .unwrap_or(NatType::Unknown as i32)
            } else {
                NatType::Unknown as i32
            },
            last_update_time: self.nat_test_result_time.load().timestamp(),
            public_ip: public_ip.into_iter().collect(),
            min_port: ports
                .as_ref()
                .map(|x| x.min_port() as u32)
                .unwrap_or(0),
            max_port: ports
                .as_ref()
                .map(|x| x.max_port() as u32)
                .unwrap_or(0),
        }
    }

    async fn get_udp_port_mapping(&self, local_port: u16) -> Result<SocketAddr, Error> {
        let udp = Arc::new(crate::common::network::bind_udp_v4_physical(local_port).await?);
        self.get_udp_port_mapping_with_socket(udp).await
    }

    async fn get_udp_port_mapping_with_socket(
        &self,
        udp: Arc<UdpSocket>,
    ) -> Result<SocketAddr, Error> {
        self.start_stun_routine();

        let cached_servers = self
            .udp_nat_test_result
            .read()
            .unwrap()
            .clone()
            .map(|x| x.collect_available_stun_server())
            .unwrap_or_default();
        let had_cached = !cached_servers.is_empty();
        let mut stun_servers = cached_servers;

        // my_Remote Patch 13: always ensure >= 3 diverse STUN candidates across configured
        // providers so high packet-loss / rate-limited cached IPs never exhaust the race.
        if stun_servers.len() < 4 {
            let mut host_resolver =
                HostResolverIter::new(self.stun_servers.read().unwrap().clone(), 1, false);
            while let Some(addr) = host_resolver.next().await {
                if !stun_servers.contains(&addr) {
                    stun_servers.push(addr);
                }
                if stun_servers.len() >= 4 {
                    break;
                }
            }
        }

        stun_servers = diversify_stun_servers_by_prefix(stun_servers);

        if stun_servers.is_empty() {
            return Err(Error::NotFound);
        }

        let mut client_builder = StunClientBuilder::new(udp.clone());

        // Race up to 3 diverse STUN providers in parallel and return the first valid mapping.
        if let Some(mapped) = race_stun_servers(&client_builder, &stun_servers[..stun_servers.len().min(3)]).await {
            client_builder.stop().await;
            return Ok(mapped);
        }

        // Fallback wave 1: race any remaining candidate servers.
        if stun_servers.len() > 3 {
            if let Some(mapped) = race_stun_servers(&client_builder, &stun_servers[3..]).await {
                client_builder.stop().await;
                return Ok(mapped);
            }
        }

        // Fallback wave 2: if cached servers all dropped/rate-limited, resolve fresh IPs per domain.
        if had_cached {
            let mut fresh = Vec::new();
            let mut host_resolver =
                HostResolverIter::new(self.stun_servers.read().unwrap().clone(), 1, false);
            while let Some(addr) = host_resolver.next().await {
                if !stun_servers.contains(&addr) && !fresh.contains(&addr) {
                    fresh.push(addr);
                }
                if fresh.len() >= 3 {
                    break;
                }
            }
            if !fresh.is_empty() {
                if let Some(mapped) = race_stun_servers(&client_builder, &fresh).await {
                    client_builder.stop().await;
                    return Ok(mapped);
                }
            }
        }

        client_builder.stop().await;

        Err(Error::NotFound)
    }

    async fn get_tcp_port_mapping(&self, local_port: u16) -> Result<SocketAddr, Error> {
        self.start_stun_routine();

        let epoch = self.redetect_epoch.load(Ordering::SeqCst);
        let mut stun_servers = self
            .tcp_nat_test_result
            .read()
            .unwrap()
            .clone()
            .map(|x| x.collect_available_stun_server())
            .unwrap_or_default();

        if stun_servers.is_empty() {
            let mut host_resolver =
                HostResolverIter::new(self.tcp_stun_servers.read().unwrap().clone(), 2, false);
            while let Some(addr) = host_resolver.next().await {
                stun_servers.push(addr);
                if stun_servers.len() >= 2 {
                    break;
                }
            }
        }

        if stun_servers.is_empty() {
            return Err(Error::NotFound);
        }

        for server in stun_servers.iter() {
            let Ok(ret) = TcpStunClient::new(*server, local_port).bind_request().await else {
                tracing::warn!(?server, "tcp stun bind request failed");
                continue;
            };

            if let Some(mapped_addr) = ret.mapped_socket_addr {
                let udp = self.udp_nat_test_result.read().unwrap();
                if self.redetect_epoch.load(Ordering::SeqCst) != epoch {
                    return Err(Error::NotFound);
                }
                // The aggregate result can include several exits. Check this exact
                // mapping again before returning it to the peer.
                let require_udp = !self.stun_servers.read().unwrap().is_empty();
                let ips = udp.as_ref().map(|r| r.public_ips()).unwrap_or_default();
                if !tcp_probe_policy::mapping_allowed(require_udp, &ips, mapped_addr.ip()) {
                    tracing::debug!("skipping unverified TCP STUN exit");
                    continue;
                }
                return Ok(mapped_addr);
            }
        }

        Err(Error::NotFound)
    }

    fn on_network_changed(&self) {
        self.redetect_epoch.fetch_add(1, Ordering::SeqCst);
        *self.udp_nat_test_result.write().unwrap() = None;
        *self.tcp_nat_test_result.write().unwrap() = None;
        self.public_ipv6.store(None);
        self.update_stun_info();
    }
}

/// Reorder STUN server addresses so servers from distinct `/16` IPv4 prefixes come first,
/// maximizing provider diversity during parallel port-mapping races.
fn diversify_stun_servers_by_prefix(servers: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut primary = Vec::with_capacity(servers.len());
    let mut secondary = Vec::new();
    let mut seen_prefixes = BTreeSet::new();
    for addr in servers {
        let prefix = match addr.ip() {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                Some((o[0], o[1]))
            }
            IpAddr::V6(_) => None,
        };
        if let Some(p) = prefix {
            if seen_prefixes.insert(p) {
                primary.push(addr);
            } else {
                secondary.push(addr);
            }
        } else {
            primary.push(addr);
        }
    }
    primary.extend(secondary);
    primary
}

async fn race_stun_servers(
    client_builder: &StunClientBuilder,
    servers: &[SocketAddr],
) -> Option<SocketAddr> {
    let mut race = JoinSet::new();
    for &server in servers {
        let client = client_builder.new_stun_client(server);
        race.spawn(async move { (server, client.bind_request(false, false).await) });
    }
    while let Some(res) = race.join_next().await {
        match res {
            Ok((_srv, Ok(ret))) => {
                if let Some(mapped_addr) = ret.mapped_socket_addr {
                    race.abort_all();
                    return Some(mapped_addr);
                }
            }
            Ok((server, Err(_))) => {
                tracing::debug!(?server, "stun bind request failed during parallel race");
            }
            Err(_) => {}
        }
    }
    None
}

impl StunInfoCollector {
    pub fn new(
        udp_stun_servers: Vec<String>,
        tcp_stun_servers: Vec<String>,
        stun_servers_v6: Vec<String>,
    ) -> Self {
        Self {
            stun_servers: Arc::new(RwLock::new(udp_stun_servers)),
            tcp_stun_servers: Arc::new(RwLock::new(tcp_stun_servers)),
            stun_servers_v6: Arc::new(RwLock::new(stun_servers_v6)),
            udp_nat_test_result: Arc::new(RwLock::new(None)),
            tcp_nat_test_result: Arc::new(RwLock::new(None)),
            public_ipv6: Arc::new(AtomicCell::new(None)),
            nat_test_result_time: Arc::new(AtomicCell::new(Local::now())),
            redetect_notify: Arc::new(tokio::sync::Notify::new()),
            redetect_epoch: Arc::new(AtomicU64::new(0)),
            tasks: std::sync::Mutex::new(JoinSet::new()),
            started: AtomicBool::new(false),
        }
    }

    pub fn new_with_default_servers() -> Self {
        Self::new(
            Self::get_default_servers(),
            Self::get_default_tcp_servers(),
            Self::get_default_servers_v6(),
        )
    }

    pub fn set_stun_servers(&self, stun_servers: Vec<String>) {
        // Invalidate in-flight probes as well as cached UDP results on reconfiguration.
        let mut cache = self.udp_nat_test_result.write().unwrap();
        let mut servers = self.stun_servers.write().unwrap();
        if *servers != stun_servers {
            *servers = stun_servers;
            *cache = None;
            self.redetect_epoch.fetch_add(1, Ordering::SeqCst);
            self.update_stun_info();
        }
    }

    pub fn set_stun_servers_v6(&self, stun_servers_v6: Vec<String>) {
        let mut g = self.stun_servers_v6.write().unwrap();
        *g = stun_servers_v6;
    }

    pub fn set_tcp_stun_servers(&self, stun_servers: Vec<String>) {
        let mut g = self.tcp_stun_servers.write().unwrap();
        *g = stun_servers;
    }

    pub fn get_default_servers() -> Vec<String> {
        if cfg!(test) {
            Vec::new()
        } else {
            // NOTICE: we may need to choose stun server based on geolocation
            // stun server cross nation may return an external ip address with high latency and loss rate
            DEFAULT_UDP_STUN_SERVERS
                .iter()
                .map(ToString::to_string)
                .collect()
        }
    }

    pub fn get_default_tcp_servers() -> Vec<String> {
        // if test, return empty vector
        if cfg!(test) {
            Vec::new()
        } else {
            DEFAULT_TCP_STUN_SERVERS
                .iter()
                .map(ToString::to_string)
                .collect()
        }
    }

    pub fn get_default_servers_v6() -> Vec<String> {
        if cfg!(test) {
            Vec::new()
        } else {
            DEFAULT_UDP_V6_STUN_SERVERS
                .iter()
                .map(ToString::to_string)
                .collect()
        }
    }

    async fn get_public_ipv6(servers: &[String]) -> Option<Ipv6Addr> {
        let mut ips = HostResolverIter::new(servers.to_vec(), 10, true);
        while let Some(ip) = ips.next().await {
            let Ok(udp_socket) = UdpSocket::bind("[::]:0".to_string()).await else {
                break;
            };
            let udp = Arc::new(udp_socket);
            let ret = StunClientBuilder::new(udp.clone())
                .new_stun_client(ip)
                .bind_request(false, false)
                .await;
            tracing::debug!(?ret, "finish ipv6 udp nat type detect");
            if let Ok(Some(IpAddr::V6(v6))) = ret.map(|x| x.mapped_socket_addr.map(|x| x.ip())) {
                return Some(v6);
            }
        }
        None
    }

    fn start_stun_routine(&self) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }

        let stun_servers = self.stun_servers.clone();
        let udp_nat_test_result = self.udp_nat_test_result.clone();
        let nat_test_time = self.nat_test_result_time.clone();
        let redetect_notify = self.redetect_notify.clone();
        let redetect_epoch = self.redetect_epoch.clone();
        self.tasks.lock().unwrap().spawn(async move {
            loop {
                let epoch = redetect_epoch.load(Ordering::SeqCst);
                let udp_servers = stun_servers.read().unwrap().clone();
                let udp_servers: Vec<String> = udp_servers
                    .iter()
                    .take(2)
                    .chain(udp_servers.iter().skip(2).choose(&mut rand::thread_rng()))
                    .map(|x| x.to_string())
                    .collect();

                let udp_detector = UdpNatTypeDetector::new(udp_servers, 1);
                let mut udp_ret = udp_detector.detect_nat_type(0).await;
                tracing::debug!(?udp_ret, "finish udp nat type detect");

                if redetect_epoch.load(Ordering::SeqCst) != epoch {
                    tracing::debug!("discarding stale UDP STUN probe after network change");
                    continue;
                }

                let mut nat_type = NatType::Unknown;
                if let Ok(resp) = &udp_ret {
                    tracing::debug!(?resp, "got udp nat type detect result");
                    nat_type = resp.nat_type();
                }

                // if nat type is symmtric, detect with another port to gather more info
                if nat_type == NatType::Symmetric {
                    let old_resp = udp_ret.as_mut().unwrap();
                    tracing::debug!(?old_resp, "start get extra bind result");
                    let available_stun_servers = old_resp.collect_available_stun_server();
                    for server in available_stun_servers.iter() {
                        let ret = udp_detector
                            .get_extra_bind_result(0, *server)
                            .await
                            .with_context(|| "get extra bind result failed");
                        tracing::debug!(?ret, "finish udp nat type detect with another port");
                        if let Ok(resp) = ret {
                            old_resp.extra_bind_test = Some(resp);
                            break;
                        }
                    }
                }

                let mut sleep_sec = 10;
                if let Ok(resp) = &udp_ret {
                    let mut cache = udp_nat_test_result.write().unwrap();
                    if redetect_epoch.load(Ordering::SeqCst) != epoch {
                        continue;
                    }
                    nat_test_time.store(Local::now());
                    // Do not clobber a same-network valid NAT detection with a transient empty timeout;
                    // on real network switches `on_network_changed()` already cleared the cache to None.
                    let should_store = nat_type != NatType::Unknown
                        || !resp.stun_resps.is_empty()
                        || cache.is_none();
                    if should_store {
                        *cache = Some(resp.clone());
                    }
                    if nat_type != NatType::Unknown
                        && (nat_type != NatType::Symmetric || resp.extra_bind_test.is_some())
                    {
                        sleep_sec = 600
                    }
                }

                let notified = redetect_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if redetect_epoch.load(Ordering::SeqCst) != epoch {
                    continue;
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(Duration::from_secs(sleep_sec)) => {}
                }
            }
        });

        let udp_servers_for_tcp = self.stun_servers.clone();
        let udp_cache_for_tcp = self.udp_nat_test_result.clone();
        let tcp_stun_servers = self.tcp_stun_servers.clone();
        let tcp_nat_test_result = self.tcp_nat_test_result.clone();
        let nat_test_time = self.nat_test_result_time.clone();
        let redetect_notify = self.redetect_notify.clone();
        let redetect_epoch = self.redetect_epoch.clone();
        self.tasks.lock().unwrap().spawn(async move {
            let mut schedule = tcp_probe_policy::Schedule::default();
            loop {
                let epoch = redetect_epoch.load(Ordering::SeqCst);
                let tcp_servers = schedule.batch(epoch, &tcp_stun_servers.read().unwrap());

                let tcp_detector = TcpNatTypeDetector::new(tcp_servers, 1);
                let tcp_ret = tcp_detector.detect_nat_type(0).await;
                tracing::debug!(?tcp_ret, "finish tcp nat type detect");

                let sleep_sec = {
                    let udp = udp_cache_for_tcp.read().unwrap();
                    let mut cache = tcp_nat_test_result.write().unwrap();
                    if redetect_epoch.load(Ordering::SeqCst) != epoch {
                        continue;
                    }
                    let udp_ips = udp.as_ref().map(|r| r.public_ips()).unwrap_or_default();
                    let tcp_ips = tcp_ret.as_ref().map(|r| r.public_ips()).unwrap_or_default();
                    let raw = tcp_ret.as_ref().map(|r| r.nat_type()).unwrap_or(NatType::Unknown);
                    let (reason, delay) = schedule.next(
                        raw != NatType::Unknown,
                        !udp_servers_for_tcp.read().unwrap().is_empty(),
                        &udp_ips, &tcp_ips,
                    );
                    tracing::info!(?raw, reason, retry_secs = delay, "TCP STUN probe decision");
                    if let Ok(resp) = tcp_ret {
                        nat_test_time.store(Local::now());
                        *cache = Some(resp);
                    }
                    delay
                };

                let notified = redetect_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if redetect_epoch.load(Ordering::SeqCst) != epoch {
                    continue;
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(Duration::from_secs(sleep_sec)) => {}
                }
            }
        });

        // for ipv6
        let stun_servers = self.stun_servers_v6.clone();
        let stored_ipv6 = self.public_ipv6.clone();
        let redetect_notify = self.redetect_notify.clone();
        let redetect_epoch = self.redetect_epoch.clone();
        self.tasks.lock().unwrap().spawn(async move {
            loop {
                let epoch = redetect_epoch.load(Ordering::SeqCst);
                let servers = stun_servers.read().unwrap().clone();
                if servers.is_empty() {
                    let notified = redetect_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if redetect_epoch.load(Ordering::SeqCst) != epoch {
                        continue;
                    }
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = tokio::time::sleep(Duration::from_secs(360)) => {}
                    }
                    continue;
                }
                if let Some(x) = Self::get_public_ipv6(&servers).await {
                    if redetect_epoch.load(Ordering::SeqCst) == epoch {
                        stored_ipv6.store(Some(x));
                    }
                }

                if redetect_epoch.load(Ordering::SeqCst) != epoch {
                    continue;
                }

                let sleep_sec = if stored_ipv6.load().is_none() {
                    60
                } else {
                    360
                };

                let notified = redetect_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if redetect_epoch.load(Ordering::SeqCst) != epoch {
                    continue;
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(Duration::from_secs(sleep_sec)) => {}
                }
            }
        });
    }

    pub fn update_stun_info(&self) {
        self.redetect_notify.notify_waiters();
    }
}

pub struct MockStunInfoCollector {
    pub udp_nat_type: NatType,
}

#[async_trait::async_trait]
impl StunInfoCollectorTrait for MockStunInfoCollector {
    fn get_stun_info(&self) -> StunInfo {
        StunInfo {
            udp_nat_type: self.udp_nat_type as i32,
            tcp_nat_type: NatType::Unknown as i32,
            last_update_time: std::time::Instant::now().elapsed().as_secs() as i64,
            min_port: 100,
            max_port: 200,
            public_ip: vec!["127.0.0.1".to_string(), "::1".to_string()],
        }
    }

    async fn get_udp_port_mapping(&self, mut port: u16) -> Result<std::net::SocketAddr, Error> {
        if port == 0 {
            port = 40144;
        }
        Ok(format!("127.0.0.1:{}", port).parse().unwrap())
    }

    async fn get_udp_port_mapping_with_socket(
        &self,
        udp: Arc<UdpSocket>,
    ) -> Result<std::net::SocketAddr, Error> {
        self.get_udp_port_mapping(udp.local_addr()?.port()).await
    }

    async fn get_tcp_port_mapping(&self, mut port: u16) -> Result<std::net::SocketAddr, Error> {
        if port == 0 {
            port = 40144;
        }
        Ok(format!("127.0.0.1:{}", port).parse().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use crate::tunnel::{TunnelListener, udp::UdpTunnelListener};
    use tokio::time::{sleep, timeout};
    use tokio_util::task::AbortOnDropHandle;

    use super::*;

    #[tokio::test]
    async fn test_udp_nat_type_detector() {
        let collector = StunInfoCollector::new(
            DEFAULT_UDP_STUN_SERVERS
                .iter()
                .map(ToString::to_string)
                .collect(),
            vec![],
            vec![],
        );
        collector.update_stun_info();
        loop {
            let ret = collector.get_stun_info();
            if ret.udp_nat_type != NatType::Unknown as i32 {
                println!("{:#?}", ret);
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let port_mapping = collector.get_udp_port_mapping(3000).await;
        println!("{:#?}", port_mapping);
    }

    #[tokio::test]
    async fn test_internal_stun_server() {
        let mut udp_server1 = UdpTunnelListener::new("udp://0.0.0.0:55555".parse().unwrap());
        let mut udp_server2 = UdpTunnelListener::new("udp://0.0.0.0:55535".parse().unwrap());

        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            udp_server1.listen().await.unwrap();
            loop {
                udp_server1.accept().await.unwrap();
            }
        });
        tasks.spawn(async move {
            udp_server2.listen().await.unwrap();
            loop {
                udp_server2.accept().await.unwrap();
            }
        });

        let stun_servers = vec!["127.0.0.1:55555".to_string(), "127.0.0.1:55535".to_string()];
        let detector = UdpNatTypeDetector::new(stun_servers, 1);
        let ret = detector.detect_nat_type(0).await;
        println!("{:#?}, {:?}", ret, ret.as_ref().unwrap().nat_type());
        assert_eq!(ret.unwrap().nat_type(), NatType::Restricted);
    }

    #[tokio::test]
    async fn test_txt_public_stun_server() {
        let stun_servers = vec!["txt:stun.easytier.cn".to_string()];
        let detector = UdpNatTypeDetector::new(stun_servers, 1);
        timeout(Duration::from_secs(30), async {
            loop {
                let ret = detector.detect_nat_type(0).await;
                println!("{:#?}, {:?}", ret, ret.as_ref().map(|x| x.nat_type()));
                if let Ok(resp) = ret
                    && !resp.stun_resps.is_empty()
                {
                    return;
                }
                sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("stun server should be available");
    }

    #[tokio::test]
    #[ignore]
    async fn test_public_tcp_stun_server_fitauto_ru() {
        let stun_servers = vec![
            "stun.fitauto.ru".to_string(),
            "stun.hot-chilli.net".to_string(),
        ];
        let detector = TcpNatTypeDetector::new(stun_servers, 3);
        let ret = detector.detect_nat_type(0).await;
        println!("{:#?}, {:?}", ret, ret.as_ref().map(|x| x.nat_type()));
        if let Ok(resp) = ret {
            assert!(!resp.stun_resps.is_empty());
        }
    }

    #[tokio::test]
    async fn test_internal_tcp_stun_server_reuse_same_local_port() {
        use stun_codec::rfc5389::attributes::XorMappedAddress;
        use tokio::net::TcpListener;

        async fn spawn_tcp_stun_server() -> (SocketAddr, AbortOnDropHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server_addr = listener.local_addr().unwrap();

            let task = tokio::spawn(async move {
                let (mut stream, peer_addr) = listener.accept().await.unwrap();

                let req = TcpStunClient::tcp_read_stun_message(&mut stream, Duration::from_secs(2))
                    .await
                    .unwrap();
                let mut resp_msg = Message::<Attribute>::new(
                    MessageClass::SuccessResponse,
                    BINDING,
                    req.transaction_id(),
                );
                resp_msg.add_attribute(Attribute::XorMappedAddress(XorMappedAddress::new(
                    peer_addr,
                )));

                let mut encoder = MessageEncoder::new();
                let rsp_buf = encoder.encode_into_bytes(resp_msg).unwrap();
                stream.write_all(rsp_buf.as_slice()).await.unwrap();
            });

            (server_addr, AbortOnDropHandle::new(task))
        }

        let (server1, _t1) = spawn_tcp_stun_server().await;
        let (server2, _t2) = spawn_tcp_stun_server().await;

        let stun_servers = vec![server1.to_string(), server2.to_string()];
        let detector = TcpNatTypeDetector::new(stun_servers, 1);

        let ret = detector.detect_nat_type(0).await.unwrap();
        assert!(ret.stun_resps.len() >= 2);

        let local_ports = ret
            .stun_resps
            .iter()
            .map(|x| x.local_addr.port())
            .collect::<BTreeSet<_>>();
        assert_eq!(local_ports.len(), 1);

        let mapped_ports = ret
            .stun_resps
            .iter()
            .map(|x| x.mapped_socket_addr.unwrap().port())
            .collect::<BTreeSet<_>>();
        assert_eq!(mapped_ports.len(), 1);
        assert_eq!(
            local_ports.into_iter().next(),
            mapped_ports.into_iter().next()
        );
    }

    #[tokio::test]
    async fn test_stun_info_collector_tcp_port_mapping() {
        use stun_codec::rfc5389::attributes::XorMappedAddress;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        let _t = AbortOnDropHandle::new(tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut stream, peer_addr)) = listener.accept().await else {
                    break;
                };

                let req = TcpStunClient::tcp_read_stun_message(&mut stream, Duration::from_secs(2))
                    .await
                    .unwrap();
                let mut resp_msg = Message::<Attribute>::new(
                    MessageClass::SuccessResponse,
                    BINDING,
                    req.transaction_id(),
                );
                resp_msg.add_attribute(Attribute::XorMappedAddress(XorMappedAddress::new(
                    peer_addr,
                )));

                let mut encoder = MessageEncoder::new();
                let rsp_buf = encoder.encode_into_bytes(resp_msg).unwrap();
                stream.write_all(rsp_buf.as_slice()).await.unwrap();
            }
        }));

        let collector = StunInfoCollector::new(vec![], vec![server_addr.to_string()], vec![]);
        collector.set_tcp_stun_servers(vec![server_addr.to_string()]);
        let mapped = collector.get_tcp_port_mapping(0).await.unwrap();
        assert_eq!(mapped.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(mapped.port() > 0);
    }

    #[tokio::test]
    async fn test_v4_stun() {
        let mut udp_server = UdpTunnelListener::new("udp://0.0.0.0:55355".parse().unwrap());
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            udp_server.listen().await.unwrap();
            loop {
                udp_server.accept().await.unwrap();
            }
        });
        let stun_servers = vec!["127.0.0.1:55355".to_string()];

        let detector = UdpNatTypeDetector::new(stun_servers, 1);
        let ret = detector.detect_nat_type(0).await;
        println!("{:#?}, {:?}", ret, ret.as_ref().unwrap().nat_type());
        assert_eq!(ret.unwrap().nat_type(), NatType::Restricted);
    }

    #[tokio::test]
    async fn test_v6_stun() {
        let mut udp_server = UdpTunnelListener::new("udp://[::]:55355".parse().unwrap());
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            udp_server.listen().await.unwrap();
            loop {
                udp_server.accept().await.unwrap();
            }
        });
        let stun_servers = vec!["::1:55355".to_string()];
        let ret = StunInfoCollector::get_public_ipv6(&stun_servers).await;
        println!("{:#?}", ret);
    }

    fn make_mock_bind_resp(
        local: SocketAddr,
        server: SocketAddr,
        mapped: SocketAddr,
    ) -> BindRequestResponse {
        BindRequestResponse {
            local_addr: local,
            stun_server_addr: server,
            recv_from_addr: server,
            mapped_socket_addr: Some(mapped),
            changed_socket_addr: None,
            change_ip: false,
            change_port: false,
            real_ip_changed: false,
            real_port_changed: false,
            latency_us: 1000,
        }
    }

    #[test]
    fn udp_stun_enabled_blocks_overseas_tcp_stun_pollution_and_clears_on_network_change() {
        let collector = StunInfoCollector::new(
            vec!["stun.miwifi.com:3478".to_string()],
            vec!["stun.hot-chilli.net:3478".to_string()],
            vec![],
        );
        // Prevent background network probes in unit test
        collector.started.store(true, Ordering::Relaxed);

        let local: SocketAddr = "192.168.1.121:50000".parse().unwrap();
        let tcp_proxy_ip: SocketAddr = "4.79.52.22:50000".parse().unwrap();
        let tcp_res = StunNatTypeDetectResult::new(
            StunTransport::Tcp,
            local,
            vec![
                make_mock_bind_resp(local, "1.1.1.1:3478".parse().unwrap(), tcp_proxy_ip),
                make_mock_bind_resp(local, "1.1.1.2:3478".parse().unwrap(), tcp_proxy_ip),
            ],
        );
        *collector.tcp_nat_test_result.write().unwrap() = Some(tcp_res);

        // When UDP STUN is configured but empty/recovering, overseas TCP STUN must NOT leak into public_ip or tcp_nat_type.
        let info = collector.get_stun_info();
        assert!(info.public_ip.is_empty(), "TCP proxy IP leaked: {:?}", info.public_ip);
        assert_eq!(info.tcp_nat_type, NatType::Unknown as i32);

        // Once UDP STUN succeeds with real domestic IP, disjoint TCP proxy IP is still rejected.
        let udp_real_ip: SocketAddr = "180.165.29.232:32254".parse().unwrap();
        let udp_res = StunNatTypeDetectResult::new(
            StunTransport::Udp,
            local,
            vec![
                make_mock_bind_resp(local, "111.206.174.2:3478".parse().unwrap(), udp_real_ip),
                make_mock_bind_resp(local, "106.12.71.140:3478".parse().unwrap(), udp_real_ip),
            ],
        );
        *collector.udp_nat_test_result.write().unwrap() = Some(udp_res);
        let info = collector.get_stun_info();
        assert_eq!(info.public_ip, vec!["180.165.29.232".to_string()]);
        assert_eq!(info.udp_nat_type, NatType::PortRestricted as i32);
        assert_eq!(info.tcp_nat_type, NatType::Unknown as i32);

        // Network change must immediately wipe cached UDP/TCP STUN state and bump redetect epoch.
        let epoch_before = collector.redetect_epoch.load(Ordering::SeqCst);
        collector.on_network_changed();
        assert_eq!(collector.redetect_epoch.load(Ordering::SeqCst), epoch_before + 1);
        let cleared = collector.get_stun_info();
        assert!(cleared.public_ip.is_empty());
        assert_eq!(cleared.udp_nat_type, NatType::Unknown as i32);
        assert_eq!(cleared.tcp_nat_type, NatType::Unknown as i32);
    }

    #[test]
    fn udp_toggle_ignores_stale_exit() {
        let servers = vec!["192.0.2.10:3478".to_owned()];
        let collector = StunInfoCollector::new(servers.clone(), vec![], vec![]);
        collector.started.store(true, Ordering::Relaxed); // no network
        let local = "192.168.1.2:50000".parse().unwrap();
        let sample = |transport, mapped| StunNatTypeDetectResult::new(
            transport,
            local,
            vec![
                make_mock_bind_resp(local, "192.0.2.10:3478".parse().unwrap(), mapped),
                make_mock_bind_resp(local, "192.0.2.11:3478".parse().unwrap(), mapped),
            ],
        );
        let udp = sample(StunTransport::Udp, "192.0.2.1:40000".parse().unwrap());
        let tcp = sample(StunTransport::Tcp, "192.0.2.2:50000".parse().unwrap());
        let tcp_type = tcp.nat_type() as i32;
        assert_ne!(tcp_type, NatType::Unknown as i32);
        *collector.tcp_nat_test_result.write().unwrap() = Some(tcp);
        *collector.udp_nat_test_result.write().unwrap() = Some(udp.clone());
        assert_eq!(collector.get_stun_info().tcp_nat_type, NatType::Unknown as i32);

        let epoch = collector.redetect_epoch.load(Ordering::SeqCst);
        collector.set_stun_servers(vec![]);
        assert_ne!(collector.redetect_epoch.load(Ordering::SeqCst), epoch);
        assert!(collector.udp_nat_test_result.read().unwrap().is_none());
        // Even a stale cached sample must not affect a TCP-only report.
        *collector.udp_nat_test_result.write().unwrap() = Some(udp);
        let info = collector.get_stun_info();
        assert_eq!(info.public_ip, vec!["192.0.2.2".to_string()]);
        assert_eq!(info.udp_nat_type, NatType::Unknown as i32);
        assert_eq!(info.tcp_nat_type, tcp_type);
        assert_eq!((info.min_port, info.max_port), (50000, 50000));

        collector.set_stun_servers(servers);
        let info = collector.get_stun_info();
        assert!(info.public_ip.is_empty());
        assert_eq!((info.min_port, info.max_port), (0, 0));
        assert_eq!(info.tcp_nat_type, NatType::Unknown as i32);
    }

    #[test]
    fn diversify_stun_servers_spreads_providers_before_duplicates() {
        let input: Vec<SocketAddr> = vec![
            "111.206.174.2:3478".parse().unwrap(),
            "111.206.174.3:3478".parse().unwrap(),
            "106.12.71.140:3478".parse().unwrap(),
            "175.6.157.107:3478".parse().unwrap(),
        ];
        let out = diversify_stun_servers_by_prefix(input);
        assert_eq!(
            out,
            vec![
                "111.206.174.2:3478".parse().unwrap(),
                "106.12.71.140:3478".parse().unwrap(),
                "175.6.157.107:3478".parse().unwrap(),
                "111.206.174.3:3478".parse().unwrap(),
            ]
        );
    }
}
