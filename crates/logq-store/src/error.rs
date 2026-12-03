use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{}: corrupt data at offset {offset}: {reason}", path.display())]
    Corrupt {
        path: PathBuf,
        offset: u64,
        reason: &'static str,
    },
    #[error("data directory {} is in use by another process", path.display())]
    Locked { path: PathBuf },
}

impl StoreError {
    pub fn io(path: &Path, source: io::Error) -> Self {
        StoreError::Io {
            path: path.to_owned(),
            source,
        }
    }

    pub fn corrupt(path: &Path, offset: u64, reason: &'static str) -> Self {
        StoreError::Corrupt {
            path: path.to_owned(),
            offset,
            reason,
        }
    }
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;
