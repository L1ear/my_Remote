//! Signaling messages for a single-use, locally approved desktop session.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const CODE_LIFETIME_SECONDS: u64 = 300;
pub const MAX_DATAGRAM_SIZE: usize = 2048;
pub const MAX_MESSAGE_SIZE: usize = 4096;
pub const MAX_P2P_CANDIDATES: usize = 16;
pub const PUNCH_NONCE_HEX_LEN: usize = 32;
pub const ASSISTANCE_PATH: &str = "/v1/assistance";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientSignal {
    Share,
    Join {
        code: String,
        name: String,
    },
    Allow {
        fingerprint: String,
        token: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<SocketAddr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        punch_nonce: Option<String>,
    },
    Candidates {
        candidates: Vec<SocketAddr>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerSignal {
    Invitation {
        code: String,
    },
    Request {
        name: String,
    },
    Ready,
    Approved {
        fingerprint: String,
        token: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<SocketAddr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        punch_nonce: Option<String>,
    },
    PeerCandidates {
        candidates: Vec<SocketAddr>,
    },
    Error {
        message: String,
    },
}

pub fn valid_code(code: &str) -> bool {
    code.len() == 8 && code.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn valid_candidate_addr(addr: SocketAddr, allow_loopback: bool) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(v4) => {
            if v4.is_unspecified()
                || v4.is_multicast()
                || v4 == Ipv4Addr::BROADCAST
                || v4.is_link_local()
            {
                return false;
            }
            if v4.is_loopback() && !allow_loopback {
                return false;
            }
            // Reject Clash Fake-IP range 198.18.0.0/15
            let o = v4.octets();
            if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if v6.is_loopback() && !allow_loopback {
                return false;
            }
            true
        }
    }
}

pub fn sanitize_candidates(candidates: Vec<SocketAddr>, allow_loopback: bool) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(candidates.len().min(MAX_P2P_CANDIDATES));
    for addr in candidates {
        if valid_candidate_addr(addr, allow_loopback) && !out.contains(&addr) {
            out.push(addr);
            if out.len() >= MAX_P2P_CANDIDATES {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_candidates_filters_invalid_and_deduplicates() {
        let input = vec![
            "0.0.0.0:1234".parse().unwrap(),
            "127.0.0.1:1234".parse().unwrap(),
            "198.18.0.5:1234".parse().unwrap(),
            "192.168.1.20:0".parse().unwrap(),
            "192.168.1.20:50000".parse().unwrap(),
            "192.168.1.20:50000".parse().unwrap(),
            "203.0.113.9:41000".parse().unwrap(),
        ];
        assert_eq!(
            sanitize_candidates(input.clone(), false),
            vec![
                "192.168.1.20:50000".parse::<SocketAddr>().unwrap(),
                "203.0.113.9:41000".parse::<SocketAddr>().unwrap(),
            ]
        );
        assert_eq!(sanitize_candidates(input, true).len(), 3);
    }
}
