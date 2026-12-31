//! rustyfiles as the Open / Save window of other programs (issues 4566 and 4658). On Linux a program asks the desktop portal for a
//! file, and xdg-desktop-portal hands the question to the backend the user chose: a program on the session bus that implements
//! `org.freedesktop.impl.portal.FileChooser`. That is `rustyfiles --portal`, which the bus starts when it is first asked.
//!
//! One thread holds the connection and never waits for a window: each request is picked on a thread of its own, by the function
//! [`serve`] is given, and its answer comes back over a channel. So several programs can have a window open at once, and a request
//! is taken back (its window closes) when the portal closes it or when whoever asked is gone from the bus.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::dbus::{FLAG_NO_REPLY_EXPECTED, MSG_METHOD_CALL, MSG_METHOD_RETURN, MSG_SIGNAL, Message, Reader, SessionBus, Writer, read_message};
use crate::openwith::TypePatterns;

/// The first argument of the process that answers the portal.
pub const ARG: &str = "--portal";
/// As `packaging/linux/rustyfiles.portal` and the D-Bus service file beside it name it.
pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.rustyfiles";
/// The name of the backend in `portals.conf`: the `.portal` file's, without its ending.
pub const PORTAL_NAME: &str = "rustyfiles";
/// The line of `portals.conf` that chooses rustyfiles, under `[preferred]`.
pub const PREFERRED_LINE: &str = "org.freedesktop.impl.portal.FileChooser=rustyfiles";

const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";
const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
const BUS: &str = "org.freedesktop.DBus";
/// DBUS_NAME_FLAG_DO_NOT_QUEUE
const DO_NOT_QUEUE: u32 = 4;

// ---------------------------------------------------------------------------------------------------------------------
// A request, and its answer
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Open,
    Save,
    Folder,
}

/// One entry of the file type list: its name, and its patterns as the picker takes them ("*.png;*.jpg").
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub name: String,
    pub spec: String,
}

/// What a program wants picked.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pick {
    pub mode: Mode,
    pub multi: bool,
    pub title: String,
    /// What the OK button says; empty: the picker's own word.
    pub ok_label: String,
    pub folder: Option<PathBuf>,
    pub file_name: String,
    pub filters: Vec<Filter>,
    /// The filter to start with, from 0.
    pub filter: usize,
    /// The id of the program that asks. Empty for most programs outside a sandbox.
    pub app: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picked {
    /// The chosen files as `file://` addresses, and the filter that was chosen at the end.
    Files { uris: Vec<String>, filter: usize },
    Cancelled,
    /// No window could be shown.
    Failed,
}

/// `(name, [(0, pattern) or (1, type)])`, as it comes over the bus and goes back.
type WireFilter = (String, Vec<(u32, String)>);

/// The options of the three methods that rustyfiles knows. The others (`modal`) are passed over.
#[derive(Debug, Default, PartialEq)]
struct Options {
    accept_label: String,
    multiple: bool,
    directory: bool,
    filters: Vec<WireFilter>,
    current_filter: Option<WireFilter>,
    /// The id of each choice and what it is set to when nobody changes it.
    choices: Vec<(String, String)>,
    current_name: String,
    current_folder: Option<PathBuf>,
    current_file: Option<PathBuf>,
    files: Vec<PathBuf>,
}

fn read_text(r: &mut Reader<'_>) -> Option<String> {
    r.string().map(str::to_string)
}

fn read_filter(r: &mut Reader<'_>) -> Option<WireFilter> {
    r.pad(8)?;
    let name = read_text(r)?;
    let rules = r.array(8, |r| {
        r.pad(8)?;
        Some((r.u32()?, read_text(r)?))
    })?;
    Some((name, rules))
}

/// A path as the portal sends one: its bytes with a NUL after them.
fn read_path(r: &mut Reader<'_>) -> Option<PathBuf> {
    let mut bytes = r.array(1, |r| r.u8())?;
    if let Some(end) = bytes.iter().position(|b| *b == 0) {
        bytes.truncate(end);
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

/// A choice `(ssa(ss)s)`: its id, and the option it starts with (the first one when the program names none, "false" for a check box).
fn read_choice(r: &mut Reader<'_>) -> Option<(String, String)> {
    r.pad(8)?;
    let id = read_text(r)?;
    let _label = r.string()?;
    let options = r.array(8, |r| {
        r.pad(8)?;
        let option = read_text(r)?;
        r.string()?;
        Some(option)
    })?;
    let set = read_text(r)?;
    let set = if set.is_empty() { options.into_iter().next().unwrap_or_else(|| "false".into()) } else { set };
    Some((id, set))
}

fn read_options(r: &mut Reader<'_>) -> Option<Options> {
    let mut o = Options::default();
    r.array(8, |r| {
        r.pad(8)?;
        let key = r.string()?;
        let kind = r.signature()?;
        match (key, kind) {
            ("accept_label", "s") => o.accept_label = without_mnemonic(r.string()?),
            ("multiple", "b") => o.multiple = r.u32()? != 0,
            ("directory", "b") => o.directory = r.u32()? != 0,
            ("filters", "a(sa(us))") => o.filters = r.array(8, read_filter)?,
            ("current_filter", "(sa(us))") => o.current_filter = Some(read_filter(r)?),
            ("choices", "a(ssa(ss)s)") => o.choices = r.array(8, read_choice)?,
            ("current_name", "s") => o.current_name = read_text(r)?,
            ("current_folder", "ay") => o.current_folder = Some(read_path(r)?).filter(|p| p.is_absolute()),
            ("current_file", "ay") => o.current_file = Some(read_path(r)?).filter(|p| p.is_absolute()),
            ("files", "aay") => o.files = r.array(4, read_path)?,
            // (one this version does not know, or a known one of another type)
            _ => r.skip_value(kind)?,
        }
        Some(())
    })?;
    Some(o)
}

/// GTK's underlined letter, "_Open", which the picker's button does not have; "__" is an underscore.
fn without_mnemonic(label: &str) -> String {
    let mut out = String::new();
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        out.extend(if c == '_' { chars.next() } else { Some(c) });
    }
    out
}

/// A pattern in the form the picker knows, which has `*` and `?` and does not look at capitals. Chromium writes "*.[zZ][iI][pP]" for
/// "*.zip"; a set of different characters becomes `?`, which shows a file too many rather than one too few.
fn plain_pattern(glob: &str) -> String {
    let mut out = String::new();
    let mut rest = glob;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        // (a `]` right after the bracket belongs to the set)
        let end = if c == '[' { rest.char_indices().skip(1).find(|(_, c)| *c == ']').map(|(i, _)| i) } else { None };
        match end {
            Some(end) => {
                let mut set = rest[..end].chars().flat_map(char::to_lowercase);
                let first = set.next().unwrap_or('?');
                out.push(if !matches!(first, '!' | '^') && set.all(|c| c == first) { first } else { '?' });
                rest = &rest[end + 1..];
            }
            // (the picker's list of patterns is divided by it)
            None => out.push(if c == ';' { '?' } else { c }),
        }
    }
    out
}

/// The picker's patterns for a filter. `types` is asked for the patterns of a file type.
fn spec_of(rules: &[(u32, String)], types: &mut dyn FnMut(&str) -> Vec<String>) -> String {
    let mut patterns: Vec<String> = Vec::new();
    for (kind, text) in rules {
        let more = match kind {
            0 => vec![plain_pattern(text)],
            1 => types(text),
            _ => Vec::new(),
        };
        for p in more {
            if !p.is_empty() && !patterns.iter().any(|q| q.eq_ignore_ascii_case(&p)) {
                patterns.push(p);
            }
        }
    }
    // (only types the desktop has no pattern for: everything shows, or the list would be empty for no reason the user could see)
    if patterns.is_empty() { "*".into() } else { patterns.join(";") }
}

/// What is left to do with a pick's answer.
#[derive(Debug, Default, PartialEq)]
struct Reply {
    filters: Vec<WireFilter>,
    choices: Vec<(String, String)>,
    /// SaveFiles: a folder is picked, and these files go into it.
    files: Option<Vec<PathBuf>>,
    /// OpenFile says that the files may be written to as well.
    writable: bool,
}

/// The arguments of `member`: the request's object, what to pick and what to answer with.
fn read_request(member: &str, body: &[u8], le: bool, types: &mut dyn FnMut(&str) -> Vec<String>) -> Option<(String, Pick, Reply)> {
    let mut r = Reader::new(body, le);
    let handle = read_text(&mut r)?;
    let app = read_text(&mut r)?;
    // (the window that asks: GPUI cannot put a window of its own above another program's)
    let _parent = r.string()?;
    let title = read_text(&mut r)?;
    let o = read_options(&mut r)?;
    let mode = match member {
        "OpenFile" if o.directory => Mode::Folder,
        "OpenFile" => Mode::Open,
        "SaveFile" => Mode::Save,
        "SaveFiles" => Mode::Folder,
        _ => return None,
    };
    // a filter given alone is the only one, and one that is not in the list is offered too
    let mut filters = o.filters;
    let filter = match o.current_filter {
        Some(f) => filters.iter().position(|g| *g == f).unwrap_or_else(|| {
            filters.push(f);
            filters.len() - 1
        }),
        None => 0,
    };
    let file = o.current_file.as_deref();
    let pick = Pick {
        mode,
        multi: o.multiple && mode == Mode::Open,
        title,
        ok_label: o.accept_label,
        folder: o.current_folder.or_else(|| file.and_then(Path::parent).map(Path::to_path_buf)),
        file_name: match file.and_then(Path::file_name) {
            Some(name) if o.current_name.is_empty() => name.to_string_lossy().into_owned(),
            _ => o.current_name,
        },
        filters: filters.iter().map(|(name, rules)| Filter { name: name.clone(), spec: spec_of(rules, types) }).collect(),
        filter,
        app,
    };
    let files = (member == "SaveFiles").then_some(o.files);
    Some((handle, pick, Reply { filters, choices: o.choices, files, writable: member == "OpenFile" }))
}

/// The addresses SaveFiles answers with: each file in the folder that was picked, under a name that is free there.
fn addresses_in(folder: &Path, files: &[PathBuf], taken: impl Fn(&Path) -> bool) -> Vec<String> {
    let mut out: Vec<PathBuf> = Vec::new();
    // (only the name: a path in it could lead out of the folder)
    for name in files.iter().filter_map(|f| f.file_name()) {
        let name = Path::new(name);
        let mut at = folder.join(name);
        let mut n = 1;
        while taken(&at) || out.contains(&at) {
            let mut next = name.file_stem().unwrap_or_default().to_os_string();
            next.push(format!(" ({n})"));
            if let Some(ext) = name.extension() {
                next.push(".");
                next.push(ext);
            }
            at = folder.join(next);
            n += 1;
        }
        out.push(at);
    }
    out.iter().map(|p| crate::fileactions::file_uri(p)).collect()
}

fn write_filter(w: &mut Writer, (name, rules): &WireFilter) {
    w.pad(8);
    w.string(name);
    w.array(8, |w| {
        for (kind, text) in rules {
            w.pad(8);
            w.u32(*kind);
            w.string(text);
        }
    });
}

/// The reply of the three methods, `ua{sv}`: 0 and what was picked, 1 when the user cancelled, 2 when it ended in another way.
fn write_reply(picked: &Picked, reply: &Reply) -> Vec<u8> {
    let mut w = Writer::new();
    let Picked::Files { uris, filter } = picked else {
        w.u32(if *picked == Picked::Cancelled { 1 } else { 2 });
        w.array(8, |_| {});
        return w.into_bytes();
    };
    w.u32(0);
    w.array(8, |w| {
        let entry = |w: &mut Writer, key: &str| {
            w.pad(8);
            w.string(key);
        };
        entry(w, "uris");
        w.variant("as", |w| w.array(4, |w| uris.iter().for_each(|u| w.string(u))));
        if !reply.choices.is_empty() {
            entry(w, "choices");
            w.variant("a(ss)", |w| {
                w.array(8, |w| {
                    for (id, set) in &reply.choices {
                        w.pad(8);
                        w.string(id);
                        w.string(set);
                    }
                })
            });
        }
        if let Some(f) = reply.filters.get(*filter) {
            entry(w, "current_filter");
            w.variant("(sa(us))", |w| write_filter(w, f));
        }
        if reply.writable {
            entry(w, "writable");
            w.variant("b", |w| w.bool(true));
        }
    });
    w.into_bytes()
}

// ---------------------------------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------------------------------

/// Shows a window for a request and waits for its answer, on a thread of its own. The stream ends when nobody waits for the answer
/// any more: the window is to close then.
pub type Picker = Arc<dyn Fn(&Pick, &UnixStream) -> Picked + Send + Sync>;

/// A request whose window is open.
struct Waiting {
    id: u64,
    handle: String,
    serial: u32,
    sender: Option<String>,
    reply: Reply,
    /// Dropped with this: the picker's end of it then reads its end.
    _closes: UnixStream,
    /// The question whether the sender is still on the bus.
    asked: u32,
}

struct Service {
    bus: SessionBus,
    picker: Picker,
    waiting: Vec<Waiting>,
    next_id: u64,
    done: Sender<(u64, Picked)>,
    /// A byte written here wakes the bus's thread.
    wake: Arc<UnixStream>,
    /// The name went to another process: what is open is still answered, nothing new is taken.
    leaving: bool,
}

/// Answers the desktop portal until the session ends. `idle`: ends after that long with nothing to do, for a process the bus starts
/// again when it is asked for (`busy`: other reasons to stay).
pub fn serve(picker: Picker, idle: Option<Duration>, busy: impl Fn() -> bool) -> io::Result<()> {
    let mut bus = SessionBus::connect()?;
    match bus.request_name(BUS_NAME, DO_NOT_QUEUE)? {
        // 1 = PRIMARY_OWNER, 4 = ALREADY_OWNER
        1 | 4 => serve_on(bus, picker, idle, busy),
        _ => Err(io::Error::new(io::ErrorKind::AddrInUse, format!("another process already answers for {BUS_NAME}"))),
    }
}

/// How long the process the bus started stays when nobody asks for anything; `None` for one started by hand. The bus says so in the
/// environment.
pub fn idle_limit() -> Option<Duration> {
    std::env::var_os("DBUS_STARTER_BUS_TYPE").map(|_| Duration::from_secs(120))
}

fn serve_on(bus: SessionBus, picker: Picker, idle: Option<Duration>, busy: impl Fn() -> bool) -> io::Result<()> {
    let (wake, mut woken) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    woken.set_nonblocking(true)?;
    let (done, results) = channel();
    let mut s = Service { bus, picker, waiting: Vec::new(), next_id: 0, done, wake: Arc::new(wake), leaving: false };
    let mut since = Instant::now();
    loop {
        // (what came before the name was ours, and while it was given back)
        while let Some(m) = s.bus.pending.pop_front() {
            s.handle(&m)?;
            since = Instant::now();
        }
        if s.waiting.is_empty() {
            if s.leaving {
                return Ok(());
            }
            if idle.is_some_and(|limit| since.elapsed() >= limit) {
                if busy() {
                    since = Instant::now();
                } else {
                    // the name first: a request sent from now on starts a new process, and one that came before is still taken
                    s.bus.release_name(BUS_NAME)?;
                    s.leaving = true;
                    continue;
                }
            }
        }
        let timeout = match idle.filter(|_| s.waiting.is_empty()) {
            Some(limit) => limit.saturating_sub(since.elapsed()).as_millis() as libc::c_int + 1,
            None => -1,
        };
        let ready = poll([s.bus.stream.as_raw_fd(), woken.as_raw_fd()], timeout)?;
        if ready[1] {
            let mut bytes = [0u8; 64];
            while matches!(woken.read(&mut bytes), Ok(n) if n > 0) {}
            s.answer(&results)?;
            since = Instant::now();
        }
        if ready[0] {
            let m = read_message(&mut s.bus.stream)?;
            s.handle(&m)?;
            since = Instant::now();
        }
    }
}

/// Waits until one of `fds` has something to read or ends (-1 is left out), or for `timeout` ms.
fn poll<const N: usize>(fds: [RawFd; N], timeout: libc::c_int) -> io::Result<[bool; N]> {
    let mut polled = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    if unsafe { libc::poll(polled.as_mut_ptr(), N as libc::nfds_t, timeout) } < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted { Ok([false; N]) } else { Err(e) };
    }
    Ok(polled.map(|p| p.revents != 0))
}

impl Service {
    fn handle(&mut self, m: &Message) -> io::Result<()> {
        match m.msg_type {
            MSG_METHOD_CALL => self.call(m),
            MSG_SIGNAL if m.sender.as_deref() == Some(BUS) => {
                let mut r = Reader::new(&m.body, m.le);
                match (m.member.as_deref(), r.string()) {
                    (Some("NameLost"), Some(BUS_NAME)) => self.leaving = true,
                    (Some("NameOwnerChanged"), Some(name)) => {
                        let _before = r.string();
                        if r.string() == Some("") {
                            return self.drop_requests(|w| w.sender.as_deref() == Some(name));
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
            // whoever asked may have gone before the bus was told to say so
            MSG_METHOD_RETURN if Reader::new(&m.body, m.le).u32() == Some(0) => self.drop_requests(|w| Some(w.asked) == m.reply_serial),
            _ => Ok(()),
        }
    }

    fn call(&mut self, m: &Message) -> io::Result<()> {
        let path = m.path.as_deref().unwrap_or_default();
        let member = m.member.as_deref().unwrap_or_default();
        let answer = match (m.interface.as_deref(), member) {
            (Some(INTERFACE) | None, "OpenFile" | "SaveFile" | "SaveFiles") if path == OBJECT_PATH => {
                // (read once for each request that names types: the desktop's list can change while this process runs)
                let mut types: Option<TypePatterns> = None;
                let read = read_request(member, &m.body, m.le, &mut |t| types.get_or_insert_with(TypePatterns::from_env).of(t));
                match read {
                    Some((handle, pick, reply)) => return self.start(m, handle, pick, reply),
                    None => Err(("InvalidArgs", format!("{member} takes (osssa{{sv}})"))),
                }
            }
            (Some(REQUEST_INTERFACE) | None, "Close") => match self.waiting.iter().position(|w| w.handle == path) {
                Some(i) => {
                    let w = self.waiting.remove(i);
                    self.bus.send_reply(w.serial, w.sender.as_deref(), Some("ua{sv}"), &write_reply(&Picked::Failed, &w.reply))?;
                    self.unwatch(w.sender.as_deref())?;
                    Ok(("", Vec::new()))
                }
                None => Err(("UnknownObject", format!("no request {path} is open"))),
            },
            (Some("org.freedesktop.DBus.Peer") | None, "Ping") => Ok(("", Vec::new())),
            // the portal asks for these when it starts; there are none
            (Some("org.freedesktop.DBus.Properties"), "GetAll") => {
                let mut w = Writer::new();
                w.array(8, |_| {});
                Ok(("a{sv}", w.into_bytes()))
            }
            (Some("org.freedesktop.DBus.Introspectable") | None, "Introspect") => {
                let mut w = Writer::new();
                w.string(&introspection(path, &self.waiting.iter().map(|w| w.handle.as_str()).collect::<Vec<_>>()));
                Ok(("s", w.into_bytes()))
            }
            _ => Err(("UnknownMethod", format!("unknown method {member}"))),
        };
        if m.flags & FLAG_NO_REPLY_EXPECTED != 0 {
            return Ok(());
        }
        let to = m.sender.as_deref();
        match answer {
            Ok((signature, body)) => self.bus.send_reply(m.serial, to, (!signature.is_empty()).then_some(signature), &body),
            Err((name, text)) => self.bus.send_error(m.serial, to, &format!("org.freedesktop.DBus.Error.{name}"), &text),
        }
    }

    fn start(&mut self, m: &Message, handle: String, pick: Pick, reply: Reply) -> io::Result<()> {
        let sender = m.sender.clone();
        // (no more files can be open in this process: this request fails, the service goes on)
        let Ok((ours, its)) = UnixStream::pair() else {
            return self.bus.send_reply(m.serial, sender.as_deref(), Some("ua{sv}"), &write_reply(&Picked::Failed, &reply));
        };
        // (their answers are not waited for: a window opens at once)
        let mut asked = 0;
        if let Some(name) = &sender {
            self.ask_bus("AddMatch", &gone_rule(name))?;
            asked = self.ask_bus("NameHasOwner", name)?;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.waiting.push(Waiting { id, handle, serial: m.serial, sender, reply, _closes: ours, asked });
        let (picker, done, wake) = (self.picker.clone(), self.done.clone(), self.wake.clone());
        let finish = move |picked| {
            let _ = done.send((id, picked));
            // (a full buffer is fine: the thread has bytes to wake up for)
            let _ = (&*wake).write(&[1]);
        };
        let failed = finish.clone();
        if std::thread::Builder::new().name("rf-pick".into()).spawn(move || finish(picker(&pick, &its))).is_err() {
            failed(Picked::Failed);
        }
        Ok(())
    }

    /// Takes back the requests of somebody who is gone: their windows close, and nobody gets an answer.
    fn drop_requests(&mut self, gone: impl Fn(&Waiting) -> bool) -> io::Result<()> {
        while let Some(i) = self.waiting.iter().position(&gone) {
            let w = self.waiting.remove(i);
            self.unwatch(w.sender.as_deref())?;
        }
        Ok(())
    }

    /// Sends the answers that have come. One whose request was taken back meanwhile goes nowhere.
    fn answer(&mut self, results: &Receiver<(u64, Picked)>) -> io::Result<()> {
        for (id, mut picked) in results.try_iter() {
            let Some(i) = self.waiting.iter().position(|w| w.id == id) else { continue };
            let w = self.waiting.remove(i);
            if let (Picked::Files { uris, .. }, Some(files)) = (&mut picked, &w.reply.files) {
                let folder = uris.first().and_then(|u| crate::recent::file_uri_path(u)).unwrap_or_default();
                *uris = addresses_in(&folder, files, |p| p.symlink_metadata().is_ok());
            }
            // (a place on a server that is not mounted has no path a program could open)
            if matches!(&picked, Picked::Files { uris, .. } if uris.iter().any(|u| crate::recent::file_uri_path(u).is_none())) {
                picked = Picked::Failed;
            }
            self.bus.send_reply(w.serial, w.sender.as_deref(), Some("ua{sv}"), &write_reply(&picked, &w.reply))?;
            self.unwatch(w.sender.as_deref())?;
        }
        Ok(())
    }

    /// One request of `sender` is over: the bus counts how often it was asked to say when somebody is gone.
    fn unwatch(&mut self, sender: Option<&str>) -> io::Result<()> {
        if let Some(name) = sender {
            self.ask_bus("RemoveMatch", &gone_rule(name))?;
        }
        Ok(())
    }

    fn ask_bus(&mut self, member: &str, text: &str) -> io::Result<u32> {
        let mut w = Writer::new();
        w.string(text);
        self.bus.send_call(BUS, "/org/freedesktop/DBus", BUS, member, Some("s"), &w.into_bytes())
    }
}

fn gone_rule(name: &str) -> String {
    format!("type='signal',sender='{BUS}',path='/org/freedesktop/DBus',interface='{BUS}',member='NameOwnerChanged',arg0='{name}'")
}

/// The description of the object at `path`, for `busctl introspect` and the like.
fn introspection(path: &str, requests: &[&str]) -> String {
    let method = |name: &str| {
        let arg = |kind: &str, name: &str, direction: &str| format!("<arg type=\"{kind}\" name=\"{name}\" direction=\"{direction}\"/>");
        let args = [("o", "handle"), ("s", "app_id"), ("s", "parent_window"), ("s", "title"), ("a{sv}", "options")].map(|(kind, name)| arg(kind, name, "in")).concat();
        format!("<method name=\"{name}\">{args}{}{}</method>", arg("u", "response", "out"), arg("a{sv}", "results", "out"))
    };
    let inside = if path == OBJECT_PATH {
        format!("<interface name=\"{INTERFACE}\">{}</interface>", ["OpenFile", "SaveFile", "SaveFiles"].map(method).concat())
    } else if requests.contains(&path) {
        format!("<interface name=\"{REQUEST_INTERFACE}\"><method name=\"Close\"/></interface>")
    } else {
        // the next step on the way to an object
        let above = if path == "/" { "/".to_string() } else { format!("{path}/") };
        let mut next: Vec<&str> = [OBJECT_PATH].iter().chain(requests).filter_map(|o| o.strip_prefix(&above)?.split('/').next()).collect();
        next.sort_unstable();
        next.dedup();
        next.iter().map(|n| format!("<node name=\"{n}\"/>")).collect()
    };
    format!("<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\" \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n<node>{inside}</node>\n")
}

// ---------------------------------------------------------------------------------------------------------------------
// The window's process
// ---------------------------------------------------------------------------------------------------------------------

/// The start of the name of the socket a picker answers on, in `$XDG_RUNTIME_DIR`.
const SOCKET_PREFIX: &str = "rustyfiles-pick-";

/// Whether `path` is such a socket, by its name and place: `--pick` opens nothing else.
pub fn is_pick_socket(path: &Path) -> bool {
    std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|dir| is_pick_socket_in(path, Path::new(&dir)))
}

fn is_pick_socket_in(path: &Path, dir: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    dir.is_absolute()
        && path.as_os_str() == dir.join(name).as_os_str()
        && name.strip_prefix(SOCKET_PREFIX).is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// How long a picker that hands its request to the running rustyfiles, and ends, has until that one calls.
const HANDED_OVER: Duration = Duration::from_secs(20);

/// The pickers that still run: one that stayed in the notification area is a child of this process.
static CHILDREN: AtomicUsize = AtomicUsize::new(0);

pub fn pickers_run() -> bool {
    CHILDREN.load(Ordering::Relaxed) > 0
}

/// Starts a picker with `start`, which gets the path of a socket for it, and returns the connection when it calls: from that process,
/// or from the rustyfiles that runs already and was handed the path. `None` when `closed` ended before.
pub fn connect(start: impl FnOnce(&Path) -> io::Result<Child>, closed: &UnixStream) -> io::Result<Option<UnixStream>> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_absolute()).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
    connect_in(&dir, start, closed, HANDED_OVER)
}

fn connect_in(dir: &Path, start: impl FnOnce(&Path) -> io::Result<Child>, closed: &UnixStream, handed_over: Duration) -> io::Result<Option<UnixStream>> {
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let mut id = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut id)?;
    let path = dir.join(format!("{SOCKET_PREFIX}{}-{:032x}", std::process::id(), u128::from_ne_bytes(id)));
    let listener = UnixListener::bind(&path)?;
    let path = Gone(path);
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path.0, std::fs::Permissions::from_mode(0o600))?;
    }
    let mut child = start(&path.0)?;
    let ended = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as RawFd;
    let mut ended = (ended >= 0).then(|| unsafe { OwnedFd::from_raw_fd(ended) });
    // somebody has to wait for it, or it stays behind as a zombie when it ends
    CHILDREN.fetch_add(1, Ordering::Relaxed);
    let reaped = std::thread::Builder::new().name("rf-pick-wait".into()).spawn(move || {
        let _ = child.wait();
        CHILDREN.fetch_sub(1, Ordering::Relaxed);
    });
    if let Err(e) = reaped {
        CHILDREN.fetch_sub(1, Ordering::Relaxed);
        return Err(e);
    }
    let mut until: Option<Instant> = None;
    loop {
        let timeout = until.map_or(-1, |t| t.saturating_duration_since(Instant::now()).as_millis() as libc::c_int + 1);
        let ready = poll([closed.as_raw_fd(), listener.as_raw_fd(), ended.as_ref().map_or(-1, |e| e.as_raw_fd())], timeout)?;
        if ready[0] {
            return Ok(None);
        }
        if ready[1] {
            return listener.accept().map(|(stream, _)| Some(stream));
        }
        if ready[2] {
            ended = None;
            until = Some(Instant::now() + handed_over);
        }
        if until.is_some_and(|t| t <= Instant::now()) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no window answered"));
        }
    }
}

/// Waits for the picker's answer: whether there is one to read, not that `closed` ended.
pub fn wait(picker: &UnixStream, closed: &UnixStream) -> bool {
    loop {
        match poll([closed.as_raw_fd(), picker.as_raw_fd()], -1) {
            Ok([true, _]) | Err(_) => return false,
            Ok([_, true]) => return true,
            Ok(_) => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// What the desktop is set up for
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// The desktop does not know that rustyfiles can do this: the `.portal` file is not there.
    NotInstalled,
    /// It knows, and no `portals.conf` names rustyfiles.
    NotChosen,
    Chosen,
}

/// How the desktop portal is set up. Reads the disk.
pub fn setup() -> Setup {
    let dirs = crate::openwith::Dirs::from_env();
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    setup_in(&dirs.config, &dirs.data, &desktops)
}

/// The `portals.conf` to add [`PREFERRED_LINE`] to: the user's own one that is read, else the general one, to be made.
pub fn conf_to_edit() -> PathBuf {
    let dir = crate::openwith::Dirs::from_env().config.into_iter().next().unwrap_or_default().join("xdg-desktop-portal");
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    conf_names(&desktops).map(|n| dir.join(n)).find(|f| f.is_file()).unwrap_or_else(|| dir.join("portals.conf"))
}

/// The names a `portals.conf` can have, in the order they are looked for: those of the desktop before the general one (man
/// portals.conf).
fn conf_names(desktops: &str) -> impl Iterator<Item = String> {
    desktops.split(':').filter(|d| !d.is_empty()).map(|d| format!("{}-portals.conf", d.to_lowercase())).chain(["portals.conf".to_string()])
}

fn setup_in(config: &[PathBuf], data: &[PathBuf], desktops: &str) -> Setup {
    if !data.iter().any(|d| d.join("xdg-desktop-portal/portals").join(format!("{PORTAL_NAME}.portal")).is_file()) {
        return Setup::NotInstalled;
    }
    // the first file that is there decides
    let text = config.iter().chain(data).flat_map(|d| conf_names(desktops).map(move |n| d.join("xdg-desktop-portal").join(n))).find_map(|f| std::fs::read_to_string(f).ok());
    if text.is_some_and(|t| names_rustyfiles(&t)) { Setup::Chosen } else { Setup::NotChosen }
}

/// Whether a `portals.conf` gives the file chooser to rustyfiles: its own line first, else the one for everything.
fn names_rustyfiles(text: &str) -> bool {
    let mut section = "";
    let (mut own, mut default) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
        } else if section == "[preferred]"
            && let Some((key, value)) = line.split_once('=')
        {
            match key.trim() {
                INTERFACE => own = Some(value),
                "default" => default = Some(value),
                _ => {}
            }
        }
    }
    own.or(default).is_some_and(|v| v.split(';').map(str::trim).find(|n| !n.is_empty()) == Some(PORTAL_NAME))
}

// ---------------------------------------------------------------------------------------------------------------------
// Turning it on and off (Settings' switch)
// ---------------------------------------------------------------------------------------------------------------------
//
// WHY the program does this itself: it used to be three files to edit by hand (docs/linux-open-save.md), which is a thing nobody
// does for a file manager they are trying out. Everything written is in the user's own folders, nothing needs a password, and
// turning it off puts `portals.conf` back as it was.

/// Marks the line that gave the file chooser to another program before ours, so that turning it off puts it back.
const WAS: &str = "# rustyfiles, before: ";

/// Whether a line of `[preferred]` is the file chooser's.
fn is_choosers(line: &str) -> bool {
    line.split_once('=').is_some_and(|(key, _)| key.trim() == INTERFACE)
}

/// `text` (a `portals.conf`) with the file chooser given to rustyfiles: its line under `[preferred]`, in the place of one that
/// gave it to another program (kept as a comment, see [`WAS`]). The section is made when there is none.
fn with_our_line(text: &str) -> String {
    let (mut out, mut section, mut done) = (Vec::new(), String::new(), false);
    for line in text.lines() {
        let plain = line.trim();
        if plain.starts_with('[') {
            section = plain.to_string();
            out.push(line.to_string());
            if section == "[preferred]" && !done {
                out.push(PREFERRED_LINE.to_string());
                done = true;
            }
        } else if section == "[preferred]" && is_choosers(plain) {
            // (ours stands under the heading already; a line of ours that was there is not kept twice)
            if plain != PREFERRED_LINE {
                out.push(format!("{WAS}{plain}"));
            }
        } else {
            out.push(line.to_string());
        }
    }
    if !done {
        if out.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push(String::new());
        }
        out.extend(["[preferred]".to_string(), PREFERRED_LINE.to_string()]);
    }
    out.join("\n") + "\n"
}

/// [`with_our_line`] taken back: our line goes, and the line that was there before it comes back.
fn without_our_line(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        match line.trim() {
            PREFERRED_LINE => {}
            plain => out.push(plain.strip_prefix(WAS).map_or_else(|| line.to_string(), str::to_string)),
        }
    }
    out.join("\n") + "\n"
}

/// The first `portals.conf` of the desktop itself (`/etc/xdg`, `/usr/share`): one of the user's is read instead of it, not added to
/// it, so a new one starts with its lines or the portal's other windows would change too.
fn desktops_own_conf(config: &[PathBuf], data: &[PathBuf], desktops: &str) -> Option<String> {
    config.iter().skip(1).chain(data.iter().skip(1)).flat_map(|d| conf_names(desktops).map(move |n| d.join("xdg-desktop-portal").join(n))).find_map(|f| std::fs::read_to_string(f).ok())
}

fn write_whole(file: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // (beside the file and then renamed: a `portals.conf` cut short would leave the desktop without its windows)
    let part = file.with_extension("rustyfiles-part");
    std::fs::write(&part, text)?;
    std::fs::rename(&part, file)
}

/// The Exec line's program, in quotes when its path has a space (the bus splits the line as a shell would).
fn exec_line(program: &Path) -> String {
    let p = program.display().to_string();
    if p.contains(' ') { format!("\"{p}\" {ARG}") } else { format!("{p} {ARG}") }
}

fn turn_on_in(config: &[PathBuf], data: &[PathBuf], desktops: &str, program: &Path) -> io::Result<()> {
    let (Some(config_home), Some(data_home)) = (config.first(), data.first()) else {
        return Err(io::Error::other("no home folder"));
    };
    // A package has put the two files where the desktop finds them. Without one (an AppImage, a build of one's own) they go into the
    // user's own folders, which xdg-desktop-portal reads from 1.22.1 on.
    let portal = format!("xdg-desktop-portal/portals/{PORTAL_NAME}.portal");
    if !data.iter().any(|d| d.join(&portal).is_file()) {
        write_whole(&data_home.join(&portal), include_str!("../../../packaging/linux/rustyfiles.portal"))?;
        write_whole(&data_home.join(format!("dbus-1/services/{BUS_NAME}.service")), &format!("[D-BUS Service]\nName={BUS_NAME}\nExec={}\n", exec_line(program)))?;
    }
    let dir = config_home.join("xdg-desktop-portal");
    let conf = conf_names(desktops).map(|n| dir.join(n)).find(|f| f.is_file());
    let text = match &conf {
        Some(file) => std::fs::read_to_string(file)?,
        None => desktops_own_conf(config, data, desktops).unwrap_or_default(),
    };
    write_whole(&conf.unwrap_or_else(|| dir.join("portals.conf")), &with_our_line(&text))
}

fn turn_off_in(config: &[PathBuf], desktops: &str) -> io::Result<()> {
    let Some(dir) = config.first().map(|c| c.join("xdg-desktop-portal")) else { return Ok(()) };
    for file in conf_names(desktops).map(|n| dir.join(n)).filter(|f| f.is_file()) {
        let text = std::fs::read_to_string(&file)?;
        if text.lines().any(|l| l.trim() == PREFERRED_LINE) {
            write_whole(&file, &without_our_line(&text))?;
        }
    }
    Ok(())
}

/// Makes rustyfiles the Open and Save window of other programs for this user, or takes that back. The desktop portal reads its
/// settings when it starts: it holds from the next sign-in on. Reads and writes the disk.
pub fn turn(on: bool) -> io::Result<()> {
    let dirs = crate::openwith::Dirs::from_env();
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if !on {
        return turn_off_in(&dirs.config, &desktops);
    }
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let program = crate::elevate::program(std::env::current_exe()?, var("APPIMAGE"), var("APPDIR"));
    turn_on_in(&dirs.config, &dirs.data, &desktops, &program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::{HeaderField, MSG_ERROR, encode_message};
    use std::sync::Mutex;

    fn rules(list: &[(u32, &str)]) -> Vec<(u32, String)> {
        list.iter().map(|(k, t)| (*k, t.to_string())).collect()
    }

    fn filter(name: &str, list: &[(u32, &str)]) -> WireFilter {
        (name.into(), rules(list))
    }

    /// The arguments of a method, with the options `options` writes.
    fn arguments(handle: &str, title: &str, options: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut w = Writer::new();
        w.string(handle);
        w.string("org.example.App");
        w.string("wayland:abc");
        w.string(title);
        w.array(8, options);
        w.into_bytes()
    }

    fn option(w: &mut Writer, key: &str, kind: &str, value: impl FnOnce(&mut Writer)) {
        w.pad(8);
        w.string(key);
        w.variant(kind, value);
    }

    fn read(member: &str, body: &[u8]) -> Option<(String, Pick, Reply)> {
        read_request(member, body, true, &mut |t| match t {
            "image/png" => vec!["*.png".into()],
            _ => Vec::new(),
        })
    }

    #[test]
    fn every_option_of_an_open_request_is_read() {
        let (images, all) = (filter("Images", &[(1, "image/png"), (0, "*.[jJ][pP][gG]"), (0, "*.JPG")]), filter("All files", &[(0, "*")]));
        let body = arguments("/r/1", "Choose a picture", |w| {
            option(w, "a new option", "a{s(iv)}", |w| {
                w.array(8, |w| {
                    w.pad(8);
                    w.string("x");
                    w.pad(8);
                    w.i32(1);
                    w.variant("s", |w| w.string("y"));
                })
            });
            option(w, "accept_label", "s", |w| w.string("_Attach"));
            option(w, "modal", "b", |w| w.bool(true));
            option(w, "multiple", "b", |w| w.bool(true));
            option(w, "directory", "b", |w| w.bool(false));
            option(w, "filters", "a(sa(us))", |w| w.array(8, |w| [&images, &all].iter().for_each(|f| write_filter(w, f))));
            option(w, "current_filter", "(sa(us))", |w| write_filter(w, &all));
            option(w, "choices", "a(ssa(ss)s)", |w| {
                w.array(8, |w| {
                    for (id, options, set) in [("encoding", &["utf8", "latin1"][..], "latin1"), ("lines", &["unix", "dos"][..], ""), ("preview", &[][..], "")] {
                        w.pad(8);
                        w.string(id);
                        w.string("Label");
                        w.array(8, |w| {
                            for o in options {
                                w.pad(8);
                                w.string(o);
                                w.string("Its label");
                            }
                        });
                        w.string(set);
                    }
                })
            });
            option(w, "current_folder", "ay", |w| w.bytes(b"/home/me/Resimler \xff\0"));
        });
        let (handle, pick, reply) = read("OpenFile", &body).unwrap();
        assert_eq!(handle, "/r/1");
        let folder = PathBuf::from(std::ffi::OsString::from_vec(b"/home/me/Resimler \xff".to_vec()));
        assert_eq!(
            pick,
            Pick {
                mode: Mode::Open,
                multi: true,
                title: "Choose a picture".into(),
                ok_label: "Attach".into(),
                folder: Some(folder),
                file_name: String::new(),
                filters: vec![Filter { name: "Images".into(), spec: "*.png;*.jpg".into() }, Filter { name: "All files".into(), spec: "*".into() }],
                filter: 1,
                app: "org.example.App".into(),
            }
        );
        let set = |id: &str, to: &str| (id.to_string(), to.to_string());
        assert_eq!(reply.choices, [set("encoding", "latin1"), set("lines", "unix"), set("preview", "false")]);
        assert_eq!((reply.filters, reply.files, reply.writable), (vec![images, all], None, true));
        // cut short anywhere it is refused, never a panic
        for len in 0..body.len() {
            assert!(read("OpenFile", &body[..len]).is_none(), "{len} bytes");
        }
    }

    #[test]
    fn a_save_request_starts_with_the_name_and_folder_it_gives() {
        let save = |options: &dyn Fn(&mut Writer)| read("SaveFile", &arguments("/r/1", "Save", |w| options(w))).unwrap().1;
        let named = save(&|w| {
            option(w, "current_name", "s", |w| w.string("rapor.pdf"));
            option(w, "current_folder", "ay", |w| w.bytes(b"/data\0"));
            option(w, "multiple", "b", |w| w.bool(true));
        });
        assert_eq!((named.mode, named.multi, &*named.file_name, named.folder), (Mode::Save, false, "rapor.pdf", Some("/data".into())));
        let file = save(&|w| option(w, "current_file", "ay", |w| w.bytes(b"/data/eski ad.txt\0")));
        assert_eq!((&*file.file_name, file.folder), ("eski ad.txt", Some("/data".into())));
        let none = save(&|w| {
            option(w, "current_folder", "ay", |w| w.bytes(b"\0"));
            // (of another type than the portal's)
            option(w, "current_name", "u", |w| w.u32(7));
        });
        assert_eq!((none.folder, &*none.file_name), (None, ""));
        // a filter given alone, without a list
        let alone = save(&|w| option(w, "current_filter", "(sa(us))", |w| write_filter(w, &filter("PNG", &[(1, "image/png")]))));
        assert_eq!((alone.filters, alone.filter), (vec![Filter { name: "PNG".into(), spec: "*.png".into() }], 0));
    }

    #[test]
    fn a_folder_is_picked_for_a_directory_and_for_several_files_to_save() {
        let (_, folder, _) = read("OpenFile", &arguments("/r/1", "", |w| option(w, "directory", "b", |w| w.bool(true)))).unwrap();
        assert_eq!(folder.mode, Mode::Folder);
        let files = arguments("/r/1", "", |w| option(w, "files", "aay", |w| w.array(4, |w| [&b"a.txt\0"[..], b"b c.txt\0"].iter().for_each(|f| w.bytes(f)))));
        let (_, pick, reply) = read("SaveFiles", &files).unwrap();
        assert_eq!((pick.mode, reply.files, reply.writable), (Mode::Folder, Some(vec!["a.txt".into(), "b c.txt".into()]), false));
    }

    #[test]
    fn files_saved_together_get_free_names_and_stay_in_the_folder() {
        let taken = |p: &Path| p == Path::new("/d/a.txt") || p == Path::new("/d/a (1).txt");
        let files = ["a.txt", "b", "b", "../../etc/passwd", ".."].map(PathBuf::from);
        assert_eq!(addresses_in(Path::new("/d"), &files, taken), ["file:///d/a%20%282%29.txt", "file:///d/b", "file:///d/b%20%281%29", "file:///d/passwd"]);
    }

    #[test]
    fn patterns_with_sets_of_letters_become_ones_the_picker_knows() {
        for (glob, plain) in [
            ("*.[zZ][iI][pP]", "*.zip"),
            ("*.txt", "*.txt"),
            ("photo[0-9].png", "photo?.png"),
            ("[!a]*", "?*"),
            ("[]]x", "]x"),
            ("a[b", "a[b"),
            ("*.[Şş]", "*.ş"),
            ("a;b", "a?b"),
        ] {
            assert_eq!(plain_pattern(glob), plain, "{glob}");
        }
        assert_eq!(spec_of(&rules(&[(1, "application/x-unheard-of")]), &mut |_| Vec::new()), "*", "nothing to go by: everything shows");
        assert_eq!(spec_of(&rules(&[(1, "x/y"), (0, "*.a")]), &mut |_| Vec::new()), "*.a");
        assert_eq!((without_mnemonic("_Save __now_"), without_mnemonic("Aç")), ("Save _now".into(), "Aç".into()));
    }

    #[test]
    fn a_name_with_any_bytes_comes_back_from_its_address() {
        for name in [&b"a b#c?d%.txt"[..], "Ağaç 日本.txt".as_bytes(), b"not \xff utf8", b"new\nline", b"100%25", b"it's \"quoted\""] {
            let path = Path::new("/d").join(std::ffi::OsString::from_vec(name.to_vec()));
            let uri = crate::fileactions::file_uri(&path);
            assert!(uri.bytes().all(|b| b.is_ascii_graphic()), "{uri}");
            assert_eq!(crate::recent::file_uri_path(&uri), Some(path));
        }
    }

    #[test]
    fn the_name_of_a_pick_socket_is_checked_before_it_is_opened() {
        let is = |p: &str| is_pick_socket_in(Path::new(p), Path::new("/run/user/1000"));
        assert!(is("/run/user/1000/rustyfiles-pick-12-0af3"));
        for other in ["/run/user/1000/bus", "/run/user/1000/rustyfiles-pick-", "/tmp/rustyfiles-pick-1", "rustyfiles-pick-1", "/run/user/1000/../rustyfiles-pick-1", "/run/user/1000/rustyfiles-pick-a.b", ""] {
            assert!(!is(other), "{other}");
        }
    }

    // -----------------------------------------------------------------------------------------------------------------
    // The service, with a bus and a picker of the test's own
    // -----------------------------------------------------------------------------------------------------------------

    #[derive(Debug, PartialEq)]
    struct Answer {
        response: u32,
        uris: Vec<String>,
        choices: Vec<(String, String)>,
        filter: Option<WireFilter>,
        writable: bool,
    }

    fn read_answer(m: &Message) -> Answer {
        assert_eq!((m.msg_type, m.signature.as_deref()), (MSG_METHOD_RETURN, Some("ua{sv}")));
        let mut r = Reader::new(&m.body, m.le);
        let mut a = Answer { response: r.u32().unwrap(), uris: Vec::new(), choices: Vec::new(), filter: None, writable: false };
        r.array(8, |r| {
            r.pad(8)?;
            match (r.string()?, r.signature()?) {
                ("uris", "as") => a.uris = r.string_array()?,
                ("choices", "a(ss)") => {
                    a.choices = r.array(8, |r| {
                        r.pad(8)?;
                        Some((read_text(r)?, read_text(r)?))
                    })?
                }
                ("current_filter", "(sa(us))") => a.filter = read_filter(r),
                ("writable", "b") => a.writable = r.u32()? == 1,
                other => panic!("{other:?}"),
            }
            Some(())
        })
        .unwrap();
        assert_eq!(r.u8(), None, "nothing after it");
        a
    }

    struct Bus {
        stream: UnixStream,
        serial: u32,
        /// What the service asked the bus itself for, in order.
        asked: Vec<(String, String)>,
        service: Option<std::thread::JoinHandle<io::Result<()>>>,
    }

    impl Bus {
        fn start(picker: Picker, idle: Option<Duration>) -> Bus {
            let (client, mut stream) = UnixStream::pair().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let service = std::thread::spawn(move || serve_on(SessionBus::handshake(client)?, picker, idle, || false));
            let mut line = |ends: usize| {
                let (mut seen, mut byte) = (0, [0u8]);
                while seen < ends {
                    stream.read_exact(&mut byte).unwrap();
                    seen += usize::from(byte[0] == b'\n');
                }
            };
            line(1);
            (&stream).write_all(b"OK 0123\r\n").unwrap();
            let mut bus = Bus { stream, serial: 100, asked: Vec::new(), service: Some(service) };
            let mut begin = [0u8; 7];
            bus.stream.read_exact(&mut begin).unwrap();
            let hello = read_message(&mut bus.stream).unwrap();
            let mut w = Writer::new();
            w.string(":1.80");
            bus.send(MSG_METHOD_RETURN, &[HeaderField::ReplySerial(hello.serial), HeaderField::Signature("s")], &w.into_bytes());
            bus
        }

        fn send(&mut self, kind: u8, fields: &[HeaderField<'_>], body: &[u8]) -> u32 {
            self.serial += 1;
            self.stream.write_all(&encode_message(kind, 0, self.serial, fields, body)).unwrap();
            self.serial
        }

        fn call(&mut self, sender: &str, path: &str, interface: &str, member: &str, body: &[u8]) -> u32 {
            self.send(MSG_METHOD_CALL, &[HeaderField::Path(path), HeaderField::Interface(interface), HeaderField::Member(member), HeaderField::Sender(sender), HeaderField::Signature("osssa{sv}")], body)
        }

        fn open(&mut self, sender: &str, handle: &str, title: &str) -> u32 {
            self.call(sender, OBJECT_PATH, INTERFACE, "OpenFile", &arguments(handle, title, |_| {}))
        }

        /// The next message that is not for the bus itself.
        fn next(&mut self) -> Message {
            loop {
                let m = read_message(&mut self.stream).unwrap();
                if m.msg_type != MSG_METHOD_CALL {
                    return m;
                }
                let text = Reader::new(&m.body, m.le).string().unwrap_or_default().to_string();
                let member = m.member.unwrap();
                if member == "ReleaseName" {
                    self.send(MSG_METHOD_RETURN, &[HeaderField::ReplySerial(m.serial)], &[]);
                }
                self.asked.push((member, text));
            }
        }

        fn gone(&mut self, name: &str) {
            let mut w = Writer::new();
            [name, name, ""].iter().for_each(|s| w.string(s));
            self.send(MSG_SIGNAL, &[HeaderField::Sender(BUS), HeaderField::Member("NameOwnerChanged"), HeaderField::Signature("sss")], &w.into_bytes());
        }
    }

    /// A picker that answers a request by its title: a path is picked at once, "wait" picks nothing until the request is taken back.
    fn fake() -> (Picker, Arc<Mutex<Vec<String>>>) {
        let closed = Arc::new(Mutex::new(Vec::new()));
        let log = closed.clone();
        let picker: Picker = Arc::new(move |pick, mut closes| match pick.title.as_str() {
            "cancel" => Picked::Cancelled,
            "fail" => Picked::Failed,
            path if path.starts_with('/') => Picked::Files { uris: vec![crate::fileactions::file_uri(Path::new(path))], filter: pick.filter },
            other => {
                assert_eq!(closes.read(&mut [0u8]).unwrap(), 0);
                log.lock().unwrap().push(other.to_string());
                Picked::Cancelled
            }
        });
        (picker, closed)
    }

    fn until(what: impl Fn() -> bool) {
        for _ in 0..500 {
            if what() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("it did not happen within 5 s");
    }

    #[test]
    fn a_pick_a_cancel_and_a_failure_are_answered() {
        let mut bus = Bus::start(fake().0, None);
        let png = filter("PNG", &[(0, "*.png")]);
        let body = arguments("/r/1", "/d/a b.png", |w| {
            option(w, "filters", "a(sa(us))", |w| w.array(8, |w| write_filter(w, &png)));
            option(w, "choices", "a(ssa(ss)s)", |w| {
                w.array(8, |w| {
                    w.pad(8);
                    w.string("ro");
                    w.string("Read only");
                    w.array(8, |_| {});
                    w.string("true");
                })
            });
        });
        let call = bus.call(":1.7", OBJECT_PATH, INTERFACE, "OpenFile", &body);
        let m = bus.next();
        assert_eq!(m.reply_serial, Some(call));
        assert_eq!(read_answer(&m), Answer { response: 0, uris: vec!["file:///d/a%20b.png".into()], choices: vec![("ro".into(), "true".into())], filter: Some(png), writable: true });
        for (title, response) in [("cancel", 1), ("fail", 2)] {
            let call = bus.open(":1.7", "/r/2", title);
            let m = bus.next();
            assert_eq!((m.reply_serial, read_answer(&m)), (Some(call), Answer { response, uris: vec![], choices: vec![], filter: None, writable: false }));
        }
        let files = arguments("/r/3", "/d", |w| option(w, "files", "aay", |w| w.array(4, |w| w.bytes(b"x.txt\0"))));
        bus.call(":1.7", OBJECT_PATH, INTERFACE, "SaveFiles", &files);
        assert_eq!(read_answer(&bus.next()).uris, ["file:///d/x.txt"]);
        // one that cannot be read, and one this version does not have, are errors, and the service goes on
        bus.call(":1.7", OBJECT_PATH, INTERFACE, "OpenFile", &[1, 2, 3]);
        assert_eq!(bus.next().msg_type, MSG_ERROR);
        bus.call(":1.7", OBJECT_PATH, INTERFACE, "OpenSesame", &[]);
        assert_eq!(bus.next().msg_type, MSG_ERROR);
        // each request that ended took its watch on the sender with it
        let count = |member: &str| bus.asked.iter().filter(|(m, _)| m == member).count();
        assert_eq!((count("AddMatch"), count("RemoveMatch"), count("NameHasOwner")), (4, 4, 4));
        assert_eq!(bus.asked[0].1, gone_rule(":1.7"));
    }

    #[test]
    fn requests_open_at_once_get_their_own_answers() {
        let (picker, closed) = fake();
        let mut bus = Bus::start(picker, None);
        let first = bus.open(":1.7", "/r/first", "first");
        let second = bus.open(":1.8", "/r/second", "second");
        // a third one is answered while the two are open
        let third = bus.open(":1.7", "/r/third", "/d/third");
        let m = bus.next();
        assert_eq!((m.reply_serial, read_answer(&m).uris), (Some(third), vec!["file:///d/third".to_string()]));
        assert!(closed.lock().unwrap().is_empty());
        // the portal takes the second one back
        let close = bus.call(":1.8", "/r/second", REQUEST_INTERFACE, "Close", &[]);
        let m = bus.next();
        assert_eq!((m.reply_serial, read_answer(&m).response), (Some(second), 2));
        assert_eq!(bus.next().reply_serial, Some(close));
        until(|| *closed.lock().unwrap() == ["second"]);
        // it is no object any more
        bus.call(":1.8", "/r/second", REQUEST_INTERFACE, "Close", &[]);
        assert_eq!(bus.next().msg_type, MSG_ERROR);
        bus.call(":1.7", "/r/first", REQUEST_INTERFACE, "Close", &[]);
        let m = bus.next();
        assert_eq!((m.reply_serial, read_answer(&m).response), (Some(first), 2));
        until(|| closed.lock().unwrap().len() == 2);
    }

    #[test]
    fn the_window_closes_when_whoever_asked_is_gone() {
        let (picker, closed) = fake();
        let mut bus = Bus::start(picker, None);
        bus.open(":1.7", "/r/1", "one");
        bus.open(":1.8", "/r/2", "other");
        bus.open(":1.7", "/r/3", "two");
        bus.gone(":1.7");
        until(|| closed.lock().unwrap().len() == 2);
        let mut names = closed.lock().unwrap().clone();
        names.sort();
        assert_eq!(names, ["one", "two"]);
        // gone before the bus was asked to say so: its answer about the sender says it
        let ping = bus.call(":1.9", OBJECT_PATH, "org.freedesktop.DBus.Peer", "Ping", &[]);
        assert_eq!(bus.next().reply_serial, Some(ping), "nobody was answered");
        let asked = loop {
            bus.open(":1.9", "/r/4", "late");
            let m = std::iter::repeat_with(|| read_message(&mut bus.stream).unwrap()).find(|m| m.member.as_deref() == Some("NameHasOwner")).unwrap();
            break m.serial;
        };
        bus.send(MSG_METHOD_RETURN, &[HeaderField::ReplySerial(asked), HeaderField::Signature("b")], &[0; 4]);
        until(|| closed.lock().unwrap().iter().any(|c| c == "late"));
        assert!(!closed.lock().unwrap().iter().any(|c| c == "other"));
        // the bus ends: the last window closes, and the service with it
        let service = bus.service.take().unwrap();
        drop(bus);
        assert!(service.join().unwrap().is_err());
        until(|| closed.lock().unwrap().iter().any(|c| c == "other"));
    }

    #[test]
    fn a_service_the_bus_started_ends_when_nobody_asks_and_gives_its_name_back_first() {
        let (picker, _) = fake();
        let mut bus = Bus::start(picker, Some(Duration::from_millis(80)));
        bus.open(":1.7", "/r/1", "wait");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!bus.service.as_ref().unwrap().is_finished(), "not while a window is open");
        bus.call(":1.7", "/r/1", REQUEST_INTERFACE, "Close", &[]);
        assert_eq!(read_answer(&bus.next()).response, 2);
        bus.next();
        // (reads what the service asks the bus for until it ends)
        while let Ok(m) = read_message(&mut bus.stream) {
            if m.member.as_deref() == Some("ReleaseName") {
                assert_eq!(Reader::new(&m.body, true).string(), Some(BUS_NAME));
                // a request that was on its way is still answered
                let last = bus.open(":1.7", "/r/2", "/d/last");
                bus.send(MSG_METHOD_RETURN, &[HeaderField::ReplySerial(m.serial)], &[]);
                let m = bus.next();
                assert_eq!((m.reply_serial, read_answer(&m).response), (Some(last), 0));
            }
        }
        assert!(bus.service.take().unwrap().join().unwrap().is_ok());
    }

    #[test]
    fn the_objects_are_described_while_they_are_there() {
        let requests = ["/org/freedesktop/portal/desktop/request/1_7/t", "/r/1"];
        assert!(introspection("/", &requests).contains("<node name=\"org\"/><node name=\"r\"/>"));
        assert!(introspection("/org/freedesktop/portal", &requests).contains("<node name=\"desktop\"/>"));
        assert!(introspection(OBJECT_PATH, &requests).contains("<method name=\"SaveFiles\">"));
        assert!(introspection("/r/1", &requests).contains("<method name=\"Close\"/>"));
        assert!(!introspection("/r/2", &requests).contains("interface name"));
    }

    fn test_dir(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rf-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_socket_waits_for_a_picker_and_is_gone_afterwards() {
        let dir = test_dir("pick-socket");
        let process = |script: &str| std::process::Command::new("sh").args(["-c", script]).spawn();
        let (ours, its) = UnixStream::pair().unwrap();
        // the process ends at once, and the running rustyfiles calls instead of it
        let mut calls = None;
        let connected = connect_in(
            &dir,
            |path| {
                assert!(is_pick_socket_in(path, &dir));
                let path = path.to_path_buf();
                calls = Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    UnixStream::connect(path).unwrap().write_all(b"x").unwrap();
                }));
                process("exit 0")
            },
            &its,
            Duration::from_secs(10),
        );
        let stream = connected.unwrap().unwrap();
        assert!(wait(&stream, &its));
        calls.unwrap().join().unwrap();
        // nobody calls
        let nobody = connect_in(&dir, |_| process("exit 0"), &its, Duration::from_millis(50));
        assert_eq!(nobody.unwrap_err().kind(), io::ErrorKind::TimedOut);
        // the request is taken back while the picker starts, and while it is open
        let (open, _picker) = UnixStream::pair().unwrap();
        drop(ours);
        assert!(connect_in(&dir, |_| process("sleep 0.2"), &its, Duration::from_secs(10)).unwrap().is_none());
        assert!(!wait(&open, &its));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        until(|| !pickers_run());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_first_portals_conf_decides_who_shows_the_window() {
        assert!(names_rustyfiles("[preferred]\ndefault=gtk\norg.freedesktop.impl.portal.FileChooser = rustyfiles;gtk;\n"));
        assert!(names_rustyfiles("[preferred]\ndefault=rustyfiles\n"));
        assert!(!names_rustyfiles("[preferred]\ndefault=rustyfiles\norg.freedesktop.impl.portal.FileChooser=gtk;rustyfiles\n"));
        assert!(!names_rustyfiles("[other]\ndefault=rustyfiles\n") && !names_rustyfiles("[preferred]\n#default=rustyfiles\n"));

        let dir = test_dir("portal-setup");
        let (config, data) = ([dir.join("config")], [dir.join("data")]);
        for d in [config[0].join("xdg-desktop-portal"), data[0].join("xdg-desktop-portal/portals")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let now = |desktops: &str| setup_in(&config, &data, desktops);
        let general = config[0].join("xdg-desktop-portal/portals.conf");
        std::fs::write(&general, format!("[preferred]\n{PREFERRED_LINE}\n")).unwrap();
        assert_eq!(now("KDE"), Setup::NotInstalled);
        std::fs::write(data[0].join("xdg-desktop-portal/portals/rustyfiles.portal"), "[portal]\n").unwrap();
        assert_eq!(now("KDE"), Setup::Chosen);
        std::fs::write(config[0].join("xdg-desktop-portal/kde-portals.conf"), "[preferred]\ndefault=kde\n").unwrap();
        assert_eq!((now("KDE"), now("GNOME")), (Setup::NotChosen, Setup::Chosen));
        std::fs::remove_file(&general).unwrap();
        assert_eq!(now(""), Setup::NotChosen);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn our_line_goes_under_preferred_and_comes_out_again_leaving_the_file_as_it_was() {
        // no file, or one without the section
        assert_eq!(with_our_line(""), format!("[preferred]\n{PREFERRED_LINE}\n"));
        let other = "[other]\nkey=1\n";
        assert_eq!(with_our_line(other), format!("[other]\nkey=1\n\n[preferred]\n{PREFERRED_LINE}\n"));
        // niri's and GNOME's own: the other windows keep their programs
        let niri = "[preferred]\ndefault=gnome;gtk;\norg.freedesktop.impl.portal.Access=gtk;\n";
        let on = with_our_line(niri);
        assert_eq!(on, format!("[preferred]\n{PREFERRED_LINE}\ndefault=gnome;gtk;\norg.freedesktop.impl.portal.Access=gtk;\n"));
        assert!(names_rustyfiles(&on));
        assert_eq!(without_our_line(&on), niri);
        // a file chooser that was named gets its line back
        let kde = "# mine\n[preferred]\ndefault=kde\norg.freedesktop.impl.portal.FileChooser = gtk\n";
        let on = with_our_line(kde);
        assert!(names_rustyfiles(&on) && on.contains("# rustyfiles, before: org.freedesktop.impl.portal.FileChooser = gtk\n"), "{on}");
        assert_eq!(without_our_line(&on), kde);
        // twice is once
        assert_eq!(with_our_line(&on), on);
        assert_eq!(with_our_line(&format!("[preferred]\n{PREFERRED_LINE}\n")), format!("[preferred]\n{PREFERRED_LINE}\n"));
    }

    #[test]
    fn the_switch_writes_what_was_done_by_hand_and_takes_only_its_line_back() {
        let dir = test_dir("portal-switch");
        let (home_config, etc, home_data, usr) = (dir.join("home/.config"), dir.join("etc/xdg"), dir.join("home/.local/share"), dir.join("usr/share"));
        let (config, data) = ([home_config.clone(), etc], [home_data.clone(), usr.clone()]);
        // a build of one's own on a desktop that has a portals.conf of its own
        std::fs::create_dir_all(usr.join("xdg-desktop-portal")).unwrap();
        std::fs::write(usr.join("xdg-desktop-portal/niri-portals.conf"), "[preferred]\ndefault=gnome;gtk;\n").unwrap();
        assert_eq!(setup_in(&config, &data, "niri"), Setup::NotInstalled);
        turn_on_in(&config, &data, "niri", Path::new("/home/me/My Apps/rustyfiles.AppImage")).unwrap();
        assert_eq!(setup_in(&config, &data, "niri"), Setup::Chosen);
        let service = std::fs::read_to_string(home_data.join(format!("dbus-1/services/{BUS_NAME}.service"))).unwrap();
        assert_eq!(service, format!("[D-BUS Service]\nName={BUS_NAME}\nExec=\"/home/me/My Apps/rustyfiles.AppImage\" --portal\n"));
        let conf = home_config.join("xdg-desktop-portal/portals.conf");
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), format!("[preferred]\n{PREFERRED_LINE}\ndefault=gnome;gtk;\n"), "the desktop's own lines come along");
        // off: the line goes, the rest stays, and nothing else in the folder was touched
        turn_off_in(&config, "niri").unwrap();
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), "[preferred]\ndefault=gnome;gtk;\n");
        assert_eq!(setup_in(&config, &data, "niri"), Setup::NotChosen);
        assert_eq!(std::fs::read_dir(conf.parent().unwrap()).unwrap().count(), 1);
        // the user's own file for this desktop is the one that is read, so it is the one that is changed
        let own = home_config.join("xdg-desktop-portal/niri-portals.conf");
        std::fs::write(&own, "[preferred]\ndefault=wlr\norg.freedesktop.impl.portal.FileChooser=gtk\n").unwrap();
        turn_on_in(&config, &data, "niri", Path::new("/usr/bin/rustyfiles")).unwrap();
        assert_eq!(setup_in(&config, &data, "niri"), Setup::Chosen);
        turn_off_in(&config, "niri").unwrap();
        assert_eq!(std::fs::read_to_string(&own).unwrap(), "[preferred]\ndefault=wlr\norg.freedesktop.impl.portal.FileChooser=gtk\n");
        // a package's files are left alone: nothing is written beside them
        let packaged = test_dir("portal-switch-pkg");
        let (config, data) = ([packaged.join("config")], [packaged.join("data"), packaged.join("usr")]);
        std::fs::create_dir_all(packaged.join("usr/xdg-desktop-portal/portals")).unwrap();
        std::fs::write(packaged.join("usr/xdg-desktop-portal/portals/rustyfiles.portal"), "[portal]\n").unwrap();
        turn_on_in(&config, &data, "", Path::new("/usr/bin/rustyfiles")).unwrap();
        assert!(!packaged.join("data").exists() && setup_in(&config, &data, "") == Setup::Chosen);
        for d in [dir, packaged] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn the_packages_files_name_what_the_program_answers_to() {
        let portal = include_str!("../../../packaging/linux/rustyfiles.portal");
        assert!(portal.starts_with("[portal]\n") && portal.contains(&format!("\nDBusName={BUS_NAME}\n")) && portal.contains(&format!("\nInterfaces={INTERFACE}\n")));
        let service = include_str!("../../../packaging/linux/org.freedesktop.impl.portal.desktop.rustyfiles.service");
        assert_eq!(service, format!("[D-BUS Service]\nName={BUS_NAME}\nExec=/usr/bin/rustyfiles {ARG}\n"));
    }
}
