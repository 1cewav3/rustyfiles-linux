//! Moving files to the trash on Linux, the freedesktop.org way (issue 2: Linux support).
//!
//! The Windows side has its own bin (`rf_win::recycle` and `rf_win::fastrecycle`, the
//! `$Recycle.Bin` `$R`/`$I` pair); this is the Linux counterpart, written against the
//! freedesktop.org Trash specification (version 1.0): a trashed item is the item itself
//! moved into `<trash>/files/`, next to a small `<trash>/info/<name>.trashinfo` file
//! that says where it came from and when it was deleted.
//!
//! One [`Trash`] is one such folder: the home trash (`$XDG_DATA_HOME/Trash`, or
//! `~/.local/share/Trash` when that variable is not set), or the trash of another drive, in
//! that drive's top folder (`.Trash/$uid` or `.Trash-$uid`). [`Trashes`] is all of them
//! together: it picks the one an item goes to, so that a file on a USB stick is
//! moved on the stick and not copied into the home folder.
//!
//! The pure parts (escaping, the `.trashinfo` format, collision naming) need no
//! operating system and are tested on any platform. The `Trash` type itself, which
//! moves files around, is Linux-only (`#[cfg(target_os = "linux")]`); `rf-linux`
//! will wire it into the app later, the way `rf_win::recycle::ShellBin` is wired in
//! on Windows. Nothing here is used by the interface yet.

use std::path::{Path, PathBuf};

/// One item in the trash, in the shape of `rf_win::recycle::RecycleItem` so the
/// interface can show it the same way once `rf-linux` wires this in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    /// The name inside the trash's `files/` directory.
    pub name: String,
    /// Where the item was deleted from (absolute path, from the `.trashinfo` file).
    pub original_path: PathBuf,
    /// The deletion time as written in the `.trashinfo` file (`YYYY-MM-DDTHH:MM:SS`, local time).
    pub deletion_date: String,
    /// The deletion time, Unix milliseconds; 0 when the `.trashinfo` date cannot be read.
    pub deleted_ms: i64,
    /// The size in bytes (a folder: the files under it added up, best effort).
    pub size: u64,
    /// Where the item sits now: `<trash>/files/<name>`; also the key `restore` uses.
    pub trashed_path: PathBuf,
    pub is_dir: bool,
}

impl TrashItem {
    /// The folder the item was deleted from, as the Recycle Bin page shows it.
    pub fn original_location(&self) -> String {
        self.original_path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The .trashinfo format (pure: no file system)
// ---------------------------------------------------------------------------------------------------------------------

/// The path as it goes into a `.trashinfo` file: every byte that is not an
/// unreserved character is percent-encoded, so a space becomes `%20` and a
/// non-ASCII name becomes its UTF-8 bytes as `%XX`. The `/` separators stay,
/// and `+` is a literal plus, not a space (this is a path, not a form value).
pub fn escape_path(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_encoded_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The reverse of [`escape_path`]: `%XX` becomes the byte, anything else is
/// kept as it is. On Unix the bytes are the path as they are: a name that is
/// not valid UTF-8 (a file from another locale, say) comes back with its own
/// bytes, so restoring it gives the name it had, not one with replacement
/// characters in it. Elsewhere the bytes are read back as UTF-8, a broken
/// sequence replaced, never a panic.
pub fn unescape_path(escaped: &str) -> PathBuf {
    let bytes = escaped.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let path: PathBuf;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path = PathBuf::from(std::ffi::OsStr::from_bytes(&out));
    }
    #[cfg(not(unix))]
    {
        path = PathBuf::from(String::from_utf8_lossy(&out).into_owned());
    }
    path
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The content of a `.trashinfo` file for an item deleted from `original` at
/// `deletion_date` (already in `YYYY-MM-DDTHH:MM:SS` form, see [`deletion_date_now`]).
pub fn format_trashinfo(original: &Path, deletion_date: &str) -> String {
    format!("[Trash Info]\nPath={}\nDeletionDate={deletion_date}\n", escape_path(original))
}

/// Reads a `.trashinfo` file back: the original path and the deletion date.
/// `None` when the text is not a trashinfo file at all (wrong header, no `Path=`
/// line, or a path that unescapes to nothing); a missing `DeletionDate=` line
/// leaves the date empty rather than failing the whole item, so an old or
/// hand-written info file still lists.
pub fn parse_trashinfo(text: &str) -> Option<(PathBuf, String)> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "[Trash Info]" {
        return None;
    }
    let mut path: Option<PathBuf> = None;
    let mut date = String::new();
    for line in lines {
        let line = line.trim();
        if let Some(p) = line.strip_prefix("Path=") {
            let p = unescape_path(p.trim());
            if !p.as_os_str().is_empty() {
                path = Some(p);
            }
        } else if let Some(d) = line.strip_prefix("DeletionDate=") {
            date = d.trim().to_string();
        }
    }
    Some((path?, date))
}

/// The deletion date for a `.trashinfo` file written now: the local time, as
/// the specification asks for (not UTC).
pub fn deletion_date_now() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// Parses a `YYYY-MM-DDTHH:MM:SS` deletion date, local time.
pub fn parse_deletion_date(text: &str) -> Option<chrono::NaiveDateTime> {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()
}

/// A deletion date as Unix milliseconds (local time), or 0 when it cannot be
/// read — the same "0 when unknown" as `rf_win::recycle::RecycleItem::deleted_ms`.
pub fn deletion_date_to_unix_ms(text: &str) -> i64 {
    use chrono::TimeZone;
    parse_deletion_date(text)
        .and_then(|d| on_the_clock(chrono::Local.from_local_datetime(&d)))
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

/// The moment a local time stands for. WHY not only the clear ones: in autumn the clock shows one hour twice, and a file deleted then
/// had no date at all. The first of the two is at most an hour off.
fn on_the_clock<T>(found: chrono::LocalResult<T>) -> Option<T> {
    found.earliest()
}

/// The name an item gets in the trash's `files/` directory when its own name
/// is taken: `report.txt` becomes `report 1.txt`, then `report 2.txt`, and so
/// on. WHY a space and a number, before the extension: that is what the
/// common implementations do (trash-cli does the same), so a name made here
/// reads sensibly in another file manager's trash, and nothing already in the
/// trash is ever silently overwritten. `exists` is asked, not the disk, so the
/// naming itself is testable without a trash directory.
pub fn unique_name(name: &str, exists: &dyn Fn(&str) -> bool) -> String {
    let mut n = 0u32;
    loop {
        // `name` is text, so the numbered name is text too
        let candidate = numbered_name(std::ffi::OsStr::new(name), n).to_string_lossy().into_owned();
        if !exists(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// The name itself for `n == 0`, then `report 1.txt`, `report 2.txt`, ...
/// Kept as an `OsString`, not text: a name that is not valid UTF-8 keeps its
/// own bytes in the trash, numbered or not, instead of turning into
/// replacement characters that no restore can undo.
fn numbered_name(name: &std::ffi::OsStr, n: u32) -> std::ffi::OsString {
    if n == 0 {
        return name.to_os_string();
    }
    let path = Path::new(name);
    let mut out = path.file_stem().map(|s| s.to_os_string()).unwrap_or_default();
    out.push(format!(" {n}"));
    if let Some(ext) = path.extension() {
        out.push(".");
        out.push(ext);
    }
    out
}

/// [`numbered_name`] with room left for the `.trashinfo` its record is called by: a name takes 255 bytes at most, and one near that is
/// made shorter in the trash (the record holds the whole path, so it comes back under its own name).
#[cfg(target_os = "linux")]
fn trash_name(name: &std::ffi::OsStr, n: u32) -> std::ffi::OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    const ROOM: usize = 255 - ".trashinfo".len();
    let full = numbered_name(name, n);
    if full.len() <= ROOM {
        return full;
    }
    let path = Path::new(name);
    let mut end = if n == 0 { Vec::new() } else { format!(" {n}").into_bytes() };
    // (an "extension" that is most of the name is none)
    let ext = path.extension().filter(|e| e.len() < 32);
    if let Some(ext) = ext {
        end.push(b'.');
        end.extend_from_slice(ext.as_bytes());
    }
    let stem = if ext.is_some() { path.file_stem().unwrap_or(name) } else { name }.as_bytes();
    let mut cut = stem.len().min(ROOM - end.len());
    // (never inside a letter of more than one byte)
    while cut > 0 && cut < stem.len() && stem[cut] & 0xC0 == 0x80 {
        cut -= 1;
    }
    std::ffi::OsString::from_vec([&stem[..cut], &end[..]].concat())
}

// ---------------------------------------------------------------------------------------------------------------------
// The trash directory itself (Linux only: this moves files around)
// ---------------------------------------------------------------------------------------------------------------------

/// The home trash directory for the given environment, per the specification:
/// `$XDG_DATA_HOME/Trash` when that variable is set to an absolute path (a
/// relative one is ignored, as the base directory specification says),
/// otherwise `~/.local/share/Trash`. `None` when neither can be worked out.
/// Kept apart from the environment so it can be tested without touching the
/// process's variables (tests run in parallel threads).
pub fn home_trash_dir_from(xdg_data_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_data_home {
        if !xdg.is_empty() && xdg.starts_with('/') {
            return Some(PathBuf::from(xdg).join("Trash"));
        }
    }
    home.filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".local/share/Trash"))
}

/// The home trash directory, from the process's own environment.
#[cfg(target_os = "linux")]
pub fn home_trash_dir() -> Option<PathBuf> {
    home_trash_dir_from(std::env::var("XDG_DATA_HOME").ok().as_deref(), std::env::var("HOME").ok().as_deref())
}

/// A trash: a directory holding `files/` and `info/`.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub struct Trash {
    root: PathBuf,
    /// The top folder of the drive this trash is on; `None` for the home trash. The records of a drive's trash hold paths from
    /// there, as the specification asks: the drive may be mounted elsewhere the next time.
    top: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
impl Trash {
    /// A trash at an explicit directory (tests use a temporary one, never the
    /// user's real trash).
    pub fn new(root: PathBuf) -> Self {
        Trash { root, top: None }
    }

    /// The trash at `root` of the drive mounted at `top`.
    fn on_drive(top: &Path, root: PathBuf) -> Self {
        Trash { root, top: Some(top.to_path_buf()) }
    }

    /// The trash from the environment (`$XDG_DATA_HOME` or `~/.local/share/Trash`).
    /// `None` when no home directory can be worked out.
    pub fn from_env() -> Option<Self> {
        home_trash_dir().map(Trash::new)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn files_dir(&self) -> PathBuf {
        self.root.join("files")
    }

    pub fn info_dir(&self) -> PathBuf {
        self.root.join("info")
    }

    /// Whether `path` is inside `files/` or `info/`.
    pub fn holds(&self, path: &Path) -> bool {
        path.starts_with(self.files_dir()) || path.starts_with(self.info_dir())
    }

    /// The path as this trash's record of it says it.
    fn recorded(&self, original: &Path) -> PathBuf {
        let Some(top) = &self.top else { return original.to_path_buf() };
        original.strip_prefix(top).unwrap_or(original).to_path_buf()
    }

    /// The path a record means. A drive comes from anywhere, so its records are not trusted: one that leads out of the drive
    /// (`../../home/me/.profile`) would have its item written there. Such an item stays in the list, as if it was deleted from
    /// the drive's top folder.
    fn meant(&self, recorded: PathBuf, name: &std::ffi::OsStr) -> PathBuf {
        let Some(top) = &self.top else { return recorded };
        let inside = |p: &Path| p.components().all(|c| matches!(c, std::path::Component::Normal(_)));
        let from_top = if recorded.is_absolute() { recorded.strip_prefix(top).ok().map(Path::to_path_buf) } else { Some(recorded.clone()) };
        match from_top {
            Some(p) if inside(&p) && p.file_name().is_some() => top.join(p),
            _ => top.join(recorded.file_name().unwrap_or(name)),
        }
    }

    /// Makes `files/` and `info/` when they are not there yet.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.files_dir())?;
        std::fs::create_dir_all(self.info_dir())
    }

    /// Moves `paths` into the trash, one `.trashinfo` file each, and says for
    /// each path where it went (or why it did not go). A path that is already
    /// inside this trash, or the trash directory itself, is refused rather
    /// than trashed into itself. A name already in the trash is never
    /// overwritten: it gets a numbered name (see [`unique_name`]).
    pub fn trash(&self, paths: &[PathBuf]) -> Vec<(PathBuf, std::io::Result<PathBuf>)> {
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            out.push((path.clone(), self.trash_one(path)));
        }
        out
    }

    fn trash_one(&self, path: &Path) -> std::io::Result<PathBuf> {
        // (a drive's trash is chosen by where the item really is, so its record says that place and not a link that leads there)
        let original = if self.top.is_some() { real_path(path) } else { absolute(path) };
        if original == self.root || original.starts_with(self.files_dir()) || original.starts_with(self.info_dir()) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "path is inside the trash already"));
        }
        self.ensure_dirs()?;
        let name = path.file_name().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name"))?.to_os_string();
        let files = self.files_dir();
        let info = self.info_dir();
        // The specification has the `.trashinfo` created first, with O_EXCL:
        // that both writes the record before the item moves and reserves the
        // name, so two trashes of the same name at once cannot race for it —
        // whoever loses the create takes the next numbered name. A stale file
        // in `files/` with no info file is skipped the same way, never
        // overwritten.
        let text = format_trashinfo(&self.recorded(&original), &deletion_date_now());
        let mut n = 0u32;
        let (unique, info_path) = loop {
            let candidate = trash_name(&name, n);
            n += 1;
            if std::fs::symlink_metadata(files.join(&candidate)).is_ok() {
                continue;
            }
            let mut record = candidate.clone();
            record.push(".trashinfo");
            let info_path = info.join(record);
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&info_path) {
                Ok(mut file) => {
                    use std::io::Write;
                    if let Err(e) = file.write_all(text.as_bytes()) {
                        drop(file);
                        let _ = std::fs::remove_file(&info_path);
                        return Err(e);
                    }
                    break (candidate, info_path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let dest = files.join(&unique);
        if let Err(e) = move_path(path, &dest) {
            // The record was made but the item did not move: take the record
            // back rather than leaving an info file no listing can explain.
            // Not when the item is in the trash: a folder was copied whole from
            // another device and then only partly removed there, and the copy
            // is the only place that still has all of it.
            if std::fs::symlink_metadata(&dest).is_err() {
                let _ = std::fs::remove_file(&info_path);
            }
            return Err(e);
        }
        Ok(dest)
    }

    /// Everything in the trash now, newest first. An `info/` file that is
    /// missing or cannot be read, or whose file is gone from `files/`, is
    /// skipped rather than failing the whole listing: a hand-edited or
    /// half-written trash must not hide the rest of it.
    pub fn list(&self) -> std::io::Result<Vec<TrashItem>> {
        let mut items = Vec::new();
        let info_dir = self.info_dir();
        let entries = match std::fs::read_dir(&info_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(items),
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "trashinfo") {
                continue;
            }
            let Some((original, date)) = std::fs::read_to_string(&path).ok().and_then(|t| parse_trashinfo(&t)) else {
                continue;
            };
            // the name in `files/` as it is, bytes and all: read as text it
            // would point at a replacement-character name that is not there
            let Some(raw_name) = path.file_stem().map(|s| s.to_os_string()) else {
                continue;
            };
            let name = raw_name.to_string_lossy().into_owned();
            let trashed = self.files_dir().join(&raw_name);
            let Ok(meta) = std::fs::symlink_metadata(&trashed) else {
                continue;
            };
            items.push(TrashItem {
                name,
                original_path: self.meant(original, &raw_name),
                deletion_date: date.clone(),
                deleted_ms: deletion_date_to_unix_ms(&date),
                size: dir_size(&trashed, &meta),
                trashed_path: trashed,
                is_dir: meta.is_dir(),
            });
        }
        items.sort_by(|a, b| b.deleted_ms.cmp(&a.deleted_ms).then(a.name.cmp(&b.name)));
        Ok(items)
    }

    /// Moves `items` back to where they came from and removes their
    /// `.trashinfo` files. A destination that is taken already is left alone:
    /// restoring over it would destroy the file that is there now, so that
    /// item comes back as an error and stays in the trash for the user to sort
    /// out. A trashed file that is gone already is an error too.
    pub fn restore(&self, items: &[TrashItem]) -> Vec<(TrashItem, std::io::Result<PathBuf>)> {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push((item.clone(), self.restore_one(item)));
        }
        out
    }

    fn restore_one(&self, item: &TrashItem) -> std::io::Result<PathBuf> {
        if !item.trashed_path.exists() && std::fs::symlink_metadata(&item.trashed_path).is_err() {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "trashed file is gone"));
        }
        if item.original_path.exists() || std::fs::symlink_metadata(&item.original_path).is_ok() {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "a file is already at the original path"));
        }
        if let Some(top) = &self.top {
            // (a link on the drive may lead out of it as well as a record can: see `meant`)
            if item.original_path.starts_with(top) && !real_path(&item.original_path).starts_with(real_path(top)) {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the original folder leads out of its drive"));
            }
        }
        if let Some(parent) = item.original_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        move_path(&item.trashed_path, &item.original_path)?;
        let _ = std::fs::remove_file(self.record_path(item));
        Ok(item.original_path.clone())
    }

    /// The `.trashinfo` file that belongs to `item`, named from the item's
    /// own name in `files/` as it is: `item.name` is that name read as text
    /// for showing, and for a name that is not valid UTF-8 the text form
    /// would not find the record.
    fn record_path(&self, item: &TrashItem) -> PathBuf {
        let mut record = item.trashed_path.file_name().map(|n| n.to_os_string()).unwrap_or_else(|| std::ffi::OsString::from(&item.name));
        record.push(".trashinfo");
        self.info_dir().join(record)
    }

    /// Deletes every item in the trash for good (its file and its `.trashinfo`
    /// file). A failure on one item does not stop the rest; the first error is
    /// reported at the end. An empty or missing trash is not an error. As in
    /// `delete`, a `.trashinfo` file goes only once its item itself is gone:
    /// removing it after a failed delete would hide a file that is still in
    /// `files/`, so it could never be listed or freed.
    pub fn empty(&self) -> std::io::Result<()> {
        // Both listings first: if either directory cannot be read, nothing is
        // deleted, so a record is never removed for an item that may still be
        // there (or the other way round). A missing directory is an empty trash.
        let payloads = match read_names(&self.files_dir()) {
            Ok(names) => names,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let records = match read_names(&self.info_dir()) {
            Ok(names) => names,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut first_err: Option<std::io::Error> = None;
        let mut note = |r: std::io::Result<()>| {
            if let Err(e) = r {
                if e.kind() != std::io::ErrorKind::NotFound && first_err.is_none() {
                    first_err = Some(e);
                }
            }
        };
        // Every payload, listed or orphaned: its record follows only on success.
        let mut kept: Vec<std::ffi::OsString> = Vec::new();
        for name in &payloads {
            let path = self.files_dir().join(name);
            // `symlink_metadata`, not `is_dir`: a link to a folder is removed
            // as a link, never as the folder it points at.
            let is_dir = std::fs::symlink_metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
            let gone = if is_dir { remove_folder(&path) } else { std::fs::remove_file(&path) };
            match gone {
                Ok(()) => {
                    let mut record = name.clone();
                    record.push(".trashinfo");
                    note(std::fs::remove_file(self.info_dir().join(record)));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    kept.push(name.clone());
                    note(Err(e));
                }
            }
        }
        // Records whose item is already gone (or never was there) are swept;
        // a kept item's record stays, so the item stays listed.
        for record in &records {
            // compared as bytes, so a name that is not valid UTF-8 still pairs
            let stem = record.as_encoded_bytes().strip_suffix(b".trashinfo");
            if let Some(stem) = stem {
                if kept.iter().any(|name| name.as_encoded_bytes() == stem) {
                    continue;
                }
            }
            note(std::fs::remove_file(self.info_dir().join(record)));
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Deletes exactly these items for good (their files and their
    /// `.trashinfo` files). The counterpart of `list`, for the "delete for
    /// good" command in the bin's page.
    pub fn delete(&self, items: &[TrashItem]) -> std::io::Result<()> {
        let mut first_err: Option<std::io::Error> = None;
        for item in items {
            let gone = if item.trashed_path.is_dir() {
                remove_folder(&item.trashed_path)
            } else {
                std::fs::remove_file(&item.trashed_path)
            };
            match gone {
                // the .trashinfo goes only once the item itself is gone: removing it
                // after a failed delete would hide a file that is still in files/
                Ok(()) => {
                    if let Err(e) = std::fs::remove_file(self.record_path(item)) {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// The home trash and the trash of every other drive, as one.
///
/// Where an item goes (the specification's "trash directories"): to the home trash when it is on the same file system, else to
/// the trash in the top folder of its drive. A drive that can have none (it is full, read-only, or its top folder is someone else's)
/// leaves the item to the home trash, which copies it.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub struct Trashes {
    home: Option<Trash>,
    /// The top folders of the other drives.
    tops: Vec<PathBuf>,
    uid: u32,
    /// The number of the file system a path is on, the path itself and not what it links to.
    device: fn(&Path) -> Option<u64>,
}

#[cfg(target_os = "linux")]
impl Trashes {
    /// `tops`: where the other drives are mounted. `uid`: whose trash it is.
    pub fn new(home: Option<Trash>, tops: Vec<PathBuf>, uid: u32) -> Self {
        Trashes { home, tops, uid, device: device_of }
    }

    /// The same with another way to tell drives apart (a test's drives are folders of one disk).
    pub fn with_devices(mut self, device: fn(&Path) -> Option<u64>) -> Self {
        self.device = device;
        self
    }

    /// The trashes there are now: the home trash first, then each drive that has one. A drive mounted at two places counts once.
    fn all(&self) -> Vec<Trash> {
        use std::os::unix::fs::MetadataExt;
        let mut out: Vec<Trash> = self.home.iter().cloned().collect();
        let id = |t: &Trash| std::fs::symlink_metadata(t.root()).ok().map(|m| (m.dev(), m.ino()));
        let mut seen: Vec<(u64, u64)> = out.iter().filter_map(id).collect();
        for top in &self.tops {
            for root in [shared_trash(top, self.uid), Some(own_trash(top, self.uid))].into_iter().flatten() {
                let trash = Trash::on_drive(top, root);
                if !is_ours(trash.root(), self.uid) || !is_folder(&trash.files_dir()) || !is_folder(&trash.info_dir()) {
                    continue;
                }
                if let Some(id) = id(&trash).filter(|id| !seen.contains(id)) {
                    seen.push(id);
                    out.push(trash);
                }
            }
        }
        out
    }

    /// The trash of the drive `path` is on, made when it is not there yet. `None`: the item belongs in the home trash.
    fn on_its_drive(&self, path: &Path) -> Option<Trash> {
        let real = real_path(path);
        let device = (self.device)(&real)?;
        if let Some(home) = &self.home {
            // (the trash may not have been made yet: the nearest folder above it that is there tells where it will be)
            if home.root().ancestors().find_map(self.device) == Some(device) {
                return None;
            }
        }
        // the innermost of the drives above the item; a folder there can still be on another file system (a btrfs subvolume), and
        // moving to the drive's trash would be a copy as well
        let top = self.tops.iter().filter(|t| real.starts_with(t) && real != **t).max_by_key(|t| t.components().count())?;
        if (self.device)(top) != Some(device) {
            return None;
        }
        [shared_trash(top, self.uid), Some(own_trash(top, self.uid))].into_iter().flatten().find(|root| make_trash(root, self.uid)).map(|root| Trash::on_drive(top, root))
    }

    /// Moves `paths` into the trash each belongs in, as [`Trash::trash`] does.
    pub fn trash(&self, paths: &[PathBuf]) -> Vec<(PathBuf, std::io::Result<PathBuf>)> {
        paths.iter().map(|p| (p.clone(), self.trash_one(p))).collect()
    }

    fn trash_one(&self, path: &Path) -> std::io::Result<PathBuf> {
        use std::io::ErrorKind;
        // A drive's own top folder is no item: moving it copied all of the drive into the home folder and then deleted it here.
        if self.tops.contains(&real_path(path)) {
            return Err(std::io::Error::new(ErrorKind::InvalidInput, "a mounted drive cannot be moved to the trash"));
        }
        if self.holds(path) {
            return Err(std::io::Error::new(ErrorKind::InvalidInput, "path is inside the trash already"));
        }
        if let Some(trash) = self.on_its_drive(path) {
            match trash.trash_one(path) {
                // (a full drive has no room for the record, and deleting is how it gets some)
                Err(e) if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded) && self.home.is_some() => {
                    log::warn!("trash: {} is full, {} goes to the home trash", trash.root().display(), path.display());
                }
                done => return done,
            }
        }
        match &self.home {
            Some(home) => home.trash_one(path),
            None => Err(std::io::Error::new(ErrorKind::NotFound, "no home folder: the trash cannot be found")),
        }
    }

    /// Whether `path` is in one of the trashes. Told by the path alone (it is asked for every item of a menu, and a drive may be
    /// slow): a drive's trash has a name nothing else has.
    pub fn holds(&self, path: &Path) -> bool {
        self.home.as_ref().is_some_and(|t| t.holds(path)) || self.drive_trash_above(path)
    }

    fn drive_trash_above(&self, path: &Path) -> bool {
        let uid = self.uid.to_string();
        let own = format!(".Trash-{uid}");
        let parts: Vec<&std::ffi::OsStr> = path.components().map(|c| c.as_os_str()).collect();
        let inside = |rest: &[&std::ffi::OsStr]| rest.first().is_some_and(|f| *f == "files" || *f == "info");
        (0..parts.len()).any(|i| (parts[i] == own.as_str() && inside(&parts[i + 1..])) || (parts[i] == ".Trash" && parts.get(i + 1).is_some_and(|u| *u == uid.as_str()) && inside(&parts[i + 2..])))
    }

    /// Everything in every trash, newest first. A drive whose trash cannot be read does not hide the others.
    pub fn list(&self) -> std::io::Result<Vec<TrashItem>> {
        let mut items = Vec::new();
        for trash in self.all() {
            match trash.list() {
                Ok(more) => items.extend(more),
                Err(e) if trash.top.is_some() => log::warn!("trash: {} cannot be read: {e}", trash.root().display()),
                Err(e) => return Err(e),
            }
        }
        items.sort_by(|a, b| b.deleted_ms.cmp(&a.deleted_ms).then(a.name.cmp(&b.name)));
        Ok(items)
    }

    /// Puts items back, as [`Trash::restore`] does.
    pub fn restore(&self, items: &[TrashItem]) -> Vec<(TrashItem, std::io::Result<PathBuf>)> {
        let all = self.all();
        let one = |item: &TrashItem| match all.iter().find(|t| item.trashed_path.starts_with(t.files_dir())) {
            Some(trash) => trash.restore_one(item),
            None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "the item's trash is not there (is its drive connected?)")),
        };
        items.iter().map(|item| (item.clone(), one(item))).collect()
    }

    /// Deletes these items for good, as [`Trash::delete`] does.
    pub fn delete(&self, items: &[TrashItem]) -> std::io::Result<()> {
        let mut first_err = None;
        let mut left: Vec<&TrashItem> = items.iter().collect();
        for trash in self.all() {
            let (here, other): (Vec<&TrashItem>, Vec<&TrashItem>) = left.into_iter().partition(|i| i.trashed_path.starts_with(trash.files_dir()));
            left = other;
            if let Err(e) = trash.delete(&here.into_iter().cloned().collect::<Vec<_>>()) {
                first_err.get_or_insert(e);
            }
        }
        if !left.is_empty() {
            first_err.get_or_insert(std::io::Error::new(std::io::ErrorKind::NotFound, "the item's trash is not there (is its drive connected?)"));
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Empties every trash. A failure in one does not stop the rest; the first is reported.
    pub fn empty(&self) -> std::io::Result<()> {
        let mut first_err = None;
        for trash in self.all() {
            if let Err(e) = trash.empty() {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}

#[cfg(target_os = "linux")]
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| m.dev())
}

/// `$top/.Trash/$uid`: only where an administrator made `.Trash` for everybody, which the specification has checked: a real folder,
/// not a link, with the sticky bit (without it another user could swap our folder for theirs).
#[cfg(target_os = "linux")]
fn shared_trash(top: &Path, uid: u32) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let shared = top.join(".Trash");
    let meta = std::fs::symlink_metadata(&shared).ok()?;
    (meta.is_dir() && meta.permissions().mode() & 0o1000 != 0).then(|| shared.join(uid.to_string()))
}

/// `$top/.Trash-$uid`
#[cfg(target_os = "linux")]
fn own_trash(top: &Path, uid: u32) -> PathBuf {
    top.join(format!(".Trash-{uid}"))
}

/// A real folder, not a link to one.
#[cfg(target_os = "linux")]
fn is_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// A real folder that belongs to `uid`: what is deleted must not land in somebody else's.
#[cfg(target_os = "linux")]
fn is_ours(path: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && m.uid() == uid)
}

/// Makes the trash folder `root` of a drive with its `files/` and `info/`, for this user only. `false` when it cannot be had.
#[cfg(target_os = "linux")]
fn make_trash(root: &Path, uid: u32) -> bool {
    use std::os::unix::fs::DirBuilderExt;
    let make = |dir: &Path| std::fs::DirBuilder::new().mode(0o700).create(dir);
    let new = make(root).is_ok();
    if !is_ours(root, uid) {
        // (a FAT drive mounted for somebody else says so of everything made on it)
        if new {
            let _ = std::fs::remove_dir(root);
        }
        return false;
    }
    [root.join("files"), root.join("info")].iter().all(|dir| {
        let _ = make(dir);
        is_folder(dir)
    })
}

/// Where an item really is: the links above it followed, the item itself not (a link is trashed as a link). Folders that are not
/// there any more are kept as they are named.
#[cfg(target_os = "linux")]
fn real_path(path: &Path) -> PathBuf {
    let path = absolute(path);
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return path };
    match std::fs::canonicalize(parent) {
        Ok(parent) => parent.join(name),
        Err(_) => real_path(parent).join(name),
    }
}

/// Deletes a folder of the trash for good. Nothing can be taken out of a read-only folder (Go keeps its downloads in such ones), so
/// where that stops it, the folders in it are made writable and it is tried once more.
#[cfg(target_os = "linux")]
fn remove_folder(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            make_writable(path);
            std::fs::remove_dir_all(path)
        }
        done => done,
    }
}

/// Lets the owner write to `dir` and the folders in it, never through a link. What cannot be changed is left; the delete says so.
#[cfg(target_os = "linux")]
fn make_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(dir) else { return };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        make_writable(&entry.path());
    }
}

/// The names in a directory, or the error that stopped them being read. An
/// entry that cannot be read is an error too, not silently skipped: `empty`
/// must not report success for a trash it could not fully see.
#[cfg(target_os = "linux")]
fn read_names(dir: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        names.push(entry?.file_name());
    }
    Ok(names)
}

/// An absolute path without resolving links: a relative path is joined to the
/// working directory, an absolute one is used as it is. `canonicalize` would
/// not do here: it resolves a symlink to its target, and trashing the link
/// would then move the target instead of the link.
#[cfg(target_os = "linux")]
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(path)
    }
}

/// Moves a file or a whole folder: a rename where that works, and a copy
/// followed by a delete where the two live on different filesystems (a rename
/// across devices fails with `CrossesDevices`). Only that error takes the copy
/// path: any other failure is reported as it is, so a permission problem is
/// not hidden behind a half-copied tree.
#[cfg(target_os = "linux")]
fn move_path(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            if let Err(e) = copy_tree(from, to) {
                // The copy did not finish, so the half-copied tree at `to`
                // is not the item: take it back rather than leaving an
                // orphan in the trash (or a partial file at the restore
                // path, which would block every later restore attempt).
                // `to` did not exist before the copy: trashing reserves
                // the name first, and restoring refuses a taken path.
                let is_dir = std::fs::symlink_metadata(to).map(|m| m.is_dir()).unwrap_or(false);
                if is_dir {
                    let _ = std::fs::remove_dir_all(to);
                } else {
                    let _ = std::fs::remove_file(to);
                }
                return Err(e);
            }
            // `symlink_metadata`, not `is_dir`: a link to a folder is removed
            // as a link, never as the folder it points at.
            let is_dir = std::fs::symlink_metadata(from).map(|m| m.is_dir()).unwrap_or(false);
            if is_dir {
                // (when this stops half way the copy stays: it has what is gone here)
                return std::fs::remove_dir_all(from);
            }
            std::fs::remove_file(from).inspect_err(|_| {
                // a file that cannot be taken away (a read-only disk) is still whole where it was: the copy is one too many
                let _ = std::fs::remove_file(to);
            })
        }
        Err(e) => Err(e),
    }
}

/// Copies a file, or a folder with everything under it, to `to`. A symbolic
/// link is copied as a link, pointing where it pointed: `is_dir` and
/// `fs::copy` follow links, so without this a link trashed across devices
/// would turn into a copy of its target (and a dangling link would fail).
/// Anything that is not a regular file, a folder or a link — a FIFO, a
/// socket, a device — is refused rather than copied: opening a FIFO for
/// reading waits for a writer that may never come, so `fs::copy` on one
/// hangs the trash (or restore) instead of failing it, and a device such
/// as `/dev/zero` would be read forever.
#[cfg(target_os = "linux")]
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
    } else if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        std::fs::copy(from, to).map(|_| ())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("{} is not a regular file, so it cannot be copied to another device", from.display()),
        ))
    }
}

/// The size of a trashed item: a file's length, a folder's files added up
/// (best effort — a file that cannot be read counts as nothing, not as a
/// failure of the whole listing).
#[cfg(target_os = "linux")]
fn dir_size(path: &Path, meta: &std::fs::Metadata) -> u64 {
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(m) = entry.metadata() else {
                continue;
            };
            if m.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_time_the_clock_shows_twice_is_still_a_date() {
        use chrono::LocalResult::{Ambiguous, None as Never, Single};
        assert_eq!(on_the_clock(Single(5)), Some(5));
        assert_eq!(on_the_clock(Ambiguous(5, 8)), Some(5));
        // an hour that was left out in spring is no time at all
        assert_eq!(on_the_clock(Never::<i32>), None);
    }

    #[test]
    fn a_path_with_spaces_and_non_ascii_round_trips_through_the_trashinfo() {
        let original = PathBuf::from("/home/sijan/My Photos/çiçek & çay.txt");
        let date = "2026-12-11T00:53:36";
        let text = format_trashinfo(&original, date);
        assert_eq!(text, "[Trash Info]\nPath=/home/sijan/My%20Photos/%C3%A7i%C3%A7ek%20%26%20%C3%A7ay.txt\nDeletionDate=2026-12-11T00:53:36\n");
        assert_eq!(parse_trashinfo(&text), Some((original, date.to_string())));
    }

    #[test]
    fn a_percent_in_a_name_is_not_mistaken_for_an_escape() {
        let original = PathBuf::from("/home/sijan/100% sure.txt");
        let text = format_trashinfo(&original, "2026-12-11T00:00:00");
        assert!(text.contains("100%25%20sure.txt"));
        assert_eq!(parse_trashinfo(&text).map(|(p, _)| p), Some(original));
        // a lone % that is not an escape stays a % (no panic, no dropped byte)
        assert_eq!(unescape_path("/home/100% sure"), PathBuf::from("/home/100% sure"));
        assert_eq!(unescape_path("/home/100%zz"), PathBuf::from("/home/100%zz"));
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_round_trips_through_the_trashinfo() {
        use std::os::unix::ffi::OsStrExt;
        // a name with a byte no UTF-8 reading accepts: the escape writes the
        // byte, and reading it back must give the same bytes, not U+FFFD
        let original = PathBuf::from(std::ffi::OsStr::from_bytes(b"/home/sijan/bad-\xff-name.txt"));
        let text = format_trashinfo(&original, "2026-12-11T00:00:00");
        assert!(text.contains("bad-%FF-name.txt"), "{text}");
        assert_eq!(parse_trashinfo(&text).map(|(p, _)| p), Some(original));
        assert_eq!(unescape_path("/home/%FF.txt").as_os_str().as_bytes(), b"/home/\xff.txt");
    }

    #[test]
    fn a_trashinfo_file_that_is_not_one_is_not_parsed() {
        assert_eq!(parse_trashinfo(""), None);
        assert_eq!(parse_trashinfo("[Trash Info]\nDeletionDate=2026-12-11T00:00:00\n"), None);
        assert_eq!(parse_trashinfo("[Something Else]\nPath=/home/x\n"), None);
        // a missing date leaves the date empty rather than losing the item
        assert_eq!(
            parse_trashinfo("[Trash Info]\nPath=/home/x/file.txt\n"),
            Some((PathBuf::from("/home/x/file.txt"), String::new()))
        );
        // lines in the other order, and Windows line endings, still parse
        assert_eq!(
            parse_trashinfo("[Trash Info]\r\nDeletionDate=2026-12-11T00:00:00\r\nPath=/home/x/file.txt\r\n"),
            Some((PathBuf::from("/home/x/file.txt"), "2026-12-11T00:00:00".to_string()))
        );
    }

    #[test]
    fn a_taken_name_gets_a_number_before_its_extension() {
        let taken = ["report.txt", "report 1.txt"];
        let exists = |n: &str| taken.contains(&n);
        assert_eq!(unique_name("report.txt", &exists), "report 2.txt");
        assert_eq!(unique_name("fresh.txt", &exists), "fresh.txt");
        // a name without an extension, and a dotfile, keep their shape
        assert_eq!(unique_name("notes", &|n: &str| n == "notes"), "notes 1");
        assert_eq!(unique_name(".bashrc", &|n: &str| n == ".bashrc"), ".bashrc 1");
        assert_eq!(unique_name("archive.tar.gz", &|n: &str| n == "archive.tar.gz"), "archive.tar 1.gz");
    }

    #[test]
    fn a_deletion_date_reads_back_as_unix_milliseconds() {
        assert!(deletion_date_to_unix_ms("2026-12-11T00:53:36") > 0);
        assert_eq!(deletion_date_to_unix_ms("not a date"), 0);
        assert_eq!(deletion_date_to_unix_ms(""), 0);
        // the date written now parses back
        let now = deletion_date_now();
        assert_eq!(now.len(), 19);
        assert!(parse_deletion_date(&now).is_some());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn test_trash(name: &str) -> (Trash, PathBuf) {
        let root = std::env::temp_dir().join(format!("rf-freedesktop-trash-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        (Trash::new(root.join("Trash")), root)
    }

    fn write_file(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Root ignores the permission bits the failure tests rely on, so they
    /// cannot make a delete fail there; they still run for everyone else. The
    /// effective uid is the one permission checks use (the `Uid:` line in
    /// `/proc/self/status` is real, effective, saved, filesystem).
    fn running_as_root() -> bool {
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .and_then(|l| l.split_whitespace().nth(2))
                    .and_then(|n| n.parse::<u32>().ok())
            })
            == Some(0)
    }

    #[test]
    fn trash_list_restore_and_empty_work_on_a_real_directory() {
        let (trash, root) = test_trash("roundtrip");
        let file = root.join("notes.txt");
        write_file(&file, "hello");
        let dir = root.join("photos");
        write_file(&dir.join("a.jpg"), "fake-jpeg");

        let done = trash.trash(&[file.clone(), dir.clone()]);
        assert_eq!(done.len(), 2);
        assert!(done[0].1.is_ok(), "{}", done[0].1.as_ref().unwrap_err());
        assert!(done[1].1.is_ok());
        assert!(!file.exists() && !dir.exists());
        assert!(trash.files_dir().join("notes.txt").exists());
        assert!(trash.files_dir().join("photos").join("a.jpg").exists());
        assert!(trash.info_dir().join("notes.txt.trashinfo").exists());

        let items = trash.list().unwrap();
        assert_eq!(items.len(), 2);
        let notes = items.iter().find(|i| i.name == "notes.txt").unwrap();
        assert_eq!(notes.original_path, absolute(&file));
        assert_eq!(notes.size, 5);
        assert!(!notes.is_dir);
        assert!(notes.deleted_ms > 0);
        let photos = items.iter().find(|i| i.name == "photos").unwrap();
        assert!(photos.is_dir && photos.size == 9);

        let back = trash.restore(&items);
        assert!(back.iter().all(|(_, r)| r.is_ok()));
        assert!(file.exists() && dir.join("a.jpg").exists());
        assert!(trash.list().unwrap().is_empty());

        // empty() on an empty trash is not an error
        assert!(trash.empty().is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_file_with_the_same_name_gets_a_numbered_name() {
        let (trash, root) = test_trash("collision");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(&a.join("report.txt"), "one");
        write_file(&b.join("report.txt"), "two");
        let done = trash.trash(&[a.join("report.txt"), b.join("report.txt")]);
        assert!(done.iter().all(|(_, r)| r.is_ok()));
        assert!(trash.files_dir().join("report.txt").exists());
        assert!(trash.files_dir().join("report 1.txt").exists());
        assert_eq!(fs::read_to_string(trash.files_dir().join("report 1.txt")).unwrap(), "two");
        let items = trash.list().unwrap();
        assert_eq!(items.len(), 2);
        let second = items.iter().find(|i| i.name == "report 1.txt").unwrap();
        assert_eq!(second.original_path, absolute(&b.join("report.txt")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_with_a_very_long_name_goes_to_the_trash_and_back() {
        let (trash, root) = test_trash("long");
        for (dir, name) in [("a", "n".repeat(255)), ("b", "n".repeat(255)), ("a", "ğ".repeat(125) + ".txt")] {
            let file = root.join(dir).join(&name);
            write_file(&file, dir);
            trash.trash(&[file]).pop().unwrap().1.unwrap();
        }
        let items = trash.list().unwrap();
        assert_eq!(items.len(), 3);
        assert!(items.iter().any(|i| i.name.starts_with("ğğ") && i.name.ends_with("ğ.txt")), "the kind of file still shows");
        assert!(trash.restore(&items).iter().all(|(_, r)| r.is_ok()));
        for dir in ["a", "b"] {
            assert_eq!(fs::read_to_string(root.join(dir).join("n".repeat(255))).unwrap(), dir);
        }
        assert!(root.join("a").join("ğ".repeat(125) + ".txt").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restoring_over_an_existing_file_is_refused_and_the_item_stays_trashed() {
        let (trash, root) = test_trash("restore-conflict");
        let file = root.join("keep.txt");
        write_file(&file, "original");
        assert!(trash.trash(&[file.clone()])[0].1.is_ok());
        write_file(&file, "a newer file with the same name");
        let items = trash.list().unwrap();
        let back = trash.restore(&items);
        assert_eq!(back.len(), 1);
        assert!(back[0].1.is_err());
        assert_eq!(back[0].1.as_ref().unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        // nothing was overwritten, and the trashed item is still there
        assert_eq!(fs::read_to_string(&file).unwrap(), "a newer file with the same name");
        assert!(trash.files_dir().join("keep.txt").exists());
        assert!(trash.info_dir().join("keep.txt.trashinfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_or_corrupt_trashinfo_hides_only_that_item() {
        let (trash, root) = test_trash("corrupt");
        trash.ensure_dirs().unwrap();
        write_file(&trash.files_dir().join("good.txt"), "good");
        fs::write(trash.info_dir().join("good.txt.trashinfo"), format_trashinfo(&root.join("good.txt"), "2026-12-11T00:00:00")).unwrap();
        // a file with no info file at all, and one with a corrupt info file
        write_file(&trash.files_dir().join("orphan.txt"), "orphan");
        fs::write(trash.info_dir().join("broken.txt.trashinfo"), "this is not a trashinfo file").unwrap();
        write_file(&trash.files_dir().join("broken.txt"), "broken");
        let items = trash.list().unwrap();
        assert_eq!(items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["good.txt"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_removes_everything_and_delete_removes_one_item() {
        let (trash, root) = test_trash("empty");
        let file = root.join("one.txt");
        let other = root.join("two.txt");
        write_file(&file, "1");
        write_file(&other, "2");
        assert!(trash.trash(&[file, other])[0].1.is_ok());
        let items = trash.list().unwrap();
        assert_eq!(items.len(), 2);
        trash.delete(&items[..1]).unwrap();
        assert_eq!(trash.list().unwrap().len(), 1);
        assert!(trash.empty().is_ok());
        assert!(trash.list().unwrap().is_empty());
        assert!(trash.files_dir().read_dir().unwrap().next().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_delete_that_fails_is_reported_and_the_item_stays_listed() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }
        let (trash, root) = test_trash("delete-fails");
        let file = root.join("stuck.txt");
        write_file(&file, "stuck");
        assert!(trash.trash(&[file])[0].1.is_ok());
        let items = trash.list().unwrap();
        assert_eq!(items.len(), 1);
        // a files/ directory nobody may write to: the item cannot be removed
        fs::set_permissions(trash.files_dir(), fs::Permissions::from_mode(0o555)).unwrap();
        let done = trash.delete(&items);
        fs::set_permissions(trash.files_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(done.is_err());
        // the failure is not hidden: the item and its .trashinfo are both still there
        assert!(trash.files_dir().join("stuck.txt").exists());
        assert!(trash.info_dir().join("stuck.txt.trashinfo").exists());
        assert_eq!(trash.list().unwrap().len(), 1);
        // and once it can be removed, deleting for good works as before
        trash.delete(&items).unwrap();
        assert!(trash.list().unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

#[test]
    fn an_empty_that_fails_is_reported_and_the_item_stays_listed() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }
        let (trash, root) = test_trash("empty-fails");
        let file = root.join("stuck.txt");
        write_file(&file, "stuck");
        assert!(trash.trash(&[file])[0].1.is_ok());
        assert_eq!(trash.list().unwrap().len(), 1);
        // a files/ directory nobody may write to: the item cannot be removed
        fs::set_permissions(trash.files_dir(), fs::Permissions::from_mode(0o555)).unwrap();
        let done = trash.empty();
        fs::set_permissions(trash.files_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(done.is_err());
        // the failure is not hidden: the item and its .trashinfo are both still
        // there, so the item stays listed instead of being orphaned in files/
        assert!(trash.files_dir().join("stuck.txt").exists());
        assert!(trash.info_dir().join("stuck.txt.trashinfo").exists());
        assert_eq!(trash.list().unwrap().len(), 1);
        // and once it can be removed, emptying works as before
        trash.empty().unwrap();
        assert!(trash.list().unwrap().is_empty());
        assert!(trash.files_dir().read_dir().unwrap().next().is_none());
        assert!(trash.info_dir().read_dir().unwrap().next().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_only_folders_are_deleted_for_good_and_a_link_out_of_them_is_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }
        let mode = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        for all in [true, false] {
            let (trash, root) = test_trash(if all { "read-only-empty" } else { "read-only-delete" });
            let outside = root.join("outside");
            write_file(&outside.join("keep.txt"), "keep");
            mode(&outside, 0o555);
            let module = root.join("pkg/mod/lib@v1");
            write_file(&module.join("sub/a.go"), "package a");
            std::os::unix::fs::symlink(&outside, module.join("link")).unwrap();
            mode(&module.join("sub"), 0o555);
            mode(&module, 0o555);
            assert!(trash.trash(&[root.join("pkg")])[0].1.is_ok());
            let done = if all { trash.empty() } else { trash.delete(&trash.list().unwrap()) };
            done.unwrap();
            assert!(trash.list().unwrap().is_empty());
            assert!(trash.files_dir().read_dir().unwrap().next().is_none());
            assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o555);
            assert!(outside.join("keep.txt").exists());
            mode(&outside, 0o755);
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn empty_reports_an_unreadable_files_directory_and_keeps_the_records() {
        let (trash, root) = test_trash("empty-unreadable");
        trash.ensure_dirs().unwrap();
        // a record whose item cannot even be looked for: files/ is a plain file,
        // so reading it fails. That is not an empty trash, and the record must
        // not be deleted for an item that may still be there.
        fs::write(
            trash.info_dir().join("stuck.txt.trashinfo"),
            format_trashinfo(&root.join("stuck.txt"), "2026-12-11T00:00:00"),
        )
        .unwrap();
        fs::remove_dir(trash.files_dir()).unwrap();
        fs::write(trash.files_dir(), "not a directory").unwrap();
        assert!(trash.empty().is_err());
        assert!(trash.info_dir().join("stuck.txt.trashinfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_sweeps_orphans_on_both_sides() {
        let (trash, root) = test_trash("empty-orphans");
        trash.ensure_dirs().unwrap();
        // a payload with no record, a record with no payload, and a listed item
        write_file(&trash.files_dir().join("orphan.txt"), "orphan");
        fs::write(
            trash.info_dir().join("gone.txt.trashinfo"),
            format_trashinfo(&root.join("gone.txt"), "2026-12-11T00:00:00"),
        )
        .unwrap();
        let file = root.join("listed.txt");
        write_file(&file, "listed");
        assert!(trash.trash(&[file])[0].1.is_ok());
        trash.empty().unwrap();
        assert!(trash.files_dir().read_dir().unwrap().next().is_none());
        assert!(trash.info_dir().read_dir().unwrap().next().is_none());
        assert!(trash.list().unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copying_across_devices_keeps_a_symlink_a_symlink() {
        let (trash, root) = test_trash("symlink-copy");
        let _ = trash;
        let target = root.join("target.txt");
        write_file(&target, "the real file");
        let link = root.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let copied = root.join("copied-link.txt");
        copy_tree(&link, &copied).unwrap();
        assert!(fs::symlink_metadata(&copied).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&copied).unwrap(), target);

        // a dangling link copies too, and a link inside a copied folder stays a link
        let dangling = root.join("dangling.txt");
        std::os::unix::fs::symlink(root.join("gone.txt"), &dangling).unwrap();
        let dir = root.join("folder");
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("inside.txt")).unwrap();
        let copied_dir = root.join("folder-copy");
        copy_tree(&dir, &copied_dir).unwrap();
        assert!(fs::symlink_metadata(copied_dir.join("inside.txt")).unwrap().file_type().is_symlink());
        let copied_dangling = root.join("dangling-copy.txt");
        copy_tree(&dangling, &copied_dangling).unwrap();
        assert!(fs::symlink_metadata(&copied_dangling).unwrap().file_type().is_symlink());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copying_across_devices_refuses_a_special_file_instead_of_hanging() {
        let (trash, root) = test_trash("special-copy");
        let _ = trash;
        // A FIFO with no writer: opening it for reading waits forever, so
        // the copy must refuse it rather than hang the trash or restore.
        let fifo = root.join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status().map(|s| s.success()).unwrap_or(false);
        assert!(made, "mkfifo is needed for this test");
        let err = copy_tree(&fifo, &root.join("pipe-copy")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        assert!(!root.join("pipe-copy").exists());

        // A FIFO inside a copied folder fails the copy the same way, and
        // the regular file beside it does not turn the failure into a hang.
        let dir = root.join("folder");
        fs::create_dir_all(&dir).unwrap();
        write_file(&dir.join("real.txt"), "real");
        let made = std::process::Command::new("mkfifo").arg(dir.join("inside-pipe")).status().map(|s| s.success()).unwrap_or(false);
        assert!(made, "mkfifo is needed for this test");
        let err = copy_tree(&dir, &root.join("folder-copy")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);

        // A socket and a device are refused too: neither has contents a
        // copy could carry across (and /dev/zero would never finish).
        let socket = root.join("sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let err = copy_tree(&socket, &root.join("sock-copy")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        let err = copy_tree(Path::new("/dev/null"), &root.join("null-copy")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reserved_trashinfo_name_is_never_overwritten() {
        let (trash, root) = test_trash("reserved-name");
        trash.ensure_dirs().unwrap();
        // a stale info file with no file beside it still holds its name
        let stale = trash.info_dir().join("report.txt.trashinfo");
        fs::write(&stale, "someone else's record").unwrap();
        let file = root.join("report.txt");
        write_file(&file, "mine");
        let done = trash.trash(&[file]);
        assert!(done[0].1.is_ok(), "{}", done[0].1.as_ref().unwrap_err());
        assert_eq!(fs::read_to_string(&stale).unwrap(), "someone else's record");
        assert!(trash.files_dir().join("report 1.txt").exists());
        assert!(trash.info_dir().join("report 1.txt.trashinfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_whose_name_is_not_utf8_trashes_and_restores_with_its_own_name() {
        use std::os::unix::ffi::OsStrExt;
        let (trash, root) = test_trash("non-utf8");
        let name = std::ffi::OsStr::from_bytes(b"bad-\xff-name.txt");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(&a.join(name), "one");
        write_file(&b.join(name), "two");
        let done = trash.trash(&[a.join(name), b.join(name)]);
        assert!(done.iter().all(|(_, r)| r.is_ok()), "{done:?}");
        // the name in the trash keeps its bytes, and the second one is
        // numbered before the extension without mangling them either
        assert!(trash.files_dir().join(name).exists());
        let numbered = std::ffi::OsStr::from_bytes(b"bad-\xff-name 1.txt");
        assert_eq!(fs::read_to_string(trash.files_dir().join(numbered)).unwrap(), "two");
        let mut record = name.to_os_string();
        record.push(".trashinfo");
        assert!(trash.info_dir().join(record).exists());

        let items = trash.list().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().any(|i| i.original_path == absolute(&a.join(name))));
        assert!(items.iter().any(|i| i.original_path == absolute(&b.join(name))));
        let back = trash.restore(&items);
        assert!(back.iter().all(|(_, r)| r.is_ok()), "{back:?}");
        assert_eq!(fs::read_to_string(a.join(name)).unwrap(), "one");
        assert_eq!(fs::read_to_string(b.join(name)).unwrap(), "two");
        assert!(trash.list().unwrap().is_empty());
        assert!(trash.info_dir().read_dir().unwrap().next().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_home_trash_comes_from_xdg_data_home_or_home() {
        // XDG_DATA_HOME wins when it is absolute
        assert_eq!(
            home_trash_dir_from(Some("/home/sijan/.local/share"), Some("/home/sijan")),
            Some(PathBuf::from("/home/sijan/.local/share/Trash"))
        );
        // a relative XDG_DATA_HOME is ignored, HOME is used instead
        assert_eq!(
            home_trash_dir_from(Some("relative/path"), Some("/home/sijan")),
            Some(PathBuf::from("/home/sijan/.local/share/Trash"))
        );
        assert_eq!(home_trash_dir_from(None, Some("/home/sijan")), Some(PathBuf::from("/home/sijan/.local/share/Trash")));
        assert_eq!(home_trash_dir_from(None, None), None);
        assert_eq!(home_trash_dir_from(Some(""), Some("")), None);
    }

    // ---- the trash of other drives ----

    /// A home trash and a drive mounted at `usb`, both folders of the test's own.
    fn with_drive(name: &str) -> (Trashes, Trash, PathBuf, PathBuf) {
        let (home, root) = test_trash(name);
        let root = fs::canonicalize(root).unwrap();
        let home = Trash::new(root.join(home.root().file_name().unwrap()));
        let usb = root.join("usb");
        fs::create_dir_all(&usb).unwrap();
        let all = Trashes::new(Some(home.clone()), vec![usb.clone()], my_uid()).with_devices(by_name);
        (all, home, usb, root)
    }

    fn my_uid() -> u32 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata("/proc/self").unwrap().uid()
    }

    /// What is under a folder called `usb` is on another disk.
    fn by_name(path: &Path) -> Option<u64> {
        fs::symlink_metadata(path).ok()?;
        Some(if path.components().any(|c| c.as_os_str() == "usb") { 2 } else { 1 })
    }

    fn trashed(all: &Trashes, path: &Path) -> PathBuf {
        all.trash(&[path.to_path_buf()]).pop().unwrap().1.unwrap()
    }

    #[test]
    fn a_file_on_a_drive_goes_to_the_trash_of_that_drive_and_back() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let (all, home, usb, root) = with_drive("drive");
        let own = usb.join(format!(".Trash-{}", my_uid()));
        let odd = usb.join("My Photos").join(std::ffi::OsStr::from_bytes(b"line\nbreak 100% \xff.jpg"));
        write_file(&odd, "photo");
        let at = trashed(&all, &odd);
        assert_eq!(at.parent().unwrap(), own.join("files"));
        assert!(!odd.exists() && !home.root().exists(), "nothing goes to the home folder");
        assert_eq!(fs::metadata(&own).unwrap().permissions().mode() & 0o777, 0o700, "nobody else can look in");
        let record = fs::read_dir(own.join("info")).unwrap().next().unwrap().unwrap().path();
        let text = fs::read_to_string(record).unwrap();
        assert!(text.contains("\nPath=My%20Photos/line%0Abreak%20100%25%20%FF.jpg\n"), "the path starts at the drive's top folder: {text}");

        write_file(&root.join("notes.txt"), "home");
        assert!(trashed(&all, &root.join("notes.txt")).starts_with(home.files_dir()));
        let items = all.list().unwrap();
        assert_eq!(items.len(), 2, "one list for both");
        let item = items.iter().find(|i| i.trashed_path == at).unwrap();
        assert_eq!(item.original_path, odd);
        assert_eq!(all.restore(std::slice::from_ref(item)).pop().unwrap().1.unwrap(), odd);
        assert_eq!(fs::read_to_string(&odd).unwrap(), "photo");
        assert_eq!(all.list().unwrap().len(), 1, "its record is gone");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_drive_mounted_elsewhere_gives_its_items_back_there() {
        let (all, _, usb, root) = with_drive("remount");
        write_file(&usb.join("a/b.txt"), "x");
        trashed(&all, &usb.join("a/b.txt"));
        let moved = root.join("other");
        fs::rename(&usb, &moved).unwrap();
        let all = Trashes::new(None, vec![moved.clone()], my_uid());
        let items = all.list().unwrap();
        assert_eq!(items[0].original_path, moved.join("a/b.txt"));
        assert!(all.restore(&items)[0].1.is_ok());
        assert!(moved.join("a/b.txt").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_shared_trash_folder_is_used_only_when_it_is_safe() {
        use std::os::unix::fs::PermissionsExt;
        let (all, _, usb, root) = with_drive("shared");
        let (shared, own) = (usb.join(".Trash"), usb.join(format!(".Trash-{}", my_uid())));
        let go = |name: &str| {
            write_file(&usb.join(name), name);
            trashed(&all, &usb.join(name))
        };
        // a link, though it leads to a folder that would do
        fs::create_dir(root.join("elsewhere")).unwrap();
        fs::set_permissions(root.join("elsewhere"), fs::Permissions::from_mode(0o1777)).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), &shared).unwrap();
        assert!(go("1.txt").starts_with(&own));
        // no sticky bit
        fs::remove_file(&shared).unwrap();
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(go("2.txt").starts_with(&own));
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
        let third = go("3.txt");
        assert!(third.starts_with(shared.join(my_uid().to_string())));
        assert_eq!(all.list().unwrap().len(), 3, "both folders are listed");
        assert!(all.holds(&third) && all.holds(&own.join("files/1.txt")));
        assert!(!all.holds(&usb.join("files/1.txt")) && !all.holds(&usb.join(".Trash-notes/files/x")) && !all.holds(&own));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_drive_that_cannot_have_a_trash_leaves_its_files_to_the_home_trash() {
        let (all, home, usb, root) = with_drive("no-room");
        let own = usb.join(format!(".Trash-{}", my_uid()));
        // a file has the name, then a link to a folder has it
        fs::write(&own, "in the way").unwrap();
        write_file(&usb.join("a.txt"), "a");
        assert!(trashed(&all, &usb.join("a.txt")).starts_with(home.files_dir()));
        fs::remove_file(&own).unwrap();
        fs::create_dir(root.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), &own).unwrap();
        write_file(&usb.join("b.txt"), "b");
        assert!(trashed(&all, &usb.join("b.txt")).starts_with(home.files_dir()));
        assert_eq!(fs::read_dir(root.join("elsewhere")).unwrap().count(), 0, "nothing goes through the link");
        // somebody else's drive: their folder is not used and not listed
        let theirs = Trashes::new(Some(home.clone()), vec![usb.clone()], my_uid() + 1).with_devices(by_name);
        write_file(&usb.join("c.txt"), "c");
        assert!(trashed(&theirs, &usb.join("c.txt")).starts_with(home.files_dir()));
        assert!(!usb.join(format!(".Trash-{}", my_uid() + 1)).exists(), "a folder that is not ours is not left behind");
        let items = all.list().unwrap();
        assert_eq!(items.len(), 3);
        assert!(items.iter().all(|i| i.original_path.starts_with(&usb)), "they know where they came from");
        // with no home trash either, the file stays
        let none = Trashes::new(None, Vec::new(), my_uid());
        write_file(&usb.join("d.txt"), "d");
        assert!(none.trash(&[usb.join("d.txt")])[0].1.is_err());
        assert!(usb.join("d.txt").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_restore_never_writes_over_a_file_on_a_drive() {
        let (all, _, usb, root) = with_drive("over");
        write_file(&usb.join("a.txt"), "old");
        let at = trashed(&all, &usb.join("a.txt"));
        write_file(&usb.join("a.txt"), "new");
        let items = all.list().unwrap();
        assert_eq!(all.restore(&items)[0].1.as_ref().unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!((fs::read_to_string(usb.join("a.txt")).unwrap(), fs::read_to_string(&at).unwrap()), ("new".into(), "old".into()));
        assert_eq!(all.list().unwrap().len(), 1, "it is still in the trash");
        // deleted again, both are kept
        assert_ne!(trashed(&all, &usb.join("a.txt")), at);
        assert_eq!(all.list().unwrap().len(), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_record_on_a_drive_cannot_have_a_file_written_outside_that_drive() {
        let (all, _, usb, root) = with_drive("evil");
        let own = usb.join(format!(".Trash-{}", my_uid()));
        std::os::unix::fs::symlink(&root, usb.join("out")).unwrap();
        for (name, path) in [("1", "../profile"), ("2", "/etc/profile"), ("3", "a/../../profile"), ("4", "out/profile"), ("5", "ok/fine")] {
            write_file(&own.join("files").join(name), name);
            write_file(&own.join("info").join(format!("{name}.trashinfo")), &format!("[Trash Info]\nPath={path}\nDeletionDate=2026-12-11T00:00:00\n"));
        }
        let items = all.list().unwrap();
        let of = |name: &str| items.iter().find(|i| i.name == name).unwrap().clone();
        for name in ["1", "2", "3"] {
            assert_eq!(of(name).original_path, usb.join("profile"), "{name}");
        }
        assert_eq!(of("5").original_path, usb.join("ok/fine"));
        assert!(all.restore(&[of("4")])[0].1.is_err());
        assert!(!root.join("profile").exists());
        assert!(all.restore(&[of("5")])[0].1.is_ok() && usb.join("ok/fine").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn deleting_for_good_and_emptying_reach_every_drive() {
        let (all, home, usb, root) = with_drive("empty-drives");
        for f in [usb.join("a.txt"), usb.join("b.txt"), root.join("c.txt"), root.join("d.txt")] {
            write_file(&f, "x");
            trashed(&all, &f);
        }
        let items = all.list().unwrap();
        let some: Vec<TrashItem> = items.into_iter().filter(|i| i.name == "a.txt" || i.name == "c.txt").collect();
        all.delete(&some).unwrap();
        let mut left: Vec<String> = all.list().unwrap().into_iter().map(|i| i.name).collect();
        left.sort();
        assert_eq!(left, ["b.txt", "d.txt"]);
        assert!(all.delete(&some).is_err(), "they are gone already");
        all.empty().unwrap();
        assert!(all.list().unwrap().is_empty());
        assert_eq!(fs::read_dir(home.files_dir()).unwrap().count() + fs::read_dir(home.info_dir()).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_drive_itself_and_what_is_in_a_trash_are_refused() {
        let (all, _, usb, root) = with_drive("itself");
        write_file(&usb.join("a.txt"), "x");
        assert!(all.trash(&[usb.clone()])[0].1.is_err());
        let at = trashed(&all, &usb.join("a.txt"));
        assert!(all.trash(&[at.clone()])[0].1.is_err());
        assert!(at.exists());
        // a link to the drive is an item like any other, and so is a folder that is reached through a link
        std::os::unix::fs::symlink(&usb, root.join("stick")).unwrap();
        write_file(&usb.join("b.txt"), "b");
        assert!(trashed(&all, &root.join("stick/b.txt")).starts_with(&usb), "where the file is counts, not how it was reached");
        assert!(all.list().unwrap().iter().any(|i| i.original_path == usb.join("b.txt")));
        assert!(trashed(&all, &root.join("stick")).starts_with(root.join("Trash")));
        assert!(usb.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_drive_mounted_at_two_places_is_listed_once() {
        let (_, home, usb, root) = with_drive("twice");
        let all = Trashes::new(Some(home), vec![usb.clone(), root.join("usb/."), usb.join("inner")], my_uid()).with_devices(by_name);
        write_file(&usb.join("a.txt"), "x");
        trashed(&all, &usb.join("a.txt"));
        assert_eq!(all.list().unwrap().len(), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    /// With a folder in the memory file system as the drive, so that a move between the two is a real copy.
    #[test]
    fn between_two_real_file_systems_nothing_is_lost() {
        use std::os::unix::fs::PermissionsExt;
        let usb = PathBuf::from(format!("/dev/shm/rf-freedesktop-trash-{}", std::process::id()));
        if fs::create_dir_all(&usb).is_err() {
            return;
        }
        let (home, root) = test_trash("two-disks");
        if device_of(&usb) == device_of(&root) {
            fs::remove_dir_all(&usb).unwrap();
            return;
        }
        let all = Trashes::new(Some(home.clone()), vec![usb.clone()], my_uid());
        write_file(&usb.join("dir/a.txt"), "a");
        assert!(trashed(&all, &usb.join("dir")).starts_with(&usb));
        assert!(all.restore(&all.list().unwrap())[0].1.is_ok());
        assert_eq!(fs::read_to_string(usb.join("dir/a.txt")).unwrap(), "a");
        // no trash can be had there: copied to the home trash, and back
        let own = usb.join(format!(".Trash-{}", my_uid()));
        fs::remove_dir_all(&own).unwrap();
        fs::write(&own, "in the way").unwrap();
        assert!(trashed(&all, &usb.join("dir")).starts_with(home.files_dir()));
        assert!(!usb.join("dir").exists());
        assert!(all.restore(&all.list().unwrap())[0].1.is_ok());
        assert_eq!(fs::read_to_string(usb.join("dir/a.txt")).unwrap(), "a");
        if !running_as_root() {
            // a file that may not be taken away: an error, and no second copy of it
            fs::set_permissions(usb.join("dir"), fs::Permissions::from_mode(0o555)).unwrap();
            assert!(all.trash(&[usb.join("dir/a.txt")])[0].1.is_err());
            assert!(usb.join("dir/a.txt").exists() && all.list().unwrap().is_empty());
            // a folder that is removed only in part: the whole copy stays listed
            assert!(all.trash(&[usb.join("dir")])[0].1.is_err());
            let kept = all.list().unwrap();
            assert_eq!(fs::read_to_string(kept[0].trashed_path.join("a.txt")).unwrap(), "a");
            for d in [usb.join("dir"), kept[0].trashed_path.clone()] {
                fs::set_permissions(d, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        fs::remove_dir_all(&usb).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }
}
