//! Signaling messages for a single-use, locally approved desktop session.

use serde::{Deserialize, Serialize};

pub const CODE_LIFETIME_SECONDS: u64 = 300;
pub const MAX_DATAGRAM_SIZE: usize = 2048;
pub const MAX_MESSAGE_SIZE: usize = 4096;
pub const ASSISTANCE_PATH: &str = "/v1/assistance";

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientSignal {
    Share,
    Join { code: String, name: String },
    Allow { fingerprint: String, token: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerSignal {
    Invitation { code: String },
    Request { name: String },
    Ready,
    Approved { fingerprint: String, token: String },
    Error { message: String },
}

pub fn valid_code(code: &str) -> bool {
    code.len() == 8 && code.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}
