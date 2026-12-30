//! A folder's own icon and tags, for the lists and the Properties window's Customize tab: what rf-win keeps in `desktop.ini`.
//!
//! WHERE THE ICON IS. Linux has two places, and which one a file manager looks at depends on the desktop:
//! - a `.directory` file in the folder (`[Desktop Entry]`, `Icon=`): KDE's Dolphin and others. It goes with the folder to another
//!   computer. One small file to read.
//! - GVfs' metadata store in the user's own data folder: GNOME's Files, Nemo and Caja. Read from the store's files, since asking
//!   `gio` would be a process for each folder in a list (see `gvfs_metadata`), and written with `gio set`, as only GVfs' daemon
//!   may write there.
//!
//! Both are read everywhere, the desktop's own place first. An icon is written where the desktop's own file manager looks, and in
//! `.directory` on a desktop with neither. Blocking disk work, and a dialog for [`pick_icon`]: call off the UI thread.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::desktop_entry::DesktopEntry;
use crate::desktop_icon::{MAX_ENTRY, read_capped};
use crate::desktop_settings::desktop_is;
use crate::gvfs_metadata::CustomIcon;
use crate::thumbs::Bgra;

const FILE: &str = ".directory";
/// The attribute Dolphin and other programs of the desktop keep a file's tags in, with commas between them.
const TAGS: &std::ffi::CStr = c"user.xdg.tags";

/// Whether the desktop's file manager keeps folder icons in GVfs' store.
fn uses_gvfs() -> bool {
    desktop_is(&["GNOME", "GNOME-Classic", "GNOME-Flashback", "Unity", "X-Cinnamon", "Cinnamon", "MATE", "Budgie", "Pantheon"])
}

/// The icon a folder was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderIcon {
    /// As stored: a picture's full path, one relative to the folder (`./cover.png`), or an icon's name in the desktop's icon theme.
    /// A `file://` address is stored by GNOME's Files; it is given as a path here.
    pub file: String,
    /// Windows' number of an icon in a program. Always 0 here.
    pub index: i32,
}

/// The icon `dir` was given, from the desktop's own place or the other one.
pub fn folder_icon_info(dir: &Path) -> Option<FolderIcon> {
    // (a server's folder has an address for a path)
    if !dir.is_absolute() {
        return None;
    }
    let file = if uses_gvfs() { from_gvfs(dir).or_else(|| from_directory_file(dir)) } else { from_directory_file(dir).or_else(|| from_gvfs(dir)) }?;
    Some(FolderIcon { file, index: 0 })
}

/// [`folder_icon_info`] as (file, index), for the Properties window.
pub fn folder_icon(dir: &Path) -> Option<(String, i32)> {
    folder_icon_info(dir).map(|i| (i.file, i.index))
}

fn from_directory_file(dir: &Path) -> Option<String> {
    // (a phone or a network folder mounted by the desktop: a look into every folder would be a request over the wire each)
    if crate::gvfs::is_mounted_path(dir) || crate::kio::is_mounted_path(dir) {
        return None;
    }
    DesktopEntry::parse(&read_capped(&dir.join(FILE), MAX_ENTRY)?)?.get("Icon").filter(|i| !i.is_empty())
}

fn from_gvfs(dir: &Path) -> Option<String> {
    Some(match crate::gvfs_metadata::custom_icon(dir)? {
        CustomIcon::Name(name) => name,
        // (an address whose path is not UTF-8 stays an address, which `picture_file` reads too)
        CustomIcon::Address(a) => crate::recent::file_uri_path(&a).and_then(|p| p.to_str().map(str::to_string)).unwrap_or(a),
    })
}

/// The icons KDE itself writes into a `.directory` (the desktop's folder has one from the first start), and the plain folder's: no
/// choice of the user's, so the app's own pictures stay, as with Windows' stock icons.
const STOCK: [&str; 4] = ["folder", "inode-directory", "user-desktop", "user-trash"];

/// The picture file behind the icon `info` of `dir`, best for `size` pixels. `None` for a stock icon, one that is not there, one of
/// a type that is not drawn, or one on another computer.
pub fn picture_file(dir: &Path, info: &FolderIcon, size: u32) -> Option<PathBuf> {
    let file = info.file.as_str();
    if STOCK.contains(&file) {
        return None;
    }
    let drawable = |p: &Path| crate::thumbnails::decodable(p) || crate::desktop_icon::is_svg(p);
    let path = if let Some(p) = crate::recent::file_uri_path(file) {
        p
    } else if file.contains("://") {
        return None;
    } else if file.contains('/') {
        // (an absolute path stands for itself in `join`)
        dir.join(file)
    } else {
        // a picture in the folder itself (`cover.png`), else a name in the theme
        let own = dir.join(file);
        if drawable(&own) && own.is_file() {
            own
        } else {
            return crate::theme_icons::file(file, size);
        }
    };
    (!icon_on_another_computer(&path, Some(dir)) && drawable(&path) && path.is_file()).then_some(path)
}

/// The picture of the icon `dir` was given, at most `size` pixels; `None` when it has none of its own.
pub fn picture(dir: &Path, size: u32) -> Option<Bgra> {
    let info = folder_icon_info(dir)?;
    crate::desktop_icon::picture(&picture_file(dir, &info, size)?, size)
}

/// Sets (Some) or takes away (None) the folder's icon; the number is not used here. A picture's full path or an icon's name.
pub fn set_folder_icon(dir: &Path, icon: Option<(&str, i32)>) -> anyhow::Result<()> {
    match icon {
        Some((file, _)) => {
            if uses_gvfs() && crate::on_path("gio") {
                match set_in_gvfs(dir, Some(file)) {
                    Ok(()) => return Ok(()),
                    // (a GNOME-like desktop without GVfs, whose file manager then has no icons to show either)
                    Err(e) => log::info!("folder icon: {e:#}, writing {FILE} instead"),
                }
            }
            write_directory_file(dir, Some(file))
        }
        // from both places, or the other one's icon would come out from under the one taken away
        None => {
            write_directory_file(dir, None)?;
            if crate::gvfs_metadata::custom_icon(dir).is_some() { set_in_gvfs(dir, None) } else { Ok(()) }
        }
    }
}

/// Puts the icon into GVfs' store: a picture under one attribute, a name under the other, and the one not used is cleared.
fn set_in_gvfs(dir: &Path, icon: Option<&str>) -> anyhow::Result<()> {
    let (mut address, mut name) = (None, None);
    match icon {
        Some(file) if file.contains("://") => address = Some(file.to_string()),
        Some(file) if file.contains('/') => address = Some(crate::thumbnails::uri_of(&dir.join(file))),
        other => name = other.map(str::to_string),
    }
    for (attribute, value) in [("metadata::custom-icon", address), ("metadata::custom-icon-name", name)] {
        let mut gio = Command::new("gio");
        gio.arg("set");
        match &value {
            Some(v) => gio.args(["-t", "string", "--"]).arg(dir).args([attribute, v]),
            None => gio.args(["-t", "unset", "--"]).arg(dir).arg(attribute),
        };
        let out = gio.stdin(Stdio::null()).output()?;
        anyhow::ensure!(out.status.success(), "gio set: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Writes the icon into the folder's `.directory`, or takes it out; a file with nothing else in it goes with it.
fn write_directory_file(dir: &Path, icon: Option<&str>) -> anyhow::Result<()> {
    let path = dir.join(FILE);
    let kind = std::fs::symlink_metadata(&path).map(|m| m.file_type());
    // (only a missing file is started from nothing: one that cannot be read keeps what is in it)
    let old = match &kind {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        _ => read_capped(&path, MAX_ENTRY).ok_or_else(|| anyhow::anyhow!("{}: cannot be read", path.display()))?,
    };
    // A picture in the folder is written relative to it, as KDE does: it is still found when the folder is moved or on another
    // computer.
    let icon = icon.map(|file| match Path::new(file).strip_prefix(dir) {
        Ok(inside) if file.starts_with('/') => format!("./{}", inside.display()),
        _ => file.to_string(),
    });
    let new = with_icon(&old, icon.as_deref());
    if new == old {
        return Ok(());
    }
    if new.is_empty() {
        return Ok(std::fs::remove_file(&path)?);
    }
    if kind.is_ok_and(|k| k.is_file()) {
        return Ok(crate::desktop_entry::write_over(&path, &new)?);
    }
    // A new file. It takes the place of a link of that name: where a link in somebody else's folder leads is not ours to change.
    let part = crate::desktop_entry::beside(&path);
    let written = std::fs::File::create_new(&part).and_then(|mut f| std::io::Write::write_all(&mut f, &new)).and_then(|()| std::fs::rename(&part, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    Ok(written?)
}

/// The text of a `.directory` with its icon set or taken out; empty when there is nothing left in it.
fn with_icon(old: &[u8], icon: Option<&str>) -> Vec<u8> {
    let mut entry = match (DesktopEntry::parse(old), icon) {
        (Some(e), _) => e,
        (None, None) => return old.to_vec(),
        // (the format wants this group first; Dolphin's own settings of the folder may be all there is)
        (None, Some(_)) => {
            let gap: &[u8] = if old.is_empty() { b"" } else { b"\n" };
            let Some(e) = DesktopEntry::parse(&[b"[Desktop Entry]\n", gap, old].concat()) else { return old.to_vec() };
            e
        }
    };
    entry.set("Icon", icon);
    let new = entry.bytes();
    if icon.is_none() && new.trim_ascii() == b"[Desktop Entry]" { Vec::new() } else { new }
}

/// Whether the icon file `icon`, named by the folder `from`, is on another computer than `from` itself, and so must not be opened to
/// draw a row. Pure.
///
/// WHY: see rf-win's. On Linux a path cannot name a server, but for the automounter's `/net/<host>/`: looking at a file there makes
/// the computer connect to that host, and the path may come from a folder on somebody else's USB drive.
pub fn icon_on_another_computer(icon: &Path, from: Option<&Path>) -> bool {
    match net_host(icon) {
        None => false,
        Some(host) => from.and_then(net_host).is_none_or(|own| own != host),
    }
}

/// The host of a path in `/net`, however it is spelled (`/usr/../net/host`).
fn net_host(path: &Path) -> Option<std::ffi::OsString> {
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(n) => parts.push(n),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    (path.is_absolute() && parts.first().is_some_and(|p| *p == "net")).then(|| parts.get(1).copied().unwrap_or_default().to_ascii_lowercase())
}

/// Windows writes the path of an icon with `%SystemRoot%` and the like; there is nothing to fill in here, and a `%` is a `%`.
pub fn expand_env(s: &str) -> String {
    s.to_string()
}

/// Asks for an icon: KDE's own chooser, which shows the theme's icons and other files, or a file window for a picture. The start
/// (`file`, `index`) is Windows'; the choosers here begin where they like. `None` when cancelled.
pub fn pick_icon(owner: isize, _file: &str, _index: i32) -> Option<(String, i32)> {
    let title = crate::tr::tr("Simge seçin");
    if desktop_is(&["KDE"]) && crate::on_path("kdialog") {
        let out = Command::new("kdialog").args(["--title", title, "--geticon"]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        let chosen = String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string();
        return (out.status.success() && !chosen.is_empty()).then_some((chosen, 0));
    }
    let filters = [(crate::tr::tr("Resimler"), "*.png;*.svg;*.svgz;*.ico;*.jpg;*.jpeg;*.webp;*.gif;*.bmp;*.tif;*.tiff")];
    let chosen = crate::dialogs::pick(owner, title, crate::dialogs::Pick::File { filters: &filters })?;
    Some((chosen.to_str()?.to_string(), 0))
}

/// The folder's tags, as Dolphin shows them.
pub fn folder_tags(dir: &Path) -> Vec<String> {
    let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else { return Vec::new() };
    // (64 KB is the most Linux keeps in one attribute)
    let mut buf = vec![0u8; 64 * 1024];
    // SAFETY: the texts end in zero, and the buffer is as long as said
    let n = unsafe { libc::getxattr(path.as_ptr(), TAGS.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    let Ok(n) = usize::try_from(n) else { return Vec::new() };
    clean_tags(String::from_utf8_lossy(&buf[..n]).split(','))
}

/// Writes the folder's tags, or takes them all away.
pub fn set_folder_tags(dir: &Path, tags: &[String]) -> anyhow::Result<()> {
    let path = CString::new(dir.as_os_str().as_bytes())?;
    // (a comma ends a tag there: one with a comma in it is two)
    let value = clean_tags(tags.iter().flat_map(|t| t.split(','))).join(",");
    // SAFETY: the texts end in zero, and the value is as long as said
    let done = unsafe {
        if value.is_empty() { libc::removexattr(path.as_ptr(), TAGS.as_ptr()) } else { libc::setxattr(path.as_ptr(), TAGS.as_ptr(), value.as_ptr().cast(), value.len(), 0) }
    };
    if done == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    // (none to take away: ENODATA, or a file system that has no attributes at all)
    if value.is_empty() && matches!(e.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) { Ok(()) } else { Err(e.into()) }
}

/// Without the spaces around them, empty ones and repeated ones.
fn clean_tags<'a>(tags: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags.map(str::trim).filter(|t| !t.is_empty()) {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Scratch {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("rf-folder-custom-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn directory(&self) -> String {
            String::from_utf8_lossy(&std::fs::read(self.0.join(FILE)).unwrap_or_default()).into_owned()
        }
    }

    fn icon(file: &str) -> FolderIcon {
        FolderIcon { file: file.into(), index: 0 }
    }

    fn after(old: &str, icon: Option<&str>) -> String {
        String::from_utf8(with_icon(old.as_bytes(), icon)).unwrap()
    }

    #[test]
    fn an_icon_is_set_changed_and_taken_away() {
        let s = Scratch::new("round");
        assert_eq!(from_directory_file(&s.0), None);
        write_directory_file(&s.0, Some("/usr/share/pixmaps/a.png")).unwrap();
        assert_eq!(from_directory_file(&s.0).as_deref(), Some("/usr/share/pixmaps/a.png"));
        assert_eq!(s.directory(), "[Desktop Entry]\nIcon=/usr/share/pixmaps/a.png\n");
        write_directory_file(&s.0, Some("folder-red")).unwrap();
        assert_eq!(from_directory_file(&s.0).as_deref(), Some("folder-red"));
        write_directory_file(&s.0, None).unwrap();
        assert_eq!(from_directory_file(&s.0), None);
        assert_eq!(std::fs::read_dir(&s.0).unwrap().count(), 0, "the file held nothing else, and no other is left");
        write_directory_file(&s.0, None).unwrap();
    }

    #[test]
    fn every_other_line_of_the_file_stays() {
        let old = "# mine\n[Desktop Entry]\nIcon=old\nName=Müzik\n\n[Dolphin]\nIcon=not ours\nViewMode=1\n";
        assert_eq!(after(old, Some("new")), old.replacen("Icon=old", "Icon=new", 1));
        assert_eq!(after(old, None), old.replacen("Icon=old\n", "", 1));
        // Dolphin's settings of the folder alone
        let dolphin = "[Dolphin]\nViewMode=1\n";
        assert_eq!(after(dolphin, Some("a")), "[Desktop Entry]\nIcon=a\n\n[Dolphin]\nViewMode=1\n");
        assert_eq!(after(dolphin, None), dolphin);
        assert_eq!(after("[Desktop Entry]\nIcon=a\n\n", None), "");
        // bytes that are no text in our encoding, and Windows' line ends
        let odd = b"[Desktop Entry]\r\nName=\xFF\xFE\r\nIcon=b\r\n";
        assert_eq!(with_icon(odd, Some("a")), b"[Desktop Entry]\r\nName=\xFF\xFE\r\nIcon=a\r\n");
    }

    #[test]
    fn odd_paths_are_read_back_as_they_were_written() {
        let s = Scratch::new("odd");
        for path in ["/a b/c.png", " leading", "/back\\slash/s.png", "/new\nline.png", "/tab\t.png", "/Ünï/ş.svg", "/a=b;c#d.png", "/\\s\\n.png"] {
            write_directory_file(&s.0, Some(path)).unwrap();
            assert_eq!(from_directory_file(&s.0).as_deref(), Some(path));
            assert_eq!(s.directory().lines().count(), 2, "{path:?}");
        }
    }

    #[test]
    fn a_picture_in_the_folder_is_still_found_after_a_move() {
        let s = Scratch::new("inside");
        let dir = s.0.join("album");
        std::fs::create_dir(&dir).unwrap();
        let cover = dir.join("cover art.png");
        std::fs::write(&cover, b"x").unwrap();
        write_directory_file(&dir, Some(cover.to_str().unwrap())).unwrap();
        assert_eq!(from_directory_file(&dir).as_deref(), Some("./cover art.png"));
        let moved = s.0.join("moved");
        std::fs::rename(&dir, &moved).unwrap();
        let file = from_directory_file(&moved).unwrap();
        assert_eq!(picture_file(&moved, &icon(&file), 32).unwrap().canonicalize().unwrap(), moved.join("cover art.png").canonicalize().unwrap());
        // a folder whose name only begins the same is not inside
        write_directory_file(&moved, Some(&format!("{}2/a.png", moved.display()))).unwrap();
        assert!(from_directory_file(&moved).unwrap().starts_with('/'));
    }

    #[test]
    fn a_file_that_cannot_be_used_is_left_alone() {
        let s = Scratch::new("refused");
        std::fs::create_dir(s.0.join(FILE)).unwrap();
        assert!(write_directory_file(&s.0, Some("a")).is_err());
        assert!(write_directory_file(&s.0, None).is_err());
        assert_eq!(from_directory_file(&s.0), None);
        std::fs::remove_dir(s.0.join(FILE)).unwrap();
        // a link: its target is read, but not written
        let target = s.0.join("target");
        std::fs::write(&target, "[Desktop Entry]\nName=x\n").unwrap();
        std::os::unix::fs::symlink(&target, s.0.join(FILE)).unwrap();
        write_directory_file(&s.0, Some("a")).unwrap();
        assert_eq!(s.directory(), "[Desktop Entry]\nName=x\nIcon=a\n");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "[Desktop Entry]\nName=x\n");
    }

    #[test]
    fn only_a_picture_that_is_there_and_was_chosen_counts() {
        let s = Scratch::new("picture");
        let png = s.0.join("own.png");
        image::RgbaImage::from_pixel(64, 64, image::Rgba([200, 0, 0, 255])).save(&png).unwrap();
        std::fs::write(s.0.join("notes.txt"), "x").unwrap();
        let found = |file: &str| picture_file(&s.0, &icon(file), 32);
        assert_eq!(found(png.to_str().unwrap()), Some(png.clone()));
        assert_eq!(found("own.png"), Some(png.clone()), "relative, as GNOME's Files may write it");
        assert_eq!(found(&crate::thumbnails::uri_of(&png)), Some(png.clone()));
        assert_eq!(found("./missing.png"), None);
        assert_eq!(found("./notes.txt"), None);
        assert_eq!(found("smb://host/share/own.png"), None);
        assert_eq!(found("/net/evil/own.png"), None);
        assert_eq!(found("folder"), None, "the plain folder is no choice");
        write_directory_file(&s.0, Some(png.to_str().unwrap())).unwrap();
        let drawn = picture(&s.0, 32).unwrap();
        assert_eq!((drawn.width, drawn.height, drawn.data[2]), (32, 32, 200));
    }

    #[test]
    fn an_icon_on_another_computer_is_told_from_one_at_home() {
        let p = Path::new;
        assert!(!icon_on_another_computer(p("/usr/share/a.png"), Some(p("/media/usb/x"))));
        assert!(!icon_on_another_computer(p("/network/a.png"), None));
        assert!(!icon_on_another_computer(p("a.png"), None));
        assert!(icon_on_another_computer(p("/net/evil/x/a.png"), Some(p("/media/usb/x"))));
        assert!(icon_on_another_computer(p("//net/./evil/a.png"), None));
        assert!(icon_on_another_computer(p("/usr/../net/evil/a.png"), Some(p("/home/me"))));
        assert!(icon_on_another_computer(p("/net/evil/a.png"), Some(p("/net/nas/films"))));
        assert!(!icon_on_another_computer(p("/net/NAS/icons/a.png"), Some(p("/net/nas/films"))), "the folder's own server");
    }

    #[test]
    fn tags_are_kept_with_the_folder() {
        let s = Scratch::new("tags");
        assert!(folder_tags(&s.0).is_empty());
        if let Err(e) = set_folder_tags(&s.0, &["Work".into(), " Müzik ".into(), "work".into(), "a,b".into()]) {
            // (a temporary folder on a file system without user attributes: tmpfs before Linux 6.6)
            assert_eq!(e.downcast_ref::<std::io::Error>().and_then(std::io::Error::raw_os_error), Some(libc::ENOTSUP));
            return;
        }
        assert_eq!(folder_tags(&s.0), ["Work", "Müzik", "a", "b"]);
        set_folder_tags(&s.0, &[]).unwrap();
        assert!(folder_tags(&s.0).is_empty());
        set_folder_tags(&s.0, &[]).unwrap();
        assert!(set_folder_tags(&s.0.join("missing"), &["a".into()]).is_err());
    }

    /// With the real `gio` and GVfs, in a session and a home of their own:
    /// `RUSTYFILES_TEST_GIO=1 cargo test -p rf-linux folder_custom::`. It starts itself again inside `dbus-run-session`.
    #[test]
    fn gvfs_takes_the_icon_and_we_read_it_back() {
        if std::env::var_os("RUSTYFILES_TEST_GIO_INSIDE").is_some() {
            let dir = PathBuf::from(std::env::var_os("HOME").unwrap()).join("Fotoğraf ş");
            std::fs::create_dir_all(&dir).unwrap();
            for file in ["/x/y z%.png", "folder-red", "/x/ş.png"] {
                set_folder_icon(&dir, Some((file, 0))).unwrap();
                assert_eq!(folder_icon(&dir), Some((file.to_string(), 0)));
            }
            assert!(!dir.join(FILE).exists(), "GNOME's place alone");
            set_folder_icon(&dir, None).unwrap();
            assert_eq!(folder_icon(&dir), None);
            return;
        }
        if std::env::var_os("RUSTYFILES_TEST_GIO").is_none() {
            return;
        }
        let s = Scratch::new("gio");
        // (a runtime folder of its own and no FUSE: GVfs must not touch the user's own mounts)
        let out = Command::new("dbus-run-session")
            .arg("--")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "folder_custom::tests::gvfs_takes_the_icon_and_we_read_it_back", "--nocapture"])
            .env("RUSTYFILES_TEST_GIO_INSIDE", "1")
            .env("GVFS_DISABLE_FUSE", "1")
            .env("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")
            .envs([("HOME", "home"), ("XDG_DATA_HOME", "home/data"), ("XDG_RUNTIME_DIR", "run"), ("XDG_CONFIG_HOME", "home/config")].map(|(k, v)| {
                let d = s.0.join(v);
                std::fs::create_dir_all(&d).unwrap();
                (k, d)
            }))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
}
