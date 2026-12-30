//! The names of the files in the user's home folder, for the searches that ask for a file anywhere (HyperSearch, Quick jump, a
//! search from Home) on a PC without a file index of its own.
//!
//! WHY. Most Linux desktops have no Baloo, and those searches found apps and recent files only. GNOME's index is no help: it covers
//! Documents, Downloads, Music, Pictures and Videos but no other folder, `localsearch search` looks inside the files as well, and
//! asking it a question starts its indexer where it was not running.
//!
//! HOW. The home folder is walked once and its names are kept: every key typed looks through that list (some 10 ms for 400 000
//! names) and none starts a walk. Nothing is walked until somebody searches; the list is made again by a search that finds it older
//! than [`FRESH`], and let go of when nobody searched for [`IDLE`]. There is one walk at a time, a new one stops the one before it.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};
use rayon::prelude::*;

/// A list younger than this answers as it is.
const FRESH: Duration = Duration::from_secs(20);
/// An older one still answers while a new one is made, up to this age; after that the search waits for the new one.
const STALE: Duration = Duration::from_secs(120);
/// How long after its start a walk is waited for. A search then answers with the names there are so far.
const WAIT: Duration = Duration::from_secs(1);
/// The list is let go of when nobody searched for this long.
const IDLE: Duration = Duration::from_secs(5 * 60);

/// Folders that hold thousands of files nobody looks for by name. A Rust project's `target` and other programs' caches are known
/// by the `CACHEDIR.TAG` file in them: a folder of the user's that is only called "target" is searched.
const SKIPPED: &[&str] = &[".git", "node_modules", ".cache", "__pycache__"];

pub(crate) fn is_skipped(name: &OsStr) -> bool {
    // (`.Trash-1000`: a drive's trash)
    SKIPPED.iter().any(|s| name == OsStr::new(s)) || name.as_bytes().starts_with(b".Trash")
}

/// How far a walk goes.
#[derive(Clone, Copy)]
struct Limits {
    depth: usize,
    /// (a name costs about 35 bytes: some 35 MB at most)
    names: usize,
    time: Duration,
}

const LIMITS: Limits = Limits { depth: 24, names: 1_000_000, time: Duration::from_secs(20) };

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
    /// (what it leads to is looked up when it is a result)
    Link,
}

struct Item {
    dir: u32,
    /// Where its name ends in `text`; it starts where the one before ends.
    end: u32,
    kind: Kind,
}

/// The names, those near the top of the home folder first.
#[derive(Default)]
pub(crate) struct Names {
    dirs: Vec<PathBuf>,
    text: Vec<u8>,
    items: Vec<Item>,
}

/// One folder read: its path, and the names in it.
type Read = (PathBuf, Vec<(OsString, Kind)>);

impl Names {
    fn name(&self, i: usize) -> &[u8] {
        let from = if i == 0 { 0 } else { self.items[i - 1].end as usize };
        &self.text[from..self.items[i].end as usize]
    }

    fn path(&self, i: usize) -> PathBuf {
        self.dirs[self.items[i].dir as usize].join(OsStr::from_bytes(self.name(i)))
    }

    fn add(&mut self, (dir, names): Read) {
        let at = self.dirs.len() as u32;
        self.dirs.push(dir);
        for (name, kind) in names {
            self.text.extend_from_slice(name.as_bytes());
            self.items.push(Item { dir: at, end: self.text.len() as u32, kind });
        }
    }

    /// The `max` best names by `rank` that `allowed` lets through and that are still there; of equals, the one nearer to the top
    /// of the home folder.
    pub(crate) fn find(&self, dirs_only: bool, max: usize, rank: &(dyn Fn(&str) -> Option<i32> + Sync), allowed: &dyn Fn(&Path) -> bool) -> Vec<(i32, PathBuf, bool)> {
        let mut hits: Vec<(i32, usize)> = (0..self.items.len())
            .into_par_iter()
            .with_min_len(4096)
            .filter(|&i| !dirs_only || self.items[i].kind != Kind::File)
            .filter_map(|i| Some((rank(&String::from_utf8_lossy(self.name(i)))?, i)))
            .collect();
        hits.sort_unstable_by_key(|&(score, i)| (Reverse(score), i));
        hits.into_iter()
            .map(|(score, i)| (score, self.path(i)))
            .filter(|(_, p)| allowed(p))
            .filter_map(|(score, p)| {
                let dir = p.metadata().ok()?.is_dir();
                (!dirs_only || dir).then_some((score, p, dir))
            })
            .take(max)
            .collect()
    }
}

/// The names in one folder. None for a cache by its own word.
fn read(dir: PathBuf, hidden: bool, top: bool) -> Read {
    let mut names = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else { return (dir, names) };
    for e in rd.flatten() {
        let name = e.file_name();
        if !top && name == "CACHEDIR.TAG" {
            return (dir, Vec::new());
        }
        if is_skipped(&name) || (!hidden && name.as_bytes().starts_with(b".")) {
            continue;
        }
        let Ok(t) = e.file_type() else { continue };
        names.push((name, if t.is_dir() { Kind::Dir } else if t.is_symlink() { Kind::Link } else { Kind::File }));
    }
    (dir, names)
}

#[derive(Debug, PartialEq, Eq)]
enum End {
    Whole,
    /// One of the limits was reached.
    Cut,
    Stopped,
}

/// Walks `root` level by level, so that a limit leaves out the deepest folders. Links are listed and not followed; the folders in
/// `not_into` are listed and not entered.
fn walk(root: &Path, hidden: bool, not_into: &HashSet<PathBuf>, limits: Limits, stop: &AtomicBool, out: &RwLock<Names>) -> End {
    let until = Instant::now() + limits.time;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .thread_name(|i| format!("rf-names-{i}"))
        // SAFETY: plain system call on the current thread, no pointers
        .start_handler(|_| unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 5);
        })
        .build();
    let Ok(pool) = pool else { return End::Cut };
    let mut level = vec![root.to_path_buf()];
    for depth in 0..limits.depth {
        let mut next = Vec::new();
        for some in level.chunks(256) {
            if stop.load(Ordering::Relaxed) {
                return End::Stopped;
            }
            if Instant::now() >= until || out.read().items.len() >= limits.names {
                return End::Cut;
            }
            let found: Vec<Read> = pool.install(|| some.par_iter().map(|d| read(d.clone(), hidden, depth == 0)).collect());
            let mut out = out.write();
            for folder in found {
                let inside = folder.1.iter().filter(|(_, kind)| *kind == Kind::Dir).map(|(name, _)| folder.0.join(name));
                next.extend(inside.filter(|d| !not_into.contains(d) && !d.ends_with(".local/share/Trash")));
                out.add(folder);
            }
        }
        if next.is_empty() {
            return End::Whole;
        }
        level = next;
    }
    End::Cut
}

#[derive(Clone)]
struct List {
    names: Arc<RwLock<Names>>,
    hidden: bool,
    began: Instant,
}

struct Walk {
    list: List,
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    /// The last list that was finished.
    done: Option<List>,
    /// The one being made.
    walk: Option<Walk>,
    /// Whether the last search wanted hidden names too.
    hidden: bool,
    used: Option<Instant>,
}

/// The list of one folder's names and what keeps it up to date.
pub(crate) struct Finder {
    state: Mutex<State>,
    changed: Condvar,
}

impl Finder {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::default(), changed: Condvar::new() })
    }

    /// Whether the first list is being made: names may still be missing.
    pub(crate) fn building(&self) -> bool {
        let s = self.state.lock();
        s.walk.as_ref().is_some_and(|w| s.done.as_ref().is_none_or(|d| w.list.hidden && !d.hidden))
    }

    /// Stops a walk and forgets the names.
    pub(crate) fn reset(&self) {
        let mut s = self.state.lock();
        if let Some(w) = s.walk.take() {
            w.stop.store(true, Ordering::Relaxed);
        }
        s.done = None;
        self.changed.notify_all();
    }

    /// Makes a new list when there is no fresh one. Does not wait for it.
    pub(crate) fn refresh(self: &Arc<Self>, root: &Path) {
        let mut s = self.state.lock();
        let hidden = s.hidden;
        self.renew(&mut s, root, hidden);
    }

    fn renew(self: &Arc<Self>, s: &mut State, root: &Path, hidden: bool) {
        s.used = Some(Instant::now());
        let good = |l: &List| l.hidden || !hidden;
        if s.done.as_ref().is_some_and(|d| good(d) && d.began.elapsed() < FRESH) || s.walk.as_ref().is_some_and(|w| good(&w.list)) {
            return;
        }
        if let Some(w) = s.walk.take() {
            w.stop.store(true, Ordering::Relaxed);
        }
        let list = List { names: Arc::default(), hidden, began: Instant::now() };
        let stop = Arc::new(AtomicBool::new(false));
        let (me, root, made, stopped) = (self.clone(), root.to_path_buf(), list.clone(), stop.clone());
        if std::thread::Builder::new().name("rf-names".into()).spawn(move || me.make(&root, made, &stopped)).is_ok() {
            s.walk = Some(Walk { list, stop });
        }
    }

    /// The walk's own thread. It stays (asleep) to let go of the names once nobody searches any more.
    fn make(&self, root: &Path, list: List, stop: &AtomicBool) {
        // (a share or a phone mounted in the home folder can take minutes, and its files are not this PC's)
        let end = walk(root, list.hidden, &crate::devices::slow_mounts(), LIMITS, stop, &list.names);
        if end == End::Stopped {
            return;
        }
        {
            let mut n = list.names.write();
            (n.dirs.shrink_to_fit(), n.text.shrink_to_fit(), n.items.shrink_to_fit());
            log::info!("search: {} names in {} listed in {:?} ({end:?})", n.items.len(), root.display(), list.began.elapsed());
        }
        let mut s = self.state.lock();
        // (stopped after its last folder)
        if stop.load(Ordering::Relaxed) {
            return;
        }
        s.walk = None;
        s.done = Some(list.clone());
        self.changed.notify_all();
        while s.done.as_ref().is_some_and(|d| Arc::ptr_eq(&d.names, &list.names)) {
            let until = s.used.map_or_else(Instant::now, |u| u + IDLE);
            if Instant::now() >= until {
                s.done = None;
                return;
            }
            self.changed.wait_until(&mut s, until);
        }
    }

    /// The names to search now. Waits for a list being made only when there is none that will do, and not for long: what it has so
    /// far answers then, and [`Finder::building`] says so.
    pub(crate) fn names(self: &Arc<Self>, root: &Path, hidden: bool) -> Arc<RwLock<Names>> {
        let mut s = self.state.lock();
        s.hidden = hidden;
        self.renew(&mut s, root, hidden);
        loop {
            let done = s.done.as_ref().filter(|d| d.hidden || !hidden);
            if let Some(d) = done.filter(|d| d.began.elapsed() < STALE) {
                return d.names.clone();
            }
            let Some(w) = &s.walk else { return done.map(|d| d.names.clone()).unwrap_or_default() };
            let until = w.list.began + WAIT;
            if Instant::now() >= until {
                return done.unwrap_or(&w.list).names.clone();
            }
            self.changed.wait_until(&mut s, until);
        }
    }
}

/// The path a program wrote, whatever its bytes.
pub(crate) fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rf-names-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["Documents/2026/deep", "app/node_modules/x", "app/target/debug", "target", ".config/tool", ".cache/x", ".local/share/Trash/files"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in [
            "Report.txt", "Documents/report2.txt", "Documents/2026/deep/old report.md", "app/node_modules/x/report.js", "app/target/CACHEDIR.TAG",
            "app/target/debug/report.o", "target/report of the shooting.txt", ".config/tool/report.conf", ".cache/x/report", ".local/share/Trash/files/report",
        ] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        root
    }

    fn list(root: &Path, hidden: bool, limits: Limits) -> (Names, End) {
        let out = RwLock::default();
        let end = walk(root, hidden, &HashSet::new(), limits, &AtomicBool::new(false), &out);
        (out.into_inner(), end)
    }

    fn found(names: &Names, root: &Path, word: &str) -> Vec<String> {
        let rank = |n: &str| n.to_lowercase().contains(word).then_some(1);
        names.find(false, 100, &rank, &|_| true).into_iter().map(|(_, p, _)| p.strip_prefix(root).unwrap().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn the_users_files_are_found_and_caches_and_hidden_folders_are_not() {
        let root = tree("walk");
        std::os::unix::fs::symlink(&root, root.join("Documents/report loop")).unwrap();
        let (names, end) = list(&root, false, LIMITS);
        assert_eq!(end, End::Whole);
        let mut got = found(&names, &root, "report");
        assert_eq!(got[0], "Report.txt", "the nearest to the top comes first");
        got.sort();
        assert_eq!(got, ["Documents/2026/deep/old report.md", "Documents/report loop", "Documents/report2.txt", "Report.txt", "target/report of the shooting.txt"]);
        let (names, _) = list(&root, true, LIMITS);
        let got = found(&names, &root, "report");
        assert!(got.contains(&".config/tool/report.conf".to_string()), "hidden files when they are asked for");
        assert_eq!(got.len(), 6, "never the caches and the trash: {got:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_best_names_come_first_and_deleted_ones_not_at_all() {
        use std::os::unix::ffi::OsStrExt;
        let root = tree("rank");
        std::fs::write(root.join(OsStr::from_bytes(b"report \xff.txt")), b"x").unwrap();
        let (names, _) = list(&root, false, LIMITS);
        std::fs::remove_file(root.join("Report.txt")).unwrap();
        let rank = |n: &str| if n == "report2.txt" { Some(9) } else { n.contains("eport").then_some(1) };
        let hits = names.find(false, 2, &rank, &|p| !p.starts_with(root.join("target")));
        assert_eq!(hits[0], (9, root.join("Documents/report2.txt"), false));
        assert_eq!(hits[1].1, root.join(OsStr::from_bytes(b"report \xff.txt")), "a name that is no text keeps its bytes");
        let dirs = names.find(true, 10, &|n| (n == "2026" || n.contains("eport")).then_some(1), &|_| true);
        assert_eq!(dirs, [(1, root.join("Documents/2026"), true)]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_walk_ends_at_its_limits_and_when_it_is_stopped() {
        let root = tree("limits");
        let (names, end) = list(&root, false, Limits { depth: 2, ..LIMITS });
        assert_eq!(end, End::Cut);
        assert!(!found(&names, &root, "report").iter().any(|p| p.contains("deep")), "the deepest folders are the ones left out");
        assert_eq!(list(&root, false, Limits { names: 1, ..LIMITS }).1, End::Cut);
        assert_eq!(list(&root, false, Limits { time: Duration::ZERO, ..LIMITS }).1, End::Cut);
        assert_eq!(walk(&root, false, &HashSet::new(), LIMITS, &AtomicBool::new(true), &RwLock::default()), End::Stopped);
        let out = RwLock::default();
        assert_eq!(walk(&root, false, &HashSet::from([root.join("Documents")]), LIMITS, &AtomicBool::new(false), &out), End::Whole);
        assert!(found(&out.into_inner(), &root, "report2").is_empty(), "a network mount is not entered");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn searches_share_one_list_until_it_is_old_or_too_small() {
        let root = tree("finder");
        let f = Finder::new();
        assert!(!f.building());
        let first = f.names(&root, false);
        assert!(!f.building(), "a small folder is whole when the search answers");
        assert_eq!(found(&first.read(), &root, "report2"), ["Documents/report2.txt"]);
        std::fs::write(root.join("report3.txt"), b"x").unwrap();
        assert!(Arc::ptr_eq(&first, &f.names(&root, false)), "the next key typed starts no walk");
        // hidden names are not in that list
        let more = f.names(&root, true);
        assert_eq!(found(&more.read(), &root, "report.conf"), [".config/tool/report.conf"]);
        assert!(Arc::ptr_eq(&more, &f.names(&root, false)), "the larger list serves both");
        // an old list is made again, and waited for when it is very old
        f.state.lock().done.as_mut().unwrap().began = Instant::now().checked_sub(STALE).unwrap();
        assert_eq!(found(&f.names(&root, false).read(), &root, "report3"), ["report3.txt"]);
        f.reset();
        assert!(f.state.lock().done.is_none() && f.state.lock().walk.is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_new_walk_stops_the_one_before_it() {
        let root = tree("stop");
        let f = Finder::new();
        let old = Arc::new(AtomicBool::new(false));
        let list = List { names: Arc::default(), hidden: false, began: Instant::now() };
        f.state.lock().walk = Some(Walk { list, stop: old.clone() });
        assert!(f.building());
        f.names(&root, true);
        assert!(old.load(Ordering::Relaxed));
        f.reset();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `cargo test -- --ignored --nocapture the_real_home_folder`: how long it takes on this PC. Only reads names.
    #[test]
    #[ignore = "reads the whole home folder"]
    fn the_real_home_folder_is_listed_in_seconds() {
        let home = dirs::home_dir().unwrap();
        let f = Finder::new();
        let began = Instant::now();
        let first = f.names(&home, false);
        println!("first answer after {:?}, {} names, building: {}", began.elapsed(), first.read().items.len(), f.building());
        while f.building() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let names = f.names(&home, false);
        let n = names.read();
        println!("whole after {:?}: {} names, {} folders, {} MB", began.elapsed(), n.items.len(), n.dirs.len(), (n.text.len() + n.items.len() * size_of::<Item>()) >> 20);
        let matches = crate::search::name_matcher("report");
        let look = Instant::now();
        let hits = n.find(false, 60, &|name| matches(name).then_some(1), &|_| true);
        println!("{} hits in {:?}", hits.len(), look.elapsed());
        assert!(!n.items.is_empty());
    }
}
