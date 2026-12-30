//! The files a global search finds (HyperSearch, Quick jump, a search from Home), from what the PC has:
//! 1. KDE's index (Baloo), which KDE owns and updates;
//! 2. where there is none, or it knows no such file: the names in the home folder (`home_names`), and for the rest of the disk
//!    `plocate` or `locate` when one is installed. Their database is a day old as a rule, so it alone would miss
//!    the file that was just downloaded.
//!
//! Only global searches use it: coverage of a
//! particular folder is not guaranteed, so a folder search still walks the disk.
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock};

use crate::home_names::Finder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State { Building, Ready, Failed }

static STATUS: AtomicU8 = AtomicU8::new(0);
static EXCLUDED: parking_lot::RwLock<Vec<PathBuf>> = parking_lot::RwLock::new(Vec::new());

static HOME: LazyLock<Arc<Finder>> = LazyLock::new(Finder::new);

pub(crate) fn set_excluded(dirs: &[PathBuf]) { *EXCLUDED.write() = dirs.to_vec(); }

pub fn start(_roots: Vec<PathBuf>, _dir: PathBuf) {
    HOME.reset();
    let ready = dirs::home_dir().is_some() || has_baloo();
    STATUS.store(if ready { 1 } else { 2 }, Ordering::Release);
}
pub fn stop() {
    STATUS.store(0, Ordering::Release);
    HOME.reset();
}
fn has_baloo() -> bool { crate::on_path("baloosearch6") && crate::on_path("timeout") }
/// (the index is KDE's: no saved one of ours goes out of date)
pub fn forget_made_otherwise(_dir: &Path, _left_out: &[String]) {}
pub fn running() -> bool { STATUS.load(Ordering::Acquire) == 1 }

pub fn status() -> Vec<(PathBuf, State, usize, usize)> {
    let state = match STATUS.load(Ordering::Acquire) {
        1 => State::Ready,
        2 => State::Failed,
        _ => return Vec::new(),
    };
    // The empty root is Home's all-indexed-files search, never a filesystem root.
    let mut all = vec![(PathBuf::new(), state, 0, 0)];
    // (the names read so far are found already: the root above stays ready)
    if HOME.building() {
        all.push((dirs::home_dir().unwrap_or_default(), State::Building, 0, 0));
    }
    all
}

pub fn local_roots(_hard_drives: bool) -> Vec<PathBuf> { Vec::new() }
pub fn roots_for_letters(_letters: &[String]) -> Vec<PathBuf> { Vec::new() }
pub fn entries_so_far() -> Vec<(PathBuf, usize)> { Vec::new() }
pub fn release_drive(_letter: char) -> usize { 0 }
/// The search window opens: the names in the home folder are read while the first letters are typed.
pub fn wake() {
    if running() && !has_baloo() && let Some(home) = dirs::home_dir() {
        HOME.refresh(&home);
    }
}

// Pass one literal word to Baloo. Its query operators and glob syntax differ
// from RustyFiles, so check the full expression again using the normal matcher.
fn term(pattern: &str) -> Option<&str> {
    pattern.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty() && !matches!(*s, "AND" | "OR"))
        .max_by_key(|s| s.len())
}

fn terms(pattern: &str) -> Vec<String> {
    let filter = rf_core::namefilter::parse(pattern);
    if let Some(word) = term(&filter.name) {
        return vec![word.to_owned()];
    }
    // A kind such as video expands to several extensions. Picking just one
    // would prevent the matcher from ever seeing the other formats.
    let mut words = Vec::new();
    for word in filter.exts.iter().filter_map(|ext| term(ext)).take(64) {
        if !words.is_empty() { words.push("OR".into()); }
        words.push(word.to_owned());
    }
    words
}

fn visible(path: &Path, hidden: bool, excluded: &[PathBuf]) -> bool {
    path.is_absolute() && !excluded.iter().any(|dir| path.starts_with(dir))
        && path.components().all(|c| match c {
            Component::RootDir => true,
            Component::Normal(name) => hidden || !name.as_encoded_bytes().starts_with(b"."),
            _ => false,
        })
}

type Rank<'a> = &'a (dyn Fn(&str) -> Option<i32> + Sync);

/// What an index program says, killed after a second: a stalled index must not tie up a search worker on each keystroke.
fn ask(program: &str, args: &[&str], words: &[String]) -> Option<Vec<u8>> {
    let output = Command::new("timeout")
        .args(["-k", "0.2s", "1s", program]).args(args).arg("--").args(words)
        .stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn paths(output: &[u8], separator: u8) -> impl Iterator<Item = PathBuf> {
    output.split(move |b| *b == separator).filter(|p| p.starts_with(b"/")).map(crate::home_names::path_of)
}

/// How many names an index program is asked for: it does not know which are the best ones.
fn limit(max: usize) -> String { max.saturating_mul(4).clamp(128, 4096).to_string() }

fn baloo(words: &[String], max: usize) -> Vec<PathBuf> {
    if !has_baloo() { return Vec::new(); }
    let said = ask("baloosearch6", &["--scope", "filename", "-l", &limit(max)], words);
    said.map(|out| paths(&out, b'\n').collect()).unwrap_or_default()
}

/// The files `plocate`, or else `locate` (mlocate's or findutils': the options are the same), has in its database.
fn locate(words: &[String], max: usize) -> Vec<PathBuf> {
    // (one word only: plocate takes several as "all of them" and the others as "one of them")
    let [_] = words else { return Vec::new() };
    let Some(program) = ["plocate", "locate"].into_iter().find(|p| crate::on_path(p)) else { return Vec::new() };
    if !crate::on_path("timeout") { return Vec::new(); }
    // (it ends with 1 when it finds nothing or has no database yet)
    let said = ask(program, &["-i", "-b", "-0", "-l", &limit(max)], words);
    said.map(|out| paths(&out, 0).filter(|p| of_use(p)).collect()).unwrap_or_default()
}

/// Whether a path from a database that may be days old is there, may be read, and is not in a folder the home folder's search
/// leaves out too.
fn of_use(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if path.components().any(|c| crate::home_names::is_skipped(c.as_os_str())) { return false; }
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: the name is a string that ends in 0
    unsafe { libc::access(name.as_ptr(), libc::R_OK) == 0 }
}

/// The best of a program's paths by their names, with whether each is a folder.
fn ranked(paths: Vec<PathBuf>, dirs_only: bool, max: usize, rank: Rank<'_>, allowed: &dyn Fn(&Path) -> bool) -> Vec<(i32, PathBuf, bool)> {
    let mut hits: Vec<_> = paths.into_iter().filter(|p| allowed(p))
        .filter_map(|p| Some((rank(&p.file_name().map(OsStr::to_string_lossy)?)?, p))).collect();
    hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    hits.into_iter().filter_map(|(score, path)| {
        let dir = path.metadata().ok()?.is_dir();
        (!dirs_only || dir).then_some((score, path, dir))
    }).take(max).collect()
}

/// The names of the home folder first, then the rest of the disk; the better name still wins over both.
fn joined(mut home: Vec<(i32, PathBuf, bool)>, rest: Vec<(i32, PathBuf, bool)>, max: usize) -> Vec<(i32, PathBuf, bool)> {
    let known: std::collections::HashSet<PathBuf> = home.iter().map(|(_, p, _)| p.clone()).collect();
    home.extend(rest.into_iter().filter(|(_, p, _)| !known.contains(p)));
    home.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));
    home.truncate(max);
    home
}

fn find(pattern: &str, under: &Path, hidden: bool, dirs_only: bool, max: usize, rank: Rank<'_>) -> Option<Vec<(i32, PathBuf, bool)>> {
    if !under.as_os_str().is_empty() || !running() { return None; }
    if max == 0 { return Some(Vec::new()); }
    let words = terms(pattern);
    if words.is_empty() { return Some(Vec::new()); }
    let excluded = EXCLUDED.read().clone();
    let allowed = |p: &Path| visible(p, hidden, &excluded);
    let hits = ranked(baloo(&words, max), dirs_only, max, rank, &allowed);
    // (none: also what a Baloo says that is installed and switched off)
    if !hits.is_empty() { return Some(hits); }
    let home = dirs::home_dir().map(|home| HOME.names(&home, hidden).read().find(dirs_only, max, rank, &allowed)).unwrap_or_default();
    Some(joined(home, ranked(locate(&words, max), dirs_only, max, rank, &allowed), max))
}

pub fn search(query: &str, under: &Path, hidden: bool, max: usize) -> Option<Vec<PathBuf>> {
    let matches = crate::search::name_matcher(query);
    let rank = |name: &str| matches(name).then_some(0);
    Some(find(query, under, hidden, false, max, &rank)?.into_iter().map(|(_, path, _)| path).collect())
}

pub fn search_ranked(query: &str, under: &Path, hidden: bool, max: usize, rank: Rank<'_>) -> Option<Vec<(i32, PathBuf)>> {
    Some(search_ranked_entries(query, under, hidden, false, max, rank)?.into_iter()
        .map(|(score, path, _)| (score, path)).collect())
}

/// Compares every name in the home folder with one that is nearly right. Not Baloo's: it answers for whole words only.
pub fn search_every_name(under: &Path, hidden: bool, max: usize, rank: Rank<'_>) -> Option<Vec<(i32, PathBuf)>> {
    if !under.as_os_str().is_empty() || !running() || has_baloo() { return None; }
    let excluded = EXCLUDED.read().clone();
    let found = HOME.names(&dirs::home_dir()?, hidden).read().find(false, max, rank, &|p| visible(p, hidden, &excluded));
    Some(found.into_iter().map(|(score, path, _)| (score, path)).collect())
}

pub fn search_ranked_entries(pattern: &str, under: &Path, hidden: bool, dirs_only: bool, max: usize, rank: Rank<'_>) -> Option<Vec<(i32, PathBuf, bool)>> {
    let glob = pattern.contains(['*', '?']).then(|| crate::search::name_matcher(pattern));
    let rank = |name: &str| if glob.as_ref().is_some_and(|matches| !matches(name)) { None } else { rank(name) };
    find(pattern, under, hidden, dirs_only, max, &rank)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_folder_search_never_claims_index_coverage() {
        assert!(search("report", Path::new("/tmp"), false, 10).is_none());
    }

    #[test]
    fn baloo_gets_a_literal_word_even_for_a_glob() {
        assert_eq!(term("*.pdf"), Some("pdf"));
        assert_eq!(term("--ação?.md"), Some("ação"));
        assert_eq!(term("*?"), None);
        assert_eq!(terms("ext:png,jpg"), ["png", "OR", "jpg"]);
        assert_eq!(terms("cat -ext:jpeg"), ["cat"]);
        assert_eq!(terms("ext"), ["ext"]);
    }

    #[test]
    fn filter_hidden_ancestors_and_excluded_trees() {
        let excluded = [PathBuf::from("/home/u/cache")];
        for name in ["/home/u/.a/x", "/home/u/cache/x", "/home/u/../x", "relative"] {
            assert!(!visible(Path::new(name), false, &excluded));
        }
        assert!(visible(Path::new("/home/u/.a/x"), true, &excluded));
        assert!(visible(Path::new("/home/u/cache2/x"), false, &excluded));
    }

    #[test]
    fn the_answers_of_the_index_programs_are_read() {
        let baloo = b"/home/u/a b.txt\nElapsed: 0.5 msecs\n\n";
        assert_eq!(paths(baloo, b'\n').collect::<Vec<_>>(), [PathBuf::from("/home/u/a b.txt")]);
        // plocate -0 ends each name with a 0: a line break in a name stays in it
        assert_eq!(paths(b"/srv/one\ntwo.txt\0/srv/three\0", 0).collect::<Vec<_>>(), [PathBuf::from("/srv/one\ntwo.txt"), "/srv/three".into()]);
        assert_eq!(paths(b"", 0).count(), 0);
        assert_eq!((limit(1), limit(60), limit(usize::MAX)), ("128".into(), "240".into(), "4096".into()));
        assert!(ask("false", &[], &[]).is_none() && ask("sleep", &[], &["5".into()]).is_none(), "a program that fails or hangs has no answer");
        assert_eq!(ask("echo", &["-n"], &[]).as_deref(), Some(&b"--"[..]));
    }

    #[test]
    fn an_old_database_gives_only_files_that_are_there_and_readable() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("rf-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("node_modules")).unwrap();
        for f in ["here report.txt", "secret report.txt", "node_modules/report.js"] {
            std::fs::write(d.join(f), b"x").unwrap();
        }
        std::fs::set_permissions(d.join("secret report.txt"), std::fs::Permissions::from_mode(0)).unwrap();
        assert!(of_use(&d.join("here report.txt")) && !of_use(&d.join("gone report.txt")) && !of_use(&d.join("node_modules/report.js")));
        // (root reads everything)
        if unsafe { libc::geteuid() } != 0 {
            assert!(!of_use(&d.join("secret report.txt")));
        }
        let rank = |n: &str| n.contains("report").then_some(n.len() as i32);
        let hits = ranked(vec![d.join("gone report.txt"), d.join("here report.txt"), d.join("other")], false, 10, &rank, &|_| true);
        assert_eq!(hits, [(15, d.join("here report.txt"), false)]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_file_both_searches_found_is_listed_once() {
        let hit = |score: i32, path: &str| (score, PathBuf::from(path), false);
        let got = joined(vec![hit(5, "/home/u/a"), hit(1, "/home/u/b")], vec![hit(5, "/usr/a"), hit(3, "/usr/c"), hit(5, "/home/u/a")], 3);
        assert_eq!(got, [hit(5, "/home/u/a"), hit(5, "/usr/a"), hit(3, "/usr/c")]);
    }
}
