//! What the folder organizer asks the system on Linux. The engine itself (scan, run, undo, redo) is the Windows build's file,
//! `rf-win/src/organize.rs`, compiled here too; there these few calls are `cfg(windows)`.
//!
//! Nothing here deletes: a file goes to the trash through [`ShellRecycler`], and a move to another disk is
//! [`crate::ops::move_file_to_free`]'s, which takes the original away only once its copy is on the disk.

use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rf_core::attrs;
use rf_core::freedesktop_trash::{Trash, Trashes};

use crate::fileops::Tracker;
use crate::organize::{Recycler, time_ms};

/// The freedesktop trash, with the progress of a Status Center job.
pub struct ShellRecycler {
    pub tracker: Arc<Tracker>,
}

impl Recycler for ShellRecycler {
    /// Every file has a trash to go to: its drive's own, else the one in the home folder. What is in a trash already has none.
    fn can_recycle(&self, path: &Path) -> bool {
        Trash::from_env().is_some() && !crate::recycle::in_bin(path)
    }

    fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
        recycle_into(&crate::recycle::trash(), paths, &self.tracker)
    }
}

/// Moves the files to `trash` and says where each one is now.
///
/// WHY it is no error when some of them could not go: the run would then write down none, and its undo would not know of the
/// files that did go.
pub(crate) fn recycle_into(trash: &Trashes, paths: &[PathBuf], tracker: &Tracker) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    let before = tracker.results.lock().unwrap().len();
    let ended = crate::ops::trash_into(trash, paths, tracker);
    let results = tracker.results.lock().unwrap();
    let gone = results[before.min(results.len())..].to_vec();
    match ended {
        Err(e) if gone.is_empty() => Err(e),
        Err(e) => {
            log::warn!("organizer: {e:#}");
            Ok(gone)
        }
        Ok(_) => Ok(gone),
    }
}

/// A move that never replaces: a name that is taken is an `AlreadyExists`.
pub fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    crate::ops::move_file_to_free(from, to)
}

/// Every path means what it says here (Windows needs another form for some).
pub(crate) fn verbatim(p: &Path) -> PathBuf {
    p.to_path_buf()
}

/// Windows' attribute bits, as the folder listing gives them: a name that starts with a dot is hidden.
pub(crate) fn attributes(path: &Path, _m: &std::fs::Metadata) -> u32 {
    if path.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b".")) { attrs::HIDDEN } else { 0 }
}

/// When the file was made on this disk. Where the file system does not keep that: when its name or its rights last changed, which
/// is never before a download or a copy was done.
pub(crate) fn born_ms(m: &std::fs::Metadata) -> i64 {
    match m.created() {
        Ok(t) => time_ms(Ok(t)),
        Err(_) => m.ctime() * 1000,
    }
}

/// Whether a link leads to a folder. `~/Pictures` is one on many computers (the folder is on another disk).
pub(crate) fn leads_to_a_folder(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// (links are left alone before anyone asks where they lead, and a `.lnk` here is a file like any other)
pub(crate) fn shortcut_target(_path: &Path, _ext: &str) -> Option<PathBuf> {
    None
}

/// Whether no program has the file open for writing, i.e. whether it is finished.
///
/// Linux lets anyone open anything, so opening the file tells nothing. A read lease does: the system gives none while the file is
/// open for writing. It is given back at once. Where there are no leases (some network and FUSE file systems, someone else's file) the
/// file counts as free: an automatic run also waits until it has been still for a while, a rename does not disturb a
/// program that goes on writing, and a move to another disk keeps an original that changed meanwhile.
pub(crate) fn free_to_take(path: &Path, _attributes: u32) -> bool {
    // (not waiting for the other end, should the file have become a pipe since it was looked at)
    let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path) else { return true };
    let fd = file.as_raw_fd();
    // SAFETY: plain fcntl calls on a descriptor that stays open until the end of this function
    unsafe {
        // A program that opens the file for writing while the lease is held makes the system signal us, and the usual signal,
        // SIGIO, ends a program. SIGURG is ignored unless asked for.
        if libc::fcntl(fd, F_SETSIG, libc::SIGURG) != 0 {
            return true;
        }
        if libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK as libc::c_int) != 0 {
            return std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN);
        }
        libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK as libc::c_int);
    }
    true
}

/// (`fcntl.h`; the libc crate has it for a few systems only)
const F_SETSIG: libc::c_int = 10;
