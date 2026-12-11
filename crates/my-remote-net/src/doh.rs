//! 直连 DoH (DNS-over-HTTPS) 解析器：彻底免疫代理软件 Fake-IP (198.18.0.0/15) 劫持。
//!
//! 特性：
//! - 全局复用 `reqwest::Client`（HTTP/2 连接池与 TLS 会话复用，避免每次解析重建 TLS 客户端）；
//! - 国内/海外双栈公共 IP DoH 节点兜底（AliDNS / DNSPod / Cloudflare / Google）；
//! - 支持按物理出口网卡本地 IPv4 绑定发送 DoH 请求，避免系统代理 TUN 劫持解析路径。

use crate::nic_filter::{is_fake_ip_v4, select_best_physical_nic};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const DOH_ENDPOINTS: &[&str] = &[
    "https://223.5.5.5/resolve",   // AliDNS JSON DoH
    "https://1.12.12.12/resolve",  // DNSPod JSON DoH
    "https://1.1.1.1/dns-query",   // Cloudflare JSON DoH (global fallback)
    "https://8.8.8.8/resolve",     // Google JSON DoH (global fallback)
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

static SHARED_DOH_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static BOUND_DOH_CLIENT: OnceLock<Mutex<Option<(Ipv4Addr, reqwest::Client)>>> = OnceLock::new();

fn build_doh_client(local_ipv4: Option<Ipv4Addr>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .pool_idle_timeout(Duration::from_secs(60))
        .no_proxy(); // 忽略系统代理，直连公共 DoH IP
    if let Some(ip) = local_ipv4 {
        builder = builder.local_address(IpAddr::V4(ip));
    }
    builder.build().context("创建 DoH HTTP 客户端失败")
}

fn shared_doh_client() -> Result<reqwest::Client> {
    if let Some(client) = SHARED_DOH_CLIENT.get() {
        return Ok(client.clone());
    }
    let client = build_doh_client(None)?;
    Ok(SHARED_DOH_CLIENT.get_or_init(|| client).clone())
}

fn physical_or_shared_doh_client() -> Result<reqwest::Client> {
    if let Ok(nic) = select_best_physical_nic() {
        let cache = BOUND_DOH_CLIENT.get_or_init(|| Mutex::new(None));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_ip, client)) = guard.as_ref() {
            if *cached_ip == nic.ipv4 {
                return Ok(client.clone());
            }
        }
        if let Ok(client) = build_doh_client(Some(nic.ipv4)) {
            *guard = Some((nic.ipv4, client.clone()));
            return Ok(client);
        }
    }
    shared_doh_client()
}

/// 当 OS 网络切换事件发生时，主动清理绑定旧物理 IP 的缓存 DoH 客户端。
pub fn invalidate_cached_clients() {
    if let Some(cache) = BOUND_DOH_CLIENT.get() {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

fn extract_clean_ipv4s(body: DohResponse) -> Vec<Ipv4Addr> {
    body.answer
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.record_type == 1)
        .filter_map(|a| a.data.parse::<Ipv4Addr>().ok())
        .filter(|ip| !is_fake_ip_v4(*ip))
        .collect()
}

/// 通过直连 DoH 解析真实 IPv4 地址，严格拒绝 198.18.0.0/15 Fake-IP
pub async fn resolve_ipv4_doh(host: &str) -> Result<Vec<Ipv4Addr>> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        if is_fake_ip_v4(ip) {
            return Err(anyhow!("目标地址 {} 属于代理 Fake-IP 网段", ip));
        }
        return Ok(vec![ip]);
    }

    let client = physical_or_shared_doh_client()?;
    let fallback_client = shared_doh_client()?;

    let mut last_err = None;
    for endpoint in DOH_ENDPOINTS {
        let url = format!("{}?name={}&type=A", endpoint, host);
        let resp = match client
            .get(&url)
            .header("Accept", "application/dns-json")
            .send()
            .await
        {
            Ok(r) => Ok(r),
            Err(e) => {
                // 若物理网卡绑定发送失败（例如路由表切换瞬间），立即用通用直连客户端重试一次
                fallback_client
                    .get(&url)
                    .header("Accept", "application/dns-json")
                    .send()
                    .await
                    .map_err(|_| e)
            }
        };

        match resp {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(body) = resp.json::<DohResponse>().await {
                    let ips = extract_clean_ipv4s(body);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doh_response_filters_fake_ip_and_non_a_records() {
        let json = r#"{
            "Answer": [
                {"type": 5, "data": "alias.example.com."},
                {"type": 1, "data": "198.18.0.42"},
                {"type": 1, "data": "150.158.142.253"},
                {"type": 28, "data": "2400:3200::1"}
            ]
        }"#;
        let parsed: DohResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            extract_clean_ipv4s(parsed),
            vec![Ipv4Addr::new(150, 158, 142, 253)]
        );
    }

    #[tokio::test]
    async fn literal_ipv4_fast_path_accepts_public_and_rejects_fake_ip() {
        assert_eq!(
            resolve_ipv4_doh("223.5.5.5").await.unwrap(),
            vec![Ipv4Addr::new(223, 5, 5, 5)]
        );
        assert!(resolve_ipv4_doh("198.18.12.34").await.is_err());
    }
}
