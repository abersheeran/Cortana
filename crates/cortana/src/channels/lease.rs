use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use serde::{Deserialize, Serialize};

use super::{Host, now};

/// Owner information for display. Only flock determines whether a lease is held.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Holder {
    /// Process ID reported by the owner of the lease.
    pub pid: u32,
    /// Desktop, standalone command, or legacy process.
    pub host: Host,
    /// Lease acquisition time in Unix milliseconds, when known.
    pub started_at: Option<u64>,
}

impl Holder {
    /// Describe an older process found by the process check.
    pub(super) fn legacy(pid: u32) -> Self {
        Self {
            pid,
            host: Host::Legacy,
            started_at: None,
        }
    }

    fn current(host: Host) -> Self {
        Self {
            pid: std::process::id(),
            host,
            started_at: Some(now()),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    holder: Holder,
    version: String,
}

/// Outcome of attempting an exclusive, nonblocking channel lease.
pub(super) enum Lease {
    /// The open file owns the lease until dropped.
    Acquired { file: File, holder: Holder },
    /// A different file handle holds the lease. Its record may be unavailable.
    Busy(Option<Holder>),
}

impl Lease {
    /// Try to acquire the slot for this data directory and publish who holds it.
    pub(super) fn acquire(dir: &Path, name: &str, host: Host) -> io::Result<Self> {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        fs::create_dir_all(dir)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join(format!("{name}.lock")))?;
        match file.try_lock() {
            Ok(()) => {
                let holder = Holder::current(host);
                let record = Record {
                    holder,
                    version: env!("CARGO_PKG_VERSION").into(),
                };
                let bytes = serde_json::to_vec(&record)?;
                file.set_len(0)?;
                file.write_all(&bytes)?;
                Ok(Self::Acquired { file, holder })
            }
            Err(TryLockError::WouldBlock) => {
                let mut bytes = Vec::new();
                let holder = file.take(1024).read_to_end(&mut bytes).ok().and_then(|_| {
                    serde_json::from_slice::<Record>(&bytes)
                        .ok()
                        .map(|record| record.holder)
                });
                Ok(Self::Busy(holder))
            }
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}
