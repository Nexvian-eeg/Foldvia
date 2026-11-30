//! File operations run only inside an approved, independently encrypted stream.
use crate::signaling::Secret;
use serde::{Deserialize, Serialize};

pub const PAGE_ENTRIES: usize = 8;
pub const DATA_TAG: u8 = 1;
pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, crate::ProtocolError> {
    let mut bytes = vec![0];
    serde_json::to_writer(&mut bytes, value).map_err(|_| crate::ProtocolError::Malformed)?;
    if bytes.len() > crate::MAX_CONTROL_BYTES {
        return Err(crate::ProtocolError::Length);
    }
    Ok(bytes)
}
pub fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, crate::ProtocolError> {
    if bytes.first() != Some(&0) || bytes.len() > crate::MAX_CONTROL_BYTES {
        return Err(crate::ProtocolError::Malformed);
    }
    serde_json::from_slice(&bytes[1..]).map_err(|_| crate::ProtocolError::Malformed)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub name: String,
    pub directory: bool,
    pub bytes: u64,
    pub modified_unix: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum FileCommand {
    Roots,
    Desktop,
    List {
        path: String,
        cursor: Option<Secret>,
    },
    CreateDirectory {
        path: String,
        name: String,
    },
    Rename {
        path: String,
        name: String,
    },
    Delete {
        path: String,
        recursive: bool,
    },
    Upload {
        path: String,
        bytes: u64,
    },
    Commit {
        sha256: [u8; 32],
    },
    Download {
        path: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum FileReply {
    Ok,
    Error {
        message: String,
    },
    Roots {
        paths: Vec<String>,
    },
    Desktop {
        path: String,
    },
    Directory {
        path: String,
        entries: Vec<FileEntry>,
        cursor: Option<Secret>,
    },
    Ready {
        bytes: u64,
    },
    Complete {
        bytes: u64,
        sha256: [u8; 32],
    },
}
