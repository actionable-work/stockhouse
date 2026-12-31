//! One bounded request per systemd-accepted Unix stream.
use crate::commands::{EXIT_FAILURE, now};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use stockhouse_ingest::{EnqueueOutcome, Queue};
use stockhouse_proto::StorePath;

const SOCKET: &str = "/run/stockhouse-push.sock";
const LIMIT: usize = 1024;
const WIDTH: usize = 256;
const INVALID: &str = "invalid store path";
const SIZE: &str = "expected 1 to 1024 paths of at most 256 bytes each";
const UNAVAILABLE: &str = "queue unavailable";
type Result<T> = std::result::Result<T, &'static str>;

fn append(batch: &mut Vec<StorePath>, entry: &str) -> Result<()> {
    if batch.len() >= LIMIT || entry.len() > WIDTH {
        return Err(SIZE);
    }
    batch.push(StorePath::parse(entry).map_err(|_| INVALID)?);
    Ok(())
}

fn paths(args: &[String], input: impl BufRead) -> Result<Vec<StorePath>> {
    read_paths(args, input, &mut 0)
}

fn read_paths(
    args: &[String],
    mut input: impl BufRead,
    count: &mut usize,
) -> Result<Vec<StorePath>> {
    let mut batch = Vec::new();
    for arg in args {
        append(&mut batch, arg)?;
    }
    loop {
        let mut line = Vec::new();
        let n = input
            .by_ref()
            .take(WIDTH as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| "cannot read store path")?;
        if n == 0 {
            break;
        }
        *count += 1;
        let line = std::str::from_utf8(&line).map_err(|_| INVALID)?;
        append(&mut batch, line.strip_suffix('\n').unwrap_or(line))?;
    }
    if batch.is_empty() {
        Err(SIZE)
    } else {
        Ok(batch)
    }
}

fn submit(socket: &Path, batch: &[StorePath]) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    let timeout = Some(Duration::from_secs(35));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let mut request = String::new();
    for path in batch {
        request.push_str(path.as_str());
        request.push('\n');
    }
    stream.write_all(request.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut reply = String::new();
    stream.take(128).read_to_string(&mut reply)?;
    match reply.as_str() {
        "ok\n" => Ok(()),
        "" => Err(io::Error::other("missing queue acknowledgement")),
        message => Err(io::Error::other(message.trim_end().to_owned())),
    }
}

pub(super) fn run(args: &[String], stdin: bool, err: &mut dyn Write) -> u8 {
    let batch = if stdin {
        paths(args, io::stdin().lock())
    } else {
        paths(args, io::empty())
    };
    match batch
        .map_err(io::Error::other)
        .and_then(|batch| submit(Path::new(SOCKET), &batch))
    {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(err, "stockhouse push: cannot enqueue: {e}");
            EXIT_FAILURE
        }
    }
}

fn peer_uid() -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let size = size_of::<libc::ucred>() as libc::socklen_t;
    let mut len = size;
    // SAFETY: stdin stays open and both output pointers are valid for the specified sizes.
    let rc = unsafe {
        libc::getsockopt(
            io::stdin().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    (rc == 0 && len == size && cred.uid != u32::MAX).then_some(cred.uid)
}

pub(super) fn receive(dir: &Path, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let Some(uid) = peer_uid() else {
        let _ = writeln!(err, "push uid=unknown entries=0 outcome=rejected");
        return EXIT_FAILURE;
    };
    let mut count = 0;
    let result = read_paths(&[], io::stdin().lock(), &mut count)
        .and_then(|batch| enqueue(dir, Path::new("/"), &batch));
    let outcome = if result.is_ok() {
        "accepted"
    } else {
        "rejected"
    };
    let _ = writeln!(err, "push uid={uid} entries={count} outcome={outcome}");
    if writeln!(out, "{}", result.err().unwrap_or("ok")).is_err() {
        return EXIT_FAILURE;
    }
    0
}

fn enqueue(dir: &Path, root: &Path, batch: &[StorePath]) -> Result<()> {
    let queue = Queue::open(dir).map_err(|_| UNAVAILABLE)?;
    // Serialize push producers across the pending count and all placements.
    // No socket I/O while holding the lock.
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("tmp/.push-lock"))
        .map_err(|_| UNAVAILABLE)?;
    lock.lock().map_err(|_| UNAVAILABLE)?;
    for path in batch {
        let entry = root.join(path.as_str().trim_start_matches('/'));
        let meta = fs::symlink_metadata(entry).map_err(|_| "missing or inaccessible store path")?;
        if !meta.is_dir() && !meta.is_file() {
            return Err(INVALID);
        }
    }
    let mut producer = queue.producer().map_err(|_| UNAVAILABLE)?;
    let timestamp = now();
    let mut left = Ok(());
    for path in batch {
        match producer
            .enqueue(path, timestamp, true)
            .map_err(|_| UNAVAILABLE)?
        {
            EnqueueOutcome::Overflow => return Err("queue full or blocked, retry later"),
            EnqueueOutcome::AlreadyFailed(_) => return Err("path already failed"),
            // The rest of the batch may still have room.
            EnqueueOutcome::AskLater => left = Err("queue full, try again later"),
            _ => {}
        }
    }
    left
}

#[cfg(test)]
mod tests;
