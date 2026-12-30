//! The desktop's clipboard on Wayland, through the data-control protocol (`ext-data-control-v1`, or `zwlr-data-control-v1` where the
//! compositor is older): KDE, niri, sway, Hyprland and others have it, GNOME does not.
//!
//! WHY this and not `wl-copy`: `wl-copy` offers one type at a time, and no single type reaches every file manager (see
//! `clipboard_formats`). GPUI's clipboard holds text and pictures only. Here one connection offers all the types, and the compositor
//! says when another program copies something, so nothing has to be asked again and again: the thread sleeps until then.
//!
//! The few messages needed are written by hand, as `dbus.rs` does for the session bus, so no library is added.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a program that holds the clipboard, or the compositor at the start, may say nothing before it is given up on.
const PATIENCE: Duration = Duration::from_secs(5);
/// The most that is read from the clipboard: room for a large picture, and little enough that a program which never stops
/// sending cannot fill the computer's memory (the whole of it is held here before it is used).
const MAX_READ: usize = 256 << 20;

const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;

pub(crate) enum Event {
    /// Another program holds the clipboard, with these types (none: it is empty). `after` is the last [`Client::offer`] or
    /// [`Client::clear`] the compositor had carried out by then: an event from before the newest one is old news.
    Selection { after: u32, types: Vec<String> },
    /// The connection is over.
    Lost,
}

enum Command {
    Offer(u32, Vec<(String, Vec<u8>)>),
    Clear(u32),
    Receive(String, OwnedFd),
}

pub(crate) struct Client {
    queue: Mutex<Vec<Command>>,
    wake: OwnedFd,
}

/// Among the types rustyfiles offers: how it knows its own files again. A clipboard manager that takes the clipboard over keeps the
/// types, and with them this mark, so the files stay the ones copied here.
fn own_mark(generation: u32) -> String {
    format!("application/x-rustyfiles-{}-{generation}", std::process::id())
}

impl Client {
    /// Connects to the compositor; `None` when there is none or it lacks the protocol. Waits for its answer: not for the UI thread.
    pub(crate) fn connect(on_event: impl Fn(Event) + Send + 'static) -> Option<Arc<Client>> {
        let name = std::env::var_os("WAYLAND_DISPLAY").filter(|n| !n.is_empty())?;
        // (a full path stays itself)
        let socket = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()).join(name);
        let stream = UnixStream::connect(socket).map_err(|e| log::warn!("clipboard: {e}")).ok()?;
        Client::over(stream, on_event).map_err(|e| log::info!("clipboard: {e}")).ok()
    }

    fn over(stream: UnixStream, on_event: impl Fn(Event) + Send + 'static) -> io::Result<Arc<Client>> {
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            return Err(io::Error::last_os_error());
        }
        let client = Arc::new(Client { queue: Mutex::new(Vec::new()), wake: unsafe { OwnedFd::from_raw_fd(wake) } });
        let mut wire = Wire::new(stream);
        let device = wire.bind_device()?;
        let mut run = Run {
            wire,
            device,
            client: client.clone(),
            offers: HashMap::new(),
            current: None,
            sources: HashMap::new(),
            source_ids: HashSet::new(),
            given: 0,
            settled: 0,
            sync: None,
        };
        std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            if let Err(e) = run.run(&on_event) {
                log::warn!("clipboard: the connection ended: {e}");
            }
            // (a read still queued would wait for nothing)
            run.client.take_queue();
            on_event(Event::Lost);
        })?;
        Ok(client)
    }

    fn take_queue(&self) -> Vec<Command> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn send(&self, command: Command) {
        self.queue.lock().unwrap_or_else(|p| p.into_inner()).push(command);
        let one = 1u64;
        unsafe { libc::write(self.wake.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    /// Puts `data` on the clipboard, by type.
    pub(crate) fn offer(&self, generation: u32, data: Vec<(String, Vec<u8>)>) {
        self.send(Command::Offer(generation, data));
    }

    /// Empties the clipboard.
    pub(crate) fn clear(&self, generation: u32) {
        self.send(Command::Clear(generation));
    }

    /// What the program that holds the clipboard gives as `mime`. Waits for that program.
    pub(crate) fn read(&self, mime: &str) -> Option<Vec<u8>> {
        let (from, to) = pipe()?;
        self.send(Command::Receive(mime.to_string(), to));
        read_all(&from).map_err(|e| log::warn!("clipboard: {mime}: {e}")).ok().filter(|b| !b.is_empty())
    }
}

/// A pipe: where to read, where to write.
fn pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let [from, to] = ends.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    Some((from, to))
}

/// Everything that comes out of `from`, given up on when nothing comes for [`PATIENCE`].
pub(crate) fn read_all(from: &impl AsRawFd) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut part = vec![0u8; 64 << 10];
    loop {
        if poll(&[from.as_raw_fd()], PATIENCE.as_millis() as i32)?.is_none() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match unsafe { libc::read(from.as_raw_fd(), part.as_mut_ptr().cast(), part.len()) } {
            0 => return Ok(out),
            n if n > 0 => out.extend_from_slice(&part[..n as usize]),
            _ => {
                let e = io::Error::last_os_error();
                if !matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                    return Err(e);
                }
            }
        }
        if out.len() > MAX_READ {
            return Err(io::Error::other("too large"));
        }
    }
}

/// Which of `fds` have something to read (one bit each); `None` when none had within `ms` (-1: no limit).
fn poll(fds: &[RawFd], ms: i32) -> io::Result<Option<u32>> {
    let mut p: Vec<_> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    loop {
        match unsafe { libc::poll(p.as_mut_ptr(), p.len() as libc::nfds_t, ms) } {
            0 => return Ok(None),
            n if n > 0 => return Ok(Some(p.iter().enumerate().filter(|(_, p)| p.revents != 0).fold(0, |bits, (i, _)| bits | 1 << i))),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The wire: each message is the object's number, its length and opcode, then the arguments in 32-bit words
// ---------------------------------------------------------------------------------------------------------------------

struct Message {
    object: u32,
    opcode: u16,
    body: Vec<u8>,
}

impl Message {
    fn to(object: u32, opcode: u16) -> Message {
        Message { object, opcode, body: Vec::new() }
    }

    fn word(mut self, w: u32) -> Message {
        self.body.extend(w.to_ne_bytes());
        self
    }

    fn text(self, s: &str) -> Message {
        let mut m = self.word(s.len() as u32 + 1);
        m.body.extend(s.as_bytes());
        // (its closing zero, and zeros up to a whole word)
        m.body.resize(m.body.len() / 4 * 4 + 4, 0);
        m
    }

    fn bytes(&self) -> Vec<u8> {
        let size = self.body.len() as u32 + 8;
        [&self.object.to_ne_bytes()[..], &(size << 16 | u32::from(self.opcode)).to_ne_bytes(), &self.body].concat()
    }

    fn args(&self) -> Args<'_> {
        Args(&self.body)
    }
}

struct Args<'a>(&'a [u8]);

impl Args<'_> {
    fn word(&mut self) -> io::Result<u32> {
        let (word, rest) = self.0.split_first_chunk::<4>().ok_or(io::ErrorKind::InvalidData)?;
        self.0 = rest;
        Ok(u32::from_ne_bytes(*word))
    }

    fn text(&mut self) -> io::Result<String> {
        let len = self.word()? as usize;
        if len > self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let text = String::from_utf8_lossy(&self.0[..len.saturating_sub(1)]).into_owned();
        self.0 = &self.0[len.next_multiple_of(4).min(self.0.len())..];
        Ok(text)
    }
}

struct Wire {
    stream: UnixStream,
    buffer: Vec<u8>,
    fds: VecDeque<OwnedFd>,
    last_id: u32,
}

impl Wire {
    fn new(stream: UnixStream) -> Wire {
        Wire { stream, buffer: Vec::new(), fds: VecDeque::new(), last_id: REGISTRY }
    }

    /// A number for a new object. They are not used again, so an event for one that is gone is told from any other.
    fn new_id(&mut self) -> u32 {
        self.last_id += 1;
        self.last_id
    }

    fn send(&mut self, message: Message, mut fd: Option<&OwnedFd>) -> io::Result<()> {
        let message = message.bytes();
        let mut bytes = &message[..];
        // (words, so that the header in it is aligned)
        let mut control = [0u64; 4];
        while !bytes.is_empty() {
            let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut _, iov_len: bytes.len() };
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if let Some(fd) = fd {
                msg.msg_control = control.as_mut_ptr().cast();
                unsafe {
                    msg.msg_controllen = libc::CMSG_SPACE(4) as _;
                    let c = libc::CMSG_FIRSTHDR(&msg);
                    (*c).cmsg_level = libc::SOL_SOCKET;
                    (*c).cmsg_type = libc::SCM_RIGHTS;
                    (*c).cmsg_len = libc::CMSG_LEN(4) as _;
                    libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd.as_raw_fd());
                }
            }
            let n = unsafe { libc::sendmsg(self.stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            fd = None;
            bytes = &bytes[n as usize..];
        }
        Ok(())
    }

    /// Takes in what the compositor has sent (waits for the first of it).
    fn fill(&mut self) -> io::Result<()> {
        let mut part = [0u8; 4096];
        // (room for the 28 descriptors a Wayland library sends at most in one go)
        let mut control = [0u64; 32];
        let mut iov = libc::iovec { iov_base: part.as_mut_ptr().cast(), iov_len: part.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control) as _;
        let n = loop {
            let n = unsafe { libc::recvmsg(self.stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n >= 0 {
                break n as usize;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        };
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                    for i in 0..count {
                        self.fds.push_back(OwnedFd::from_raw_fd(libc::CMSG_DATA(c).cast::<RawFd>().add(i).read_unaligned()));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.buffer.extend(&part[..n]);
        Ok(())
    }

    /// The next whole message already taken in.
    fn next_raw(&mut self) -> io::Result<Option<Message>> {
        let mut head = Args(&self.buffer);
        let (Ok(object), Ok(second)) = (head.word(), head.word()) else { return Ok(None) };
        let size = (second >> 16) as usize;
        if size < 8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.buffer.len() < size {
            return Ok(None);
        }
        let body = self.buffer.drain(..size).skip(8).collect();
        Ok(Some(Message { object, opcode: second as u16, body }))
    }

    /// [`Wire::next_raw`], with the compositor's complaint as an error.
    fn next(&mut self) -> io::Result<Option<Message>> {
        let message = self.next_raw()?;
        if let Some(m) = message.as_ref().filter(|m| (m.object, m.opcode) == (DISPLAY, 0)) {
            let mut a = m.args();
            let (on, code, text) = (a.word()?, a.word()?, a.text()?);
            return Err(io::Error::other(format!("the compositor refused a message: {text} (object {on}, code {code})")));
        }
        Ok(message)
    }

    /// Finds the clipboard of the first seat and asks for its events.
    fn bind_device(&mut self) -> io::Result<Device> {
        self.stream.set_read_timeout(Some(PATIENCE))?;
        self.send(Message::to(DISPLAY, 1).word(REGISTRY), None)?;
        let done = self.new_id();
        self.send(Message::to(DISPLAY, 0).word(done), None)?;
        let (mut seat, mut ext, mut wlr) = (None, None, None);
        'listing: loop {
            while let Some(m) = self.next()? {
                match (m.object, m.opcode) {
                    (REGISTRY, 0) => {
                        let mut a = m.args();
                        let (name, interface) = (a.word()?, a.text()?);
                        match interface.as_str() {
                            "wl_seat" => seat = seat.or(Some(name)),
                            "ext_data_control_manager_v1" => ext = Some((name, interface)),
                            "zwlr_data_control_manager_v1" => wlr = Some((name, interface)),
                            _ => {}
                        }
                    }
                    (object, 0) if object == done => break 'listing,
                    _ => {}
                }
            }
            self.fill()?;
        }
        let (Some(seat), Some((manager, interface))) = (seat, ext.or(wlr)) else {
            return Err(io::Error::other("this compositor does not share its clipboard (no data-control protocol)"));
        };
        let seat = self.bind(seat, "wl_seat")?;
        let manager = self.bind(manager, &interface)?;
        let id = self.new_id();
        self.send(Message::to(manager, 1).word(id).word(seat), None)?;
        self.stream.set_read_timeout(None)?;
        Ok(Device { manager, id })
    }

    /// Version 1 of a global: the later ones add nothing used here.
    fn bind(&mut self, name: u32, interface: &str) -> io::Result<u32> {
        let id = self.new_id();
        self.send(Message::to(REGISTRY, 0).word(name).text(interface).word(1).word(id), None)?;
        Ok(id)
    }
}

struct Device {
    manager: u32,
    id: u32,
}

struct Run {
    wire: Wire,
    device: Device,
    client: Arc<Client>,
    /// What other programs offer: the types of each offer that has not been let go of.
    offers: HashMap<u32, Vec<String>>,
    current: Option<u32>,
    /// What was put on the clipboard here and has not been replaced yet.
    sources: HashMap<u32, Arc<Vec<(String, Vec<u8>)>>>,
    /// Every source the compositor may still name, also the ones let go of here: a paste asked of one brings a descriptor.
    source_ids: HashSet<u32>,
    /// The last command sent, and the last one known to be carried out.
    given: u32,
    settled: u32,
    /// The answer that says the last command was carried out.
    sync: Option<u32>,
}

impl Run {
    fn run(&mut self, on_event: &dyn Fn(Event)) -> io::Result<()> {
        loop {
            while let Some(m) = self.wire.next()? {
                self.message(m, on_event)?;
            }
            let ready = poll(&[self.wire.stream.as_raw_fd(), self.client.wake.as_raw_fd()], -1)?.unwrap_or(0);
            if ready & 2 != 0 {
                let mut count = 0u64;
                unsafe { libc::read(self.client.wake.as_raw_fd(), (&raw mut count).cast(), 8) };
                for command in self.client.take_queue() {
                    self.command(command)?;
                }
            }
            if ready & 1 != 0 {
                self.wire.fill()?;
            }
        }
    }

    fn command(&mut self, command: Command) -> io::Result<()> {
        let generation = match command {
            Command::Offer(generation, mut data) => {
                data.push((own_mark(generation), Vec::new()));
                let source = self.wire.new_id();
                self.source_ids.insert(source);
                self.wire.send(Message::to(self.device.manager, 0).word(source), None)?;
                for (mime, _) in &data {
                    self.wire.send(Message::to(source, 0).text(mime), None)?;
                }
                self.wire.send(Message::to(self.device.id, 0).word(source), None)?;
                self.sources.insert(source, Arc::new(data));
                generation
            }
            Command::Clear(generation) => {
                self.wire.send(Message::to(self.device.id, 0).word(0), None)?;
                for (source, _) in std::mem::take(&mut self.sources) {
                    self.wire.send(Message::to(source, 1), None)?;
                }
                generation
            }
            Command::Receive(mime, to) => {
                // (with nothing to ask, `to` is closed here and the reader finds it empty)
                return match self.current {
                    Some(offer) => self.wire.send(Message::to(offer, 0).text(&mime), Some(&to)),
                    None => Ok(()),
                };
            }
        };
        self.given = generation;
        let done = self.wire.new_id();
        self.sync = Some(done);
        self.wire.send(Message::to(DISPLAY, 0).word(done), None)
    }

    fn message(&mut self, m: Message, on_event: &dyn Fn(Event)) -> io::Result<()> {
        let mut a = m.args();
        let device = self.device.id;
        match (m.object, m.opcode) {
            (DISPLAY, 1) => {
                self.source_ids.remove(&a.word()?);
            }
            // (an offer is announced, then its types, then what it is for)
            (object, 0) if object == device => {
                self.offers.insert(a.word()?, Vec::new());
            }
            (object, 1) if object == device => {
                let offer = Some(a.word()?).filter(|&o| o != 0);
                if let Some(old) = std::mem::replace(&mut self.current, offer) {
                    self.let_go(old)?;
                }
                let types = offer.and_then(|o| self.offers.get(&o)).cloned().unwrap_or_default();
                let ours = types.contains(&own_mark(self.given));
                // (the answer to our own command: from here on, what comes is another program's)
                if ours || (types.is_empty() && self.sources.is_empty()) {
                    self.settled = self.given;
                }
                if !ours {
                    on_event(Event::Selection { after: self.settled, types });
                }
            }
            (object, 2) if object == device => return Err(io::Error::other("the seat is gone")),
            // the text selected with the mouse, which rustyfiles does not use
            (object, 3) if object == device => {
                let offer = a.word()?;
                self.let_go(offer)?;
            }
            (object, 0) if self.offers.contains_key(&object) => {
                let mime = a.text()?;
                self.offers.entry(object).or_default().push(mime);
            }
            (object, 0) if Some(object) == self.sync => {
                self.sync = None;
                self.settled = self.given;
            }
            // a program pastes
            (object, 0) if self.source_ids.contains(&object) => {
                let mime = a.text()?;
                let (Some(to), Some(data)) = (self.wire.fds.pop_front(), self.sources.get(&object).cloned()) else { return Ok(()) };
                // (on a thread of its own: a program that reads slowly must not hold the clipboard up)
                std::thread::spawn(move || {
                    if let Some((_, bytes)) = data.iter().find(|(t, _)| *t == mime) {
                        unsafe { libc::fcntl(to.as_raw_fd(), libc::F_SETFL, libc::fcntl(to.as_raw_fd(), libc::F_GETFL) & !libc::O_NONBLOCK) };
                        let _ = io::Write::write_all(&mut std::fs::File::from(to), bytes);
                    }
                });
            }
            // another copy replaced ours
            (object, 1) if self.sources.contains_key(&object) => {
                self.sources.remove(&object);
                self.wire.send(Message::to(object, 1), None)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn let_go(&mut self, offer: u32) -> io::Result<()> {
        if self.offers.remove(&offer).is_some() {
            self.wire.send(Message::to(offer, 1), None)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const A_MOMENT: Duration = Duration::from_secs(10);

    /// A compositor for one client: it says what a real one says, in the order one says it.
    struct Compositor {
        wire: Wire,
        device: u32,
    }

    impl Compositor {
        fn new(stream: UnixStream) -> Compositor {
            stream.set_read_timeout(Some(A_MOMENT)).unwrap();
            Compositor { wire: Wire::new(stream), device: 0 }
        }

        fn next(&mut self) -> Message {
            loop {
                if let Some(m) = self.wire.next_raw().unwrap() {
                    return m;
                }
                self.wire.fill().unwrap();
            }
        }

        fn say(&mut self, m: Message) {
            self.wire.send(m, None).unwrap();
        }

        /// Answers the listing of what there is, with `globals` under the names 1, 2, 3…
        fn list(&mut self, globals: &[&str]) {
            assert_eq!(self.next().opcode, 1, "the registry is asked for");
            let done = self.next().args().word().unwrap();
            for (i, interface) in globals.iter().enumerate() {
                self.say(Message::to(REGISTRY, 0).word(i as u32 + 1).text(interface).word(1));
            }
            self.say(Message::to(done, 0).word(0));
        }

        fn selection(&mut self, offer: u32, types: &[&str]) {
            self.say(Message::to(self.device, 0).word(offer));
            for t in types {
                self.say(Message::to(offer, 0).text(t));
            }
            self.say(Message::to(self.device, 1).word(offer));
        }

        /// Takes the messages of one `offer`: the source's number, its types and the sync that ends them.
        fn take_offer(&mut self) -> (u32, Vec<String>, u32) {
            let source = self.next().args().word().unwrap();
            let mut types = Vec::new();
            loop {
                let m = self.next();
                if m.object != source {
                    assert_eq!((m.object, m.opcode, m.args().word().unwrap()), (self.device, 0, source));
                    break;
                }
                types.push(m.args().text().unwrap());
            }
            let sync = self.next();
            assert_eq!((sync.object, sync.opcode), (DISPLAY, 0));
            (source, types, sync.args().word().unwrap())
        }
    }

    fn connected(manager: &'static str) -> (Arc<Client>, Compositor, mpsc::Receiver<Event>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut c = Compositor::new(theirs);
            c.list(&["wl_compositor", "wl_seat", manager]);
            assert_eq!([c.next(), c.next()].map(|m| m.args().word().unwrap()), [2, 3], "the seat and the manager are bound");
            c.device = c.next().args().word().unwrap();
            c
        });
        let (tx, rx) = mpsc::channel();
        let client = Client::over(ours, move |e| drop(tx.send(e))).unwrap();
        (client, server.join().unwrap(), rx)
    }

    fn selection(rx: &mpsc::Receiver<Event>) -> (u32, Vec<String>) {
        match rx.recv_timeout(A_MOMENT).unwrap() {
            Event::Selection { after, types } => (after, types),
            Event::Lost => panic!("the connection ended"),
        }
    }

    #[test]
    fn another_programs_copy_is_told_and_read() {
        for manager in ["ext_data_control_manager_v1", "zwlr_data_control_manager_v1"] {
            let (client, mut c, rx) = connected(manager);
            c.selection(0xff00_0000, &["text/uri-list", "text/plain"]);
            assert_eq!(selection(&rx), (0, vec!["text/uri-list".to_string(), "text/plain".into()]));

            let reader = std::thread::spawn({
                let client = client.clone();
                move || client.read("text/uri-list")
            });
            let ask = c.next();
            assert_eq!((ask.object, ask.opcode, ask.args().text().unwrap().as_str()), (0xff00_0000, 0, "text/uri-list"));
            let big = vec![b'x'; 300 << 10];
            io::Write::write_all(&mut std::fs::File::from(c.wire.fds.pop_front().unwrap()), &big).unwrap();
            assert_eq!(reader.join().unwrap(), Some(big));

            c.say(Message::to(c.device, 1).word(0));
            assert_eq!(selection(&rx), (0, vec![]), "emptied");
            assert_eq!(client.read("text/plain"), None, "with nothing to read there is no wait");
            drop(c);
            assert!(matches!(rx.recv_timeout(A_MOMENT).unwrap(), Event::Lost));
        }
    }

    #[test]
    fn our_files_are_given_out_until_another_copy_replaces_them() {
        let (client, mut c, rx) = connected("ext_data_control_manager_v1");
        let big = vec![b'y'; 200 << 10];
        client.offer(1, vec![("text/uri-list".into(), big.clone())]);
        let (source, types, sync) = c.take_offer();
        assert_eq!(types, ["text/uri-list".to_string(), own_mark(1)]);

        // what was copied before ours is old news; ours coming back is no news at all
        c.selection(0xff00_0000, &["text/plain"]);
        assert_eq!(selection(&rx), (0, vec!["text/plain".to_string()]));
        c.selection(0xff00_0001, &["text/uri-list", &own_mark(1)]);
        c.say(Message::to(sync, 0).word(0));

        let (from, to) = pipe().unwrap();
        c.wire.send(Message::to(source, 0).text("text/uri-list"), Some(&to)).unwrap();
        drop(to);
        assert_eq!(read_all(&from).unwrap(), big);

        c.say(Message::to(source, 1));
        c.selection(0xff00_0002, &["image/png"]);
        assert_eq!(selection(&rx), (1, vec!["image/png".to_string()]), "copied after ours");
    }

    #[test]
    fn emptying_the_clipboard_is_not_taken_for_another_programs_copy() {
        let (client, mut c, rx) = connected("ext_data_control_manager_v1");
        client.offer(1, vec![("text/uri-list".into(), Vec::new())]);
        let (source, _, _) = c.take_offer();
        client.clear(2);
        let m = c.next();
        assert_eq!((m.object, m.opcode, m.args().word().unwrap()), (c.device, 0, 0));
        let m = c.next();
        assert_eq!((m.object, m.opcode), (source, 1), "the source is let go of");
        c.say(Message::to(c.device, 1).word(0));
        assert_eq!(selection(&rx), (2, vec![]));
    }

    #[test]
    fn a_compositor_without_the_protocol_is_recognized() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut c = Compositor::new(theirs);
            c.list(&["wl_compositor", "wl_seat"]);
            c
        });
        assert!(Client::over(ours, |_| {}).is_err());
        server.join().unwrap();
    }
}
