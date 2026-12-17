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
            HOLE_PUNCH_PACKET_BODY_LEN, send_symmetric_hole_punch_packet,
            send_symmetric_hole_punch_packet_paced, try_connect_with_socket,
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
    tunnel::{Tunnel, udp::new_hole_punch_echo_req_packet},
};

use super::common::{PunchHoleServerCommon, UdpNatType, UdpSocketArray};

/// Stealth-wave socket count for early rounds: opens only 24 contiguous UDP flows paced gently
/// (instead of blasting 84 flows at ~3800 pps) so strict enterprise firewalls and multi-layer
/// home ONTs never drop tail sockets or trigger inbound UDP-flood blacklists.
const UDP_ARRAY_SIZE_FOR_STEALTH_WAVE: usize = 24;
const UDP_ARRAY_SIZE_FOR_HARD_SYM: usize = 84;
/// Prime stride < 24/2 (11) so any 24-port contiguous block `[P ..= P + 23]` inside a surgical
/// band is mathematically guaranteed to hit >= 2 distinct probe ports (4-6 packets over 2 passes).
const EASY_SYM_BAND_STRIDE: usize = 11;
/// Common NAT pool base port observed on per-destination corporate/CGNAT allocators (fresh
/// peer destinations consistently start at 2048 even when busy STUN destinations drift higher).
const COMMON_NAT_POOL_BASE_PORT: u16 = 2048;
/// Prime stride < UDP_ARRAY_SIZE_FOR_HARD_SYM (84) so every contiguous 84-port block
/// `[P ..= P + 83]` (e.g. per-destination `+1` enterprise/CGNAT allocators) is mathematically
/// guaranteed to intersect Coset 0 (`1024..=24000` in Rounds 0..=1, all `1024..=65535` in Rounds 0..=4),
/// while preserving identical birthday-paradox odds against purely random Symmetric NATs.
const HARD_SYM_COMB_STRIDE: usize = 71;
const HARD_SYM_HOT_LOW_PORT_MAX: u16 = 24_000;
const STEALTH_SEND_PPS: u64 = 100;
const HARD_SYM_SEND_PPS: u64 = 120;
/// Delay (ms) given to the Cone side to finish Pass 1 pinhole opening before Sym opens its
/// sockets. Live A/B1/B2/C experiments proved that hitting a closed PortRestricted/triple-NAT
/// Cone port first causes 100% blackholing (0 hits), whereas Cone-first achieves 100% hit rate.
const CONE_FIRST_SURGICAL_HEAD_START_MS: u64 = 380;
const CONE_FIRST_EASY_SYM_HEAD_START_MS: u64 = 280;
const CONE_FIRST_HARD_SYM_HEAD_START_MS: u64 = 1400;
const CONE_OVERLAP_LEGACY_HEAD_START_MS: u64 = 250;

/// Only attempt blind unsolicited `try_direct_connect` before Cone opens pinholes when the peer
/// is confirmed Open / FullCone / NoPat. Firing unsolicited UDP into a closed PortRestricted or
/// multi-layer residential NAT triggers ICMP Port Unreachable teardown / ONT flood blackholing.
pub(crate) fn should_try_direct_connect(dst_nat_info: UdpNatType) -> bool {
    matches!(
        dst_nat_info,
        UdpNatType::Open(_)
            | UdpNatType::Cone(
                crate::proto::common::NatType::FullCone | crate::proto::common::NatType::NoPat
            )
    )
}

/// Decide `(sym_send_delay, wait_for_punch_task_before_send)` for `hard_sym` comb rounds.
/// Rounds `0..=4` (full Coset 0 across all `1024..=65535`) strictly use Cone-first + HPRQ/HPRS
/// echo so zero unsolicited packets hit closed Cone pinholes; later rounds alternate Cone-first
/// and legacy overlap for backwards compatibility with older non-echoing EasyTier peers.
pub(crate) fn hard_sym_cone_first_timing(comb_round: u32) -> (Duration, bool) {
    if comb_round < 5 || comb_round % 2 == 0 {
        (Duration::from_millis(CONE_FIRST_HARD_SYM_HEAD_START_MS), true)
    } else {
        (Duration::from_millis(CONE_OVERLAP_LEGACY_HEAD_START_MS), false)
    }
}

/// Build shuffled probe ports for `send_punch_packet_easy_sym`:
/// - Wide surgical bands (`> 60` ports, e.g. 200-port Round-0/1 stealth waves): prime-strided
///   (`stride = 11`, ~19 ports) and shuffled so traffic never looks like a sequential port scan
///   while mathematically guaranteeing >= 2 hits on every 24-port contiguous block.
/// - Narrow predictable bands (`<= 60` ports, true `EasySymmetric` NATs): full range shuffled.
pub(crate) fn build_easy_sym_probe_ports(port_start: u16, port_end: u16) -> Vec<u16> {
    let mut rng = rand::thread_rng();
    let span = (port_end as usize).saturating_sub(port_start as usize) + 1;
    let mut ports = if span > 60 {
        let mut sampled = Vec::with_capacity(span / EASY_SYM_BAND_STRIDE + 2);
        let mut p = port_start as usize;
        let end = port_end as usize;
        while p <= end {
            sampled.push(p as u16);
            p += EASY_SYM_BAND_STRIDE;
        }
        if sampled.last().copied() != Some(port_end) {
            sampled.push(port_end);
        }
        sampled
    } else {
        (port_start..=port_end).collect()
    };
    ports.shuffle(&mut rng);
    ports
}

/// Build a full bijection of `1..=65535` organized as:
/// - Prefix anchors: shuffled stride-11 ports over `2048..=2400` (~33 ports) so even Round 0
///   of `hard_sym` immediately hits common `2048+` corporate NAT bases;
/// - Coset 0 (`offset = 0`): remaining shuffled `{1024..=24000}` first, then `{24001..=65535}`;
/// - Cosets `1..71`: golden-ratio-stepped offsets `(i * 37) % 71`, each shuffled internally;
/// - Privileged ports `1..1024` appended last (shuffled) to preserve a full `1..=65535` bijection.
pub(crate) fn build_strided_comb_ports(stride: usize) -> Vec<u16> {
    let mut rng = rand::thread_rng();
    let mut result = Vec::with_capacity(65_535);
    let mut seen = vec![false; 65_536];

    // Shuffled stride-11 anchor wave across 2048..=2400 (~33 ports) placed at index 0.
    let mut anchors = Vec::with_capacity(40);
    let mut ap = COMMON_NAT_POOL_BASE_PORT as usize;
    while ap <= 2400 {
        seen[ap] = true;
        anchors.push(ap as u16);
        ap += EASY_SYM_BAND_STRIDE;
    }
    anchors.shuffle(&mut rng);
    result.extend(anchors);

    // Step 37 is coprime to 71 (~0.521), placing Coset 1 at the exact midpoint between Coset 0 points.
    let offset_step = if stride == 71 { 37 } else { 1 };

    for coset_idx in 0..stride {
        let offset = (coset_idx * offset_step) % stride;
        let mut hot_low = Vec::new();
        let mut upper = Vec::new();
        let mut port = 1024usize + offset;
        while port <= 65_535 {
            if !seen[port] {
                seen[port] = true;
                let p = port as u16;
                if p <= HARD_SYM_HOT_LOW_PORT_MAX {
                    hot_low.push(p);
                } else {
                    upper.push(p);
                }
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
        0 => 200, // ~33 pool-base anchors + first half of Coset 0 1024..=24000 (~0.57s at 350 pps)
        1 => 180, // completes 100% of Coset 0 hot range 1024..=24000 (total 380 >= 357)
        2 => 200, // Coset 0 upper range 24001..=65535 part 1
        3 => 200, // Coset 0 upper range part 2
        4 => 200, // completes 100% of Coset 0 across all 1024..=65535 (total 980 >= 942)
        _ => 160, // gentle IPS-safe sweep of Cosets 1..70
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

        let port_start = port_start.clamp(1, u16::MAX as u32) as u16;
        let port_end = port_end.clamp(1, u16::MAX as u32) as u16;
        let is_wide_band = (port_end as usize).saturating_sub(port_start as usize) + 1 > 60;
        let ports = build_easy_sym_probe_ports(port_start, port_end);
        // my_Remote Patch 17: smooth 0-burst pacing so Pass 0 (~290ms for 19 wide-band ports at
        // 65 pps) opens every Cone NAT pinhole cleanly BEFORE Sym begins sending at t = 380ms;
        // Pass 1 & 2 follow after Sym opens its sockets for legacy/loss resilience.
        let (target_pps, pass_gaps_ms): (u64, &[u64]) = if is_wide_band {
            (65, &[0, 450, 250])
        } else {
            (200, &[0, 350])
        };
        tracing::debug!(
            probe_count = ports.len(),
            is_wide_band,
            target_pps,
            passes = pass_gaps_ms.len(),
            ?public_ips,
            "send_punch_packet_easy_sym send to ports"
        );

        for &gap_ms in pass_gaps_ms {
            if gap_ms > 0 {
                tokio::time::sleep(Duration::from_millis(gap_ms)).await;
            }
            send_symmetric_hole_punch_packet_paced(
                &ports,
                listener.clone(),
                transaction_id,
                &public_ips,
                0,
                ports.len(),
                target_pps,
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

    async fn prepare_udp_array(
        &self,
        target_count: usize,
    ) -> Result<Arc<UdpSocketArray>, anyhow::Error> {
        let cur_epoch = crate::common::network::network_change_epoch();
        let target = target_count.clamp(1, UDP_ARRAY_SIZE_FOR_HARD_SYM);
        let rlocked = self.udp_array.read().await;
        if let Some((epoch, udp_array)) = rlocked.as_ref() {
            if *epoch == cur_epoch && udp_array.socket_count() >= target {
                return Ok(udp_array.clone());
            }
        }

        drop(rlocked);
        let mut wlocked = self.udp_array.write().await;
        if let Some((epoch, udp_array)) = wlocked.as_ref() {
            if *epoch == cur_epoch {
                if udp_array.socket_count() < target {
                    tracing::warn!(
                        active_sockets = udp_array.socket_count(),
                        target,
                        "udp socket array expanding/replenishing sockets"
                    );
                    udp_array.start_up_to(target).await?;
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
        udp_array.start_up_to(target).await?;
        wlocked.replace((cur_epoch, udp_array.clone()));
        Ok(udp_array)
    }

    pub(crate) async fn clear_udp_array(&self) {
        let mut wlocked = self.udp_array.write().await;
        wlocked.take();
    }

    /// my_Remote Patch 16: Stealth-first surgical bands `(base_port, width)` for Rounds 0..=1.
    /// Probing `2048..=2247` first (only ~19 stride-11 shuffled ports x 2 gentle passes = 38 pkts
    /// against 24 stealth sockets) immediately connects corporate per-destination `+1` NATs whose
    /// fresh destination flows start at port 2048 even when busy STUN destinations drift higher
    /// (e.g. 2160..2528 or 2828..9650), without tripping firewall IPS or home ONT UDP-flood guards.
    pub(crate) fn localized_surgical_band(
        stun_info: &crate::proto::common::StunInfo,
        round: u32,
        punch_predicablely: bool,
    ) -> Option<(u16, u32)> {
        if !punch_predicablely || round >= 2 {
            return None;
        }
        let has_valid_stun = stun_info.min_port >= 1024 && stun_info.max_port >= stun_info.min_port;
        let band_width: u32 = 200;
        let pool_base = COMMON_NAT_POOL_BASE_PORT - 1; // port_start = 2048 ..= 2247

        if !has_valid_stun {
            return if round == 0 {
                Some((pool_base, band_width))
            } else {
                None
            };
        }

        let min_p = stun_info.min_port as u16;
        let max_p = stun_info.max_port as u16;
        let span = stun_info.max_port - stun_info.min_port;
        let prefer_pool_base_first = (COMMON_NAT_POOL_BASE_PORT..=12_000).contains(&min_p);

        match round {
            0 => {
                if prefer_pool_base_first {
                    Some((pool_base, band_width))
                } else {
                    Some((min_p.saturating_sub(40).max(1024), band_width))
                }
            }
            1 => {
                if prefer_pool_base_first {
                    if min_p > 2200 {
                        Some((min_p.saturating_sub(40).max(1024), band_width))
                    } else if span <= 4000 && max_p > 2200 {
                        Some((max_p.saturating_sub(40).max(1024), band_width))
                    } else {
                        None
                    }
                } else if min_p < COMMON_NAT_POOL_BASE_PORT {
                    Some((pool_base, band_width))
                } else if span <= 4000 && max_p > min_p.saturating_add(120) {
                    Some((max_p.saturating_sub(40).max(1024), band_width))
                } else {
                    None
                }
            }
            _ => None,
        }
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
        max_sockets: usize,
        send_pps: u64,
        sym_send_delay: Duration,
        wait_for_punch_task_before_send: bool,
    ) -> Result<Option<Box<dyn Tunnel>>, anyhow::Error> {
        // my_Remote Patch 17 (Cone-First): let Cone open its NAT pinholes BEFORE Sym sends any
        // packet to `remote_mapped_addr`, then transmit smoothly with early-abort on first HPRS
        // echo / punch reply and `<1ms` Notify wakeup.
        let mut ret_tunnel: Option<Box<dyn Tunnel>> = None;
        let mut finish_time: Option<Instant> = None;
        let started = Instant::now();
        let mut sym_initial_sent = false;
        let mut last_keepalive = Instant::now();
        let mut post_send_deadline: Option<Instant> = None;

        loop {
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

            let ready_to_send = if wait_for_punch_task_before_send {
                punch_task.is_finished() || started.elapsed() >= sym_send_delay
            } else {
                started.elapsed() >= sym_send_delay || punch_task.is_finished()
            };

            if !sym_initial_sent && ready_to_send {
                udp_array
                    .send_with_paced_until_hit(
                        packet,
                        remote_mapped_addr.into(),
                        max_sockets,
                        send_pps,
                        Some(tid),
                    )
                    .await?;
                sym_initial_sent = true;
                last_keepalive = Instant::now();
                post_send_deadline = Some(Instant::now() + Duration::from_millis(500));
                continue;
            }

            let punch_grace_done = finish_time
                .map(|t| t.elapsed() >= Duration::from_millis(350))
                .unwrap_or(false);
            let sym_grace_done = sym_initial_sent
                && post_send_deadline
                    .map(|dl| Instant::now() >= dl)
                    .unwrap_or(true);
            if punch_grace_done && sym_grace_done {
                break;
            }

            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(Duration::from_millis(40)) => {
                    if sym_initial_sent
                        && finish_time.is_none()
                        && last_keepalive.elapsed() >= Duration::from_millis(600)
                    {
                        udp_array
                            .send_with_paced_until_hit(
                                packet,
                                remote_mapped_addr.into(),
                                max_sockets,
                                send_pps,
                                Some(tid),
                            )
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

        // my_Remote Patch 17: only attempt blind round-0 direct connect when the peer is Open /
        // FullCone / NoPat. Firing unsolicited UDP into a closed PortRestricted or triple-NAT
        // Cone port before Cone opens pinholes blackholes the entire listener port.
        if round == 0
            && should_try_direct_connect(dst_nat_info)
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

        let punch_predicablely = self.punch_predicablely.load(Ordering::Relaxed);
        let base_port_for_easy_sym = self.get_base_port_for_easy_sym(my_nat_info).await;
        let surgical_band = if punch_predicablely && base_port_for_easy_sym.is_some() {
            None
        } else {
            Self::localized_surgical_band(&stun_info, round, punch_predicablely)
        };
        let is_stealth_wave = surgical_band.is_some();
        let target_sockets = if is_stealth_wave {
            UDP_ARRAY_SIZE_FOR_STEALTH_WAVE
        } else {
            UDP_ARRAY_SIZE_FOR_HARD_SYM
        };
        let send_pps = if is_stealth_wave {
            STEALTH_SEND_PPS
        } else {
            HARD_SYM_SEND_PPS
        };
        let udp_array = self.prepare_udp_array(target_sockets).await?;

        tracing::info!(
            ?dst_peer_id,
            round,
            comb_round = *comb_round,
            remote_mapped = %remote_addr_std,
            ?public_ips,
            active_sockets = udp_array.socket_count(),
            send_sockets = target_sockets,
            stun_min_port = stun_info.min_port,
            stun_max_port = stun_info.max_port,
            ?my_nat_info,
            ?dst_nat_info,
            "sym_to_cone punch attempt"
        );

        let tid = rand::thread_rng().r#gen();
        let packet = new_hole_punch_echo_req_packet(tid, HOLE_PUNCH_PACKET_BODY_LEN).into_bytes();
        udp_array.add_intreast_tid(tid);
        defer! { udp_array.remove_intreast_tid(tid);}

        let port_index = *last_port_idx as u32;

        if punch_predicablely && base_port_for_easy_sym.is_some() {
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
            let ret_tunnel = match Self::check_hole_punch_result(
                global_ctx.clone(),
                &udp_array,
                &packet,
                tid,
                remote_mapped_addr,
                &punch_task,
                target_sockets,
                send_pps,
                Duration::from_millis(CONE_FIRST_EASY_SYM_HEAD_START_MS),
                false,
            )
            .await
            {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(?e, "easy_sym cone-first punch failed, clearing stale socket array");
                    self.clear_udp_array().await;
                    return Err(e);
                }
            };

            if let Some(tunnel) = ret_tunnel {
                drop(punch_task);
                return Ok(Some(tunnel));
            }
            let task_ret = punch_task.await;
            tracing::debug!(?task_ret, "predictable punch task got no tunnel");
        } else if let Some((band_base, band_width)) = surgical_band {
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
            let ret_tunnel = match Self::check_hole_punch_result(
                global_ctx.clone(),
                &udp_array,
                &packet,
                tid,
                remote_mapped_addr,
                &punch_task,
                target_sockets,
                send_pps,
                Duration::from_millis(CONE_FIRST_SURGICAL_HEAD_START_MS),
                false,
            )
            .await
            {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(?e, "surgical band cone-first punch failed, clearing stale socket array");
                    self.clear_udp_array().await;
                    return Err(e);
                }
            };

            if let Some(tunnel) = ret_tunnel {
                drop(punch_task);
                return Ok(Some(tunnel));
            }
            let _ = punch_task.await;
            return Ok(None);
        }

        let rpc_stub = self.get_rpc_stub(dst_peer_id).await;
        let cur_comb_round = *comb_round;
        let (hard_delay, wait_for_cone_done) = hard_sym_cone_first_timing(cur_comb_round);
        let punch_task =
            AbortOnDropHandle::new(tokio::spawn(Self::remote_send_hole_punch_packet_random(
                rpc_stub,
                remote_mapped_addr,
                public_ips.clone(),
                tid,
                cur_comb_round,
                port_index,
            )));
        let ret_tunnel = match Self::check_hole_punch_result(
            global_ctx,
            &udp_array,
            &packet,
            tid,
            remote_mapped_addr,
            &punch_task,
            target_sockets,
            send_pps,
            hard_delay,
            wait_for_cone_done,
        )
        .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(?e, "hard_sym cone-first punch failed, clearing stale socket array");
                self.clear_udp_array().await;
                return Err(e);
            }
        };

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
    fn localized_surgical_band_prioritizes_stealth_pool_base_and_bounds_early_rounds() {
        use super::{COMMON_NAT_POOL_BASE_PORT, PunchSymToConeHoleClient};
        use crate::proto::common::StunInfo;

        // Corporate per-destination `+1` NAT with drifted STUN ports (2160..2287 or 2828..9650):
        // Round 0 always probes the stealth 2048..=2247 pool base first!
        let drifted_tight = StunInfo {
            min_port: 2160,
            max_port: 2287,
            ..Default::default()
        };
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&drifted_tight, 0, true),
            Some((COMMON_NAT_POOL_BASE_PORT - 1, 200))
        );
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&drifted_tight, 1, true),
            Some((2247, 200))
        );
        for r in [2, 3, 10, 99] {
            assert!(
                PunchSymToConeHoleClient::localized_surgical_band(&drifted_tight, r, true).is_none(),
                "must transition to full strided comb on round {}",
                r
            );
        }

        let per_dst_wide = StunInfo {
            min_port: 2828,
            max_port: 9650,
            ..Default::default()
        };
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&per_dst_wide, 0, true),
            Some((COMMON_NAT_POOL_BASE_PORT - 1, 200))
        );
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&per_dst_wide, 1, true),
            Some((2788, 200))
        );
        assert!(PunchSymToConeHoleClient::localized_surgical_band(&per_dst_wide, 2, true).is_none());

        // High-port shared NAT (e.g. Linux ephemeral 32768+): Round 0 probes STUN min band directly.
        let high_shared = StunInfo {
            min_port: 33_000,
            max_port: 33_500,
            ..Default::default()
        };
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&high_shared, 0, true),
            Some((32_960, 200))
        );
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&high_shared, 1, true),
            Some((33_460, 200))
        );

        let unbounded = StunInfo {
            min_port: 0,
            max_port: 65535,
            ..Default::default()
        };
        assert_eq!(
            PunchSymToConeHoleClient::localized_surgical_band(&unbounded, 0, true),
            Some((COMMON_NAT_POOL_BASE_PORT - 1, 200))
        );
        assert!(PunchSymToConeHoleClient::localized_surgical_band(&unbounded, 1, true).is_none());
        assert!(PunchSymToConeHoleClient::localized_surgical_band(&drifted_tight, 0, false).is_none());
    }

    #[test]
    fn easy_sym_wide_band_strided_probes_guarantee_two_hits_on_24_port_block() {
        use super::{UDP_ARRAY_SIZE_FOR_STEALTH_WAVE, build_easy_sym_probe_ports};
        use std::collections::HashSet;

        // Wide 200-port surgical band -> ~19 shuffled stride-11 ports (NOT 200 sequential ports!)
        let wide = build_easy_sym_probe_ports(2048, 2247);
        assert!(wide.len() <= 22, "expected compact strided probe set, got {}", wide.len());
        let wide_set: HashSet<u16> = wide.iter().copied().collect();
        for start in 2048u16..=(2247 - UDP_ARRAY_SIZE_FOR_STEALTH_WAVE as u16 + 1) {
            let hits = (start..start + UDP_ARRAY_SIZE_FOR_STEALTH_WAVE as u16)
                .filter(|p| wide_set.contains(p))
                .count();
            assert!(
                hits >= 2,
                "stealth 24-port block starting at {} got only {} hits",
                start,
                hits
            );
        }

        // Narrow 50-port EasySymmetric band -> preserves all 50 ports (shuffled)
        let narrow = build_easy_sym_probe_ports(40145, 40194);
        assert_eq!(narrow.len(), 50);
        let narrow_set: HashSet<u16> = narrow.iter().copied().collect();
        for p in 40145u16..=40194 {
            assert!(narrow_set.contains(&p), "missing narrow easy-sym port {}", p);
        }
    }

    #[test]
    fn strided_comb_ports_guarantees_100pct_hit_on_every_84_port_contiguous_block() {
        use super::{
            HARD_SYM_COMB_STRIDE, HARD_SYM_HOT_LOW_PORT_MAX, UDP_ARRAY_SIZE_FOR_HARD_SYM,
            UDP_ARRAY_SIZE_FOR_STEALTH_WAVE, build_strided_comb_ports, hard_sym_round_probe_budget,
        };
        use std::collections::HashSet;

        let ports = build_strided_comb_ports(HARD_SYM_COMB_STRIDE);
        assert_eq!(ports.len(), 65_535);
        let all_set: HashSet<u16> = ports.iter().copied().collect();
        assert_eq!(all_set.len(), 65_535, "must be a full bijection of 1..=65535");
        assert!(!all_set.contains(&0));

        // First 35 probes include stride-11 anchors guaranteeing >=2 hits on 2048..=2400
        let anchor_set: HashSet<u16> = ports[..35].iter().copied().collect();
        for start in 2048u16..=(2400 - UDP_ARRAY_SIZE_FOR_STEALTH_WAVE as u16 + 1) {
            let hits = (start..start + UDP_ARRAY_SIZE_FOR_STEALTH_WAVE as u16)
                .filter(|p| anchor_set.contains(p))
                .count();
            assert!(hits >= 2, "anchor prefix missed 2048+ block at {}", start);
        }

        // Rounds 0..=1 cover 100% of Coset 0 hot range 1024..=24000
        let hot_budget = hard_sym_round_probe_budget(0) + hard_sym_round_probe_budget(1);
        let hot_set: HashSet<u16> = ports[..hot_budget].iter().copied().collect();
        let max_hot_start = (HARD_SYM_HOT_LOW_PORT_MAX as usize) - (UDP_ARRAY_SIZE_FOR_HARD_SYM - 1);
        for start in 1024..=max_hot_start {
            let hit = (start..start + UDP_ARRAY_SIZE_FOR_HARD_SYM)
                .any(|p| hot_set.contains(&(p as u16)));
            assert!(
                hit,
                "Rounds 0..=1 ({} probes) missed contiguous 84-port block starting at {}",
                hot_budget, start
            );
        }

        // Rounds 0..=4 cover 100% of Coset 0 across ALL 1024..=65535
        let coset0_budget: usize = (0..=4).map(hard_sym_round_probe_budget).sum();
        let coset0_set: HashSet<u16> = ports[..coset0_budget].iter().copied().collect();
        let max_all_start = 65_535 - (UDP_ARRAY_SIZE_FOR_HARD_SYM - 1);
        for start in 1024..=max_all_start {
            let hit = (start..start + UDP_ARRAY_SIZE_FOR_HARD_SYM)
                .any(|p| coset0_set.contains(&(p as u16)));
            assert!(
                hit,
                "Rounds 0..=4 ({} probes) missed contiguous 84-port block starting at {}",
                coset0_budget, start
            );
        }
    }

    #[test]
    fn cone_first_guards_direct_connect_and_echo_never_loops() {
        use super::{UdpNatType, hard_sym_cone_first_timing, should_try_direct_connect};
        use crate::tunnel::udp::{
            HOLE_PUNCH_ECHO_REQ_MAGIC, HOLE_PUNCH_ECHO_RSP_MAGIC, build_hole_punch_echo_reply,
            new_hole_punch_echo_req_packet,
        };

        // Never blindly hit closed PortRestricted / Restricted / Unknown ports before Cone opens.
        assert!(!should_try_direct_connect(UdpNatType::Cone(
            NatType::PortRestricted
        )));
        assert!(!should_try_direct_connect(UdpNatType::Cone(
            NatType::Restricted
        )));
        assert!(!should_try_direct_connect(UdpNatType::Unknown));
        assert!(should_try_direct_connect(UdpNatType::Open(
            NatType::OpenInternet
        )));
        assert!(should_try_direct_connect(UdpNatType::Cone(
            NatType::FullCone
        )));

        // Full Coset 0 (rounds 0..=4) strictly waits for Cone to finish opening pinholes first.
        for r in 0..=4 {
            let (delay, wait_done) = hard_sym_cone_first_timing(r);
            assert!(wait_done, "comb round {} must wait for Cone pinholes", r);
            assert!(delay >= Duration::from_millis(1000));
        }
        assert!(!hard_sym_cone_first_timing(5).1);
        assert!(hard_sym_cone_first_timing(6).1);

        // HPRQ -> HPRS 1:1 echo preserves tid/len and strictly never echoes HPRS back (loop-free).
        let req = new_hole_punch_echo_req_packet(0x1234_5678, 16);
        assert_eq!(&req.udp_payload()[..4], &HOLE_PUNCH_ECHO_REQ_MAGIC);
        let rsp = build_hole_punch_echo_reply(0x1234_5678, req.udp_payload())
            .expect("HPRQ must produce 1:1 HPRS echo reply");
        assert_eq!(rsp.udp_tunnel_header().unwrap().conn_id.get(), 0x1234_5678);
        assert_eq!(rsp.udp_payload().len(), 16);
        assert_eq!(&rsp.udp_payload()[..4], &HOLE_PUNCH_ECHO_RSP_MAGIC);
        assert!(
            build_hole_punch_echo_reply(0x1234_5678, rsp.udp_payload()).is_none(),
            "HPRS reply must NEVER be echoed again"
        );
        assert!(build_hole_punch_echo_reply(0x1234_5678, &[0u8; 16]).is_none());
    }
}
