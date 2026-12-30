//! The tray icon on Linux, under the names of rf-win's `tray.rs`: a StatusNotifierItem, which Plasma, waybar, GNOME with the
//! AppIndicator extension and most other panels show, with its menu over `com.canonical.dbusmenu`, which the panel draws itself.
//!
//! One thread holds a connection to the session bus while the icon is wanted, and sleeps until the bus or the program has something
//! for it. The public functions only write down what is wanted and wake it. To take the icon away the connection is closed: the bus
//! tells the panel that the item is gone, as it does when the program ends in any other way.
//!
//! Without a panel that shows such icons nothing happens; when one comes (or starts again) the item registers with it.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use image::RgbaImage;
use parking_lot::Mutex;

use crate::dbus::{FLAG_NO_REPLY_EXPECTED, MSG_ERROR, MSG_METHOD_CALL, MSG_SIGNAL, Message, Reader, SessionBus, Writer, read_message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// Click on the icon, or "Open" in its menu.
    Open,
    NewWindow,
    /// "Settings" in its menu.
    Settings,
    Quit,
}

/// Menu labels (the app's language).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Labels {
    pub tooltip: String,
    pub open: String,
    /// Empty: no such item.
    pub new_window: String,
    /// Empty: no such item.
    pub settings: String,
    pub quit: String,
}

// ---------------------------------------------------------------------------------------------------------------------
// What the program asks for
// ---------------------------------------------------------------------------------------------------------------------

/// What is to be shown. The thread compares it with what it shows, so a hide with a show right after it changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Wanted {
    /// `None`: no icon.
    labels: Option<Labels>,
    icon: IconChoice,
    /// Set by [`leave`]: no icon is shown any more.
    leaving: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IconChoice {
    /// The icon the user chose for rustyfiles (Settings > Appearance > App icon); empty: the program's own.
    file: String,
    /// Which of the program's icons, by its number in the Windows program (rustyfiles.rc): 1 is rustyfiles', 2 DirectLook's.
    resource: u16,
}

static WANTED: Mutex<Wanted> = Mutex::new(Wanted { labels: None, icon: IconChoice { file: String::new(), resource: 1 }, leaving: false });
static ON_EVENT: Mutex<Option<Box<dyn Fn(TrayEvent) + Send>>> = Mutex::new(None);
/// A byte written here wakes the tray's thread. Made with the thread, at the first [`show`]; `None` when that failed.
static WAKE: OnceLock<Option<UnixStream>> = OnceLock::new();

/// Where tray clicks and menu choices go (later calls replace it). Called on the tray's thread.
pub fn set_handler(f: impl Fn(TrayEvent) + Send + 'static) {
    *ON_EVENT.lock() = Some(Box::new(f));
}

/// Shows (or updates) the icon.
pub fn show(labels: Labels) {
    {
        let mut wanted = WANTED.lock();
        if wanted.leaving {
            return;
        }
        wanted.labels = Some(labels);
    }
    WAKE.get_or_init(|| start().map_err(|e| log::warn!("tray: {e}")).ok());
    wake();
}

/// Removes the icon.
pub fn hide() {
    WANTED.lock().labels = None;
    wake();
}

/// The process is about to end: the icon goes, and a later [`show`] does not bring it back.
pub fn leave() {
    {
        let mut wanted = WANTED.lock();
        wanted.leaving = true;
        wanted.labels = None;
    }
    wake();
}

/// The icon the user chose for rustyfiles (`None`: the program's own), as on Windows. A file that cannot be read as a picture (an
/// .exe or .dll from settings brought over from Windows) leaves the program's own icon there.
pub fn set_icon_file(file: Option<&str>) {
    let file = file.map(str::trim).unwrap_or_default().to_string();
    // (it comes with every change of the settings, most often the same)
    if std::mem::replace(&mut WANTED.lock().icon.file, file.clone()) != file {
        wake();
    }
}

/// Which of the program's icons the tray shows (DirectLook, which runs in rustyfiles' program, shows its own: 2).
pub fn set_icon_resource(id: u16) {
    WANTED.lock().icon.resource = id;
    wake();
}

/// A notification from rustyfiles, through the desktop's `notify-send`.
pub fn notify(title: &str, body: &str) {
    let mut command = std::process::Command::new("notify-send");
    // (`--`: a title that begins with a dash is not an option)
    command.args(["--app-name=RustyFiles", "--", title, body]);
    // On a thread of its own, which also waits for it: rustyfiles stays in the background for days, and each notification left a
    // zombie process behind until it ended.
    let _ = std::thread::Builder::new().name("rf-notify".into()).spawn(move || {
        if let Err(e) = command.status() {
            log::debug!("notify-send: {e}");
        }
    });
}

fn wake() {
    if let Some(Some(end)) = WAKE.get() {
        // (a full buffer is fine: the thread has not read the earlier bytes yet, and looks at everything when it does)
        let _ = (&*end).write(&[1]);
    }
}

fn start() -> io::Result<UnixStream> {
    let (ours, its) = UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    its.set_nonblocking(true)?;
    std::thread::Builder::new().name("rf-tray".into()).spawn(move || run(its))?;
    Ok(ours)
}

fn fire(event: TrayEvent) {
    if let Some(f) = ON_EVENT.lock().as_ref() {
        f(event);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The thread
// ---------------------------------------------------------------------------------------------------------------------

/// How many times the bus is tried again after a connection failed or broke, until the program asks for something new.
const MAX_TRIES: u32 = 6;
/// A connection that held this long was a good one: the tries are counted from the start again.
const GOOD_AFTER: Duration = Duration::from_secs(60);

/// How long to wait before try number `tries` (from 0); `None`: no more tries. A session without a bus must not keep the CPU awake.
fn next_try(tries: u32) -> Option<Duration> {
    (tries < MAX_TRIES).then(|| Duration::from_secs(2 << tries))
}

fn run(mut wake: UnixStream) {
    let mut live: Option<Live> = None;
    let mut since = Instant::now();
    let mut tries = 0;
    let mut retry_at: Option<Instant> = None;
    let mut asked = true;
    loop {
        if std::mem::take(&mut asked) {
            let wanted = WANTED.lock().clone();
            match (wanted.labels, live.as_mut()) {
                (None, _) => (live, retry_at) = (None, None),
                (Some(labels), Some(l)) => {
                    if let Err(e) = l.update(labels, wanted.icon) {
                        log::debug!("tray: {e}");
                        live = None;
                        (tries, retry_at) = (0, Some(Instant::now()));
                    }
                }
                (Some(_), None) => (tries, retry_at) = (0, Some(Instant::now())),
            }
        }
        if retry_at.is_some_and(|at| at <= Instant::now()) {
            retry_at = None;
            let wanted = WANTED.lock().clone();
            if let Some(labels) = wanted.labels {
                match SessionBus::connect().and_then(|bus| Live::start(bus, labels, wanted.icon)) {
                    Ok(l) => (live, since) = (Some(l), Instant::now()),
                    Err(e) => {
                        log::debug!("tray: no session bus ({e})");
                        retry_at = next_try(tries).map(|wait| Instant::now() + wait);
                        tries += 1;
                    }
                }
            }
        }

        // (a descriptor of -1 is one poll leaves out)
        let bus_fd = live.as_ref().map_or(-1, |l| l.bus.stream.as_raw_fd());
        let mut fds = [libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: bus_fd, events: libc::POLLIN, revents: 0 }];
        // (a millisecond more, so that the wait is not over just before its time)
        let timeout = retry_at.map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_millis() as libc::c_int + 1);
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[0].revents != 0 {
            let mut bytes = [0u8; 64];
            while matches!(wake.read(&mut bytes), Ok(n) if n > 0) {}
            asked = true;
        }
        if fds[1].revents != 0
            && let Some(l) = live.as_mut()
            && let Err(e) = l.next_message()
        {
            log::debug!("tray: the session bus is gone ({e})");
            live = None;
            if since.elapsed() >= GOOD_AFTER {
                tries = 0;
            }
            retry_at = next_try(tries).map(|wait| Instant::now() + wait);
            tries += 1;
        }
    }
}

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
/// DBUS_NAME_FLAG_DO_NOT_QUEUE
const DO_NOT_QUEUE: u32 = 4;

/// The item on the bus.
struct Live {
    bus: SessionBus,
    item: Item,
    /// The name the panel finds the item under.
    service: String,
    /// The serial of the last registration, to know its answer by.
    registration: u32,
}

impl Live {
    fn start(mut bus: SessionBus, labels: Labels, icon: IconChoice) -> io::Result<Live> {
        // The number goes up with each time the icon is shown, so that a panel that is late to take the last one away does not take
        // this one with it.
        static SHOWN: AtomicU32 = AtomicU32::new(0);
        let name = format!("org.kde.StatusNotifierItem-{}-{}", std::process::id(), SHOWN.fetch_add(1, Ordering::Relaxed) + 1);
        // (in a sandbox the name may be refused or taken by the same process number in another one: the connection's own name does too)
        let service = match bus.request_name(&name, DO_NOT_QUEUE) {
            Ok(1 | 4) => name,
            _ => bus.unique_name.clone(),
        };
        let mut live = Live { bus, item: Item::new(labels, icon), service, registration: 0 };
        // Asked for before the registration: a panel that starts between the two is then heard of.
        let mut rule = Writer::new();
        rule.string(&format!(
            "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{WATCHER}'"
        ));
        live.bus.send_call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "AddMatch", Some("s"), &rule.into_bytes())?;
        live.register()?;
        while let Some(message) = live.bus.pending.pop_front() {
            live.handle(&message)?;
        }
        Ok(live)
    }

    fn register(&mut self) -> io::Result<()> {
        let mut body = Writer::new();
        body.string(&self.service);
        // (its answer is not waited for: without a watcher it is an error, and the item registers when one comes)
        self.registration = self.bus.send_call(WATCHER, "/StatusNotifierWatcher", WATCHER, "RegisterStatusNotifierItem", Some("s"), &body.into_bytes())?;
        Ok(())
    }

    fn update(&mut self, labels: Labels, icon: IconChoice) -> io::Result<()> {
        for s in self.item.update(labels, icon) {
            self.bus.send_signal(s.path, s.interface, s.member, s.signature, &s.body)?;
        }
        Ok(())
    }

    fn next_message(&mut self) -> io::Result<()> {
        let message = read_message(&mut self.bus.stream)?;
        self.handle(&message)
    }

    fn handle(&mut self, message: &Message) -> io::Result<()> {
        match message.msg_type {
            MSG_SIGNAL if watcher_came(message) => self.register(),
            MSG_ERROR if message.reply_serial == Some(self.registration) => {
                log::debug!("tray: no panel shows tray icons yet");
                Ok(())
            }
            MSG_METHOD_CALL => {
                let (answer, event) = self.item.answer(message, Instant::now());
                if message.flags & FLAG_NO_REPLY_EXPECTED == 0 {
                    let to = message.sender.as_deref();
                    match answer {
                        Ok((signature, body)) => self.bus.send_reply(message.serial, to, (!signature.is_empty()).then_some(signature), &body)?,
                        Err((name, text)) => self.bus.send_error(message.serial, to, &format!("org.freedesktop.DBus.Error.{name}"), &text)?,
                    }
                }
                if let Some(event) = event {
                    fire(event);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Whether the signal says that the watcher, which keeps the list of tray icons for the panel, is there now (it started, or started
/// again: it knows no icons then).
fn watcher_came(message: &Message) -> bool {
    if message.sender.as_deref() != Some("org.freedesktop.DBus") || message.member.as_deref() != Some("NameOwnerChanged") {
        return false;
    }
    let mut r = Reader::new(&message.body, message.le);
    let (name, _before, now) = (r.string(), r.string(), r.string());
    name == Some(WATCHER) && now.is_some_and(|n| !n.is_empty())
}

// ---------------------------------------------------------------------------------------------------------------------
// The item and its menu: what the panel asks, and the answers
// ---------------------------------------------------------------------------------------------------------------------

const ITEM_PATH: &str = "/StatusNotifierItem";
const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const MENU_INTERFACE: &str = "com.canonical.dbusmenu";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

const ITEM_PROPERTIES: [&str; 16] = [
    "Category", "Id", "Title", "Status", "WindowId", "IconThemePath", "Menu", "ItemIsMenu", "IconName", "IconPixmap", "OverlayIconName",
    "OverlayIconPixmap", "AttentionIconName", "AttentionIconPixmap", "AttentionMovieName", "ToolTip",
];
const MENU_PROPERTIES: [&str; 4] = ["Version", "TextDirection", "Status", "IconThemePath"];
const ROW_PROPERTIES: [&str; 3] = ["type", "label", "children-display"];

/// The time in which a second click on the icon belongs to the first, as on Windows (issue 33): the double-click time and a little.
/// Some panels send a double click as two clicks, and with no window open yet each opened one.
const GESTURE: Duration = Duration::from_millis(750);

/// The signature and the bytes of an answer, or the last part of an error's name and its text.
type Answer = Result<(&'static str, Vec<u8>), (&'static str, String)>;

#[derive(Debug, PartialEq)]
struct Signal {
    path: &'static str,
    interface: &'static str,
    member: &'static str,
    signature: &'static str,
    body: Vec<u8>,
}

struct Item {
    labels: Labels,
    icon: IconChoice,
    pictures: Vec<Pixmap>,
    /// Goes up with each change of the menu; the panel compares it with the one it has.
    revision: u32,
    last_click: Option<Instant>,
}

/// A row of the menu.
struct Row {
    id: i32,
    /// `None`: a separator.
    choice: Option<(String, TrayEvent)>,
}

impl Item {
    fn new(labels: Labels, icon: IconChoice) -> Item {
        let pictures = load_icon(&icon);
        Item { labels, icon, pictures, revision: 1, last_click: None }
    }

    /// Takes the new labels and icon; what the panel has to be told about it.
    fn update(&mut self, labels: Labels, icon: IconChoice) -> Vec<Signal> {
        let mut signals = Vec::new();
        let item = |member| Signal { path: ITEM_PATH, interface: ITEM_INTERFACE, member, signature: "", body: Vec::new() };
        let before = std::mem::replace(&mut self.labels, labels);
        if before.tooltip != self.labels.tooltip {
            signals.extend([item("NewTitle"), item("NewToolTip")]);
        }
        if (Labels { tooltip: self.labels.tooltip.clone(), ..before }) != self.labels {
            self.revision = self.revision.wrapping_add(1);
            let mut body = Writer::new();
            body.u32(self.revision);
            body.i32(0);
            signals.push(Signal { path: MENU_PATH, interface: MENU_INTERFACE, member: "LayoutUpdated", signature: "ui", body: body.into_bytes() });
        }
        if self.icon != icon {
            self.pictures = load_icon(&icon);
            self.icon = icon;
            signals.push(item("NewIcon"));
        }
        signals
    }

    /// The menu, in the order of the Windows one.
    fn rows(&self) -> Vec<Row> {
        let l = &self.labels;
        let row = |id, label: &str, event| Row { id, choice: Some((label.to_string(), event)) };
        let mut rows = vec![row(1, &l.open, TrayEvent::Open)];
        // (an empty label: no such item, DirectLook's menu has no "New window")
        if !l.new_window.is_empty() {
            rows.push(row(2, &l.new_window, TrayEvent::NewWindow));
        }
        if !l.settings.is_empty() {
            rows.push(row(4, &l.settings, TrayEvent::Settings));
        }
        rows.push(Row { id: 5, choice: None });
        rows.push(row(3, &l.quit, TrayEvent::Quit));
        rows
    }

    /// The answer to a call, and what the user chose with it. `now`: when it came.
    fn answer(&mut self, call: &Message, now: Instant) -> (Answer, Option<TrayEvent>) {
        let path = call.path.as_deref().unwrap_or_default();
        let member = call.member.as_deref().unwrap_or_default();
        let ours = match path {
            ITEM_PATH => ITEM_INTERFACE,
            MENU_PATH => MENU_INTERFACE,
            _ => "",
        };
        let mut args = Reader::new(&call.body, call.le);
        let mut event = None;
        // (a call may leave its interface out; no two of these have a method of the same name)
        let answer = match call.interface.as_deref() {
            Some("org.freedesktop.DBus.Peer") | None if member == "Ping" => Some(Ok(("", Vec::new()))),
            Some("org.freedesktop.DBus.Introspectable") | None if member == "Introspect" => Some(text(&introspection(path))),
            _ if ours.is_empty() => Some(Err(("UnknownObject", format!("there is no {path}")))),
            Some(PROPERTIES) | None if matches!(member, "Get" | "GetAll" | "Set") => Some(self.property_call(ours, member, &mut args)),
            Some(ITEM_INTERFACE) | None if ours == ITEM_INTERFACE => self.item_call(member, now, &mut event),
            Some(MENU_INTERFACE) | None if ours == MENU_INTERFACE => self.menu_call(member, &mut args, &mut event),
            _ => None,
        };
        (answer.unwrap_or_else(|| Err(("UnknownMethod", format!("there is no method {member} here")))), event)
    }

    fn property_call(&self, ours: &'static str, member: &str, args: &mut Reader<'_>) -> Answer {
        let Some(interface) = args.string() else { return Err(bad_arguments(member)) };
        let known = interface.is_empty() || interface == ours;
        let names: &[&str] = if ours == ITEM_INTERFACE { &ITEM_PROPERTIES } else { &MENU_PROPERTIES };
        let mut w = Writer::new();
        match member {
            "GetAll" => {
                w.array(8, |w| {
                    for name in names.iter().filter(|_| known) {
                        w.pad(8);
                        w.string(name);
                        self.property(ours, name, w);
                    }
                });
                Ok(("a{sv}", w.into_bytes()))
            }
            _ => {
                let Some(name) = args.string() else { return Err(bad_arguments(member)) };
                if !known || !names.contains(&name) {
                    return Err(("UnknownProperty", format!("there is no property {name} in {interface}")));
                }
                if member == "Set" {
                    return Err(("PropertyReadOnly", format!("{name} cannot be set")));
                }
                self.property(ours, name, &mut w);
                Ok(("v", w.into_bytes()))
            }
        }
    }

    /// Writes the value of a property of the item or of the menu, as a variant.
    fn property(&self, interface: &str, name: &str, w: &mut Writer) {
        if interface == MENU_INTERFACE {
            return match name {
                "Version" => w.variant("u", |w| w.u32(3)),
                "TextDirection" => w.variant("s", |w| w.string("ltr")),
                "IconThemePath" => w.variant("as", |w| w.array(4, |_| {})),
                _ => w.variant("s", |w| w.string("normal")),
            };
        }
        match name {
            "Category" => w.variant("s", |w| w.string("ApplicationStatus")),
            "Id" => w.variant("s", |w| w.string(if self.icon.resource == 2 { "directlook" } else { "rustyfiles" })),
            "Title" => w.variant("s", |w| w.string(&self.labels.tooltip)),
            "Status" => w.variant("s", |w| w.string("Active")),
            "WindowId" => w.variant("i", |w| w.i32(0)),
            "Menu" => w.variant("o", |w| w.string(MENU_PATH)),
            "ItemIsMenu" => w.variant("b", |w| w.bool(false)),
            // The picture itself goes over the bus and no icon's name: a name is only good when the package is installed (not for an
            // AppImage or a build of one's own), and some panels show a "missing" picture for one they do not find.
            "IconPixmap" => w.variant("a(iiay)", |w| write_pixmaps(w, &self.pictures)),
            "OverlayIconPixmap" | "AttentionIconPixmap" => w.variant("a(iiay)", |w| write_pixmaps(w, &[])),
            "ToolTip" => w.variant("(sa(iiay)ss)", |w| {
                w.pad(8);
                w.string("");
                write_pixmaps(w, &[]);
                w.string(&self.labels.tooltip);
                w.string("");
            }),
            // (IconName, IconThemePath and the names of the icons it has none of)
            _ => w.variant("s", |w| w.string("")),
        }
    }

    fn item_call(&mut self, member: &str, now: Instant, event: &mut Option<TrayEvent>) -> Option<Answer> {
        match member {
            "Activate" | "SecondaryActivate" => {
                // (each click moves the mark, so three quick ones are one gesture too)
                if self.last_click.replace(now).is_none_or(|last| now.saturating_duration_since(last) > GESTURE) {
                    // The middle button does nothing on Windows. Here panels send it as a click of its own, and it opens a new
                    // window, as a middle click on a program in the taskbar does.
                    let new_window = member == "SecondaryActivate" && !self.labels.new_window.is_empty();
                    *event = Some(if new_window { TrayEvent::NewWindow } else { TrayEvent::Open });
                }
                Some(Ok(("", Vec::new())))
            }
            // (Plasma hands over a token for the window that is about to open; GPUI has no way to take one)
            "Scroll" | "ProvideXdgActivationToken" => Some(Ok(("", Vec::new()))),
            // ContextMenu too is unknown: it asks the program to draw the menu itself, and an error sends the panel to `Menu`.
            _ => None,
        }
    }

    fn menu_call(&self, member: &str, args: &mut Reader<'_>, event: &mut Option<TrayEvent>) -> Option<Answer> {
        self.menu_answer(member, args, event).unwrap_or_else(|| Some(Err(bad_arguments(member))))
    }

    /// `None`: the arguments cannot be read. `Some(None)`: no such method.
    fn menu_answer(&self, member: &str, args: &mut Reader<'_>, event: &mut Option<TrayEvent>) -> Option<Option<Answer>> {
        let rows = self.rows();
        let known = |id: i32| id == 0 || rows.iter().any(|r| r.id == id);
        let no_row = |id: i32| Err(("InvalidArgs", format!("the menu has no item {id}")));
        let mut w = Writer::new();
        let signature = match member {
            "GetLayout" => {
                let (parent, depth, names) = (args.i32()?, args.i32()?, args.string_array()?);
                if !known(parent) {
                    return Some(Some(no_row(parent)));
                }
                w.u32(self.revision);
                write_layout(&mut w, &rows, parent, depth, &names);
                "u(ia{sv}av)"
            }
            "GetGroupProperties" => {
                let (ids, names) = (args.array(4, |r| r.i32())?, args.string_array()?);
                let all = std::iter::once(0).chain(rows.iter().map(|r| r.id));
                w.array(8, |w| {
                    // (no ids: every item)
                    for id in all.filter(|id| ids.is_empty() || ids.contains(id)) {
                        w.pad(8);
                        w.i32(id);
                        write_row_properties(w, &rows, id, &names);
                    }
                });
                "a(ia{sv})"
            }
            "GetProperty" => {
                let (id, name) = (args.i32()?, args.string()?);
                if !known(id) {
                    return Some(Some(no_row(id)));
                }
                let Some(value) = row_property(&rows, id, name) else {
                    return Some(Some(Err(("InvalidArgs", format!("item {id} has no property {name}")))));
                };
                w.variant("s", |w| w.string(&value));
                "v"
            }
            "Event" => {
                let (id, kind) = (args.i32()?, args.string()?);
                if !known(id) {
                    return Some(Some(no_row(id)));
                }
                *event = chosen(&rows, id, kind);
                ""
            }
            // (libdbusmenu, which waybar, Xfce and MATE use, sends its events in groups)
            "EventGroup" => {
                let events = args.array(8, |r| {
                    r.pad(8)?;
                    let (id, kind) = (r.i32()?, r.string()?.to_string());
                    r.skip_variant()?;
                    r.u32()?;
                    Some((id, kind))
                })?;
                *event = events.iter().find_map(|(id, kind)| chosen(&rows, *id, kind));
                write_ids(&mut w, events.iter().map(|e| e.0).filter(|id| !known(*id)));
                "ai"
            }
            // The menu is always as it was last told.
            "AboutToShow" => {
                args.i32()?;
                w.bool(false);
                "b"
            }
            "AboutToShowGroup" => {
                let ids = args.array(4, |r| r.i32())?;
                write_ids(&mut w, std::iter::empty());
                write_ids(&mut w, ids.into_iter().filter(|id| !known(*id)));
                "aiai"
            }
            _ => return Some(None),
        };
        Some(Some(Ok((signature, w.into_bytes()))))
    }
}

fn bad_arguments(member: &str) -> (&'static str, String) {
    ("InvalidArgs", format!("the arguments of {member} cannot be read"))
}

fn text(s: &str) -> Answer {
    let mut w = Writer::new();
    w.string(s);
    Ok(("s", w.into_bytes()))
}

fn chosen(rows: &[Row], id: i32, kind: &str) -> Option<TrayEvent> {
    // (the others are "hovered", "opened" and "closed")
    if kind != "clicked" {
        return None;
    }
    rows.iter().find(|r| r.id == id)?.choice.as_ref().map(|c| c.1)
}

fn write_ids(w: &mut Writer, ids: impl Iterator<Item = i32>) {
    w.array(4, |w| ids.for_each(|id| w.i32(id)));
}

/// Writes item `id` with the items under it, `(ia{sv}av)`. `depth`: how many levels of them, -1 for all. Only the menu itself (0)
/// has any.
fn write_layout(w: &mut Writer, rows: &[Row], id: i32, depth: i32, names: &[String]) {
    w.pad(8);
    w.i32(id);
    write_row_properties(w, rows, id, names);
    w.array(1, |w| {
        for row in rows.iter().filter(|_| id == 0 && depth != 0) {
            w.variant("(ia{sv}av)", |w| write_layout(w, rows, row.id, 0, names));
        }
    });
}

/// Writes the properties of item `id` that are in `names` (none: all it has), `a{sv}`. What has its usual value is left out.
fn write_row_properties(w: &mut Writer, rows: &[Row], id: i32, names: &[String]) {
    w.array(8, |w| {
        for name in ROW_PROPERTIES.iter().filter(|n| names.is_empty() || names.iter().any(|asked| asked == *n)) {
            if let Some(value) = row_property(rows, id, name) {
                w.pad(8);
                w.string(name);
                w.variant("s", |w| w.string(&value));
            }
        }
    });
}

/// A property of item `id` (0: the menu itself), all of them texts. `None`: it does not have it.
fn row_property(rows: &[Row], id: i32, name: &str) -> Option<String> {
    let choice = rows.iter().find(|r| r.id == id).map(|r| r.choice.as_ref());
    match (name, choice) {
        ("children-display", None) => Some("submenu".to_string()),
        ("type", Some(None)) => Some("separator".to_string()),
        // (one underscore marks the letter that chooses the item from the keyboard; two are an underscore)
        ("label", Some(Some((label, _)))) => Some(label.replace('_', "__")),
        _ => None,
    }
}

/// What each object has, for `busctl introspect`, d-feet and the panels that read it.
fn introspection(path: &str) -> String {
    let properties = |list: &[(&str, &str)]| -> String { list.iter().map(|(name, kind)| format!("<property name=\"{name}\" type=\"{kind}\" access=\"read\"/>")).collect() };
    let method = |name: &str, takes: &[&str], gives: &[&str]| -> String {
        let args = |kinds: &[&str], way: &str| -> String { kinds.iter().map(|k| format!("<arg type=\"{k}\" direction=\"{way}\"/>")).collect() };
        format!("<method name=\"{name}\">{}{}</method>", args(takes, "in"), args(gives, "out"))
    };
    let signal = |name: &str, kinds: &[&str]| -> String { format!("<signal name=\"{name}\">{}</signal>", kinds.iter().map(|k| format!("<arg type=\"{k}\"/>")).collect::<String>()) };
    let ours = match path {
        "/" => return "<node><node name=\"StatusNotifierItem\"/><node name=\"MenuBar\"/></node>".into(),
        ITEM_PATH => {
            let kind = |name: &&str| match *name {
                "WindowId" => "i",
                "Menu" => "o",
                "ItemIsMenu" => "b",
                "IconPixmap" | "OverlayIconPixmap" | "AttentionIconPixmap" => "a(iiay)",
                "ToolTip" => "(sa(iiay)ss)",
                _ => "s",
            };
            [
                format!("<interface name=\"{ITEM_INTERFACE}\">"),
                properties(&ITEM_PROPERTIES.iter().map(|n| (*n, kind(n))).collect::<Vec<_>>()),
                method("Activate", &["i", "i"], &[]),
                method("SecondaryActivate", &["i", "i"], &[]),
                method("Scroll", &["i", "s"], &[]),
                method("ProvideXdgActivationToken", &["s"], &[]),
                signal("NewTitle", &[]),
                signal("NewIcon", &[]),
                signal("NewToolTip", &[]),
                signal("NewStatus", &["s"]),
            ]
            .concat()
        }
        MENU_PATH => [
            format!("<interface name=\"{MENU_INTERFACE}\">"),
            properties(&[("Version", "u"), ("TextDirection", "s"), ("Status", "s"), ("IconThemePath", "as")]),
            method("GetLayout", &["i", "i", "as"], &["u", "(ia{sv}av)"]),
            method("GetGroupProperties", &["ai", "as"], &["a(ia{sv})"]),
            method("GetProperty", &["i", "s"], &["v"]),
            method("Event", &["i", "s", "v", "u"], &[]),
            method("EventGroup", &["a(isvu)"], &["ai"]),
            method("AboutToShow", &["i"], &["b"]),
            method("AboutToShowGroup", &["ai"], &["ai", "ai"]),
            signal("ItemsPropertiesUpdated", &["a(ia{sv})", "a(ias)"]),
            signal("LayoutUpdated", &["u", "i"]),
            signal("ItemActivationRequested", &["i", "u"]),
        ]
        .concat(),
        _ => return "<node/>".into(),
    };
    [
        "<node>".to_string(),
        ours,
        // (the changes come as the signals above, not as PropertiesChanged)
        "<annotation name=\"org.freedesktop.DBus.Property.EmitsChangedSignal\" value=\"false\"/></interface>".to_string(),
        format!("<interface name=\"{PROPERTIES}\">"),
        method("Get", &["s", "s"], &["v"]),
        method("GetAll", &["s"], &["a{sv}"]),
        method("Set", &["s", "s", "v"], &[]),
        "</interface><interface name=\"org.freedesktop.DBus.Introspectable\">".to_string(),
        method("Introspect", &[], &["s"]),
        "</interface><interface name=\"org.freedesktop.DBus.Peer\">".to_string(),
        method("Ping", &[], &[]),
        "</interface></node>".to_string(),
    ]
    .concat()
}

// ---------------------------------------------------------------------------------------------------------------------
// The icon
// ---------------------------------------------------------------------------------------------------------------------

/// The largest side sent to the panel. Panels draw tray icons at 16 to 48 px, and some take the largest picture there is and scale
/// it down roughly.
const MAX_PIXMAP: u32 = 64;

/// The program's icons with their pictures drawn for each size, the ones the Windows program has in it.
const OWN_ICON: &[u8] = include_bytes!("../../rf-app/assets/rustyfiles.ico");
const DIRECTLOOK_ICON: &[u8] = include_bytes!("../../rf-app/assets/directlook.ico");

/// A picture as the panel takes it: four bytes for each pixel, alpha, red, green, blue.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pixmap {
    width: i32,
    height: i32,
    argb: Vec<u8>,
}

impl Pixmap {
    fn of(image: &RgbaImage) -> Pixmap {
        let argb = image.pixels().flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
        Pixmap { width: image.width() as i32, height: image.height() as i32, argb }
    }
}

fn write_pixmaps(w: &mut Writer, pictures: &[Pixmap]) {
    w.array(8, |w| {
        for p in pictures {
            w.pad(8);
            w.i32(p.width);
            w.i32(p.height);
            w.bytes(&p.argb);
        }
    });
}

/// The pictures of the chosen icon. Reads the disk.
fn load_icon(icon: &IconChoice) -> Vec<Pixmap> {
    if !icon.file.is_empty() {
        let pictures = chosen_icon(Path::new(&icon.file));
        if !pictures.is_empty() {
            return pictures;
        }
        log::debug!("tray: {} is no picture, the program's own icon stays", icon.file);
    }
    ico_pictures(if icon.resource == 2 { DIRECTLOOK_ICON } else { OWN_ICON })
}

/// The pictures of a file the user chose; none when it cannot be read.
fn chosen_icon(file: &Path) -> Vec<Pixmap> {
    if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("ico")) {
        let pictures = crate::desktop_icon::read_capped(file, crate::desktop_icon::MAX_ICON).map(|bytes| ico_pictures(&bytes)).unwrap_or_default();
        if !pictures.is_empty() {
            return pictures;
        }
    }
    // (another kind of picture, or an .ico with large ones only)
    let Some(p) = crate::desktop_icon::picture(file, MAX_PIXMAP) else { return Vec::new() };
    let argb = p.data.chunks_exact(4).flat_map(|bgra| [bgra[3], bgra[2], bgra[1], bgra[0]]).collect();
    vec![Pixmap { width: p.width as i32, height: p.height as i32, argb }]
}

/// The pictures of an .ico file that are at most [`MAX_PIXMAP`] px, one for each size, small to large. `image` decodes only the
/// largest one of a file, so each goes to it as a file of its own; the small ones are drawn for their size, not scaled.
fn ico_pictures(bytes: &[u8]) -> Vec<Pixmap> {
    let Some(count) = bytes.get(4..6).filter(|_| bytes.starts_with(&[0, 0, 1, 0])).map(|b| u16::from_le_bytes([b[0], b[1]])) else { return Vec::new() };
    let mut pictures: Vec<Pixmap> = Vec::new();
    for entry in bytes[6..].chunks_exact(16).take(count as usize) {
        let number = |at: usize| u32::from_le_bytes([entry[at], entry[at + 1], entry[at + 2], entry[at + 3]]) as usize;
        let (length, offset) = (number(8), number(12));
        // (0 stands for 256)
        if entry[0] == 0 || u32::from(entry[0]) > MAX_PIXMAP || entry[1] == 0 || u32::from(entry[1]) > MAX_PIXMAP {
            continue;
        }
        let Some(data) = offset.checked_add(length).and_then(|end| bytes.get(offset..end)) else { continue };
        let mut single = vec![0, 0, 1, 0, 1, 0];
        single.extend_from_slice(&entry[..12]);
        single.extend_from_slice(&22u32.to_le_bytes());
        single.extend_from_slice(data);
        let mut reader = image::ImageReader::with_format(io::Cursor::new(single), image::ImageFormat::Ico);
        // (what is inside may say another size than the entry)
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(256);
        limits.max_image_height = Some(256);
        reader.limits(limits);
        let Ok(image) = reader.decode() else { continue };
        let picture = Pixmap::of(&image.into_rgba8());
        if !pictures.iter().any(|p| p.width == picture.width && p.height == picture.height) {
            pictures.push(picture);
        }
    }
    pictures.sort_by_key(|p| p.width);
    pictures
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels() -> Labels {
        let text = |s: &str| s.to_string();
        Labels { tooltip: text("rustyfiles"), open: text("Open rustyfiles"), new_window: text("New window"), settings: text("Settings"), quit: text("Exit") }
    }

    fn own_icon() -> IconChoice {
        IconChoice { file: String::new(), resource: 1 }
    }

    fn call(path: &str, interface: Option<&str>, member: &str, body: Writer) -> Message {
        Message {
            msg_type: MSG_METHOD_CALL,
            flags: 0,
            serial: 9,
            le: true,
            path: Some(path.into()),
            interface: interface.map(Into::into),
            member: Some(member.into()),
            sender: Some(":1.7".into()),
            reply_serial: None,
            signature: None,
            body: body.into_bytes(),
        }
    }

    /// What the menu answers to `member` with the arguments `args` writes, and what was chosen with it.
    fn ask_menu(item: &mut Item, member: &str, args: impl FnOnce(&mut Writer)) -> (Answer, Option<TrayEvent>) {
        let mut w = Writer::new();
        args(&mut w);
        item.answer(&call(MENU_PATH, Some(MENU_INTERFACE), member, w), Instant::now())
    }

    type Texts = Vec<(String, String)>;
    /// The `a{sv}` of a menu item, all of its values texts.
    fn read_texts(r: &mut Reader<'_>) -> Option<Texts> {
        r.array(8, |r| {
            r.pad(8)?;
            let name = r.string()?.to_string();
            assert_eq!(r.signature()?, "s");
            Some((name, r.string()?.to_string()))
        })
    }

    #[derive(Debug, PartialEq)]
    struct Layout(i32, Texts, Vec<Layout>);
    fn read_layout(r: &mut Reader<'_>) -> Option<Layout> {
        r.pad(8)?;
        Some(Layout(
            r.i32()?,
            read_texts(r)?,
            r.array(1, |r| {
                assert_eq!(r.signature()?, "(ia{sv}av)");
                read_layout(r)
            })?,
        ))
    }

    fn texts(list: &[(&str, &str)]) -> Texts {
        list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    fn layout(item: &mut Item, parent: i32, depth: i32, names: &[&str]) -> (u32, Layout) {
        let (answer, event) = ask_menu(item, "GetLayout", |w| {
            w.i32(parent);
            w.i32(depth);
            w.array(4, |w| names.iter().for_each(|n| w.string(n)));
        });
        assert_eq!(event, None);
        let (signature, body) = answer.unwrap();
        assert_eq!(signature, "u(ia{sv}av)");
        let mut r = Reader::new(&body, true);
        let got = (r.u32().unwrap(), read_layout(&mut r).unwrap());
        assert_eq!(r.u8(), None, "nothing after it");
        got
    }

    #[test]
    fn the_menu_has_the_items_of_the_windows_one_in_its_order() {
        let mut item = Item::new(labels(), own_icon());
        let row = |id, label| Layout(id, texts(&[("label", label)]), vec![]);
        let rows = vec![row(1, "Open rustyfiles"), row(2, "New window"), row(4, "Settings"), Layout(5, texts(&[("type", "separator")]), vec![]), row(3, "Exit")];
        let menu = Layout(0, texts(&[("children-display", "submenu")]), rows);
        assert_eq!(layout(&mut item, 0, -1, &[]), (1, menu));
        // one level is all there is, no level is the menu alone, and an item can be asked for by itself
        assert_eq!(layout(&mut item, 0, 1, &[]), layout(&mut item, 0, -1, &[]));
        assert_eq!(layout(&mut item, 0, 0, &[]).1, Layout(0, texts(&[("children-display", "submenu")]), vec![]));
        assert_eq!(layout(&mut item, 3, -1, &[]).1, row(3, "Exit"));
        // only the properties asked for
        assert_eq!(layout(&mut item, 0, -1, &["type", "enabled"]).1.2[3], Layout(5, texts(&[("type", "separator")]), vec![]));
        assert_eq!(layout(&mut item, 0, -1, &["type", "enabled"]).1.2[0], Layout(1, vec![], vec![]));
        let (answer, _) = ask_menu(&mut item, "GetLayout", |w| {
            w.i32(77);
            w.i32(-1);
            w.array(4, |_| {});
        });
        assert_eq!(answer.unwrap_err().0, "InvalidArgs");
    }

    #[test]
    fn items_without_a_label_are_left_out_and_an_underscore_is_shown_as_one() {
        let directlook = Labels { new_window: String::new(), settings: String::new(), open: "my_settings".into(), ..labels() };
        let mut item = Item::new(directlook, IconChoice { file: String::new(), resource: 2 });
        let menu = layout(&mut item, 0, -1, &[]).1;
        assert_eq!(menu.2.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 5, 3]);
        assert_eq!(menu.2[0].1, texts(&[("label", "my__settings")]));
    }

    #[test]
    fn a_clicked_item_is_the_event_it_stands_for_and_nothing_else_is() {
        let mut item = Item::new(labels(), own_icon());
        let mut event = |id: i32, kind: &str| {
            let (answer, event) = ask_menu(&mut item, "Event", |w| {
                w.i32(id);
                w.string(kind);
                w.variant("i", |w| w.i32(0));
                w.u32(12345);
            });
            answer.map(|_| event).map_err(|e| e.0)
        };
        assert_eq!(event(1, "clicked"), Ok(Some(TrayEvent::Open)));
        assert_eq!(event(2, "clicked"), Ok(Some(TrayEvent::NewWindow)));
        assert_eq!(event(4, "clicked"), Ok(Some(TrayEvent::Settings)));
        assert_eq!(event(3, "clicked"), Ok(Some(TrayEvent::Quit)));
        assert_eq!(event(5, "clicked"), Ok(None), "the separator");
        assert_eq!(event(3, "hovered"), Ok(None));
        assert_eq!(event(0, "opened"), Ok(None));
        assert_eq!(event(9, "clicked"), Err("InvalidArgs"));
    }

    #[test]
    fn a_group_of_events_with_any_data_in_them_is_read() {
        let mut item = Item::new(labels(), own_icon());
        let (answer, event) = ask_menu(&mut item, "EventGroup", |w| {
            w.array(8, |w| {
                for (id, kind) in [(0, "closed"), (42, "clicked"), (3, "clicked")] {
                    w.pad(8);
                    w.i32(id);
                    w.string(kind);
                    w.variant("a{sv}", |w| w.array(8, |_| {}));
                    w.u32(1);
                }
            });
        });
        assert_eq!(event, Some(TrayEvent::Quit));
        let (signature, body) = answer.unwrap();
        assert_eq!((signature, Reader::new(&body, true).array(4, |r| r.i32())), ("ai", Some(vec![42])));
    }

    #[test]
    fn single_properties_and_groups_of_them_are_answered() {
        let mut item = Item::new(labels(), own_icon());
        let mut property = |id: i32, name: &str| {
            let (answer, _) = ask_menu(&mut item, "GetProperty", |w| {
                w.i32(id);
                w.string(name);
            });
            answer.map(|(signature, body)| {
                assert_eq!(signature, "v");
                let mut r = Reader::new(&body, true);
                assert_eq!(r.signature(), Some("s"));
                r.string().unwrap().to_string()
            })
        };
        assert_eq!(property(2, "label").unwrap(), "New window");
        assert_eq!(property(5, "type").unwrap(), "separator");
        assert!(property(2, "shortcut").is_err() && property(8, "label").is_err());

        let mut group = |ids: &[i32]| {
            let (answer, _) = ask_menu(&mut item, "GetGroupProperties", |w| {
                w.array(4, |w| ids.iter().for_each(|id| w.i32(*id)));
                w.array(4, |w| w.string("label"));
            });
            let (signature, body) = answer.unwrap();
            assert_eq!(signature, "a(ia{sv})");
            Reader::new(&body, true)
                .array(8, |r| {
                    r.pad(8)?;
                    Some((r.i32()?, read_texts(r)?))
                })
                .unwrap()
        };
        assert_eq!(group(&[3, 5, 99]), [(5, vec![]), (3, texts(&[("label", "Exit")]))]);
        assert_eq!(group(&[]).len(), 6, "no ids: every item, the menu itself too");

        let (answer, _) = ask_menu(&mut item, "AboutToShow", |w| w.i32(0));
        assert_eq!(answer.unwrap(), ("b", vec![0; 4]));
        let (answer, _) = ask_menu(&mut item, "AboutToShowGroup", |w| w.array(4, |w| w.i32(0)));
        assert_eq!(answer.unwrap(), ("aiai", vec![0; 8]));
    }

    #[test]
    fn arguments_that_are_cut_short_are_an_error_and_choose_nothing() {
        let mut item = Item::new(labels(), own_icon());
        for member in ["GetLayout", "GetGroupProperties", "GetProperty", "Event", "EventGroup", "AboutToShow", "AboutToShowGroup"] {
            let (answer, event) = ask_menu(&mut item, member, |w| w.u8(3));
            assert_eq!((answer.unwrap_err().0, event), ("InvalidArgs", None), "{member}");
        }
        assert_eq!(ask_menu(&mut item, "Nothing", |_| {}).0.unwrap_err().0, "UnknownMethod");
    }

    #[test]
    fn a_click_opens_once_for_a_double_click_and_the_middle_button_opens_a_window() {
        let mut item = Item::new(labels(), own_icon());
        let start = Instant::now();
        let mut click = |member: &str, ms: u64| {
            let mut w = Writer::new();
            w.i32(10);
            w.i32(10);
            let (answer, event) = item.answer(&call(ITEM_PATH, Some(ITEM_INTERFACE), member, w), start + Duration::from_millis(ms));
            assert_eq!(answer.unwrap(), ("", vec![]));
            event
        };
        assert_eq!(click("Activate", 0), Some(TrayEvent::Open));
        assert_eq!(click("Activate", 200), None);
        assert_eq!(click("Activate", 900), None, "each click moves the mark");
        assert_eq!(click("Activate", 1700), Some(TrayEvent::Open));
        assert_eq!(click("SecondaryActivate", 5000), Some(TrayEvent::NewWindow));
        assert_eq!(click("Scroll", 9000), None);
        // DirectLook has no "New window"
        let mut item = Item::new(Labels { new_window: String::new(), ..labels() }, own_icon());
        assert_eq!(item.answer(&call(ITEM_PATH, None, "SecondaryActivate", Writer::new()), start).1, Some(TrayEvent::Open));
        // the panel is to draw the menu itself
        assert_eq!(item.answer(&call(ITEM_PATH, Some(ITEM_INTERFACE), "ContextMenu", Writer::new()), start).0.unwrap_err().0, "UnknownMethod");
    }

    #[test]
    fn every_property_is_a_well_formed_value_of_the_type_introspection_names() {
        let mut item = Item::new(labels(), own_icon());
        for (path, interface, names) in [(ITEM_PATH, ITEM_INTERFACE, &ITEM_PROPERTIES[..]), (MENU_PATH, MENU_INTERFACE, &MENU_PROPERTIES[..])] {
            let xml = introspection(path);
            let mut w = Writer::new();
            w.string(interface);
            let (signature, body) = item.answer(&call(path, Some(PROPERTIES), "GetAll", w), Instant::now()).0.unwrap();
            assert_eq!(signature, "a{sv}");
            let mut r = Reader::new(&body, true);
            let all = r.array(8, |r| {
                r.pad(8)?;
                let name = r.string()?.to_string();
                r.skip_variant()?;
                Some(name)
            });
            assert_eq!(all.unwrap(), names);
            for name in names {
                let mut w = Writer::new();
                w.string(interface);
                w.string(name);
                let (signature, body) = item.answer(&call(path, Some(PROPERTIES), "Get", w), Instant::now()).0.unwrap();
                assert_eq!(signature, "v");
                let kind = Reader::new(&body, true).signature().unwrap().to_string();
                assert!(xml.contains(&format!("<property name=\"{name}\" type=\"{kind}\"")), "{name} is {kind}");
                let mut r = Reader::new(&body, true);
                r.skip_variant().unwrap();
                assert_eq!(r.u8(), None, "{name}: nothing after it");
            }
        }
    }

    #[test]
    fn unknown_objects_properties_and_interfaces_are_errors() {
        let mut item = Item::new(labels(), own_icon());
        let mut ask = |path: &str, interface: Option<&str>, member: &str, args: &[&str]| {
            let mut w = Writer::new();
            args.iter().for_each(|a| w.string(a));
            item.answer(&call(path, interface, member, w), Instant::now()).0.map(|a| a.0).map_err(|e| e.0)
        };
        assert_eq!(ask(ITEM_PATH, Some(PROPERTIES), "Get", &[ITEM_INTERFACE, "Colour"]), Err("UnknownProperty"));
        assert_eq!(ask(ITEM_PATH, Some(PROPERTIES), "Get", &[MENU_INTERFACE, "Status"]), Err("UnknownProperty"));
        assert_eq!(ask(ITEM_PATH, Some(PROPERTIES), "Set", &[ITEM_INTERFACE, "Title"]), Err("PropertyReadOnly"));
        assert_eq!(ask(ITEM_PATH, Some(PROPERTIES), "Get", &[]), Err("InvalidArgs"));
        assert_eq!(ask(ITEM_PATH, Some(MENU_INTERFACE), "GetLayout", &[]), Err("UnknownMethod"));
        assert_eq!(ask("/elsewhere", Some(ITEM_INTERFACE), "Activate", &[]), Err("UnknownObject"));
        assert_eq!(ask("/", Some("org.freedesktop.DBus.Introspectable"), "Introspect", &[]), Ok("s"));
        assert_eq!(ask(MENU_PATH, Some("org.freedesktop.DBus.Peer"), "Ping", &[]), Ok(""));
    }

    #[test]
    fn the_panel_is_told_only_what_changed() {
        let mut item = Item::new(labels(), own_icon());
        let members = |signals: Vec<Signal>| signals.iter().map(|s| s.member).collect::<Vec<_>>();
        assert!(item.update(labels(), own_icon()).is_empty(), "the same again");
        assert_eq!(members(item.update(Labels { tooltip: "other".into(), ..labels() }, own_icon())), ["NewTitle", "NewToolTip"]);
        let turkish = Labels { tooltip: "other".into(), quit: "Çıkış".into(), ..labels() };
        let signals = item.update(turkish.clone(), own_icon());
        assert_eq!(signals.len(), 1);
        assert_eq!((signals[0].path, signals[0].interface, signals[0].member, signals[0].signature), (MENU_PATH, MENU_INTERFACE, "LayoutUpdated", "ui"));
        let mut r = Reader::new(&signals[0].body, true);
        assert_eq!((r.u32(), r.i32()), (Some(2), Some(0)));
        let (revision, menu) = layout(&mut item, 0, -1, &[]);
        assert_eq!((revision, &menu.2[4].1), (2, &texts(&[("label", "Çıkış")])));
        let before = item.pictures.clone();
        assert_eq!(members(item.update(turkish, IconChoice { file: String::new(), resource: 2 })), ["NewIcon"]);
        assert_ne!(item.pictures, before);
    }

    #[test]
    fn a_watcher_that_starts_is_noticed_and_one_that_ends_is_not() {
        let signal = |sender: &str, name: &str, now: &str| {
            let mut w = Writer::new();
            [name, "", now].iter().for_each(|s| w.string(s));
            Message { msg_type: MSG_SIGNAL, sender: Some(sender.into()), ..call("/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "NameOwnerChanged", w) }
        };
        assert!(watcher_came(&signal("org.freedesktop.DBus", WATCHER, ":1.5")));
        assert!(!watcher_came(&signal("org.freedesktop.DBus", WATCHER, "")));
        assert!(!watcher_came(&signal("org.freedesktop.DBus", "org.example", ":1.5")));
        assert!(!watcher_came(&signal(":1.66", WATCHER, ":1.5")), "only the bus itself says so");
    }

    /// The other end of a connection: a bus that refuses the well-known name and has no watcher at first.
    #[test]
    fn the_item_registers_again_with_a_watcher_that_starts_and_goes_by_its_connection_without_a_name() {
        use crate::dbus::{HeaderField, MSG_METHOD_RETURN, encode_message};
        let (client, mut server) = UnixStream::pair().unwrap();
        let bus = std::thread::spawn(move || {
            let line = |s: &mut UnixStream| {
                let (mut line, mut byte) = (Vec::new(), [0u8]);
                while !line.ends_with(b"\r\n") {
                    s.read_exact(&mut byte).unwrap();
                    line.push(byte[0]);
                }
            };
            let send = |s: &mut UnixStream, kind: u8, to: Option<u32>, member: Option<&str>, signature: &str, body: Writer| {
                let mut fields = vec![HeaderField::Sender("org.freedesktop.DBus"), HeaderField::Signature(signature)];
                fields.extend(to.map(HeaderField::ReplySerial));
                fields.extend(member.map(HeaderField::Member));
                let bytes = encode_message(kind, 0, 1, &fields, &body.into_bytes());
                s.write_all(&bytes).unwrap();
            };
            let text = |s: &str| {
                let mut w = Writer::new();
                w.string(s);
                w
            };
            line(&mut server);
            server.write_all(b"OK 0123\r\n").unwrap();
            line(&mut server);
            let hello = read_message(&mut server).unwrap();
            send(&mut server, MSG_METHOD_RETURN, Some(hello.serial), None, "s", text(":1.80"));
            let name = read_message(&mut server).unwrap();
            assert_eq!(name.member.as_deref(), Some("RequestName"));
            send(&mut server, MSG_ERROR, Some(name.serial), None, "s", text("not in this sandbox"));
            assert_eq!(read_message(&mut server).unwrap().member.as_deref(), Some("AddMatch"), "asked for before the registration");
            let registration = |s: &mut UnixStream| {
                let m = read_message(s).unwrap();
                assert_eq!(m.member.as_deref(), Some("RegisterStatusNotifierItem"));
                assert_eq!(Reader::new(&m.body, true).string(), Some(":1.80"));
                m.serial
            };
            let first = registration(&mut server);
            send(&mut server, MSG_ERROR, Some(first), None, "s", text("no such service"));
            let mut came = text(WATCHER);
            came.string("");
            came.string(":1.90");
            send(&mut server, MSG_SIGNAL, None, Some("NameOwnerChanged"), "sss", came);
            registration(&mut server);
            // and a call is answered on the same connection
            send(&mut server, MSG_METHOD_CALL, None, Some("Ping"), "", Writer::new());
            assert_eq!(read_message(&mut server).unwrap().msg_type, MSG_METHOD_RETURN);
        });
        let mut live = Live::start(SessionBus::handshake(client).unwrap(), labels(), own_icon()).unwrap();
        // (the refused registration, the watcher, the call)
        for _ in 0..3 {
            live.next_message().unwrap();
        }
        bus.join().unwrap();
        assert!(live.next_message().is_err(), "the bus is gone");
    }

    #[test]
    fn the_bus_is_tried_again_a_few_times_and_then_left_alone() {
        let waits: Vec<u64> = (0..).map_while(next_try).map(|d| d.as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 64]);
        assert_eq!(next_try(u32::MAX), None);
    }

    #[test]
    fn a_pixel_goes_out_as_alpha_red_green_blue() {
        let image = RgbaImage::from_raw(2, 1, vec![1, 2, 3, 4, 0xff, 0x80, 0x00, 0xcc]).unwrap();
        let picture = Pixmap::of(&image);
        assert_eq!(picture, Pixmap { width: 2, height: 1, argb: vec![4, 1, 2, 3, 0xcc, 0xff, 0x80, 0x00] });
        let mut w = Writer::new();
        write_pixmaps(&mut w, &[picture]);
        assert_eq!(w.into_bytes(), [20, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0, 4, 1, 2, 3, 0xcc, 0xff, 0x80, 0x00]);
    }

    #[test]
    fn the_programs_icons_have_a_drawn_picture_for_each_small_size() {
        for resource in [1, 2] {
            let pictures = load_icon(&IconChoice { file: String::new(), resource });
            assert_eq!(pictures.iter().map(|p| (p.width, p.height)).collect::<Vec<_>>(), [16, 20, 24, 32, 40, 48, 64].map(|s| (s, s)));
            for p in &pictures {
                assert_eq!(p.argb.len() as i32, p.width * p.height * 4);
                let (mut clear, mut solid) = (false, false);
                p.argb.chunks_exact(4).for_each(|px| (clear, solid) = (clear || px[0] == 0, solid || px[0] == 255));
                assert!(clear && solid, "{resource}: the corners are clear and the drawing is not, at {} px", p.width);
            }
        }
        assert_ne!(ico_pictures(OWN_ICON), ico_pictures(DIRECTLOOK_ICON));
    }

    #[test]
    fn a_chosen_icon_is_shown_and_one_that_cannot_be_read_leaves_the_programs_own() {
        let dir = std::env::temp_dir().join(format!("rf-tray-icon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let load = |name: &str| load_icon(&IconChoice { file: dir.join(name).to_string_lossy().into_owned(), resource: 1 });
        let own = load_icon(&own_icon());

        std::fs::write(dir.join("mine.ICO"), DIRECTLOOK_ICON).unwrap();
        assert_eq!(load("mine.ICO"), ico_pictures(DIRECTLOOK_ICON));
        // a large picture comes down to the largest size sent, in its colours
        RgbaImage::from_pixel(200, 100, image::Rgba([10, 20, 30, 255])).save(dir.join("wide.png")).unwrap();
        let wide = load("wide.png");
        assert_eq!((wide.len(), wide[0].width, wide[0].height, &wide[0].argb[..4]), (1, 64, 32, &[255, 10, 20, 30][..]));
        // an .ico with only a large picture in it
        RgbaImage::from_pixel(256, 256, image::Rgba([10, 20, 30, 255])).save(dir.join("large.ico")).unwrap();
        assert_eq!(load("large.ico").iter().map(|p| p.width).collect::<Vec<_>>(), [64]);

        std::fs::write(dir.join("broken.ico"), &OWN_ICON[..40]).unwrap();
        std::fs::write(dir.join("program.exe"), b"MZ").unwrap();
        for name in ["broken.ico", "program.exe", "not there.ico"] {
            assert_eq!(load(name), own, "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Needs a session bus: RF_TRAY_TEST=<seconds to show the icon>. Prints what is chosen meanwhile; after half the time the labels
    /// change. For `busctl --user` and a look at the panel.
    #[test]
    fn live_icon() {
        let Some(seconds) = std::env::var("RF_TRAY_TEST").ok().and_then(|s| s.parse::<f32>().ok()) else { return };
        let half = Duration::from_secs_f32(seconds / 2.0);
        set_handler(|e| eprintln!("event: {e:?}"));
        let asked = Instant::now();
        show(labels());
        eprintln!("shown by process {} (asked for in {:?})", std::process::id(), asked.elapsed());
        std::thread::sleep(half);
        show(Labels { tooltip: "rustyfiles (2)".into(), quit: "Çıkış".into(), ..labels() });
        set_icon_resource(2);
        eprintln!("changed");
        std::thread::sleep(half);
        hide();
        eprintln!("hidden");
        std::thread::sleep(Duration::from_secs(3));
        show(labels());
        eprintln!("shown again");
        std::thread::sleep(Duration::from_secs(3));
        leave();
        show(labels());
        eprintln!("left");
        std::thread::sleep(Duration::from_secs(3));
    }
}
