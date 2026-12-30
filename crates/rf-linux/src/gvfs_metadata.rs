//! Reading of GVfs' metadata store, where GNOME's Files, Nemo and Caja keep the icon a folder was given (`metadata::custom-icon`
//! and `metadata::custom-icon-name`).
//!
//! WHY THE FILES ARE READ HERE. The way in from outside is `gio info`, a process for each folder: far too much for a list that asks
//! about every folder in it. GLib itself reads these files directly in every program and only writes through a daemon, and so does
//! this. The format is `metadata/metatree.c` in GVfs, version 1 since 2009; another version is not read. All numbers are big-endian.
//!
//! The store is a folder of trees, one for the home folder, one for each other volume by its UUID, and `root` for the rest. A tree is
//! a file that is only ever replaced whole, and beside it a journal of what changed since, which is appended to in place. The newest
//! entry about a path wins, then the tree.
//!
//! Every length and position in a file is checked: a damaged store has no icons.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ICON: &[u8] = b"custom-icon";
const ICON_NAME: &[u8] = b"custom-icon-name";
/// The largest store read (one with notes on tens of thousands of files is a few MB).
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// The icon the user gave `dir` in a GNOME-like file manager.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CustomIcon {
    /// A `file://` address, or a path relative to the folder.
    Address(String),
    /// A name in the icon theme.
    Name(String),
}

pub(crate) fn custom_icon(dir: &Path) -> Option<CustomIcon> {
    let store = crate::openwith::Dirs::from_env().data.first()?.join("gvfs-metadata");
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    custom_icon_in(&store, &home, dir)
}

fn custom_icon_in(store: &Path, home: &Path, dir: &Path) -> Option<CustomIcon> {
    // (most desktops that are not GNOME-like have no store at all: one look and done)
    if !store.is_dir() {
        return None;
    }
    let (name, path) = place_of(home, dir)?;
    let tree = tree(&store.join(name))?;
    let text = |key| tree.lookup(&path, key).and_then(|v| String::from_utf8(v).ok()).filter(|v| !v.is_empty());
    text(ICON).map(CustomIcon::Address).or_else(|| text(ICON_NAME).map(CustomIcon::Name))
}

/// The tree that holds `dir` and its path in there. As GVfs does it: the links in the path to it are followed, a link at its end
/// is not.
fn place_of(home: &Path, dir: &Path) -> Option<(String, Vec<u8>)> {
    let name = dir.file_name()?;
    let real = std::fs::canonicalize(dir.parent()?).ok()?.join(name);
    let dev = std::fs::symlink_metadata(&real).ok()?.dev();
    let home = std::fs::canonicalize(home).ok();
    if let Some(home) = home
        && let Ok(rest) = real.strip_prefix(&home)
        && std::fs::metadata(&home).is_ok_and(|m| m.dev() == dev)
    {
        return Some(("home".into(), below_root(rest)));
    }
    if let Some(uuid) = uuid_of(dev) {
        let mut point = real.as_path();
        while let Some(up) = point.parent().filter(|up| std::fs::symlink_metadata(up).is_ok_and(|m| m.dev() == dev)) {
            point = up;
        }
        if point != Path::new("/") {
            // (a bind mount shows a folder of the volume: the path in the tree starts at the volume)
            let inside = mount_root(&std::fs::read("/proc/self/mountinfo").unwrap_or_default(), point).unwrap_or_else(|| PathBuf::from("/"));
            let rest = inside.strip_prefix("/").ok()?.join(real.strip_prefix(point).ok()?);
            return Some((format!("uuid-{uuid}"), below_root(&rest)));
        }
    }
    Some(("root".into(), real.as_os_str().as_bytes().to_vec()))
}

fn below_root(rest: &Path) -> Vec<u8> {
    let mut path = b"/".to_vec();
    path.extend_from_slice(rest.as_os_str().as_bytes());
    path
}

/// The UUID of the volume `dev`, as udev writes it in its link names. A file system without a device of its own (btrfs, tmpfs, a
/// network share) has none, and is in the `root` tree.
fn uuid_of(dev: u64) -> Option<String> {
    std::fs::read_dir("/dev/disk/by-uuid").ok()?.flatten().find(|e| std::fs::metadata(e.path()).is_ok_and(|m| m.rdev() == dev)).map(|e| e.file_name().to_string_lossy().into_owned())
}

/// The folder of its volume that is mounted at `point`, from `/proc/self/mountinfo`.
fn mount_root(mountinfo: &[u8], point: &Path) -> Option<PathBuf> {
    String::from_utf8_lossy(mountinfo).lines().find_map(|l| {
        let mut fields = l.split(' ').skip(3);
        let (root, at) = (fields.next()?, fields.next()?);
        (Path::new(&crate::devices::unescape(at)) == point).then(|| PathBuf::from(crate::devices::unescape(root)))
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// The files
// ---------------------------------------------------------------------------------------------------------------------

/// What tells that a tree or its journal changed: the tree's file (replaced whole), and how many entries the journal has. The
/// journal's time is no help, as it is written through shared memory.
type Stamp = (u64, u64, i64, i64, u32);

/// The trees read so far. Few: one for each volume.
static TREES: parking_lot::Mutex<Option<HashMap<PathBuf, (Stamp, Arc<Tree>)>>> = parking_lot::Mutex::new(None);

fn tree(file: &Path) -> Option<Arc<Tree>> {
    let mut f = std::fs::File::open(file).ok()?;
    let m = f.metadata().ok()?;
    let mut head = [0; 32];
    f.read_exact_at(&mut head, 0).ok()?;
    let mut journal_name = file.as_os_str().to_owned();
    journal_name.push(format!("-{:08x}.log", number(&head, 12)?));
    let journal = std::fs::File::open(PathBuf::from(journal_name)).ok();
    let entries = journal.as_ref().and_then(|j| {
        let mut head = [0; 20];
        j.read_exact_at(&mut head, 0).ok()?;
        number(&head, 16)
    });
    let stamp = (m.ino(), m.len(), m.mtime(), m.mtime_nsec(), entries.unwrap_or(0));
    let mut trees = TREES.lock();
    let trees = trees.get_or_insert_with(HashMap::new);
    if let Some((s, t)) = trees.get(file)
        && *s == stamp
    {
        return Some(t.clone());
    }
    let read = |f: &mut std::fs::File| {
        let mut bytes = Vec::new();
        f.take(MAX_FILE).read_to_end(&mut bytes).ok().map(|_| bytes)
    };
    let journal = journal.and_then(|mut j| read(&mut j)).unwrap_or_default();
    let tree = Arc::new(Tree::new(read(&mut f)?, &journal)?);
    trees.insert(file.to_path_buf(), (stamp, tree.clone()));
    Some(tree)
}

/// The big-endian number at `at`.
fn number(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// The bytes from `at` to the next zero.
fn text(b: &[u8], at: usize) -> Option<&[u8]> {
    let rest = b.get(at..)?;
    rest.get(..rest.iter().position(|c| *c == 0)?)
}

/// A change in the journal, as far as icons are concerned.
#[derive(Debug)]
enum Change {
    Set { path: Vec<u8>, key: Vec<u8>, value: Option<Vec<u8>> },
    /// All that is known of `path` and what is below it came from `from` (a file or folder was copied or moved).
    Copied { path: Vec<u8>, from: Vec<u8> },
    Removed { path: Vec<u8> },
}

struct Tree {
    bytes: Vec<u8>,
    root: usize,
    /// The numbers the two keys have in the tree.
    keys: [Option<u32>; 2],
    changes: Vec<Change>,
}

impl Tree {
    fn new(bytes: Vec<u8>, journal: &[u8]) -> Option<Tree> {
        if bytes.get(..7)? != b"\xda\x1ameta\x01" {
            return None;
        }
        let names = number(&bytes, 20)? as usize;
        let id = |key: &[u8]| {
            (0..number(&bytes, names)?).find(|i| number(&bytes, names + 4 + *i as usize * 4).and_then(|p| text(&bytes, p as usize)) == Some(key))
        };
        let keys = [id(ICON), id(ICON_NAME)];
        Some(Tree { root: number(&bytes, 16)? as usize, keys, changes: changes(journal, number(&bytes, 12)?), bytes })
    }

    fn lookup(&self, path: &[u8], key: &[u8]) -> Option<Vec<u8>> {
        let mut path = path.to_vec();
        for change in self.changes.iter().rev() {
            match change {
                Change::Set { path: p, key: k, value } if *p == path && k == key => return value.clone(),
                Change::Set { .. } => {}
                Change::Removed { path: p } if below(&path, p).is_some() => return None,
                Change::Removed { .. } => {}
                Change::Copied { path: p, from } => {
                    if let Some(rest) = below(&path, p) {
                        let mut old = from.clone();
                        if !rest.is_empty() {
                            if old.last() != Some(&b'/') {
                                old.push(b'/');
                            }
                            old.extend_from_slice(rest);
                        }
                        path = old;
                    }
                }
            }
        }
        self.in_tree(&path, self.keys[usize::from(key == ICON_NAME)]?)
    }

    /// The value of the key numbered `key` for `path` in the tree itself. A folder's record: its name, its children, its values and a
    /// time, four numbers.
    fn in_tree(&self, path: &[u8], key: u32) -> Option<Vec<u8>> {
        let b = &self.bytes;
        let mut record = self.root;
        for name in path.split(|c| *c == b'/').filter(|n| !n.is_empty()) {
            let children = number(b, record + 4)? as usize;
            if children == 0 {
                return None;
            }
            // (sorted by name)
            let (mut low, mut high) = (0, number(b, children)? as usize);
            record = loop {
                if low >= high {
                    return None;
                }
                let mid = low + (high - low) / 2;
                let at = children.checked_add(4)?.checked_add(mid.checked_mul(16)?)?;
                match name.cmp(text(b, number(b, at)? as usize)?) {
                    std::cmp::Ordering::Equal => break at,
                    std::cmp::Ordering::Less => high = mid,
                    std::cmp::Ordering::Greater => low = mid + 1,
                }
            };
        }
        let values = number(b, record + 8)? as usize;
        if values == 0 {
            return None;
        }
        // (a list of texts is marked in the number's top bit: neither key is one)
        (0..number(b, values)? as usize)
            .map(|i| values + 4 + i * 8)
            .map_while(|at| Some((number(b, at)?, number(b, at + 4)?)))
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| text(b, v as usize))
            .map(<[u8]>::to_vec)
    }
}

/// What is left of `path` below `dir`; `None` when it is neither `dir` nor in it.
fn below<'a>(path: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    let end = dir.iter().rposition(|c| *c != b'/').map_or(0, |i| i + 1);
    let rest = path.strip_prefix(&dir[..end])?;
    match rest.first() {
        None => Some(rest),
        Some(b'/') => Some(&rest[rest.iter().position(|c| *c != b'/').unwrap_or(rest.len())..]),
        Some(_) => None,
    }
}

/// The changes in the journal of the tree tagged `tag`, oldest first: those before the first damaged one, as GVfs reads it.
fn changes(journal: &[u8], tag: u32) -> Vec<Change> {
    let mut out = Vec::new();
    if journal.get(..7) != Some(b"\xda\x1ajour\x01") || number(journal, 8) != Some(tag) {
        return out;
    }
    let mut at = 20;
    for _ in 0..number(journal, 16).unwrap_or(0) {
        // an entry: its length, a checksum of all that follows, a time (8 bytes), what it does, the texts, and its length again
        let Some(entry) = number(journal, at).filter(|n| *n >= 24 && n % 4 == 0).and_then(|n| journal.get(at..at + n as usize)) else { break };
        let end = entry.len() - 4;
        if number(entry, end) != Some(entry.len() as u32) || number(entry, 4) != Some(crc32fast::hash(&entry[8..])) {
            break;
        }
        at += entry.len();
        let body = &entry[17..end];
        let Some(path) = text(body, 0) else { break };
        let second = text(body, path.len() + 1);
        let path = path.to_vec();
        match (entry[16], second) {
            // set, set to a list, unset
            (op @ 0..=2, Some(key)) if key == ICON || key == ICON_NAME => {
                let value = if op == 0 { text(body, path.len() + key.len() + 2).map(<[u8]>::to_vec) } else { None };
                out.push(Change::Set { path, key: key.to_vec(), value });
            }
            (3, Some(from)) => out.push(Change::Copied { path, from: from.to_vec() }),
            (4, _) => out.push(Change::Removed { path }),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: u32 = 0xb1f2_b556;

    /// A tree as GVfs wrote it (`gio set` on two folders of a home, then a flush): "/Fotoğraf ş" has an address, "/b" a name.
    fn written_by_gvfs() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"\xda\x1ameta\x01\x00");
        for n in [0, TAG, 0x4c, 0x20, 0, 0x6b34_fa3b, 2, 0x3d, 0x2c] {
            b.extend_from_slice(&n.to_be_bytes());
        }
        b.extend_from_slice(b"custom-icon-name\0custom-icon\0\0\0\0");
        for n in [0x5cu32, 0x60, 0x9c, 0] {
            b.extend_from_slice(&n.to_be_bytes());
        }
        b.extend_from_slice(b"/\0\0\0");
        for n in [2u32, 0x86, 0, 0xa0, 0, 0x84, 0, 0xac, 0] {
            b.extend_from_slice(&n.to_be_bytes());
        }
        b.extend_from_slice("b\0Fotoğraf ş\0".as_bytes());
        b.resize(0x9c, 0);
        for n in [0u32, 1, 0, 0xb8, 1, 1, 0xcc] {
            b.extend_from_slice(&n.to_be_bytes());
        }
        b.extend_from_slice(b"file:///x/y%20z.png\0folder-red\0\0");
        b
    }

    fn journal(entries: &[(u8, &[&str])]) -> Vec<u8> {
        let mut b = b"\xda\x1ajour\x01\x00".to_vec();
        for n in [TAG, 32 * 1024, entries.len() as u32] {
            b.extend_from_slice(&n.to_be_bytes());
        }
        for (op, texts) in entries {
            let mut e = 1_700_000_000u64.to_be_bytes().to_vec();
            e.push(*op);
            for t in *texts {
                e.extend_from_slice(t.as_bytes());
                e.push(0);
            }
            e.resize(e.len().next_multiple_of(4), 0);
            let len = (e.len() as u32 + 12).to_be_bytes();
            e.extend_from_slice(&len);
            b.extend_from_slice(&len);
            b.extend_from_slice(&crc32fast::hash(&e).to_be_bytes());
            b.extend_from_slice(&e);
        }
        b.resize(32 * 1024, 0);
        b
    }

    fn get(t: &Tree, path: &str, key: &[u8]) -> Option<String> {
        t.lookup(path.as_bytes(), key).map(|v| String::from_utf8(v).unwrap())
    }

    #[test]
    fn a_folders_icon_is_read_from_a_tree_gvfs_wrote() {
        let t = Tree::new(written_by_gvfs(), &[]).unwrap();
        assert_eq!(get(&t, "/Fotoğraf ş", ICON).as_deref(), Some("file:///x/y%20z.png"));
        assert_eq!(get(&t, "/b", ICON_NAME).as_deref(), Some("folder-red"));
        for (path, key) in [("/b", ICON), ("/Fotoğraf ş", ICON_NAME), ("/", ICON), ("/a", ICON), ("/z", ICON), ("/b/c", ICON_NAME)] {
            assert_eq!(get(&t, path, key), None, "{path}");
        }
    }

    /// The checksum as GVfs computed it, for a journal entry it wrote.
    #[test]
    fn a_journal_gvfs_wrote_is_read() {
        let mut j = journal(&[(0, &["/Fotoğraf ş", "custom-icon", "file:///x/y%20z.png"])]);
        j[28..36].copy_from_slice(&0x6b34_fcb5u64.to_be_bytes());
        j[24..28].copy_from_slice(&0x941a_2674u32.to_be_bytes());
        let t = Tree::new(written_by_gvfs(), &j).unwrap();
        assert_eq!(t.changes.len(), 1);
    }

    #[test]
    fn the_newest_change_wins_over_the_tree() {
        let j = journal(&[
            (0, &["/new", "custom-icon", "file:///1.png"]),
            (0, &["/new", "custom-icon", "file:///2.png"]),
            (0, &["/new", "nautilus-icon-view-zoom-level", "3"]),
            (2, &["/b", "custom-icon-name"]),
        ]);
        let t = Tree::new(written_by_gvfs(), &j).unwrap();
        assert_eq!(get(&t, "/new", ICON).as_deref(), Some("file:///2.png"));
        assert_eq!(get(&t, "/b", ICON_NAME), None, "taken away again");
        assert_eq!(get(&t, "/Fotoğraf ş", ICON).as_deref(), Some("file:///x/y%20z.png"), "untouched");
    }

    #[test]
    fn a_moved_folder_keeps_its_icon_and_a_deleted_one_loses_it() {
        // a move is a copy and a removal; then a new folder of the old name
        let j = journal(&[(3, &["/moved", "/b"]), (4, &["/b"]), (0, &["/moved/in", "custom-icon", "x.png"]), (3, &["/again", "/moved"])]);
        let t = Tree::new(written_by_gvfs(), &j).unwrap();
        assert_eq!(get(&t, "/moved", ICON_NAME).as_deref(), Some("folder-red"));
        assert_eq!(get(&t, "/again", ICON_NAME).as_deref(), Some("folder-red"));
        assert_eq!(get(&t, "/again/in", ICON).as_deref(), Some("x.png"));
        assert_eq!(get(&t, "/b", ICON_NAME), None);
        assert_eq!(get(&t, "/moved2", ICON_NAME), None, "a name that only begins the same");
    }

    #[test]
    fn a_damaged_store_has_no_icons_and_no_panic() {
        let good = written_by_gvfs();
        let j = journal(&[(0, &["/new", "custom-icon", "a"]), (0, &["/new", "custom-icon", "b"])]);
        for cut in 0..good.len() {
            if let Some(t) = Tree::new(good[..cut].to_vec(), &j[..cut]) {
                get(&t, "/b", ICON_NAME);
            }
        }
        for at in 0..good.len() {
            for v in [0, 1, 0x7F, 0xFF] {
                let mut bad = good.clone();
                bad[at] = v;
                if let Some(t) = Tree::new(bad, &[]) {
                    let (_, _) = (t.lookup(b"/b", ICON_NAME), t.lookup("/Fotoğraf ş".as_bytes(), ICON));
                }
            }
        }
        let mut bad = j.clone();
        let second = 20 + number(&j, 20).unwrap() as usize;
        bad[second + 20] ^= 1;
        assert_eq!(get(&Tree::new(good.clone(), &bad).unwrap(), "/new", ICON).as_deref(), Some("a"), "the entries before a damaged one count");
        bad[8] ^= 1;
        assert_eq!(get(&Tree::new(good, &bad).unwrap(), "/new", ICON), None, "another tree's journal");
    }

    #[test]
    fn the_path_in_a_bind_mount_starts_at_the_volume() {
        let info = b"36 35 98:0 / /mnt/disk rw - ext4 /dev/sda1 rw\n37 35 98:0 /some\\040where /srv/x rw - ext4 /dev/sda1 rw\n";
        assert_eq!(mount_root(info, Path::new("/srv/x")), Some(PathBuf::from("/some where")));
        assert_eq!(mount_root(info, Path::new("/mnt/disk")), Some(PathBuf::from("/")));
        assert_eq!(mount_root(info, Path::new("/")), None);
    }

    #[test]
    fn a_changed_store_is_read_again() {
        let base = std::env::temp_dir().join(format!("rf-gvfs-metadata-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (store, home) = (base.join("store"), base.join("home"));
        std::fs::create_dir_all(home.join("b")).unwrap();
        std::fs::create_dir_all(home.join("new")).unwrap();
        assert_eq!(custom_icon_in(&store, &home, &home.join("b")), None, "no store");
        std::fs::create_dir_all(&store).unwrap();
        assert_eq!(custom_icon_in(&store, &home, &home.join("b")), None, "no tree");
        std::fs::write(store.join("home"), written_by_gvfs()).unwrap();
        assert_eq!(custom_icon_in(&store, &home, &home.join("b")), Some(CustomIcon::Name("folder-red".into())));
        assert_eq!(custom_icon_in(&store, &home, &home.join("new")), None);
        let log = store.join(format!("home-{TAG:08x}.log"));
        std::fs::write(&log, journal(&[(0, &["/new", "custom-icon", "a.png"])])).unwrap();
        assert_eq!(custom_icon_in(&store, &home, &home.join("new")), Some(CustomIcon::Address("a.png".into())));
        // a way in through a link is the folder itself
        std::os::unix::fs::symlink(&home, base.join("link")).unwrap();
        assert_eq!(custom_icon_in(&store, &home, &base.join("link/new")), Some(CustomIcon::Address("a.png".into())));
        let _ = std::fs::remove_dir_all(&base);
    }
}
