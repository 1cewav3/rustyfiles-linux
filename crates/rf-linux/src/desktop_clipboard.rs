//! The files copied or cut in rustyfiles, and what the desktop's clipboard holds beside them.
//!
//! rustyfiles keeps its own record of what it copied: that is what its own paste uses, with the paths as they are. The same files go
//! on the desktop's clipboard for the other programs. The two must not drift apart: once another program copies something, the record
//! is forgotten ([`State::selection`], [`State::replaced`]), or Ctrl+V would paste files copied long before.
//!
//! The way to the desktop's clipboard ([`Link`]) is the first of these that works:
//! 1. the data-control protocol (`data_control`): KDE, niri, sway, Hyprland. Every type at once, and changes are told;
//! 2. `wl-copy` and `wl-paste` on another Wayland desktop (GNOME), `xclip` on X11: one type at a time. A copy keeps its helper
//!    running, and the helper ends when another program copies something, which is how that is noticed here;
//! 3. neither: the files stay inside rustyfiles, and the window lends what GPUI can read ([`State::lent`]).

use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::clipboard::Content;
use crate::clipboard_formats::{self as formats, Files};
use crate::data_control::{Client, Event, read_all};
use crate::fileops::Transfer;

/// What another program has on the clipboard, as far as it is known.
#[derive(Clone, Debug, PartialEq)]
enum Desktop {
    /// It has to be asked, which only a paste does.
    Unknown,
    /// These types; none is an empty clipboard.
    Holds(Vec<String>),
    /// Read by the window: the type and the content.
    Lent(String, Vec<u8>),
}

pub(crate) struct State {
    ours: Option<Files>,
    desktop: Desktop,
    /// The other program's files were cut there, as last read.
    foreign_cut: bool,
    sequence: u32,
    /// Counts what rustyfiles put on the desktop's clipboard or took off it.
    generation: u32,
}

impl State {
    const fn new() -> State {
        State { ours: None, desktop: Desktop::Holds(Vec::new()), foreign_cut: false, sequence: 1, generation: 0 }
    }

    fn set(&mut self, files: Files) -> u32 {
        self.ours = Some(files);
        self.changed(Desktop::Holds(Vec::new()));
        self.generation += 1;
        self.generation
    }

    /// Forgets everything. The number to take the files off the desktop's clipboard with, when they were cut (once moved or
    /// cancelled, a cut must not be pasted anywhere); anything else is another program's to keep, or can still be pasted there.
    fn clear(&mut self, watched: bool) -> Option<u32> {
        let cut = self.foreign_cut || matches!(self.ours, Some((_, Transfer::Move)));
        self.ours = None;
        self.changed(if watched { Desktop::Holds(Vec::new()) } else { Desktop::Unknown });
        cut.then(|| {
            self.generation += 1;
            self.generation
        })
    }

    fn changed(&mut self, desktop: Desktop) {
        self.desktop = desktop;
        self.foreign_cut = false;
        self.sequence = self.sequence.wrapping_add(1);
    }

    /// The compositor says what another program holds. `after` is how far it had come with what was asked from here.
    fn selection(&mut self, after: u32, types: Vec<String>) {
        // (it is about the time before our newest copy)
        if after != self.generation {
            return;
        }
        if types.is_empty() && self.ours.is_none() && !matches!(&self.desktop, Desktop::Holds(t) if !t.is_empty()) {
            self.desktop = Desktop::Holds(types);
            return;
        }
        self.ours = None;
        self.changed(Desktop::Holds(types));
    }

    /// The helper that held copy number `generation` ended: another program copied something.
    fn replaced(&mut self, generation: u32) {
        if generation == self.generation {
            self.ours = None;
            self.changed(Desktop::Unknown);
        }
    }

    fn lent(&mut self, what: Option<(String, Vec<u8>)>) {
        if self.ours.is_none() {
            self.desktop = what.map_or(Desktop::Unknown, |(mime, bytes)| Desktop::Lent(mime, bytes));
        }
    }

    fn has_files(&self) -> bool {
        self.ours.is_some() || matches!(&self.desktop, Desktop::Holds(t) if formats::holds_files(t))
    }

    /// Known to hold something that can be pasted.
    fn holds_something(&self) -> bool {
        self.has_files() || matches!(&self.desktop, Desktop::Holds(t) if !formats::content_types(t).is_empty())
    }

    /// Something can be pasted, or might be: asking would keep a menu waiting.
    fn can_paste(&self) -> bool {
        self.holds_something() || !matches!(self.desktop, Desktop::Holds(_))
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());
/// Copies, cuts and clears go to the desktop one after the other, in the order they are recorded here.
static TURN: Mutex<()> = Mutex::new(());
static ATTACHED: AtomicBool = AtomicBool::new(false);
static LINK: OnceLock<Link> = OnceLock::new();
/// The helper that holds the files copied here, with the number of the copy.
static HELPER: Mutex<Option<(u32, Child)>> = Mutex::new(None);

enum Link {
    Compositor(Arc<Client>),
    Tool(Tool),
    None,
}

fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The way to the desktop's clipboard, found on first use (which waits for the compositor: not for the UI thread).
fn link() -> &'static Link {
    if !ATTACHED.load(Ordering::Relaxed) {
        return &Link::None;
    }
    LINK.get_or_init(|| {
        let on_event = |event| match event {
            Event::Selection { after, types } => lock(&STATE).selection(after, types),
            Event::Lost => lock(&STATE).changed(Desktop::Unknown),
        };
        if let Some(client) = Client::connect(on_event) {
            log::info!("clipboard: shared through the compositor");
            return Link::Compositor(client);
        }
        let tool = Tool::here(&|name| std::env::var(name).unwrap_or_default(), &crate::on_path);
        log::info!("clipboard: shared through {tool:?}");
        tool.map_or(Link::None, Link::Tool)
    })
}

/// Whether changes of the clipboard are told, so that what is known of it is true.
fn watched() -> bool {
    !ATTACHED.load(Ordering::Relaxed) || matches!(LINK.get(), Some(Link::Compositor(_)))
}

/// Joins the desktop's clipboard, for the rest of the run. Without this (tests, commands without a window) nothing outside this
/// process is touched.
pub(crate) fn attach() {
    if !ATTACHED.swap(true, Ordering::Relaxed) {
        lock(&STATE).desktop = Desktop::Unknown;
        std::thread::spawn(link);
    }
}

pub(crate) fn sequence() -> u32 {
    lock(&STATE).sequence
}

pub(crate) fn has_files() -> bool {
    lock(&STATE).has_files()
}

pub(crate) fn can_paste() -> bool {
    lock(&STATE).can_paste()
}

pub(crate) fn holds_something() -> bool {
    lock(&STATE).holds_something()
}

/// What goes to the other programs: items cut in the trash are offered as a copy, since a move by another program would leave the
/// trash's note about them behind.
fn kind_outside(paths: &[PathBuf], kind: Transfer) -> Transfer {
    if paths.iter().any(|p| crate::recycle::in_bin(p)) { Transfer::Copy } else { kind }
}

fn desktop_name() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()
}

pub(crate) fn set_files(paths: &[PathBuf], kind: Transfer) {
    if paths.is_empty() {
        return clear();
    }
    let _turn = lock(&TURN);
    let generation = lock(&STATE).set((paths.to_vec(), kind));
    let outside = kind_outside(paths, kind);
    match link() {
        Link::Compositor(client) => client.offer(generation, formats::all(paths, outside)),
        Link::Tool(tool) => {
            let (mime, data) = formats::single(paths, outside, &desktop_name());
            if let Err(e) = tool.hold(generation, mime, data) {
                log::warn!("clipboard: the files stay inside rustyfiles: {e}");
            }
        }
        Link::None => {}
    }
}

pub(crate) fn clear() {
    let _turn = lock(&TURN);
    let taken_off = lock(&STATE).clear(watched());
    let Some(generation) = taken_off else { return };
    match link() {
        Link::Compositor(client) => client.clear(generation),
        Link::Tool(tool) => tool.empty(),
        Link::None => {}
    }
}

/// On exit the compositor would empty the clipboard of what this process put there: `wl-copy` takes it over, so files copied just
/// before the window was closed can still be pasted. (A helper that holds them already goes on by itself.)
pub(crate) fn hand_over() {
    let files = lock(&STATE).ours.clone();
    let (Some(Link::Compositor(_)), Some((paths, kind)), true) = (LINK.get(), files, crate::on_path("wl-copy")) else { return };
    let (mime, data) = formats::single(&paths, kind_outside(&paths, kind), &desktop_name());
    // (it leaves a process of its own behind and ends, which takes a few milliseconds; a stuck one must not hold the exit up)
    let Ok(mut child) = Tool::WlClipboard.command(&["wl-copy", "--type", mime]).stdin(Stdio::piped()).spawn() else { return };
    if let Some(mut to) = child.stdin.take() {
        let _ = to.write_all(&data);
    }
    for _ in 0..100 {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Whether the window has to read the clipboard for a paste ([`lend`]): nothing else here can.
pub(crate) fn wants_window() -> bool {
    ATTACHED.load(Ordering::Relaxed) && matches!(LINK.get(), Some(Link::None)) && lock(&STATE).ours.is_none()
}

pub(crate) fn lend(what: Option<(String, Vec<u8>)>) {
    lock(&STATE).lent(what);
}

/// Reads the clipboard of the other programs.
struct Reader {
    desktop: Desktop,
    link: &'static Link,
}

impl Reader {
    /// `None` when rustyfiles' own files are what a paste takes.
    fn new() -> (Option<Files>, Reader, u32) {
        let link = link();
        let (ours, desktop, sequence) = {
            let s = lock(&STATE);
            (s.ours.clone(), s.desktop.clone(), s.sequence)
        };
        (ours, Reader { desktop, link }, sequence)
    }

    fn types(&self) -> Vec<String> {
        match (&self.desktop, self.link) {
            (Desktop::Holds(types), _) => types.clone(),
            (Desktop::Lent(mime, _), _) => vec![mime.clone()],
            (Desktop::Unknown, Link::Tool(tool)) => tool.types(),
            _ => Vec::new(),
        }
    }

    fn read(&self, mime: &str) -> Option<Vec<u8>> {
        match (&self.desktop, self.link) {
            (Desktop::Lent(lent, bytes), _) => (lent == mime).then(|| bytes.clone()),
            (_, Link::Compositor(client)) => client.read(mime),
            (_, Link::Tool(tool)) => tool.read(mime),
            _ => None,
        }
    }
}

/// The files in what `read` gives of a clipboard with these `types`. `text_only`: the types say nothing about files because the
/// reader sees text alone, so a text of full paths is looked at too.
fn files_in(types: &[String], read: &dyn Fn(&str) -> Option<Vec<u8>>, text_only: bool) -> Option<Files> {
    let host = formats::host_name();
    if formats::has(types, formats::GNOME)
        && let Some(files) = read(formats::GNOME).and_then(|b| formats::parse_gnome(&b, &host))
    {
        return Some(files);
    }
    if formats::has(types, formats::URI_LIST) {
        let paths = formats::parse_uri_list(&read(formats::URI_LIST)?, &host);
        let cut = !paths.is_empty() && formats::has(types, formats::KDE_CUT) && read(formats::KDE_CUT).is_some_and(|b| b.first() == Some(&b'1'));
        return (!paths.is_empty()).then_some((paths, if cut { Transfer::Move } else { Transfer::Copy }));
    }
    if formats::picture_type(types).is_some() {
        return None;
    }
    let text = read(formats::text_type(types)?)?;
    formats::parse_text(&String::from_utf8_lossy(&text), &host, text_only)
}

/// The picture or the text in it, for a paste that found no files.
fn content_in(types: &[String], read: &dyn Fn(&str) -> Option<Vec<u8>>) -> Option<Content> {
    // files that are not on this computer (another file manager's network folder): their addresses are no text to make a file of
    if formats::has(types, formats::GNOME) || (formats::has(types, formats::URI_LIST) && !read(formats::URI_LIST).is_none_or(|b| formats::only_links(&b))) {
        log::info!("clipboard: the copied files are not on this computer");
        return None;
    }
    formats::content_types(types).into_iter().find_map(|mime| formats::content(mime, read(mime)?))
}

pub(crate) fn files() -> Option<Files> {
    let (ours, reader, sequence) = Reader::new();
    if ours.is_some() {
        return ours;
    }
    let files = files_in(&reader.types(), &|mime| reader.read(mime), matches!(reader.desktop, Desktop::Lent(..)))?;
    let mut state = lock(&STATE);
    if state.sequence == sequence {
        state.foreign_cut = files.1 == Transfer::Move;
    }
    Some(files)
}

pub(crate) fn content() -> Option<Content> {
    let (ours, reader, _) = Reader::new();
    if ours.is_some() {
        return None;
    }
    content_in(&reader.types(), &|mime| reader.read(mime))
}

// ---------------------------------------------------------------------------------------------------------------------
// The helper programs
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tool {
    WlClipboard,
    Xclip,
}

impl Tool {
    fn here(env: &dyn Fn(&str) -> String, has: &dyn Fn(&str) -> bool) -> Option<Tool> {
        if !env("WAYLAND_DISPLAY").is_empty() && has("wl-copy") && has("wl-paste") {
            return Some(Tool::WlClipboard);
        }
        // (on Wayland, xclip would talk to the X11 programs' side of the clipboard, which is the same one)
        (!env("DISPLAY").is_empty() && has("xclip")).then_some(Tool::Xclip)
    }

    fn command(self, argv: &[&str]) -> Command {
        let mut c = Command::new(argv[0]);
        c.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // (Ctrl+C in the terminal rustyfiles was started from must not take the copied files along)
        c.process_group(0);
        c
    }

    fn copy_argv(self, mime: &str) -> Vec<&str> {
        match self {
            Tool::WlClipboard => vec!["wl-copy", "--foreground", "--type", mime],
            Tool::Xclip => vec!["xclip", "-quiet", "-selection", "clipboard", "-t", mime, "-i"],
        }
    }

    fn read_argv(self, mime: Option<&str>) -> Vec<&str> {
        match (self, mime) {
            (Tool::WlClipboard, None) => vec!["wl-paste", "--list-types"],
            (Tool::WlClipboard, Some(mime)) => vec!["wl-paste", "--no-newline", "--type", mime],
            (Tool::Xclip, mime) => vec!["xclip", "-selection", "clipboard", "-o", "-t", mime.unwrap_or("TARGETS")],
        }
    }

    /// Starts a helper that holds `data` until another program copies something, and a thread that sleeps until then.
    fn hold(self, generation: u32, mime: &str, data: Vec<u8>) -> std::io::Result<()> {
        let mut child = self.command(&self.copy_argv(mime)).stdin(Stdio::piped()).spawn()?;
        let pid = child.id();
        let to = child.stdin.take();
        // (the helper it takes the clipboard from ends by itself)
        let old = lock(&HELPER).replace((generation, child));
        std::thread::spawn(move || {
            if let Some(mut to) = to {
                let _ = to.write_all(&data);
            }
            let ended = wait_for(pid);
            let mine = lock(&HELPER).take_if(|(g, _)| *g == generation);
            if let Some((_, mut child)) = mine {
                let _ = child.wait();
                // (one that failed never had the clipboard: the files are still what a paste here takes)
                if ended {
                    lock(&STATE).replaced(generation);
                } else {
                    log::warn!("clipboard: {self:?} could not take the copied files");
                }
            }
        });
        if let Some((_, mut old)) = old {
            std::thread::spawn(move || old.wait());
        }
        Ok(())
    }

    /// Takes a cut off the clipboard: the helper holding ours is ended, or another program's is emptied.
    fn empty(self) {
        let held = lock(&HELPER).take();
        if let Some((_, mut child)) = held {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        let argv = match self {
            Tool::WlClipboard => vec!["wl-copy", "--clear"],
            Tool::Xclip => vec!["xclip", "-selection", "clipboard", "-i"],
        };
        if let Ok(mut child) = self.command(&argv).spawn() {
            std::thread::spawn(move || child.wait());
        }
    }

    fn output(self, argv: &[&str]) -> Option<Vec<u8>> {
        let mut child = self.command(argv).stdout(Stdio::piped()).spawn().map_err(|e| log::warn!("clipboard: {}: {e}", argv[0])).ok()?;
        let out = child.stdout.take().map(|out| read_all(&out));
        let _ = child.kill();
        let _ = child.wait();
        out?.map_err(|e| log::warn!("clipboard: {}: {e}", argv[0])).ok().filter(|b| !b.is_empty())
    }

    fn types(self) -> Vec<String> {
        let out = self.output(&self.read_argv(None)).unwrap_or_default();
        String::from_utf8_lossy(&out).lines().map(str::to_string).collect()
    }

    fn read(self, mime: &str) -> Option<Vec<u8>> {
        self.output(&self.read_argv(Some(mime)))
    }
}

/// Sleeps until the child `pid` ends, and leaves it to be collected by its owner. Whether it ended well.
fn wait_for(pid: u32) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        if unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
            return info.si_code == libc::CLD_EXITED && unsafe { info.si_status() } == 0;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| s.to_string()).collect()
    }

    fn ours(kind: Transfer) -> Files {
        (vec![PathBuf::from("/ours/a b")], kind)
    }

    /// A clipboard with these types and contents, as `files_in` and `content_in` read one.
    fn paste(held: &[(&str, &str)]) -> (Option<Files>, Option<Content>) {
        let read = |mime: &str| held.iter().find(|(t, _)| *t == mime).map(|(_, b)| b.as_bytes().to_vec());
        let types = types(&held.iter().map(|(t, _)| *t).collect::<Vec<_>>());
        let files = files_in(&types, &read, false);
        let content = if files.is_none() { content_in(&types, &read) } else { None };
        (files, content)
    }

    #[test]
    fn a_copy_in_another_program_ends_our_record() {
        let mut s = State::new();
        let copy = s.set(ours(Transfer::Copy));
        let before = s.sequence;
        s.selection(copy - 1, types(&["text/plain"]));
        assert!(s.ours.is_some() && s.sequence == before, "what was copied before ours is old news");
        s.selection(copy, types(&["text/plain"]));
        assert!(s.ours.is_none() && s.sequence != before);
        assert!(s.can_paste() && !s.has_files(), "text can be pasted, as a file of it");
        s.selection(copy, types(&["text/uri-list"]));
        assert!(s.has_files());
        s.selection(copy, vec![]);
        assert!(!s.can_paste(), "an emptied clipboard has nothing to paste");
        s.selection(copy, types(&["application/x-something"]));
        assert!(!s.can_paste(), "nothing a folder can take");
    }

    #[test]
    fn a_helper_that_ends_ends_only_the_copy_it_held() {
        let mut s = State::new();
        let first = s.set(ours(Transfer::Copy));
        let second = s.set(ours(Transfer::Move));
        s.replaced(first);
        assert!(s.ours.is_some(), "the first copy was replaced by our own second one");
        s.replaced(second);
        assert!(s.ours.is_none() && s.can_paste() && !s.holds_something(), "something is there, and only a paste asks what");
    }

    #[test]
    fn only_a_cut_is_taken_off_the_desktops_clipboard() {
        let mut s = State::new();
        s.set(ours(Transfer::Copy));
        assert_eq!(s.clear(true), None, "copied files can still be pasted elsewhere");
        assert!(!s.can_paste(), "a paste here waits for what comes next");
        let cut = s.set(ours(Transfer::Move));
        assert_eq!(s.clear(true), Some(cut + 1));
        let emptied = s.sequence;
        s.selection(cut + 1, vec![]);
        assert_eq!(s.sequence, emptied, "the emptied clipboard coming back is not another copy");
        // cut in another program, and pasted here
        s.selection(cut + 1, types(&["x-special/gnome-copied-files"]));
        s.foreign_cut = true;
        assert!(s.clear(true).is_some());
        assert!(!s.foreign_cut);
        s.clear(false);
        assert!(s.can_paste() && !s.holds_something(), "a clipboard nobody watches may hold anything");
    }

    #[test]
    fn files_come_first_then_a_picture_then_text() {
        let gnome = ("x-special/gnome-copied-files", "cut\nfile:///g");
        let list = ("text/uri-list", "file:///u\r\n");
        let (png, text) = (("image/png", "png"), ("text/plain", "hello"));
        assert_eq!(paste(&[text, png, list, gnome]).0, Some((vec!["/g".into()], Transfer::Move)));
        assert_eq!(paste(&[text, png, list]).0, Some((vec!["/u".into()], Transfer::Copy)));
        assert_eq!(paste(&[list, ("application/x-kde-cutselection", "1")]).0, Some((vec!["/u".into()], Transfer::Move)));
        assert_eq!(paste(&[list, ("application/x-kde-cutselection", "0")]).0, Some((vec!["/u".into()], Transfer::Copy)));
        assert!(matches!(paste(&[text, png]), (None, Some(Content::Png(_)))));
        assert!(matches!(paste(&[text]), (None, Some(Content::Text(t))) if t == "hello"));
        assert!(matches!(paste(&[("text/html", "<b>")]), (None, None)));
    }

    #[test]
    fn a_file_list_never_becomes_a_text_file() {
        let there = "sftp://nas/a";
        for held in [
            &[("text/uri-list", there), ("text/plain", there)][..],
            &[("x-special/gnome-copied-files", "copy\nsftp://nas/a"), ("text/plain", there)],
        ] {
            assert!(matches!(paste(held), (None, None)), "{held:?}");
        }
        let link = "https://example.com/";
        assert!(matches!(paste(&[("text/uri-list", link), ("text/plain", link)]), (None, Some(Content::Text(_)))), "a copied link is text");
        let old = "x-special/nautilus-clipboard\ncopy\nfile:///a\n";
        assert_eq!(paste(&[("UTF8_STRING", old)]).0, Some((vec!["/a".into()], Transfer::Copy)));
    }

    #[test]
    fn the_helper_fits_the_session() {
        let here = |wayland: &str, x11: &str, installed: &[&str]| {
            Tool::here(&|v| if v == "WAYLAND_DISPLAY" { wayland.into() } else { x11.into() }, &|p| installed.contains(&p))
        };
        let all = ["wl-copy", "wl-paste", "xclip"];
        assert_eq!(here("wayland-0", ":0", &all), Some(Tool::WlClipboard));
        assert_eq!(here("", ":0", &all), Some(Tool::Xclip));
        assert_eq!(here("wayland-0", ":0", &["xclip"]), Some(Tool::Xclip));
        assert_eq!(here("", ":0", &all[..2]), None);
        assert_eq!(here("", "", &all), None);
    }

    #[test]
    fn a_window_lends_what_nothing_else_can_read() {
        let mut s = State::new();
        s.lent(Some(("text/plain".into(), b"hi".to_vec())));
        assert_eq!(s.desktop, Desktop::Lent("text/plain".into(), b"hi".to_vec()));
        s.set(ours(Transfer::Copy));
        s.lent(None);
        assert!(s.ours.is_some() && s.desktop == Desktop::Holds(vec![]));
        let here = std::env::temp_dir();
        let path = here.display().to_string();
        assert_eq!(files_in(&types(&["text/plain"]), &|_| Some(path.clone().into_bytes()), true), Some((vec![here], Transfer::Copy)));
    }

    /// With the real clipboard: `RF_CLIPBOARD_TEST=1 cargo test -p rf-linux real_clipboard -- --nocapture`. It replaces what is on the
    /// clipboard, and needs `wl-copy` and `wl-paste` (or `xclip` on X11) as the other program. `RF_CLIPBOARD_TEST=tool` goes through
    /// the helper programs also where the compositor could be asked.
    #[test]
    fn files_go_to_and_come_from_the_real_clipboard() {
        let Ok(how) = std::env::var("RF_CLIPBOARD_TEST") else { return };
        let env = |name: &str| std::env::var(name).unwrap_or_default();
        let other = Tool::here(&env, &crate::on_path).expect("no other program to test with");
        if how == "tool" {
            let _ = LINK.set(Link::Tool(other));
        }
        attach();
        let compositor = matches!(link(), Link::Compositor(_));
        println!("through the compositor: {compositor}");
        let until = |what: &str, ok: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !ok() {
                assert!(std::time::Instant::now() < end, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let give = |mime: &str, data: &str| {
            let argv = match other {
                Tool::WlClipboard => vec!["wl-copy", "--type", mime],
                Tool::Xclip => vec!["xclip", "-selection", "clipboard", "-t", mime, "-i"],
            };
            let mut child = other.command(&argv).stdin(Stdio::piped()).spawn().unwrap();
            child.stdin.take().unwrap().write_all(data.as_bytes()).unwrap();
            child.wait().unwrap();
        };
        let paths = vec![PathBuf::from("/tmp/a b #1.txt"), PathBuf::from("/tmp/göl 50%.txt")];
        let list = "file:///tmp/a%20b%20%231.txt\r\nfile:///tmp/g%C3%B6l%2050%25.txt\r\n";
        let gnome = |verb: &str| format!("{verb}\n{}", list.trim_end().replace("\r\n", "\n"));

        for (kind, verb) in [(Transfer::Copy, "copy"), (Transfer::Move, "cut")] {
            set_files(&paths, kind);
            until("our files are offered", &|| other.read(formats::GNOME).as_deref() == Some(gnome(verb).as_bytes()));
            println!("{verb}: {:?}", other.types());
            if compositor {
                assert_eq!(other.read(formats::URI_LIST).unwrap(), list.as_bytes());
                assert_eq!(formats::has(&other.types(), formats::KDE_CUT), kind == Transfer::Move);
            }
            assert_eq!(files(), Some((paths.clone(), kind)), "still our own record");
        }

        let before = sequence();
        give(formats::GNOME, &gnome("cut"));
        until("another program's copy is noticed", &|| sequence() != before);
        assert_eq!(files(), Some((paths.clone(), Transfer::Move)));
        clear();
        until("a pasted cut is taken off the clipboard", &|| other.read(formats::GNOME).is_none());
        assert_eq!(files(), None);

        give(formats::URI_LIST, list);
        until("a plain file list is read", &|| files() == Some((paths.clone(), Transfer::Copy)));
        give("text/plain", "hello");
        until("text is read", &|| files().is_none() && matches!(content(), Some(Content::Text(t)) if t == "hello"));
        assert!(can_paste());

        if compositor && other == Tool::WlClipboard {
            set_files(&paths, Transfer::Copy);
            until("our files are offered again", &|| formats::has(&other.types(), formats::URI_LIST));
            hand_over();
            until("wl-copy holds them after the exit", &|| other.types() == [formats::GNOME]);
            assert_eq!(other.read(formats::GNOME).as_deref(), Some(gnome("copy").as_bytes()));
        }
    }
}
