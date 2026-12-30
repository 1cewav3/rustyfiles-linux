//! Changing a `.desktop` file without touching what was not asked for: Properties edits a launcher somebody else wrote, with its
//! translations, its actions and keys this program does not know. The file is kept as its lines, byte for byte, and only the lines
//! of the keys that change are written again. The rules are the Desktop Entry Specification's.
//!
//! A command (`Exec=`) is escaped twice: first as every value of the file (`\\` is a backslash), then by the quoting of the command
//! itself. Everything here called a command has the first layer taken off.

use std::ops::Range;
use std::path::Path;

/// A `.desktop` file as its lines, each with its line end.
pub(crate) struct DesktopEntry {
    lines: Vec<Vec<u8>>,
}

impl DesktopEntry {
    /// The file's lines, or `None` when it has no `[Desktop Entry]` group: then it is some other file with that ending.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        let entry = Self { lines: bytes.split_inclusive(|b| *b == b'\n').map(<[u8]>::to_vec).collect() };
        entry.header().is_some().then_some(entry)
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.lines.concat()
    }

    /// The part of line `i` that says something: no line end, no spaces around it, and no byte order mark before the first line.
    fn text(&self, i: usize) -> Range<usize> {
        let line = &self.lines[i];
        let start = if i == 0 && line.starts_with(b"\xef\xbb\xbf") { 3 } else { 0 };
        let end = line.trim_ascii_end().len().max(start);
        start + line[start..end].len() - line[start..end].trim_ascii_start().len()..end
    }

    fn is_header(&self, i: usize) -> bool {
        &self.lines[i][self.text(i)] == b"[Desktop Entry]"
    }

    fn header(&self) -> Option<usize> {
        (0..self.lines.len()).find(|i| self.is_header(*i))
    }

    /// The keys of the `[Desktop Entry]` group: the line of each, its name, and where its value is in the line.
    fn keys(&self) -> Vec<(usize, &[u8], Range<usize>)> {
        let mut out = Vec::new();
        let mut inside = false;
        for (i, line) in self.lines.iter().enumerate() {
            let at = self.text(i);
            let text = &line[at.clone()];
            if text.starts_with(b"[") {
                inside = self.is_header(i);
            } else if inside
                && !text.starts_with(b"#")
                && let Some(eq) = text.iter().position(|b| *b == b'=')
            {
                let value = &text[eq + 1..];
                out.push((i, text[..eq].trim_ascii_end(), at.end - value.trim_ascii_start().len()..at.end));
            }
        }
        out
    }

    /// The value of `key` with its escapes resolved. Of a key written twice the last one counts, as for GLib and KDE.
    pub(crate) fn get(&self, key: &str) -> Option<String> {
        let (line, _, value) = self.keys().into_iter().rfind(|(_, k, _)| *k == key.as_bytes())?;
        Some(crate::openwith::unescaped(&String::from_utf8_lossy(&self.lines[line][value])))
    }

    /// Writes `value` as `key`, in the line it has or in a new one after the group's last key; `None` takes the key out. (A key
    /// written twice is written in both lines: programs do not agree on which one counts.)
    pub(crate) fn set(&mut self, key: &str, value: Option<&str>) {
        let found: Vec<(usize, Range<usize>)> = self.keys().into_iter().filter(|(_, k, _)| *k == key.as_bytes()).map(|(i, _, v)| (i, v)).collect();
        let Some(value) = value else {
            for (i, _) in found.into_iter().rev() {
                self.lines.remove(i);
            }
            return;
        };
        let value = escaped(value);
        if !found.is_empty() {
            for (i, at) in found {
                self.lines[i].splice(at, value.bytes());
            }
            return;
        }
        let Some(header) = self.header() else { return };
        let end: &[u8] = if self.lines[header].ends_with(b"\r\n") { b"\r\n" } else { b"\n" };
        let last = self.keys().last().map_or(header, |(i, _, _)| *i);
        if !self.lines[last].ends_with(b"\n") {
            self.lines[last].extend_from_slice(end);
        }
        self.lines.insert(last + 1, [key.as_bytes(), b"=", value.as_bytes(), end].concat());
    }
}

/// `text` as a value of a `.desktop` file. Spaces at the ends are written as `\s`: readers leave plain ones out.
fn escaped(text: &str) -> String {
    let inner = text.trim_matches(' ');
    let before = text.len() - text.trim_start_matches(' ').len();
    let mut out = "\\s".repeat(before);
    for c in inner.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push_str(&"\\s".repeat(text.len() - before - inner.len()));
    out
}

/// The keys a translated text (`Comment`) is looked for in, best first, for the language `lang` ("sr_RS.UTF-8@latin").
pub(crate) fn localized_keys(key: &str, lang: &str) -> Vec<String> {
    let (rest, modifier) = lang.split_once('@').map_or((lang, None), |(r, m)| (r, Some(m)));
    let country = rest.split('.').next().unwrap_or("");
    let short = country.split('_').next().unwrap_or("");
    let mut out = Vec::new();
    for code in [country, short].into_iter().filter(|c| !c.is_empty()) {
        out.extend(modifier.map(|m| format!("{key}[{code}@{m}]")));
        out.push(format!("{key}[{code}]"));
    }
    out.push(key.to_string());
    out
}

/// The words of a command, without their quotes.
pub(crate) fn words(command: &str) -> Vec<String> {
    crate::openwith::split_exec(&escaped(command))
}

/// Where the program ends in a command: after the first word, with its quotes. `None` when there is no word.
pub(crate) fn program_end(command: &str) -> Option<usize> {
    scan(command).0
}

/// Whether every quote of a command is closed, and no backslash stands alone at its end.
pub(crate) fn is_closed(command: &str) -> bool {
    scan(command).1
}

/// Goes through a command as [`words`] does: the end of its first word, and whether every quote is closed.
fn scan(command: &str) -> (Option<usize>, bool) {
    let (mut quote, mut first, mut started) = (None, None, false);
    let mut chars = command.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            c if quote == Some(c) => quote = None,
            '"' | '\'' if quote.is_none() => (quote, started) = (Some(c), true),
            '\\' if quote.is_none() || (quote == Some('"') && chars.peek().is_some_and(|(_, n)| matches!(n, '"' | '`' | '$' | '\\'))) => {
                started = true;
                if chars.next().is_none() {
                    return (first.or(Some(command.len())), false);
                }
            }
            c if c.is_whitespace() && quote.is_none() => {
                if started && first.is_none() {
                    first = Some(i);
                }
            }
            _ => started = true,
        }
    }
    (first.or(started.then_some(command.len())), quote.is_none())
}

/// A word as a command holds it: in double quotes when it has a character the specification reserves.
pub(crate) fn quoted(word: &str) -> String {
    let reserved = |c: char| c.is_whitespace() || "\"'\\><~|&;$*?#()`".contains(c);
    if !word.is_empty() && !word.contains(reserved) {
        return word.to_string();
    }
    let mut out = String::from("\"");
    for c in word.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The first `%` code of a word that the specification does not have ("%z", or a "%" at the end).
pub(crate) fn unknown_code(word: &str) -> Option<String> {
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            continue;
        }
        match chars.next() {
            // (the last six are out of date: they are still allowed, and stand for nothing)
            Some(k) if "fFuUick%dDnNvm".contains(k) => {}
            other => return Some(std::iter::once('%').chain(other).collect()),
        }
    }
    None
}

/// Replaces what is in the file `path` with `bytes`, in one step: a crash, a full disk or a program reading it meanwhile sees the old
/// file or the new one, never half of one. A link stays a link, and the file keeps its mode, its owner and its attributes (tags and
/// comments of the desktop are kept there). A file the user may not write is refused, though its folder would let it be replaced.
pub(crate) fn write_over(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    let path = std::fs::canonicalize(path)?;
    let old = std::fs::OpenOptions::new().read(true).write(true).open(&path)?;
    let md = old.metadata()?;
    let part = beside(&path);
    let written = (|| {
        let mut new = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
        new.write_all(bytes)?;
        let own = new.metadata()?;
        if (own.uid(), own.gid()) != (md.uid(), md.gid()) {
            // (only root may give a file away; anyone else's edit makes it theirs, as with an editor)
            let _ = std::os::unix::fs::fchown(&new, Some(md.uid()), Some(md.gid()));
        }
        copy_attributes(old.as_raw_fd(), new.as_raw_fd());
        // (after the owner, whose change can take bits of the mode away)
        new.set_permissions(std::fs::Permissions::from_mode(md.mode() & 0o7777))?;
        new.sync_all()?;
        std::fs::rename(&part, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

/// A name for a file on its way, in the folder of `path`.
pub(crate) fn beside(path: &Path) -> std::path::PathBuf {
    static RUN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    path.with_file_name(format!(".rf-{}-{run}.part", std::process::id()))
}

/// Copies the extended attributes of one open file to another. One the file system or the user may not set is left out.
fn copy_attributes(from: i32, to: i32) {
    // SAFETY: each call gets a buffer with its real length, and names that end in a zero
    unsafe {
        let size = libc::flistxattr(from, std::ptr::null_mut(), 0);
        if size <= 0 {
            return;
        }
        let mut names = vec![0u8; size as usize];
        let size = libc::flistxattr(from, names.as_mut_ptr().cast(), names.len());
        names.truncate(size.max(0) as usize);
        for name in names.split_inclusive(|b| *b == 0).filter(|n| n.ends_with(b"\0")) {
            let name = name.as_ptr().cast();
            let size = libc::fgetxattr(from, name, std::ptr::null_mut(), 0);
            if size < 0 {
                continue;
            }
            let mut value = vec![0u8; size as usize];
            let size = libc::fgetxattr(from, name, value.as_mut_ptr().cast(), value.len());
            if size >= 0 {
                libc::fsetxattr(to, name, value.as_ptr().cast(), size as usize, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(text: &str, key: &str, value: Option<&str>) -> String {
        let mut e = DesktopEntry::parse(text.as_bytes()).unwrap();
        e.set(key, value);
        String::from_utf8(e.bytes()).unwrap()
    }

    const FULL: &str = "# made by hand\n\n[Desktop Entry]\nType=Application\nName=Tool\nName[tr]=Araç\nExec = tool %U\nX-Own;Odd=1;2\n# a note\nIcon=tool\n\n# actions\n[Desktop Action new]\nName=New\nExec=tool --new\nIcon=other\n\n[X-Group]\nExec=keep\n";

    #[test]
    fn only_the_line_of_the_edited_key_changes() {
        assert_eq!(set(FULL, "Icon", Some("new")), FULL.replacen("Icon=tool\n", "Icon=new\n", 1));
        assert_eq!(set(FULL, "Exec", Some("other")), FULL.replacen("Exec = tool %U\n", "Exec = other\n", 1), "the spaces stay as well");
        assert_eq!(set(FULL, "Name[tr]", Some("Alet")), FULL.replacen("Araç", "Alet", 1));
        assert_eq!(set(FULL, "Icon", None), FULL.replacen("Icon=tool\n", "", 1), "the action's icon stays");
        assert_eq!(set(FULL, "Path", None), FULL);
    }

    #[test]
    fn a_new_key_goes_after_the_last_one_of_its_group() {
        assert_eq!(set(FULL, "Path", Some("/opt")), FULL.replacen("Icon=tool\n", "Icon=tool\nPath=/opt\n", 1));
        assert_eq!(set("[Desktop Entry]", "Path", Some("/opt")), "[Desktop Entry]\nPath=/opt\n");
        assert_eq!(set("[Desktop Entry]\r\nName=a", "Path", Some("/opt")), "[Desktop Entry]\r\nName=a\r\nPath=/opt\r\n", "with the file's line end");
    }

    #[test]
    fn line_ends_marks_and_odd_bytes_are_kept() {
        let odd = b"\xef\xbb\xbf[Desktop Entry]\r\nName=a\r\nName[tr]=\xfe\xff\r\nIcon=x \r\nlone line\r\nExec=a";
        let mut e = DesktopEntry::parse(odd).unwrap();
        assert_eq!(e.bytes(), odd);
        assert_eq!((e.get("Name").as_deref(), e.get("Icon").as_deref(), e.get("Exec").as_deref()), (Some("a"), Some("x"), Some("a")));
        e.set("Name", Some("b"));
        e.set("Exec", Some("c"));
        assert_eq!(e.bytes(), b"\xef\xbb\xbf[Desktop Entry]\r\nName=b\r\nName[tr]=\xfe\xff\r\nIcon=x \r\nlone line\r\nExec=c");
    }

    #[test]
    fn a_key_written_twice_is_changed_in_both_lines() {
        let twice = "[Desktop Entry]\nIcon=a\nIcon=b\n";
        assert_eq!(DesktopEntry::parse(twice.as_bytes()).unwrap().get("Icon").as_deref(), Some("b"));
        assert_eq!(set(twice, "Icon", Some("c")), "[Desktop Entry]\nIcon=c\nIcon=c\n");
        assert_eq!(set(twice, "Icon", None), "[Desktop Entry]\n");
    }

    #[test]
    fn a_file_without_the_group_is_no_entry() {
        for bytes in [&b""[..], b"\n", b"Exec=a\n", b"[Desktop Action x]\nExec=a\n", b"\xff\xfe[\0"] {
            assert!(DesktopEntry::parse(bytes).is_none(), "{bytes:?}");
        }
    }

    #[test]
    fn values_come_back_as_they_were_set() {
        for value in ["plain", " two  spaces ", "   ", "", "a\\b", "line\nnext\ttab\rback", "\\s \\n", "çay", "\\"] {
            let text = set("[Desktop Entry]\n", "Comment", Some(value));
            assert_eq!(text.lines().count(), 2, "{value:?} stays on one line");
            assert_eq!(DesktopEntry::parse(text.as_bytes()).unwrap().get("Comment").as_deref(), Some(value));
        }
    }

    #[test]
    fn every_word_comes_back_from_its_quotes() {
        let all = ["tool", "", "a b", r#"say "hi""#, "$HOME", "`date`", r"C:\Program Files\x.exe", "it's", "a&b;c", "%f", "%%", "--x=%u", "tab\there", "#", "~/x", "çay"];
        for w in all {
            assert_eq!(words(&quoted(w)), [w], "{w:?} as {}", quoted(w));
        }
        let line: Vec<String> = all.iter().map(|w| quoted(w)).collect();
        assert_eq!(words(&line.join(" ")), all);
        assert_eq!(quoted("%U"), "%U", "a code stands outside quotes");
        assert_eq!(quoted("$a `b` \\ \"c\""), r#""\$a \`b\` \\ \"c\"""#);
    }

    #[test]
    fn the_program_ends_where_the_first_word_does() {
        for (command, program) in [
            ("tool %U", "tool"),
            ("tool", "tool"),
            (r#""/opt/My App/run" --x"#, r#""/opt/My App/run""#),
            (r"/opt/My\ App/run --x", r"/opt/My\ App/run"),
            (r#""a \" b"c d"#, r#""a \" b"c"#),
            ("'one two' three", "'one two'"),
        ] {
            let end = program_end(command).unwrap();
            assert_eq!(&command[..end], program);
            assert_eq!(words(&command[..end])[0], words(command)[0]);
        }
        assert_eq!(program_end("  "), None);
        assert!(is_closed(r#"-c "echo \"a\"" 'b'"#) && is_closed(""));
        assert!(!is_closed(r#"-c "echo"#) && !is_closed("it's") && !is_closed("a\\"));
    }

    #[test]
    fn codes_the_format_does_not_have_are_found() {
        for good in ["%f", "--a=%U", "%%", "100%%", "%i", "a", "%d"] {
            assert_eq!(unknown_code(good), None);
        }
        assert_eq!(unknown_code("50%").as_deref(), Some("%"));
        assert_eq!(unknown_code("%%%z").as_deref(), Some("%z"));
        assert_eq!(unknown_code("%ş").as_deref(), Some("%ş"));
    }

    #[test]
    fn the_language_decides_which_text_is_shown() {
        assert_eq!(localized_keys("Comment", "sr_RS.UTF-8@latin"), ["Comment[sr_RS@latin]", "Comment[sr_RS]", "Comment[sr@latin]", "Comment[sr]", "Comment"]);
        assert_eq!(localized_keys("Comment", "tr"), ["Comment[tr]", "Comment[tr]", "Comment"]);
        assert_eq!(localized_keys("Comment", ""), ["Comment"]);
    }

    #[test]
    fn a_file_is_replaced_whole_with_its_mode_attributes_and_link() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = std::env::temp_dir().join(format!("rf-desktop-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (file, link) = (dir.join("a.desktop"), dir.join("link.desktop"));
        std::fs::write(&file, b"old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o754)).unwrap();
        std::os::unix::fs::symlink("a.desktop", &link).unwrap();
        let c = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        // (a temp folder may be on a file system without attributes: then there are none to keep)
        let tagged = unsafe { libc::setxattr(c.as_ptr(), c"user.xdg.tags".as_ptr(), b"red".as_ptr().cast(), 3, 0) } == 0;
        let before = std::fs::metadata(&file).unwrap().ino();

        write_over(&link, b"new").unwrap();
        let md = std::fs::metadata(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(md.permissions().mode() & 0o7777, 0o754);
        assert_ne!(md.ino(), before, "a new file took its place");
        assert!(link.is_symlink());
        if tagged {
            let mut value = [0u8; 8];
            let n = unsafe { libc::getxattr(c.as_ptr(), c"user.xdg.tags".as_ptr(), value.as_mut_ptr().cast(), value.len()) };
            assert_eq!(&value[..n.max(0) as usize], b"red");
        }

        // (root may write anything: nothing to see then)
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
            assert_eq!(write_over(&file, b"x").unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            assert_eq!(write_over(&file, b"x").unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), b"new");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "nothing left beside them");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
