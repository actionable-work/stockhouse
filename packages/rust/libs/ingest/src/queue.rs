use crate::fsutil;
use crate::record::{DoneRecord, Record};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use stockhouse_proto::{StorePath, UploadId};

/// The current queue format marker.
pub const FORMAT: &str = "stockhouse-queue-v1\n";
pub(crate) const OVERFLOW_CAP: u64 = 1024 * 1024;
/// How long an upload record counts unless configured: one day.
pub const DEFAULT_UPLOADED_TTL_SECS: u64 = 24 * 60 * 60;
/// File holding the configured lifetime, read by every producer.
const TTL_FILE: &str = "UPLOADED_TTL";
const DIRS: [&str; 5] = ["pending", "failed", "done", "tmp", "uploads"];

/// A queue could not be used.
#[derive(Debug)]
#[non_exhaustive]
pub enum QueueError {
    /// `FORMAT` or `LIMITS` is missing or `LIMITS` does not parse.
    NotInitialized,
    /// `FORMAT` names another format.
    UnsupportedFormat,
    /// A filesystem operation failed.
    Io {
        /// What was being done.
        op: &'static str,
        /// The OS error.
        error: io::Error,
    },
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInitialized => f.write_str("queue is not initialized"),
            Self::UnsupportedFormat => f.write_str("queue has an unsupported format"),
            Self::Io { op, error } => write!(f, "queue {op} failed: {error}"),
        }
    }
}

impl std::error::Error for QueueError {}

pub(crate) fn io_err(op: &'static str) -> impl FnOnce(io::Error) -> QueueError {
    move |error| QueueError::Io { op, error }
}

/// The result of enqueueing one store path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnqueueOutcome {
    /// A new pending record with this identity.
    Queued(UploadId),
    /// Already pending with this identity.
    AlreadyQueued(UploadId),
    /// Already in the upload ledger.
    AlreadyUploaded,
    /// Uploaded once and due to be asked about, but the queue has no room
    /// for that now. Nothing was queued.
    AskLater,
    /// Already failed with this identity.
    AlreadyFailed(UploadId),
    /// The queue is full.
    Overflow,
}

/// An opened, versioned queue directory.
#[derive(Clone, Debug)]
pub struct Queue {
    root: PathBuf,
    max_pending: usize,
    uploaded_ttl: u64,
    store_root: PathBuf,
}

enum Ledger {
    Absent,
    Current,
    Stale,
}

impl Queue {
    /// Creates the layout (keeping records) and writes `LIMITS` atomically.
    pub fn create(root: &Path, max_pending: usize) -> Result<Self, QueueError> {
        for dir in DIRS {
            fs::create_dir_all(root.join(dir)).map_err(io_err("create layout"))?;
        }
        match fs::read_to_string(root.join("FORMAT")) {
            Ok(text) if text != FORMAT => return Err(QueueError::UnsupportedFormat),
            Ok(_) => {}
            Err(_) => fsutil::replace(&root.join("tmp"), &root.join("FORMAT"), FORMAT.as_bytes())
                .map_err(io_err("write FORMAT"))?,
        }
        let limits = format!("max_pending={max_pending}\n");
        fsutil::replace(&root.join("tmp"), &root.join("LIMITS"), limits.as_bytes())
            .map_err(io_err("write LIMITS"))?;
        Ok(Self {
            root: root.to_path_buf(),
            max_pending,
            uploaded_ttl: read_ttl(root),
            store_root: PathBuf::from("/"),
        })
    }

    /// Opens an existing queue without creating anything.
    pub fn open(root: &Path) -> Result<Self, QueueError> {
        let format =
            fs::read_to_string(root.join("FORMAT")).map_err(|_| QueueError::NotInitialized)?;
        if format != FORMAT {
            return Err(QueueError::UnsupportedFormat);
        }
        let limits =
            fs::read_to_string(root.join("LIMITS")).map_err(|_| QueueError::NotInitialized)?;
        let max_pending = parse_limits(&limits).ok_or(QueueError::NotInitialized)?;
        Ok(Self {
            root: root.to_path_buf(),
            max_pending,
            uploaded_ttl: read_ttl(root),
            store_root: PathBuf::from("/"),
        })
    }

    /// Sets and persists how long an upload record counts (uploader side).
    pub fn set_uploaded_ttl(&mut self, secs: u64) -> Result<(), QueueError> {
        let text = format!("uploaded_ttl_secs={secs}\n");
        fsutil::replace(&self.tmp(), &self.root.join(TTL_FILE), text.as_bytes())
            .map_err(io_err("write UPLOADED_TTL"))?;
        self.uploaded_ttl = secs;
        Ok(())
    }

    /// Checks store paths under `root` instead of `/` (tests only).
    #[doc(hidden)]
    pub fn with_store_root(mut self, root: &Path) -> Self {
        self.store_root = root.to_path_buf();
        self
    }

    /// Whether a store path exists on disk (`lstat`); errors other than
    /// `ENOENT` count as existing.
    pub fn store_path_exists(&self, path: &StorePath) -> bool {
        let on_disk = self.store_root.join(path.as_str().trim_start_matches('/'));
        !matches!(fs::symlink_metadata(on_disk), Err(e) if e.kind() == io::ErrorKind::NotFound)
    }

    /// The configured capacity.
    pub fn max_pending(&self) -> usize {
        self.max_pending
    }

    /// The queue directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn path(&self, dir: &str, hash: &str, ext: &str) -> PathBuf {
        self.root.join(dir).join(format!("{hash}{ext}"))
    }

    pub(crate) fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// Number of pending records.
    pub fn pending_count(&self) -> Result<usize, QueueError> {
        Ok(fsutil::stems(&self.root.join("pending"), ".json")
            .map_err(io_err("list pending"))?
            .len())
    }

    /// Starts a producer batch, counting `pending/` once.
    pub fn producer(&self) -> Result<Producer<'_>, QueueError> {
        Ok(Producer {
            queue: self,
            pending: self.pending_count()?,
        })
    }

    /// Reads a record file; `Ok(None)` when absent, `Err(())` when corrupt.
    pub(crate) fn read_record(
        &self,
        path: &Path,
    ) -> Result<Option<Result<Record, ()>>, QueueError> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(Record::from_json(&bytes).ok_or(()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(QueueError::Io {
                op: "read record",
                error,
            }),
        }
    }

    pub(crate) fn pending_path(&self, path: &StorePath) -> PathBuf {
        self.path("pending", path.hash().as_str(), ".json")
    }

    pub(crate) fn read_pending(
        &self,
        path: &StorePath,
    ) -> Result<Option<Result<Record, ()>>, QueueError> {
        self.read_pending_hash(path.hash().as_str()).map(|record| {
            record.map(|record| {
                record.and_then(|record| (&record.store_path == path).then_some(record).ok_or(()))
            })
        })
    }

    pub(crate) fn read_pending_hash(
        &self,
        hash: &str,
    ) -> Result<Option<Result<Record, ()>>, QueueError> {
        self.read_record(&self.path("pending", hash, ".json"))
            .map(|record| {
                record.map(|record| {
                    record.and_then(|record| {
                        (record.store_path.hash().as_str() == hash)
                            .then_some(record)
                            .ok_or(())
                    })
                })
            })
    }

    /// Whether a path is in the upload ledger.
    pub fn is_uploaded(&self, path: &StorePath) -> bool {
        self.is_uploaded_hash(path.hash().as_str())
    }

    pub(crate) fn is_uploaded_hash(&self, hash: &str) -> bool {
        self.path("done", hash, ".json").exists()
    }

    /// How long this path's record counts: the configured lifetime and up to
    /// a quarter more, fixed by its hash, so that paths uploaded together are
    /// not all asked about in the same minute.
    pub fn lifetime(&self, path: &StorePath) -> u64 {
        // FNV-1a.
        let seed = path
            .hash()
            .as_str()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            });
        let ttl = self.uploaded_ttl;
        ttl.saturating_add(seed % (ttl / 4 + 1))
    }

    /// A record counts while it is younger than the path's lifetime. One from the
    /// future (a clock set back) or one that does not parse does not count.
    fn ledger(&self, path: &StorePath, now: u64) -> Ledger {
        if !self.is_uploaded(path) {
            return Ledger::Absent;
        }
        let age = self
            .done_record(path)
            .filter(|done| done.version == 1)
            .and_then(|done| now.checked_sub(done.uploaded_at));
        match age {
            Some(age) if age < self.lifetime(path) => Ledger::Current,
            _ => Ledger::Stale,
        }
    }

    /// Whether the ledger still vouches for a path at `now`. A record that no
    /// longer counts is removed, so the path is declared to the server again.
    pub fn still_uploaded(&self, path: &StorePath, now: u64) -> Result<bool, QueueError> {
        match self.ledger(path, now) {
            Ledger::Current => Ok(true),
            Ledger::Stale => self.expire_done(path).map(|()| false),
            Ledger::Absent => Ok(false),
        }
    }

    /// Sets an expired record aside. What stays of it, `done/<hash>.again`,
    /// says that the path was uploaded once. For a path the server reports
    /// missing, use `forget_lost`.
    fn expire_done(&self, path: &StorePath) -> Result<(), QueueError> {
        let target = self.path("done", path.hash().as_str(), ".json");
        let marker = self.path("done", path.hash().as_str(), ".again");
        match fsutil::rename(&target, &marker) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_err("expire done")(e)),
            _ => Ok(()),
        }
    }

    /// Whether the path was uploaded once and its record since expired.
    pub(crate) fn asked_again(&self, path: &StorePath) -> bool {
        self.path("done", path.hash().as_str(), ".again").exists()
    }

    pub(crate) fn write_done(
        &self,
        path: &StorePath,
        id: UploadId,
        now: u64,
    ) -> Result<(), QueueError> {
        let bytes = done_bytes(&id, path, now);
        let target = self.path("done", path.hash().as_str(), ".json");
        fsutil::replace(&self.tmp(), &target, &bytes).map_err(io_err("write done"))
    }

    /// The done record for a path, if uploaded.
    pub fn done_record(&self, path: &StorePath) -> Option<DoneRecord> {
        let bytes = fs::read(self.path("done", path.hash().as_str(), ".json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

pub(crate) fn done_bytes(id: &UploadId, path: &StorePath, now: u64) -> Vec<u8> {
    let done = DoneRecord {
        version: 1,
        id: id.to_string(),
        store_path: path.to_string(),
        uploaded_at: now,
    };
    serde_json::to_vec(&done).expect("done record serializes")
}

fn parse_limits(text: &str) -> Option<usize> {
    let value = text.strip_prefix("max_pending=")?.strip_suffix('\n')?;
    value.parse().ok().filter(|&n| n > 0)
}

fn read_ttl(root: &Path) -> u64 {
    fs::read_to_string(root.join(TTL_FILE))
        .ok()
        .and_then(|text| {
            let value = text.strip_prefix("uploaded_ttl_secs=")?;
            value.strip_suffix('\n')?.parse().ok()
        })
        .unwrap_or(DEFAULT_UPLOADED_TTL_SECS)
}

/// A batch of enqueues sharing one pending count.
pub struct Producer<'q> {
    queue: &'q Queue,
    pending: usize,
}

impl Producer<'_> {
    /// Enqueues one path. `record_overflow` appends to the overflow marker.
    pub fn enqueue(
        &mut self,
        path: &StorePath,
        now: u64,
        record_overflow: bool,
    ) -> Result<EnqueueOutcome, QueueError> {
        let q = self.queue;
        let hash = path.hash();
        let stale = match q.ledger(path, now) {
            Ledger::Current => return Ok(EnqueueOutcome::AlreadyUploaded),
            Ledger::Stale => true,
            Ledger::Absent => false,
        };
        // A path that was uploaded before is only ever asked about again.
        let again = stale || q.asked_again(path);
        if let Some(Ok(r)) = q.read_record(&q.path("pending", hash.as_str(), ".json"))? {
            // A stale record must not let reconciliation drop this upload.
            if stale {
                q.expire_done(path)?;
            }
            return Ok(EnqueueOutcome::AlreadyQueued(r.id));
        }
        let failed = q.path("failed", hash.as_str(), ".json");
        if let Some(Ok(r)) = q.read_record(&failed)? {
            // A failed ask counts as long as an upload, from when it failed.
            let age = now.checked_sub(r.next_attempt_at);
            if !again || age.is_some_and(|age| age < q.lifetime(path)) {
                return Ok(EnqueueOutcome::AlreadyFailed(r.id));
            }
        }
        // Asking again never takes the half of the queue kept for new paths;
        // the records stay, so a later build asks.
        if again && self.pending >= q.max_pending.div_ceil(2) {
            return Ok(EnqueueOutcome::AskLater);
        }
        if self.pending >= q.max_pending {
            if record_overflow {
                fsutil::append_marker(&q.root.join("overflow"), OVERFLOW_CAP)
                    .map_err(io_err("record overflow"))?;
            }
            return Ok(EnqueueOutcome::Overflow);
        }
        if stale {
            q.expire_done(path)?;
        }
        if again {
            fsutil::remove(&failed).map_err(io_err("retry failed"))?;
        }
        self.place(path, now, record_overflow)
    }

    /// Enqueues a path a rescan found. Rescans only recover paths that were
    /// never recorded: they do not ask about uploaded ones again.
    pub(crate) fn recover(
        &mut self,
        path: &StorePath,
        now: u64,
    ) -> Result<EnqueueOutcome, QueueError> {
        if self.queue.is_uploaded(path) || self.queue.asked_again(path) {
            return Ok(EnqueueOutcome::AlreadyUploaded);
        }
        self.enqueue(path, now, false)
    }

    fn place(
        &mut self,
        path: &StorePath,
        now: u64,
        record_overflow: bool,
    ) -> Result<EnqueueOutcome, QueueError> {
        let q = self.queue;
        let record = Record::new(path.clone(), now);
        let target = q.path("pending", path.hash().as_str(), ".json");
        if fsutil::create_new(&q.tmp(), &target, &record.to_json())
            .map_err(io_err("write pending"))?
        {
            self.pending += 1;
            return Ok(EnqueueOutcome::Queued(record.id));
        }
        match q.read_record(&target)? {
            Some(Ok(existing)) => Ok(EnqueueOutcome::AlreadyQueued(existing.id)),
            // An unreadable record holds the name until it is quarantined. The
            // overflow marker makes a later rescan enqueue a path never
            // uploaded; one uploaded before waits for its next build.
            _ if record_overflow => self.overflow().map(|()| EnqueueOutcome::Overflow),
            _ => Ok(EnqueueOutcome::Overflow),
        }
    }

    /// Records an overflow without attempting to enqueue.
    pub fn overflow(&self) -> Result<(), QueueError> {
        fsutil::append_marker(&self.queue.root.join("overflow"), OVERFLOW_CAP)
            .map_err(io_err("record overflow"))
    }
}
