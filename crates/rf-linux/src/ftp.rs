//! FTP browsing and transfers on Linux: FTP itself, spoken over std's sockets (on Windows WinINet speaks it; what the app asks
//! for is the same, and so are the names here). Locations are `ftp://[user[:pass]@]host[:port]/path` strings; inside the app they
//! travel as `PathBuf`s. Passive mode only and no encryption, as on Windows. Blocking: call off the UI thread.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rf_core::{Entry, EntryKind};

/// FTP's own port.
const FTP_PORT: u16 = 21;
/// How long a server gets to take the connection, and to answer or send the next piece of a file.
const CONNECT_WAIT: Duration = Duration::from_secs(15);
const ANSWER_WAIT: Duration = Duration::from_secs(60);
/// How much a transfer reads and writes at a time.
const BLOCK: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpUrl {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub pass: Option<String>,
    /// Always starts with '/', no trailing '/' except for the root.
    pub path: String,
}

pub fn is_ftp(p: &Path) -> bool {
    // byte-safe: never slice inside a multi-byte character
    p.to_str().is_some_and(|s| s.len() > 6 && s.as_bytes()[..6].eq_ignore_ascii_case(b"ftp://"))
}

/// An FTP or SFTP server's location: one that is not on this computer's disks, whose items the system's file calls cannot reach.
pub fn is_remote(p: &Path) -> bool {
    is_ftp(p) || crate::sftp::is_sftp(p)
}

impl FtpUrl {
    pub fn parse(s: &str) -> Option<FtpUrl> {
        let s = s.replace('\\', "/");
        let rest = s.get(..6).filter(|p| p.eq_ignore_ascii_case("ftp://")).map(|_| &s[6..])?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (cred, hostport) = match authority.rfind('@') {
            Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
            None => (None, authority),
        };
        let (user, pass) = match cred {
            Some(c) => match c.split_once(':') {
                Some((u, p)) => (Some(u.to_string()), Some(p.to_string())),
                None => (Some(c.to_string()), None),
            },
            None => (None, None),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            // (the colons inside "[::1]" are the address's own)
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() && !p.contains(']') => (h, p.parse().ok()?),
            _ => (hostport, FTP_PORT),
        };
        if host.is_empty() {
            return None;
        }
        let mut path = path.replace("//", "/");
        while path.len() > 1 && path.ends_with('/') {
            path.pop();
        }
        Some(FtpUrl { host: host.to_string(), port, user, pass, path })
    }
}

/// A name and a password.
type Login = (String, String);

/// What an address says about signing in: its server, and the name and password in it.
type Key = (String, u16, Option<String>, Option<String>);

/// Logins the user typed ([`set_login`]), until the program closes; never written anywhere. Every operation opens a connection of its
/// own, so one that were forgotten after the listing would be asked for again by each download.
fn logins() -> &'static Mutex<HashMap<Key, Login>> {
    static LOGINS: OnceLock<Mutex<HashMap<Key, Login>>> = OnceLock::new();
    LOGINS.get_or_init(Default::default)
}

impl FtpUrl {
    /// The whole login of the address, so that one typed again with another password is tried as typed.
    fn key(&self) -> Key {
        (self.host.to_ascii_lowercase(), self.port, self.user.clone(), self.pass.clone())
    }

    /// `host`, or `host:port` when it is not FTP's own port.
    fn server(&self) -> String {
        if self.port == FTP_PORT { self.host.clone() } else { format!("{}:{}", self.host, self.port) }
    }
}

/// Signs in with `user` and `password` from now on, wherever `url`'s server is used with the login `url` has (or lacks).
pub fn set_login(url: &str, user: String, password: String) {
    if let Some(u) = FtpUrl::parse(url) {
        logins().lock().unwrap().insert(u.key(), (user, password));
    }
}

/// A server wants a login before its folder can be listed (issues 2149, 4785). Carried in the listing's error text, as an SFTP
/// server's question is; the address stays out of it, for it can hold a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub url: String,
    pub server: String,
    /// The name in the address: only the password is asked for.
    pub user: Option<String>,
    /// The server's answer to a password that was sent, when there was one.
    pub refused: Option<String>,
}

const MARK: &str = "\u{1}ftp:";

impl Question {
    /// The question the error text of the listing of `url` carries, if it carries one.
    pub fn decode(error: &str, url: &str) -> Option<Question> {
        let refused = match error.strip_prefix(MARK)?.split_once('\n')? {
            ("wrong", answer) => Some(answer.to_string()),
            _ => None,
        };
        let u = FtpUrl::parse(url)?;
        Some(Question { url: url.to_string(), server: u.server(), user: u.user, refused })
    }
}

/// What a server said to a command: the three digits and every line of the answer.
#[derive(Debug, Clone)]
struct Reply {
    code: u16,
    text: String,
}

impl Reply {
    /// 2xx: done.
    fn ok(&self) -> bool {
        self.code / 100 == 2
    }

    /// The last line, short and without control characters: it is shown to the user.
    fn last(&self) -> String {
        let last = self.text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default();
        last.chars().filter(|c| !c.is_control()).take(200).collect()
    }
}

/// The step that failed and the server's own words for why.
fn refused(what: &str, r: &Reply) -> std::io::Error {
    std::io::Error::other(format!("{what}: {}", r.last()))
}

/// Why a socket call failed, in the words the Windows build has for the same reasons.
fn describe(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::TimedOut | K::WouldBlock => crate::tr::tr("zaman aşımı").to_string(),
        K::ConnectionRefused | K::HostUnreachable | K::NetworkUnreachable => crate::tr::tr("sunucuya bağlanılamadı").to_string(),
        K::UnexpectedEof | K::BrokenPipe | K::ConnectionAborted => crate::tr::tr("bağlantı kesildi").to_string(),
        K::ConnectionReset => crate::tr::tr("bağlantı sunucu tarafından sıfırlandı").to_string(),
        _ => e.to_string(),
    }
}

fn named(what: &str, e: std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{what}: {}", describe(&e)))
}

/// The control connection of one operation.
struct Conn {
    r: BufReader<TcpStream>,
    /// What FEAT listed, in capitals (empty for a server without FEAT); asked the first time it matters.
    feats: OnceCell<String>,
    /// EPSV was refused once: PASV from then on.
    no_epsv: bool,
}

/// The longest answer line and the most lines of one answer that are read: a server cannot make us keep what it sends for ever.
const MAX_LINE: u64 = 16 * 1024;
const MAX_LINES: usize = 2000;

impl Conn {
    /// One answer: a line "ddd text", or the lines from "ddd-text" to the next line that starts with "ddd ".
    fn reply(&mut self) -> std::io::Result<Reply> {
        let mut text = String::new();
        let mut code = None;
        for _ in 0..MAX_LINES {
            let mut line = Vec::new();
            if (&mut self.r).take(MAX_LINE).read_until(b'\n', &mut line)? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            text.push_str(line);
            text.push('\n');
            let b = line.as_bytes();
            let this = (b.len() >= 3 && b[..3].iter().all(u8::is_ascii_digit)).then(|| line[..3].parse::<u16>().unwrap_or(0));
            match (code, this) {
                // the first line names the code; "ddd-" opens an answer of several lines
                (None, Some(c)) if b.get(3) == Some(&b'-') => code = Some(c),
                (None, Some(c)) => return Ok(Reply { code: c, text }),
                (None, None) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("FTP: {line}"))),
                (Some(c), Some(t)) if c == t && b.get(3) != Some(&b'-') => return Ok(Reply { code: c, text }),
                _ => {}
            }
        }
        Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "FTP: the answer does not end"))
    }

    /// The first answer that is not "wait" (1xx).
    fn final_reply(&mut self) -> std::io::Result<Reply> {
        loop {
            let r = self.reply()?;
            if r.code / 100 != 1 {
                return Ok(r);
            }
        }
    }

    /// Sends `verb arg` and reads the answer. A name with a line break in it would be a second command: it is never sent.
    fn cmd(&mut self, verb: &str, arg: &str) -> std::io::Result<Reply> {
        if arg.contains(['\r', '\n', '\0']) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, crate::tr::tr("sunucu bu addaki karakterleri desteklemiyor")));
        }
        let line = if arg.is_empty() { format!("{verb}\r\n") } else { format!("{verb} {arg}\r\n") };
        self.r.get_mut().write_all(line.as_bytes())?;
        self.reply()
    }

    fn feats(&mut self) -> &str {
        if self.feats.get().is_none() {
            let text = match self.cmd("FEAT", "") {
                Ok(r) if r.code == 211 => r.text.to_ascii_uppercase(),
                _ => String::new(),
            };
            let _ = self.feats.set(text);
        }
        self.feats.get().map_or("", String::as_str)
    }

    /// Whether FEAT lists `name` (a line of its own that starts with it).
    fn has(&mut self, name: &str) -> bool {
        self.feats().lines().any(|l| l.trim().split([' ', ';']).next() == Some(name))
    }

    /// A data connection in passive mode. The server names a port; the address is always the one the control connection reached
    /// (one behind address translation names its inner address, and a hostile one could name a third computer's).
    fn data(&mut self) -> std::io::Result<TcpStream> {
        let peer = self.r.get_ref().peer_addr()?.ip();
        let port = self.passive_port(peer)?;
        let s = TcpStream::connect_timeout(&SocketAddr::new(peer, port), CONNECT_WAIT)?;
        s.set_read_timeout(Some(ANSWER_WAIT))?;
        s.set_write_timeout(Some(ANSWER_WAIT))?;
        Ok(s)
    }

    fn passive_port(&mut self, peer: IpAddr) -> std::io::Result<u16> {
        // EPSV first: it names a port alone, and it is the only one over IPv6. PASV for servers that do not know it.
        if !self.no_epsv {
            let r = self.cmd("EPSV", "")?;
            match epsv_port(&r.text).filter(|_| r.code == 229) {
                Some(port) => return Ok(port),
                None => self.no_epsv = true,
            }
        }
        if peer.is_ipv6() {
            return Err(std::io::Error::other("FTP: EPSV"));
        }
        let r = self.cmd("PASV", "")?;
        pasv_port(&r.text).filter(|_| r.code == 227).ok_or_else(|| refused("PASV", &r))
    }

    /// Starts `verb arg` on a data connection: the connection when the server says the data follows (1xx), else its refusal.
    fn start(&mut self, verb: &str, arg: &str) -> std::io::Result<Result<TcpStream, Reply>> {
        let data = self.data()?;
        let r = self.cmd(verb, arg)?;
        Ok(if r.code / 100 == 1 { Ok(data) } else { Err(r) })
    }

    /// Everything `verb arg` sends over a data connection (a listing), or the server's refusal.
    fn read_all(&mut self, verb: &str, arg: &str) -> std::io::Result<Result<Vec<u8>, Reply>> {
        let mut data = match self.start(verb, arg)? {
            Ok(d) => d,
            Err(r) => return Ok(Err(r)),
        };
        let mut out = Vec::new();
        data.read_to_end(&mut out)?;
        drop(data);
        let end = self.final_reply()?;
        Ok(if end.ok() { Ok(out) } else { Err(end) })
    }
}

/// The port in EPSV's answer: "229 Entering Extended Passive Mode (|||6446|)". The three marks before it are one character, any.
fn epsv_port(text: &str) -> Option<u16> {
    let inner = text.rsplit_once('(')?.1.split_once(')')?.0;
    let d = inner.chars().next()?;
    let mut parts = inner.split(d);
    (parts.next()? == "" && parts.next()? == "" && parts.next()? == "").then_some(())?;
    parts.next()?.parse().ok().filter(|p| *p != 0)
}

/// The port in PASV's answer: "227 Entering Passive Mode (192,168,1,2,19,137)" is 19 × 256 + 137. The address before it is not used.
fn pasv_port(text: &str) -> Option<u16> {
    // (after the code: the six numbers are the first run of digits and commas that has five commas)
    let body = text.get(3..)?;
    let run = body.split(|c: char| !c.is_ascii_digit() && c != ',').find(|run| run.matches(',').count() == 5)?;
    let n: Vec<u16> = run.split(',').map(|p| p.parse::<u8>().map(u16::from)).collect::<Result<_, _>>().ok()?;
    Some(n[4] * 256 + n[5]).filter(|p| *p != 0)
}

/// Why there is no connection.
enum Refused {
    /// The server answered no. `login`: it wants a login, or another one than it was given.
    Server { answer: String, login: bool, error: std::io::Error },
    Other(std::io::Error),
}

impl From<Refused> for std::io::Error {
    fn from(r: Refused) -> Self {
        match r {
            Refused::Server { error, .. } | Refused::Other(error) => error,
        }
    }
}

/// Whether a server that answered a login with `code` wants another login. One that is full or closing says 421; an anonymous
/// login that is not let in is told so with the codes a wrong password gets.
fn wants_login(code: u16, anonymous: bool) -> bool {
    code != 421 && (!anonymous || matches!(code, 530 | 430 | 332 | 532))
}

fn connect(u: &FtpUrl) -> std::io::Result<Conn> {
    Ok(sign_in(u, logins().lock().unwrap().get(&u.key()).cloned())?)
}

/// The socket to `u`'s server: each address its name has is tried in turn.
fn open(u: &FtpUrl) -> std::io::Result<TcpStream> {
    let host = u.host.trim_start_matches('[').trim_end_matches(']');
    let addrs = (host, u.port).to_socket_addrs().map_err(|_| std::io::Error::other(crate::tr::tr("sunucu adı çözülemedi")))?;
    let mut last = std::io::Error::other(crate::tr::tr("sunucu adı çözülemedi"));
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_WAIT) {
            Ok(s) => {
                s.set_read_timeout(Some(ANSWER_WAIT))?;
                s.set_write_timeout(Some(ANSWER_WAIT))?;
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = std::io::Error::other(describe(&e)),
        }
    }
    Err(last)
}

/// [`connect`] with the login the user typed, or without one with the address's.
fn sign_in(u: &FtpUrl, typed: Option<Login>) -> Result<Conn, Refused> {
    let what = crate::tr::tr("FTP bağlantısı");
    let other = |e: std::io::Error| Refused::Other(named(what, e));
    let no = |r: &Reply, login: bool| Refused::Server { answer: r.last(), login, error: refused(what, r) };
    let mut c = Conn { r: BufReader::new(open(u).map_err(other)?), feats: OnceCell::new(), no_epsv: false };
    let hello = c.final_reply().map_err(other)?;
    if !hello.ok() {
        return Err(no(&hello, false));
    }
    let (user, pass) = match &typed {
        Some((user, pass)) => (Some(user.as_str()), Some(pass.as_str())),
        None => (u.user.as_deref(), u.pass.as_deref()),
    };
    let anonymous = user.is_none();
    let mut r = c.cmd("USER", user.unwrap_or("anonymous")).map_err(other)?;
    if r.code == 331 {
        r = c.cmd("PASS", pass.unwrap_or(if anonymous { "anonymous@" } else { "" })).map_err(other)?;
    }
    if !r.ok() {
        return Err(no(&r, wants_login(r.code, anonymous)));
    }
    // names in UTF-8 where the server can be told so (one that does not know the command refuses it, and takes the bytes as they are),
    // and files byte for byte
    if c.has("UTF8") {
        let _ = c.cmd("OPTS", "UTF8 ON").map_err(other)?;
    }
    let binary = c.cmd("TYPE", "I").map_err(other)?;
    if !binary.ok() {
        return Err(no(&binary, false));
    }
    Ok(c)
}

/// Lists a remote directory.
pub fn list(url: &str) -> std::io::Result<Vec<Entry>> {
    let u = parsed(url)?;
    let mut conn = connect(&u)?;
    list_on(&mut conn, &u.path)
}

/// [`list`] for a folder on show: the error is a [`Question`] when the server wants a login.
pub fn list_or_ask(url: &str) -> std::io::Result<Vec<Entry>> {
    let u = parsed(url)?;
    let typed = logins().lock().unwrap().get(&u.key()).cloned();
    match sign_in(&u, typed.clone()) {
        Ok(mut conn) => list_on(&mut conn, &u.path),
        Err(Refused::Server { answer, login, error }) => {
            // A busy server refused the connection, not the login the next download needs (issue 6438).
            if answer.starts_with("421") {
                return Err(error);
            }
            // a refused login is not tried again (unless another folder's question was answered meanwhile): a server may turn a name
            // away without asking for its password, and the next refresh has to ask for another
            let mut kept = logins().lock().unwrap();
            if typed.is_some() && kept.get(&u.key()) == typed.as_ref() {
                kept.remove(&u.key());
            }
            if !login {
                return Err(error);
            }
            let sent = typed.is_some() || u.pass.as_ref().is_some_and(|p| !p.is_empty());
            Err(std::io::Error::other(format!("{MARK}{}\n{answer}", if sent { "wrong" } else { "ask" })))
        }
        Err(e) => Err(e.into()),
    }
}

fn parsed(url: &str) -> std::io::Result<FtpUrl> {
    FtpUrl::parse(url).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, crate::tr::tr("geçersiz FTP adresi")))
}

/// `name` inside the remote directory `dir` (a path on the server).
fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

/// The address of `name` inside the directory at `dir_url`, with slashes whatever `dir_url` had.
pub fn child_url(dir_url: &str, name: &str) -> String {
    format!("{}/{name}", dir_url.replace('\\', "/").trim_end_matches('/'))
}

/// Deletes `url`: a file, or a directory with all it holds.
///
/// Only what the listing said is a directory is emptied: a server that answers a file's listing with its folder's must not have the
/// file's neighbours deleted.
pub fn delete(url: &str, is_dir: bool) -> std::io::Result<()> {
    let u = parsed(url)?;
    let mut conn = connect(&u)?;
    delete_on(&mut conn, &u.path, is_dir, 0)
}

fn delete_on(conn: &mut Conn, path: &str, is_dir: bool, depth: u32) -> std::io::Result<()> {
    let what = crate::tr::tr("FTP silme");
    if !is_dir {
        let r = conn.cmd("DELE", path).map_err(|e| named(what, e))?;
        return if r.ok() { Ok(()) } else { Err(refused(what, &r)) };
    }
    // emptied first (the listing is read whole before anything is deleted)
    if depth > 64 {
        return Err(std::io::Error::other(crate::tr::tr("FTP silme: klasörler çok derin")));
    }
    for e in list_on(conn, path)? {
        // (a link is taken away, never followed: what it points at is not in this folder)
        delete_on(conn, &join(path, &e.name), e.is_dir() && !e.link, depth + 1)?;
    }
    let r = conn.cmd("RMD", path).map_err(|e| named(what, e))?;
    if r.ok() { Ok(()) } else { Err(refused(what, &r)) }
}

/// Renames `url` to `new_name` in the same directory.
pub fn rename(url: &str, new_name: &str) -> std::io::Result<()> {
    let what = crate::tr::tr("FTP yeniden adlandırma");
    let u = parsed(url)?;
    let mut conn = connect(&u)?;
    let parent = u.path.rsplit_once('/').map_or("/", |(p, _)| if p.is_empty() { "/" } else { p }).to_string();
    let from = conn.cmd("RNFR", &u.path).map_err(|e| named(what, e))?;
    if from.code != 350 {
        return Err(refused(what, &from));
    }
    let to = conn.cmd("RNTO", &join(&parent, new_name)).map_err(|e| named(what, e))?;
    if to.ok() { Ok(()) } else { Err(refused(what, &to)) }
}

/// Makes the directory `name` inside `dir_url`.
pub fn make_dir(dir_url: &str, name: &str) -> std::io::Result<()> {
    let what = crate::tr::tr("FTP klasör oluşturma");
    let u = parsed(dir_url)?;
    let mut conn = connect(&u)?;
    let r = conn.cmd("MKD", &join(&u.path, name)).map_err(|e| named(what, e))?;
    if r.ok() { Ok(()) } else { Err(refused(what, &r)) }
}

/// Whether the remote directory `dir_url` holds a directory `name` that can be entered.
fn is_dir(dir_url: &str, name: &str) -> bool {
    let Ok(u) = parsed(dir_url) else { return false };
    let Ok(mut conn) = connect(&u) else { return false };
    conn.cmd("CWD", &join(&u.path, name)).is_ok_and(|r| r.ok())
}

// A second name on the server can be the item an earlier one of the same cut already wrote (#1716). Check the actual destination.
fn download_target(dir: &Path, name: &str) -> std::io::Result<std::path::PathBuf> {
    if !crate::sftp::local_name_ok(name) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("unsafe FTP entry name: {name:?}")));
    }
    let local = dir.join(name);
    match local.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(local),
        Err(e) => Err(e),
        Ok(_) => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{name}: an item of this name is already there"))),
    }
}

/// Downloads `url` into the local folder `dest_dir` under its own name: a file, or a directory with all it holds. Returns what was made.
pub fn download_into(url: &str, is_dir: bool, dest_dir: &Path) -> std::io::Result<std::path::PathBuf> {
    download_checked(url, is_dir, dest_dir).map(|f| f.path)
}

pub(crate) fn download_checked(url: &str, is_dir: bool, dest_dir: &Path) -> std::io::Result<crate::sftp::Fetched> {
    let u = parsed(url)?;
    crate::fileops::refuse_look_alike(dest_dir).map_err(std::io::Error::other)?;
    let raw_name = u.path.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("ftp");
    let local = download_target(dest_dir, raw_name)?;
    let mut conn = connect(&u)?;
    let mut left_out = Vec::new();
    fetch(&mut conn, &u.path, is_dir, &local, 0, &mut left_out)?;
    Ok(crate::sftp::Fetched { path: local, left_out })
}

fn fetch(conn: &mut Conn, path: &str, is_dir: bool, local: &Path, depth: u32, left_out: &mut Vec<String>) -> std::io::Result<()> {
    if !is_dir {
        return get_file(conn, path, local);
    }
    if depth > 64 {
        return Err(std::io::Error::other(crate::tr::tr("FTP indirme: klasörler çok derin")));
    }
    std::fs::create_dir_all(local)?;
    for e in list_on(conn, path)? {
        let inner = join(path, &e.name);
        // A link to a folder can lead back into this one, or out of it: it is left on the server, and a cut keeps the folder there.
        if e.link && e.is_dir() {
            log::warn!("ftp download: left out the link {:?} in {path}", e.name);
            left_out.push(inner);
            continue;
        }
        match download_target(local, &e.name) {
            Ok(to) => fetch(conn, &inner, e.is_dir(), &to, depth + 1, left_out)?,
            // Keep copying siblings, but a cut must not delete this folder on the server (#223).
            Err(err) if matches!(err.kind(), std::io::ErrorKind::InvalidInput | std::io::ErrorKind::AlreadyExists) => {
                log::warn!("ftp download: left out {:?} in {path}", e.name);
                left_out.push(inner);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Uploads the local file or folder `local` into the remote directory `dir_url` (a folder with all it holds; one that is already
/// there is written into).
pub fn upload_tree(local: &Path, dir_url: &str) -> std::io::Result<()> {
    let name = local.file_name().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, crate::tr::tr("dosya adı yok")))?.to_string_lossy().into_owned();
    upload_tree_as(local, dir_url, &name)
}

/// [`upload_tree`] under the name `name` (a copy kept beside an item of the same name: "name (2).txt").
pub fn upload_tree_as(local: &Path, dir_url: &str, name: &str) -> std::io::Result<()> {
    let mut skipped = crate::sftp::SkippedLinks::default();
    put_tree(local, dir_url, name, &mut skipped, 0)?;
    skipped.finish()
}

fn put_tree(local: &Path, dir_url: &str, name: &str, skipped: &mut crate::sftp::SkippedLinks, depth: u32) -> std::io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("FTP upload: {name}: not a name in one folder")));
    }
    if !local.is_dir() {
        return upload_as(local, dir_url, name);
    }
    if depth > 64 {
        return Err(std::io::Error::other("FTP upload: folders too deep"));
    }
    if let Err(e) = make_dir(dir_url, name) {
        // (already there: written into. Anything else is a failure at once: an empty folder has no file whose upload would fail, and a
        // move then deleted the folder here)
        if !is_dir(dir_url, name) {
            return Err(e);
        }
        log::debug!("ftp mkdir {name}: {e}");
    }
    let inner = child_url(dir_url, name);
    for e in std::fs::read_dir(local)? {
        let e = e?;
        if skipped.include(&e)? {
            put_tree(&e.path(), &inner, &e.file_name().to_string_lossy(), skipped, depth + 1)?;
        }
    }
    Ok(())
}

/// The items of the folder at `path`: through MLSD where the server has it (one item a line, with facts that need no guessing),
/// else LIST's text, which is what `ls -l` or DOS's `dir` prints.
fn list_on(conn: &mut Conn, path: &str) -> std::io::Result<Vec<Entry>> {
    let error = |why: String| std::io::Error::other(crate::tr::tr("FTP listeleme: {error}").replace("{error}", &why));
    let io = |e: std::io::Error| error(describe(&e));
    let mut out = None;
    if conn.has("MLST") || conn.has("MLSD") {
        match conn.read_all("MLSD", path).map_err(io)? {
            Ok(raw) => out = Some(String::from_utf8_lossy(&raw).lines().filter_map(mlsd_entry).collect::<Vec<_>>()),
            // (a server that lists the command and does not have it: LIST below; any other refusal is the folder's)
            Err(r) if matches!(r.code, 500 | 502 | 504) => {}
            Err(r) => return Err(error(r.last())),
        }
    }
    let mut out = match out {
        Some(v) => v,
        None => {
            // The folder is entered first, and listed without a name: a name with a space in it is read by many servers as two
            // (issue 3243), and one that is a file's would be answered with the file.
            let cd = conn.cmd("CWD", path).map_err(io)?;
            if !cd.ok() {
                return Err(error(cd.last()));
            }
            match conn.read_all("LIST", "").map_err(io)? {
                Ok(raw) => {
                    let now = chrono::Utc::now().naive_utc();
                    String::from_utf8_lossy(&raw).lines().filter_map(|l| list_entry(l, now)).collect()
                }
                // (some servers answer an empty folder with "no files found", not with an empty list)
                Err(r) if matches!(r.code, 450 | 550) => Vec::new(),
                Err(r) => return Err(error(r.last())),
            }
        }
    };
    // What a link points at is not in the listing: it is a folder if it can be entered.
    for e in out.iter_mut().filter(|e| e.link) {
        if conn.cmd("CWD", &join(path, &e.name)).map_err(io)?.ok() {
            *e = Entry { link: true, ..entry(&e.name, true, 0, e.modified_ms) };
        }
    }
    Ok(out)
}

/// An entry as the folder view shows it; names starting with a dot are hidden, as Unix keeps them.
fn entry(name: &str, dir: bool, size: u64, modified_ms: i64) -> Entry {
    const HIDDEN: u32 = 0x2;
    const DIRECTORY: u32 = 0x10;
    let attrs = if dir { DIRECTORY } else { 0 } | if name.starts_with('.') { HIDDEN } else { 0 };
    Entry::new(name, if dir { EntryKind::Dir } else { EntryKind::File }, if dir { 0 } else { size }, modified_ms, 0, attrs)
}

/// Whether a listing's name is an item of the folder: not the folder itself, the one above, or a path.
fn item_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

fn unix_ms(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<i64> {
    Some(chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, min, sec)?.and_utc().timestamp_millis())
}

/// One line of MLSD: "type=file;size=1234;modify=20240131120000; the name". The folder itself and its parent are left out.
fn mlsd_entry(line: &str) -> Option<Entry> {
    let (facts, name) = line.trim_end_matches('\r').split_once(' ')?;
    if !item_name(name) {
        return None;
    }
    let (mut kind, mut size, mut modified) = (String::new(), 0u64, 0i64);
    for fact in facts.split(';') {
        let Some((key, value)) = fact.split_once('=') else { continue };
        match key.to_ascii_lowercase().as_str() {
            "type" => kind = value.to_ascii_lowercase(),
            "size" => size = value.parse().unwrap_or(0),
            // YYYYMMDDHHMMSS[.sss], in UTC
            "modify" if value.len() >= 14 && value.is_char_boundary(14) => {
                let n = |from: usize, to: usize| value.get(from..to).and_then(|d| d.parse::<u32>().ok());
                modified = (|| unix_ms(n(0, 4)? as i32, n(4, 6)?, n(6, 8)?, n(8, 10)?, n(10, 12)?, n(12, 14)?))().unwrap_or(0);
            }
            _ => {}
        }
    }
    match kind.as_str() {
        "cdir" | "pdir" => None,
        "dir" => Some(entry(name, true, 0, modified)),
        // "OS.unix=slink:/target" or "OS.unix=symlink": a file until the listing has tried to enter it
        k if k.starts_with("os.unix=slink") || k.starts_with("os.unix=symlink") => Some(Entry { link: true, ..entry(name, false, size, modified) }),
        _ => Some(entry(name, false, size, modified)),
    }
}

/// One line of LIST, in either of the two forms servers print.
fn list_entry(line: &str, now: chrono::NaiveDateTime) -> Option<Entry> {
    let line = line.trim_end_matches('\r');
    if line.as_bytes().first().is_some_and(u8::is_ascii_digit) { dos_entry(line) } else { unix_entry(line, now) }
}

/// `ls -l`'s line: "drwxr-xr-x 2 owner group 4096 Jan  5 12:34 a name". The columns before the size differ between servers (some
/// have no group, some an owner with a space), so the date is found first: a month, a day, and a time or a year. The size is the
/// word before it and the name everything after it.
fn unix_entry(line: &str, now: chrono::NaiveDateTime) -> Option<Entry> {
    use chrono::Datelike;
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let kind = *line.as_bytes().first()?;
    if !matches!(kind, b'-' | b'd' | b'l' | b'b' | b'c' | b'p' | b's') {
        return None;
    }
    // (word, where it ends in the line)
    let mut words = Vec::new();
    let mut at = 0;
    for w in line.split(' ') {
        if !w.is_empty() {
            words.push((w, at + w.len()));
        }
        at += w.len() + 1;
    }
    let (i, month) = words.iter().enumerate().skip(2).find_map(|(i, (w, _))| {
        let m = MONTHS.iter().position(|m| w.eq_ignore_ascii_case(m))?;
        // (a month's name can be an owner's too: it is the date only before a day and a time or a year)
        let day_ok = words.get(i + 1).and_then(|(d, _)| d.parse::<u32>().ok()).is_some_and(|d| (1..=31).contains(&d));
        (day_ok && words.get(i + 2).is_some() && words.get(i + 3).is_some()).then_some((i, m as u32 + 1))
    })?;
    let day: u32 = words[i + 1].0.parse().ok()?;
    let (when, when_end) = words[i + 2];
    let modified = match when.split_once(':') {
        // no year: the last time this day and hour came, which is this year unless that is still ahead
        Some((h, m)) => {
            let (h, m) = (h.parse().ok()?, m.parse().ok()?);
            let this = unix_ms(now.year(), month, day, h, m, 0);
            let ahead = this.is_some_and(|t| t > now.and_utc().timestamp_millis() + 24 * 3_600_000);
            if ahead || this.is_none() { unix_ms(now.year() - 1, month, day, h, m, 0) } else { this }
        }
        None => unix_ms(when.parse().ok()?, month, day, 0, 0, 0),
    }
    .unwrap_or(0);
    let size = words[i - 1].0.parse().unwrap_or(0);
    // one space after the date, then the name with whatever spaces it has
    let name = line.get(when_end + 1..)?;
    let link = kind == b'l';
    let name = if link { name.split_once(" -> ").map_or(name, |(n, _)| n) } else { name };
    if !item_name(name) {
        return None;
    }
    Some(Entry { link, ..entry(name, kind == b'd', size, modified) })
}

/// DOS's line, as IIS prints it: "01-31-24  12:34PM       <DIR>          a name" or "01-31-2024  12:34PM      1234 a name".
fn dos_entry(line: &str) -> Option<Entry> {
    let rest = line.trim_start();
    let (date, rest) = rest.split_once(' ')?;
    let (time, rest) = rest.trim_start().split_once(' ')?;
    let (what, name) = rest.trim_start().split_once(' ')?;
    // (the name starts after the single space that ends the size column; an empty <DIR> column is padded with more)
    let name = if what.eq_ignore_ascii_case("<DIR>") { name.trim_start() } else { name };
    if !item_name(name) {
        return None;
    }
    let mut d = date.split('-').map(|p| p.parse::<u32>().ok());
    let (month, day, year) = (d.next()??, d.next()??, d.next()??);
    let year = match year {
        0..=69 => 2000 + year,
        70..=99 => 1900 + year,
        _ => year,
    };
    let (clock, pm) = match time.to_ascii_uppercase() {
        t if t.ends_with("PM") => (t[..t.len() - 2].to_string(), Some(true)),
        t if t.ends_with("AM") => (t[..t.len() - 2].to_string(), Some(false)),
        t => (t, None),
    };
    let (h, m) = clock.split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    let h = match pm {
        Some(true) if h < 12 => h + 12,
        Some(false) if h == 12 => 0,
        _ => h,
    };
    let modified = unix_ms(year as i32, month, day, h, m, 0).unwrap_or(0);
    if what.eq_ignore_ascii_case("<DIR>") {
        return Some(entry(name, true, 0, modified));
    }
    Some(entry(name, false, what.parse().ok()?, modified))
}

/// Downloads the file at `path` on the server to `local`.
fn get_file(conn: &mut Conn, path: &str, local: &Path) -> std::io::Result<()> {
    let what = crate::tr::tr("FTP indirme");
    let mut from = match conn.start("RETR", path).map_err(|e| named(what, e))? {
        Ok(data) => data,
        Err(r) => return Err(refused(what, &r)),
    };
    let mut to = std::fs::File::create(local)?;
    let mut copy = || -> std::io::Result<()> {
        let mut buf = vec![0u8; BLOCK];
        loop {
            let n = from.read(&mut buf).map_err(|e| named(what, e))?;
            if n == 0 {
                return Ok(());
            }
            to.write_all(&buf[..n])?;
        }
    };
    let copied = copy();
    drop(from);
    // The server's last word comes after the data: a file that broke off on its side is told there.
    let r = copied.and_then(|()| {
        let end = conn.final_reply().map_err(|e| named(what, e))?;
        if end.ok() { Ok(()) } else { Err(refused(what, &end)) }
    });
    if r.is_err() {
        // half a file is not left behind as if it were the whole one
        drop(to);
        let _ = std::fs::remove_file(local);
    }
    r
}

/// Downloads `url` (a file) to `dest`.
pub fn download(url: &str, dest: &Path) -> std::io::Result<()> {
    let u = parsed(url)?;
    let mut conn = connect(&u)?;
    get_file(&mut conn, &u.path, dest)
}

/// Uploads a local file into the remote directory `dir_url`.
pub fn upload(local: &Path, dir_url: &str) -> std::io::Result<()> {
    let name = local.file_name().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, crate::tr::tr("dosya adı yok")))?;
    upload_as(local, dir_url, &name.to_string_lossy())
}

/// Uploads a local file into the remote directory `dir_url` under the name `name`.
fn upload_as(local: &Path, dir_url: &str, name: &str) -> std::io::Result<()> {
    let u = parsed(dir_url)?;
    let error = |why: String| std::io::Error::other(crate::tr::tr("FTP yükleme: {error}").replace("{error}", &why));
    let io = |e: std::io::Error| error(describe(&e));
    let mut from = std::fs::File::open(local)?;
    let mut conn = connect(&u)?;
    let mut to = match conn.start("STOR", &join(&u.path, name)).map_err(io)? {
        Ok(data) => data,
        Err(r) => return Err(error(r.last())),
    };
    let mut buf = vec![0u8; BLOCK];
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n]).map_err(io)?;
    }
    // (closing ends the file; the server's answer comes then: a disk that filled up is told here, after every write succeeded)
    drop(to);
    let end = conn.final_reply().map_err(io)?;
    if end.ok() { Ok(()) } else { Err(error(end.last())) }
}

/// The reasons of the Windows build's WinINet codes: this build's errors already carry their words.
pub fn wininet_message(e: &anyhow::Error) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::path::PathBuf;

    #[test]
    fn a_child_address_has_slashes_whatever_the_folder_had() {
        assert_eq!(child_url("ftp://h/a", "b.txt"), "ftp://h/a/b.txt");
        assert_eq!(child_url("ftp://h/a/", "b.txt"), "ftp://h/a/b.txt");
        assert_eq!(child_url("ftp:\\\\h\\a", "b.txt"), "ftp://h/a/b.txt");
    }

    #[test]
    fn an_address_is_read_with_its_login_port_and_path() {
        let u = FtpUrl::parse("ftp://me:secret@example.org:2121/pub/files/").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.user.as_deref(), u.pass.as_deref(), u.path.as_str()), ("example.org", 2121, Some("me"), Some("secret"), "/pub/files"));
        let plain = FtpUrl::parse("FTP://example.org").unwrap();
        assert_eq!((plain.port, plain.user, plain.path.as_str()), (21, None, "/"));
        let six = FtpUrl::parse("ftp://[::1]/x").unwrap();
        assert_eq!((six.host.as_str(), six.port), ("[::1]", 21));
        assert_eq!(FtpUrl::parse("ftp://[::1]:2121/x").unwrap().port, 2121);
        assert!(FtpUrl::parse("sftp://example.org").is_none() && FtpUrl::parse("ftp:///x").is_none());
        assert!(is_ftp(Path::new("ftp://h/x")) && !is_ftp(Path::new("/home/ftp://")) && !is_ftp(Path::new("ftp://")));
    }

    #[test]
    fn the_passive_port_is_read_from_both_answers() {
        assert_eq!(epsv_port("229 Entering Extended Passive Mode (|||6446|)\n"), Some(6446));
        assert_eq!(epsv_port("229 Extended Passive Mode OK (!!!50000!)"), Some(50000));
        assert_eq!(epsv_port("229 nothing here"), None);
        assert_eq!(epsv_port("229 (|1|10.0.0.1|80|)"), None);
        assert_eq!(pasv_port("227 Entering Passive Mode (192,168,1,2,19,137).\n"), Some(19 * 256 + 137));
        assert_eq!(pasv_port("227 =10,0,0,1,4,1"), Some(1025));
        assert_eq!(pasv_port("227 Entering Passive Mode (1,2,3,4,999,1)"), None);
        assert_eq!(pasv_port("227 no numbers"), None);
    }

    #[test]
    fn a_machine_listing_is_read_by_its_facts() {
        let f = mlsd_entry("type=file;size=1234;modify=20240131120000;UNIX.mode=0644; a name.txt").unwrap();
        assert_eq!((&*f.name, &*f.ext, f.size, f.is_dir()), ("a name.txt", "txt", 1234, false));
        assert_eq!(f.modified_ms, 1_706_702_400_000);
        let d = mlsd_entry("Type=dir;Modify=20240131120000.123; sub").unwrap();
        assert!(d.is_dir() && d.modified_ms == 1_706_702_400_000);
        assert!(mlsd_entry("type=cdir; .").is_none() && mlsd_entry("type=pdir; ..").is_none());
        assert!(mlsd_entry("type=file; ../up").is_none(), "a name is never a path");
        assert!(mlsd_entry("type=OS.unix=slink:/etc; etc").unwrap().link);
        assert!(mlsd_entry("type=file; .hidden").unwrap().is_hidden());
    }

    #[test]
    fn a_unix_listing_is_read_whatever_its_columns() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 3, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
        let read = |l: &str| list_entry(l, now);
        let f = read("-rw-r--r--   1 ftp      ftp          1234 Jan 31  2024 a name.txt").unwrap();
        assert_eq!((&*f.name, f.size, f.is_dir(), f.modified_ms), ("a name.txt", 1234, false, 1_706_659_200_000));
        let d = read("drwxr-xr-x 2 owner group 4096 Feb  5 12:34 sub\r").unwrap();
        assert!(d.is_dir() && d.size == 0);
        assert_eq!(d.modified_ms, unix_ms(2026, 2, 5, 12, 34, 0).unwrap());
        // a date with no year that has not come yet this year is last year's
        assert_eq!(read("-rw-r--r-- 1 o g 1 Dec 25 08:00 x").unwrap().modified_ms, unix_ms(2025, 12, 25, 8, 0, 0).unwrap());
        // no group column; an owner called like a month; a name that starts with a space
        assert_eq!(read("-rw-r--r-- 1 owner 77 Jan  1 00:00 no-group").unwrap().size, 77);
        assert_eq!(&*read("-rw-r--r-- 1 may staff 5 May  9  2020 mine").unwrap().name, "mine");
        assert_eq!(&*read("-rw-r--r-- 1 o g 5 May  9  2020  led").unwrap().name, " led");
        let l = read("lrwxrwxrwx 1 o g 7 May  9  2020 current -> v1.2").unwrap();
        assert!(l.link && &*l.name == "current" && !l.is_dir());
        assert!(read("total 12").is_none() && read("drwxr-xr-x 2 o g 4096 Feb  5 12:34 ..").is_none());
    }

    #[test]
    fn a_dos_listing_is_read_too() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 3, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
        let d = list_entry("01-31-24  12:34PM       <DIR>          My Files", now).unwrap();
        assert!(d.is_dir() && &*d.name == "My Files");
        assert_eq!(d.modified_ms, unix_ms(2024, 1, 31, 12, 34, 0).unwrap());
        let f = list_entry("12-01-2023  12:05AM              1234 report.pdf", now).unwrap();
        assert_eq!((&*f.name, f.size, f.modified_ms), ("report.pdf", 1234, unix_ms(2023, 12, 1, 0, 5, 0).unwrap()));
        assert_eq!(list_entry("07-04-99  03:15PM                 9 old.txt", now).unwrap().modified_ms, unix_ms(1999, 7, 4, 15, 15, 0).unwrap());
    }

    #[test]
    fn an_answer_of_several_lines_is_one_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(b"220-Welcome\r\n to this server\r\n220 ready\r\n211-Features:\r\n UTF8\r\n MLST type*;size*;\r\n211 End\r\n550 no\r\n").unwrap();
        });
        let mut c = Conn { r: BufReader::new(TcpStream::connect(addr).unwrap()), feats: OnceCell::new(), no_epsv: false };
        let hello = c.reply().unwrap();
        assert_eq!((hello.code, hello.last().as_str()), (220, "220 ready"));
        let feat = c.reply().unwrap();
        assert!(feat.code == 211 && feat.text.contains(" MLST "));
        assert_eq!(c.reply().unwrap().code, 550);
        assert_eq!(c.reply().unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(c.cmd("DELE", "a\r\nDELE b").unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "a line break in a name is not sent");
        server.join().unwrap();
    }

    #[test]
    fn a_refused_login_is_a_question_and_a_full_server_is_not() {
        assert!(wants_login(530, true) && wants_login(530, false) && wants_login(332, true));
        assert!(!wants_login(421, true) && !wants_login(421, false));
        assert!(!wants_login(550, true), "an anonymous login refused for another reason is not asked again");
        let q = Question::decode(&format!("{MARK}wrong\n530 Login incorrect."), "ftp://me@h:2121/x").unwrap();
        assert_eq!((q.server.as_str(), q.user.as_deref(), q.refused.as_deref()), ("h:2121", Some("me"), Some("530 Login incorrect.")));
        assert_eq!(Question::decode(&format!("{MARK}ask\n530 Please login."), "ftp://h/x").unwrap().refused, None);
        assert!(Question::decode("FTP listing: 550 no", "ftp://h/x").is_none());
    }

    /// A small FTP server over a folder of this computer, for one test: what a real one answers, to the commands this file sends.
    /// `mlsd`: whether it has MLSD (else LIST, in `ls -l`'s form). `password`: the one "me" signs in with; anonymous is not let in.
    struct Server {
        port: u16,
        root: PathBuf,
    }

    impl Server {
        fn start(tag: &str, mlsd: bool, password: Option<&'static str>) -> Server {
            let root = std::env::temp_dir().join(format!("rf-ftp-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let served = root.clone();
            std::thread::spawn(move || {
                for s in listener.incoming().flatten() {
                    let root = served.clone();
                    std::thread::spawn(move || {
                        let _ = session(s, &root, mlsd, password);
                    });
                }
            });
            Server { port, root }
        }

        fn url(&self, path: &str) -> String {
            format!("ftp://127.0.0.1:{}{path}", self.port)
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn session(s: TcpStream, root: &Path, mlsd: bool, password: Option<&'static str>) -> std::io::Result<()> {
        let mut out = s.try_clone()?;
        let mut lines = BufReader::new(s);
        let mut say = |text: &str| out.write_all(format!("{text}\r\n").as_bytes());
        let (mut cwd, mut user, mut signed_in) = (String::from("/"), String::new(), false);
        let (mut passive, mut rename_from): (Option<TcpListener>, Option<PathBuf>) = (None, None);
        say("220 test server")?;
        loop {
            let mut line = String::new();
            if lines.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let line = line.trim_end_matches(['\r', '\n']);
            let (verb, arg) = line.split_once(' ').unwrap_or((line, ""));
            // a path as the server sees it, inside its root whatever the client sends
            let local = |arg: &str| {
                let full = if arg.starts_with('/') { arg.to_string() } else { join(&cwd, arg) };
                assert!(!full.split('/').any(|p| p == ".."), "the client never sends ..: {full}");
                root.join(full.trim_start_matches('/'))
            };
            if !signed_in && !matches!(verb, "USER" | "PASS" | "FEAT" | "QUIT") {
                say("530 Please login with USER and PASS.")?;
                continue;
            }
            match verb {
                "USER" => {
                    user = arg.to_string();
                    say("331 Password required")?;
                }
                "PASS" => {
                    signed_in = match password {
                        None => true,
                        Some(p) => user == "me" && arg == p,
                    };
                    say(if signed_in { "230 Logged in" } else { "530 Login incorrect." })?;
                }
                "FEAT" => say(if mlsd { "211-Features:\r\n UTF8\r\n EPSV\r\n MLST type*;size*;modify*;\r\n211 End" } else { "211-Features:\r\n UTF8\r\n211 End" })?,
                "OPTS" => say("200 UTF8 on")?,
                "TYPE" => say("200 Type set")?,
                // (the LIST server knows only PASV, the MLSD one only EPSV: both ways to a data connection are used)
                "EPSV" if mlsd => {
                    let l = TcpListener::bind("127.0.0.1:0")?;
                    say(&format!("229 Entering Extended Passive Mode (|||{}|)", l.local_addr()?.port()))?;
                    passive = Some(l);
                }
                "PASV" if !mlsd => {
                    let l = TcpListener::bind("127.0.0.1:0")?;
                    let p = l.local_addr()?.port();
                    // (an address that is not this server's, as one behind address translation gives: it must not be used)
                    say(&format!("227 Entering Passive Mode (10,255,255,1,{},{})", p / 256, p % 256))?;
                    passive = Some(l);
                }
                "CWD" => {
                    let to = local(arg);
                    if to.is_dir() {
                        cwd = format!("/{}", to.strip_prefix(root).unwrap().to_string_lossy());
                        say("250 OK")?;
                    } else {
                        say("550 Failed to change directory.")?;
                    }
                }
                "MLSD" | "LIST" => {
                    let dir = if arg.is_empty() { local(".").parent().map(|_| root.join(cwd.trim_start_matches('/'))).unwrap() } else { local(arg) };
                    if (verb == "MLSD") != mlsd {
                        say("500 Unknown command.")?;
                        continue;
                    }
                    let Some(l) = passive.take() else {
                        say("425 Use PASV first.")?;
                        continue;
                    };
                    let Ok(items) = std::fs::read_dir(&dir) else {
                        say("550 No such directory.")?;
                        continue;
                    };
                    say("150 Here comes the directory listing.")?;
                    let (mut data, _) = l.accept()?;
                    let mut text = if mlsd { String::from("type=cdir; .\r\ntype=pdir; ..\r\n") } else { String::from("total 8\r\n") };
                    for e in items.flatten() {
                        let (meta, name) = (e.metadata()?, e.file_name().to_string_lossy().into_owned());
                        text += &match (mlsd, meta.is_dir()) {
                            (true, true) => format!("type=dir;modify=20240131120000; {name}\r\n"),
                            (true, false) => format!("type=file;size={};modify=20240131120000; {name}\r\n", meta.len()),
                            (false, true) => format!("drwxr-xr-x    2 ftp      ftp          4096 Jan 31  2024 {name}\r\n"),
                            (false, false) => format!("-rw-r--r--    1 ftp      ftp      {:>8} Jan 31  2024 {name}\r\n", meta.len()),
                        };
                    }
                    data.write_all(text.as_bytes())?;
                    drop(data);
                    say("226 Directory send OK.")?;
                }
                "RETR" => {
                    let Some(l) = passive.take() else {
                        say("425 Use PASV first.")?;
                        continue;
                    };
                    match std::fs::read(local(arg)) {
                        Ok(bytes) => {
                            say("150 Opening BINARY mode data connection.")?;
                            let (mut data, _) = l.accept()?;
                            // (a file named "broken" breaks off on the server's side, after half of it)
                            let broken = arg.ends_with("broken");
                            data.write_all(if broken { &bytes[..bytes.len() / 2] } else { &bytes })?;
                            drop(data);
                            say(if broken { "451 Requested action aborted: local error in processing." } else { "226 Transfer complete." })?;
                        }
                        Err(_) => say("550 Failed to open file.")?,
                    }
                }
                "STOR" => {
                    let Some(l) = passive.take() else {
                        say("425 Use PASV first.")?;
                        continue;
                    };
                    if arg.ends_with("refused") {
                        say("553 Could not create file.")?;
                        continue;
                    }
                    say("150 Ok to send data.")?;
                    let (mut data, _) = l.accept()?;
                    let mut bytes = Vec::new();
                    data.read_to_end(&mut bytes)?;
                    // (a file named "full" finds the disk full when it is all there)
                    if arg.ends_with("full") {
                        say("552 Requested file action aborted. Exceeded storage allocation.")?;
                    } else {
                        std::fs::write(local(arg), bytes)?;
                        say("226 Transfer complete.")?;
                    }
                }
                "DELE" => say(if std::fs::remove_file(local(arg)).is_ok() { "250 Deleted." } else { "550 Delete operation failed." })?,
                "RMD" => say(if std::fs::remove_dir(local(arg)).is_ok() { "250 Removed." } else { "550 Remove directory operation failed." })?,
                "MKD" => say(if std::fs::create_dir(local(arg)).is_ok() { "257 Created." } else { "550 Create directory operation failed." })?,
                "RNFR" => {
                    let from = local(arg);
                    if from.exists() {
                        rename_from = Some(from);
                        say("350 Ready for RNTO.")?;
                    } else {
                        say("550 RNFR command failed.")?;
                    }
                }
                "RNTO" => match rename_from.take() {
                    Some(from) if std::fs::rename(&from, local(arg)).is_ok() => say("250 Rename successful.")?,
                    _ => say("550 Rename failed.")?,
                },
                "QUIT" => {
                    say("221 Goodbye.")?;
                    return Ok(());
                }
                _ => say("500 Unknown command.")?,
            }
        }
    }

    fn names(mut entries: Vec<Entry>) -> Vec<String> {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries.iter().map(|e| format!("{}{}", e.name, if e.is_dir() { "/" } else { "" })).collect()
    }

    /// The whole round on a server, for both ways of listing: list, upload, download, rename, make and delete.
    fn round(mlsd: bool) {
        let s = Server::start(if mlsd { "mlsd" } else { "list" }, mlsd, None);
        let here = s.root.with_extension("here");
        let _ = std::fs::remove_dir_all(&here);
        std::fs::create_dir_all(here.join("tree/inner dir")).unwrap();
        std::fs::write(here.join("tree/a b.txt"), b"with a space").unwrap();
        std::fs::write(here.join("tree/inner dir/\u{4e2d}\u{6587}.bin"), vec![7u8; 200_000]).unwrap();
        std::fs::write(here.join("tree/.dot"), b"").unwrap();
        assert!(list(&s.url("/")).unwrap().is_empty(), "an empty folder lists as empty");
        assert!(list(&s.url("/missing")).is_err());

        // a folder goes up with all it holds, and into one that is already there
        upload_tree(&here.join("tree"), &s.url("/")).unwrap();
        upload_tree(&here.join("tree"), &s.url("/")).unwrap();
        assert_eq!(names(list(&s.url("/tree")).unwrap()), [".dot", "a b.txt", "inner dir/"]);
        let inner = list(&s.url("/tree/inner dir")).unwrap();
        assert_eq!((&*inner[0].name, inner[0].size, &*inner[0].ext), ("\u{4e2d}\u{6587}.bin", 200_000, "bin"));
        assert_eq!(inner[0].modified_ms, if mlsd { 1_706_702_400_000 } else { 1_706_659_200_000 });
        assert_eq!(std::fs::read(s.root.join("tree/inner dir/\u{4e2d}\u{6587}.bin")).unwrap(), vec![7u8; 200_000]);
        upload_tree_as(&here.join("tree/a b.txt"), &s.url("/tree"), "a b (2).txt").unwrap();

        // rename, new folder, and what the server refuses is told in its words
        rename(&s.url("/tree/a b (2).txt"), "c.txt").unwrap();
        make_dir(&s.url("/tree"), "new folder").unwrap();
        assert_eq!(names(list(&s.url("/tree")).unwrap()), [".dot", "a b.txt", "c.txt", "inner dir/", "new folder/"]);
        let twice = make_dir(&s.url("/tree"), "new folder").unwrap_err().to_string();
        assert!(twice.contains("550 Create directory operation failed."), "{twice}");
        assert!(rename(&s.url("/tree/none"), "x").is_err());

        // down again: a file alone, and the folder whole
        let down = here.join("down");
        std::fs::create_dir_all(&down).unwrap();
        download(&s.url("/tree/a b.txt"), &down.join("one.txt")).unwrap();
        assert_eq!(std::fs::read(down.join("one.txt")).unwrap(), b"with a space");
        let got = download_checked(&s.url("/tree"), true, &down).unwrap();
        assert!(got.left_out.is_empty() && got.path == down.join("tree"));
        assert_eq!(std::fs::read(down.join("tree/inner dir/\u{4e2d}\u{6587}.bin")).unwrap(), vec![7u8; 200_000]);
        assert!(down.join("tree/new folder").is_dir() && down.join("tree/.dot").is_file());
        assert_eq!(download_into(&s.url("/tree"), true, &down).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists, "nothing here is written over");
        assert!(download(&s.url("/tree/none"), &down.join("none")).is_err() && !down.join("none").exists());

        // delete: a file, then the folder with all it holds
        delete(&s.url("/tree/c.txt"), false).unwrap();
        assert!(delete(&s.url("/tree/c.txt"), false).is_err());
        delete(&s.url("/tree"), true).unwrap();
        assert!(list(&s.url("/")).unwrap().is_empty());
        std::fs::remove_dir_all(&here).unwrap();
    }

    #[test]
    fn a_server_with_machine_listings_takes_the_whole_round() {
        round(true);
    }

    #[test]
    fn a_server_with_plain_listings_and_a_private_passive_address_takes_it_too() {
        round(false);
    }

    #[test]
    fn a_transfer_the_server_ends_badly_is_an_error_and_leaves_no_half_file() {
        let s = Server::start("bad", true, None);
        let here = s.root.with_extension("here");
        std::fs::create_dir_all(&here).unwrap();
        std::fs::write(s.root.join("broken"), vec![1u8; 10_000]).unwrap();
        let e = download(&s.url("/broken"), &here.join("broken")).unwrap_err().to_string();
        assert!(e.contains("451"), "{e}");
        assert!(!here.join("broken").exists());
        std::fs::write(here.join("full"), vec![1u8; 10_000]).unwrap();
        let e = upload(&here.join("full"), &s.url("/")).unwrap_err().to_string();
        assert!(e.contains("552"), "{e}");
        std::fs::write(here.join("refused"), b"x").unwrap();
        assert!(upload(&here.join("refused"), &s.url("/")).unwrap_err().to_string().contains("553"));
        // a link in a folder that goes up is left out, and said
        std::fs::create_dir_all(here.join("with link")).unwrap();
        std::fs::write(here.join("with link/real"), b"x").unwrap();
        std::os::unix::fs::symlink("/etc", here.join("with link/out")).unwrap();
        assert_eq!(upload_tree(&here.join("with link"), &s.url("/")).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(names(list(&s.url("/with link")).unwrap()), ["real"]);
        std::fs::remove_dir_all(&here).unwrap();
    }

    #[test]
    fn a_server_that_wants_a_login_asks_and_takes_the_typed_one() {
        let s = Server::start("login", true, Some("secret"));
        std::fs::write(s.root.join("in.txt"), b"x").unwrap();
        let url = s.url("/");
        // no login in the address: the question, without a refusal
        let e = list_or_ask(&url).unwrap_err().to_string();
        assert_eq!(Question::decode(&e, &url).unwrap().refused, None, "{e}");
        // a wrong one typed: asked again with the server's words, and not kept
        set_login(&url, "me".into(), "wrong".into());
        let e = list_or_ask(&url).unwrap_err().to_string();
        assert_eq!(Question::decode(&e, &url).unwrap().refused.as_deref(), Some("530 Login incorrect."));
        assert!(logins().lock().unwrap().get(&FtpUrl::parse(&url).unwrap().key()).is_none());
        // the right one: the listing, and every operation after it
        set_login(&url, "me".into(), "secret".into());
        assert_eq!(names(list_or_ask(&url).unwrap()), ["in.txt"]);
        make_dir(&url, "made").unwrap();
        // the login in the address works by itself too
        let with = format!("ftp://me:secret@127.0.0.1:{}/", s.port);
        assert_eq!(names(list(&with).unwrap()), ["in.txt", "made/"]);
        let wrong = format!("ftp://me:nope@127.0.0.1:{}/", s.port);
        let e = list_or_ask(&wrong).unwrap_err().to_string();
        assert!(Question::decode(&e, &wrong).unwrap().refused.is_some());
    }

    /// Needs a server: RF_FTP_TEST=ftp://[user:password@]host/folder, a folder that is not empty. Only reads.
    #[test]
    fn live_server() {
        let Ok(base) = std::env::var("RF_FTP_TEST") else { return };
        let entries = list(&base).expect("list");
        for e in &entries {
            eprintln!("{}{}\t{}\t{}", e.name, if e.is_dir() { "/" } else { "" }, e.size, e.modified_ms);
        }
        assert!(!entries.is_empty());
        // the smallest file comes down whole
        let Some(file) = entries.iter().filter(|e| !e.is_dir() && !e.link && e.size > 0).min_by_key(|e| e.size) else { return };
        let dest = std::env::temp_dir().join(format!("rf-ftp-live-{}", std::process::id()));
        download(&child_url(&base, &file.name), &dest).expect("download");
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), file.size);
        let _ = std::fs::remove_file(&dest);
    }

    #[test]
    fn a_server_that_is_not_there_says_so_soon() {
        // (a port nothing listens on: bound, read, and closed again)
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let e = list(&format!("ftp://127.0.0.1:{port}/")).unwrap_err().to_string();
        assert!(e.starts_with(crate::tr::tr("FTP bağlantısı")), "{e}");
        assert!(list("ftp://").is_err());
    }
}
