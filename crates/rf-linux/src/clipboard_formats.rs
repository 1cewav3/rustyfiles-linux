//! How a clipboard on Linux says "these files, copied" or "these files, cut". There is no one way, so this writes and reads all that
//! are in use:
//!
//! - `x-special/gnome-copied-files`: `copy` or `cut`, then one address a line. The only one Thunar, Nemo, Caja and Nautilus up to 42
//!   look at; newer Nautilus, PCManFM and COSMIC Files prefer it. Nautilus refuses an empty line, so it ends without a line end.
//! - `text/uri-list`: one address a line, ended by CR LF. Read by Dolphin, browsers, mail and chat programs. It cannot say "cut".
//! - `application/x-kde-cutselection`: `1` beside a `text/uri-list` is how Dolphin says "cut".

use std::path::{Path, PathBuf};

use crate::clipboard::Content;
use crate::fileops::Transfer;

pub(crate) const GNOME: &str = "x-special/gnome-copied-files";
pub(crate) const URI_LIST: &str = "text/uri-list";
pub(crate) const KDE_CUT: &str = "application/x-kde-cutselection";
/// The names text goes by, best first.
const TEXT: [&str; 6] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain;charset=UTF-8", "text/plain", "TEXT", "STRING"];
/// The pictures that can be read, best first: a PNG is written to the folder as it is.
const PICTURES: [&str; 8] = ["image/png", "image/webp", "image/bmp", "image/x-bmp", "image/x-MS-bmp", "image/tiff", "image/jpeg", "image/gif"];

/// A file list as Nautilus 3.30 to 3.38 put it on the clipboard, as plain text.
const NAUTILUS_TEXT: &str = "x-special/nautilus-clipboard\n";

pub(crate) type Files = (Vec<PathBuf>, Transfer);

fn uris(paths: &[PathBuf]) -> impl Iterator<Item = String> + '_ {
    paths.iter().map(|p| crate::fileactions::file_uri(p))
}

pub(crate) fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    uris(paths).flat_map(|u| [u, "\r\n".into()]).collect::<String>().into_bytes()
}

pub(crate) fn gnome_list(paths: &[PathBuf], kind: Transfer) -> Vec<u8> {
    let verb = if kind == Transfer::Move { "cut" } else { "copy" };
    std::iter::once(verb.to_string()).chain(uris(paths)).collect::<Vec<_>>().join("\n").into_bytes()
}

/// Everything a program could look for in a clipboard that holds `paths`, by type.
pub(crate) fn all(paths: &[PathBuf], kind: Transfer) -> Vec<(String, Vec<u8>)> {
    let mut out = vec![(GNOME.to_string(), gnome_list(paths, kind)), (URI_LIST.to_string(), uri_list(paths))];
    if kind == Transfer::Move {
        out.push((KDE_CUT.to_string(), b"1".to_vec()));
    }
    // (a terminal or an editor gets the paths)
    let text = paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n").into_bytes();
    out.extend(["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"].map(|t| (t.to_string(), text.clone())));
    out
}

/// The one type to offer where only one can be (a helper program such as `wl-copy`), and its content. Of the desktops' own file
/// managers only KDE's does not read GNOME's list, and it takes no other type that says "cut": there a cut is offered as a copy.
pub(crate) fn single(paths: &[PathBuf], kind: Transfer, desktop: &str) -> (&'static str, Vec<u8>) {
    if desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE")) { (URI_LIST, uri_list(paths)) } else { (GNOME, gnome_list(paths, kind)) }
}

/// This computer's name, which an address may carry (`file://laptop/home/me/a.txt`).
pub(crate) fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string()
}

/// The path of a `file:` address on this computer (`host` is its name); `None` for another computer's, or another kind of address.
fn path_of(uri: &str, host: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    let rest = uri.get(..5).filter(|s| s.eq_ignore_ascii_case("file:")).map(|_| &uri[5..])?;
    let path = match rest.strip_prefix("//") {
        Some(rest) => {
            let (named, path) = rest.split_at(rest.find('/')?);
            let short = |s: &str| s.split('.').next().unwrap_or_default().to_ascii_lowercase();
            if !named.is_empty() && !named.eq_ignore_ascii_case("localhost") && (host.is_empty() || short(named) != short(host)) {
                return None;
            }
            path
        }
        None => rest,
    };
    let bytes = path.as_bytes();
    let hex = |i: usize| bytes.get(i).and_then(|b| (*b as char).to_digit(16)).map(|d| d as u8);
    let mut raw = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(a), Some(b)) => {
                raw.push(a << 4 | b);
                i += 3;
            }
            (b, ..) => {
                raw.push(b);
                i += 1;
            }
        }
    }
    (raw.first() == Some(&b'/') && !raw.contains(&0)).then(|| PathBuf::from(std::ffi::OsString::from_vec(raw)))
}

fn lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    text.split(['\n', '\r', '\0']).map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// The files on this computer in a `text/uri-list` (lines that begin with `#` are comments).
pub(crate) fn parse_uri_list(bytes: &[u8], host: &str) -> Vec<PathBuf> {
    lines(bytes).iter().filter(|l| !l.starts_with('#')).filter_map(|l| path_of(l, host)).collect()
}

/// Whether a `text/uri-list` holds nothing but web addresses: a copied link, which is text, and not a list of files somewhere else.
pub(crate) fn only_links(bytes: &[u8]) -> bool {
    lines(bytes).iter().filter(|l| !l.starts_with('#')).all(|l| {
        let l = l.to_ascii_lowercase();
        ["http:", "https:", "mailto:", "about:", "data:"].iter().any(|s| l.starts_with(s))
    })
}

pub(crate) fn parse_gnome(bytes: &[u8], host: &str) -> Option<Files> {
    let lines = lines(bytes);
    let kind = match lines.first()?.as_str() {
        "copy" => Transfer::Copy,
        "cut" => Transfer::Move,
        _ => return None,
    };
    let paths: Vec<PathBuf> = lines[1..].iter().filter_map(|l| path_of(l, host)).collect();
    (!paths.is_empty()).then_some((paths, kind))
}

/// The files of a text that is a file list: Nautilus' old one, `file://` addresses or, when `paths_too`, full paths of things that all
/// exist (what Nautilus and Dolphin offer as text, for a reader that sees nothing else of the clipboard).
pub(crate) fn parse_text(text: &str, host: &str, paths_too: bool) -> Option<Files> {
    if let Some(list) = text.strip_prefix(NAUTILUS_TEXT) {
        return parse_gnome(list.as_bytes(), host);
    }
    if !paths_too {
        return None;
    }
    let lines: Vec<&str> = text.split(['\n', '\r']).filter(|l| !l.is_empty()).collect();
    let paths: Option<Vec<PathBuf>> =
        lines.iter().map(|l| path_of(l, host).or_else(|| l.starts_with('/').then(|| PathBuf::from(l)))).collect();
    paths.filter(|p| !p.is_empty() && p.iter().all(|p| Path::new(p).symlink_metadata().is_ok())).map(|p| (p, Transfer::Copy))
}

pub(crate) fn has(types: &[String], one: &str) -> bool {
    types.iter().any(|t| t == one)
}

pub(crate) fn holds_files(types: &[String]) -> bool {
    has(types, GNOME) || has(types, URI_LIST)
}

pub(crate) fn text_type(types: &[String]) -> Option<&'static str> {
    TEXT.into_iter().find(|t| has(types, t))
}

pub(crate) fn picture_type(types: &[String]) -> Option<&'static str> {
    PICTURES.into_iter().find(|t| has(types, t))
}

/// The types a paste without files reads, in the order it tries them: the picture, then the text. A spreadsheet or a word processor
/// puts a picture of the copied cells beside them; there the text comes first, as it does on Windows.
pub(crate) fn content_types(types: &[String]) -> Vec<&'static str> {
    let office = types.iter().any(|t| {
        t.starts_with("application/x-openoffice") || t.starts_with("application/x-libreoffice") || t.starts_with("application/vnd.oasis.") || t == "text/rtf" || t == "text/richtext"
    });
    let mut out: Vec<_> = picture_type(types).into_iter().chain(text_type(types)).collect();
    if office {
        out.reverse();
    }
    out
}

/// What was read as `mime`, ready to become a file; `None` for an empty text or a picture that cannot be read.
pub(crate) fn content(mime: &str, bytes: Vec<u8>) -> Option<Content> {
    if mime == "image/png" {
        return (!bytes.is_empty()).then_some(Content::Png(bytes));
    }
    if mime.starts_with("image/") {
        let img = image::load_from_memory(&bytes).map_err(|e| log::warn!("clipboard: {mime}: {e}")).ok()?.into_rgba8();
        return Some(Content::Rgba { w: img.width(), h: img.height(), rgba: img.into_raw() });
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_end_matches('\0');
    (!text.trim().is_empty()).then(|| Content::Text(text.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt as _;

    fn awkward() -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> =
            ["/tmp/a b.txt", "/tmp/göl ç.txt", "/tmp/50% off #1?.txt", "/tmp/a%20b", "/tmp/x\ny", "/tmp/'q\" & ;+", "/"].map(PathBuf::from).to_vec();
        v.push(PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/not-utf8-\xff".to_vec())));
        v
    }

    fn types(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn awkward_names_survive_both_file_lists() {
        assert_eq!(parse_uri_list(&uri_list(&awkward()), ""), awkward());
        for kind in [Transfer::Copy, Transfer::Move] {
            assert_eq!(parse_gnome(&gnome_list(&awkward(), kind), ""), Some((awkward(), kind)));
        }
    }

    #[test]
    fn the_lists_are_written_the_way_other_file_managers_read_them() {
        let paths = [PathBuf::from("/a b"), PathBuf::from("/ç#")];
        assert_eq!(uri_list(&paths), b"file:///a%20b\r\nfile:///%C3%A7%23\r\n");
        assert_eq!(gnome_list(&paths, Transfer::Move), b"cut\nfile:///a%20b\nfile:///%C3%A7%23", "Nautilus refuses an empty last line");
        let offered = |kind| all(&paths, kind).into_iter().map(|(t, _)| t).collect::<Vec<_>>();
        assert!(offered(Transfer::Move).contains(&KDE_CUT.to_string()));
        assert!(!offered(Transfer::Copy).contains(&KDE_CUT.to_string()));
    }

    #[test]
    fn one_type_is_kdes_on_kde_and_gnomes_elsewhere() {
        let paths = [PathBuf::from("/a")];
        assert_eq!(single(&paths, Transfer::Copy, "KDE").0, URI_LIST);
        for other in ["ubuntu:GNOME", "X-Cinnamon", "XFCE", "MATE", ""] {
            assert_eq!(single(&paths, Transfer::Copy, other).0, GNOME, "{other}");
        }
    }

    #[test]
    fn addresses_other_programs_write_are_read() {
        let one = |uri: &str| path_of(uri, "laptop");
        let a = Some(PathBuf::from("/a b"));
        for uri in ["file:///a%20b", "file://localhost/a%20b", "file://laptop/a%20b", "file://LAPTOP.lan/a%20b", "file:/a%20b", "FILE:///a b"] {
            assert_eq!(one(uri), a, "{uri}");
        }
        for uri in ["file://other/a", "file://", "file:a", "https://x/a", "sftp://h/a", "/a", "é", "file:///a%00b"] {
            assert_eq!(one(uri), None, "{uri}");
        }
        assert_eq!(one("file:///50%"), Some("/50%".into()));
        assert_eq!(one("file:///%+1%zz"), Some("/%+1%zz".into()));
        assert_eq!(parse_uri_list(b"# made by x\r\nfile:///a\r\n\r\nsmb://h/s\r\nfile:///b\0", ""), [PathBuf::from("/a"), PathBuf::from("/b")]);
    }

    #[test]
    fn gnomes_list_says_copy_or_cut_and_anything_else_is_no_list() {
        assert_eq!(parse_gnome(b"cut\r\nfile:///a\r\n", ""), Some((vec!["/a".into()], Transfer::Move)));
        for bad in [&b""[..], b"copy", b"file:///a", b"link\nfile:///a", b"copy\nsftp://h/a"] {
            assert_eq!(parse_gnome(bad, ""), None);
        }
    }

    #[test]
    fn text_is_a_file_list_only_when_it_really_is_one() {
        let nautilus = "x-special/nautilus-clipboard\ncut\nfile:///a\n";
        assert_eq!(parse_text(nautilus, "", false), Some((vec!["/a".into()], Transfer::Move)));
        let here = std::env::temp_dir();
        let path = here.display().to_string();
        assert_eq!(parse_text(&path, "", false), None, "a copied path is text while the clipboard's types say so");
        assert_eq!(parse_text(&path, "", true), Some((vec![here], Transfer::Copy)));
        for text in [format!("{path}\nhello"), "/no/such/thing-7f3a".into(), "hello".into(), String::new()] {
            assert_eq!(parse_text(&text, "", true), None, "{text:?}");
        }
    }

    #[test]
    fn a_picture_comes_before_text_except_from_an_office_program() {
        assert_eq!(content_types(&types(&["text/plain", "image/jpeg", "image/png"])), ["image/png", "text/plain"]);
        assert_eq!(content_types(&types(&["image/png", "text/rtf", "UTF8_STRING"])), ["UTF8_STRING", "image/png"]);
        assert!(content_types(&types(&["text/html", "chromium/x-web-custom-data"])).is_empty());
        assert!(only_links(b"https://example.com/\r\n") && !only_links(b"sftp://h/a\r\n"));
    }

    #[test]
    fn pictures_and_text_become_what_the_app_writes() {
        let mut bmp = Vec::new();
        image::RgbaImage::from_pixel(2, 1, image::Rgba([1, 2, 3, 255])).write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp).unwrap();
        assert!(matches!(content("image/bmp", bmp), Some(Content::Rgba { w: 2, h: 1, rgba }) if rgba[..4] == [1, 2, 3, 255]));
        assert!(matches!(content("image/png", vec![1]), Some(Content::Png(b)) if b == [1]));
        assert!(matches!(content("text/plain", b"hi\0".to_vec()), Some(Content::Text(t)) if t == "hi"));
        assert!(content("text/plain", b" \n".to_vec()).is_none() && content("image/bmp", b"no".to_vec()).is_none());
    }
}
