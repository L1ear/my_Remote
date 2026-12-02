use serde::{Deserialize, Serialize};

/// Selector on the bidirectional request stream, where display IDs start at 2.
pub const STREAM_SELECTOR: u32 = 0;
pub const REQUEST_MAX_BYTES: usize = 16 * 1024;
pub const REPLY_MAX_BYTES: usize = 512 * 1024;
pub const CHUNK_BYTES: usize = 128 * 1024;
pub const PAGE_SIZE: usize = 200;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    List {
        path: Option<String>,
        after: Option<EntryKey>,
    },
    CreateDirectory {
        directory: String,
        name: String,
    },
    Upload {
        directory: String,
        name: String,
        size: u64,
    },
    Download {
        directory: String,
        name: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Directory(Directory),
    Ready,
    Download { size: u64 },
    Saved,
}

pub type Response = Result<Reply, String>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Directory {
    pub path: String,
    pub parent: Option<String>,
    pub roots: Vec<String>,
    pub entries: Vec<Entry>,
    pub next: Option<EntryKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EntryKey {
    pub is_file: bool,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub key: EntryKey,
    pub size: u64,
    pub modified_ms: Option<u64>,
}
