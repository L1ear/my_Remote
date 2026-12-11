use std::{
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use guarden::defer;
use rand::{Rng, seq::SliceRandom};
use tokio::sync::RwLock;
use tokio_util::task::AbortOnDropHandle;
use tracing::Level;

use crate::{
    common::{PeerId, global_ctx::ArcGlobalCtx, stun::StunInfoCollectorTrait},
    connector::udp_hole_punch::{
        common::{
            HOLE_PUNCH_PACKET_BODY_LEN, send_symmetric_hole_punch_packet, try_connect_with_socket,
        },
        handle_rpc_result,
    },
    peers::peer_manager::PeerManager,
    proto::{
        peer_rpc::{
            SelectPunchListenerRequest, SendPunchPacketEasySymRequest,
            SendPunchPacketHardSymRequest, SendPunchPacketHardSymResponse, UdpHolePunchRpc,
            UdpHolePunchRpcClientFactory,
        },
        rpc_types::{self, controller::BaseController},
    },
    tunnel::{Tunnel, udp::new_hole_punch_packet},
};

use super::common::{PunchHoleServerCommon, UdpNatType, UdpSocketArray};

const UDP_ARRAY_SIZE_FOR_HARD_SYM: usize = 84;
/// Prime stride < UDP_ARRAY_SIZE_FOR_HARD_SYM (84) so every contiguous 84-port block
/// `[P ..= P + 83]` (e.g. per-destination `+1` enterprise/CGNAT allocators) is mathematically
/// guaranteed to intersect Coset 0 (`<= 324` probes for `1024..=24000`, `<= 909` for `1024..=65535`),
/// while preserving identical birthday-paradox odds against purely random Symmetric NATs.
const HARD_SYM_COMB_STRIDE: usize = 71;
const HARD_SYM_HOT_LOW_PORT_MAX: u16 = 24_000;

/// Build a full bijection of `1..=65535` organized as maximally-dispersed prime-strided cosets:
/// - Coset 0 (`offset = 0`): shuffled `{1024..=24000}` first (`<= 324` ports), then shuffled `{24001..=65535}` (`<= 585` ports);
/// - Cosets `1..71`: golden-ratio-stepped offsets `(i * 37) % 71`, each shuffled internally so traffic never looks like a linear scan;
/// - Privileged ports `1..1024` appended last (shuffled) to preserve a full `1..=65535` bijection.
pub(crate) fn build_strided_comb_ports(stride: usize) -> Vec<u16> {
    let mut rng = rand::thread_rng();
    let mut result = Vec::with_capacity(65_535);
    // Step 37 is coprime to 71 (~0.521), placing Coset 1 at the exact midpoint between Coset 0 points.
    let offset_step = if stride == 71 { 37 } else { 1 };

    for coset_idx in 0..stride {
        let offset = (coset_idx * offset_step) % stride;
        let mut hot_low = Vec::new();
        let mut upper = Vec::new();
        let mut port = 1024usize + offset;
        while port <= 65_535 {
            let p = port as u16;
            if p <= HARD_SYM_HOT_LOW_PORT_MAX {
                hot_low.push(p);
            } else {
                upper.push(p);
            }
            port += stride;
        }
        hot_low.shuffle(&mut rng);
        upper.shuffle(&mut rng);
        result.extend(hot_low);
        result.extend(upper);
    }

    let mut privileged: Vec<u16> = (1..1024).collect();
    privileged.shuffle(&mut rng);
    result.extend(privileged);
    result
}

pub(crate) fn hard_sym_round_probe_budget(round: u32) -> usize {
    match round {
        0 => 340, // covers 100% of Coset 0 hot range 1024..=24000 (324 ports) in ~0.38s
        1 => 300, // covers first half of Coset 0 upper range 24001..=65535
        2 => 280, // completes 100% of Coset 0 across all 1024..=65535 (total 920 >= 909)
        _ => 180, // gentle IPS-safe sweep of Cosets 1..70
    }
}

pub(crate) struct PunchSymToConeHoleServer {
    common: Arc<PunchHoleServerCommon>,

    shuffled_port_vec: Arc<Vec<u16>>,
}

impl PunchSymToConeHoleServer {
    pub(crate) fn new(common: Arc<PunchHoleServerCommon>) -> Self {
        let shuffled_port_vec = build_strided_comb_ports(HARD_SYM_COMB_STRIDE);

        Self {
            common,
            shuffled_port_vec: Arc::new(shuffled_port_vec),
        }
    }

    // hard sym means public port is random and cannot be predicted
    #[tracing::instrument(skip(self), ret)]
    pub(crate) async fn send_punch_packet_easy_sym(
        &self,
        request: SendPunchPacketEasySymRequest,
    ) -> Result<(), rpc_types::error::Error> {
        tracing::info!("send_punch_packet_easy_sym start");

        let listener_addr = request.listener_mapped_addr.ok_or(anyhow::anyhow!(
            "send_punch_packet_easy_sym request missing listener_addr"
        ))?;
        let listener_addr = std::net::SocketAddr::from(listener_addr);
        let listener = self
            .common
            .find_listener(&listener_addr)
            .await
            .ok_or(anyhow::anyhow!(
                "send_punch_packet_easy_sym failed to find listener"
            ))?;

        let public_ips = request
            .public_ips
            .into_iter()
            .map(std::net::Ipv4Addr::from)
            .collect::<Vec<_>>();
        if public_ips.is_empty() {
            tracing::warn!("send_punch_packet_easy_sym got zero len public ip");
            return Err(
                anyhow::anyhow!("send_punch_packet_easy_sym got zero len public ip").into(),
            );
        }

        let transaction_id = request.transaction_id;
        let base_port_num = request.base_port_num;
        let max_port_num = request.max_port_num.max(1);
        let is_incremental = request.is_incremental;

        let port_start = if is_incremental {
            base_port_num.saturating_add(1)
        } else {
            base_port_num.saturating_sub(max_port_num)
        };

        let port_end = if is_incremental {
            base_port_num.saturating_add(max_port_num)
        } else {
            base_port_num.saturating_sub(1)
        };

        if port_end <= port_start {
            return Err(anyhow::anyhow!("send_punch_packet_easy_sym invalid port range").into());
        }

        let ports = (port_start..=port_end)
            .map(|x| x as u16)
            .collect::<Vec<_>>();
        tracing::debug!(
            ?ports,
            ?public_ips,
            "send_punch_packet_easy_sym send to ports"
        );

        for _ in 0..2 {
            send_symmetric_hole_punch_packet(
                &ports,
                listener.clone(),
                transaction_id,
                &public_ips,
                0,
                ports.len(),
            )
            .await
            .with_context(|| "failed to send symmetric hole punch packet")?;
        }

        Ok(())
    }

    // hard sym means public port is random and cannot be predicted
    #[tracing::instrument(skip(self))]
    pub(crate) async fn send_punch_packet_hard_sym(
        &self,
        request: SendPunchPacketHardSymRequest,
    ) -> Result<SendPunchPacketHardSymResponse, rpc_types::error::Error> {
        tracing::info!("try_punch_symmetric start");

        let listener_addr = request.listener_mapped_addr.ok_or(anyhow::anyhow!(
            "try_punch_symmetric request missing listener_addr"
        ))?;
        let listener_addr = std::net::SocketAddr::from(listener_addr);
        let listener = self
            .common
            .find_listener(&listener_addr)
            .await
            .ok_or(anyhow::anyhow!(
                "send_punch_packet_for_cone failed to find listener"
            ))?;

        let public_ips = request
            .public_ips
            .into_iter()
            .map(std::net::Ipv4Addr::from)
            .collect::<Vec<_>>();
        if public_ips.is_empty() {
            tracing::warn!("try_punch_symmetric got zero len public ip");
            return Err(anyhow::anyhow!("try_punch_symmetric got zero len public ip").into());
        }

        let transaction_id = request.transaction_id;
        let last_port_index = request.port_index as usize;
        let max_packets = hard_sym_round_probe_budget(request.round);

        // my_Remote Patch 15: single gentle pass over prime-strided comb ports (900 pps) instead of
        // 2x 700-port (1400-pkt) bursts that tripped enterprise firewall UDP port-scan IPS blacklists.
        // Subsequent rounds sweep maximally-dispersed half-stride cosets for packet-loss resilience.
        let next_port_index = send_symmetric_hole_punch_packet(
            &self.shuffled_port_vec,
            listener.clone(),
            transaction_id,
            &public_ips,
            last_port_index,
            max_packets,
        )
        .await
        .with_context(|| "failed to send symmetric hole punch packet randomly")?;

        Ok(SendPunchPacketHardSymResponse {
            next_port_index: next_port_index as u32,
        })
    }
}

pub(crate) struct PunchSymToConeHoleClient {
    peer_mgr: Arc<PeerManager>,
    udp_array: RwLock<Option<(u64, Arc<UdpSocketArray>)>>,
    try_direct_connect: AtomicBool,
    punch_predicablely: AtomicBool,
    punch_randomly: AtomicBool,
    blacklist: Arc<timedmap::TimedMap<PeerId, ()>>,
}

impl PunchSymToConeHoleClient {
    pub(crate) fn new(
        peer_mgr: Arc<PeerManager>,
        blacklist: Arc<timedmap::TimedMap<PeerId, ()>>,
    ) -> Self {
        Self {
            peer_mgr,
            udp_array: RwLock::new(None),
            try_direct_connect: AtomicBool::new(true),
            punch_predicablely: AtomicBool::new(true),
            punch_randomly: AtomicBool::new(true),
            blacklist,
        }
    }

    async fn prepare_udp_array(&self) -> Result<Arc<UdpSocketArray>, anyhow::Error> {
        let cur_epoch = crate::common::network::network_change_epoch();
        let rlocked = self.udp_array.read().await;
        if let Some((epoch, udp_array)) = rlocked.as_ref() {
            if *epoch == cur_epoch && udp_array.socket_count() >= UDP_ARRAY_SIZE_FOR_HARD_SYM {
                return Ok(udp_array.clone());
            }
        }

        drop(rlocked);
        let mut wlocked = self.udp_array.write().await;
        if let Some((epoch, udp_array)) = wlocked.as_ref() {
            if *epoch == cur_epoch {
                if udp_array.socket_count() < UDP_ARRAY_SIZE_FOR_HARD_SYM {
                    tracing::warn!(
                        active_sockets = udp_array.socket_count(),
                        target = UDP_ARRAY_SIZE_FOR_HARD_SYM,
                        "udp socket array depleted, replenishing missing sockets"
                    );
                    udp_array.start().await?;
                }
                return Ok(udp_array.clone());
            }
            tracing::warn!(
                old_epoch = *epoch,
                cur_epoch,
                "network changed, rebuilding symmetric hole-punch UdpSocketArray on new physical NIC"
            );
            wlocked.take();
        }

        let udp_array = Arc::new(UdpSocketArray::new(
            UDP_ARRAY_SIZE_FOR_HARD_SYM,
            self.peer_mgr.get_global_ctx().net_ns.clone(),
        ));
        udp_array.start().await?;
        wlocked.replace((cur_epoch, udp_array.clone()));
        Ok(udp_array)
    }

    pub(crate) async fn clear_udp_array(&self) {
        let mut wlocked = self.udp_array.write().await;
        wlocked.take();
    }

    /// Compute localized surgical port band `(base_port, width)` ONLY when STUN observations fall
    /// in a tight shared pool (`span <= 400`, meaning all destinations share one nearby port counter).
    /// When `span > 400` (e.g. per-destination `+1` corporate NATs where STUN server A is ~2800 and
    /// STUN server B is ~9600), return `None` immediately so Round 0 runs the prime-strided comb
    /// sweep (which guarantees 100% hit on ANY 84-port contiguous block in `1024..=24000` in ~0.38s
    /// without wasting 800 packets shooting at unrelated STUN counters).
    pub(crate) fn localized_surgical_band(
        stun_info: &crate::proto::common::StunInfo,
        round: u32,
        punch_predicablely: bool,
    ) -> Option<(u16, u32)> {
        if !punch_predicablely
            || stun_info.min_port < 1024
            || stun_info.max_port < stun_info.min_port
        {
            return None;
        }
        let span = stun_info.max_port - stun_info.min_port;
        if span > 400 || round >= 2 {
            return None;
        }
        let min_p = stun_info.min_port as u16;
        let max_p = stun_info.max_port as u16;
        let band_width: u32 = 200;
        let band_base = match round {
            0 => min_p.saturating_sub(40).max(1024),
            _ => max_p.saturating_sub(40).max(1024),
        };
        Some((band_base, band_width))
    }

    async fn get_base_port_for_easy_sym(&self, my_nat_info: UdpNatType) -> Option<u16> {
        let global_ctx = self.peer_mgr.get_global_ctx();
        if my_nat_info.is_easy_sym() {
            match global_ctx
                .get_stun_info_collector()
                .get_udp_port_mapping(0)
                .await
            {
                Ok(addr) => Some(addr.port()),
                ret => {
                    tracing::warn!(?ret, "failed to get udp port mapping for easy sym");
                    None
                }
            }
        } else {
            None
        }
    }

    async fn remote_send_hole_punch_packet_predicable<
        S: UdpHolePunchRpc<Controller = BaseController>,
    >(
        rpc_stub: S,
        base_port_for_easy_sym: Option<u16>,
        my_nat_info: UdpNatType,
        remote_mapped_addr: crate::proto::common::SocketAddr,
        public_ips: Vec<Ipv4Addr>,
        tid: u32,
    ) {
        let Some(inc) = my_nat_info.get_inc_of_easy_sym() else {
            return;
        };
        let req = SendPunchPacketEasySymRequest {
            listener_mapped_addr: remote_mapped_addr.into(),
            public_ips: public_ips.clone().into_iter().map(|x| x.into()).collect(),
            transaction_id: tid,
            base_port_num: base_port_for_easy_sym.unwrap() as u32,
            max_port_num: 50,
            is_incremental: inc,
        };
        tracing::debug!(?req, "send punch packet for easy sym start");
        let ret = rpc_stub
            .send_punch_packet_easy_sym(
                BaseController {
                    timeout_ms: 4000,
                    trace_id: 0,
                    ..Default::default()
                },
                req,
            )
            .await;
        tracing::debug!(?ret, "send punch packet for easy sym return");
    }

    async fn remote_send_hole_punch_packet_band<
        S: UdpHolePunchRpc<Controller = BaseController>,
    >(
        rpc_stub: S,
        base_port_num: u16,
        max_port_num: u32,
        remote_mapped_addr: crate::proto::common::SocketAddr,
        public_ips: Vec<Ipv4Addr>,
        tid: u32,
    ) {
        let req = SendPunchPacketEasySymRequest {
            listener_mapped_addr: remote_mapped_addr.into(),
            public_ips: public_ips.clone().into_iter().map(|x| x.into()).collect(),
            transaction_id: tid,
            base_port_num: base_port_num as u32,
            max_port_num,
            is_incremental: true,
        };
        tracing::info!(
            base_port = base_port_num,
            width = max_port_num,
            ?public_ips,
            "my_Remote low-port-band surgical punch start"
        );
        let ret = rpc_stub
            .send_punch_packet_easy_sym(
                BaseController {
                    timeout_ms: 8000,
                    trace_id: 0,
                    ..Default::default()
                },
                req,
            )
            .await;
        tracing::info!(?ret, "my_Remote low-port-band surgical punch return");
    }

    async fn remote_send_hole_punch_packet_random<
        S: UdpHolePunchRpc<Controller = BaseController>,
    >(
        rpc_stub: S,
        remote_mapped_addr: crate::proto::common::SocketAddr,
        public_ips: Vec<Ipv4Addr>,
        tid: u32,
        round: u32,
        port_index: u32,
    ) -> Option<u32> {
        let req = SendPunchPacketHardSymRequest {
            listener_mapped_addr: remote_mapped_addr.into(),
            public_ips: public_ips.clone().into_iter().map(|x| x.into()).collect(),
            transaction_id: tid,
            round,
            port_index,
        };
        tracing::debug!(?req, "send punch packet for hard sym start");
        match rpc_stub
            .send_punch_packet_hard_sym(
                BaseController {
                    timeout_ms: 12000,
                    trace_id: 0,
                    ..Default::default()
                },
                req,
            )
            .await
        {
            Err(e) => {
                tracing::error!(?e, "failed to send punch packet for hard sym");
                None
            }
            Ok(resp) => Some(resp.next_port_index),
        }
    }

    async fn get_rpc_stub(
        &self,
        dst_peer_id: PeerId,
    ) -> Box<dyn UdpHolePunchRpc<Controller = BaseController> + std::marker::Send + Sync + 'static>
    {
        self.peer_mgr
            .get_peer_rpc_mgr()
            .rpc_client()
            .scoped_client::<UdpHolePunchRpcClientFactory<BaseController>>(
                self.peer_mgr.my_peer_id(),
                dst_peer_id,
                self.peer_mgr.get_global_ctx().get_network_name(),
            )
    }

    async fn check_hole_punch_result<T>(
        global_ctx: ArcGlobalCtx,
        udp_array: &Arc<UdpSocketArray>,
        packet: &[u8],
        tid: u32,
        remote_mapped_addr: crate::proto::common::SocketAddr,
        punch_task: &AbortOnDropHandle<T>,
    ) -> Result<Option<Box<dyn Tunnel>>, anyhow::Error> {
        // my_Remote Patch 11b: event-driven Notify wakeup (react in <1ms when a punch packet lands,
        // instead of blindly sleeping 200ms per check + 1000ms post-finish drain).
        let mut ret_tunnel: Option<Box<dyn Tunnel>> = None;
        let mut finish_time: Option<Instant> = None;
        let mut last_keepalive = Instant::now();
        while finish_time.is_none() || finish_time.as_ref().unwrap().elapsed().as_millis() < 300 {
            let notified = udp_array.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(socket) = udp_array.try_fetch_punched_socket(tid) {
                match try_connect_with_socket(
                    global_ctx.clone(),
                    socket.socket.clone(),
                    remote_mapped_addr.into(),
                )
                .await
                {
                    Ok(tunnel) => {
                        ret_tunnel.replace(tunnel);
                        break;
                    }
                    Err(e) => {
                        tracing::error!(?e, "failed to connect with socket");
                        udp_array.add_new_socket(socket.socket).await?;
                        continue;
                    }
                }
            }

            if finish_time.is_none() && punch_task.is_finished() {
                finish_time = Some(Instant::now());
            }

            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(Duration::from_millis(80)) => {
                    if last_keepalive.elapsed() >= Duration::from_millis(160) {
                        udp_array
                            .send_with_all_once(packet, remote_mapped_addr.into())
                            .await?;
                        last_keepalive = Instant::now();
                    }
                }
            }
        }

        Ok(ret_tunnel)
    }

    #[tracing::instrument(err(level = Level::ERROR), skip(self))]
    pub(crate) async fn do_hole_punching(
        &self,
        dst_peer_id: PeerId,
        round: u32,
        last_port_idx: &mut usize,
        last_remote_mapped: &mut Option<std::net::SocketAddr>,
        comb_round: &mut u32,
        my_nat_info: UdpNatType,
        dst_nat_info: UdpNatType,
    ) -> Result<Option<Box<dyn Tunnel>>, anyhow::Error> {
        // Check if peer is blacklisted
        if self.blacklist.contains(&dst_peer_id) {
            tracing::debug!(?dst_peer_id, "peer is blacklisted, skipping hole punching");
            return Ok(None);
        }

        let udp_array = self.prepare_udp_array().await?;
        let global_ctx = self.peer_mgr.get_global_ctx();

        let rpc_stub = self
            .peer_mgr
            .get_peer_rpc_mgr()
            .rpc_client()
            .scoped_client::<UdpHolePunchRpcClientFactory<BaseController>>(
                self.peer_mgr.my_peer_id(),
                dst_peer_id,
                global_ctx.get_network_name(),
            );

        let resp = rpc_stub
            .select_punch_listener(
                BaseController::default(),
                SelectPunchListenerRequest {
                    force_new: false,
                    prefer_port_mapping: true,
                },
            )
            .await;

        let resp = handle_rpc_result(resp, dst_peer_id, &self.blacklist)?;

        let remote_mapped_addr = resp.listener_mapped_addr.ok_or(anyhow::anyhow!(
            "select_punch_listener response missing listener_mapped_addr"
        ))?;

        // my_Remote Patch 14: always keep the fast 150ms round-0 direct-connect probe even when
        // STUN reports PortRestricted, because select_punch_listener(prefer_port_mapping: true)
        // may have opened an externally reachable UPnP/IGD or NAT-PMP port forward.
        if round == 0
            && self.try_direct_connect.load(Ordering::Relaxed)
            && let Ok(Ok(tunnel)) = tokio::time::timeout(
                Duration::from_millis(150),
                try_connect_with_socket(
                    global_ctx.clone(),
                    Arc::new(crate::common::network::bind_udp_v4_physical(0).await?),
                    remote_mapped_addr.into(),
                ),
            )
            .await
        {
            return Ok(Some(tunnel));
        }

        let stun_info = global_ctx.get_stun_info_collector().get_stun_info();
        let public_ips: Vec<Ipv4Addr> = stun_info
            .public_ip
            .iter()
            .filter_map(|x| x.parse().ok())
            .collect();
        if public_ips.is_empty() {
            return Err(anyhow::anyhow!("failed to get public ips"));
        }

        let remote_addr_std: std::net::SocketAddr = remote_mapped_addr.into();
        if last_remote_mapped.as_ref() != Some(&remote_addr_std) {
            *last_remote_mapped = Some(remote_addr_std);
            *last_port_idx = 0;
            *comb_round = 0;
        }
        tracing::info!(
            ?dst_peer_id,
            round,
            comb_round = *comb_round,
            remote_mapped = %remote_addr_std,
            ?public_ips,
            active_sockets = udp_array.socket_count(),
            stun_min_port = stun_info.min_port,
            stun_max_port = stun_info.max_port,
            ?my_nat_info,
            ?dst_nat_info,
            "sym_to_cone punch attempt"
        );

        let tid = rand::thread_rng().r#gen();
        let packet = new_hole_punch_packet(tid, HOLE_PUNCH_PACKET_BODY_LEN).into_bytes();
        udp_array.add_intreast_tid(tid);
        defer! { udp_array.remove_intreast_tid(tid);}

        let port_index = *last_port_idx as u32;
        let base_port_for_easy_sym = self.get_base_port_for_easy_sym(my_nat_info).await;
        if let Err(e) = udp_array
            .send_with_all(&packet, remote_mapped_addr.into())
            .await
        {
            tracing::warn!(?e, "udp_array send_with_all failed, clearing stale socket array");
            self.clear_udp_array().await;
            return Err(e);
        }

        if self.punch_predicablely.load(Ordering::Relaxed) && base_port_for_easy_sym.is_some() {
            let rpc_stub = self.get_rpc_stub(dst_peer_id).await;
            let punch_task = AbortOnDropHandle::new(tokio::spawn(
                Self::remote_send_hole_punch_packet_predicable(
                    rpc_stub,
                    base_port_for_easy_sym,
                    my_nat_info,
                    remote_mapped_addr,
                    public_ips.clone(),
                    tid,
                ),
            ));
            let ret_tunnel = Self::check_hole_punch_result(
                global_ctx.clone(),
                &udp_array,
                &packet,
                tid,
                remote_mapped_addr,
                &punch_task,
            )
            .await?;

            if let Some(tunnel) = ret_tunnel {
                drop(punch_task);
                return Ok(Some(tunnel));
            }
            let task_ret = punch_task.await;
            tracing::debug!(?task_ret, "predictable punch task got no tunnel");
        } else if let Some((band_base, band_width)) =
            Self::localized_surgical_band(&stun_info, round, self.punch_predicablely.load(Ordering::Relaxed))
        {
            // my_Remote Patch 8d + 12b: run localized surgical bands ONLY during early rounds
            // (2 rounds when span > 4000, 4 rounds when span <= 4000) instead of repeating the
            // same already-missed static bands on every round >= 4 alongside random spray.
            let rpc_stub = self.get_rpc_stub(dst_peer_id).await;
            let punch_task = AbortOnDropHandle::new(tokio::spawn(
                Self::remote_send_hole_punch_packet_band(
                    rpc_stub,
                    band_base,
                    band_width,
                    remote_mapped_addr,
                    public_ips.clone(),
                    tid,
                ),
            ));
            let ret_tunnel = Self::check_hole_punch_result(
                global_ctx.clone(),
                &udp_array,
                &packet,
                tid,
                remote_mapped_addr,
                &punch_task,
            )
            .await?;

            if let Some(tunnel) = ret_tunnel {
                drop(punch_task);
                return Ok(Some(tunnel));
            }
            let _ = punch_task.await;
            return Ok(None);
        }

        let rpc_stub = self.get_rpc_stub(dst_peer_id).await;
        let cur_comb_round = *comb_round;
        let punch_task =
            AbortOnDropHandle::new(tokio::spawn(Self::remote_send_hole_punch_packet_random(
                rpc_stub,
                remote_mapped_addr,
                public_ips.clone(),
                tid,
                cur_comb_round,
                port_index,
            )));
        let ret_tunnel = Self::check_hole_punch_result(
            global_ctx,
            &udp_array,
            &packet,
            tid,
            remote_mapped_addr,
            &punch_task,
        )
        .await?;

        if let Some(tunnel) = ret_tunnel {
            drop(punch_task);
            return Ok(Some(tunnel));
        }

        let punch_task_result = punch_task.await;
        tracing::debug!(?punch_task_result, "random punch task got no tunnel");

        if let Ok(Some(next_port_idx)) = punch_task_result {
            *last_port_idx = next_port_idx as usize;
            *comb_round = comb_round.saturating_add(1);
        } else {
            // On transient RPC timeout/error, restart from Coset 0 instead of jumping to a random index.
            *last_port_idx = 0;
            *comb_round = 0;
        }

        Ok(None)
    }
}

#[cfg(test)]
pub mod tests {
    use std::{
        sync::{Arc, atomic::AtomicU32},
        time::Duration,
    };

    use tokio::net::UdpSocket;

    use crate::{
        connector::udp_hole_punch::{
            RUN_TESTING, UdpHolePunchConnector, tests::create_mock_peer_manager_with_mock_stun,
        },
        peers::tests::{connect_peer_manager, wait_route_appear, wait_route_appear_with_cost},
        proto::common::NatType,
        tunnel::common::tests::wait_for_condition,
    };

    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hole_punch)]
    async fn hole_punching_symmetric_only_random() {
        RUN_TESTING.store(true, std::sync::atomic::Ordering::Relaxed);

        let p_a = create_mock_peer_manager_with_mock_stun(NatType::Symmetric).await;
        let p_b = create_mock_peer_manager_with_mock_stun(NatType::PortRestricted).await;
        let p_c = create_mock_peer_manager_with_mock_stun(NatType::PortRestricted).await;
        connect_peer_manager(p_a.clone(), p_b.clone()).await;
        connect_peer_manager(p_b.clone(), p_c.clone()).await;
        wait_route_appear(p_a.clone(), p_c.clone()).await.unwrap();

        let mut hole_punching_a = UdpHolePunchConnector::new(p_a.clone());
        let mut hole_punching_c = UdpHolePunchConnector::new(p_c.clone());

        hole_punching_a
            .client
            .data()
            .sym_to_cone_client
            .try_direct_connect
            .store(false, std::sync::atomic::Ordering::Relaxed);

        hole_punching_a
            .client
            .data()
            .sym_to_cone_client
            .punch_predicablely
            .store(false, std::sync::atomic::Ordering::Relaxed);

        hole_punching_a.run().await.unwrap();
        hole_punching_c.run().await.unwrap();

        hole_punching_a.client.run_immediately().await;

        wait_for_condition(
            || async {
                hole_punching_a
                    .client
                    .data()
                    .sym_to_cone_client
                    .udp_array
                    .read()
                    .await
                    .is_some()
            },
            Duration::from_secs(5),
        )
        .await;

        println!("start punching {:?}", p_a.list_routes().await);

        wait_for_condition(
            || async {
                wait_route_appear_with_cost(p_a.clone(), p_c.my_peer_id(), Some(1))
                    .await
                    .is_ok()
            },
            Duration::from_secs(60),
        )
        .await;
        println!("{:?}", p_a.list_routes().await);

        wait_for_condition(
            || async {
                hole_punching_a
                    .client
                    .data()
                    .sym_to_cone_client
                    .udp_array
                    .read()
                    .await
                    .is_none()
            },
            Duration::from_secs(10),
        )
        .await;
    }

    #[rstest::rstest]
    #[tokio::test]
    #[serial_test::serial(hole_punch)]
    async fn hole_punching_symmetric_only_predict(#[values("true", "false")] is_inc: bool) {
        use tokio_util::task::AbortOnDropHandle;

        RUN_TESTING.store(true, std::sync::atomic::Ordering::Relaxed);

        let p_a = create_mock_peer_manager_with_mock_stun(if is_inc {
            NatType::SymmetricEasyInc
        } else {
            NatType::SymmetricEasyDec
        })
        .await;
        let p_b = create_mock_peer_manager_with_mock_stun(NatType::PortRestricted).await;
        let p_c = create_mock_peer_manager_with_mock_stun(NatType::PortRestricted).await;
        connect_peer_manager(p_a.clone(), p_b.clone()).await;
        connect_peer_manager(p_b.clone(), p_c.clone()).await;
        wait_route_appear(p_a.clone(), p_c.clone()).await.unwrap();

        let mut hole_punching_a = UdpHolePunchConnector::new(p_a.clone());
        let mut hole_punching_c = UdpHolePunchConnector::new(p_c.clone());

        hole_punching_a
            .client
            .data()
            .sym_to_cone_client
            .try_direct_connect
            .store(false, std::sync::atomic::Ordering::Relaxed);

        hole_punching_a
            .client
            .data()
            .sym_to_cone_client
            .punch_randomly
            .store(false, std::sync::atomic::Ordering::Relaxed);

        hole_punching_a.run().await.unwrap();
        hole_punching_c.run().await.unwrap();

        let udps = if is_inc {
            let udp1 = Arc::new(UdpSocket::bind("0.0.0.0:40147").await.unwrap());
            let udp2 = Arc::new(UdpSocket::bind("0.0.0.0:40194").await.unwrap());
            vec![udp1, udp2]
        } else {
            let udp1 = Arc::new(UdpSocket::bind("0.0.0.0:40141").await.unwrap());
            let udp2 = Arc::new(UdpSocket::bind("0.0.0.0:40100").await.unwrap());
            vec![udp1, udp2]
        };
        // let udp_dec = Arc::new(UdpSocket::bind("0.0.0.0:40140").await.unwrap());
        // let udp_dec2 = Arc::new(UdpSocket::bind("0.0.0.0:40050").await.unwrap());

        let counter = Arc::new(AtomicU32::new(0));

        let mut tasks: Vec<AbortOnDropHandle<()>> = vec![];

        // all these sockets should receive hole punching packet
        for udp in udps.iter().map(Arc::clone) {
            let counter = counter.clone();
            tasks.push(AbortOnDropHandle::new(tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let (len, addr) = udp.recv_from(&mut buf).await.unwrap();
                println!(
                    "got predictable punch packet, {:?} {:?} {:?}",
                    len,
                    addr,
                    udp.local_addr()
                );
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })));
        }

        hole_punching_a.client.run_immediately().await;

        let udp_len = udps.len();
        wait_for_condition(
            || async { counter.load(std::sync::atomic::Ordering::Relaxed) == udp_len as u32 },
            Duration::from_secs(30),
        )
        .await;
    }

    #[test]
    fn localized_surgical_band_only_runs_for_tight_shared_pool() {
        use super::PunchSymToConeHoleClient;
        use crate::proto::common::StunInfo;

        let tight = StunInfo {
            min_port: 2600,
            max_port: 2950,
            ..Default::default()
        };
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&tight, 0, true),
            Some((2560, 200))
        );
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&tight, 1, true),
            Some((2910, 200))
        );
        for r in [2, 3, 10, 99] {
            assert!(
                PunchSymToConeHoleClient::localized_surgical_band(&tight, r, true).is_none(),
                "tight pool must stop repeating static surgical bands on round {}",
                r
            );
        }

        // Per-destination `+1` corporate NATs report widely separated STUN ports (e.g. 2828 vs 9650);
        // skip blind edge bands and go straight to Round-0 prime-strided comb sweep.
        let per_dst_nat = StunInfo {
            min_port: 2828,
            max_port: 9650,
            ..Default::default()
        };
        for r in [0, 1, 2, 42] {
            assert!(
                PunchSymToConeHoleClient::localized_surgical_band(&per_dst_nat, r, true).is_none(),
                "wide per-dst-IP NAT must skip static STUN edge bands on round {}",
                r
            );
        }

        let unbounded = StunInfo {
            min_port: 0,
            max_port: 65535,
            ..Default::default()
        };
        assert!(PunchSymToConeHoleClient::localized_surgical_band(&unbounded, 0, true).is_none());
        assert!(PunchSymToConeHoleClient::localized_surgical_band(&tight, 0, false).is_none());
    }

    #[test]
    fn strided_comb_ports_guarantees_100pct_hit_on_every_84_port_contiguous_block() {
        use super::{
            HARD_SYM_COMB_STRIDE, HARD_SYM_HOT_LOW_PORT_MAX, UDP_ARRAY_SIZE_FOR_HARD_SYM,
            build_strided_comb_ports, hard_sym_round_probe_budget,
        };
        use std::collections::HashSet;

        let ports = build_strided_comb_ports(HARD_SYM_COMB_STRIDE);
        assert_eq!(ports.len(), 65_535);
        let all_set: HashSet<u16> = ports.iter().copied().collect();
        assert_eq!(all_set.len(), 65_535, "must be a full bijection of 1..=65535");
        assert!(!all_set.contains(&0));

        let r0_budget = hard_sym_round_probe_budget(0);
        let r0_set: HashSet<u16> = ports[..r0_budget].iter().copied().collect();
        let max_hot_start = (HARD_SYM_HOT_LOW_PORT_MAX as usize) - (UDP_ARRAY_SIZE_FOR_HARD_SYM - 1);
        for start in 1024..=max_hot_start {
            let hit = (start..start + UDP_ARRAY_SIZE_FOR_HARD_SYM)
                .any(|p| r0_set.contains(&(p as u16)));
            assert!(
                hit,
                "Round 0 ({} probes) missed contiguous 84-port block starting at {}",
                r0_budget, start
            );
        }

        let r0_to_r2_budget = r0_budget
            + hard_sym_round_probe_budget(1)
            + hard_sym_round_probe_budget(2);
        let coset0_set: HashSet<u16> = ports[..r0_to_r2_budget].iter().copied().collect();
        let max_all_start = 65_535 - (UDP_ARRAY_SIZE_FOR_HARD_SYM - 1);
        for start in 1024..=max_all_start {
            let hit = (start..start + UDP_ARRAY_SIZE_FOR_HARD_SYM)
                .any(|p| coset0_set.contains(&(p as u16)));
            assert!(
                hit,
                "Rounds 0..=2 ({} probes) missed contiguous 84-port block starting at {}",
                r0_to_r2_budget, start
            );
        }
    }
}
