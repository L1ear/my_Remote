//! 无服务器引导节点池（Bootstrap Pool）并发测速与坏节点熔断
//!
//! 兼容 EasyTier 社区公共节点与用户自建私有节点：
//! 启动前通过 DoH 解析真实 IP + 物理网卡直连握手测速，自动剔除拒连/超时节点。

use crate::doh::resolve_ipv4_doh;
use crate::nic_filter::NicInfo;
use crate::stun_probe::create_physical_tcp_socket;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapNodeStatus {
    pub original_uri: String,
    pub resolved_uri: Option<String>,
    pub reachable: bool,
    pub rtt_ms: Option<f64>,
    pub error: Option<String>,
}

/// 并发探测候选 EasyTier 引导节点，返回按延迟排序后的状态报告
pub async fn probe_bootstrap_pool(
    nic: &NicInfo,
    uris: &[String],
) -> Vec<BootstrapNodeStatus> {
    let mut handles = Vec::with_capacity(uris.len());
    for uri in uris {
        let nic_c = nic.clone();
        let uri_c = uri.clone();
        handles.push(tokio::spawn(async move {
            probe_single_node(&nic_c, &uri_c).await
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(status) = h.await {
            results.push(status);
        }
    }

    results.sort_by(|a, b| match (a.reachable, b.reachable) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (true, true) => a
            .rtt_ms
            .unwrap_or(f64::MAX)
            .partial_cmp(&b.rtt_ms.unwrap_or(f64::MAX))
            .unwrap_or(std::cmp::Ordering::Equal),
        (false, false) => std::cmp::Ordering::Equal,
    });
    results
}

async fn probe_single_node(nic: &NicInfo, raw_uri: &str) -> BootstrapNodeStatus {
    let parsed = match Url::parse(raw_uri) {
        Ok(u) => u,
        Err(e) => {
            return BootstrapNodeStatus {
                original_uri: raw_uri.to_string(),
                resolved_uri: None,
                reachable: false,
                rtt_ms: None,
                error: Some(format!("URI 解析失败: {}", e)),
            };
        }
    };

    let scheme = parsed.scheme().to_string();
    let Some(host) = parsed.host_str().map(|s| s.to_string()) else {
        return BootstrapNodeStatus {
            original_uri: raw_uri.to_string(),
            resolved_uri: None,
            reachable: false,
            rtt_ms: None,
            error: Some("URI 缺少主机名".to_string()),
        };
    };
    let port = parsed.port().unwrap_or(11010);

    let ips = match resolve_ipv4_doh(&host).await {
        Ok(list) => list,
        Err(e) => {
            return BootstrapNodeStatus {
                original_uri: raw_uri.to_string(),
                resolved_uri: None,
                reachable: false,
                rtt_ms: None,
                error: Some(format!("DoH 解析失败: {}", e)),
            };
        }
    };

    let target_ip = ips[0];
    let resolved_uri = format!("{}://{}:{}", scheme, target_ip, port);
    let target_addr = SocketAddrV4::new(target_ip, port);
    let nic_clone = nic.clone();

    // 在物理网卡上做一次带超时的真实 TCP 握手探测
    let probe_res: Result<f64> = tokio::task::spawn_blocking(move || {
        let sock = create_physical_tcp_socket(&nic_clone)?;
        let start = Instant::now();
        sock.connect_timeout(&SocketAddr::V4(target_addr).into(), Duration::from_millis(2500))
            .map_err(|e| anyhow!("{}", e))?;
        Ok(start.elapsed().as_secs_f64() * 1000.0)
    })
    .await
    .unwrap_or_else(|e| Err(anyhow!("探测线程异常: {}", e)));

    match probe_res {
        Ok(rtt_ms) => BootstrapNodeStatus {
            original_uri: raw_uri.to_string(),
            resolved_uri: Some(resolved_uri),
            reachable: true,
            rtt_ms: Some((rtt_ms * 10.0).round() / 10.0),
            error: None,
        },
        Err(e) => BootstrapNodeStatus {
            original_uri: raw_uri.to_string(),
            resolved_uri: Some(resolved_uri),
            reachable: false,
            rtt_ms: None,
            error: Some(e.to_string()),
        },
    }
}
