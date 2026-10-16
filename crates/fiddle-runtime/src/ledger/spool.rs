use super::client::{Appended, LedgerClient, LedgerClientError};
use super::record::{LedgerRecordError, Name, WriteBatch, MAX_BODY_BYTES};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SPOOL_ENV: &str = "FACTORY_LEDGER_SPOOL";
pub const MAX_SPOOL_BYTES: u64 = 64 << 20;
pub const LOCK_PATIENCE: Duration = Duration::from_secs(30);

const LOCK_POLL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spool {
    path: PathBuf,
    limit: u64,
}

#[derive(Debug)]
pub enum Delivery {
    Delivered(Appended),
    Spooled { cause: LedgerClientError },
}

#[derive(Debug, Default)]
pub struct Flushed {
    pub batches: usize,
    pub accepted: u64,
    pub duplicates: u64,
    pub remaining: usize,
    pub stopped: Option<LedgerClientError>,
}

#[derive(Debug)]
pub struct Refusal {
    pub line: usize,
    pub records: usize,
    pub error: LedgerClientError,
}

#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("no spool location: the ledger configuration names none, {SPOOL_ENV} is unset, and there is no home directory")]
    NoLocation,

    #[error("the batch cannot be encoded, so it was neither sent nor spooled: {0}")]
    Record(#[from] LedgerRecordError),

    #[error("the ledger refused the batch, so it was not spooled: {0}")]
    Ledger(#[source] LedgerClientError),

    #[error("could not {action} the spool {}: {source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("the spool {} stayed locked for {}s; another writer holds it", path.display(), waited.as_secs())]
    Busy { path: PathBuf, waited: Duration },

    #[error("the spool {} holds {held} bytes, and a batch line of {adding} bytes passes its limit of {limit}", path.display())]
    Exhausted {
        path: PathBuf,
        held: u64,
        adding: u64,
        limit: u64,
    },

    #[error(
        "the ledger could not take the batch ({cause}), and the spool could not keep it: {spool}"
    )]
    NotKept {
        cause: LedgerClientError,
        spool: Box<SpoolError>,
    },

    #[error("line {line} of the spool {} is not a batch; nothing was sent: {reason}", path.display())]
    Corrupt {
        path: PathBuf,
        line: usize,
        reason: String,
    },

    #[error("the ledger refused {} spooled batches, and they stay in {}: {}", refusals.len(), path.display(), listed(refusals))]
    Refused {
        path: PathBuf,
        flushed: Box<Flushed>,
        refusals: Vec<Refusal>,
    },
}

fn credential(refusal: &Refusal) -> bool {
    matches!(
        refusal.error,
        LedgerClientError::Unauthorized(_)
            | LedgerClientError::Forbidden(_)
            | LedgerClientError::PersonToken { .. }
            | LedgerClientError::UnknownTokenKind { .. }
            | LedgerClientError::FactorySubject(_)
    )
}

fn listed(refusals: &[Refusal]) -> String {
    refusals
        .iter()
        .map(|refusal| {
            format!(
                "line {} ({} records): {}",
                refusal.line, refusal.records, refusal.error
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

struct Line<'a> {
    number: usize,
    bytes: &'a [u8],
    records: usize,
}

impl Spool {
    pub fn new(path: impl Into<PathBuf>) -> Spool {
        Spool::with_limit(path, MAX_SPOOL_BYTES)
    }

    pub fn with_limit(path: impl Into<PathBuf>, limit: u64) -> Spool {
        Spool {
            path: path.into(),
            limit,
        }
    }

    pub fn locate(configured: Option<&Path>, factory: &Name) -> Result<Spool, SpoolError> {
        if let Some(path) = configured {
            return Ok(Spool::new(path));
        }
        if let Some(path) = std::env::var_os(SPOOL_ENV).filter(|path| !path.is_empty()) {
            return Ok(Spool::new(PathBuf::from(path)));
        }
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .ok_or(SpoolError::NoLocation)?;
        Ok(Spool::new(
            PathBuf::from(home)
                .join(".factory")
                .join("spool")
                .join(format!("{}.ndjson", factory.as_str())),
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn write(
        &self,
        client: &LedgerClient,
        batch: &WriteBatch,
    ) -> Result<Delivery, SpoolError> {
        let body = batch.encode()?;
        match client
            .append_encoded(body.clone(), batch.records().len())
            .await
        {
            Ok(appended) => Ok(Delivery::Delivered(appended)),
            Err(cause) if cause.retryable() => match self.keep(&body).await {
                Ok(()) => Ok(Delivery::Spooled { cause }),
                Err(spool) => Err(SpoolError::NotKept {
                    cause,
                    spool: Box::new(spool),
                }),
            },
            Err(refused) => Err(SpoolError::Ledger(refused)),
        }
    }

    pub async fn hold(
        &self,
        batch: &WriteBatch,
        cause: LedgerClientError,
    ) -> Result<Delivery, SpoolError> {
        let body = batch.encode()?;
        match self.keep(&body).await {
            Ok(()) => Ok(Delivery::Spooled { cause }),
            Err(spool) => Err(SpoolError::NotKept {
                cause,
                spool: Box::new(spool),
            }),
        }
    }

    pub async fn flush(&self, client: &LedgerClient) -> Result<Flushed, SpoolError> {
        let mut file = match OpenOptions::new().read(true).write(true).open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Flushed::default())
            }
            Err(error) => return Err(self.io("open", error)),
        };
        self.lock(&file).await?;
        let mut held = Vec::new();
        file.read_to_end(&mut held)
            .map_err(|error| self.io("read", error))?;
        let lines = self.lines(&held)?;
        let mut flushed = Flushed::default();
        let mut refusals = Vec::new();
        let mut kept: Vec<&[u8]> = Vec::new();
        for line in lines {
            if flushed.stopped.is_some() || refusals.iter().any(credential) {
                kept.push(line.bytes);
                flushed.remaining += 1;
                continue;
            }
            match client
                .append_encoded(line.bytes.to_vec(), line.records)
                .await
            {
                Ok(appended) => {
                    flushed.batches += 1;
                    flushed.accepted += appended.accepted;
                    flushed.duplicates += appended.duplicates;
                }
                Err(error) => {
                    kept.push(line.bytes);
                    flushed.remaining += 1;
                    match error.retryable() {
                        true => flushed.stopped = Some(error),
                        false => refusals.push(Refusal {
                            line: line.number,
                            records: line.records,
                            error,
                        }),
                    }
                }
            }
        }
        if flushed.batches > 0 {
            self.rewrite(&mut file, &kept)?;
        }
        match refusals.is_empty() {
            true => Ok(flushed),
            false => Err(SpoolError::Refused {
                path: self.path.clone(),
                flushed: Box::new(flushed),
                refusals,
            }),
        }
    }

    async fn keep(&self, body: &[u8]) -> Result<(), SpoolError> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| self.io("create the directory of", error))?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&self.path)
            .map_err(|error| self.io("open", error))?;
        self.lock(&file).await?;
        let held = file
            .metadata()
            .map_err(|error| self.io("measure", error))?
            .len();
        let mut line = Vec::with_capacity(body.len() + 2);
        if held > 0 && !self.ends_in_newline(&mut file)? {
            line.push(b'\n');
        }
        line.extend_from_slice(body);
        line.push(b'\n');
        let adding = line.len() as u64;
        if held.saturating_add(adding) > self.limit {
            return Err(SpoolError::Exhausted {
                path: self.path.clone(),
                held,
                adding,
                limit: self.limit,
            });
        }
        file.write_all(&line)
            .map_err(|error| self.io("append to", error))?;
        file.sync_all().map_err(|error| self.io("sync", error))
    }

    fn ends_in_newline(&self, file: &mut File) -> Result<bool, SpoolError> {
        let mut last = [0u8; 1];
        file.seek(SeekFrom::End(-1))
            .and_then(|_| file.read_exact(&mut last))
            .map_err(|error| self.io("read the end of", error))?;
        Ok(last[0] == b'\n')
    }

    async fn lock(&self, file: &File) -> Result<(), SpoolError> {
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(()),
                Err(TryLockError::WouldBlock) if started.elapsed() < LOCK_PATIENCE => {
                    tokio::time::sleep(LOCK_POLL).await
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(SpoolError::Busy {
                        path: self.path.clone(),
                        waited: started.elapsed(),
                    })
                }
                Err(TryLockError::Error(error)) => return Err(self.io("lock", error)),
            }
        }
    }

    fn lines<'a>(&self, held: &'a [u8]) -> Result<Vec<Line<'a>>, SpoolError> {
        let complete = match held.iter().rposition(|byte| *byte == b'\n') {
            Some(end) => end + 1,
            None => 0,
        };
        if complete < held.len() {
            let line = held[..complete]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count()
                + 1;
            return Err(self.corrupt(line, "the last line has no newline, so its write was cut"));
        }
        let mut lines = Vec::new();
        for (index, bytes) in held[..complete].split(|byte| *byte == b'\n').enumerate() {
            let number = index + 1;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > MAX_BODY_BYTES {
                return Err(self.corrupt(
                    number,
                    &format!(
                        "it holds {} bytes, over the {MAX_BODY_BYTES}-byte batch limit",
                        bytes.len()
                    ),
                ));
            }
            let batch: WriteBatch = serde_json::from_slice(bytes)
                .map_err(|error| self.corrupt(number, &error.to_string()))?;
            lines.push(Line {
                number,
                bytes,
                records: batch.records().len(),
            });
        }
        Ok(lines)
    }

    fn rewrite(&self, file: &mut File, kept: &[&[u8]]) -> Result<(), SpoolError> {
        let mut held = Vec::new();
        for line in kept {
            held.extend_from_slice(line);
            held.push(b'\n');
        }
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.write_all(&held))
            .map_err(|error| self.io("rewrite", error))?;
        file.sync_all().map_err(|error| self.io("sync", error))?;
        file.set_len(held.len() as u64)
            .map_err(|error| self.io("truncate", error))?;
        file.sync_all().map_err(|error| self.io("sync", error))
    }

    fn io(&self, action: &'static str, source: std::io::Error) -> SpoolError {
        SpoolError::Io {
            action,
            path: self.path.clone(),
            source,
        }
    }

    fn corrupt(&self, line: usize, reason: &str) -> SpoolError {
        SpoolError::Corrupt {
            path: self.path.clone(),
            line,
            reason: reason.to_string(),
        }
    }
}
