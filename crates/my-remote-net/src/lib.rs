pub mod assistance;
pub mod bootstrap_pool;
pub mod doh;
pub mod mesh;
pub mod mobile;
pub mod net_watch;
pub mod nic_filter;
pub mod quic_transport;
pub mod stun_probe;

use anyhow::Result;
use bootstrap_pool::{probe_bootstrap_pool, BootstrapNodeStatus};
use doh::check_fake_ip_hijack;
use nic_filter::{enumerate_nics, select_best_physical_nic, NicInfo};
use serde::{Deserialize, Serialize};
use stun_probe::{probe_physical_nat, StunProbeReport, DEFAULT_STUN_HOSTS};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkDoctorReport {
    pub all_nics: Vec<NicInfo>,
    pub selected_physical_nic: Option<NicInfo>,
    pub dns_hijack_warnings: Vec<String>,
    pub stun_report: Option<StunProbeReport>,
    pub bootstrap_nodes: Vec<BootstrapNodeStatus>,
}

/// 一键全链路网络诊断（物理网卡筛选 + Fake-IP 检测 + 物理出口真实 NAT 探测 + 引导节点池测速）
pub async fn run_network_doctor(bootstrap_uris: &[String]) -> Result<NetworkDoctorReport> {
    let all_nics = enumerate_nics()?;
    let selected_physical_nic = select_best_physical_nic().ok();

    let mut dns_hijack_warnings = Vec::new();
    for (stun_host, _) in DEFAULT_STUN_HOSTS {
        let (sys_ip, doh_ip, hijacked) = check_fake_ip_hijack(stun_host).await;
        if hijacked {
            dns_hijack_warnings.push(format!(
                "检测到代理 Fake-IP 劫持: {} 系统解析为 {:?}，真实 DoH 解析为 {:?}",
                stun_host, sys_ip, doh_ip
            ));
        }
    }

    let (stun_report, bootstrap_nodes) = if let Some(ref nic) = selected_physical_nic {
        let stun_res = probe_physical_nat(nic).await.ok();
        let pool_res = probe_bootstrap_pool(nic, bootstrap_uris).await;
        (stun_res, pool_res)
    } else {
        (None, Vec::new())
    };

    Ok(NetworkDoctorReport {
        all_nics,
        selected_physical_nic,
        dns_hijack_warnings,
        stun_report,
        bootstrap_nodes,
    })
}
