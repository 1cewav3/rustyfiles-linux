//! Web shortcuts: the `.url` files of Windows, read and edited by the Windows build's own code, and the desktop's `.desktop` files of
//! the kind `Type=Link`, which hold an address the same way. What that code asks Windows for (its code page, UTF-7) is here.

use std::path::Path;

use crate::desktop_entry::DesktopEntry;

#[path = "../../rf-win/src/internet_shortcut.rs"]
mod url_file;

pub use url_file::InternetShortcut;

fn is_desktop(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(crate::desktop_icon::is_desktop_file)
}

/// The address and the icon of a web shortcut.
pub fn read(path: &Path) -> Result<InternetShortcut, String> {
    if !is_desktop(path) {
        return url_file::read(path);
    }
    let entry = crate::shortcut::launcher(path).map_err(|e| e.to_string())?;
    if entry.get("Type").as_deref() != Some("Link") {
        return Err(crate::tr::tr("Bu dosyada bir adres yok").into());
    }
    let url = entry.get("URL").ok_or_else(|| crate::tr::tr("Bu dosyada bir adres yok").to_string())?;
    let icon = entry.get("Icon").map(|i| crate::shortcut::one_line(&i).trim().to_string()).filter(|i| !i.is_empty()).map(|i| (i, 0));
    Ok(InternetShortcut { original: entry.bytes(), url: crate::shortcut::one_line(&url), icon })
}

/// Writes a new address and icon into the shortcut that [`read`] gave. Only their lines change, and a file that another program changed
/// meanwhile is left alone.
pub fn save(path: &Path, shortcut: &InternetShortcut, url: &str, icon: Option<(&str, i32)>) -> Result<InternetShortcut, String> {
    if !is_desktop(path) {
        return url_file::save(path, shortcut, url, icon);
    }
    let mut entry = DesktopEntry::parse(&shortcut.original).ok_or_else(|| crate::tr::tr("Bu dosyada bir adres yok").to_string())?;
    if url != shortcut.url {
        entry.set("URL", Some(url));
    }
    let icon = icon.map(|(name, _)| (name.to_string(), 0)).filter(|(name, _)| !name.is_empty());
    if icon != shortcut.icon {
        entry.set("Icon", icon.as_ref().map(|(name, _)| name.as_str()));
    }
    if std::fs::read(path).map_err(|e| e.to_string())? != shortcut.original {
        return Err(crate::tr::tr("Kısayol bu arada değişti. Özellikler'i kapatıp yeniden açın.").into());
    }
    let bytes = entry.bytes();
    if bytes != shortcut.original {
        crate::desktop_entry::write_over(path, &bytes).map_err(|e| e.to_string())?;
    }
    Ok(InternetShortcut { original: bytes, url: url.to_string(), icon })
}

/// The code page an old `.url` file was most likely written in, by the user's language: what Windows would have set on a computer of
/// theirs. Any answer keeps the file whole (a save that cannot is refused); it only decides which letters are shown.
fn ansi_code_page() -> u32 {
    code_page_of(&crate::openwith::language(|k| std::env::var(k).ok()))
}

fn code_page_of(lang: &str) -> u32 {
    match lang.split(['.', '@']).next().unwrap_or("") {
        l if l.starts_with("zh_TW") || l.starts_with("zh_HK") => 950,
        l => match l.split('_').next().unwrap_or("") {
            "ja" => 932,
            "zh" => 936,
            "ko" => 949,
            "th" => 874,
            "cs" | "hr" | "hu" | "pl" | "ro" | "sk" | "sl" | "sq" => 1250,
            "be" | "bg" | "kk" | "mk" | "ru" | "sr" | "uk" => 1251,
            "el" => 1253,
            "tr" | "az" => 1254,
            "he" => 1255,
            "ar" | "fa" | "ur" => 1256,
            "et" | "lt" | "lv" => 1257,
            "vi" => 1258,
            _ => 1252,
        },
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `s` in UTF-7 (RFC 2152), the encoding Windows keeps such an address in.
fn utf7(s: &str) -> String {
    let mut out = String::new();
    let mut run: Vec<u16> = Vec::new();
    // (`\` and `~` are the two printable characters the encoding does not let stand for themselves)
    let plain = |c: char| matches!(c, ' '..='}' if c != '\\' && c != '+');
    for c in s.chars() {
        if plain(c) || c == '+' && run.is_empty() {
            put_run(&mut out, &mut run);
            out.push(c);
            if c == '+' {
                out.push('-');
            }
        } else {
            run.extend(c.encode_utf16(&mut [0; 2]).iter());
        }
    }
    put_run(&mut out, &mut run);
    out
}

/// Ends a run of characters that cannot stand for themselves: `+`, their UTF-16 in base 64, `-`.
fn put_run(out: &mut String, run: &mut Vec<u16>) {
    if run.is_empty() {
        return;
    }
    out.push('+');
    let (mut bits, mut count) = (0u32, 0);
    for unit in run.drain(..) {
        (bits, count) = (bits << 16 | u32::from(unit), count + 16);
        while count >= 6 {
            count -= 6;
            out.push(BASE64[(bits >> count & 63) as usize] as char);
        }
        bits &= (1 << count) - 1;
    }
    if count > 0 {
        out.push(BASE64[(bits << (6 - count) & 63) as usize] as char);
    }
    out.push('-');
}

/// The text of [`utf7`], or `None` when it is broken.
fn from_utf7(s: &str) -> Option<String> {
    let mut out: Vec<u16> = Vec::new();
    let mut bytes = s.bytes().peekable();
    while let Some(b) = bytes.next() {
        if !b.is_ascii() {
            return None;
        }
        if b != b'+' {
            out.push(b.into());
            continue;
        }
        if bytes.next_if_eq(&b'-').is_some() {
            out.push(b'+'.into());
            continue;
        }
        let (mut bits, mut count) = (0u32, 0);
        while let Some(v) = bytes.peek().and_then(|b| BASE64.iter().position(|x| x == b)) {
            bytes.next();
            (bits, count) = (bits << 6 | v as u32, count + 6);
            if count >= 16 {
                count -= 16;
                out.push((bits >> count) as u16);
                bits &= (1 << count) - 1;
            }
        }
        // (the run's own `-` belongs to it; any other character ends it and stands for itself)
        bytes.next_if_eq(&b'-');
    }
    String::from_utf16(&out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl Scratch {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("rf-web-shortcut-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn file(&self, name: &str, bytes: impl AsRef<[u8]>) -> std::path::PathBuf {
            let p = self.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        }
    }

    fn icon(s: &InternetShortcut) -> Option<(&str, i32)> {
        s.icon.as_ref().map(|(f, i)| (f.as_str(), *i))
    }

    #[test]
    fn url_files_of_every_encoding_are_read_and_edited_in_place() {
        let s = Scratch::new("encodings");
        let text = "[{000214A0-0000-0000-C000-000000000046}]\r\nProp3=19,2\r\n[InternetShortcut]\r\nURL=https://example.com/a?b=c\r\nIconFile=C:\\i\\ş.ico\r\nIconIndex=3\r\n";
        let wide = |le: bool| -> Vec<u8> {
            std::iter::once(0xfeffu16).chain(text.encode_utf16()).flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect()
        };
        let mark = [b"\xef\xbb\xbf", text.as_bytes()].concat();
        for (what, bytes) in [("UTF-8", text.as_bytes().to_vec()), ("UTF-8 with a mark", mark), ("UTF-16", wide(true)), ("UTF-16 BE", wide(false)), ("Unix line ends", text.replace("\r\n", "\n").into())] {
            let file = s.file("a.url", &bytes);
            let read_back = read(&file).unwrap();
            assert_eq!((read_back.url.as_str(), icon(&read_back)), ("https://example.com/a?b=c", Some((r"C:\i\ş.ico", 3))), "{what}");
            let saved = save(&file, &read_back, "https://example.com/new", icon(&read_back)).unwrap();
            assert_eq!(read(&file).unwrap().url, "https://example.com/new", "{what}");
            save(&file, &saved, "https://example.com/a?b=c", icon(&saved)).unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "{what}: only the address changed");
        }
    }

    #[test]
    fn an_old_code_page_keeps_every_byte() {
        let s = Scratch::new("ansi");
        let file = s.file("a.url", b"[InternetShortcut]\r\nURL=https://a.example/\r\nIconFile=C:\\\xfe\xe7.ico\r\n");
        let read_back = read(&file).unwrap();
        save(&file, &read_back, "https://b.example/", icon(&read_back)).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"[InternetShortcut]\r\nURL=https://b.example/\r\nIconFile=C:\\\xfe\xe7.ico\r\n");
        assert_eq!([code_page_of("tr_TR.UTF-8"), code_page_of("zh_TW.UTF-8"), code_page_of("zh_CN"), code_page_of("C"), code_page_of("")], [1254, 950, 936, 1252, 1252]);
    }

    #[test]
    fn letters_come_back_from_utf7() {
        assert_eq!(utf7("https://example.com/café"), "https://example.com/caf+AOk-");
        assert_eq!(utf7("a+b"), "a+-b");
        for text in ["", "plain?q=1&r=#x", "Σοφία-София-東京?q=a+b", "é+é", "a\\b~c", "😀/😀😀", "ééééé"] {
            assert_eq!(from_utf7(&utf7(text)).as_deref(), Some(text), "{}", utf7(text));
            assert!(utf7(text).is_ascii());
        }
        assert_eq!(from_utf7("caf+AOk?x").as_deref(), Some("café?x"), "a run may end without its dash");
        assert_eq!(from_utf7("+2D0-"), None, "half a character");
        assert_eq!(from_utf7("é"), None);
    }

    #[test]
    fn the_wide_address_is_read_and_edited() {
        let s = Scratch::new("wide");
        let text = "[InternetShortcut]\r\nURL=https://example.com/caf?\r\n[InternetShortcut.A]\r\nURL=https://example.com/caf?\r\n[InternetShortcut.W]\r\nURL=https://example.com/caf+AOk-\r\n";
        let file = s.file("a.url", text);
        let read_back = read(&file).unwrap();
        assert_eq!(read_back.url, "https://example.com/café");
        save(&file, &read_back, "https://example.com/東", None).unwrap();
        assert_eq!(read(&file).unwrap().url, "https://example.com/東");
    }

    #[test]
    fn a_link_launcher_is_read_and_only_its_edited_lines_change() {
        let s = Scratch::new("desktop");
        let text = "[Desktop Entry]\nType=Link\nName=Site\nName[tr]=Yer\nURL=https://example.com/?a=1\nX-Own=1\n\n[X-More]\nURL=keep\n";
        let file = s.file("a.desktop", text);
        let first = read(&file).unwrap();
        assert_eq!((first.url.as_str(), icon(&first)), ("https://example.com/?a=1", None));
        let second = save(&file, &first, "https://example.org/a\\b", Some(("web", 7))).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text.replace("https://example.com/?a=1\nX-Own=1\n", "https://example.org/a\\\\b\nX-Own=1\nIcon=web\n"));
        let again = read(&file).unwrap();
        assert_eq!((again.url.as_str(), icon(&again)), ("https://example.org/a\\b", Some(("web", 0))));
        let third = save(&file, &second, "https://example.com/?a=1", None).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);

        std::fs::write(&file, text.replace("Site", "Other")).unwrap();
        assert!(save(&file, &third, "x:y", None).is_err(), "another program changed it");
        assert!(std::fs::read_to_string(&file).unwrap().contains("Name=Other\n"));
    }

    #[test]
    fn what_holds_no_address_is_an_error() {
        let s = Scratch::new("none");
        assert!(read(&s.file("a.desktop", "[Desktop Entry]\nType=Application\nURL=https://x\n")).is_err());
        assert!(read(&s.file("b.desktop", "[Desktop Entry]\nType=Link\n")).is_err());
        assert!(read(&s.file("c.url", "")).is_err() && read(&s.file("d.url", "[InternetShortcut]\n")).is_err());
        assert!(read(&s.0.join("gone.url")).is_err());
    }
}
