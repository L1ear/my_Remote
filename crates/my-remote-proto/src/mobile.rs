use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, SocketAddrV4};

pub const RELAY_PATH: &str = "/v1/mobile";
pub const INVITE_PREFIX: &str = "lucidesk://mobile/v1#";
pub const MAX_INVITE_BYTES: usize = 768;
pub const MAX_PHONES: usize = 16;
pub const CREDENTIAL_LEN: usize = 64;

// The QR and saved entry both pin the desktop before sending any credentials.
#[derive(Clone, Serialize, Deserialize)]
pub struct Desktop {
    pub name: String,
    pub fingerprint: String,
    pub direct: Option<SocketAddrV4>,
    pub relay: Option<Relay>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Relay {
    pub endpoint: String,
    pub route: String,
}

#[derive(Serialize, Deserialize)]
pub struct Invite {
    pub desktop: Desktop,
    pub code: String,
}

#[derive(Serialize, Deserialize)]
pub struct SavedDesktop {
    pub desktop: Desktop,
    pub credential: String,
}

// Exchanged inside the pinned QUIC connection, before the desktop protocol.
#[derive(Serialize, Deserialize)]
pub enum Auth {
    Pair {
        code: String,
        phone: String,
        credential: String,
    },
    Reconnect {
        credential: String,
    },
}

#[derive(Serialize, Deserialize)]
pub enum Decision {
    WaitingForApproval,
    Accepted,
    Rejected(String),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayHello {
    Register {
        secret: String,
        permits: Vec<String>,
    },
    Join {
        route: String,
        proof: String,
    },
    Authorize {
        permits: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelaySignal {
    Registered,
    Probe { server_port: u16, cookie: String },
    Ready { peer: Option<SocketAddr> },
    Error { message: String },
}
