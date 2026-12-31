//! Folder watching on Linux with inotify (issue 2: a deleted, added or renamed file stayed in the list, and a second delete
//! said the file was not there; the watch was a stub, so the view never heard of any change).
//!
//! One inotify instance for the whole program (issue 6346): the system limits the instances of a user, all programs counted
//! together, and one for every open folder used them up until folders silently stopped refreshing. One thread reads it and hands
//! each event to the watches of its folder. Every watch has a thread of its own for its callback, asleep until there is something
//! to say, so a folder whose callback is slow (it asks the disk) holds up no other one. There events are gathered until they pause
//! for the watch's `debounce` (and at least every `debounce` x 5 during a burst that never pauses), then reported once, as the
//! Windows side does.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// More names than this in one burst: listing the folder again is cheaper.
const MAX_NAMES: usize = 256;

pub struct Watch {
    hub: Arc<Hub>,
    wd: i32,
    inbox: Arc<Inbox>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        lock(&self.inbox.gathered).stop = true;
        self.inbox.wake.notify_one();
        self.hub.remove(self.wd, &self.inbox);
    }
}

pub struct Burst {
    pub names: Vec<String>,
    pub rescan: bool,
    /// A little before its first event (Unix milliseconds).
    began_ms: i64,
    below: Below,
}

/// What a burst was in the folders of a [`watch_tree_paths`], by the kernel's numbers for them.
#[derive(Default)]
struct Below {
    /// Files that came or were written, and the folder of each.
    files: HashSet<(i32, String)>,
    /// Folders that were made, and the folder of each.
    made: Vec<(i32, String)>,
    /// Folders that were moved here or got this name, and the folder of each.
    moved: Vec<(i32, String)>,
    /// Folders something happened to before anyone listened.
    missed: Vec<i32>,
    /// Folders that went away or got another name.
    left: Vec<i32>,
    /// A folder came, went or got another name.
    folders: bool,
}

/// Why a folder could not be watched, for the window to say (issue 6346).
#[derive(Debug)]
struct Failed {
    call: String,
    error: std::io::Error,
    /// The system setting whose limit is reached. It counts every program of the user together, so rustyfiles need not be at fault.
    limit: Option<&'static str>,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.call, self.error)
    }
}

impl std::error::Error for Failed {}

/// Why [`watch`] failed.
pub struct Why {
    /// The system setting whose limit is reached, if that is it.
    pub limit: Option<&'static str>,
    /// The system's own words, without the call.
    pub error: String,
    /// The system or the file system has no such thing as watching: trying again cannot help.
    pub never: bool,
}

pub fn why(e: &anyhow::Error) -> Why {
    match e.downcast_ref::<Failed>() {
        Some(f) => {
            let never = matches!(f.error.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP));
            Why { limit: f.limit, error: f.error.to_string(), never }
        }
        None => Why { limit: None, error: e.to_string(), never: false },
    }
}

/// The setting behind an errno of inotify. EMFILE is also what a program gets that has too many files open itself, which that
/// setting has nothing to do with: `files_left` tells the two apart. Pure.
fn limit_setting(errno: Option<i32>, files_left: bool) -> Option<&'static str> {
    match errno {
        Some(libc::EMFILE) if files_left => Some("fs.inotify.max_user_instances"),
        Some(libc::ENOSPC) => Some("fs.inotify.max_user_watches"),
        _ => None,
    }
}

/// The error of an inotify call that just failed.
fn failed(call: String, error: std::io::Error) -> anyhow::Error {
    let spare = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    if spare >= 0 {
        unsafe { libc::close(spare) };
    }
    let limit = limit_setting(error.raw_os_error(), spare >= 0);
    anyhow::Error::new(Failed { call, error, limit })
}

/// (a panic in another thread leaves nothing half done under these locks)
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn watch(dir: &Path, debounce: Duration, on_change: impl Fn(Burst) + Send + 'static) -> anyhow::Result<Watch> {
    let hub = hub()?;
    let inbox = Arc::new(Inbox::default());
    let wd = hub.add(&inbox, || add_watch(&hub, dir))?;
    // (made before the thread: were there no thread, dropping it takes the folder off again)
    let watch = Watch { hub, wd, inbox: inbox.clone() };
    std::thread::Builder::new().name("rf-inotify".into()).spawn(move || deliver(&inbox, debounce, on_change))?;
    Ok(watch)
}

/// What a watch hears of: anything that appears, goes, is written or changes its attributes in the folder.
const MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR;

/// Asks for a watch on `dir`. One on a folder that has one already gives the same number again.
fn add_watch(hub: &Hub, dir: &Path) -> anyhow::Result<i32> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: the hub's own descriptor and a NUL-terminated path, read during the call
    let wd = unsafe { libc::inotify_add_watch(hub.ino.as_raw_fd(), c.as_ptr(), MASK) };
    if wd < 0 {
        // (read before anything else can overwrite it)
        let error = std::io::Error::last_os_error();
        return Err(failed(format!("inotify_add_watch {}", dir.display()), error));
    }
    Ok(wd)
}

/// The most folders one [`watch_tree`] listens to: the system counts them for all programs of the user together.
const MAX_FOLDERS: usize = 4096;

/// A folder and everything below it, watched until this is dropped. One thread for all of its folders.
pub struct TreeWatch {
    hub: Arc<Hub>,
    inbox: Arc<Inbox>,
    /// The folders listened to; `None` once the watch has ended.
    folders: Arc<Mutex<Option<Listened>>>,
}

/// The folders of a tree by the kernel's numbers for them.
type Listened = HashMap<i32, PathBuf>;

impl Drop for TreeWatch {
    fn drop(&mut self) {
        lock(&self.inbox.gathered).stop = true;
        self.inbox.wake.notify_one();
        for wd in lock(&self.folders).take().into_iter().flat_map(Listened::into_keys) {
            self.hub.remove(wd, &self.inbox);
        }
    }
}

/// Like [`watch`], for `dir` and all folders below it, also the ones made later (inotify itself knows single folders only). Links to
/// folders are not followed. It does not say what changed or where: `on_change` looks for itself.
pub fn watch_tree(dir: &Path, debounce: Duration, on_change: impl Fn() + Send + 'static) -> anyhow::Result<TreeWatch> {
    let hub = hub()?;
    let inbox = Arc::new(Inbox::default());
    let root = hub.add(&inbox, || add_watch(&hub, dir))?;
    // (from here on dropping it undoes the watch)
    let watch = TreeWatch { hub: hub.clone(), inbox: inbox.clone(), folders: Arc::new(Mutex::new(Some(Listened::from([(root, dir.to_path_buf())])))) };
    listen_below(&hub, &inbox, &watch.folders, dir, true);
    let (folders, dir) = (watch.folders.clone(), dir.to_path_buf());
    std::thread::Builder::new().name("rf-inotify-tree".into()).spawn(move || {
        deliver(&inbox, debounce, |_| {
            // (new folders first: what is written into them after this look is heard, what was before is seen by `on_change`)
            listen_below(&hub, &inbox, &folders, &dir, true);
            on_change();
        })
    })?;
    Ok(watch)
}

/// What [`watch_tree_paths`] reports.
#[derive(Debug, Default)]
pub struct Arrived {
    /// Files that came or were written.
    pub paths: Vec<PathBuf>,
    /// The system lost count of them, there are too many, or the folder itself is another one now: look at all of it.
    pub rescan: bool,
    /// The limit that keeps some folders below from being listened to: the system's setting by name, or the number of [`MAX_FOLDERS`].
    /// Said once.
    pub not_all: Option<String>,
}

/// More files than this in one burst: looking at the tree again is cheaper (as on Windows).
const MAX_PATHS: usize = 2048;
/// The folder organizer looks no deeper (`scan`), so neither does its watch.
const MAX_DEPTH: usize = 24;

/// [`watch_tree`] for the folder organizer: it tells which files came or were written, since a rule that runs by itself must leave
/// alone what lay there before. Hidden folders and hidden files are left out, as the organizer never touches them, and nothing is
/// reported for files that went.
///
/// WHY only `dir` itself is asked for here and the folders below by the watch's own thread: it is called on the interface thread, and
/// there can be thousands of them on a slow disk.
pub fn watch_tree_paths(dir: &Path, debounce: Duration, on_change: impl Fn(Arrived) + Send + 'static) -> anyhow::Result<TreeWatch> {
    let hub = hub()?;
    let inbox = Arc::new(Inbox { tree: true, ..Default::default() });
    let root = hub.add(&inbox, || add_watch(&hub, dir))?;
    let watch = TreeWatch { hub: hub.clone(), inbox: inbox.clone(), folders: Arc::new(Mutex::new(Some(Listened::from([(root, dir.to_path_buf())])))) };
    let (folders, dir) = (watch.folders.clone(), dir.to_path_buf());
    std::thread::Builder::new().name("rf-inotify-tree".into()).spawn(move || {
        let said = std::cell::Cell::new(false);
        let news = |why: Option<String>| why.filter(|_| !said.replace(true));
        if let Some(why) = news(listen_below(&hub, &inbox, &folders, &dir, false)) {
            on_change(Arrived { not_all: Some(why), ..Default::default() });
        }
        let root = std::cell::Cell::new(root);
        deliver(&inbox, debounce, |b| {
            let mut out = Arrived { rescan: b.rescan || b.below.files.len() > MAX_PATHS || b.below.left.contains(&root.get()), ..Default::default() };
            // (first the new folders: what is written into them from now on is heard, what is in them already is looked up below)
            if b.rescan || b.below.folders {
                out.not_all = news(listen_below(&hub, &inbox, &folders, &dir, false));
            }
            {
                let kept = lock(&folders);
                let Some(kept) = kept.as_ref() else { return };
                if let Some((wd, _)) = kept.iter().find(|(_, at)| **at == dir) {
                    root.set(*wd);
                }
                if !out.rescan {
                    // (by the numbers: a folder that got another name meanwhile is found under that one, one that left is not)
                    out.paths = files_in(&b, kept, &dir);
                    if out.paths.len() > MAX_PATHS {
                        out.paths.clear();
                        out.rescan = true;
                    }
                }
            }
            if out.rescan || !out.paths.is_empty() || out.not_all.is_some() {
                on_change(out);
            }
        })
    })?;
    Ok(watch)
}

/// The files of a burst: the ones heard of, and those in new folders, which came before anyone listened there. A folder that only got
/// another name or was moved here keeps its files to itself (as on Windows), all but the ones made or written since the burst began:
/// a folder is often made, named and filled in one go.
fn files_in(burst: &Burst, folders: &Listened, top: &Path) -> Vec<PathBuf> {
    let b = &burst.below;
    let at = |(wd, name): &(i32, String)| Some(folders.get(wd)?.join(name));
    let mut found: BTreeSet<PathBuf> = b.files.iter().filter_map(at).collect();
    let mut todo: Vec<(PathBuf, bool)> = b.moved.iter().filter_map(at).map(|p| (p, false)).chain(b.made.iter().filter_map(at).map(|p| (p, true))).collect();
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| !is_hidden(&e.file_name()));
    for dir in b.missed.iter().filter_map(|wd| folders.get(wd)) {
        found.extend(listed(dir).filter(|e| e.file_type().is_ok_and(|t| t.is_file())).map(|e| e.path()));
    }
    let is_new = |e: &std::fs::DirEntry| {
        e.metadata().is_ok_and(|m| crate::organize::time_ms(m.modified()).max(crate::organize_linux::born_ms(&m)) >= burst.began_ms)
    };
    while let Some((dir, all)) = todo.pop() {
        // (a link that took the name of the new folder may lead anywhere)
        if found.len() > MAX_PATHS || depth_below(&dir, top) > MAX_DEPTH || !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        for e in listed(&dir) {
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push((e.path(), all)),
                Ok(t) if t.is_file() && (all || is_new(&e)) => {
                    found.insert(e.path());
                }
                _ => {}
            }
        }
    }
    found.into_iter().collect()
}

fn is_hidden(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

fn depth_below(dir: &Path, top: &Path) -> usize {
    dir.strip_prefix(top).map_or(0, |p| p.components().count())
}

/// Listens to the folders `dir` has below it now, and no longer to the ones that are gone from there. `hidden`: also the hidden ones,
/// and however deep. Returns why some are left out, if the system or [`MAX_FOLDERS`] has it so.
fn listen_below(hub: &Arc<Hub>, inbox: &Arc<Inbox>, folders: &Mutex<Option<Listened>>, dir: &Path, hidden: bool) -> Option<String> {
    let mut kept = lock(folders);
    let before = kept.as_mut()?;
    let mut now = Listened::new();
    let mut not_all = None;
    // (the nearest folders first: they are the ones that matter most when not all can be listened to)
    let mut todo = std::collections::VecDeque::from([dir.to_path_buf()]);
    while let Some(folder) = todo.pop_front() {
        if lock(&inbox.gathered).stop {
            // the watch was dropped, and whoever dropped it waits for this list: it has to name every folder there is to let go
            before.extend(now);
            return None;
        }
        if now.len() >= MAX_FOLDERS {
            log::warn!("watch {}: more than {MAX_FOLDERS} folders, the rest is not watched", dir.display());
            not_all = Some(format!("{MAX_FOLDERS}"));
            break;
        }
        match hub.add(inbox, || add_watch(hub, &folder)) {
            Ok(wd) => now.insert(wd, folder.clone()),
            Err(e) => {
                // (a folder that went meanwhile is no matter, the limit of the system is)
                if let Some(limit) = why(&e).limit {
                    log::warn!("watch {}: {e:#}", dir.display());
                    not_all = Some(limit.to_string());
                    break;
                }
                continue;
            }
        };
        if !hidden && depth_below(&folder, dir) >= MAX_DEPTH {
            continue;
        }
        let entries = std::fs::read_dir(&folder).into_iter().flatten().flatten();
        todo.extend(entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && (hidden || !is_hidden(&e.file_name()))).map(|e| e.path()));
    }
    for gone in before.keys().filter(|wd| !now.contains_key(wd)) {
        hub.remove(*gone, inbox);
    }
    *before = now;
    not_all
}

/// The program's inotify instance, made with the first watch and kept. One that could not be made is tried again by the next watch.
fn hub() -> anyhow::Result<Arc<Hub>> {
    static HUB: Mutex<Option<Arc<Hub>>> = Mutex::new(None);
    let mut slot = lock(&HUB);
    if let Some(hub) = &*slot {
        return Ok(hub.clone());
    }
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(failed("inotify_init1".into(), std::io::Error::last_os_error()));
    }
    let hub = Arc::new(Hub { ino: unsafe { OwnedFd::from_raw_fd(fd) }, folders: Mutex::default() });
    let reader = hub.clone();
    std::thread::Builder::new().name("rf-inotify-read".into()).spawn(move || reader.read())?;
    *slot = Some(hub.clone());
    Ok(hub)
}

struct Hub {
    ino: OwnedFd,
    folders: Mutex<Folders>,
}

#[derive(Default)]
struct Folders {
    /// The watches of each folder by the kernel's number for it: a folder watched twice has one number.
    users: HashMap<i32, Vec<Arc<Inbox>>>,
    /// Folders being added right now. The kernel is asked without the lock, since a share that does not answer would hold up every
    /// other folder. Until the last one is done, the two lists below keep what may concern the number it gets.
    adding: usize,
    /// Numbers no watch uses any more, not yet taken off: a folder being added may have been given the same number.
    unused: HashSet<i32>,
    /// Numbers something happened to that no watch had yet, or that ended.
    early: HashSet<i32>,
}

impl Hub {
    /// Enters `inbox` for the folder whose number `ask` gets from the kernel.
    fn add(&self, inbox: &Arc<Inbox>, ask: impl FnOnce() -> anyhow::Result<i32>) -> anyhow::Result<i32> {
        lock(&self.folders).adding += 1;
        let wd = ask();
        let mut f = lock(&self.folders);
        f.adding -= 1;
        if let Ok(wd) = wd {
            let users = f.users.entry(wd).or_default();
            // (a tree asks again for the folders it has)
            if !users.iter().any(|u| Arc::ptr_eq(u, inbox)) {
                users.push(inbox.clone());
            }
            if f.early.contains(&wd) {
                if inbox.tree {
                    inbox.put_below(|b| {
                        b.missed.push(wd);
                        b.folders = true;
                    });
                } else {
                    inbox.put(None, true);
                }
            }
        }
        if f.adding == 0 {
            f.early.clear();
            for wd in std::mem::take(&mut f.unused) {
                self.take_off(&f, wd);
            }
        }
        wd
    }

    fn remove(&self, wd: i32, inbox: &Arc<Inbox>) {
        let mut f = lock(&self.folders);
        // (gone already when the folder itself is)
        let Some(users) = f.users.get_mut(&wd) else { return };
        users.retain(|u| !Arc::ptr_eq(u, inbox));
        if !users.is_empty() {
            return;
        }
        f.users.remove(&wd);
        if f.adding > 0 {
            f.unused.insert(wd);
        } else {
            self.take_off(&f, wd);
        }
    }

    /// Ends the kernel's watch, unless the folder has users (again).
    fn take_off(&self, f: &Folders, wd: i32) {
        if !f.users.contains_key(&wd) {
            unsafe { libc::inotify_rm_watch(self.ino.as_raw_fd(), wd) };
        }
    }

    /// The reading thread: only hands events on, so that the kernel's queue, which all folders share, does not fill up.
    fn read(&self) {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = unsafe { libc::read(self.ino.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    // not known to happen; without the pause it would keep a core busy
                    std::thread::sleep(Duration::from_secs(1));
                }
                continue;
            }
            let mut off = 0usize;
            let header = std::mem::size_of::<libc::inotify_event>();
            while off + header <= n as usize {
                let e: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::inotify_event) };
                let name = &buf[off + header..off + header + e.len as usize];
                off += header + e.len as usize;
                let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                self.hand_on(e.wd, e.mask, &name[..end]);
            }
        }
    }

    /// One event of the kernel's, to the watches it concerns.
    fn hand_on(&self, wd: i32, mask: u32, name: &[u8]) {
        let mut f = lock(&self.folders);
        if mask & libc::IN_Q_OVERFLOW != 0 {
            // events were lost, and nothing says whose
            f.users.values().flatten().for_each(|u| u.put(None, true));
            return;
        }
        let ended = mask & libc::IN_IGNORED != 0;
        if f.adding > 0 && (ended || !f.users.contains_key(&wd)) {
            f.early.insert(wd);
        }
        let rescan = ended || mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0;
        let name = String::from_utf8_lossy(name);
        // the part file of a copy in progress is not a change to show (its rename at the end is)
        let name = Some(&*name).filter(|n| !rescan && !n.is_empty() && !n.ends_with(".rf-part"));
        for u in f.users.get(&wd).into_iter().flatten() {
            if u.tree { u.hear_below(wd, mask, name, rescan) } else { u.put(name, rescan) }
        }
        if ended {
            // the kernel took the folder off itself (deleted, unmounted)
            f.users.remove(&wd);
            f.unused.remove(&wd);
        }
    }
}

/// What a watch has not reported yet. Bounded, however long its callback takes.
#[derive(Default)]
struct Inbox {
    /// Of a [`watch_tree_paths`]: what happens is kept with the folder it happened in.
    tree: bool,
    gathered: Mutex<Gathered>,
    wake: Condvar,
}

#[derive(Default)]
struct Gathered {
    names: Vec<String>,
    rescan: bool,
    below: Below,
    /// When the first and the last event of this burst came.
    burst: Option<(Instant, Instant)>,
    stop: bool,
}

impl Inbox {
    fn put(&self, name: Option<&str>, rescan: bool) {
        let mut g = lock(&self.gathered);
        g.rescan |= rescan;
        if let Some(name) = name
            && !g.names.iter().any(|n| n == name)
        {
            if g.names.len() < MAX_NAMES {
                g.names.push(name.to_string());
            } else {
                g.rescan = true;
            }
        }
        self.came(&mut g);
    }

    /// An event of a folder of a tree. `ended`: the folder itself went away or got another name. A folder of the tree that goes is no
    /// reason to look at all of it again: the rules would take files that lay there all along.
    fn hear_below(&self, wd: i32, mask: u32, name: Option<&str>, ended: bool) {
        let folder = mask & libc::IN_ISDIR != 0;
        let comes_or_goes = mask & (libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO) != 0;
        let left = mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0;
        match name.filter(|n| !n.starts_with('.')) {
            _ if ended => self.put_below(|b| {
                b.left.push(wd);
                b.folders = true;
            }),
            Some(name) if folder && comes_or_goes => self.put_below(|b| {
                b.folders = true;
                if mask & libc::IN_CREATE != 0 {
                    b.made.push((wd, name.to_string()));
                } else if !left {
                    b.moved.push((wd, name.to_string()));
                }
            }),
            Some(name) if !folder && !left => self.put_below(|b| {
                // (one more than is ever reported tells that there were too many)
                if b.files.len() <= MAX_PATHS {
                    b.files.insert((wd, name.to_string()));
                }
            }),
            _ => {}
        }
    }

    fn put_below(&self, note: impl FnOnce(&mut Below)) {
        let mut g = lock(&self.gathered);
        note(&mut g.below);
        self.came(&mut g);
    }

    fn came(&self, g: &mut Gathered) {
        let now = Instant::now();
        let waiting = g.burst.is_none();
        g.burst = Some((g.burst.map_or(now, |(first, _)| first), now));
        // (during a burst the thread wakes by itself when it is due)
        if waiting {
            self.wake.notify_one();
        }
    }
}

/// A watch's own thread: reports each burst until the watch is dropped.
fn deliver(inbox: &Inbox, debounce: Duration, on_change: impl Fn(Burst)) {
    let debounce = debounce.max(Duration::from_millis(10));
    let mut g = lock(&inbox.gathered);
    while !g.stop {
        let Some((first, last)) = g.burst else {
            g = inbox.wake.wait(g).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let left = (last + debounce).min(first + debounce * 5).saturating_duration_since(Instant::now());
        if !left.is_zero() {
            g = inbox.wake.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        g.burst = None;
        // (a disk may keep times to two seconds only)
        let began = std::time::SystemTime::now().checked_sub(first.elapsed() + Duration::from_secs(2));
        let began_ms = crate::organize::time_ms(Ok(began.unwrap_or(std::time::UNIX_EPOCH)));
        let burst = Burst { began_ms, names: std::mem::take(&mut g.names), rescan: std::mem::take(&mut g.rescan), below: std::mem::take(&mut g.below) };
        drop(g);
        on_change(burst);
        g = lock(&inbox.gathered);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, channel};

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rf-inotify-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Every burst until `done` says enough was seen (a slow machine may split one change in two bursts), or 5 s.
    fn gather(rx: &Receiver<Burst>, done: impl Fn(&[String], bool) -> bool) -> (Vec<String>, bool) {
        let (mut names, mut rescan) = (Vec::new(), false);
        let end = Instant::now() + Duration::from_secs(5);
        while !done(&names, rescan) {
            let Ok(b) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) else { break };
            names.extend(b.names);
            rescan |= b.rescan;
        }
        names.sort();
        names.dedup();
        (names, rescan)
    }

    /// Issue 6346: the window names the setting, and only when it is that setting.
    #[test]
    fn the_limit_behind_a_failed_watch_is_named() {
        assert_eq!(limit_setting(Some(libc::EMFILE), true), Some("fs.inotify.max_user_instances"));
        assert_eq!(limit_setting(Some(libc::EMFILE), false), None, "the program's own open files ran out");
        assert_eq!(limit_setting(Some(libc::ENOSPC), true), Some("fs.inotify.max_user_watches"));
        assert_eq!(limit_setting(Some(libc::EACCES), true), None);
        let e = failed("inotify_init1".into(), std::io::Error::from_raw_os_error(libc::ENOSPC));
        assert_eq!(why(&e).limit, Some("fs.inotify.max_user_watches"));
        assert!(!why(&e).never);
        assert!(why(&failed("inotify_init1".into(), std::io::Error::from_raw_os_error(libc::ENOSYS))).never);
        assert!(e.to_string().starts_with("inotify_init1: "), "the log says which call: {e}");
        assert!(!why(&e).error.contains("inotify"), "the window does not");
        let gone = scratch("no-limit");
        std::fs::remove_dir(&gone).unwrap();
        let e = watch(&gone, Duration::from_millis(50), |_| {}).err().unwrap();
        assert_eq!(why(&e).limit, None);
    }

    #[test]
    fn a_delete_and_a_create_are_reported_by_name() {
        let d = scratch("names");
        std::fs::write(d.join("old"), b"x").unwrap();
        let (tx, rx) = channel();
        let w = watch(&d, Duration::from_millis(50), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        std::fs::remove_file(d.join("old")).unwrap();
        std::fs::write(d.join("new"), b"y").unwrap();
        std::fs::write(d.join("a.rf-part"), b"z").unwrap();
        let (names, _) = gather(&rx, |n, _| n.len() >= 2);
        assert_eq!(names, vec!["new".to_string(), "old".to_string()]);
        drop(w);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_tree_is_heard_all_the_way_down_and_in_folders_made_later() {
        let d = std::env::temp_dir().join(format!("rf-inotify-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let w = watch_tree(&d, Duration::from_millis(50), move || { let _ = tx.send(()); }).unwrap();
        let heard = || {
            let got = rx.recv_timeout(Duration::from_secs(5)).is_ok();
            // (until it is quiet again)
            while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
            got
        };
        std::fs::write(d.join("a/b/saved.txt"), "1").unwrap();
        assert!(heard(), "a file two folders down");
        std::fs::create_dir_all(d.join("new/deep")).unwrap();
        assert!(heard(), "a new folder");
        std::fs::write(d.join("new/deep/saved.txt"), "1").unwrap();
        assert!(heard(), "a file in a folder made later");
        std::fs::remove_dir_all(d.join("a")).unwrap();
        assert!(heard());
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        assert!(heard());
        std::fs::write(d.join("a/b/saved.txt"), "2").unwrap();
        assert!(heard(), "a folder that was deleted and made again");
        drop(w);
        std::fs::write(d.join("new/deep/saved.txt"), "2").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(400)).is_err(), "nothing after the watch is dropped");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_folder_itself_going_asks_for_a_rescan() {
        let d = scratch("gone");
        let (tx, rx) = channel();
        let _w = watch(&d, Duration::from_millis(50), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        std::fs::remove_dir(&d).unwrap();
        let (_, rescan) = gather(&rx, |_, r| r);
        assert!(rescan);
    }

    #[test]
    fn nothing_is_reported_after_the_watch_is_dropped() {
        let d = scratch("drop");
        let (tx, rx) = channel();
        let w = watch(&d, Duration::from_millis(20), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        drop(w);
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(d.join("late"), b"x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A watch of `d` whose bursts come through the channel.
    fn heard(d: &Path, ms: u64) -> (Watch, Receiver<Burst>) {
        let (tx, rx) = channel();
        let w = watch(d, Duration::from_millis(ms), move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        (w, rx)
    }

    /// Issue 6346: the system's limit counts instances, and every open folder took one.
    #[test]
    fn many_folders_take_one_instance() {
        let d = scratch("one");
        let watches: Vec<_> = (0..40)
            .map(|i| {
                let sub = d.join(i.to_string());
                std::fs::create_dir(&sub).unwrap();
                (heard(&sub, 20), sub)
            })
            .collect();
        let instances = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
            .filter(|l| l.to_string_lossy().contains("inotify"))
            .count();
        assert_eq!(instances, 1);
        // and each hears its own folder only
        for (i, (_, sub)) in watches.iter().enumerate() {
            std::fs::write(sub.join(format!("f{i}")), b"x").unwrap();
        }
        for (i, ((_, rx), _)) in watches.iter().enumerate() {
            let (names, _) = gather(rx, |n, _| !n.is_empty());
            assert_eq!(names, vec![format!("f{i}")]);
        }
        drop(watches);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The kernel has one watch for a folder however often it is asked: the first pane to leave must not end it for the other.
    #[test]
    fn a_folder_watched_twice_is_heard_until_both_are_gone() {
        let d = scratch("twice");
        let (a, heard_a) = heard(&d, 20);
        let (b, heard_b) = heard(&d, 20);
        assert_eq!(a.wd, b.wd);
        std::fs::write(d.join("one"), b"x").unwrap();
        assert_eq!(gather(&heard_a, |n, _| !n.is_empty()).0, vec!["one"]);
        assert_eq!(gather(&heard_b, |n, _| !n.is_empty()).0, vec!["one"]);
        drop(a);
        std::fs::write(d.join("two"), b"x").unwrap();
        assert!(gather(&heard_b, |n, _| n.iter().any(|n| n == "two")).0.contains(&"two".to_string()));
        assert!(heard_a.recv_timeout(Duration::from_millis(100)).is_err());
        let (hub, wd) = (b.hub.clone(), b.wd);
        drop(b);
        assert!(!lock(&hub.folders).users.contains_key(&wd));
        // watched again after that
        let (_c, heard_c) = heard(&d, 20);
        std::fs::write(d.join("three"), b"x").unwrap();
        assert!(gather(&heard_c, |n, _| !n.is_empty()).0.contains(&"three".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_slow_callback_holds_up_no_other_folder() {
        let (slow, quick) = (scratch("slow"), scratch("quick"));
        let (release, held) = channel::<()>();
        let (began, busy) = channel();
        let w = watch(&slow, Duration::from_millis(10), move |_| {
            let _ = began.send(());
            let _ = held.recv_timeout(Duration::from_secs(20));
        })
        .unwrap();
        let (_q, rx) = heard(&quick, 10);
        std::fs::write(slow.join("a"), b"x").unwrap();
        busy.recv_timeout(Duration::from_secs(5)).unwrap();
        std::fs::write(quick.join("b"), b"x").unwrap();
        assert_eq!(gather(&rx, |n, _| !n.is_empty()).0, vec!["b"]);
        // nor does letting the slow one go wait for it
        let t = Instant::now();
        drop(w);
        assert!(t.elapsed() < Duration::from_secs(5));
        let _ = release.send(());
        let _ = std::fs::remove_dir_all(&slow);
        let _ = std::fs::remove_dir_all(&quick);
    }

    #[test]
    fn each_watch_of_a_folder_keeps_its_own_pause() {
        let d = scratch("pause");
        let (_a, soon) = heard(&d, 20);
        let (_b, late) = heard(&d, 1500);
        std::fs::write(d.join("x"), b"x").unwrap();
        assert_eq!(gather(&soon, |n, _| !n.is_empty()).0, vec!["x"]);
        assert!(late.try_recv().is_err(), "the longer pause is not over");
        assert_eq!(gather(&late, |n, _| !n.is_empty()).0, vec!["x"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_deleted_folder_made_again_is_watched_anew() {
        let d = scratch("again");
        let (old, gone) = heard(&d, 20);
        std::fs::remove_dir(&d).unwrap();
        assert!(gather(&gone, |_, r| r).1);
        std::fs::create_dir(&d).unwrap();
        let (_new, rx) = heard(&d, 20);
        // (the old watch goes after the new one came, as when a pane is loaded again)
        drop(old);
        std::fs::write(d.join("x"), b"x").unwrap();
        assert_eq!(gather(&rx, |n, _| !n.is_empty()).0, vec!["x"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The maintainer's request in issue 6346: each of several folders gets its own changes and no other's, also after one is gone.
    #[test]
    fn a_folder_that_goes_away_leaves_the_others_alone() {
        let d = scratch("others");
        let mut all: Vec<_> = (0..5)
            .map(|i| {
                let sub = d.join(format!("sub{i}"));
                std::fs::create_dir(&sub).unwrap();
                (heard(&sub, 20), sub)
            })
            .collect();
        let ((gone, rx), sub) = all.remove(2);
        std::fs::remove_dir(&sub).unwrap();
        assert!(gather(&rx, |_, r| r).1);
        // both while the watch of the deleted folder is still held and after it was let go
        let mut gone = Some(gone);
        for round in ["held", "let go"] {
            for (i, (_, sub)) in all.iter().enumerate() {
                std::fs::write(sub.join(format!("{round} {i}")), b"x").unwrap();
            }
            for (i, ((_, rx), _)) in all.iter().enumerate() {
                let own = format!("{round} {i}");
                let (mut names, mut rescan) = gather(rx, |n, _| n.contains(&own));
                // (and what may follow; one write can come in two bursts)
                while let Ok(b) = rx.recv_timeout(Duration::from_millis(60)) {
                    names.extend(b.names);
                    rescan |= b.rescan;
                }
                assert!(!rescan && names.contains(&own) && names.iter().all(|n| *n == own), "{own}: {names:?}, {rescan}");
            }
            gone.take();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A test cannot mount anything, so these are the events the kernel sends for an unmount.
    #[test]
    fn an_unmounted_folder_rescans_alone() {
        let hub = quiet_hub();
        let (a, twin, b) = (Arc::new(Inbox::default()), Arc::new(Inbox::default()), Arc::new(Inbox::default()));
        hub.add(&a, || Ok(1)).unwrap();
        hub.add(&twin, || Ok(1)).unwrap();
        hub.add(&b, || Ok(2)).unwrap();
        hub.hand_on(1, libc::IN_UNMOUNT, b"");
        hub.hand_on(1, libc::IN_IGNORED, b"");
        assert!(lock(&a.gathered).rescan && lock(&twin.gathered).rescan);
        assert!(lock(&b.gathered).burst.is_none());
        hub.remove(1, &a);
        hub.hand_on(2, libc::IN_CREATE, b"x");
        assert_eq!(lock(&b.gathered).names, vec!["x"]);
        assert!(!lock(&b.gathered).rescan);
    }

    #[test]
    fn a_renamed_folder_asks_for_a_rescan_and_its_new_name_can_be_watched() {
        let d = scratch("moved");
        let (from, to) = (d.join("from"), d.join("to"));
        std::fs::create_dir(&from).unwrap();
        let (old, rx) = heard(&from, 20);
        std::fs::rename(&from, &to).unwrap();
        assert!(gather(&rx, |_, r| r).1);
        let (_new, rx) = heard(&to, 20);
        drop(old);
        std::fs::write(to.join("x"), b"x").unwrap();
        assert_eq!(gather(&rx, |n, _| !n.is_empty()).0, vec!["x"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A hub nothing reads, for what depends on when the kernel's events come.
    fn quiet_hub() -> Hub {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        assert!(fd >= 0);
        Hub { ino: unsafe { OwnedFd::from_raw_fd(fd) }, folders: Mutex::default() }
    }

    #[test]
    fn a_full_queue_asks_every_folder_for_a_rescan() {
        let hub = quiet_hub();
        let (a, b) = (Arc::new(Inbox::default()), Arc::new(Inbox::default()));
        hub.add(&a, || Ok(1)).unwrap();
        hub.add(&b, || Ok(2)).unwrap();
        hub.hand_on(-1, libc::IN_Q_OVERFLOW, b"");
        assert!(lock(&a.gathered).rescan && lock(&b.gathered).rescan);
    }

    #[test]
    fn what_happens_while_a_folder_is_added_is_not_lost() {
        let hub = quiet_hub();
        let (a, b) = (Arc::new(Inbox::default()), Arc::new(Inbox::default()));
        hub.add(&a, || Ok(1)).unwrap();
        // the last watch of folder 1 goes while the kernel gives the same number out again: it must stay on
        hub.add(&b, || {
            hub.remove(1, &a);
            assert!(lock(&hub.folders).unused.contains(&1));
            hub.hand_on(1, libc::IN_CREATE, b"x");
            Ok(1)
        })
        .unwrap();
        assert!(lock(&b.gathered).rescan, "the event came before the watch was entered");
        let f = lock(&hub.folders);
        assert!(f.users.contains_key(&1) && f.unused.is_empty() && f.early.is_empty() && f.adding == 0);
        drop(f);
        // one that fails leaves nothing behind
        assert!(hub.add(&a, || anyhow::bail!("no")).is_err());
        assert_eq!(lock(&hub.folders).adding, 0);
    }

    #[test]
    fn watches_that_come_and_go_at_once_leave_the_last_one_hearing() {
        let d = scratch("rush");
        for round in 0..20 {
            let last = std::thread::scope(|s| {
                let come_and_go = || {
                    let mut w = heard(&d, 10);
                    for _ in 0..20 {
                        w = heard(&d, 10);
                    }
                    w
                };
                let rush: Vec<_> = (0..8).map(|_| s.spawn(come_and_go)).collect();
                let mut left: Vec<_> = rush.into_iter().map(|t| t.join().unwrap()).collect();
                left.pop().unwrap()
            });
            let name = format!("f{round}");
            std::fs::write(d.join(&name), b"x").unwrap();
            assert!(gather(&last.1, |n, _| n.contains(&name)).0.contains(&name), "round {round}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A watch as the folder organizer has it.
    fn arrivals(d: &Path, ms: u64) -> (TreeWatch, Receiver<Arrived>) {
        let (tx, rx) = channel();
        let w = watch_tree_paths(d, Duration::from_millis(ms), move |a| {
            let _ = tx.send(a);
        })
        .unwrap();
        // (the folders below are entered by the watch's own thread)
        let count = |d: &Path| {
            let mut todo = vec![d.to_path_buf()];
            let mut n = 0;
            while let Some(d) = todo.pop() {
                n += 1;
                todo.extend(std::fs::read_dir(d).unwrap().flatten().filter(|e| e.file_type().unwrap().is_dir() && !is_hidden(&e.file_name())).map(|e| e.path()));
            }
            n
        };
        let end = Instant::now() + Duration::from_secs(5);
        while lock(&w.folders).as_ref().unwrap().len() < count(d) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        (w, rx)
    }

    /// Everything reported until it has been quiet for `quiet`: the files (as text, below `d`) and whether a rescan was asked for.
    fn until_quiet(rx: &Receiver<Arrived>, d: &Path, quiet: u64) -> (Vec<String>, bool, usize) {
        let (mut paths, mut rescan, mut bursts) = (BTreeSet::new(), false, 0);
        let mut wait = Duration::from_secs(5);
        while let Ok(a) = rx.recv_timeout(wait) {
            paths.extend(a.paths.iter().map(|p| p.strip_prefix(d).unwrap().to_string_lossy().into_owned()));
            rescan |= a.rescan;
            bursts += 1;
            wait = Duration::from_millis(quiet);
        }
        (paths.into_iter().collect(), rescan, bursts)
    }

    #[test]
    fn a_burst_of_new_files_is_reported_once_with_their_paths() {
        let d = scratch("arrive");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/old.txt"), "x").unwrap();
        let (_w, rx) = arrivals(&d, 400);
        for i in 0..50 {
            std::fs::write(d.join(format!("a/b/f{i:02}")), "x").unwrap();
        }
        std::fs::write(d.join("top.txt"), "x").unwrap();
        let (files, rescan, bursts) = until_quiet(&rx, &d, 900);
        assert_eq!((files.len(), rescan, bursts), (51, false, 1), "{files:?}");
        assert!(files.contains(&"a/b/f49".to_string()) && files.contains(&"top.txt".to_string()));
        assert!(!files.iter().any(|f| f.contains("old")), "what lay there before is left alone");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn what_the_organizer_never_touches_wakes_nobody() {
        let (d, other) = (scratch("arrive-not"), scratch("arrive-other"));
        for sub in ["a", ".git/objects", "gone"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("a/x.txt"), "x").unwrap();
        std::os::unix::fs::symlink(&other, d.join("linked")).unwrap();
        let (w, rx) = arrivals(&d, 50);
        assert_eq!(lock(&w.folders).as_ref().unwrap().len(), 3, "the folder, a and gone");
        std::fs::write(other.join("unrelated.txt"), "x").unwrap();
        std::fs::write(d.join(".git/objects/aa"), "x").unwrap();
        std::fs::write(d.join("a/.hidden"), "x").unwrap();
        // a file or a folder that goes brings nothing new, and must not send the rules over the old files
        std::fs::remove_file(d.join("a/x.txt")).unwrap();
        std::fs::remove_dir(d.join("gone")).unwrap();
        std::fs::create_dir(d.join("empty")).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(700)).is_err());
        assert!(!w.folders.lock().unwrap().as_ref().unwrap().values().any(|p| p.ends_with("gone")));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn files_in_new_folders_are_found_and_those_of_a_moved_folder_are_not() {
        let (d, other) = (scratch("arrive-new"), scratch("arrive-from"));
        // a folder unpacked in one go, some of it before anyone can listen there
        let (_w, rx) = arrivals(&d, 100);
        for i in 0..30 {
            let sub = d.join(format!("new/{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("f"), "x").unwrap();
        }
        assert_eq!(until_quiet(&rx, &d, 600).0.len(), 30);
        std::fs::write(d.join("new/7/later"), "x").unwrap();
        assert_eq!(until_quiet(&rx, &d, 400).0, ["new/7/later"], "the new folders are listened to from then on");
        // an old folder moved here: its files are not new, the one just written is
        std::fs::create_dir(other.join("album")).unwrap();
        let old = std::fs::File::create(other.join("album/old.jpg")).unwrap();
        old.set_modified(std::time::UNIX_EPOCH).unwrap();
        drop(old);
        std::thread::sleep(Duration::from_millis(2600));
        std::fs::write(other.join("album/new.jpg"), "x").unwrap();
        std::fs::rename(other.join("album"), d.join("album")).unwrap();
        assert_eq!(until_quiet(&rx, &d, 400).0, ["album/new.jpg"]);
        // under its next name it is still heard
        std::fs::rename(d.join("album"), d.join("album 2")).unwrap();
        while rx.recv_timeout(Duration::from_millis(400)).is_ok() {}
        std::fs::write(d.join("album 2/more.jpg"), "x").unwrap();
        assert_eq!(until_quiet(&rx, &d, 400).0, ["album 2/more.jpg"]);
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn too_many_files_for_one_burst_ask_for_a_rescan() {
        let d = scratch("arrive-many");
        std::fs::create_dir(d.join("a")).unwrap();
        let (_w, rx) = arrivals(&d, 300);
        for i in 0..MAX_PATHS + 10 {
            std::fs::write(d.join(format!("a/{i}")), "").unwrap();
        }
        assert!(until_quiet(&rx, &d, 900).1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_tree_that_is_let_go_leaves_no_watch_behind() {
        let d = scratch("arrive-stop");
        for i in 0..200 {
            std::fs::create_dir_all(d.join(format!("{i}/sub"))).unwrap();
        }
        let (w, rx) = arrivals(&d, 20);
        let (hub, all) = (w.hub.clone(), lock(&w.folders).as_ref().unwrap().keys().copied().collect::<Vec<_>>());
        assert_eq!(all.len(), 401);
        drop(w);
        assert!(all.iter().all(|wd| !lock(&hub.folders).users.contains_key(wd)));
        std::fs::write(d.join("3/sub/late"), "x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        // dropped while its thread is still entering the folders
        for _ in 0..20 {
            let (tx, _rx) = channel();
            let w = watch_tree_paths(&d, Duration::from_millis(20), move |a| {
                let _ = tx.send(a);
            })
            .unwrap();
            let inbox = w.inbox.clone();
            drop(w);
            assert!(!lock(&hub.folders).users.values().flatten().any(|u| Arc::ptr_eq(u, &inbox)));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_of_a_tree_that_was_missed_is_looked_at_alone() {
        let hub = quiet_hub();
        let inbox = Arc::new(Inbox { tree: true, ..Default::default() });
        hub.add(&inbox, || {
            hub.hand_on(1, libc::IN_CREATE, b"x");
            Ok(1)
        })
        .unwrap();
        assert!(!lock(&inbox.gathered).rescan);
        assert_eq!(lock(&inbox.gathered).below.missed, [1]);
        let d = scratch("arrive-missed");
        std::fs::write(d.join("x"), "").unwrap();
        let burst = Burst { names: vec![], rescan: false, began_ms: 0, below: std::mem::take(&mut lock(&inbox.gathered).below) };
        assert_eq!(files_in(&burst, &Listened::from([(1, d.clone())]), &d), [d.join("x")]);
        // lost events are the one reason to look at all of it
        hub.hand_on(-1, libc::IN_Q_OVERFLOW, b"");
        assert!(lock(&inbox.gathered).rescan);
        let _ = std::fs::remove_dir_all(&d);
    }
}
