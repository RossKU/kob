//! The single-writer lock of a data directory.
//!
//! The database and the record log have exactly one writer. The record log is a hash chain, and the
//! next frame commits to the previous one. Two processes that append to it interleave and break the
//! chain (`record log frame N is corrupt: chain hash mismatch`), after which both refuse the
//! directory. This happens when `kobd db import-orders` runs next to a running Executor.
//!
//! Every command that writes a data directory therefore takes an exclusive OS lock on
//! `<data_dir>/kob-writer.lock` and on `<records_dir>/kob-writer.lock`, for as long as it runs. The
//! log may be configured elsewhere, so it has its own lock. The commands are the Executor, the
//! Indexer, `kobd db import-orders`, `kobd db rebase`, `kobd db fetch-declarations` and `kobd db replay`. The OS releases the
//! lock when the process exits, crashed or not.
//!
//! Readers do not lock. The read API and `kobd db export-orders` open the database read-only and
//! work next to a writer.

use crate::config::IndexerConfig;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

const LOCK_FILE: &str = "kob-writer.lock";
const OWNER_FILE: &str = "kob-writer.owner";

/// Held while a process writes a data directory; dropping it releases the lock.
#[derive(Debug)]
pub struct WriterLock {
    _files: Vec<File>,
    dirs: Vec<PathBuf>,
}

/// Why a data directory could not be locked.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error(
        "{dir} is in use by another kobd writer ({owner}): stop it first, or point this command at another data directory. \
         A running Executor or Indexer holds the lock; read-only commands (`kobd db export-orders`, the read API) work next to it. \
         Lock file: {lock}"
    )]
    Busy { dir: String, owner: String, lock: String },
    #[error("cannot lock {0}: {1}")]
    Io(String, std::io::Error),
}

impl WriterLock {
    fn lock_files(cfg: &IndexerConfig) -> Result<(Vec<PathBuf>, Vec<File>), LockError> {
        let mut dirs = vec![cfg.data_dir.clone()];
        if cfg.records.enabled {
            // Another data directory configured with the same `records.dir` is a second writer too.
            dirs.push(cfg.records_dir());
        }
        let mut files = vec![];
        for d in &dirs {
            files.push(lock_dir(d)?);
        }
        Ok((dirs, files))
    }

    /// Whether a writer could lock the directories of `cfg` now, without keeping any lock.
    ///
    /// It refuses like [`acquire`](Self::acquire) and writes nothing, not even the owner note. A
    /// command calls it to refuse before it prints or logs anything.
    pub fn check(cfg: &IndexerConfig) -> Result<(), LockError> {
        let mut dirs = vec![cfg.data_dir.clone()];
        if cfg.records.enabled {
            dirs.push(cfg.records_dir());
        }
        for d in &dirs {
            // No lock file means no holder. A check creates nothing, so a command that fails later
            // has not touched the directory.
            if d.join(LOCK_FILE).exists() {
                lock_dir(d)?;
            }
        }
        Ok(())
    }

    /// Locks the data directory and the record-log directory of `cfg`.
    pub fn acquire(cfg: &IndexerConfig) -> Result<WriterLock, LockError> {
        let (dirs, files) = Self::lock_files(cfg)?;
        // The note holds the pid and the executable's name only. The command line may carry
        // secrets, such as a node URL with credentials, and the next writer shows this note in its
        // error.
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "kobd".into());
        let owner = format!(
            "pid {} ({exe}), since unix {}\n",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
        );
        for d in &dirs {
            // Informative only, the lock itself is the OS lock. The next writer's error names the
            // holder.
            let _ = std::fs::write(d.join(OWNER_FILE), &owner);
        }
        Ok(WriterLock { _files: files, dirs })
    }

    /// The directories this lock covers.
    ///
    /// These are the data directory, then the record-log directory if the log is enabled.
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }
}

fn lock_dir(dir: &Path) -> Result<File, LockError> {
    std::fs::create_dir_all(dir).map_err(|e| LockError::Io(dir.display().to_string(), e))?;
    let path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| LockError::Io(path.display().to_string(), e))?;
    match try_lock_exclusive(&file) {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            let owner = std::fs::read_to_string(dir.join(OWNER_FILE))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "owner unknown".into());
            Err(LockError::Busy { dir: dir.display().to_string(), owner, lock: path.display().to_string() })
        }
        Err(TryLockError::Error(e)) => Err(LockError::Io(path.display().to_string(), e)),
    }
}

/// Takes the exclusive lock of `file` without waiting.
///
/// It returns `WouldBlock` if another open file description holds the lock.
///
/// On Unix this calls `flock(LOCK_EX | LOCK_NB)` directly. std's `File::try_lock` returns
/// `Unsupported` on Android, and `flock` is what std uses on Linux and macOS, so the semantics are
/// the same on every Unix. Elsewhere, such as Windows, std's lock is used.
#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> Result<(), TryLockError> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: `flock` works on a descriptor that `file` keeps open for the whole call. It
        // touches no memory of ours.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => return Err(TryLockError::WouldBlock),
            _ => return Err(TryLockError::Error(e)),
        }
    }
}

#[cfg(not(unix))]
fn try_lock_exclusive(file: &File) -> Result<(), TryLockError> {
    file.try_lock()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_refuses_like_an_acquire_and_keeps_nothing() {
        let d = tempfile::tempdir().unwrap();
        let cfg = IndexerConfig { data_dir: d.path().join("data"), ..IndexerConfig::default() };
        WriterLock::check(&cfg).expect("free");
        assert!(!cfg.data_dir.exists(), "a check creates nothing");
        assert!(!cfg.data_dir.join(OWNER_FILE).exists(), "a check writes no owner note");
        let held = WriterLock::acquire(&cfg).unwrap();
        assert!(matches!(WriterLock::check(&cfg), Err(LockError::Busy { .. })));
        drop(held);
        WriterLock::check(&cfg).expect("the check kept no lock, and the real one is released");
    }

    #[test]
    fn a_second_writer_of_a_directory_is_refused_until_the_first_lets_go() {
        let d = tempfile::tempdir().unwrap();
        let first = lock_dir(d.path()).unwrap();
        std::fs::write(
            d.path().join(OWNER_FILE),
            "pid 1 (kobd run)
",
        )
        .unwrap();
        let e = lock_dir(d.path()).unwrap_err();
        assert!(matches!(e, LockError::Busy { .. }), "{e}");
        let msg = e.to_string();
        assert!(msg.contains("is in use by another kobd writer (pid 1 (kobd run))"), "{msg}");
        assert!(msg.contains(LOCK_FILE), "{msg}");
        drop(first);
        lock_dir(d.path()).expect("the OS lock is released with the file");
    }

    /// Checks the path every Unix target takes, Android included: `flock` through libc.
    #[cfg(unix)]
    #[test]
    fn the_flock_helper_refuses_a_second_descriptor_and_releases_on_close() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(LOCK_FILE);
        let open = || OpenOptions::new().create(true).truncate(false).write(true).open(&path).unwrap();
        let (a, b) = (open(), open());
        try_lock_exclusive(&a).unwrap();
        assert!(matches!(try_lock_exclusive(&b), Err(TryLockError::WouldBlock)));
        drop(a);
        try_lock_exclusive(&b).unwrap();
    }

    #[test]
    fn writer_lock_covers_the_data_and_the_records_directory() {
        let d = tempfile::tempdir().unwrap();
        // The record log defaults to <data_dir>/records and has its own lock.
        let cfg = IndexerConfig { data_dir: d.path().join("data"), ..IndexerConfig::default() };
        let first = WriterLock::acquire(&cfg).unwrap();
        assert_eq!(first.dirs().len(), 2);
        // The owner note names the pid and the executable, never the command line.
        let note = std::fs::read_to_string(cfg.data_dir.join(OWNER_FILE)).unwrap();
        assert!(note.starts_with(&format!("pid {} (", std::process::id())), "{note}");
        let exe = note.split_once('(').and_then(|(_, r)| r.split_once(')')).map(|(e, _)| e).unwrap_or_default();
        assert!(!exe.is_empty() && !exe.contains(' ') && !exe.contains(['/', '\\']), "{note}");
        assert!(matches!(WriterLock::acquire(&cfg), Err(LockError::Busy { .. })));
        drop(first);
        WriterLock::acquire(&cfg).unwrap();
    }
}
