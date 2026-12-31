//! Copy, move and permanent delete on Linux, behind `fileops`, `fastcopy` and `fastdelete` (issue 2: they were stubs that
//! failed with "not implemented"). Plain `std::fs` plus `renameat2`: there is no shell engine to hand the work to, so this is
//! the whole engine. It keeps the contract the app relies on with the Windows engine: undo pairs in `tracker.results`,
//! progress through `on_progress` and `bytes`, the copies checked as `verify_mode` asks, `Ok(false)` when the user cancelled, pause and the speed limit honoured,
//! and the conflicts asked in one list through `tracker.ask`: folders merge, and every file inside that meets one of its name is in it.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::elevate::{self, Act, Step};
use crate::fastcopy::{Conflict, NOT_VERIFIED, Resolve, VERIFYING, Verify};
use crate::fileops::{NoRoom, Tracker, Transfer};

// ---------------------------------------------------------------------------------------------------------------------
// Copy and move
// ---------------------------------------------------------------------------------------------------------------------

/// What the walk found: files (and links) to count, bytes to show.
#[derive(Default)]
struct Totals {
    items: u32,
    bytes: u64,
}

fn measure(p: &Path, t: &mut Totals) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    if md.is_dir() {
        t.items += 1;
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                measure(&e.path(), t);
            }
        }
    } else {
        t.items += 1;
        t.bytes += md.len();
    }
}

/// Whether `dir` is `folder` or somewhere in it, also when a link on the way hides that. (A link is no folder: it can go anywhere.)
fn is_inside(dir: &Path, folder: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    dir.starts_with(folder) || (!folder.is_symlink() && real(dir).zip(real(folder)).is_some_and(|(d, f)| d.starts_with(f)))
}

struct Run<'a> {
    tracker: &'a Tracker,
    done_items: u32,
    total_items: u32,
    done_bytes: u64,
    total_bytes: u64,
    last_report: Option<std::time::Instant>,
    errors: Vec<String>,
    /// What waits to be offered to the user as administrator.
    refused: Vec<Refused>,
    /// What there is to say besides the errors, before them.
    said: Vec<String>,
}

impl Run<'_> {
    fn cancelled(&self) -> bool {
        // a paused operation waits here (the Status Center's pause button)
        while self.tracker.paused.load(Ordering::Relaxed) && !self.tracker.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        self.tracker.cancel.load(Ordering::Relaxed)
    }
    fn step(&mut self, name: &Path) {
        self.done_items = (self.done_items + 1).min(self.total_items.max(1));
        self.last_report = Some(std::time::Instant::now());
        let label = name.file_name().map(|n| n.to_string_lossy().into_owned());
        (self.tracker.on_progress)(self.total_items.max(1), self.done_items, label);
    }
    fn add_bytes(&mut self, n: u64) {
        self.done_bytes += n;
        self.tracker.bytes.set(self.done_bytes, self.total_bytes);
    }
    /// Records a copied chunk and emits a throttled progress report (at most every 50 ms,
    /// matching Windows' `fastcopy`) so a single large file keeps updating speed, ETA and the
    /// current filename while it copies instead of stalling until the file finishes.
    fn add_chunk(&mut self, n: u64, name: &Path) {
        self.add_bytes(n);
        if self.last_report.is_none_or(|t| t.elapsed() >= Duration::from_millis(50)) {
            self.last_report = Some(std::time::Instant::now());
            let label = name.file_name().map(|n| n.to_string_lossy().into_owned());
            (self.tracker.on_progress)(self.total_items.max(1), self.done_items, label);
        }
    }
    /// Bytes that will not go through the engine after all (an item renamed instead of copied):
    /// they leave the total, so the bar stays right without the speed meter seeing them arrive at
    /// once (issue 1292: the "1.29GB/s" of a move inside one file system).
    fn drop_bytes(&mut self, n: u64) {
        self.total_bytes = self.total_bytes.saturating_sub(n).max(self.done_bytes);
        self.tracker.bytes.set(self.done_bytes, self.total_bytes);
    }
    fn fail(&mut self, p: &Path, e: &std::io::Error) {
        self.tracker.failures.lock().unwrap().push((e.raw_os_error().unwrap_or(-1), Some(p.to_path_buf())));
        self.errors.push(format!("{}: {e}", p.display()));
    }
    /// An error an administrator can get past waits with its `step` for [`Run::elevate`]; any other fails at once.
    fn refuse(&mut self, step: Option<Step>, p: &Path, e: std::io::Error) {
        match step {
            Some(step) => self.refused.push(Refused { step, path: p.to_path_buf(), error: e, leftover: false }),
            None => self.fail(p, &e),
        }
    }
    /// Offers what was refused to the user, to be done as administrator (`elevate.rs`), and says of each step whether it was done
    /// after all. What was not fails with the reason it had, or the new one.
    ///
    /// WHY AT THE END: one question and one password for all of it, once everything the user may do is done.
    fn elevate(&mut self, act: Act, folder: &Path) -> Vec<bool> {
        let refused = std::mem::take(&mut self.refused);
        if refused.is_empty() || self.cancelled() {
            return vec![false; refused.len()];
        }
        // (a folder stands for what is in it)
        let all: HashSet<&Path> = refused.iter().map(|r| r.path.as_path()).collect();
        let tops = refused.iter().filter(|r| !r.path.ancestors().skip(1).any(|p| all.contains(p)));
        let q = elevate::Question { act, items: tops.map(|r| r.path.clone()).collect(), folder: folder.to_path_buf() };
        let steps: Vec<Step> = refused.iter().map(|r| r.step.clone()).collect();
        (self.tracker.on_progress)(self.total_items.max(1), self.done_items, Some(crate::tr::tr("Yönetici izni bekleniyor…").to_string()));
        let tracker = self.tracker;
        let outcome = elevate::carry_out(q, &steps, &tracker.cancel, &mut |bytes, path| self.add_chunk(bytes, path));
        let ends = match outcome {
            // (stopped on the way: some of it may be done, and nothing of the rest is an error)
            elevate::Outcome::Ran(ends) if tracker.cancel.load(Ordering::Relaxed) => return ends.iter().map(|end| end.ok).collect(),
            _ if tracker.cancel.load(Ordering::Relaxed) => return vec![false; refused.len()],
            elevate::Outcome::Ran(ends) => ends,
            other => {
                if let elevate::Outcome::NotPossible(why) = other {
                    self.said.push(why.to_string());
                }
                for r in refused.iter().filter(|r| !r.leftover) {
                    self.fail(&r.path, &r.error);
                }
                return vec![false; refused.len()];
            }
        };
        let mut done = Vec::with_capacity(ends.len());
        for (r, end) in refused.iter().zip(ends) {
            // (a folder that still holds what was skipped or failed in it stays with it, and one that is gone is gone)
            let failures = end.failures.into_iter().filter(|(_, e)| !(r.leftover && left_standing(e)));
            let before = self.errors.len();
            for (path, e) in failures {
                self.fail(&path, &e);
            }
            if !end.ok && !r.leftover && self.errors.len() == before {
                self.fail(&r.path, &r.error);
            }
            if end.ok {
                self.step(&r.path);
            }
            done.push(end.ok);
        }
        done
    }
}

/// What the user was refused, with the step that does it as administrator.
struct Refused {
    step: Step,
    path: PathBuf,
    error: std::io::Error,
    /// A folder a merging move has emptied: it goes if it can, and nobody is told when it cannot.
    leftover: bool,
}

fn left_standing(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound)
}

/// An item of which something waits for the administrator: it has arrived when `steps` (places in what [`Run::elevate`] says) are done.
struct Held {
    src: PathBuf,
    dst: PathBuf,
    steps: std::ops::Range<usize>,
    /// Its place among the items that wait to be checked, or for their originals to go.
    waiting: Option<usize>,
}

/// `name (2).ext`, `name (3).ext`… the first one free in `dir`.
fn keep_both_name(dir: &Path, name: &str, is_dir: bool) -> PathBuf {
    free_name(dir, name, is_dir, &HashSet::new())
}

/// The same, also skipping the names `taken` already has: a plan can send several sources of one
/// name to one folder before any of them is on disk (issue 2536).
fn free_name(dir: &Path, name: &str, is_dir: bool, taken: &HashSet<&Path>) -> PathBuf {
    let (stem, ext) = if is_dir { (name, "") } else { split_ext(name) };
    for n in 2..100_000 {
        let end = if ext.is_empty() { format!(" ({n})") } else { format!(" ({n}).{ext}") };
        // (a name takes 255 bytes at most: one that leaves no room for the number is made shorter)
        let mut cut = stem.len().min(255usize.saturating_sub(end.len()));
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        let p = dir.join(format!("{}{end}", &stem[..cut]));
        if std::fs::symlink_metadata(&p).is_err() && !taken.contains(p.as_path()) {
            return p;
        }
    }
    dir.join(name)
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

// A path that was free when we asked about conflicts can name an earlier arrival
// by the time we use it (Note.txt and note.txt on exFAT, issue 5633). Let the
// destination filesystem decide which names alias. Only Replace may reuse the
// original entry, and only while it is still the one we agreed to replace.
fn check_arrival(src: &Path, dst: &mut PathBuf, replace: Option<(u64, u64)>) -> std::io::Result<()> {
    let md = match std::fs::symlink_metadata(&*dst) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if replace == Some((md.dev(), md.ino())) {
        return Ok(());
    }
    let name = dst.file_name().unwrap_or_default().to_string_lossy();
    let next = keep_both_name(dst.parent().unwrap_or(Path::new(".")), &name, src.is_dir());
    // The numbering helper returns the original name if every suffix was taken.
    if next == *dst {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    *dst = next;
    Ok(())
}

/// A part left by an unplug or in use by another copy must survive a retry (issue 5632).
/// Claim the name and create the private file in one step. Leave room for the number within 255 bytes.
fn create_part(dst: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let name = dst.file_name().unwrap_or_default().to_string_lossy();
    let mut end = name.len().min(240);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let stem = &name[..end];
    for n in 0..1000 {
        let part = if n == 0 { format!(".{stem}.rf-part") } else { format!(".{stem}.{n}.rf-part") };
        let path = dst.with_file_name(part);
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// What asking for a file's bytes to be on the disk came to. A file system that has no such call (some network and FUSE ones) says so;
/// every other error is a copy that did not arrive.
fn reached_the_disk(synced: std::io::Result<()>) -> std::io::Result<()> {
    match synced {
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) => Ok(()),
        other => other,
    }
}

/// Gives `from` the name `dst`, and only a file the user agreed to replace may lose it: a name that was taken meanwhile is kept, and
/// `dst` becomes the free one beside it.
///
/// WHY: the name was only looked at before the copy. Two files of one name dropped into a folder one after the other, the first still
/// being copied: neither was there yet, so nothing was asked, and the one that ended last wrote over the other. Of two moves, one
/// file was gone for good.
fn into_place(src: &Path, from: &Path, dst: &mut PathBuf, replace: Option<(u64, u64)>) -> std::io::Result<()> {
    for _ in 0..100 {
        let agreed = dst.clone();
        check_arrival(src, dst, replace)?;
        if replace.is_some() && *dst == agreed && exists(dst) {
            return std::fs::rename(from, dst);
        }
        match rename_to_free(from, dst) {
            // (taken since the line above: look again)
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            other => return other,
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

fn make_link(target: &Path, at: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if NO_LINKS.get() {
        return Err(std::io::Error::from_raw_os_error(libc::EPERM));
    }
    std::os::unix::fs::symlink(target, at)
}

/// Copies one file's bytes, permissions and times; a link as a link. `dst` is where it arrived.
fn copy_file(src: &Path, dst: &mut PathBuf, replace: Option<(u64, u64)>, run: &mut Run) -> std::io::Result<bool> {
    let md = std::fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        // Made under a passing name, as a file is: a disk without links (FAT, exFAT) refuses it, and the file it was to replace had
        // been deleted by then.
        let (tmp, _) = create_part(dst)?;
        let made = std::fs::remove_file(&tmp).and_then(|()| make_link(&target, &tmp)).and_then(|()| into_place(src, &tmp, dst, replace));
        if made.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        return made.map(|()| true);
    }
    // (opening a pipe waits for a program to write to it, and a device may never end)
    if !md.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "a pipe, socket or device cannot be copied"));
    }
    let from = std::fs::File::open(src)?;
    let (tmp, to) = create_part(dst)?;
    let result = write_part(src, from, to, &md, run).and_then(|finished| {
        if finished {
            into_place(src, &tmp, dst, replace)?;
        }
        Ok(finished)
    });
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_part(src: &Path, mut from: std::fs::File, mut to: std::fs::File, md: &std::fs::Metadata, run: &mut Run) -> std::io::Result<bool> {
    let mut buf = vec![0u8; 1 << 20];
    let limit = run.tracker.limit.load(Ordering::Relaxed);
    let started = std::time::Instant::now();
    let mut copied: u64 = 0;
    loop {
        if run.cancelled() {
            return Ok(false);
        }
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n])?;
        copied += n as u64;
        run.add_chunk(n as u64, src);
        // the speed limit from Settings (bytes per second, 0 = none)
        if limit > 0 {
            let should = Duration::from_secs_f64(copied as f64 / limit as f64);
            if let Some(wait) = should.checked_sub(started.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }
    to.set_permissions(std::fs::Permissions::from_mode(md.mode() & 0o7777))?;
    if let (Ok(a), Ok(m)) = (md.accessed(), md.modified()) {
        let _ = to.set_times(std::fs::FileTimes::new().set_accessed(a).set_modified(m));
    }
    // (a full or failing disk can tell of it only here, and a move removes the original once this has succeeded)
    reached_the_disk(to.sync_all())?;
    Ok(true)
}

// A move to another drive (or a folder merge) copies first. Remember what was
// copied, children before parents. Walking the source again to delete it also
// deleted files saved there while the copy was running.
#[derive(PartialEq)]
struct SourceVersion {
    dev: u64,
    ino: u64,
    // Removing children changes a folder's size and time. Only remove it if empty.
    file: Option<(u64, i64, i64)>,
}

impl SourceVersion {
    fn of(md: &std::fs::Metadata) -> Self {
        Self {
            dev: md.dev(),
            ino: md.ino(),
            file: (!md.is_dir()).then(|| (md.len(), md.mtime(), md.mtime_nsec())),
        }
    }

    fn remove(&self, path: &Path) -> std::io::Result<()> {
        if *self != Self::of(&std::fs::symlink_metadata(path)?) {
            return Err(std::io::Error::other("the source changed during the move"));
        }
        if self.file.is_some() { std::fs::remove_file(path) } else { std::fs::remove_dir(path) }
    }

    /// The same, as administrator.
    fn remove_step(&self, path: &Path) -> Option<Step> {
        elevate::remove_moved_step(path, (self.dev, self.ino), self.file)
    }
}

/// One file or folder that was copied.
struct Copied {
    src: PathBuf,
    dst: PathBuf,
    /// The source as it was when its copy began.
    version: SourceVersion,
}

/// What a copy is made for.
#[derive(Clone, Copy)]
struct How {
    /// A move to another disk: what an administrator copies is an original less to remove.
    moving: bool,
    verify: Verify,
}

/// Copies `src` (file or folder) to `dst`: a name that is free, or a file the user agreed to replace. (Folders are merged by the
/// [`Plan`], so nothing here has to give way to an item of another kind.) `dst` is where it arrived. `false`: cancelled.
fn copy_tree(src: &Path, dst: &mut PathBuf, replace: Option<(u64, u64)>, run: &mut Run, how: How, mut copied: Option<&mut Vec<Copied>>) -> bool {
    if run.cancelled() {
        return false;
    }
    let md = match std::fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(e) => {
            run.fail(src, &e);
            return true;
        }
    };
    let step = |dst: &Path, e: &std::io::Error| elevate::transfer_step(how.moving, src, dst, replace, how.verify == Verify::Full, e);
    if md.is_dir() {
        // (as closed as the source from the start, open to its owner so that it can be filled)
        if let Err(e) = std::fs::DirBuilder::new().mode(md.mode() & 0o777 | 0o700).create(&*dst) {
            run.refuse(step(dst, &e), dst, e);
            return true;
        }
        run.step(src);
        let mut entries = Vec::new();
        match std::fs::read_dir(src) {
            Ok(rd) => for e in rd {
                // (an item that could not be read is one that did not arrive: a move must not remove the folder then)
                let e = match e {
                    Ok(e) => e,
                    Err(e) => {
                        run.fail(src, &e);
                        continue;
                    }
                };
                entries.push((e.path(), dst.join(e.file_name())));
            },
            Err(e) => {
                // (whoever may read it brings the whole folder: the empty one just made gives it its place back)
                let step = step(dst, &e).filter(|_| std::fs::remove_dir(&*dst).is_ok());
                run.refuse(step, src, e);
                return true;
            }
        }
        for (child, mut target) in entries {
            // The folder is new, so whatever has the name already is an earlier sibling (issue 5633).
            if let Err(e) = check_arrival(&child, &mut target, None) {
                run.fail(&target, &e);
                continue;
            }
            if !copy_tree(&child, &mut target, None, run, how, copied.as_deref_mut()) {
                return false;
            }
        }
        // The folder's date, as its files keep theirs; last, since every item put in changes it.
        if let (Ok(a), Ok(m)) = (md.accessed(), md.modified()) {
            let times = std::fs::FileTimes::new().set_accessed(a).set_modified(m);
            let _ = std::fs::File::open(&*dst).and_then(|f| f.set_times(times));
        }
        let _ = std::fs::set_permissions(&*dst, std::fs::Permissions::from_mode(md.mode() & 0o7777));
    } else {
        match copy_file(src, dst, replace, run) {
            Ok(true) => run.step(src),
            Ok(false) => return false,
            Err(e) => {
                run.refuse(step(dst, &e), src, e);
                return true;
            }
        }
    }
    if let Some(copied) = copied {
        copied.push(Copied { src: src.to_owned(), dst: dst.clone(), version: SourceVersion::of(&md) });
    }
    true
}

/// Whether `a` and `b` are one item: the same name in the same folder, which a link to that folder (or a second mount of it) gives
/// another path.
fn same_place(a: &Path, b: &Path) -> bool {
    let folder = |p: &Path| p.parent().and_then(|d| std::fs::metadata(d).ok()).map(|m| (m.dev(), m.ino()));
    a == b || (a.file_name() == b.file_name() && folder(a).is_some_and(|f| folder(b) == Some(f)))
}

/// A rename that writes over nothing.
fn rename_to_free(from: &Path, to: &Path) -> std::io::Result<()> {
    match crate::fileops::rename_no_replace(from, to) {
        // (a file system without that call, some FUSE and network ones: a look first is the best there is)
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) => {
            if exists(to) { Err(std::io::ErrorKind::AlreadyExists.into()) } else { std::fs::rename(from, to) }
        }
        other => other,
    }
}

/// The rename of a move, which only works inside one file system.
fn move_into_place(src: &Path, dst: &mut PathBuf, replace: Option<(u64, u64)>) -> std::io::Result<()> {
    #[cfg(test)]
    if OTHER_DISK.get() {
        return Err(std::io::Error::from_raw_os_error(libc::EXDEV));
    }
    into_place(src, src, dst, replace)
}

/// Moves one file to exactly `to` and replaces nothing: a name that is taken is an `AlreadyExists` (the folder organizer, which
/// numbers names itself and asks nobody). To another disk the file is copied under a passing name first; the original goes only
/// when all of the copy is on the disk under its own name, and only if it is still the file that was copied. Whatever fails before
/// that leaves the original where it was and no copy.
pub(crate) fn move_file_to_free(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    let renamed = if OTHER_DISK.get() { Err(std::io::Error::from_raw_os_error(libc::EXDEV)) } else { rename_to_free(from, to) };
    #[cfg(not(test))]
    let renamed = rename_to_free(from, to);
    match renamed {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
        done => return done,
    }
    // (looked at before the copy, which can be long)
    if exists(to) {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    let md = std::fs::symlink_metadata(from)?;
    if !md.is_file() {
        return Err(std::io::Error::other(crate::tr::tr("Dosya değil")));
    }
    let dir = std::fs::File::open(to.parent().unwrap_or(Path::new(".")))?;
    let tracker = Tracker::new(Box::new(|_, _, _| {}), Default::default());
    let mut run = Run { tracker: &tracker, done_items: 0, total_items: 1, done_bytes: 0, total_bytes: md.len(), last_report: None, errors: Vec::new(), refused: Vec::new(), said: Vec::new() };
    let source = std::fs::File::open(from)?;
    let (tmp, part) = create_part(to)?;
    let id = |m: std::fs::Metadata| (m.dev(), m.ino());
    let ours = part.metadata().map(id);
    if let Err(e) = write_part(from, source, part, &md, &mut run).and_then(|_| rename_to_free(&tmp, to)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let gone = check_move_destination(&dir, to)
        // (the new name has to be on the disk as well before the only other copy goes)
        .and_then(|()| reached_the_disk(dir.sync_all()))
        .and_then(|()| SourceVersion::of(&md).remove(from));
    match gone {
        Ok(()) => Ok(()),
        // someone else took the original away meanwhile: the copy is the only one there is now
        Err(_) if !exists(from) => Ok(()),
        Err(e) => {
            // (only the copy made here, not something that took its place)
            if ours.is_ok_and(|ours| std::fs::symlink_metadata(to).map(id).is_ok_and(|now| now == ours)) {
                let _ = std::fs::remove_file(to);
            }
            Err(e)
        }
    }
}

const EXFAT_SUPER_MAGIC: u32 = 0x2011bab0;

// The temporary file was synced before the rename. On exFAT the new directory entry
// can still be lost on unplug (issue 5632). Flush the volume holding the destination
// and check that the final name is still reachable before giving up the source.
fn check_move_destination(dir: &std::fs::File, dst: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the directory stays open and fstatfs initializes fs on success.
    unsafe {
        if libc::fstatfs(dir.as_raw_fd(), fs.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if fs.assume_init().f_type as u32 == EXFAT_SUPER_MAGIC {
            if libc::syncfs(dir.as_raw_fd()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // exFAT's directory fsync also requests a device flush. With syncfs alone
            // an unplug still left just the part on disk after a successful rename (issue 5632).
            dir.sync_all()?;
        }
    }
    std::fs::symlink_metadata(dst)?;
    Ok(())
}

/// An item that was copied and waits to be checked, or, in a move, for its originals to be removed.
struct Waiting {
    src: PathBuf,
    dst: PathBuf,
    /// Children before their folder.
    files: Vec<Copied>,
    /// Everything of it arrived.
    whole: bool,
}

/// The sources whose copy does not match, as the Windows engine finds them: once everything is copied, and in a move before the first
/// original goes. `None`: cancelled. An original of a move that was changed since its copy began is reported here, so that nothing
/// beside it is removed either.
fn check(kind: Transfer, waiting: &mut [Waiting], mode: Verify, run: &mut Run) -> Option<HashSet<PathBuf>> {
    let mut bad = HashSet::new();
    let files = |w: &Waiting| w.files.iter().filter_map(|f| f.version.file.map(|(len, ..)| len)).sum::<u64>();
    let mut progress = Reread { done: 0, total: waiting.iter().map(files).sum::<u64>().max(1), last: None };
    if mode == Verify::Full {
        progress.add(0, run);
    }
    for item in waiting {
        for f in &item.files {
            let Some((len, ..)) = f.version.file else { continue };
            if run.cancelled() {
                return None;
            }
            if kind == Transfer::Move && std::fs::symlink_metadata(&f.src).is_ok_and(|m| SourceVersion::of(&m) != f.version) {
                run.fail(&f.src, &std::io::Error::other("the source changed during the move"));
                item.whole = false;
                continue;
            }
            let before = progress.done;
            let same = matches(kind, &f.src, &f.dst, mode, &mut progress, run).unwrap_or(false);
            // (a comparison that Cancel cut short says nothing about the copy)
            if run.cancelled() {
                return None;
            }
            if !same {
                log::warn!("copy: {} does not match {}", f.dst.display(), f.src.display());
                bad.insert(f.src.clone());
            }
            progress.done = before + len;
        }
    }
    Some(bad)
}

/// How far the check is, in bytes. (By files alone the bar would stand still for as long as one big file takes.)
struct Reread {
    done: u64,
    total: u64,
    last: Option<std::time::Instant>,
}

impl Reread {
    fn add(&mut self, n: u64, run: &Run) {
        self.done += n;
        if self.last.is_none_or(|t| t.elapsed() >= Duration::from_millis(50)) {
            self.last = Some(std::time::Instant::now());
            let part = u128::from(self.done.min(self.total)) * 1000 / u128::from(self.total);
            (run.tracker.on_progress)(1000, part as u32, Some(VERIFYING.to_string()));
        }
    }
}

/// Whether the copy `b` is what `a` is. Quick: the same size and date; where the dates differ (a drive that gives a copy a date of its
/// own, or cannot store this one), the bytes decide, or a move there would keep every original. Full: the same bytes.
fn matches(kind: Transfer, a: &Path, b: &Path, mode: Verify, progress: &mut Reread, run: &Run) -> std::io::Result<bool> {
    let (ma, mb) = (std::fs::symlink_metadata(a)?, std::fs::symlink_metadata(b)?);
    if ma.file_type().is_symlink() {
        return Ok(mb.file_type().is_symlink() && std::fs::read_link(a)? == std::fs::read_link(b)?);
    }
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    if mode == Verify::Quick && same_date(kind, ma.modified()?, mb.modified()?, || on_exfat(b)) {
        return Ok(true);
    }
    same_bytes(a, b, progress, run)
}

/// Whether two dates are one, as far as the copy's file system can keep it: exFAT counts in 10 ms, NTFS and SMB in 100 ns. Any other
/// difference in a move can be somebody's edit (#7400); a copy keeps its original, so there two seconds (FAT) are let pass.
fn same_date(kind: Transfer, a: std::time::SystemTime, b: std::time::SystemTime, exfat: impl FnOnce() -> bool) -> bool {
    let apart = a.duration_since(b).unwrap_or_else(|e| e.duration());
    match kind {
        Transfer::Copy => apart <= Duration::from_secs(2),
        Transfer::Move => apart < Duration::from_nanos(100) || (apart <= Duration::from_millis(10) && exfat()),
    }
}

fn on_exfat(p: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::File::open(p) else { return false };
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the file stays open and fstatfs initializes fs on success.
    unsafe { libc::fstatfs(f.as_raw_fd(), fs.as_mut_ptr()) == 0 && fs.assume_init().f_type as u32 == EXFAT_SUPER_MAGIC }
}

/// Compares the bytes, those of the copy read back from the disk: what was just written is still in memory, and comparing that would
/// say nothing about the disk. The copy was synced when it was written, so its pages are clean and the kernel drops them when asked.
/// (`O_DIRECT` would read past them too, but it wants aligned reads and some file systems refuse it; this works on all of them. One
/// that lives in memory, or that ignores the advice, gives the bytes it has.)
fn same_bytes(a: &Path, b: &Path, progress: &mut Reread, run: &Run) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    // SAFETY: plain calls on a file that stays open; advice that is not taken changes nothing.
    unsafe {
        libc::posix_fadvise(fb.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        libc::posix_fadvise(fb.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL);
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        if run.cancelled() {
            return Ok(false);
        }
        let n = fb.read(&mut bb)?;
        if n == 0 {
            return Ok(fa.read(&mut ba[..1])? == 0);
        }
        match fa.read_exact(&mut ba[..n]) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(e),
        }
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
        progress.add(n as u64, run);
    }
}

/// Notes the items of a move that are only copied, their originals still there: Undo then removes the copies. Taken for moved, they
/// would be moved back onto their own originals.
fn only_copied(waiting: &[Waiting], tracker: &Tracker) {
    for w in waiting.iter().filter(|w| w.whole) {
        tracker.results.lock().unwrap().push((w.src.clone(), w.dst.clone()));
        tracker.copies.lock().unwrap().insert(w.dst.clone());
    }
}

/// Whether a move from `src` into `dir` can be a rename. Asked of the folder `src` is in: on an overlay (a live system, a container) a
/// file can give the number of the disk under it, a folder does not.
fn same_disk(src: &Path, dir: &Path) -> bool {
    #[cfg(test)]
    if OTHER_DISK.get() {
        return false;
    }
    let disk = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
    src.parent().and_then(disk).is_some_and(|d| disk(dir) == Some(d))
}

/// Asks until the copies fit (`short` gives the bytes free while they do not), or the user goes on anyway. `false`: cancelled.
/// WHY: nothing looked at the room, so a copy too big for its disk ran until the disk was full and failed there.
fn settle_room(short: impl Fn() -> Option<u64>, ask: impl Fn(u64) -> NoRoom) -> bool {
    while let Some(free) = short() {
        match ask(free) {
            NoRoom::Retry => {}
            NoRoom::Anyway => return true,
            NoRoom::Cancel => return false,
        }
    }
    true
}

/// The bytes free when `need` of them do not fit into `room` (free, total). A disk with a total of 0 is one that does not say (some
/// network and FUSE mounts).
fn short_of_room(need: u64, room: Option<(u64, u64)>) -> Option<u64> {
    room.filter(|&(free, total)| total != 0 && free < need).map(|(free, _)| free)
}

/// The room on `dir`'s disk, `None` when it is not known or says nothing about what fits: files can take less than their size on a
/// disk that compresses.
fn room_in(dir: &Path) -> Option<(u64, u64)> {
    #[cfg(test)]
    if let Some(room) = ROOM.get() {
        return room;
    }
    (!compresses(dir)).then(|| crate::drives::space_of(dir)).flatten()
}

/// Whether files written into `dir` are compressed by their file system: the folder is marked so (`chattr +c`), or the whole mount.
fn compresses(dir: &Path) -> bool {
    use std::os::fd::AsRawFd;
    const FS_COMPR_FL: libc::c_long = 0x4;
    let mut flags: libc::c_long = 0;
    // SAFETY: the folder stays open, and the call writes no more than the number it is given.
    let marked = std::fs::File::open(dir).is_ok_and(|f| unsafe { libc::ioctl(f.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } == 0) && flags & FS_COMPR_FL != 0;
    marked || std::fs::canonicalize(dir).is_ok_and(|dir| mount_compresses(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(), &dir))
}

/// The same of the mount `dir` is on, by mountinfo's text. (ZFS keeps the setting to itself, and compresses unless told not to.)
fn mount_compresses(mounts: &str, dir: &Path) -> bool {
    let lines = mounts.lines().filter_map(|l| Some((l, crate::devices::parse_mountinfo(l).pop()?)));
    // (of two mounts on one folder the later one is on top)
    let on = lines.filter(|(_, m)| dir.starts_with(&m.point)).max_by_key(|(_, m)| m.point.components().count());
    on.is_some_and(|(line, m)| {
        let option = |o: &str| matches!(o.split_once('=').unwrap_or((o, "")), ("compress" | "compress-force", how) if how != "no" && how != "none");
        m.fstype == "zfs" || line.rsplit(' ').next().unwrap_or_default().split(',').any(option)
    })
}

/// One item to copy or to move: a file, a link, or a whole folder whose name is free.
struct Item {
    src: PathBuf,
    dst: PathBuf,
    /// The file at `dst` that the user agreed to replace (device and inode).
    replace: Option<(u64, u64)>,
    /// That file's size: room it gives back.
    replaced: u64,
}

/// A name that is taken at the destination.
struct Clash {
    /// Its item's place in [`Plan::items`].
    item: usize,
    conflict: Conflict,
    /// What has the name now (device and inode).
    there: (u64, u64),
}

/// What a transfer will do, worked out before anything is written, so that every clash is in the one question.
///
/// WHY: only the items picked were looked at. A folder copied onto one of its name was asked about once, as a folder, and then every
/// file of the same name inside it was written over; where a file met a folder, the whole folder was deleted for good.
#[derive(Default)]
struct Plan {
    items: Vec<Item>,
    clashes: Vec<Clash>,
    /// Folders whose contents go into a folder that is there, parents first. A move removes them once they are empty.
    merged: Vec<(PathBuf, SourceVersion)>,
    /// Folders that could not be listed to their end: what was not listed does not arrive.
    unread: Vec<(PathBuf, std::io::Error)>,
}

impl Plan {
    /// Plans `src` to arrive as `dst`. A folder onto a folder is merged item by item, as in the Windows engine.
    fn visit(&mut self, src: PathBuf, dst: PathBuf, tracker: &Tracker) {
        if tracker.cancel.load(Ordering::Relaxed) {
            return;
        }
        let (Ok(sm), Ok(dm)) = (std::fs::symlink_metadata(&src), std::fs::symlink_metadata(&dst)) else {
            // the name is free (or the source is gone, which its turn reports)
            self.items.push(Item { src, dst, replace: None, replaced: 0 });
            return;
        };
        let id = |m: &std::fs::Metadata| (m.dev(), m.ino());
        // The same item under both names (a hard link, a second mount of the folder): there is nothing to do, and a move that
        // removed the "source" would remove the only one. (Some FUSE file systems number nothing: 0 is no inode.)
        if sm.ino() != 0 && id(&sm) == id(&dm) {
            return;
        }
        if sm.is_dir() && dm.is_dir() {
            let mut names = Vec::new();
            match std::fs::read_dir(&src) {
                Ok(rd) => for e in rd {
                    match e {
                        Ok(e) => names.push(e.file_name()),
                        Err(e) => self.unread.push((src.clone(), e)),
                    }
                },
                Err(e) => self.unread.push((src.clone(), e)),
            }
            // (the order they are asked about in: the file system's own is no order at all)
            names.sort();
            self.merged.push((src.clone(), SourceVersion::of(&sm)));
            for name in names {
                self.visit(src.join(&name), dst.join(&name), tracker);
            }
            return;
        }
        let size = |m: &std::fs::Metadata| if m.is_dir() { 0 } else { m.len() };
        let conflict = Conflict {
            src: src.clone(),
            dst: dst.clone(),
            src_dir: sm.is_dir(),
            dst_dir: dm.is_dir(),
            src_size: size(&sm),
            dst_size: size(&dm),
            src_time: sm.modified().ok(),
            dst_time: dm.modified().ok(),
        };
        self.clashes.push(Clash { item: self.items.len(), conflict, there: id(&dm) });
        self.items.push(Item { src, dst, replace: None, replaced: 0 });
    }

    /// Applies the user's answers, one for each clash.
    fn resolve(&mut self, answers: Vec<Resolve>) {
        // Discard skipped items only once all the answers are applied, so the places stay valid (issue 5636).
        let mut skip = vec![false; self.items.len()];
        for (clash, answer) in std::mem::take(&mut self.clashes).into_iter().zip(answers) {
            let (c, item) = (clash.conflict, &mut self.items[clash.item]);
            match answer {
                Resolve::Skip => skip[clash.item] = true,
                Resolve::Replace if !c.mismatched() => {
                    item.replace = Some(clash.there);
                    item.replaced = c.dst_size;
                }
                // (numbered from there when it is taken as well)
                Resolve::As(name) if plain_name(&name) => item.dst = c.dst.with_file_name(name),
                // a file and a folder cannot replace each other: both are kept, as on Windows
                Resolve::Replace | Resolve::KeepBoth | Resolve::As(_) => {
                    let name = c.dst.file_name().unwrap_or_default().to_string_lossy();
                    item.dst = keep_both_name(c.dst.parent().unwrap_or(Path::new(".")), &name, c.src_dir);
                }
            }
        }
        let mut skipped = skip.into_iter();
        self.items.retain(|_| !skipped.next().unwrap());
    }
}

/// A name that stays in the folder it is given for.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

/// Copy or move `sources` into `dest_dir`. Returns like `fileops::transfer_tracked`.
pub fn transfer(kind: Transfer, sources: &[PathBuf], dest_dir: &Path, tracker: &Tracker) -> anyhow::Result<bool> {
    std::fs::create_dir_all(dest_dir)?;
    // A source inside another source (a folder and something in it, from a search result or on
    // the shelf) is moved with it: left in the list, its turn comes after the folder has taken it
    // away and the move fails with "path not found" (issue 2498).
    let kept;
    let sources = if kind == Transfer::Move {
        // Only an ancestor of this path can cover it (issues 2498 and 5636). Check those few
        // components in the selection instead of visiting every other item.
        let selected: HashSet<&Path> = sources.iter().map(PathBuf::as_path).collect();
        kept = sources.iter().filter(|s| !s.ancestors().skip(1).any(|p| selected.contains(p)))
            .cloned().collect::<Vec<_>>();
        kept.as_slice()
    } else {
        sources
    };
    // what goes where; a copy into its own folder keeps both without asking (Explorer's "- Copy")
    let mut plan = Plan::default();
    for src in sources {
        let Some(name) = tracker.arriving_name(src) else { continue };
        let dst = dest_dir.join(&name);
        // (a folder merged into itself, then removed as moved, would be gone)
        if same_place(src, &dst) {
            if kind == Transfer::Move {
                continue;
            }
            let dst = keep_both_name(dest_dir, &name.to_string_lossy(), src.is_dir());
            plan.items.push(Item { src: src.clone(), dst, replace: None, replaced: 0 });
            continue;
        }
        if is_inside(dest_dir, src) {
            anyhow::bail!("cannot put a folder inside itself: {}", src.display());
        }
        plan.visit(src.clone(), dst, tracker);
    }
    if tracker.cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    // the conflicts in one question (nobody to ask: both are kept, as in the Windows engine)
    if !plan.clashes.is_empty() {
        let list: Vec<Conflict> = plan.clashes.iter().map(|c| c.conflict.clone()).collect();
        let answers = match &tracker.ask {
            Some(ask) => match ask(&list) {
                Some(a) => a,
                None => return Ok(false),
            },
            None => vec![Resolve::KeepBoth; list.len()],
        };
        plan.resolve(answers);
    }

    // Two sources of one name must not end at one path: the second copy would write over the
    // first, and a move then deletes both sources (issue 2536). The first keeps the name; the
    // others are kept beside it, as "Keep both" does.
    // Borrow the final paths from the plan (issue 5636). A scan here did nearly 50 million
    // path comparisons before the first of 10,000 distinct files could be copied.
    let mut taken = HashSet::with_capacity(plan.items.len());
    for Item { src, dst, replace, replaced } in plan.items.iter_mut() {
        if taken.contains(dst.as_path()) {
            let name = dst.file_name().unwrap_or_default().to_string_lossy().into_owned();
            *dst = free_name(dst.parent().unwrap_or(Path::new(".")), &name, src.is_dir(), &taken);
            *replace = None;
            *replaced = 0;
        }
        taken.insert(dst.as_path());
    }
    drop(taken);

    let mut totals = Totals::default();
    let (mut arriving, mut replaced) = (0u64, 0u64);
    for item in &plan.items {
        let before = totals.bytes;
        measure(&item.src, &mut totals);
        // (a move on one disk is a rename: it needs no room)
        if kind == Transfer::Copy || !same_disk(&item.src, dest_dir) {
            arriving += totals.bytes - before;
            replaced += item.replaced;
        }
    }
    let need = arriving.saturating_sub(replaced);
    let ask = |free| tracker.no_room.as_ref().map_or(NoRoom::Anyway, |ask| ask(dest_dir, need, free));
    if !settle_room(|| short_of_room(need, room_in(dest_dir)), ask) {
        return Ok(false);
    }
    let mut run = Run { tracker, done_items: 0, total_items: totals.items, done_bytes: 0, total_bytes: totals.bytes, last_report: None, errors: Vec::new(), refused: Vec::new(), said: Vec::new() };
    tracker.bytes.set(0, totals.bytes);
    (tracker.on_progress)(totals.items.max(1), 0, None);

    for (folder, e) in &plan.unread {
        run.fail(folder, e);
    }

    // the check asked for; a move that copies always makes one, since it removes the originals afterwards
    let mode = match (tracker.verify_mode(), kind) {
        (Verify::Off, Transfer::Move) => Verify::Quick,
        (mode, _) => mode,
    };
    let how = How { moving: kind == Transfer::Move, verify: mode };
    let mut waiting: Vec<Waiting> = Vec::new();
    let mut held: Vec<Held> = Vec::new();
    // (what a cancelled move has copied so far is there, and its originals too)
    let stopped = |waiting: &[Waiting]| {
        if kind == Transfer::Move {
            only_copied(waiting, tracker);
        }
        Ok(false)
    };

    for item in &mut plan.items {
        if run.cancelled() {
            return stopped(&waiting);
        }
        if let Err(e) = check_arrival(&item.src, &mut item.dst, item.replace) {
            run.fail(&item.dst, &e);
            continue;
        }
        let (src, dst) = (&item.src, &mut item.dst);
        if kind == Transfer::Move {
            // The same file system: a rename, at once. A file renamed over a file replaces it in one step on Linux, so a rename that
            // fails leaves the old file as it was.
            match move_into_place(src, dst, item.replace) {
                Ok(()) => {
                    let mut t = Totals::default();
                    measure(dst, &mut t);
                    run.drop_bytes(t.bytes);
                    run.done_items = run.done_items.saturating_add(t.items.saturating_sub(1));
                    run.step(dst);
                    tracker.results.lock().unwrap().push((src.clone(), dst.clone()));
                    continue;
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                Err(e) => {
                    let (n, step) = (run.refused.len(), elevate::transfer_step(true, src, dst, item.replace, false, &e));
                    run.refuse(step, src, e);
                    held.push(Held { src: src.clone(), dst: dst.clone(), steps: n..run.refused.len(), waiting: None });
                    continue;
                }
            }
        }
        // Open before writing so syncfs can report writeback errors from this copy.
        let move_dir = if kind == Transfer::Move {
            let into = dst.parent().unwrap_or(dest_dir);
            match std::fs::File::open(into) {
                Ok(dir) => Some(dir),
                Err(e) => {
                    let (n, step) = (run.refused.len(), elevate::transfer_step(true, src, dst, item.replace, false, &e));
                    run.refuse(step, into, e);
                    held.push(Held { src: src.clone(), dst: dst.clone(), steps: n..run.refused.len(), waiting: None });
                    continue;
                }
            }
        } else {
            None
        };
        let (before, first) = (run.errors.len(), run.refused.len());
        let mut files = Vec::new();
        if !copy_tree(src, dst, item.replace, &mut run, how, (mode != Verify::Off).then_some(&mut files)) {
            return stopped(&waiting);
        }
        // Something of the item failed for good, so a move keeps the originals of all of it: the rest is not taken away as
        // administrator either.
        if kind == Transfer::Move && run.errors.len() != before {
            for r in run.refused.split_off(first) {
                run.fail(&r.path, &r.error);
            }
        }
        let arrived = run.errors.len() == before;
        let mut whole = arrived && run.refused.len() == first;
        if whole && let Some(dir) = move_dir {
            if let Err(e) = check_move_destination(&dir, dst) {
                run.fail(dst, &e);
                whole = false;
            }
        }
        if whole && kind == Transfer::Copy {
            tracker.results.lock().unwrap().push((src.clone(), dst.clone()));
        }
        let steps = first..run.refused.len();
        if arrived && !steps.is_empty() {
            held.push(Held { src: src.clone(), dst: dst.clone(), steps, waiting: (mode != Verify::Off).then_some(waiting.len()) });
        }
        if mode != Verify::Off {
            waiting.push(Waiting { src: src.clone(), dst: dst.clone(), files, whole });
        }
    }
    let act = if kind == Transfer::Move { Act::Move } else { Act::Copy };
    let done = run.elevate(act, dest_dir);
    for h in held {
        // (a refusal that was an error at once has no step here, and its item has not arrived)
        let whole = !h.steps.is_empty() && done[h.steps].iter().all(|d| *d);
        match h.waiting {
            Some(n) if kind == Transfer::Move => waiting[n].whole = whole,
            _ if whole => tracker.results.lock().unwrap().push((h.src, h.dst)),
            _ => {}
        }
    }
    // (a cancel once all is there comes too late, as it always did)
    if !done.is_empty() && run.cancelled() {
        return stopped(&waiting);
    }
    let mut bad = HashSet::new();
    if !waiting.is_empty() {
        // the bytes are all copied: left standing, their count would read as a speed of 0 while the check goes on
        tracker.bytes.set(0, 0);
        match check(kind, &mut waiting, mode, &mut run) {
            Some(found) => bad = found,
            None => return stopped(&waiting),
        }
    }
    let mut held: Vec<Held> = Vec::new();
    if kind == Transfer::Move {
        'items: for (n, item) in waiting.iter().enumerate() {
            if !item.whole {
                continue;
            }
            // one file that does not match keeps its whole item
            if item.files.iter().any(|f| bad.contains(&f.src)) {
                only_copied(std::slice::from_ref(item), tracker);
                continue;
            }
            for (i, f) in item.files.iter().enumerate() {
                if run.cancelled() {
                    // (an item some of whose originals are gone is a moved one: Undo brings them back)
                    if i > 0 {
                        tracker.results.lock().unwrap().push((item.src.clone(), item.dst.clone()));
                    }
                    return stopped(&waiting[n + usize::from(i > 0)..]);
                }
                if let Err(e) = f.version.remove(&f.src) {
                    let first = run.refused.len();
                    if elevate::denied(&e) && elevate::out_of_reach(&f.src) && f.version.remove_step(&f.src).is_some() {
                        // the rest of the item is behind the same door, or is a folder this one is still in
                        for f in &item.files[i..] {
                            let step = f.version.remove_step(&f.src);
                            run.refuse(step, &f.src, std::io::Error::from_raw_os_error(e.raw_os_error().unwrap_or(libc::EACCES)));
                        }
                        held.push(Held { src: item.src.clone(), dst: item.dst.clone(), steps: first..run.refused.len(), waiting: None });
                    } else {
                        run.fail(&f.src, &e);
                    }
                    continue 'items;
                }
            }
            tracker.results.lock().unwrap().push((item.src.clone(), item.dst.clone()));
        }
    }
    // The merged folders the move emptied go too, innermost first; one that still holds something (skipped, failed, or saved there
    // meanwhile) stays with it.
    if kind == Transfer::Move {
        for (folder, version) in plan.merged.iter().rev() {
            match version.remove(folder) {
                // (it holds what only an administrator can remove: its turn comes after that)
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty && !run.refused.is_empty() => {
                    if let Some(step) = version.remove_step(folder) {
                        run.refused.push(Refused { step, path: folder.clone(), error: e, leftover: true });
                    }
                }
                Err(e) if !left_standing(&e) => {
                    let step = version.remove_step(folder).filter(|_| elevate::denied(&e) && elevate::out_of_reach(folder));
                    run.refuse(step, folder, e);
                }
                _ => {}
            }
        }
        let from = run.refused.first().and_then(|r| r.path.parent()).map(Path::to_path_buf).unwrap_or_default();
        let done = run.elevate(Act::RemoveMoved, &from);
        let cancelled = !done.is_empty() && run.cancelled();
        for h in held {
            // (an item some of whose originals are gone is a moved one, as above; a cancelled one that has all of them was only copied)
            if done[h.steps].iter().any(|d| *d) {
                tracker.results.lock().unwrap().push((h.src, h.dst));
            } else if cancelled {
                tracker.copies.lock().unwrap().insert(h.dst.clone());
                tracker.results.lock().unwrap().push((h.src, h.dst));
            }
        }
        if cancelled {
            return Ok(false);
        }
    }
    let mut said = std::mem::take(&mut run.said);
    if !run.errors.is_empty() {
        said.push(format!("{} item(s) failed:\n{}", run.errors.len(), run.errors.join("\n")));
    }
    if !bad.is_empty() {
        let mut names: Vec<_> = bad.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy()).collect();
        names.sort();
        names.truncate(5);
        said.push(format!("{}: {} ({})", crate::tr::tr(NOT_VERIFIED), bad.len(), names.join(", ")));
    }
    anyhow::ensure!(said.is_empty(), "{}", said.join("\n"));
    Ok(true)
}

// ---------------------------------------------------------------------------------------------------------------------
// Delete and trash
// ---------------------------------------------------------------------------------------------------------------------

fn delete_tree(p: &Path, run: &mut Run) -> bool {
    if run.cancelled() {
        return false;
    }
    let md = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                run.fail(p, &e);
            }
            return true;
        }
    };
    if md.is_dir() {
        let (errors, first) = (run.errors.len(), run.refused.len());
        match std::fs::read_dir(p) {
            Ok(rd) => for e in rd.flatten() {
                if !delete_tree(&e.path(), run) {
                    return false;
                }
            },
            // (a folder that cannot be looked into: whoever may, deletes it whole)
            Err(e) => if let Some(step) = elevate::delete_step(p, false, &e) {
                run.refuse(Some(step), p, e);
            },
        }
        if run.refused.len() > first {
            // One step for the folder and all that is left in it, when nothing in it failed for another reason.
            let error = std::io::Error::from_raw_os_error(libc::EACCES);
            if run.errors.len() == errors
                && let Some(step) = elevate::whole_folder_step(p)
            {
                run.refused.truncate(first);
                run.refuse(Some(step), p, error);
            }
        } else if let Err(e) = std::fs::remove_dir(p) {
            run.refuse(elevate::delete_step(p, false, &e), p, e);
        }
    } else if let Err(e) = std::fs::remove_file(p) {
        run.refuse(elevate::delete_step(p, false, &e), p, e);
    } else {
        run.add_bytes(md.len());
    }
    run.step(p);
    true
}

pub fn delete_permanent(paths: &[PathBuf], tracker: &Tracker) -> anyhow::Result<bool> {
    let mut totals = Totals::default();
    for p in paths {
        measure(p, &mut totals);
    }
    let mut run = Run { tracker, done_items: 0, total_items: totals.items, done_bytes: 0, total_bytes: totals.bytes, last_report: None, errors: Vec::new(), refused: Vec::new(), said: Vec::new() };
    for p in paths {
        if !delete_tree(p, &mut run) {
            return Ok(false);
        }
    }
    let from = paths.first().and_then(|p| p.parent()).unwrap_or(Path::new("/"));
    if !run.elevate(Act::Delete, from).is_empty() && run.cancelled() {
        return Ok(false);
    }
    if !run.errors.is_empty() {
        run.said.push(format!("{} item(s) could not be deleted:\n{}", run.errors.len(), run.errors.join("\n")));
        anyhow::bail!("{}", run.said.join("\n"));
    }
    Ok(true)
}

/// Moves `paths` into `trash` (rf-core's freedesktop implementation), reporting each one like
/// [`delete_permanent`] does and remembering where each went in `tracker.results` (the undo record).
pub(crate) fn trash_into(trash: &rf_core::freedesktop_trash::Trashes, paths: &[PathBuf], tracker: &Tracker) -> anyhow::Result<bool> {
    let mut totals = Totals::default();
    for p in paths {
        measure(p, &mut totals);
    }
    let mut run = Run { tracker, done_items: 0, total_items: totals.items, done_bytes: 0, total_bytes: totals.bytes, last_report: None, errors: Vec::new(), refused: Vec::new(), said: Vec::new() };
    tracker.bytes.set(0, totals.bytes);
    (tracker.on_progress)(totals.items.max(1), 0, None);
    for p in paths {
        if run.cancelled() {
            return Ok(false);
        }
        let mut one = Totals::default();
        measure(p, &mut one);
        // one path at a time: the operation can be cancelled between two of them
        match trash.trash(std::slice::from_ref(p)).pop() {
            Some((_, Ok(dest))) => {
                tracker.results.lock().unwrap().push((p.clone(), dest));
                run.done_items = run.done_items.saturating_add(one.items.saturating_sub(1));
                run.add_bytes(one.bytes);
                run.step(p);
            }
            Some((_, Err(e))) => {
                run.refuse(elevate::delete_step(p, true, &e), p, e);
                run.step(p);
            }
            None => {}
        }
    }
    // (deleted for good then, and the question says so; nothing for Undo to bring back)
    let from = paths.first().and_then(|p| p.parent()).unwrap_or(Path::new("/"));
    if !run.elevate(Act::DeleteNotTrash, from).is_empty() && run.cancelled() {
        return Ok(false);
    }
    if !run.errors.is_empty() {
        run.said.push(format!("{} item(s) could not be moved to the trash:\n{}", run.errors.len(), run.errors.join("\n")));
        anyhow::bail!("{}", run.said.join("\n"));
    }
    Ok(true)
}

pub fn delete_tracked(paths: &[PathBuf], permanent: bool, tracker: &Tracker) -> anyhow::Result<bool> {
    if permanent {
        return delete_permanent(paths, tracker);
    }
    trash_into(&crate::recycle::trash(), paths, tracker)
}

#[cfg(test)]
thread_local! {
    /// Set by a test: moves go to another disk, so they copy and remove instead of renaming.
    pub(crate) static OTHER_DISK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by a test: the destination's file system has no links, as FAT and exFAT.
    static NO_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by a test: what the destination's disk says of its room, `(free, total)`.
    static ROOM: std::cell::Cell<Option<Option<(u64, u64)>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn tracker() -> Tracker {
        Tracker::new(Box::new(|_, _, _| {}), Arc::new(Default::default()))
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-linux-ops-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copy_into_same_folder_keeps_both() {
        let d = scratch("same");
        std::fs::write(d.join("a.txt"), b"x").unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[d.join("a.txt")], &d, &t).unwrap());
        assert_eq!(std::fs::read(d.join("a (2).txt")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 5266: Undo of a move that kept both gives the item its own name back.
    #[test]
    fn an_item_arrives_under_the_name_asked_for() {
        let d = scratch("names5266");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("photo (2).jpg"), b"mine").unwrap();
        let t = tracker();
        t.names.lock().unwrap().insert(d.join("photo (2).jpg"), "photo.jpg".into());
        assert!(transfer(Transfer::Move, &[d.join("photo (2).jpg")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/photo.jpg")).unwrap(), b"mine");
        assert!(!d.join("photo (2).jpg").exists() && !d.join("out/photo (2).jpg").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_and_move_a_tree_with_a_link() {
        let d = scratch("tree");
        std::fs::create_dir_all(d.join("src/inner")).unwrap();
        std::fs::write(d.join("src/inner/f"), b"hello").unwrap();
        std::os::unix::fs::symlink("inner/f", d.join("src/link")).unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[d.join("src")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/src/inner/f")).unwrap(), b"hello");
        assert_eq!(std::fs::read_link(d.join("out/src/link")).unwrap(), PathBuf::from("inner/f"));
        assert_eq!(t.results.lock().unwrap().len(), 1);
        std::fs::create_dir(d.join("moved")).unwrap();
        assert!(transfer(Transfer::Move, &[d.join("src")], &d.join("moved"), &tracker()).unwrap());
        assert!(!d.join("src").exists());
        assert!(d.join("moved/src/inner/f").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 1292: a move inside one file system is a rename, so no byte goes through the engine.
    /// Counting them as done at once makes the speed read as gigabytes a second.
    #[test]
    fn a_move_by_rename_reports_no_bytes_arriving_at_once() {
        let d = scratch("rename-bytes");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("big.bin"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Move, &[d.join("big.bin")], &d.join("out"), &t).unwrap());
        assert!(d.join("out/big.bin").exists());
        let (done, total) = t.bytes.get();
        assert_eq!((done, total), (0, 0), "a rename writes nothing: neither the speed nor the bytes left may count it");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The destination is a link to the folder the items are in already.
    #[test]
    fn a_folder_moved_to_where_it_is_through_a_link_stays() {
        let d = scratch("through-link");
        std::fs::create_dir_all(d.join("docs/work")).unwrap();
        std::fs::write(d.join("docs/work/a.txt"), b"mine").unwrap();
        std::os::unix::fs::symlink(d.join("docs"), d.join("link")).unwrap();
        assert!(transfer(Transfer::Move, &[d.join("docs/work")], &d.join("link"), &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("docs/work/a.txt")).unwrap(), b"mine");
        // a copy keeps both, as it does in the folder itself
        assert!(transfer(Transfer::Copy, &[d.join("docs/work")], &d.join("link"), &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("docs/work (2)/a.txt")).unwrap(), b"mine");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn conflicts_are_asked_and_skip_is_kept() {
        let d = scratch("conflict");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| {
            assert_eq!(c.len(), 1);
            Some(vec![Resolve::Skip])
        }));
        assert!(transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_is_not_copied_into_itself_through_a_link() {
        let d = scratch("into-itself");
        std::fs::create_dir_all(d.join("docs/sub")).unwrap();
        std::os::unix::fs::symlink(d.join("docs/sub"), d.join("link")).unwrap();
        assert!(transfer(Transfer::Copy, &[d.join("docs")], &d.join("link"), &tracker()).is_err());
        assert_eq!(std::fs::read_dir(d.join("docs/sub")).unwrap().count(), 0, "nothing was copied");
        // the link itself is a small file: it may go into the folder it leads to
        assert!(transfer(Transfer::Copy, &[d.join("link")], &d.join("docs/sub"), &tracker()).unwrap());
        assert!(d.join("docs/sub/link").is_symlink());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_conflict_kept_under_a_typed_name_leaves_the_old_file() {
        let d = scratch("as");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|_| Some(vec![Resolve::As("b".into())])));
        assert!(transfer(Transfer::Move, &[d.join("a")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"old");
        assert_eq!(std::fs::read(d.join("out/b")).unwrap(), b"new");
        assert!(!d.join("a").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A generated name can itself be the name of a selected file (issue 2536).
    #[test]
    fn keep_both_respects_a_suffix_reserved_earlier_in_the_plan() {
        let d = scratch("planned-suffix");
        for dir in ["left", "right", "out"] {
            std::fs::create_dir(d.join(dir)).unwrap();
        }
        let files = [d.join("left/a.txt"), d.join("left/a (2).txt"), d.join("right/a.txt")];
        for (i, path) in files.iter().enumerate() {
            std::fs::write(path, [i as u8]).unwrap();
        }
        let t = tracker();
        assert!(transfer(Transfer::Copy, &files, &d.join("out"), &t).unwrap());
        for (i, name) in ["a.txt", "a (2).txt", "a (3).txt"].iter().enumerate() {
            assert_eq!(std::fs::read(d.join("out").join(name)).unwrap(), [i as u8]);
        }
        assert_eq!(t.results.lock().unwrap().len(), files.len());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_file_with_a_very_long_name_is_copied() {
        let d = scratch("long");
        std::fs::create_dir(d.join("out")).unwrap();
        for name in ["a".repeat(255), format!("{}.txt", "文".repeat(83))] {
            std::fs::write(d.join(&name), b"x").unwrap();
            transfer(Transfer::Copy, &[d.join(&name)], &d.join("out"), &tracker()).unwrap();
            assert_eq!(std::fs::read(d.join("out").join(&name)).unwrap(), b"x");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_move_keeps_the_source_if_the_destination_disappears_after_copying() {
        let d = scratch("lost-destination");
        let src = d.join("folder");
        let dst = d.join("out/folder");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a"), b"original").unwrap();
        let t = Tracker::new(Box::new(move |total, done, _| {
            if done == total {
                std::fs::remove_dir_all(&dst).unwrap();
            }
        }), Arc::new(Default::default()));
        assert!(on_another_disk(|| transfer(Transfer::Move, std::slice::from_ref(&src), &d.join("out"), &t)).is_err());
        assert_eq!(std::fs::read(src.join("a")).unwrap(), b"original");
        assert!(t.results.lock().unwrap().is_empty());
        assert_eq!(t.failures.lock().unwrap().len(), 1);
        std::fs::remove_dir_all(d).unwrap();
    }

    /// An unplug can leave a part behind. Another copy can also be using one (issue 5632).
    #[test]
    fn retrying_a_copy_preserves_occupied_part_names() {
        let d = scratch("retry-part");
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        let src = d.join("a");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(out.join(".a.rf-part"), b"interrupted").unwrap();
        std::fs::write(out.join(".a.1.rf-part"), b"busy").unwrap();
        let t = tracker();
        assert!(transfer(Transfer::Copy, std::slice::from_ref(&src), &out, &t).unwrap());
        assert_eq!(std::fs::read(out.join("a")).unwrap(), b"new");
        assert_eq!(std::fs::read(out.join(".a.rf-part")).unwrap(), b"interrupted");
        assert_eq!(std::fs::read(out.join(".a.1.rf-part")).unwrap(), b"busy");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 3);
        assert_eq!(*t.results.lock().unwrap(), [(src, out.join("a"))]);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn cancelling_a_retry_removes_only_its_own_part() {
        let d = scratch("cancel-retry");
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        let src = d.join("a");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(out.join("a"), b"previous").unwrap();
        std::os::unix::fs::symlink("a", out.join(".a.rf-part")).unwrap();
        let mut t = tracker();
        let cancel = t.cancel.clone();
        t.on_progress = Box::new(move |_, _, name| {
            if name.is_some() {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        assert!(!transfer(Transfer::Copy, std::slice::from_ref(&src), &out, &t).unwrap());
        assert_eq!(std::fs::read(src).unwrap(), b"new");
        assert_eq!(std::fs::read(out.join("a")).unwrap(), b"previous");
        assert_eq!(std::fs::read_link(out.join(".a.rf-part")).unwrap(), Path::new("a"));
        assert_eq!(std::fs::read_dir(out).unwrap().count(), 2);
        assert!(t.results.lock().unwrap().is_empty());
        std::fs::remove_dir_all(d).unwrap();
    }

    /// A copy that stops half way left its hidden ".rf-part" file behind, which nobody saw taking up the room.
    #[test]
    fn a_copy_that_fails_leaves_no_hidden_file() {
        let d = scratch("leftover");
        std::fs::create_dir(d.join("out")).unwrap();
        // (a file that can be opened, but gives an error when it is read from its start)
        let t = tracker();
        assert!(transfer(Transfer::Copy, &[PathBuf::from("/proc/self/mem")], &d.join("out"), &t).is_err());
        assert_eq!(std::fs::read_dir(d.join("out")).unwrap().count(), 0);
        assert!(t.results.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A move to another disk removes the original after the copy, so a write that failed at the end must not pass for one that worked.
    #[test]
    fn only_a_missing_sync_call_is_let_pass() {
        let says = |code| reached_the_disk(Err(std::io::Error::from_raw_os_error(code)));
        for full_or_broken in [libc::EIO, libc::ENOSPC, libc::EDQUOT] {
            assert_eq!(says(full_or_broken).unwrap_err().raw_os_error(), Some(full_or_broken));
        }
        for no_such_call in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
            assert!(says(no_such_call).is_ok());
        }
        assert!(reached_the_disk(Ok(())).is_ok());
    }

    #[test]
    fn moving_siblings_with_a_common_prefix_keeps_both() {
        let d = scratch("move-prefix");
        std::fs::create_dir_all(d.join("a/inner")).unwrap();
        std::fs::write(d.join("ab"), b"neighbour").unwrap();
        std::fs::write(d.join("a/inner/item"), b"inside").unwrap();
        let items = [d.join("a/inner/item"), d.join("ab"), d.join("a")];
        let t = tracker();
        assert!(transfer(Transfer::Move, &items, &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/ab")).unwrap(), b"neighbour");
        assert_eq!(std::fs::read(d.join("out/a/inner/item")).unwrap(), b"inside");
        assert_eq!(t.results.lock().unwrap().len(), 2);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_private_item_is_private_while_it_is_copied() {
        let d = scratch("private");
        std::fs::create_dir_all(d.join("secret")).unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("secret/key"), vec![1u8; 2 << 20]).unwrap();
        std::fs::set_permissions(d.join("secret/key"), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(d.join("secret"), std::fs::Permissions::from_mode(0o700)).unwrap();
        // the permissions of the folder and of the file being written, as each report finds them
        let seen = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
        let (modes, out) = (seen.clone(), d.join("out/secret"));
        let t = Tracker::new(
            Box::new(move |_, _, _| {
                for p in [out.clone(), out.join(".key.rf-part")] {
                    if let Ok(m) = std::fs::metadata(&p) {
                        modes.lock().unwrap().insert((m.is_dir(), m.mode() & 0o777));
                    }
                }
            }),
            Arc::new(Default::default()),
        );
        // (slow enough that the second piece of the file is reported on its own)
        t.limit.store(8 << 20, Ordering::Relaxed);
        assert!(transfer(Transfer::Copy, &[d.join("secret")], &d.join("out"), &t).unwrap());
        assert_eq!(seen.lock().unwrap().iter().copied().collect::<Vec<_>>(), [(false, 0o600), (true, 0o700)]);
        assert_eq!(std::fs::metadata(d.join("out/secret/key")).unwrap().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn conflict_choices_stay_with_their_files_when_a_row_is_skipped() {
        let d = scratch("mixed-conflicts");
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        let paths: Vec<_> = ["a", "b", "c", "d", "e"].iter().map(|p| d.join(p)).collect();
        for p in &paths { std::fs::write(p, p.file_name().unwrap().as_encoded_bytes()).unwrap(); }
        for name in ["a", "c", "d", "e"] { std::fs::write(out.join(name), b"old").unwrap(); }
        let mut t = tracker();
        t.ask = Some(Box::new(|cs| {
            assert_eq!(cs.len(), 4);
            Some(vec![Resolve::Skip, Resolve::KeepBoth, Resolve::As("renamed".into()), Resolve::Replace])
        }));
        assert!(transfer(Transfer::Copy, &paths, &out, &t).unwrap());
        for name in ["a", "c", "d"] { assert_eq!(std::fs::read(out.join(name)).unwrap(), b"old"); }
        for (name, text) in [("b", "b"), ("c (2)", "c"), ("renamed", "d"), ("e", "e")] {
            assert_eq!(std::fs::read(out.join(name)).unwrap(), text.as_bytes());
        }
        assert_eq!(t.results.lock().unwrap().len(), 4);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_pipe_in_a_folder_does_not_hold_the_copy_up() {
        use std::os::unix::ffi::OsStrExt;
        let d = scratch("pipe");
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("src/a.txt"), b"x").unwrap();
        let pipe = std::ffi::CString::new(d.join("src/pipe").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let (src, out) = (d.join("src"), d.join("out"));
        std::thread::spawn(move || tx.send(transfer(Transfer::Move, &[src], &out, &tracker()).map_err(|e| e.to_string())));
        // (a move inside one file system is a rename, and takes the pipe along)
        assert_eq!(rx.recv_timeout(Duration::from_secs(20)), Ok(Ok(true)));
        let (tx, rx) = std::sync::mpsc::channel();
        let (src, out) = (d.join("out/src"), d.join("copy"));
        std::thread::spawn(move || tx.send(transfer(Transfer::Copy, &[src], &out, &tracker()).map_err(|e| e.to_string())));
        let said = rx.recv_timeout(Duration::from_secs(20)).expect("the copy waits on the pipe").unwrap_err();
        assert!(said.contains("pipe"), "{said}");
        assert_eq!(std::fs::read(d.join("copy/src/a.txt")).unwrap(), b"x", "the rest is copied");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A copied folder got the day it was copied on, though the files in it kept theirs; so did one moved to another drive.
    #[test]
    fn a_copied_folder_keeps_its_date() {
        let d = scratch("folder-date");
        std::fs::create_dir_all(d.join("a/sub")).unwrap();
        std::fs::create_dir_all(d.join("out")).unwrap();
        std::fs::write(d.join("a/sub/f"), b"x").unwrap();
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        let date = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        for p in ["a/sub", "a"] {
            std::fs::File::open(d.join(p)).unwrap().set_modified(old).unwrap();
        }
        assert!(transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &tracker()).unwrap());
        assert_eq!((date(&d.join("out/a")), date(&d.join("out/a/sub"))), (old, old));
        // merged into a folder that is there: that one is not given another's date
        std::fs::write(d.join("a/new"), b"x").unwrap();
        std::fs::File::open(d.join("a")).unwrap().set_modified(old).unwrap();
        assert!(transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &tracker()).unwrap());
        assert!(date(&d.join("out/a")) > old);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn delete_permanent_removes_a_tree() {
        let d = scratch("del");
        std::fs::create_dir_all(d.join("x/y")).unwrap();
        std::fs::write(d.join("x/y/z"), b"1").unwrap();
        assert!(delete_permanent(&[d.join("x")], &tracker()).unwrap());
        assert!(!d.join("x").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn both_are_kept_when_the_name_has_no_room_for_a_number() {
        let d = scratch("long-both");
        for (name, second) in [("a".repeat(240) + ".txt", "a".repeat(240) + " (2).txt"), ("ğ".repeat(125) + ".txt", "ğ".repeat(123) + " (2).txt")] {
            std::fs::write(d.join(&name), b"x").unwrap();
            assert_eq!(keep_both_name(&d, &name, false), d.join(second));
        }
        let long = "b".repeat(255);
        std::fs::create_dir(d.join(&long)).unwrap();
        transfer(Transfer::Copy, &[d.join(&long)], &d, &tracker()).unwrap();
        assert!(d.join("b".repeat(251) + " (2)").is_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Simulate a name becoming occupied after planning, even on a case-sensitive
    /// test filesystem. The real exFAT lookup returns the earlier file via either spelling.
    #[test]
    fn a_late_arrival_is_kept_and_undo_records_the_actual_name() {
        let d = scratch("late-arrival");
        for (kind, name) in [(Transfer::Copy, "copy"), (Transfer::Move, "move")] {
            let out = d.join(name);
            let src = d.join("note.txt");
            std::fs::write(&src, b"second").unwrap();
            let first = out.join("note.txt");
            let t = Tracker::new(Box::new(move |_, done, _| {
                if done == 0 {
                    std::fs::write(&first, b"first").unwrap();
                }
            }), Arc::new(Default::default()));
            assert!(transfer(kind, std::slice::from_ref(&src), &out, &t).unwrap());
            assert_eq!(std::fs::read(out.join("note.txt")).unwrap(), b"first");
            assert_eq!(std::fs::read(out.join("note (2).txt")).unwrap(), b"second");
            assert_eq!(src.exists(), kind == Transfer::Copy);
            assert_eq!(*t.results.lock().unwrap(), vec![(src, out.join("note (2).txt"))]);
        }
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_replace_answer_does_not_apply_to_a_new_occupant() {
        let d = scratch("changed-replacement");
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(d.join("a"), b"mine").unwrap();
        std::fs::write(out.join("a"), b"old").unwrap();
        let path = out.clone();
        let mut t = tracker();
        t.ask = Some(Box::new(move |_| {
            std::fs::rename(path.join("a"), path.join("saved")).unwrap();
            std::fs::write(path.join("a"), b"other").unwrap();
            Some(vec![Resolve::Replace])
        }));
        assert!(transfer(Transfer::Move, &[d.join("a")], &out, &t).unwrap());
        assert_eq!(std::fs::read(out.join("saved")).unwrap(), b"old");
        assert_eq!(std::fs::read(out.join("a")).unwrap(), b"other");
        assert_eq!(std::fs::read(out.join("a (2)")).unwrap(), b"mine");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_move_leaves_files_added_after_the_folder_was_read() {
        let d = scratch("move-new-file");
        let src = d.join("src");
        let dst = d.join("out/src");
        std::fs::create_dir_all(src.join("inner")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("inner/item"), b"copied").unwrap();
        let late = src.join("inner/new");
        let mut t = tracker();
        t.on_progress = Box::new(move |total, done, _| {
            if done == total {
                std::fs::write(&late, b"new work").unwrap();
            }
        });
        let result = on_another_disk(|| transfer(Transfer::Move, std::slice::from_ref(&src), &d.join("out"), &t));
        assert_eq!(std::fs::read(dst.join("inner/item")).unwrap(), b"copied");
        assert_eq!(std::fs::read(src.join("inner/new")).unwrap(), b"new work");
        assert!(result.is_err());
        assert!(t.results.lock().unwrap().is_empty());
        assert_eq!(t.failures.lock().unwrap().len(), 1);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_move_keeps_a_file_saved_again_under_the_same_name() {
        let d = scratch("move-saved");
        let src = d.join("src");
        let dst = d.join("out/src");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("item"), b"old").unwrap();
        let item = src.join("item");
        let saved = d.join("saved");
        std::fs::write(&saved, b"new").unwrap();
        let mut t = tracker();
        t.on_progress = Box::new(move |total, done, _| {
            if done == total {
                std::fs::rename(&saved, &item).unwrap();
            }
        });
        let result = on_another_disk(|| transfer(Transfer::Move, std::slice::from_ref(&src), &d.join("out"), &t));
        assert_eq!(std::fs::read(dst.join("item")).unwrap(), b"old");
        assert_eq!(std::fs::read(src.join("item")).unwrap(), b"new");
        assert!(result.is_err());
        assert!(t.results.lock().unwrap().is_empty());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_move_removes_copied_links_and_empty_folders_from_the_source() {
        let d = scratch("move-links");
        let src = d.join("src");
        let dst = d.join("out/src");
        std::fs::create_dir_all(src.join("inner/empty")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("inner/a"), b"data").unwrap();
        std::fs::hard_link(src.join("inner/a"), src.join("b")).unwrap();
        std::os::unix::fs::symlink("inner/a", src.join("link")).unwrap();
        let t = tracker();
        assert!(on_another_disk(|| transfer(Transfer::Move, std::slice::from_ref(&src), &d.join("out"), &t)).unwrap());
        assert!(!src.exists());
        assert!(dst.join("inner/empty").is_dir());
        assert_eq!(std::fs::read(dst.join("b")).unwrap(), b"data");
        assert_eq!(std::fs::read_link(dst.join("link")).unwrap(), Path::new("inner/a"));
        // (what arrived in the folder that was there, not that folder itself: Undo would take it away)
        assert_eq!(*t.results.lock().unwrap(), ["b", "inner", "link"].map(|n| (src.join(n), dst.join(n))));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_folder_merge_still_replaces_existing_children_and_keeps_unrelated_files() {
        let d = scratch("merge-alias");
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("out/src")).unwrap();
        std::fs::write(d.join("src/a"), b"new").unwrap();
        std::fs::write(d.join("out/src/a"), b"old").unwrap();
        std::fs::write(d.join("out/src/b"), b"other").unwrap();
        let (t, _) = answering(|_| Resolve::Replace);
        assert!(transfer(Transfer::Move, &[d.join("src")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/src/a")).unwrap(), b"new");
        assert_eq!(std::fs::read(d.join("out/src/b")).unwrap(), b"other");
        std::fs::remove_dir_all(d).unwrap();
    }

    /// Issue 2536: two sources of one name must not end at one path. Without a
    /// clash question the second copy wrote over the first.
    #[test]
    fn two_sources_of_one_name_both_arrive() {
        let d = scratch("twice");
        for sub in ["a", "b", "out"] {
            std::fs::create_dir(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("a/report.txt"), b"first").unwrap();
        std::fs::write(d.join("b/report.txt"), b"second").unwrap();
        let sources = [d.join("a/report.txt"), d.join("b/report.txt")];
        assert!(transfer(Transfer::Copy, &sources, &d.join("out"), &tracker()).unwrap());
        assert_eq!(std::fs::read(d.join("out/report.txt")).unwrap(), b"first");
        assert_eq!(std::fs::read(d.join("out/report (2).txt")).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 2536: "Replace" answered for both sources of one name wrote both to
    /// one path, and the move then deleted both sources: one file was lost.
    #[test]
    fn replacing_twice_keeps_the_second_file_beside_the_first() {
        let d = scratch("twice-replace");
        for sub in ["a", "b", "out"] {
            std::fs::create_dir(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("a/report.txt"), b"first").unwrap();
        std::fs::write(d.join("b/report.txt"), b"second").unwrap();
        std::fs::write(d.join("out/report.txt"), b"old").unwrap();
        let mut t = tracker();
        t.ask = Some(Box::new(|c| {
            assert_eq!(c.len(), 2, "one clash for each source");
            Some(vec![Resolve::Replace; c.len()])
        }));
        let sources = [d.join("a/report.txt"), d.join("b/report.txt")];
        assert!(transfer(Transfer::Move, &sources, &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read(d.join("out/report.txt")).unwrap(), b"first");
        assert_eq!(std::fs::read(d.join("out/report (2).txt")).unwrap(), b"second");
        assert!(!d.join("a/report.txt").exists() && !d.join("b/report.txt").exists(), "both sources moved");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A deleted file goes to the freedesktop trash, not away for good, and where it went is
    /// remembered for the undo record (the same as the Recycle Bin on Windows).
    #[test]
    fn trashing_a_file_moves_it_to_the_trash_and_records_it() {
        let d = scratch("trash");
        let trash = rf_core::freedesktop_trash::Trashes::new(Some(rf_core::freedesktop_trash::Trash::new(d.join("Trash"))), Vec::new(), 0);
        let f = d.join("notes.txt");
        std::fs::write(&f, b"hello").unwrap();
        let t = tracker();
        assert!(trash_into(&trash, &[f.clone()], &t).unwrap());
        assert!(!f.exists(), "the deleted file left its folder");
        let items = trash.list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].original_path, f);
        assert_eq!(items[0].deletion_date.len(), 19, "YYYY-MM-DDTHH:MM:SS");
        let results = t.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], (f, items[0].trashed_path.clone()));
        assert!(t.failures.lock().unwrap().is_empty());
        drop(results);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// One path that cannot go does not stop the rest: the failure is recorded in the tracker and
    /// said in the error the app shows, and the file after it is still trashed.
    #[test]
    fn a_file_that_cannot_be_trashed_is_reported_and_the_rest_goes() {
        let d = scratch("trash-fail");
        let trash = rf_core::freedesktop_trash::Trashes::new(Some(rf_core::freedesktop_trash::Trash::new(d.join("Trash"))), Vec::new(), 0);
        let ok = d.join("ok.txt");
        std::fs::write(&ok, b"x").unwrap();
        let missing = d.join("gone.txt");
        let t = tracker();
        let err = trash_into(&trash, &[missing.clone(), ok.clone()], &t).unwrap_err();
        assert!(err.to_string().contains("gone.txt"), "{err}");
        assert!(!ok.exists());
        assert_eq!(t.results.lock().unwrap().len(), 1);
        assert_eq!(t.failures.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Issue 2498: a folder and something inside it (both rows of a search result, or on the
    /// shelf) are moved once. The child goes with its folder; left in the list its turn comes
    /// after the folder has taken it away and the move fails with "path not found".
    #[test]
    fn a_folder_and_a_file_inside_it_are_moved_once() {
        let d = scratch("nested");
        std::fs::create_dir_all(d.join("src/sub")).unwrap();
        std::fs::write(d.join("src/sub/f.txt"), b"x").unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        // the file first and the folder first: either order is one move
        for sources in [[d.join("src/sub/f.txt"), d.join("src")], [d.join("src"), d.join("src/sub/f.txt")]] {
            assert!(transfer(Transfer::Move, &sources, &d.join("out"), &tracker()).unwrap(), "{sources:?}");
            assert_eq!(std::fs::read(d.join("out/src/sub/f.txt")).unwrap(), b"x");
            std::fs::rename(d.join("out/src"), d.join("src")).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A move that fails must not take the file it would have replaced: a file renamed over a
    /// file replaces it in one step on Linux, so the destination is only removed first when it is
    /// of another kind (a folder where a file goes, or the other way).
    #[test]
    fn a_failed_move_keeps_the_file_it_would_have_replaced() {
        let d = scratch("move-fails");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"new").unwrap();
        std::fs::write(d.join("out/a"), b"old").unwrap();
        let src = d.join("a");
        let vanish = src.clone();
        let mut t = tracker();
        // the source is gone by the time the move runs, as when another program deletes it
        t.ask = Some(Box::new(move |_| {
            std::fs::remove_file(&vanish).unwrap();
            Some(vec![Resolve::Replace])
        }));
        assert!(transfer(Transfer::Move, &[src], &d.join("out"), &t).is_err());
        assert_eq!(std::fs::read(d.join("out/a")).unwrap(), b"old", "a failed move leaves the destination as it was");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn progress_reports_total_before_done_and_emits_mid_file_chunks() {
        let d = scratch("progress-order");
        std::fs::create_dir(d.join("out")).unwrap();
        std::fs::write(d.join("a"), b"1").unwrap();
        std::fs::write(d.join("b"), b"2").unwrap();
        let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(u32, u32)>::new()));
        let seen = reports.clone();
        let t = Tracker::new(
            Box::new(move |total, done, _| {
                seen.lock().unwrap().push((total, done));
            }),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert!(transfer(Transfer::Copy, &[d.join("a"), d.join("b")], &d.join("out"), &t).unwrap());
        let reports = reports.lock().unwrap();
        assert_eq!(reports.first().copied(), Some((2, 0)));
        assert_eq!(reports.last().copied(), Some((2, 2)));
        assert!(reports.iter().all(|&(total, done)| total == 2 && done <= total), "{reports:?}");
        drop(reports);

        // A single multi-chunk file must also emit mid-file progress with partial bytes so the
        // speed meter and ETA keep updating while it copies.
        let big = d.join("big.bin");
        let size = (2 << 20) as u64;
        std::fs::write(&big, vec![0xAB; size as usize]).unwrap();
        let bytes = Arc::new(crate::fileops::ByteProgress::default());
        let chunk_reports = Arc::new(std::sync::Mutex::new(Vec::<(u32, u32, Option<String>, (u64, u64))>::new()));
        let seen_chunks = chunk_reports.clone();
        let bytes_read = bytes.clone();
        let mut t2 = Tracker::new(
            Box::new(move |total, done, name| {
                seen_chunks.lock().unwrap().push((total, done, name, bytes_read.get()));
            }),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        t2.bytes = bytes;
        assert!(transfer(Transfer::Copy, &[big], &d.join("out"), &t2).unwrap());
        let chunk_reports = chunk_reports.lock().unwrap();
        assert!(
            chunk_reports.iter().any(|(total, done, name, (bd, bt))| {
                *total == 1 && *done == 0 && name.as_deref() == Some("big.bin") && *bd > 0 && *bd < *bt
            }),
            "expected a mid-file progress report with partial bytes: {chunk_reports:?}"
        );
        assert_eq!(chunk_reports.last().map(|(total, done, _, b)| (*total, *done, *b)), Some((1, 1, (size, size))));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Runs `f` with every move going to "another disk": what is moved is copied first and removed afterwards.
    fn on_another_disk<T>(f: impl FnOnce() -> T) -> T {
        OTHER_DISK.set(true);
        let r = f();
        OTHER_DISK.set(false);
        r
    }

    /// A tracker that notes what it is asked about and answers by the incoming item's name.
    fn answering(answer: impl Fn(&str) -> Resolve + Send + Sync + 'static) -> (Tracker, Arc<std::sync::Mutex<Vec<Conflict>>>) {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let mut t = tracker();
        t.ask = Some(Box::new(move |list| {
            seen.lock().unwrap().extend(list.iter().cloned());
            Some(list.iter().map(|c| answer(&c.src.file_name().unwrap().to_string_lossy())).collect())
        }));
        (t, asked)
    }

    fn put(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn text(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap_or_else(|e| format!("({:?})", e.kind()))
    }

    /// Every path under `d`, folders with a slash at their end.
    fn all_in(d: &Path) -> Vec<String> {
        fn walk(top: &Path, d: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let name = e.path().strip_prefix(top).unwrap().to_string_lossy().into_owned();
                if e.file_type().unwrap().is_dir() {
                    out.push(name + "/");
                    walk(top, &e.path(), out);
                } else {
                    out.push(name);
                }
            }
        }
        let mut out = Vec::new();
        walk(d, d, &mut out);
        out.sort();
        out
    }

    /// Copying a folder onto one of its name asked about the folder only, and then wrote over every file of the same name inside it.
    #[test]
    fn merging_folders_asks_about_every_file_inside_and_follows_each_answer() {
        for (tag, kind, other_disk) in [("copy", Transfer::Copy, false), ("move", Transfer::Move, false), ("move-away", Transfer::Move, true)] {
            let d = scratch(&format!("merge-{tag}"));
            let (src, dst) = (d.join("Photos"), d.join("out/Photos"));
            for name in ["replaced", "skipped", "kept.jpg", "2019/renamed", "2019/new", "new"] {
                put(&src.join(name), "incoming");
            }
            for name in ["replaced", "skipped", "kept.jpg", "2019/renamed", "2019/only there"] {
                put(&dst.join(name), "there");
            }
            let (t, asked) = answering(|name| match name {
                "replaced" => Resolve::Replace,
                "skipped" => Resolve::Skip,
                "renamed" => Resolve::As("typed".into()),
                _ => Resolve::KeepBoth,
            });
            let run = || transfer(kind, std::slice::from_ref(&src), &d.join("out"), &t);
            assert!(if other_disk { on_another_disk(run) } else { run() }.unwrap(), "{tag}");
            let mut names: Vec<_> = asked.lock().unwrap().iter().map(|c| c.dst.strip_prefix(&dst).unwrap().to_string_lossy().into_owned()).collect();
            names.sort();
            assert_eq!(names, ["2019/renamed", "kept.jpg", "replaced", "skipped"], "{tag}: the clashing files are asked about, not the folders");
            let there = [
                ("replaced", "incoming"), ("skipped", "there"), ("kept.jpg", "there"), ("kept (2).jpg", "incoming"), ("new", "incoming"),
                ("2019/renamed", "there"), ("2019/typed", "incoming"), ("2019/new", "incoming"), ("2019/only there", "there"),
            ];
            for (name, want) in there {
                assert_eq!(text(&dst.join(name)), want, "{tag}: {name}");
            }
            assert_eq!(all_in(&dst).len(), there.len() + 1, "{tag}: {:?}", all_in(&dst));
            // a move leaves the skipped file where it was, and the folders it emptied go
            if kind == Transfer::Move {
                assert_eq!(all_in(&src), ["skipped"], "{tag}");
            } else {
                assert_eq!(all_in(&src).len(), 7, "{tag}: a copy keeps every original");
            }
            // Undo takes back what arrived, never the folder that was there before
            let made: Vec<_> = t.results.lock().unwrap().iter().map(|(_, to)| to.clone()).collect();
            assert_eq!(made.len(), 5, "{tag}: {made:?}");
            assert!(made.iter().all(|p| *p != dst && *p != dst.join("2019")), "{tag}: {made:?}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// A file that met a folder of its name deleted the whole folder for good. Neither can take the other's place: both stay.
    #[test]
    fn a_file_never_replaces_a_folder_nor_a_folder_a_file() {
        for (tag, kind, other_disk) in [("copy", Transfer::Copy, false), ("move", Transfer::Move, false), ("move-away", Transfer::Move, true)] {
            let d = scratch(&format!("mismatch-{tag}"));
            let out = d.join("out");
            // inside a merged folder, and among the items picked
            for at in ["Photos/album", "album"] {
                put(&d.join(at), "a file");
                put(&out.join(at).join("inside"), "there");
            }
            for at in ["Photos/notes", "notes"] {
                put(&d.join(at).join("inside"), "incoming");
                put(&out.join(at), "a file there");
            }
            let (t, asked) = answering(|_| Resolve::Replace);
            let run = || transfer(kind, &[d.join("Photos"), d.join("album"), d.join("notes")], &out, &t);
            assert!(if other_disk { on_another_disk(run) } else { run() }.unwrap(), "{tag}");
            assert_eq!(asked.lock().unwrap().len(), 4, "{tag}");
            assert!(asked.lock().unwrap().iter().all(Conflict::mismatched), "{tag}");
            for at in ["Photos", ""] {
                let at = out.join(at);
                assert_eq!(text(&at.join("album/inside")), "there", "{tag}");
                assert_eq!(text(&at.join("album (2)")), "a file", "{tag}");
                assert_eq!(text(&at.join("notes")), "a file there", "{tag}");
                assert_eq!(text(&at.join("notes (2)/inside")), "incoming", "{tag}");
            }
            let left = ["Photos", "album", "notes"].iter().filter(|n| exists(&d.join(n))).count();
            assert_eq!(left, if kind == Transfer::Move { 0 } else { 3 }, "{tag}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn a_cancelled_question_about_a_merge_changes_nothing() {
        for kind in [Transfer::Copy, Transfer::Move] {
            let d = scratch("merge-cancel");
            for (at, words) in [("Photos/a", "incoming"), ("Photos/new", "incoming"), ("out/Photos/a", "there")] {
                put(&d.join(at), words);
            }
            let before = all_in(&d);
            let mut t = tracker();
            t.ask = Some(Box::new(|_| None));
            assert!(!transfer(kind, &[d.join("Photos")], &d.join("out"), &t).unwrap());
            assert_eq!(all_in(&d), before);
            assert_eq!(text(&d.join("out/Photos/a")), "there");
            assert!(t.results.lock().unwrap().is_empty());
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// A link to a folder is not that folder: nothing is written into the place it leads to, and the link is not taken away.
    #[test]
    fn links_inside_a_merge_are_asked_about_as_links() {
        for (tag, kind, other_disk) in [("copy", Transfer::Copy, false), ("move", Transfer::Move, false), ("move-away", Transfer::Move, true)] {
            let d = scratch(&format!("merge-links-{tag}"));
            let (src, dst) = (d.join("Photos"), d.join("out/Photos"));
            put(&d.join("elsewhere/a"), "elsewhere");
            put(&src.join("album/a"), "incoming");
            put(&dst.join("file"), "there");
            std::os::unix::fs::symlink(d.join("elsewhere"), dst.join("album")).unwrap();
            std::os::unix::fs::symlink("gone", src.join("file")).unwrap();
            std::os::unix::fs::symlink("gone too", src.join("link")).unwrap();
            let (t, asked) = answering(|_| Resolve::Replace);
            let run = || transfer(kind, std::slice::from_ref(&src), &d.join("out"), &t);
            assert!(if other_disk { on_another_disk(run) } else { run() }.unwrap(), "{tag}");
            assert_eq!(asked.lock().unwrap().len(), 2, "{tag}");
            assert_eq!(text(&d.join("elsewhere/a")), "elsewhere", "{tag}");
            assert_eq!(std::fs::read_link(dst.join("album")).unwrap(), d.join("elsewhere"), "{tag}");
            assert_eq!(text(&dst.join("album (2)/a")), "incoming", "{tag}");
            assert_eq!(std::fs::read_link(dst.join("file")).unwrap(), Path::new("gone"), "{tag}");
            assert_eq!(std::fs::read_link(dst.join("link")).unwrap(), Path::new("gone too"), "{tag}");
            assert_eq!(src.exists(), kind == Transfer::Copy, "{tag}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn a_merging_move_keeps_an_original_that_could_not_be_copied() {
        use std::os::unix::ffi::OsStrExt;
        let d = scratch("merge-failed");
        let (src, dst) = (d.join("Photos"), d.join("out/Photos"));
        put(&src.join("a"), "incoming");
        put(&src.join("sub/b"), "incoming");
        put(&dst.join("a"), "there");
        // (a pipe cannot be copied)
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        let pipe = std::ffi::CString::new(src.join("sub/pipe").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let (t, _) = answering(|_| Resolve::Replace);
        let said = on_another_disk(|| transfer(Transfer::Move, std::slice::from_ref(&src), &d.join("out"), &t)).unwrap_err().to_string();
        assert!(said.contains("pipe"), "{said}");
        assert_eq!(all_in(&src), ["sub/", "sub/pipe"], "what arrived is gone from here, the rest stays");
        assert_eq!((text(&dst.join("a")), text(&dst.join("sub/b"))), ("incoming".into(), "incoming".into()));
        assert_eq!(t.results.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Two folders of one name merged into a third: "Replace" for both must not write one incoming file over the other.
    #[test]
    fn two_folders_merged_into_one_keep_both_their_files() {
        let d = scratch("merge-two");
        for (at, words) in [("one/Photos/a", "first"), ("two/Photos/a", "second"), ("out/Photos/a", "there")] {
            put(&d.join(at), words);
        }
        let (t, asked) = answering(|_| Resolve::Replace);
        assert!(transfer(Transfer::Move, &[d.join("one/Photos"), d.join("two/Photos")], &d.join("out"), &t).unwrap());
        assert_eq!(asked.lock().unwrap().len(), 2);
        assert_eq!((text(&d.join("out/Photos/a")), text(&d.join("out/Photos/a (2)"))), ("first".into(), "second".into()));
        assert!(!d.join("one/Photos").exists() && !d.join("two/Photos").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The same file under both names (a hard link): as on Windows there is nothing to do, and a move removes nothing.
    #[test]
    fn a_merge_leaves_a_file_alone_that_is_the_same_one_already() {
        let d = scratch("merge-hardlink");
        put(&d.join("Photos/a"), "one file");
        std::fs::create_dir_all(d.join("out/Photos")).unwrap();
        std::fs::hard_link(d.join("Photos/a"), d.join("out/Photos/a")).unwrap();
        let (t, asked) = answering(|_| Resolve::Replace);
        assert!(on_another_disk(|| transfer(Transfer::Move, &[d.join("Photos")], &d.join("out"), &t)).unwrap());
        assert!(asked.lock().unwrap().is_empty() && t.results.lock().unwrap().is_empty());
        assert_eq!((text(&d.join("Photos/a")), text(&d.join("out/Photos/a"))), ("one file".into(), "one file".into()));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A tracker that checks copies by `mode`, and calls `change` once everything is copied and nothing is checked yet.
    fn checking(mode: Verify, change: impl Fn() + Send + Sync + 'static) -> Tracker {
        let changed = std::sync::atomic::AtomicBool::new(false);
        let mut t = tracker();
        t.on_progress = Box::new(move |total, done, _| {
            if done == total && !changed.swap(true, Ordering::Relaxed) {
                change();
            }
        });
        t.set_verify(mode);
        t
    }

    /// Writes `bytes` over a file and gives it the date it had, moved on by `later`.
    fn overwrite(p: &Path, bytes: &[u8], later: Duration) {
        let date = std::fs::metadata(p).unwrap().modified().unwrap();
        std::fs::write(p, bytes).unwrap();
        std::fs::File::options().write(true).open(p).unwrap().set_modified(date + later).unwrap();
    }

    #[test]
    fn good_copies_pass_every_check() {
        for mode in [Verify::Off, Verify::Quick, Verify::Full] {
            for kind in [Transfer::Copy, Transfer::Move] {
                let d = scratch("verify-good");
                put(&d.join("src/sub/empty"), "");
                std::fs::write(d.join("src/big"), (0..2_500_001u32).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
                std::os::unix::fs::symlink("nowhere", d.join("src/link")).unwrap();
                let names = Arc::new(std::sync::Mutex::new(Vec::new()));
                let seen = names.clone();
                let mut t = tracker();
                t.on_progress = Box::new(move |_, _, name| seen.lock().unwrap().extend(name));
                t.set_verify(mode);
                assert!(on_another_disk(|| transfer(kind, &[d.join("src")], &d.join("out"), &t)).unwrap(), "{mode:?} {kind:?}");
                assert_eq!(all_in(&d.join("out/src")), ["big", "link", "sub/", "sub/empty"]);
                assert_eq!(d.join("src").exists(), kind == Transfer::Copy);
                assert_eq!(*t.results.lock().unwrap(), [(d.join("src"), d.join("out/src"))]);
                assert!(t.copies.lock().unwrap().is_empty());
                let shown = names.lock().unwrap().iter().any(|n| n == crate::fastcopy::VERIFYING);
                assert_eq!(shown, mode == Verify::Full, "reading the copies back is shown as such");
                let _ = std::fs::remove_dir_all(&d);
            }
        }
    }

    /// "Verify copies" did nothing here. Quick compares size and date, Full the contents.
    #[test]
    fn a_damaged_copy_is_reported_by_the_check_that_can_see_it() {
        let whole: Vec<u8> = (0..1_500_001u32).map(|i| (i % 251) as u8).collect();
        let mut damaged = whole.clone();
        damaged[1_200_000] ^= 1;
        let cut = whole[..1_000_000].to_vec();
        let (same_date, day) = (Duration::ZERO, Duration::from_secs(86_400));
        for (what, bytes, later, quick, full) in [
            ("one byte is wrong", &damaged, same_date, true, false),
            // (a drive that gives copies a date of its own: the bytes decide)
            ("one byte is wrong, and the date", &damaged, day, false, false),
            ("only the date differs", &whole, day, true, true),
            ("it is cut short", &cut, same_date, false, false),
        ] {
            for (mode, passes) in [(Verify::Off, true), (Verify::Quick, quick), (Verify::Full, full)] {
                let d = scratch("verify-bad");
                std::fs::write(d.join("a.bin"), &whole).unwrap();
                put(&d.join("b.txt"), "fine");
                let (copy, bytes) = (d.join("out/a.bin"), bytes.clone());
                let made = copy.clone();
                let t = checking(mode, move || overwrite(&copy, &bytes, later));
                let r = transfer(Transfer::Copy, &[d.join("a.bin"), d.join("b.txt")], &d.join("out"), &t);
                match r {
                    Ok(done) => assert!(done && passes, "{mode:?} let it pass that {what}"),
                    Err(e) => {
                        assert!(!passes, "{mode:?} refused a copy of which {what}: {e}");
                        assert_eq!(e.to_string(), "Doğrulanamayan dosyalar: 1 (a.bin)");
                    }
                }
                // (the copy stays, as on Windows, and Undo knows of it)
                assert!(made.exists() && d.join("out/b.txt").exists());
                assert_eq!(t.results.lock().unwrap().len(), 2);
                let _ = std::fs::remove_dir_all(&d);
            }
        }
    }

    /// A move to another disk checks its copies whatever the setting is: the originals are removed afterwards.
    #[test]
    fn a_move_keeps_the_original_of_a_copy_that_does_not_match() {
        for mode in [Verify::Off, Verify::Quick, Verify::Full] {
            let d = scratch("verify-move");
            put(&d.join("folder/a"), "original");
            put(&d.join("folder/b"), "original");
            put(&d.join("good"), "original");
            let copy = d.join("out/folder/a");
            let t = checking(mode, move || overwrite(&copy, b"damaged!", Duration::from_secs(1)));
            let said = on_another_disk(|| transfer(Transfer::Move, &[d.join("folder"), d.join("good")], &d.join("out"), &t)).unwrap_err();
            assert_eq!(said.to_string(), "Doğrulanamayan dosyalar: 1 (a)", "{mode:?}");
            assert_eq!((text(&d.join("folder/a")), text(&d.join("folder/b"))), ("original".into(), "original".into()), "{mode:?}");
            assert!(!d.join("good").exists() && d.join("out/good").exists(), "{mode:?}: the one that matches is moved");
            // Undo removes the copy of the folder that stayed instead of moving it back onto it
            assert_eq!(t.results.lock().unwrap().len(), 2);
            assert_eq!(t.copies.lock().unwrap().iter().cloned().collect::<Vec<_>>(), [d.join("out/folder")]);
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn cancelling_the_check_of_a_move_keeps_every_original() {
        let d = scratch("verify-cancel");
        for name in ["a", "b"] {
            put(&d.join(name), "original");
        }
        let mut t = tracker();
        let cancel = t.cancel.clone();
        t.on_progress = Box::new(move |_, _, name| {
            if name.as_deref() == Some(crate::fastcopy::VERIFYING) {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        t.set_verify(Verify::Full);
        assert!(!on_another_disk(|| transfer(Transfer::Move, &[d.join("a"), d.join("b")], &d.join("out"), &t)).unwrap());
        assert_eq!((text(&d.join("a")), text(&d.join("b"))), ("original".into(), "original".into()));
        assert_eq!(t.results.lock().unwrap().len(), 2);
        assert_eq!(t.copies.lock().unwrap().len(), 2, "Undo is told that these are copies only");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A file system that rounds dates must not make every move read its files again, and an edit must not pass for rounding.
    #[test]
    fn only_a_date_the_disk_had_to_round_counts_as_the_same() {
        let at = |ns| std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_nanos(ns);
        let same = |kind, ns, exfat: bool| {
            let (a, b) = (same_date(kind, at(ns), at(0), || exfat), same_date(kind, at(0), at(ns), || exfat));
            assert_eq!(a, b, "whichever is the later one");
            a
        };
        for (ns, copy, moved, moved_to_exfat) in [
            (0, true, true, true),
            (99, true, true, true),
            (100, true, false, true),
            (10_000_000, true, false, true),
            (10_000_001, true, false, false),
            (2_000_000_000, true, false, false),
            (2_000_000_001, false, false, false),
        ] {
            assert_eq!((same(Transfer::Copy, ns, false), same(Transfer::Move, ns, false), same(Transfer::Move, ns, true)), (copy, moved, moved_to_exfat), "{ns} ns apart");
        }
    }

    /// Transfers with so much room, `(free, total)`, on the destination's disk. Gives the result and what was asked: (bytes needed, bytes free).
    fn with_room(room: Option<(u64, u64)>, kind: Transfer, sources: &[PathBuf], out: &Path, answer: impl Fn(usize) -> NoRoom + Send + Sync + 'static) -> (bool, Vec<(u64, u64)>) {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (seen, folder) = (asked.clone(), out.to_path_buf());
        let (mut t, _) = answering(|name| if name.starts_with("skipped") { Resolve::Skip } else { Resolve::Replace });
        t.no_room = Some(Box::new(move |at, need, free| {
            assert_eq!(at, folder);
            let mut seen = seen.lock().unwrap();
            seen.push((need, free));
            answer(seen.len())
        }));
        ROOM.set(Some(room));
        let r = transfer(kind, sources, out, &t);
        ROOM.set(None);
        let asked = asked.lock().unwrap().clone();
        (r.unwrap(), asked)
    }

    #[test]
    fn a_copy_that_does_not_fit_asks_before_anything_is_written() {
        let d = scratch("room");
        let out = d.join("out");
        put(&d.join("folder/a"), "0123456789");
        put(&d.join("folder/sub/b"), "0123456789");
        let src = [d.join("folder")];
        assert_eq!(with_room(Some((19, 100)), Transfer::Copy, &src, &out, |_| NoRoom::Cancel), (false, vec![(20, 19)]));
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "Cancel: nothing is written");
        // "Try again" looks at the disk again
        let made_room = |n| {
            if n == 2 {
                ROOM.set(Some(Some((20, 100))));
            }
            NoRoom::Retry
        };
        assert_eq!(with_room(Some((19, 100)), Transfer::Copy, &src, &out, made_room), (true, vec![(20, 19); 2]));
        assert_eq!(text(&out.join("folder/sub/b")), "0123456789");
        std::fs::remove_dir_all(&out).unwrap();
        assert_eq!(with_room(Some((19, 100)), Transfer::Copy, &src, &out, |_| NoRoom::Anyway), (true, vec![(20, 19)]));
        std::fs::remove_dir_all(&out).unwrap();
        // a move to another disk copies too
        let moved = on_another_disk(|| with_room(Some((19, 100)), Transfer::Move, &src, &out, |_| NoRoom::Cancel));
        assert_eq!(moved, (false, vec![(20, 19)]));
        assert!(d.join("folder/a").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_transfer_that_fits_or_cannot_be_judged_is_not_asked_about() {
        let d = scratch("room-enough");
        let out = d.join("out");
        let never = |_: usize| -> NoRoom { panic!("there is nothing to ask") };
        let fresh = || {
            let _ = std::fs::remove_dir_all(&d);
            for name in ["a", "replaced", "skipped", "folder/a", "folder/skipped"] {
                put(&d.join(name), "0123456789");
            }
            for name in ["replaced", "skipped", "folder/skipped"] {
                put(&out.join(name), "0123456");
            }
        };
        // (free, total): it fits; a network mount that says 0 of 0; a file system that does not say
        for room in [Some((10, 100)), Some((0, 0)), None] {
            fresh();
            assert!(with_room(room, Transfer::Copy, &[d.join("a")], &out, never).0);
        }
        // a skipped file needs no room, and a replaced one gives its own back
        fresh();
        assert!(with_room(Some((3, 100)), Transfer::Copy, &[d.join("replaced"), d.join("skipped")], &out, never).0);
        // a move on one disk copies nothing, into a folder that is there as well
        fresh();
        assert!(with_room(Some((0, 100)), Transfer::Move, &[d.join("a"), d.join("replaced"), d.join("folder")], &out, never).0);
        assert_eq!(all_in(&out), ["a", "folder/", "folder/a", "folder/skipped", "replaced", "skipped"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Files can take less room than their size on such a disk, so a sum of sizes says nothing (Fedora sets its btrfs up like this).
    #[test]
    fn only_a_disk_that_compresses_is_known_as_one() {
        let mounts = "29 1 0:20 / / rw - btrfs /dev/a rw,ssd,subvol=/\n\
            30 29 0:21 / /data rw - btrfs /dev/b rw,compress=zstd:1,ssd\n\
            31 30 0:22 / /data/usb rw - ext4 /dev/c rw\n\
            32 29 0:23 / /my\\040pool rw - zfs pool/a rw,xattr\n\
            33 29 0:24 / /off rw - btrfs /dev/d rw,compress=no\n";
        for (dir, want) in [("/home", false), ("/data", true), ("/data/films", true), ("/data/usb/x", false), ("/my pool/x", true), ("/database", false), ("/off", false)] {
            assert_eq!(mount_compresses(mounts, Path::new(dir)), want, "{dir}");
        }
    }

    /// Another copy to the same folder can end while this one runs: neither saw the other's file when it asked about names.
    #[test]
    fn a_name_taken_while_a_file_is_copied_is_not_written_over() {
        for (kind, replaced) in [(Transfer::Copy, false), (Transfer::Move, false), (Transfer::Copy, true), (Transfer::Move, true)] {
            let d = scratch("late-in-copy");
            put(&d.join("a.txt"), "second");
            let taken = d.join("out/a.txt");
            if replaced {
                put(&taken, "agreed to go");
            }
            let (mut t, _) = answering(|_| Resolve::Replace);
            let other = taken.clone();
            // (the first report with a name comes when the bytes are written, before the file gets its name)
            let done = std::sync::atomic::AtomicBool::new(false);
            t.on_progress = Box::new(move |_, _, name| {
                if name.is_some() && !done.swap(true, Ordering::Relaxed) {
                    let _ = std::fs::rename(&other, other.with_file_name("moved away"));
                    std::fs::write(&other, b"first").unwrap();
                }
            });
            assert!(on_another_disk(|| transfer(kind, &[d.join("a.txt")], &d.join("out"), &t)).unwrap());
            assert_eq!(text(&taken), "first", "{kind:?}, {replaced}");
            assert_eq!(text(&d.join("out/a (2).txt")), "second", "{kind:?}, {replaced}");
            assert_eq!(*t.results.lock().unwrap(), [(d.join("a.txt"), d.join("out/a (2).txt"))], "Undo knows the name it got");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// FAT and exFAT have no links. The file a link was to replace was deleted before the link was tried.
    #[test]
    fn a_link_that_cannot_be_made_leaves_the_file_it_would_replace() {
        let d = scratch("link-replace");
        put(&d.join("out/a"), "there");
        std::os::unix::fs::symlink("target", d.join("a")).unwrap();
        let (t, _) = answering(|_| Resolve::Replace);
        NO_LINKS.set(true);
        let r = transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &t);
        NO_LINKS.set(false);
        assert!(r.is_err());
        assert_eq!(text(&d.join("out/a")), "there");
        assert!(transfer(Transfer::Copy, &[d.join("a")], &d.join("out"), &t).unwrap());
        assert_eq!(std::fs::read_link(d.join("out/a")).unwrap(), Path::new("target"));
        assert_eq!(all_in(&d.join("out")).iter().filter(|n| n.starts_with(".")).count(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    // Refusals an administrator gets past (`elevate.rs`): the "user" of these tests opens the folder when asked, and the helper's own
    // code does the steps.

    use crate::elevate::tests::{asking, set_mode};

    fn is_root() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_copy_into_a_closed_folder_is_done_as_administrator_when_the_user_agrees() {
        if is_root() {
            return;
        }
        let d = scratch("admin-copy");
        put(&d.join("src/in/a.txt"), "a");
        put(&d.join("one.txt"), "one");
        std::fs::create_dir(d.join("closed")).unwrap();
        let (closed, sources) = (d.join("closed"), [d.join("src"), d.join("one.txt")]);
        let open = closed.clone();
        for (yes, mode) in [(false, Verify::Off), (true, Verify::Off), (true, Verify::Full)] {
            set_mode(&closed, 0o555);
            let t = tracker();
            t.set_verify(mode);
            let open = open.clone();
            let answer = move |_: &elevate::Question| {
                set_mode(&open, if yes { 0o755 } else { 0o555 });
                yes
            };
            let (r, asked) = asking(answer, || transfer(Transfer::Copy, &sources, &closed, &t));
            assert_eq!(asked, [elevate::Question { act: Act::Copy, items: vec![closed.join("src"), d.join("one.txt")], folder: closed.clone() }]);
            if !yes {
                // as without the question
                let said = r.unwrap_err().to_string();
                assert!(said.starts_with("2 item(s) failed:") && said.contains("Permission denied"), "{said}");
                assert!(t.results.lock().unwrap().is_empty() && all_in(&closed).is_empty());
                assert_eq!(t.failures.lock().unwrap().iter().map(|f| f.0).collect::<Vec<_>>(), [libc::EACCES; 2]);
                continue;
            }
            assert!(r.unwrap());
            assert_eq!((text(&closed.join("src/in/a.txt")), text(&closed.join("one.txt"))), ("a".into(), "one".into()));
            // Undo knows of them
            let pairs: Vec<_> = sources.iter().map(|s| (s.clone(), closed.join(s.file_name().unwrap()))).collect();
            assert_eq!(*t.results.lock().unwrap(), pairs);
            std::fs::remove_dir_all(closed.join("src")).unwrap();
            std::fs::remove_file(closed.join("one.txt")).unwrap();
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_brought_by_the_administrator_and_the_rest_by_the_user() {
        if is_root() {
            return;
        }
        let d = scratch("admin-unread");
        put(&d.join("src/open.txt"), "open");
        put(&d.join("src/secret/s.txt"), "s");
        std::fs::create_dir(d.join("out")).unwrap();
        for yes in [false, true] {
            set_mode(&d.join("src/secret"), 0o000);
            let t = tracker();
            let secret = d.join("src/secret");
            let answer = move |_: &elevate::Question| {
                set_mode(&secret, 0o700);
                yes
            };
            let (r, asked) = asking(answer, || transfer(Transfer::Copy, &[d.join("src")], &d.join("out"), &t));
            assert_eq!(asked[0].items, [d.join("src/secret")]);
            assert_eq!(r.is_ok(), yes);
            assert_eq!(t.results.lock().unwrap().len(), usize::from(yes));
            assert_eq!(text(&d.join("out/src/open.txt")), "open");
            assert_eq!(d.join("out/src/secret").exists(), yes, "no empty folder in the place of what did not come");
            std::fs::remove_dir_all(d.join("out/src")).unwrap();
        }
        set_mode(&d.join("src/secret"), 0o700);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_refused_move_is_done_as_administrator_on_one_disk_and_between_two() {
        if is_root() {
            return;
        }
        for other_disk in [false, true] {
            let d = scratch("admin-move");
            put(&d.join("closed/dir/a.txt"), "a");
            put(&d.join("closed/f.txt"), "f");
            std::fs::create_dir(d.join("out")).unwrap();
            let closed = d.join("closed");
            let sources = [closed.join("dir"), closed.join("f.txt")];
            let go = |yes: bool| {
                set_mode(&closed.join("dir"), 0o555);
                set_mode(&closed, 0o555);
                let (t, open) = (tracker(), closed.clone());
                let answer = move |_: &elevate::Question| {
                    if yes {
                        set_mode(&open, 0o755);
                        set_mode(&open.join("dir"), 0o755);
                    }
                    yes
                };
                let work = || transfer(Transfer::Move, &sources, &d.join("out"), &t);
                let (r, asked) = asking(answer, || if other_disk { on_another_disk(work) } else { work() });
                (r, asked, t.results.lock().unwrap().clone())
            };
            let (r, asked, pairs) = go(false);
            assert!(r.unwrap_err().to_string().contains("Permission denied"));
            assert_eq!(asked.len(), 1);
            assert_eq!(asked[0].act, if other_disk { Act::RemoveMoved } else { Act::Move });
            assert_eq!(asked[0].items, sources);
            assert!(pairs.is_empty() && closed.join("dir/a.txt").exists() && closed.join("f.txt").exists());
            for left in all_in(&d.join("out")) {
                set_mode(&d.join("out").join(&left), 0o755);
            }
            std::fs::remove_dir_all(d.join("out")).unwrap();
            std::fs::create_dir(d.join("out")).unwrap();
            let (r, asked, pairs) = go(true);
            assert!(r.unwrap(), "{asked:?}");
            assert_eq!(pairs, [(sources[0].clone(), d.join("out/dir")), (sources[1].clone(), d.join("out/f.txt"))]);
            assert_eq!((text(&d.join("out/dir/a.txt")), text(&d.join("out/f.txt"))), ("a".into(), "f".into()));
            assert!(all_in(&closed).is_empty());
            set_mode(&d.join("out/dir"), 0o755);
            std::fs::remove_dir_all(&d).unwrap();
        }
    }

    #[test]
    fn a_move_to_a_closed_folder_on_another_disk_takes_the_originals_along() {
        if is_root() {
            return;
        }
        let d = scratch("admin-move-into");
        put(&d.join("dir/a.txt"), "a");
        std::fs::create_dir(d.join("closed")).unwrap();
        set_mode(&d.join("closed"), 0o555);
        let (t, open) = (tracker(), d.join("closed"));
        let answer = move |_: &elevate::Question| {
            set_mode(&open, 0o755);
            true
        };
        let work = || transfer(Transfer::Move, &[d.join("dir")], &d.join("closed"), &t);
        let (r, asked) = asking(answer, || on_another_disk(work));
        assert!(r.unwrap());
        assert_eq!(asked.iter().map(|q| q.act).collect::<Vec<_>>(), [Act::Move], "one question");
        assert_eq!(text(&d.join("closed/dir/a.txt")), "a");
        assert!(!d.join("dir").exists());
        assert_eq!(*t.results.lock().unwrap(), [(d.join("dir"), d.join("closed/dir"))]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_merging_move_out_of_a_closed_folder_leaves_no_empty_folder_behind() {
        if is_root() {
            return;
        }
        let d = scratch("admin-merge");
        put(&d.join("closed/m/a.txt"), "a");
        put(&d.join("out/m/b.txt"), "b");
        let closed = d.join("closed");
        set_mode(&closed.join("m"), 0o555);
        let (t, open) = (tracker(), closed.join("m"));
        let answer = move |_: &elevate::Question| {
            set_mode(&open, 0o755);
            true
        };
        let work = || transfer(Transfer::Move, &[closed.join("m")], &d.join("out"), &t);
        let (r, asked) = asking(answer, || on_another_disk(work));
        assert!(r.unwrap());
        assert_eq!(asked.len(), 1);
        assert_eq!(all_in(&d.join("out/m")), ["a.txt", "b.txt"]);
        assert!(!closed.join("m").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_refused_delete_is_done_as_administrator_with_one_step_for_a_folder() {
        if is_root() {
            return;
        }
        let d = scratch("admin-delete");
        let closed = d.join("closed");
        for yes in [false, true] {
            put(&closed.join("dir/a.txt"), "a");
            put(&closed.join("dir/sub/b.txt"), "b");
            put(&d.join("mine.txt"), "mine");
            for p in ["dir/sub", "dir", ""] {
                set_mode(&closed.join(p), 0o555);
            }
            let (t, open) = (tracker(), closed.clone());
            let answer = move |_: &elevate::Question| {
                for p in ["", "dir", "dir/sub"] {
                    set_mode(&open.join(p), 0o755);
                }
                yes
            };
            let (r, asked) = asking(answer, || delete_permanent(&[closed.join("dir"), d.join("mine.txt")], &t));
            assert_eq!(asked, [elevate::Question { act: Act::Delete, items: vec![closed.join("dir")], folder: closed.clone() }]);
            assert!(!d.join("mine.txt").exists(), "what the user may delete is gone before the question");
            assert_eq!(closed.join("dir/sub/b.txt").exists(), !yes);
            match r {
                Ok(done) => assert!(done && yes && !closed.join("dir").exists()),
                Err(e) => assert!(!yes && e.to_string().contains("Permission denied"), "{e}"),
            }
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn what_cannot_go_to_the_trash_is_deleted_for_good_only_after_that_question() {
        if is_root() {
            return;
        }
        let d = scratch("admin-trash");
        let closed = d.join("closed");
        put(&closed.join("a.txt"), "a");
        let trash = rf_core::freedesktop_trash::Trashes::new(Some(rf_core::freedesktop_trash::Trash::new(d.join("Trash"))), Vec::new(), 0);
        for yes in [false, true] {
            put(&d.join("mine.txt"), "mine");
            set_mode(&closed, 0o555);
            let (t, open) = (tracker(), closed.clone());
            let answer = move |_: &elevate::Question| {
                set_mode(&open, 0o755);
                yes
            };
            let (r, asked) = asking(answer, || trash_into(&trash, &[closed.join("a.txt"), d.join("mine.txt")], &t));
            assert_eq!(asked, [elevate::Question { act: Act::DeleteNotTrash, items: vec![closed.join("a.txt")], folder: closed.clone() }]);
            assert_eq!((r.is_ok(), closed.join("a.txt").exists()), (yes, !yes));
            let pairs = t.results.lock().unwrap().clone();
            assert_eq!(pairs.iter().map(|p| p.0.clone()).collect::<Vec<_>>(), [d.join("mine.txt")], "Undo brings back only what is in the trash");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
