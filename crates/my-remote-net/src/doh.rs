//! 直连 DoH (DNS-over-HTTPS) 解析器：彻底免疫代理软件 Fake-IP (198.18.0.0/15) 劫持

use crate::nic_filter::is_fake_ip_v4;
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

const DOH_ENDPOINTS: &[&str] = &[
    "https://223.5.5.5/resolve",     // AliDNS JSON DoH
    "https://1.12.12.12/resolve",    // DNSPod JSON DoH
];

#[derive(Debug, Deserialize)]
struct DohResponse {
    #[serde(rename = "Answer")]
    answer: Option<Vec<DohAnswer>>,
}

#[derive(Debug, Deserialize)]
struct DohAnswer {
    #[serde(rename = "type")]
    record_type: u16,
    data: String,
}

/// 通过直连 DoH 解析真实 IPv4 地址，严格拒绝 198.18.0.0/15 Fake-IP
pub async fn resolve_ipv4_doh(host: &str) -> Result<Vec<Ipv4Addr>> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        if is_fake_ip_v4(ip) {
            return Err(anyhow!("目标地址 {} 属于代理 Fake-IP 网段", ip));
        }
        return Ok(vec![ip]);
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .no_proxy() // 忽略系统代理，直连公共 DoH IP
        .build()
        .context("创建 DoH HTTP 客户端失败")?;

    let mut last_err = None;
    for endpoint in DOH_ENDPOINTS {
        let url = format!("{}?name={}&type=A", endpoint, host);
        match client.get(&url).header("Accept", "application/dns-json").send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(body) = resp.json::<DohResponse>().await {
                    let ips: Vec<Ipv4Addr> = body
                        .answer
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|a| a.record_type == 1)
                        .filter_map(|a| a.data.parse::<Ipv4Addr>().ok())
                        .filter(|ip| !is_fake_ip_v4(*ip))
                        .collect();
                    if !ips.is_empty() {
                        return Ok(ips);
                    }
                }
            }
            Ok(resp) => {
                last_err = Some(anyhow!("DoH {} 返回状态码 {}", endpoint, resp.status()));
            }
            Err(e) => {
                last_err = Some(anyhow!("DoH {} 请求失败: {}", endpoint, e));
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow!("无法通过 DoH 解析域名 {}", host)))
}

/// 对比系统 DNS 与 DoH 解析结果，用于自动检测是否存在 Clash/代理 Fake-IP 劫持
pub async fn check_fake_ip_hijack(host: &str) -> (Option<Ipv4Addr>, Option<Ipv4Addr>, bool) {
    let sys_ip = tokio::net::lookup_host((host, 80))
        .await
        .ok()
        .and_then(|mut iter| {
            iter.find_map(|addr| match addr.ip() {
                IpAddr::V4(v4) => Some(v4),
                _ => None,
            })
        });

    let doh_ip = resolve_ipv4_doh(host)
        .await
        .ok()
        .and_then(|ips| ips.into_iter().next());

    let hijacked = sys_ip.map(is_fake_ip_v4).unwrap_or(false);
    (sys_ip, doh_ip, hijacked)
}
