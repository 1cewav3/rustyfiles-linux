//! The part that runs as root: this program started once more by `pkexec` with [`ARG`], for one job, after the user has given an
//! administrator's password. No setuid file, no service, nothing kept: it reads the job from its stdin, does those steps, says how
//! each went on its stdout and ends. It opens no window, reads no setting, runs no program and uses no environment but `PKEXEC_UID`.
//!
//! WHY IT DOES NOT CALL `ops.rs`: that engine works by paths, which is right for a process that can do no more than its user. For
//! root a path is a way in: whoever may write to a folder on the way can put a link there between the look and the act ("delete
//! /home/other/x" then empties /etc). So everything here is done from opened folders (the `*at` calls), never through a link, and
//! only on the very items (device and inode) the user's process saw. What it shares with the engine is the result: a file is written
//! under a passing name and renamed, a name that is taken is never written over, a move removes only what it has copied.
//!
//! WHO OWNS WHAT IS MADE:
//! - in a folder of the user who asked (a copy out of /root into the home folder): the user, as if the engine had made it;
//! - anywhere else: root, as `sudo cp` leaves it, and not writable to others (the usual umask) whatever the source allowed;
//! - a file that replaces one takes over that one's owner and rights (`sudo cp` writes into the old file): /etc/shadow does not become
//!   readable because the new text came from a file that was;
//! - what is moved by renaming keeps its owner, as with `sudo mv`.
//!
//! The setuid, setgid and sticky bits are never copied: a harmless setuid file of the user's would become one of root's.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{Error, Read, Result, Seek, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::job::{Answer, Id, Place, Step, read_job, write_answer};

/// The argument that makes the program this helper. The policy file (`packaging/linux/com.rustyfiles.linux.policy`) names it too.
pub const ARG: &str = "--elevated-helper";

/// The exit codes of a helper that refused (`pkexec` itself ends with 126 and 127).
pub mod exit {
    pub const NOT_ROOT: i32 = 10;
    pub const NOT_ASKED: i32 = 11;
    pub const NO_PIPE: i32 = 12;
    pub const BAD_JOB: i32 = 13;
}

/// The user who asked, whom `pkexec` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Who {
    pub uid: u32,
    pub gid: u32,
}

/// The whole life of the helper; the exit code. `args`: what follows [`ARG`] (nothing, or it is not the app that asks).
pub fn main(args: &[std::ffi::OsString]) -> i32 {
    let (euid, uid) = unsafe { (libc::geteuid(), libc::getuid()) };
    let (stdin, stdout) = unsafe { (BorrowedFd::borrow_raw(0), BorrowedFd::borrow_raw(1)) };
    let asked = std::env::var_os("PKEXEC_UID");
    let uid = match who_asked((euid, uid), asked.as_deref(), &[stdin, stdout]) {
        Ok(uid) if args.is_empty() => uid,
        Ok(_) => return exit::BAD_JOB,
        Err(code) => {
            // (somebody typed it: say why nothing happens)
            eprintln!("rustyfiles: this helper is only for the app itself, which starts it through pkexec");
            return code;
        }
    };
    unsafe { libc::umask(0o022) };
    let who = Who { uid, gid: group_of(uid) };
    let (Ok(input), Ok(mut out)) = (stdin.try_clone_to_owned().map(File::from), stdout.try_clone_to_owned().map(File::from)) else { return exit::NO_PIPE };
    let mut job = input;
    if write_answer(&mut out, &Answer::Started).is_err() {
        return exit::NO_PIPE;
    }
    let steps = match read_job(&mut job) {
        Ok(steps) => steps,
        Err(e) => {
            eprintln!("rustyfiles: the job was refused: {e}");
            return exit::BAD_JOB;
        }
    };
    let cancel = Arc::new(AtomicBool::new(false));
    // The app cannot send a signal to a process of root's: it closes the pipe to stop it, and so does its own end.
    let stop = cancel.clone();
    std::thread::spawn(move || {
        let _ = job.read(&mut [0]);
        stop.store(true, Ordering::Relaxed);
    });
    carry_out(&steps, who, &mut out, &cancel);
    0
}

/// The user this helper works for, or the exit code of its refusal: it must be root, started by `pkexec` for a user, and talk through
/// pipes only that user (or root) can have made. A file on the disk, a terminal, a socket or a link to anything is no job.
fn who_asked((euid, uid): (u32, u32), pkexec_uid: Option<&OsStr>, pipes: &[BorrowedFd]) -> std::result::Result<u32, i32> {
    if euid != 0 || uid != 0 {
        return Err(exit::NOT_ROOT);
    }
    let digits = pkexec_uid.and_then(OsStr::to_str).filter(|s| s.bytes().all(|b| b.is_ascii_digit()));
    let asked = digits.and_then(|s| s.parse::<u32>().ok()).filter(|&u| u != 0 && u != u32::MAX).ok_or(exit::NOT_ASKED)?;
    for pipe in pipes {
        let md = pipe.try_clone_to_owned().and_then(|f| File::from(f).metadata()).map_err(|_| exit::NO_PIPE)?;
        if !md.file_type().is_fifo() || md.uid() != asked || md.mode() & 0o022 != 0 {
            return Err(exit::NO_PIPE);
        }
    }
    Ok(asked)
}

/// The user's own group, from the system's list of users; no change of group (`-1`) when it has none.
fn group_of(uid: u32) -> u32 {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut text = vec![0u8; 64 << 10];
    // SAFETY: every pointer is to a buffer that lives through the call, with its length; `entry` is read only when it was filled.
    unsafe {
        let done = libc::getpwuid_r(uid, entry.as_mut_ptr(), text.as_mut_ptr().cast(), text.len(), &mut found);
        if done == 0 && !found.is_null() { entry.assume_init().pw_gid } else { u32::MAX }
    }
}

fn os(code: i32) -> Error {
    Error::from_raw_os_error(code)
}

fn done(rc: libc::c_int) -> Result<()> {
    if rc == 0 { Ok(()) } else { Err(Error::last_os_error()) }
}

fn c(name: &OsStr) -> Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| os(libc::EINVAL))
}

fn os_str(name: &CStr) -> &OsStr {
    OsStr::from_bytes(name.to_bytes())
}

fn open_at(dir: &File, name: &CStr, flags: i32, mode: u32) -> Result<File> {
    // SAFETY: the folder and the name live through the call; the new descriptor is ours alone.
    unsafe {
        let fd = libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC | libc::O_NOFOLLOW, mode);
        if fd < 0 { Err(Error::last_os_error()) } else { Ok(File::from_raw_fd(fd)) }
    }
}

fn open_folder_at(dir: &File, name: &CStr) -> Result<File> {
    open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
}

/// What has the name now, itself when it is a link.
fn look(dir: &File, name: &CStr) -> Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::uninit();
    // SAFETY: filled by the call when it succeeds, and only read then.
    unsafe {
        done(libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW))?;
        Ok(st.assume_init())
    }
}

fn id(st: &libc::stat) -> Id {
    (st.st_dev as u64, st.st_ino as u64)
}

fn is(st: &libc::stat, kind: libc::mode_t) -> bool {
    st.st_mode & libc::S_IFMT == kind
}

fn unlink(dir: &File, name: &CStr, folder: bool) -> Result<()> {
    done(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), if folder { libc::AT_REMOVEDIR } else { 0 }) })
}

/// The names in an opened folder.
fn names(dir: &File) -> Result<Vec<CString>> {
    let mut out = Vec::new();
    // (opened anew: reading moves the place in the folder, which every copy of a descriptor shares)
    let fd = open_folder_at(dir, c".")?.into_raw_fd();
    // SAFETY: the stream owns the descriptor and closes it; an entry is read before the next call.
    unsafe {
        let stream = libc::fdopendir(fd);
        if stream.is_null() {
            let e = Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        loop {
            *libc::__errno_location() = 0;
            let entry = libc::readdir(stream);
            if entry.is_null() {
                let code = *libc::__errno_location();
                libc::closedir(stream);
                return if code == 0 { Ok(out) } else { Err(os(code)) };
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr());
            if name != c"." && name != c".." {
                out.push(name.to_owned());
            }
        }
    }
}

/// Opens the folder of `p`, which must be the one the user's process saw under that path.
fn open_place(p: &Place) -> Result<(File, CString)> {
    let folder = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(&p.folder)?;
    let md = folder.metadata()?;
    if (md.dev(), md.ino()) != p.folder_id {
        return Err(os(libc::ESTALE));
    }
    Ok((folder, c(&p.name)?))
}

pub(super) const KEPT: [&str; 21] =
    ["bin", "boot", "dev", "etc", "home", "lib", "lib32", "lib64", "libx32", "media", "mnt", "nix", "opt", "proc", "root", "run", "sbin", "srv", "sys", "usr", "var"];

/// [`KEPT`]: the folders a system cannot be without, right under `/`: not deleted and not moved away, whatever the job says. (Asked of the
/// folder itself, so no other path to it gets around this.)
fn holds_up_the_system(folder: &File, name: &CStr) -> bool {
    let root = |a: std::fs::Metadata| std::fs::metadata("/").is_ok_and(|b| (a.dev(), a.ino()) == (b.dev(), b.ino()));
    KEPT.iter().any(|k| k.as_bytes() == name.to_bytes()) && folder.metadata().is_ok_and(root)
}

/// A file system without owners or rights (FAT, some network ones) refuses to set them: the copy is there all the same.
fn where_there_are_rights(r: Result<()>) -> Result<()> {
    match r {
        Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) => Ok(()),
        other => other,
    }
}

/// Whom something new belongs to (see the top): the user, or nobody but the one who makes it (`None`: root).
type Owner = Option<(u32, u32)>;

fn owner_in(folder: &std::fs::Metadata, who: Who) -> Owner {
    // (in a folder that hands its group on, setgid, the group is right already)
    (folder.uid() == who.uid).then(|| (who.uid, if folder.mode() & libc::S_ISGID != 0 { u32::MAX } else { who.gid }))
}

fn rights(of: u32, owner: Owner) -> u32 {
    if owner.is_some() { of & 0o777 } else { of & 0o777 & !0o022 }
}

fn give(f: &File, owner: Owner) -> Result<()> {
    let Some((uid, gid)) = owner else { return Ok(()) };
    where_there_are_rights(done(unsafe { libc::fchown(f.as_raw_fd(), uid, gid) }))
}

fn allow(f: &File, mode: u32) -> Result<()> {
    where_there_are_rights(done(unsafe { libc::fchmod(f.as_raw_fd(), mode as libc::mode_t) }))
}

/// Something that was copied, as it was then: what a move between two disks may remove.
struct Copied {
    name: CString,
    item: Id,
    /// Length and time; `None` for a folder.
    file: Option<(u64, i64, i64)>,
    inside: Vec<Copied>,
}

fn file_mark(st: &libc::stat) -> Option<(u64, i64, i64)> {
    (!is(st, libc::S_IFDIR)).then_some((st.st_size as u64, st.st_mtime as i64, st.st_mtime_nsec as i64))
}

/// Where a copy goes: the opened folder, the name in it, and whose it will be.
struct Target<'a> {
    folder: &'a File,
    name: &'a CStr,
    owner: Owner,
}

struct Work<'a> {
    out: &'a mut dyn Write,
    cancel: &'a AtomicBool,
    step: u32,
    /// Something of this step was not done.
    failed: bool,
    bytes: u64,
    told: Instant,
}

/// Does the steps one after the other; one that fails does not stop the next, as in the engine.
pub(super) fn carry_out(steps: &[Step], who: Who, out: &mut dyn Write, cancel: &AtomicBool) {
    let mut w = Work { out, cancel, step: 0, failed: false, bytes: 0, told: Instant::now() };
    for (n, step) in steps.iter().enumerate() {
        if w.stopped() {
            break;
        }
        (w.step, w.failed) = (n as u32, false);
        w.one(step, who);
        let ok = !w.failed && !w.stopped();
        w.say(&Answer::Step { step: n as u32, ok });
    }
    w.say(&Answer::End);
}

impl Work<'_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn say(&mut self, a: &Answer) {
        // (nobody listens any more: the app is gone, and nobody would hear of what is done from here on)
        if write_answer(self.out, a).is_err() {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn fail(&mut self, path: &Path, e: &Error) {
        self.failed = true;
        self.say(&Answer::Failed { step: self.step, errno: e.raw_os_error().unwrap_or(libc::EIO), path: path.to_path_buf() });
    }

    fn copied(&mut self, n: u64, path: &Path) {
        self.bytes += n;
        if self.told.elapsed() >= Duration::from_millis(100) {
            self.told = Instant::now();
            let bytes = std::mem::take(&mut self.bytes);
            self.say(&Answer::Progress { bytes, path: path.to_path_buf() });
        }
    }

    fn one(&mut self, step: &Step, who: Who) {
        let (shown, r) = match step {
            Step::Copy { from, item, to, replace, verify } => (from, self.copy_step(from, *item, to, *replace, *verify, who).map(|_| ())),
            Step::Move { from, item, to, replace } => (from, self.move_step(from, *item, to, *replace, who)),
            Step::Delete { at, item } => (at, self.delete_step(at, *item)),
            Step::RemoveMoved { at, item, file } => (at, open_place(at).and_then(|(folder, name)| {
                self.remove_copied(&folder, &Copied { name, item: *item, file: *file, inside: Vec::new() }, &at.path());
                Ok(())
            })),
            Step::NewFolder { at } => (at, new_folder(at, who)),
            Step::NewFile { at } => (at, new_file(at, who)),
        };
        if let Err(e) = r {
            self.fail(&shown.path(), &e);
        }
        if self.bytes > 0 {
            let bytes = std::mem::take(&mut self.bytes);
            self.say(&Answer::Progress { bytes, path: shown.path() });
        }
    }

    fn copy_step(&mut self, from: &Place, item: Id, to: &Place, replace: Option<Id>, verify: bool, who: Who) -> Result<Option<Copied>> {
        let ((source, name), (folder, to_name)) = (open_place(from)?, open_place(to)?);
        let target = Target { folder: &folder, name: &to_name, owner: owner_in(&folder.metadata()?, who) };
        Ok(self.copy(&source, &name, &from.path(), Some(item), &target, replace, verify))
    }

    fn move_step(&mut self, from: &Place, item: Id, to: &Place, replace: Option<Id>, who: Who) -> Result<()> {
        let ((source, name), (folder, to_name)) = (open_place(from)?, open_place(to)?);
        if id(&look(&source, &name)?) != item {
            return Err(os(libc::ESTALE));
        }
        if holds_up_the_system(&source, &name) {
            return Err(os(libc::EPERM));
        }
        match put(&source, &name, &folder, &to_name, replace) {
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
            other => return other,
        }
        let target = Target { folder: &folder, name: &to_name, owner: owner_in(&folder.metadata()?, who) };
        // (the original goes only when every part of it has arrived)
        if let Some(copied) = self.copy(&source, &name, &from.path(), Some(item), &target, replace, false) {
            self.remove_copied(&source, &copied, &from.path());
        }
        Ok(())
    }

    fn delete_step(&mut self, at: &Place, item: Id) -> Result<()> {
        let (folder, name) = open_place(at)?;
        if holds_up_the_system(&folder, &name) {
            return Err(os(libc::EPERM));
        }
        self.delete(&folder, &name, &at.path(), Some(item));
        Ok(())
    }

    /// Copies `name` and all in it. `None`: something of it did not arrive (told already), or the job was stopped.
    #[allow(clippy::too_many_arguments)]
    fn copy(&mut self, from: &File, name: &CStr, shown: &Path, item: Option<Id>, to: &Target, replace: Option<Id>, verify: bool) -> Option<Copied> {
        if self.stopped() {
            return None;
        }
        match self.copy_one(from, name, shown, item, to, replace, verify) {
            Ok(copied) => copied,
            Err(e) => {
                self.fail(shown, &e);
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_one(&mut self, from: &File, name: &CStr, shown: &Path, item: Option<Id>, to: &Target, replace: Option<Id>, verify: bool) -> Result<Option<Copied>> {
        let st = look(from, name)?;
        if item.is_some_and(|item| item != id(&st)) {
            return Err(os(libc::ESTALE));
        }
        let mut copied = Copied { name: name.to_owned(), item: id(&st), file: file_mark(&st), inside: Vec::new() };
        if is(&st, libc::S_IFDIR) {
            return Ok(self.copy_folder(from, name, shown, &st, to, verify, &mut copied)?.then_some(copied));
        }
        let (part, whole) = if is(&st, libc::S_IFLNK) {
            (copy_link(from, name, to)?, true)
        } else if is(&st, libc::S_IFREG) {
            // (not waiting: the name can be given to a pipe since the look above, and opening one waits for its other end)
            let source = open_at(from, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
            let md = source.metadata()?;
            if (md.dev(), md.ino()) != copied.item {
                return Err(os(libc::ESTALE));
            }
            let old = replace.and_then(|_| look(to.folder, to.name).ok()).filter(|old| is(old, libc::S_IFREG) && Some(id(old)) == replace);
            let (part, file) = create_part(to)?;
            match self.fill(source, file, &md, old, to.owner, shown, verify) {
                Ok(whole) => (part, whole),
                Err(e) => {
                    let _ = unlink(to.folder, &part, false);
                    return Err(e);
                }
            }
        } else {
            // a pipe, socket or device
            return Err(os(libc::EOPNOTSUPP));
        };
        let placed = if whole { put(to.folder, &part, to.folder, to.name, replace) } else { Ok(()) };
        if !whole || placed.is_err() {
            let _ = unlink(to.folder, &part, false);
        }
        placed.map(|()| whole.then_some(copied))
    }

    /// Whether all of the folder arrived.
    #[allow(clippy::too_many_arguments)]
    fn copy_folder(&mut self, from: &File, name: &CStr, shown: &Path, st: &libc::stat, to: &Target, verify: bool, copied: &mut Copied) -> Result<bool> {
        let source = open_folder_at(from, name)?;
        let md = source.metadata()?;
        if (md.dev(), md.ino()) != id(st) {
            return Err(os(libc::ESTALE));
        }
        // (root's alone until it is full: nobody can put a link into it meanwhile)
        let folder = make_folder(to.folder, to.name, 0o700)?;
        let made = folder.metadata()?;
        let mut whole = true;
        for child in names(&source)? {
            if self.stopped() {
                return Ok(false);
            }
            let target = Target { folder: &folder, name: &child, owner: to.owner };
            match self.copy(&source, &child, &shown.join(os_str(&child)), None, &target, None, verify) {
                Some(inside) => copied.inside.push(inside),
                None => whole = false,
            }
        }
        give(&folder, to.owner)?;
        // (its own setgid bit, which it has from the folder it is in, stays)
        allow(&folder, rights(md.mode(), to.owner) | made.mode() & libc::S_ISGID)?;
        if let (Ok(a), Ok(m)) = (md.accessed(), md.modified()) {
            let _ = folder.set_times(std::fs::FileTimes::new().set_accessed(a).set_modified(m));
        }
        Ok(whole)
    }

    /// Writes the bytes, owner, rights and times into the new file. `false`: stopped.
    #[allow(clippy::too_many_arguments)]
    fn fill(&mut self, mut from: File, mut to: File, md: &std::fs::Metadata, old: Option<libc::stat>, owner: Owner, shown: &Path, verify: bool) -> Result<bool> {
        let mut buf = vec![0u8; 1 << 20];
        loop {
            if self.stopped() {
                return Ok(false);
            }
            let n = from.read(&mut buf)?;
            if n == 0 {
                break;
            }
            to.write_all(&buf[..n])?;
            self.copied(n as u64, shown);
        }
        // (the owner first: until then nobody but root can open it)
        match old {
            Some(old) => {
                give(&to, Some((old.st_uid, old.st_gid)))?;
                allow(&to, old.st_mode as u32 & 0o777)?;
            }
            None => {
                give(&to, owner)?;
                allow(&to, rights(md.mode(), owner))?;
            }
        }
        if let (Ok(a), Ok(m)) = (md.accessed(), md.modified()) {
            let _ = to.set_times(std::fs::FileTimes::new().set_accessed(a).set_modified(m));
        }
        match to.sync_all() {
            Err(e) if !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) => return Err(e),
            _ => {}
        }
        if verify && !self.same(from, to)? {
            return if self.stopped() { Ok(false) } else { Err(os(libc::EIO)) };
        }
        Ok(true)
    }

    /// Reads both files from the start again, from the disk and not from the system's memory where it can be had.
    fn same(&self, mut a: File, to: File) -> Result<bool> {
        // (the copy was opened for writing only)
        let mut b = File::open(format!("/proc/self/fd/{}", to.as_raw_fd()))?;
        a.rewind()?;
        for f in [&a, &b] {
            unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        }
        let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        loop {
            if self.stopped() {
                return Ok(false);
            }
            let n = a.read(&mut x)?;
            if n == 0 {
                return Ok(b.read(&mut y)? == 0);
            }
            if b.read_exact(&mut y[..n]).is_err() || x[..n] != y[..n] {
                return Ok(false);
            }
        }
    }

    /// Removes what a move has copied, if it is still as it was; children first.
    fn remove_copied(&mut self, folder: &File, what: &Copied, shown: &Path) {
        let mut remove = || -> Result<()> {
            let st = look(folder, &what.name)?;
            if id(&st) != what.item || file_mark(&st) != what.file {
                // (saved again, or another item, since it was copied: it stays)
                return Err(os(libc::ESTALE));
            }
            if what.file.is_none() && !what.inside.is_empty() {
                let inner = open_folder_at(folder, &what.name)?;
                for child in &what.inside {
                    self.remove_copied(&inner, child, &shown.join(os_str(&child.name)));
                }
            }
            unlink(folder, &what.name, what.file.is_none())
        };
        if let Err(e) = remove() {
            self.fail(shown, &e);
        }
    }

    /// Deletes `name` and all in it, without following a link and without leaving its disk (a mounted drive or a folder bound from
    /// elsewhere is not part of what was asked).
    fn delete(&mut self, folder: &File, name: &CStr, shown: &Path, item: Option<Id>) {
        if self.stopped() {
            self.failed = true;
            return;
        }
        let mut go = || -> Result<()> {
            let st = look(folder, name)?;
            if item.is_some_and(|item| item != id(&st)) {
                return Err(os(libc::ESTALE));
            }
            let is_folder = is(&st, libc::S_IFDIR);
            if is_folder {
                let inner = open_folder_at(folder, name)?;
                let md = inner.metadata()?;
                if (md.dev(), md.ino()) != id(&st) {
                    return Err(os(libc::ESTALE));
                }
                if md.dev() != folder.metadata()?.dev() {
                    return Err(os(libc::EBUSY));
                }
                let before = std::mem::take(&mut self.failed);
                for child in names(&inner)? {
                    self.delete(&inner, &child, &shown.join(os_str(&child)), None);
                }
                // (something inside could not go and was told: "not empty" about the folder would say nothing new)
                if std::mem::replace(&mut self.failed, before) {
                    self.failed = true;
                    return Ok(());
                }
            }
            unlink(folder, name, is_folder)
        };
        if let Err(e) = go() {
            self.fail(shown, &e);
        }
    }
}

/// Gives `from` the name `to`: a name that is taken is refused, unless it is the very file the user agreed to replace.
fn put(from_dir: &File, from: &CStr, to_dir: &File, to: &CStr, replace: Option<Id>) -> Result<()> {
    let (a, b) = (from_dir.as_raw_fd(), to_dir.as_raw_fd());
    let taken = look(to_dir, to).ok();
    if replace.is_some() && taken.as_ref().map(id) == replace {
        return done(unsafe { libc::renameat(a, from.as_ptr(), b, to.as_ptr()) });
    }
    let r = done(unsafe { libc::syscall(libc::SYS_renameat2, a, from.as_ptr(), b, to.as_ptr(), libc::RENAME_NOREPLACE) } as libc::c_int);
    match r {
        // (a file system without that call: the look above is the best there is)
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) => {
            if taken.is_some() {
                return Err(os(libc::EEXIST));
            }
            done(unsafe { libc::renameat(a, from.as_ptr(), b, to.as_ptr()) })
        }
        other => other,
    }
}

/// The n-th passing name for `name`, short enough for the longest one (as `ops.rs` names them).
fn part_name(name: &CStr, n: u32) -> Result<CString> {
    let mut part = b".".to_vec();
    part.extend(&name.to_bytes()[..name.to_bytes().len().min(240)]);
    if n > 0 {
        part.extend(format!(".{n}").as_bytes());
    }
    part.extend(b".rf-part");
    c(OsStr::from_bytes(&part))
}

/// Tries passing names until one is free: what has one already is not touched.
fn with_part_name<T>(to: &Target, make: impl Fn(&CStr) -> Result<T>) -> Result<(CString, T)> {
    for n in 0..1000 {
        let part = part_name(to.name, n)?;
        match make(&part) {
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
            other => return other.map(|made| (part, made)),
        }
    }
    Err(os(libc::EEXIST))
}

fn create_part(to: &Target) -> Result<(CString, File)> {
    with_part_name(to, |part| open_at(to.folder, part, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600))
}

/// A copy of a link, under a passing name: the link itself, never what it leads to.
fn copy_link(from: &File, name: &CStr, to: &Target) -> Result<CString> {
    let mut target = vec![0u8; libc::PATH_MAX as usize + 1];
    let n = unsafe { libc::readlinkat(from.as_raw_fd(), name.as_ptr(), target.as_mut_ptr().cast(), target.len()) };
    if n < 0 {
        return Err(Error::last_os_error());
    }
    target.truncate(n as usize);
    let target = c(OsStr::from_bytes(&target))?;
    let (part, ()) = with_part_name(to, |part| done(unsafe { libc::symlinkat(target.as_ptr(), to.folder.as_raw_fd(), part.as_ptr()) }))?;
    if let Some((uid, gid)) = to.owner {
        let given = done(unsafe { libc::fchownat(to.folder.as_raw_fd(), part.as_ptr(), uid, gid, libc::AT_SYMLINK_NOFOLLOW) });
        if let Err(e) = where_there_are_rights(given) {
            let _ = unlink(to.folder, &part, false);
            return Err(e);
        }
    }
    Ok(part)
}

/// Makes a folder and opens it: one that is not empty is not the one just made (its place was taken by another in between).
fn make_folder(folder: &File, name: &CStr, mode: u32) -> Result<File> {
    done(unsafe { libc::mkdirat(folder.as_raw_fd(), name.as_ptr(), mode) })?;
    let made = open_folder_at(folder, name)?;
    if names(&made)?.is_empty() { Ok(made) } else { Err(os(libc::ESTALE)) }
}

fn new_folder(at: &Place, who: Who) -> Result<()> {
    let (folder, name) = open_place(at)?;
    give(&make_folder(&folder, &name, 0o755)?, owner_in(&folder.metadata()?, who))
}

fn new_file(at: &Place, who: Who) -> Result<()> {
    let (folder, name) = open_place(at)?;
    let file = open_at(&folder, &name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o644)?;
    give(&file, owner_in(&folder.metadata()?, who))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elevate::job::{id_of, read_answer};
    use std::os::fd::AsFd;
    use std::path::PathBuf;
    use std::os::unix::fs::PermissionsExt;

    // None of these run as root, and nothing here can make the helper believe it does: `who_asked` is told the numbers, and the work is
    // called below it, on folders of the test's own. "The user who asked" is this user (their folders) or another one (then the same
    // folders are "the system's").

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-helper-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn me() -> Who {
        unsafe { Who { uid: libc::getuid(), gid: libc::getgid() } }
    }

    fn someone_else() -> Who {
        Who { uid: me().uid + 1, gid: me().gid + 1 }
    }

    fn at(p: &Path) -> Place {
        Place::of(p).unwrap()
    }

    fn item(p: &Path) -> Id {
        id_of(&std::fs::symlink_metadata(p).unwrap())
    }

    fn run(steps: &[Step], who: Who) -> Vec<Answer> {
        run_until(steps, who, &AtomicBool::new(false))
    }

    fn run_until(steps: &[Step], who: Who, cancel: &AtomicBool) -> Vec<Answer> {
        let mut out = Vec::new();
        carry_out(steps, who, &mut out, cancel);
        let (mut r, mut all) = (&out[..], Vec::new());
        while !r.is_empty() {
            all.push(read_answer(&mut r).unwrap());
        }
        assert_eq!(all.pop(), Some(Answer::End));
        all.retain(|a| !matches!(a, Answer::Progress { .. }));
        all
    }

    fn ok(step: u32) -> Answer {
        Answer::Step { step, ok: true }
    }

    fn failed(step: u32, errno: i32, path: &Path) -> Vec<Answer> {
        vec![Answer::Failed { step, errno, path: path.into() }, Answer::Step { step, ok: false }]
    }

    fn mode(p: &Path) -> u32 {
        std::fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    fn set_mode(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    fn list(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    fn copy(from: &Path, to: &Path) -> Step {
        Step::Copy { from: at(from), item: item(from), to: at(to), replace: None, verify: true }
    }

    #[test]
    fn it_refuses_to_run_unless_pkexec_started_it_as_root_for_a_user() {
        let me = me().uid;
        let (r, w) = std::io::pipe().unwrap();
        let pipes = [r.as_fd(), w.as_fd()];
        let asked = me.to_string();
        let asked = Some(OsStr::new(&asked));
        assert_eq!(who_asked((0, 0), asked, &pipes), Ok(me));
        assert_eq!(who_asked((me, me), asked, &pipes), Err(exit::NOT_ROOT));
        // a setuid file's process: root by the file, not by pkexec
        assert_eq!(who_asked((0, me), asked, &pipes), Err(exit::NOT_ROOT));
        for not_pkexec in ["", "0", "-1", "+5", " 5", "5 ", "5x", "4294967295", "99999999999"] {
            assert_eq!(who_asked((0, 0), Some(OsStr::new(not_pkexec)), &pipes), Err(exit::NOT_ASKED), "{not_pkexec:?}");
        }
        assert_eq!(who_asked((0, 0), None, &pipes), Err(exit::NOT_ASKED));
    }

    #[test]
    fn it_takes_a_job_only_from_a_pipe_of_the_user_who_asked() {
        let d = scratch("pipes");
        let me = me().uid;
        let asked = me.to_string();
        let asked = Some(OsStr::new(&asked));
        let (r, _w) = std::io::pipe().unwrap();
        let other = (me + 1).to_string();
        assert_eq!(who_asked((0, 0), Some(OsStr::new(&other)), &[r.as_fd()]), Err(exit::NO_PIPE), "another user's pipe");
        // a file, also through a link, a device and a socket
        std::fs::write(d.join("job"), b"x").unwrap();
        std::os::unix::fs::symlink("job", d.join("link")).unwrap();
        for p in [d.join("job"), d.join("link"), "/dev/null".into(), d.clone()] {
            let f = File::open(&p).unwrap();
            assert_eq!(who_asked((0, 0), asked, &[r.as_fd(), f.as_fd()]), Err(exit::NO_PIPE), "{}", p.display());
        }
        let (s, _t) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(who_asked((0, 0), asked, &[s.as_fd()]), Err(exit::NO_PIPE));
        // a pipe with a name that others may write to
        let fifo = d.join("fifo");
        done(unsafe { libc::mkfifo(c(fifo.as_os_str()).unwrap().as_ptr(), 0o600) }).unwrap();
        let open = |m| {
            set_mode(&fifo, m);
            std::fs::OpenOptions::new().read(true).write(true).open(&fifo).unwrap()
        };
        assert_eq!(who_asked((0, 0), asked, &[open(0o600).as_fd()]), Ok(me));
        for m in [0o620, 0o602, 0o666] {
            assert_eq!(who_asked((0, 0), asked, &[open(m).as_fd()]), Err(exit::NO_PIPE), "{m:o}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_program_itself_refuses_when_it_is_not_root() {
        // (the whole way in, as an ordinary user: nothing is read and nothing is written)
        if me().uid != 0 {
            assert_eq!(main(&[]), exit::NOT_ROOT);
        }
    }

    #[test]
    fn a_tree_is_copied_whole_with_odd_names_and_links() {
        let d = scratch("copy");
        let odd = OsStr::from_bytes(b"new\nline \"q\" \xff");
        std::fs::create_dir_all(d.join("src/sub")).unwrap();
        std::fs::write(d.join("src/sub").join(odd), b"bytes").unwrap();
        std::fs::write(d.join("src/big"), vec![7u8; 3 << 20]).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.join("src/link")).unwrap();
        std::fs::create_dir(d.join("out")).unwrap();
        assert_eq!(run(&[copy(&d.join("src"), &d.join("out/here"))], me()), [ok(0)]);
        assert_eq!(std::fs::read(d.join("out/here/sub").join(odd)).unwrap(), b"bytes");
        assert_eq!(std::fs::read(d.join("out/here/big")).unwrap(), vec![7u8; 3 << 20]);
        assert_eq!(std::fs::read_link(d.join("out/here/link")).unwrap(), Path::new("/etc/passwd"));
        let time = |p: PathBuf| std::fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(time(d.join("out/here/big")), time(d.join("src/big")));
        assert_eq!(time(d.join("out/here")), time(d.join("src")));
        assert_eq!(list(&d.join("out/here")), ["big", "link", "sub"], "no part file is left");
        assert_eq!(list(&d.join("src")), ["big", "link", "sub"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_taken_name_is_never_written_over_and_only_the_agreed_file_is_replaced() {
        let d = scratch("taken");
        std::fs::write(d.join("new"), b"new").unwrap();
        std::fs::write(d.join("old"), b"old").unwrap();
        set_mode(&d.join("new"), 0o644);
        set_mode(&d.join("old"), 0o4640);
        assert_eq!(run(&[copy(&d.join("new"), &d.join("old"))], me()), failed(0, libc::EEXIST, &d.join("new")));
        let to = |replace| Step::Copy { from: at(&d.join("new")), item: item(&d.join("new")), to: at(&d.join("old")), replace, verify: false };
        assert_eq!(run(&[to(Some((1, 1)))], me()), failed(0, libc::EEXIST, &d.join("new")), "another file has the name now");
        assert_eq!(std::fs::read(d.join("old")).unwrap(), b"old");
        assert_eq!(list(&d), ["new", "old"]);
        // the agreed one: the new bytes under the old file's rights, without its setuid bit
        assert_eq!(run(&[to(Some(item(&d.join("old"))))], someone_else()), [ok(0)]);
        assert_eq!((std::fs::read(d.join("old")).unwrap(), mode(&d.join("old"))), (b"new".to_vec(), 0o640));
        // a folder does not go onto a folder
        std::fs::create_dir_all(d.join("f")).unwrap();
        std::fs::create_dir_all(d.join("g")).unwrap();
        assert_eq!(run(&[copy(&d.join("f"), &d.join("g"))], me()), failed(0, libc::EEXIST, &d.join("f")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn new_items_belong_to_the_user_in_their_folder_and_to_root_elsewhere() {
        let d = scratch("owner");
        let md = std::fs::metadata(&d).unwrap();
        assert_eq!(owner_in(&md, me()), Some((me().uid, me().gid)));
        assert_eq!(owner_in(&md, someone_else()), None, "left as root made it");
        set_mode(&d, 0o2755);
        assert_eq!(owner_in(&std::fs::metadata(&d).unwrap(), me()), Some((me().uid, u32::MAX)), "the folder's group stays");
        assert_eq!(owner_in(&std::fs::metadata("/etc").unwrap(), me()), None);
        set_mode(&d, 0o755);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/run"), b"#!").unwrap();
        set_mode(&d.join("src/run"), 0o6777);
        set_mode(&d.join("src"), 0o1777);
        assert_eq!(run(&[copy(&d.join("src"), &d.join("mine")), copy(&d.join("src"), &d.join("system"))], me())[..], [ok(0), ok(1)]);
        assert_eq!((mode(&d.join("mine")), mode(&d.join("mine/run"))), (0o777, 0o777), "never the setuid, setgid or sticky bit");
        std::fs::remove_dir_all(d.join("system")).unwrap();
        run(&[copy(&d.join("src"), &d.join("system"))], someone_else());
        assert_eq!((mode(&d.join("system")), mode(&d.join("system/run"))), (0o755, 0o755), "not writable to others in a system folder");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_move_is_a_rename_and_refuses_a_taken_name() {
        let d = scratch("move");
        std::fs::create_dir_all(d.join("a/in")).unwrap();
        std::fs::write(d.join("b"), b"b").unwrap();
        let mv = |from: &str, to: &str, replace| Step::Move { from: at(&d.join(from)), item: item(&d.join(from)), to: at(&d.join(to)), replace };
        assert_eq!(run(&[mv("a", "b", None)], me()), failed(0, libc::EEXIST, &d.join("a")));
        assert_eq!(run(&[mv("a", "c", None), mv("b", "d", None)], me()), [ok(0), ok(1)]);
        assert_eq!((list(&d), list(&d.join("c"))), (vec!["c".to_string(), "d".into()], vec!["in".to_string()]));
        std::fs::write(d.join("e"), b"e").unwrap();
        assert_eq!(run(&[mv("e", "d", Some(item(&d.join("d"))))], me()), [ok(0)]);
        assert_eq!(std::fs::read(d.join("d")).unwrap(), b"e");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_move_to_another_disk_copies_and_then_removes_only_what_it_copied() {
        let d = scratch("other-disk");
        std::fs::create_dir_all(d.join("a/in")).unwrap();
        std::fs::write(d.join("a/in/f"), b"f").unwrap();
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        // (what `move_step` does once the rename has said EXDEV; the tests have one disk)
        let mut sink = Vec::new();
        let cancel = AtomicBool::new(false);
        let mut w = Work { out: &mut sink, cancel: &cancel, step: 0, failed: false, bytes: 0, told: Instant::now() };
        let step = |w: &mut Work, to: &str| w.copy_step(&at(&d.join("a")), item(&d.join("a")), &at(&out.join(to)), None, false, me()).unwrap().unwrap();
        let copied = step(&mut w, "one");
        std::fs::write(d.join("a/in/late"), b"saved meanwhile").unwrap();
        let top = File::open(&d).unwrap();
        w.remove_copied(&top, &copied, &d.join("a"));
        assert!(w.failed, "a folder that is not empty stays, and that is told");
        assert_eq!(list(&d.join("a/in")), ["late"]);
        w.failed = false;
        let copied = step(&mut w, "two");
        std::fs::write(d.join("a/in/late"), b"saved again, longer").unwrap();
        w.remove_copied(&top, &copied, &d.join("a"));
        assert!(w.failed && d.join("a/in/late").exists());
        w.failed = false;
        let copied = step(&mut w, "three");
        w.remove_copied(&top, &copied, &d.join("a"));
        assert!(!w.failed && !d.join("a").exists());
        assert_eq!(std::fs::read(out.join("three/in/late")).unwrap(), b"saved again, longer");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_original_is_removed_only_while_it_is_as_it_was_copied() {
        let d = scratch("originals");
        std::fs::write(d.join("f"), b"1").unwrap();
        std::fs::create_dir(d.join("empty")).unwrap();
        std::fs::create_dir_all(d.join("full/x")).unwrap();
        let mark = |p: &Path| {
            let m = std::fs::symlink_metadata(p).unwrap();
            (m.len(), m.mtime(), m.mtime_nsec())
        };
        let gone = |n: &str, file| Step::RemoveMoved { at: at(&d.join(n)), item: item(&d.join(n)), file };
        let steps = [gone("f", Some((9, 9, 9))), gone("full", None), gone("empty", None), gone("f", Some(mark(&d.join("f"))))];
        let mut want = failed(0, libc::ESTALE, &d.join("f"));
        want.extend(failed(1, libc::ENOTEMPTY, &d.join("full")));
        want.extend([ok(2), ok(3)]);
        assert_eq!(run(&steps, me()), want);
        assert_eq!(list(&d), ["full"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_delete_takes_the_links_in_a_folder_and_never_what_they_lead_to() {
        let d = scratch("delete");
        std::fs::create_dir_all(d.join("kept")).unwrap();
        std::fs::write(d.join("kept/f"), b"f").unwrap();
        std::fs::create_dir_all(d.join("gone/deep/er")).unwrap();
        std::fs::write(d.join("gone/deep/f"), b"f").unwrap();
        std::os::unix::fs::symlink(d.join("kept"), d.join("gone/deep/link")).unwrap();
        std::os::unix::fs::symlink(d.join("kept"), d.join("top-link")).unwrap();
        let del = |n: &str| Step::Delete { at: at(&d.join(n)), item: item(&d.join(n)) };
        assert_eq!(run(&[del("gone"), del("top-link")], me()), [ok(0), ok(1)]);
        assert_eq!((list(&d), list(&d.join("kept"))), (vec!["kept".to_string()], vec!["f".to_string()]));
        // one that is not the item the user picked any more
        let step = Step::Delete { at: at(&d.join("kept")), item: (1, 1) };
        assert_eq!(run(&[step], me()), failed(0, libc::ESTALE, &d.join("kept")));
        // a folder that cannot be emptied: the item that stayed is told, once
        if me().uid != 0 {
            set_mode(&d.join("kept"), 0o555);
            assert_eq!(run(&[del("kept")], me()), failed(0, libc::EACCES, &d.join("kept/f")));
            set_mode(&d.join("kept"), 0o755);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_folder_swapped_for_another_or_for_a_link_stops_the_step() {
        let d = scratch("swapped");
        std::fs::create_dir_all(d.join("way/in")).unwrap();
        std::fs::create_dir_all(d.join("etc")).unwrap();
        std::fs::write(d.join("way/in/f"), b"f").unwrap();
        std::fs::write(d.join("etc/f"), b"precious").unwrap();
        let f = d.join("way/in/f");
        let steps = [
            Step::Delete { at: at(&f), item: item(&d.join("etc/f")) },
            Step::NewFile { at: at(&d.join("way/in/new")) },
            copy(&d.join("etc/f"), &d.join("way/in/copy")),
            Step::Move { from: at(&f), item: item(&f), to: at(&d.join("moved")), replace: None },
        ];
        // between the question and the act: the folder on the way becomes a link to another one
        std::fs::rename(d.join("way/in"), d.join("aside")).unwrap();
        std::os::unix::fs::symlink(d.join("etc"), d.join("way/in")).unwrap();
        let said = run(&steps, me());
        assert_eq!(said.iter().filter(|a| matches!(a, Answer::Failed { errno: libc::ESTALE, .. })).count(), 4, "{said:?}");
        assert_eq!((list(&d.join("etc")), std::fs::read(d.join("etc/f")).unwrap()), (vec!["f".to_string()], b"precious".to_vec()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_systems_own_folders_are_not_deleted_or_moved() {
        // (asked of the guard alone: no step that could do it is ever run here)
        let root = File::open("/").unwrap();
        for n in [c"usr", c"etc", c"home", c"bin"] {
            assert!(holds_up_the_system(&root, n));
        }
        assert!(!holds_up_the_system(&root, c"swapfile"));
        assert!(holds_up_the_system(&File::open("/proc/self/root").unwrap(), c"etc"), "by another path as well");
        assert!(!holds_up_the_system(&File::open("/tmp").unwrap(), c"etc"));
    }

    #[test]
    fn a_new_folder_and_a_new_file_never_take_a_name_that_is_there() {
        let d = scratch("new");
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("dangling")).unwrap();
        let steps = [
            Step::NewFolder { at: at(&d.join("folder")) },
            Step::NewFile { at: at(&d.join("file")) },
            Step::NewFolder { at: at(&d.join("file")) },
            Step::NewFile { at: at(&d.join("dangling")) },
        ];
        let mut want = vec![ok(0), ok(1)];
        want.extend(failed(2, libc::EEXIST, &d.join("file")));
        want.extend(failed(3, libc::EEXIST, &d.join("dangling")));
        assert_eq!(run(&steps, me()), want);
        assert!(d.join("folder").is_dir() && std::fs::read(d.join("file")).unwrap().is_empty());
        assert!(!d.join("elsewhere").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_stopped_job_does_nothing_more_and_leaves_no_part_file() {
        let d = scratch("stopped");
        std::fs::write(d.join("f"), b"f").unwrap();
        let del = Step::Delete { at: at(&d.join("f")), item: item(&d.join("f")) };
        assert_eq!(run_until(&[del], me(), &AtomicBool::new(true)), []);
        // stopped in the middle of a file
        let cancel = AtomicBool::new(true);
        let mut out = Vec::new();
        let mut w = Work { out: &mut out, cancel: &cancel, step: 0, failed: false, bytes: 0, told: Instant::now() };
        let folder = File::open(&d).unwrap();
        let target = Target { folder: &folder, name: c"g", owner: None };
        assert!(w.copy_one(&folder, c"f", &d.join("f"), None, &target, None, false).unwrap().is_none());
        assert_eq!(list(&d), ["f"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_pipe_or_a_device_is_not_copied() {
        let d = scratch("fifo");
        done(unsafe { libc::mkfifo(c(d.join("p").as_os_str()).unwrap().as_ptr(), 0o600) }).unwrap();
        assert_eq!(run(&[copy(&d.join("p"), &d.join("q"))], me()), failed(0, libc::EOPNOTSUPP, &d.join("p")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_long_name_still_gets_a_passing_name() {
        let long = CString::new(vec![b'n'; 255]).unwrap();
        assert!(part_name(&long, 0).unwrap().to_bytes().len() <= 255 && part_name(&long, 999).unwrap().to_bytes().len() <= 255);
    }
}
