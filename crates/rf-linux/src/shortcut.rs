//! Shortcuts on Linux: symbolic links, and the launchers (`.desktop` files) that start a program or open an address. They stand where
//! the Windows build has `.lnk` files, under the same names. A new shortcut is a symbolic link, as in the other file managers
//! ("Make link"): every program follows it. Reading a launcher never runs anything; only [`open`] does. Blocking: call off the UI
//! thread.

use std::path::{Path, PathBuf};

use crate::desktop_entry::{self, DesktopEntry};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutInfo {
    /// Empty when there is no such place on this computer: a web address, or a program that is not installed.
    pub target: PathBuf,
    /// What comes after the program, as the launcher's command has it (with its quotes and `%` codes).
    pub args: String,
    pub working_dir: PathBuf,
    /// A launcher's icon: a name of the icon theme or a file.
    pub icon: String,
    /// (Windows' number of an icon in a file: always 0)
    pub icon_index: i32,
}

/// What the Shortcut page of Properties shows and edits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    /// A symbolic link's target as the link has it (it may be relative), or a launcher's program as its command names it.
    pub target: String,
    pub args: String,
    pub working_dir: String,
    /// A launcher's comment in the user's language, when it has one in it.
    pub comment: String,
    /// (the window state, hot key, icon number and administrator box of a Windows shortcut: nothing here has them)
    pub show: i32,
    pub hotkey: u16,
    pub icon: String,
    pub icon_index: i32,
    pub run_as_admin: bool,
    /// A symbolic link has a target and nothing else.
    pub symlink: bool,
}

/// Which of the two shortcut pages of Properties an item gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A symbolic link or a launcher of a program ([`details`]).
    Shortcut,
    /// A launcher or a `.url` file with an address ([`crate::internet_shortcut::read`]).
    Web,
}

pub fn kind(path: &Path) -> Option<Kind> {
    if path.is_symlink() {
        return Some(Kind::Shortcut);
    }
    if has_ext(path, "url") {
        return path.is_file().then_some(Kind::Web);
    }
    let entry = launcher(path).ok()?;
    match entry.get("Type").as_deref() {
        Some("Application") => Some(Kind::Shortcut),
        Some("Link") => Some(Kind::Web),
        _ => None,
    }
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// The `.desktop` file at `path`. One that is no regular file or too large to be a launcher is refused unread.
pub(crate) fn launcher(path: &Path) -> anyhow::Result<DesktopEntry> {
    anyhow::ensure!(has_ext(path, "desktop"), "{}: not a launcher", path.display());
    let bytes = crate::desktop_icon::read_capped(path, crate::desktop_icon::MAX_ENTRY).ok_or_else(|| anyhow::anyhow!("{}: cannot be read", path.display()))?;
    DesktopEntry::parse(&bytes).ok_or_else(|| anyhow::anyhow!("{}: no [Desktop Entry] group", path.display()))
}

/// Where a shortcut leads.
pub fn resolve(path: &Path) -> anyhow::Result<ShortcutInfo> {
    if std::fs::symlink_metadata(path)?.is_symlink() {
        return Ok(ShortcutInfo { target: link_target(path, &std::fs::read_link(path)?), ..Default::default() });
    }
    if has_ext(path, "url") {
        let web = crate::internet_shortcut::read(path).map_err(anyhow::Error::msg)?;
        return Ok(ShortcutInfo { target: local_path(&web.url).unwrap_or_default(), ..Default::default() });
    }
    let entry = launcher(path)?;
    let icon = entry.get("Icon").unwrap_or_default();
    if entry.get("Type").as_deref() == Some("Link") {
        let target = entry.get("URL").and_then(|u| local_path(&u)).unwrap_or_default();
        return Ok(ShortcutInfo { target, icon, ..Default::default() });
    }
    let command = entry.get("Exec").unwrap_or_default();
    let end = desktop_entry::program_end(&command).unwrap_or(0);
    let words = desktop_entry::words(&command);
    // (`env NAME=value program`: the program is what the launcher is about, and what "Open file location" is asked for)
    let (program, args) = match behind_env(&words) {
        Some(i) => (words[i].as_str(), words[i + 1..].iter().map(|w| desktop_entry::quoted(w)).collect::<Vec<_>>().join(" ")),
        None => (words.first().map_or("", String::as_str), command[end..].trim().to_string()),
    };
    let target = find_program(&program.replace("%%", "%")).or_else(|| find_program(&entry.get("TryExec")?)).unwrap_or_default();
    Ok(ShortcutInfo { target, args, working_dir: entry.get("Path").unwrap_or_default().into(), icon, icon_index: 0 })
}

/// A link's target as a full path: a relative one starts at the link's folder. Only the folder is looked up, so a link to a link
/// gives that link, and a target that is gone still has its name.
fn link_target(link: &Path, target: &Path) -> PathBuf {
    let full = link.parent().unwrap_or(Path::new("")).join(target);
    match (full.parent(), full.file_name()) {
        (Some(dir), Some(name)) => std::fs::canonicalize(dir).map_or(full.clone(), |d| d.join(name)),
        _ => std::fs::canonicalize(&full).unwrap_or(full),
    }
}

/// The path an address names on this computer (`file:///home/ada`, or a path as it is).
fn local_path(url: &str) -> Option<PathBuf> {
    if url.starts_with('/') { Some(url.into()) } else { crate::recent::file_uri_path(url) }
}

/// Which word of a command that starts with `env` is the program it runs.
fn behind_env(words: &[String]) -> Option<usize> {
    if Path::new(words.first()?).file_name()? != "env" {
        return None;
    }
    let mut i = 1;
    while let Some(w) = words.get(i) {
        match w.as_str() {
            "-u" | "--unset" | "-C" | "--chdir" => i += 2,
            // (a whole command line in one word: `env` itself is all that can be said)
            w if w.starts_with("-S") || w.starts_with("--split-string") => return None,
            w if w.starts_with('-') || w.contains('=') => i += 1,
            _ => return Some(i),
        }
    }
    None
}

/// The file of a program as a command names it: a full path is itself, a bare name is looked for on the `PATH`.
fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        return Path::new(name).is_absolute().then(|| name.into());
    }
    if name.is_empty() {
        return None;
    }
    crate::runcmd::search_dirs().into_iter().map(|d| d.join(name)).find(|p| crate::runcmd::is_program_file(p))
}

/// The full path of what `details` of the shortcut `path` have as target, for the rows about it ("Target location").
pub fn target_path(path: &Path, details: &Details) -> PathBuf {
    if details.symlink {
        return link_target(path, Path::new(&details.target));
    }
    find_program(&details.target).unwrap_or_else(|| PathBuf::from(&details.target))
}

/// Text for a one-line box, which has no room for a line break. ([`save`] compares with this same text, so what the box could not show
/// is no edit.)
pub(crate) fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
}

/// Everything the Shortcut page shows about a symbolic link or a launcher of a program.
pub fn details(path: &Path) -> anyhow::Result<Details> {
    if path.is_symlink() {
        let target = one_line(&std::fs::read_link(path)?.to_string_lossy()).trim().to_string();
        return Ok(Details { target, symlink: true, ..Default::default() });
    }
    let entry = launcher(path)?;
    anyhow::ensure!(entry.get("Type").as_deref() == Some("Application"), "{}: starts no program", path.display());
    Ok(details_of(&entry, &language()))
}

fn language() -> String {
    crate::openwith::language(|k| std::env::var(k).ok())
}

/// The key a text in the user's language is shown from, so that an edit changes the text that was seen.
fn shown_key(entry: &DesktopEntry, key: &str, lang: &str) -> String {
    desktop_entry::localized_keys(key, lang).into_iter().find(|k| entry.get(k).is_some_and(|v| !v.is_empty())).unwrap_or_else(|| key.to_string())
}

fn details_of(entry: &DesktopEntry, lang: &str) -> Details {
    let command = entry.get("Exec").unwrap_or_default();
    let end = desktop_entry::program_end(&command).unwrap_or(0);
    let program = desktop_entry::words(&command[..end]).pop().unwrap_or_default();
    let text = |key: &str| one_line(&entry.get(key).unwrap_or_default());
    Details {
        target: one_line(&program.replace("%%", "%")).trim().to_string(),
        args: one_line(command[end..].trim()),
        working_dir: text("Path").trim().to_string(),
        comment: text(&shown_key(entry, "Comment", lang)),
        icon: text(&shown_key(entry, "Icon", lang)).trim().to_string(),
        ..Default::default()
    }
}

/// Writes the parts of `d` that differ from the file into it; the rest of the file stays as it is, byte for byte. As on Windows, an
/// empty target keeps the one it has.
pub fn save(path: &Path, d: &Details) -> anyhow::Result<()> {
    if path.is_symlink() {
        let now = details(path)?;
        if d.target.is_empty() || d.target == now.target {
            return Ok(());
        }
        // the new link takes the old one's place in one step: there is no moment with neither
        let new = desktop_entry::beside(path);
        std::os::unix::fs::symlink(from_home(&d.target), &new)?;
        if let Err(e) = std::fs::rename(&new, path) {
            let _ = std::fs::remove_file(&new);
            return Err(e.into());
        }
        return Ok(());
    }
    let mut entry = launcher(path)?;
    let before = entry.bytes();
    edit(&mut entry, d, &language())?;
    let after = entry.bytes();
    if after != before {
        desktop_entry::write_over(path, &after)?;
    }
    Ok(())
}

/// `~/x` as a full path: neither a link nor a launcher knows the `~` of a shell.
fn from_home(path: &str) -> String {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

/// Puts what `d` changes into `entry`.
fn edit(entry: &mut DesktopEntry, d: &Details, lang: &str) -> anyhow::Result<()> {
    let now = details_of(entry, lang);
    let new_target = !d.target.is_empty() && d.target != now.target;
    if new_target || d.args.trim() != now.args.trim() {
        let command = entry.get("Exec").unwrap_or_default();
        let end = desktop_entry::program_end(&command).unwrap_or(0);
        // (the half that was not edited is taken over as it stands)
        let program = if new_target { desktop_entry::quoted(&from_home(&d.target).replace('%', "%%")) } else { command[..end].to_string() };
        let args = if d.args.trim() == now.args.trim() { command[end..].trim().to_string() } else { command_args(&d.args)? };
        anyhow::ensure!(!program.is_empty(), crate::tr::tr("Hedef boş olamaz"));
        entry.set("Exec", Some(format!("{program} {args}").trim_end()));
    }
    if d.working_dir != now.working_dir {
        entry.set("Path", Some(from_home(&d.working_dir)).filter(|p| !p.is_empty()).as_deref());
    }
    for (key, new, old) in [("Comment", &d.comment, &now.comment), ("Icon", &d.icon, &now.icon)] {
        if new == old {
            continue;
        }
        let shown = shown_key(entry, key, lang);
        // (an emptied translation stays as an empty one: without its line the text of another language would come back)
        let gone = new.is_empty() && shown == key;
        let value = if key == "Icon" { from_home(new) } else { new.clone() };
        entry.set(&shown, (!gone).then_some(value.as_str()));
    }
    Ok(())
}

/// The arguments as typed, as a command holds them: each word in the quotes the specification asks for.
fn command_args(typed: &str) -> anyhow::Result<String> {
    anyhow::ensure!(desktop_entry::is_closed(typed), crate::tr::tr("Bağımsız değişkenlerde kapatılmamış bir tırnak var"));
    let words = desktop_entry::words(typed);
    if let Some(code) = words.iter().find_map(|w| desktop_entry::unknown_code(w)) {
        anyhow::bail!(crate::tr::tr("Bağımsız değişkenlerde bilinmeyen bir kod var: {code}. Yüzde işareti için %% yazın.").replace("{code}", &code));
    }
    Ok(words.iter().map(|w| desktop_entry::quoted(w)).collect::<Vec<_>>().join(" "))
}

/// Makes the symbolic link `link_path` to `target`. Something that has the name already is never replaced.
pub fn create(link_path: &Path, target: &Path) -> anyhow::Result<()> {
    // (a server's address or an item inside an archive: a link to it would lead nowhere)
    std::fs::symlink_metadata(target)?;
    std::os::unix::fs::symlink(std::path::absolute(target)?, link_path).map_err(|e| match e.raw_os_error() {
        // (what symlink(2) answers on FAT and exFAT, where being an administrator would not help)
        Some(libc::EPERM) => anyhow::anyhow!(crate::tr::tr("Bu sürücünün dosya sistemi kısayolları (sembolik bağlantıları) desteklemiyor")),
        _ => e.into(),
    })
}

/// The shortcuts [`create`] was refused for want of rights. Nothing here can ask for an administrator's rights as Windows' copy does,
/// so none is made, and the error says why.
pub fn create_asking(refused: &[(PathBuf, PathBuf)]) -> (Vec<PathBuf>, Option<anyhow::Error>) {
    let folder = refused.first().and_then(|(link, _)| link.parent());
    (Vec::new(), folder.map(|f| anyhow::anyhow!(crate::tr::tr("“{folder}” klasörüne yazma izniniz yok").replace("{folder}", &f.display().to_string()))))
}

pub fn is_access_denied(err: &anyhow::Error) -> bool {
    err.chain().filter_map(|e| e.downcast_ref::<std::io::Error>()).any(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Opens what a web shortcut or a launcher is for: its address, or its program. `None` for any other file, and for a launcher that
/// is not [`trusted`]: the desktop's program for the type gets those, as before (most often a text editor).
pub(crate) fn open(path: &Path) -> Option<anyhow::Result<()>> {
    let url = has_ext(path, "url");
    if !url && !has_ext(path, "desktop") {
        return None;
    }
    if url || launcher(path).ok()?.get("Type").as_deref() == Some("Link") {
        let address = crate::internet_shortcut::read(path).ok()?.url;
        let address = address.trim();
        if let Some(file) = local_path(address) {
            return Some(std::fs::metadata(&file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display())).and_then(|_| crate::shell::open(&file)));
        }
        return has_scheme(address).then(|| crate::shell::open(Path::new(address)));
    }
    if !trusted(path, &crate::openwith::Dirs::from_env().data) {
        log::info!("{}: a launcher that may not be executed and is not in an applications folder is not started", path.display());
        return None;
    }
    let bytes = crate::desktop_icon::read_capped(path, crate::desktop_icon::MAX_ENTRY)?;
    let entry = crate::openwith::parse_entry("", path, &String::from_utf8_lossy(&bytes), &language())?;
    let argv = crate::openwith::command_lines(&entry, &[]).into_iter().next().filter(|a| !a.is_empty())?;
    let folder = Some(PathBuf::from(crate::openwith::unescaped(&entry.folder))).filter(|d| d.is_dir());
    Some((|| {
        let argv = if entry.terminal { crate::shell::in_terminal(argv)? } else { argv };
        crate::shell::spawn_detached(Path::new(&argv[0]), &argv[1..], folder.as_deref())
    })())
}

/// `https:`, `mailto:`, `steam:`...: an address another program opens.
fn has_scheme(address: &str) -> bool {
    address.split_once(':').is_some_and(|(s, _)| s.starts_with(|c: char| c.is_ascii_alphabetic()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)))
}

/// Whether a double click may start the launcher `path`: it is one of the installed applications, or somebody gave it the right to
/// be executed, as with a script or an AppImage. A launcher runs any command it likes under any name and icon, so one that only came
/// with a download is not started (KDE's rule too).
fn trusted(path: &Path, data: &[PathBuf]) -> bool {
    if crate::runcmd::is_program_file(path) {
        return true;
    }
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    // (an entry of the applications folder can be a link to a file elsewhere: Nix and Flatpak install them so)
    let folders = [path.parent().and_then(real), real(path)];
    data.iter().filter_map(|d| real(&d.join("applications"))).any(|apps| folders.iter().flatten().any(|f| f.starts_with(&apps)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl Scratch {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("rf-shortcut-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(std::fs::canonicalize(d).unwrap())
        }
        fn file(&self, name: &str, text: &str) -> PathBuf {
            let p = self.0.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }
        fn program(&self, name: &str, text: &str) -> PathBuf {
            let p = self.file(name, text);
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    fn app(exec: &str) -> String {
        format!("[Desktop Entry]\nType=Application\nName=T\nExec={exec}\n")
    }

    /// The text after `change` was made to its details, as the page does it.
    fn edited(text: &str, lang: &str, change: impl Fn(&mut Details)) -> anyhow::Result<String> {
        let mut entry = DesktopEntry::parse(text.as_bytes()).unwrap();
        let mut d = details_of(&entry, lang);
        change(&mut d);
        edit(&mut entry, &d, lang)?;
        Ok(String::from_utf8(entry.bytes()).unwrap())
    }

    /// What starts when the launcher `text` is opened.
    fn argv(text: &str) -> Vec<String> {
        let entry = crate::openwith::parse_entry("t", Path::new("/t.desktop"), text, "").unwrap();
        crate::openwith::command_lines(&entry, &[]).remove(0)
    }

    #[test]
    fn a_symbolic_link_leads_to_its_target_in_full() {
        let s = Scratch::new("link");
        let target = s.file("docs/a.txt", "x");
        for (name, to) in [("abs", target.clone()), ("sub/rel", "../docs/a.txt".into()), ("dot", "./docs/a.txt".into())] {
            let link = s.0.join(name);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&to, &link).unwrap();
            assert_eq!(resolve(&link).unwrap().target, target, "{name}");
            let d = details(&link).unwrap();
            assert_eq!((d.target.as_str(), d.symlink), (to.to_str().unwrap(), true), "the page shows what the link has");
            assert_eq!(target_path(&link, &d), target);
        }
        std::os::unix::fs::symlink("abs", s.0.join("second")).unwrap();
        assert_eq!(resolve(&s.0.join("second")).unwrap().target, s.0.join("abs"), "one step, as a shortcut to a shortcut");
        std::os::unix::fs::symlink("gone/x", s.0.join("broken")).unwrap();
        assert_eq!(resolve(&s.0.join("broken")).unwrap().target, s.0.join("gone/x"));
        std::os::unix::fs::symlink("..", s.0.join("docs/up")).unwrap();
        assert_eq!(resolve(&s.0.join("docs/up")).unwrap().target, s.0);
        assert!(resolve(&target).is_err() && resolve(&s.0.join("none")).is_err());
    }

    #[test]
    fn a_links_target_can_be_changed() {
        let s = Scratch::new("relink");
        s.file("a", "a");
        s.file("b", "b");
        let link = s.0.join("link");
        std::os::unix::fs::symlink("a", &link).unwrap();
        let d = details(&link).unwrap();
        save(&link, &d).unwrap();
        save(&link, &Details { target: String::new(), ..d.clone() }).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("a"), "an empty target keeps the old one");
        save(&link, &Details { target: "b".into(), ..d }).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("b"));
        assert_eq!((std::fs::read(s.0.join("a")).unwrap(), std::fs::read(&link).unwrap()), (b"a".to_vec(), b"b".to_vec()));
        assert_eq!(std::fs::read_dir(&s.0).unwrap().count(), 3, "nothing left beside them");
    }

    #[test]
    fn a_launcher_leads_to_its_program() {
        let s = Scratch::new("program");
        let own = s.program("My App/run it", "#!/bin/sh\n");
        let sh = find_program("sh").expect("sh is on the PATH");
        let read = |text: &str| resolve(&s.file("t.desktop", text)).unwrap();
        let p = own.display();
        for (exec, target, args) in [
            (format!("\"{p}\" --x \"a b\" %U"), &own, "--x \"a b\" %U"),
            ("sh -c true".to_string(), &sh, "-c true"),
            ("env A=1 B=/x sh -c true".to_string(), &sh, "-c true"),
            (format!("/usr/bin/env -u A -i \"{p}\" \"b c\" %f"), &own, "\"b c\" %f"),
        ] {
            let i = read(&app(&exec));
            assert_eq!((&i.target, i.args.as_str()), (target, args), "{exec}");
        }
        let i = read(&(app("rf-no-such-program --x") + "Path=/opt/my\\sapp\nIcon=tool\n"));
        assert_eq!(i, ShortcutInfo { args: "--x".into(), working_dir: "/opt/my app".into(), icon: "tool".into(), ..Default::default() });
        assert_eq!(read(&(app("rf-no-such-program") + "TryExec=sh\n")).target, sh, "TryExec names the program too");
        assert_eq!(read("[Desktop Entry]\nType=Application\nName=T\n").target, PathBuf::new(), "a launcher without a command");
        assert!(resolve(&s.file("t.desktop", "just text")).is_err() && resolve(&s.file("t.txt", &app("sh"))).is_err());
    }

    #[test]
    fn a_link_launcher_leads_to_a_folder_and_a_web_address_nowhere() {
        let s = Scratch::new("folder");
        let dir = s.0.join("a b");
        std::fs::create_dir(&dir).unwrap();
        let url = format!("file://{}", dir.display().to_string().replace(' ', "%20"));
        assert_eq!(resolve(&s.file("t.desktop", &format!("[Desktop Entry]\nType=Link\nURL={url}\n"))).unwrap().target, dir);
        assert_eq!(resolve(&s.file("t.url", &format!("[InternetShortcut]\r\nURL={url}\r\n"))).unwrap().target, dir);
        assert_eq!(resolve(&s.file("w.desktop", "[Desktop Entry]\nType=Link\nURL=https://example.com/\n")).unwrap().target, PathBuf::new());
    }

    #[test]
    fn each_file_gets_its_page() {
        let s = Scratch::new("kind");
        assert_eq!(kind(&s.file("a.desktop", &app("x"))), Some(Kind::Shortcut));
        assert_eq!(kind(&s.file("b.desktop", "[Desktop Entry]\nType=Link\nURL=x:y\n")), Some(Kind::Web));
        assert_eq!(kind(&s.file("c.url", "")), Some(Kind::Web));
        assert_eq!(kind(&s.file("d.desktop", "text")), None);
        assert_eq!(kind(&s.file("e.txt", &app("x"))), None);
        assert_eq!(kind(&s.0), None);
        std::os::unix::fs::symlink("c.url", s.0.join("f.url")).unwrap();
        std::os::unix::fs::symlink(".", s.0.join("g")).unwrap();
        assert_eq!((kind(&s.0.join("f.url")), kind(&s.0.join("g"))), (Some(Kind::Shortcut), Some(Kind::Shortcut)));
    }

    #[test]
    fn the_page_shows_the_command_in_two_parts() {
        let d = |exec: &str| {
            let d = details_of(&DesktopEntry::parse(app(exec).as_bytes()).unwrap(), "");
            (d.target, d.args)
        };
        let two = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(d(r#""/opt/My App/run" --x "a b" %U"#), two("/opt/My App/run", r#"--x "a b" %U"#));
        assert_eq!(d("env A=1 tool %f"), two("env", "A=1 tool %f"), "nothing of it is left out");
        assert_eq!(d(r"C:\\\\x\\\\y.exe"), two(r"C:\x\y.exe", ""));
        assert_eq!(d(r#"sh -c "echo \\$HOME""#), two("sh", r#"-c "echo \$HOME""#));
        assert_eq!(d("/opt/100%%/run %%"), two("/opt/100%/run", "%%"));
        assert_eq!(d("tool"), two("tool", ""));
        assert_eq!(d(""), two("", ""));
    }

    #[test]
    fn a_save_without_an_edit_changes_nothing() {
        for exec in [r#""/opt/My App/run"   --x 'a b' %U"#, r#"sh -c "echo \"hi\" \\$HOME""#, r"a\sb", "a \"unclosed", "50% %z", "  ", "env A=1 tool %f"] {
            let text = app(exec) + "Comment=a\\nb\nIcon= spaced \nPath=/x\n";
            assert_eq!(edited(&text, "", |_| {}).unwrap(), text, "{exec}");
            // an edit of something else leaves the command as it was written, too
            assert_eq!(edited(&text, "", |d| d.icon = "new".into()).unwrap(), text.replace("Icon= spaced", "Icon= new"), "{exec}");
        }
    }

    #[test]
    fn an_edited_command_starts_what_was_typed() {
        let typed = |target: &str, args: &str| {
            let text = edited(&app("old --a %U"), "", |d| (d.target, d.args) = (target.into(), args.into())).unwrap();
            (text.lines().find(|l| l.starts_with("Exec=")).unwrap().to_string(), argv(&text))
        };
        for (target, args, line, runs) in [
            ("new", "--a %U", "Exec=new --a %U", &["new", "--a"][..]),
            ("/opt/My App/run", "", "Exec=\"/opt/My App/run\"", &["/opt/My App/run"]),
            ("/opt/100%/$x", "", r#"Exec="/opt/100%%/\\$x""#, &["/opt/100%/$x"]),
            (r"/a\b", "", r#"Exec="/a\\\\b""#, &[r"/a\b"]),
            ("a", r#"-c "echo \"hi\" \$HOME" 'it is' `x`"#, r#"Exec=a -c "echo \\"hi\\" \\$HOME" "it is" "\\`x\\`""#, &["a", "-c", "echo \"hi\" $HOME", "it is", "`x`"]),
            ("a", "steam://x?a=1&b=2 %u", r#"Exec=a "steam://x?a=1&b=2" %u"#, &["a", "steam://x?a=1&b=2"]),
            ("a", "\"%f\" 100%%", "Exec=a %f 100%%", &["a", "100%"]),
            ("a", r"C:\\x", r#"Exec=a "C:\\\\x""#, &["a", r"C:\x"]),
            ("env", "A=1 \"B=c d\" tool", "Exec=env A=1 \"B=c d\" tool", &["env", "A=1", "B=c d", "tool"]),
        ] {
            assert_eq!(typed(target, args), (line.to_string(), runs.iter().map(|w| w.to_string()).collect()), "{target} {args}");
        }
    }

    #[test]
    fn the_part_of_a_command_that_was_not_edited_stays() {
        let text = app(r#""/opt/My App/run"   'a b' %U"#);
        assert_eq!(edited(&text, "", |d| d.target = "new".into()).unwrap(), app("new 'a b' %U"));
        assert_eq!(edited(&text, "", |d| d.args = "%f".into()).unwrap(), app(r#""/opt/My App/run" %f"#));
        assert_eq!(edited(&text, "", |d| d.args = String::new()).unwrap(), app(r#""/opt/My App/run""#));
        assert_eq!(edited(&text, "", |d| d.target = String::new()).unwrap(), text, "an empty target keeps the old one");
    }

    #[test]
    fn arguments_no_launcher_could_read_are_refused() {
        for args in ["\"a", "it's", "50%", "%z", "a\\"] {
            assert!(edited(&app("a"), "", |d| d.args = args.into()).is_err(), "{args}");
        }
        assert!(edited("[Desktop Entry]\nType=Application\n", "", |d| d.args = "x".into()).is_err(), "arguments without a program");
    }

    #[test]
    fn the_comment_shown_is_the_one_edited() {
        let text = app("a") + "Comment=Reads mail\nComment[tr]=Posta okur\nComment[de]=Liest Post\n";
        let shown = |lang: &str| details_of(&DesktopEntry::parse(text.as_bytes()).unwrap(), lang).comment;
        assert_eq!((shown("tr_TR.UTF-8"), shown("fr_FR.UTF-8")), ("Posta okur".to_string(), "Reads mail".to_string()));
        assert_eq!(edited(&text, "tr_TR.UTF-8", |d| d.comment = "Yeni".into()).unwrap(), text.replace("Posta okur", "Yeni"));
        assert_eq!(edited(&text, "fr_FR.UTF-8", |d| d.comment = "New".into()).unwrap(), text.replace("Reads mail", "New"));
        assert_eq!(edited(&text, "tr", |d| d.comment = String::new()).unwrap(), text.replace("Posta okur", ""));
        assert_eq!(edited(&text, "", |d| d.comment = String::new()).unwrap(), text.replace("Comment=Reads mail\n", ""));
        assert_eq!(edited(&app("a"), "tr", |d| d.comment = " a\\b".into()).unwrap(), app("a") + "Comment=\\sa\\\\b\n");
    }

    #[test]
    fn a_saved_launcher_keeps_the_rest_of_its_file() {
        let s = Scratch::new("save");
        let text = "#!/usr/bin/env xdg-open\n[Desktop Entry]\nType=Application\nName=T\nName[tr]=Ş\nExec=a %U\nX-Odd = 1\n\n# more\n[Desktop Action n]\nName=N\nExec=a -n\n";
        let file = s.program("t.desktop", text);
        let mut d = details(&file).unwrap();
        (d.target, d.working_dir, d.icon) = ("/opt/b".into(), "/opt/my dir".into(), "/opt/b.png".into());
        save(&file, &d).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text.replace("Exec=a %U\nX-Odd = 1\n", "Exec=/opt/b %U\nX-Odd = 1\nPath=/opt/my dir\nIcon=/opt/b.png\n"));
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(details(&file).unwrap(), d);
        (d.working_dir, d.icon) = (String::new(), String::new());
        save(&file, &d).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text.replace("Exec=a %U", "Exec=/opt/b %U"));
    }

    #[test]
    fn a_home_path_is_written_in_full() {
        let home = dirs::home_dir().unwrap().display().to_string();
        assert_eq!(edited(&app("a"), "", |d| d.target = "~/bin/x".into()).unwrap(), app(&desktop_entry::quoted(&format!("{home}/bin/x"))));
        assert_eq!(from_home("~other/x"), "~other/x");
    }

    #[test]
    fn a_new_link_never_takes_the_place_of_something() {
        let s = Scratch::new("create");
        let (target, link) = (s.file("a.txt", "a"), s.0.join("link"));
        create(&link, &target).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        let e = create(&s.file("taken", "mine"), &target).unwrap_err();
        assert!(!is_access_denied(&e));
        assert_eq!(std::fs::read(s.0.join("taken")).unwrap(), b"mine");
        assert!(create(&link, &target).is_err());
        assert!(create(&s.0.join("x"), Path::new("sftp://host/a")).is_err() && create(&s.0.join("x"), &s.0.join("none")).is_err());
        assert!(!s.0.join("x").is_symlink());
    }

    #[test]
    fn a_folder_the_user_may_not_write_in_is_told() {
        let s = Scratch::new("denied");
        let (target, dir) = (s.file("a.txt", "a"), s.0.join("locked"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let link = dir.join("a.txt");
        let made = create(&link, &target);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // (root may write anywhere)
        if unsafe { libc::geteuid() } != 0 {
            assert!(is_access_denied(&made.unwrap_err()));
        }
        assert!(is_access_denied(&anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EACCES)).context("while saving")));
        assert!(!is_access_denied(&anyhow::anyhow!("no")));
        let (made, error) = create_asking(&[(link, target)]);
        assert!(made.is_empty() && error.unwrap().to_string().contains("locked"));
        assert!(create_asking(&[]).1.is_none());
    }

    #[test]
    fn only_installed_or_executable_launchers_are_started() {
        let s = Scratch::new("trust");
        let data = [s.0.join("share")];
        let installed = s.file("share/applications/kit/a.desktop", &app("x"));
        let download = s.file("Downloads/a.desktop", &app("x"));
        assert!(trusted(&installed, &data));
        assert!(!trusted(&download, &data));
        assert!(!trusted(&s.0.join("share/applications/../../Downloads/a.desktop"), &data));
        assert!(open(&download).is_none(), "the desktop's program for the type gets it");
        std::os::unix::fs::symlink(&installed, s.0.join("Downloads/link.desktop")).unwrap();
        std::os::unix::fs::symlink(&download, s.0.join("share/applications/link.desktop")).unwrap();
        assert!(trusted(&s.0.join("Downloads/link.desktop"), &data) && trusted(&s.0.join("share/applications/link.desktop"), &data));
        std::fs::set_permissions(&download, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(trusted(&download, &data));
    }

    #[test]
    fn an_opened_launcher_starts_its_program_in_its_folder() {
        let s = Scratch::new("open");
        std::fs::create_dir(s.0.join("game")).unwrap();
        let program = s.program("bin/my tool", "#!/bin/sh\nprintf '%s|' \"$PWD\" \"$@\" > \"$1.part\"\nmv \"$1.part\" \"$1\"\n");
        let ran = s.0.join("ran");
        let file = s.program("t.desktop", &(app(&format!("\"{}\" {} --title=%c %U %%", program.display(), ran.display())) + &format!("Path={}\n", s.0.join("game").display())));
        // (the way a double click goes)
        crate::openrules::open(&file).unwrap();
        for _ in 0..250 {
            if ran.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), format!("{}|{}|--title=T|%|", s.0.join("game").display(), ran.display()));
        // a program that is not there is said, not handed to a text editor
        assert!(open(&s.program("gone.desktop", &app("/nonexistent/rf-tool"))).unwrap().is_err());
        assert!(open(&s.file("a.txt", "x")).is_none());
    }

    #[test]
    fn an_address_needs_a_scheme_to_be_opened() {
        assert!(has_scheme("https://example.com") && has_scheme("mailto:a@b.c") && has_scheme("steam://run/1"));
        assert!(!has_scheme("example.com") && !has_scheme("--help") && !has_scheme("-x:y") && !has_scheme("a b:c") && !has_scheme(":x"));
        let s = Scratch::new("address");
        assert!(open(&s.file("a.url", "[InternetShortcut]\nURL=--help\n")).is_none());
        assert!(open(&s.file("b.url", "[InternetShortcut]\nURL=file:///nonexistent/rf\n")).unwrap().is_err());
    }

    /// Every launcher of this computer is read and resolved, and a save without an edit leaves a copy of it byte for byte as it was.
    /// `RF_LAUNCHERS=1 cargo test ... every_launcher -- --nocapture` says how many there were.
    #[test]
    fn every_launcher_of_this_computer_survives_a_save() {
        let s = Scratch::new("real");
        let (mut read, mut found, mut quoted) = (0, 0, 0);
        for data in crate::openwith::Dirs::from_env().data {
            let mut left = vec![data.join("applications")];
            while let Some(dir) = left.pop() {
                for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        left.push(e.path());
                    }
                    if !has_ext(&e.path(), "desktop") {
                        continue;
                    }
                    let Ok(bytes) = std::fs::read(e.path()) else { continue };
                    let copy = s.0.join("copy.desktop");
                    std::fs::write(&copy, &bytes).unwrap();
                    let (Ok(info), Ok(d)) = (resolve(&copy), details(&copy)) else { continue };
                    read += 1;
                    found += usize::from(info.target.exists());
                    save(&copy, &d).unwrap();
                    assert_eq!(std::fs::read(&copy).unwrap(), bytes, "{}", e.path().display());
                    // the command written new, with every word in the quotes of the specification, still starts the same
                    let mut entry = DesktopEntry::parse(&bytes).unwrap();
                    let command = entry.get("Exec").unwrap_or_default();
                    entry.set("Exec", Some(&desktop_entry::words(&command).iter().map(|w| desktop_entry::quoted(w)).collect::<Vec<_>>().join(" ")));
                    assert_eq!(desktop_entry::words(&entry.get("Exec").unwrap()), desktop_entry::words(&command), "{}", e.path().display());
                    quoted += 1;
                }
            }
        }
        if std::env::var_os("RF_LAUNCHERS").is_some() {
            println!("{read} launchers read and saved unchanged, {found} with their program found, {quoted} commands quoted again");
        }
    }
}
