//! What goes through the two pipes between the app and its helper: the job (steps, on the helper's stdin) and the answers (on its
//! stdout). Bytes with lengths before them, never text to split: a file's name can hold a newline, a quote or no valid UTF-8 at all.
//!
//! Both sides are the same program file, but the reader trusts nothing: a job that is not exactly as [`write_job`] writes it is
//! refused whole, before its first step is done.

use std::ffi::{OsStr, OsString};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// The format's name and version. A helper of another version (the app was updated while it ran) refuses the job.
const MAGIC: &[u8; 8] = b"RFELEV01";
/// More than any real job: some hundred bytes a step.
const MAX_JOB: u32 = 64 << 20;
const MAX_STEPS: u32 = 1_000_000;
/// The kernel's own limits for a path and a name.
const MAX_PATH: usize = 4095;
const MAX_NAME: usize = 255;
/// The largest single answer: a path and a few numbers.
const MAX_ANSWER: u32 = 64 << 10;

/// An item's or a folder's own number (device and inode): the path can be given to another one meanwhile, the number stays.
pub type Id = (u64, u64);

/// A name in a folder. The helper opens the folder by its path and goes on only if it is still the one the user's process saw
/// there: a link put into the path meanwhile, by whoever may write on the way, must not send root somewhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub folder: PathBuf,
    pub folder_id: Id,
    pub name: OsString,
}

impl Place {
    /// `p` as it is now. `None` when its folder cannot be looked at, or it has no name (the root folder).
    pub fn of(p: &Path) -> Option<Place> {
        let p = std::path::absolute(p).ok()?;
        let folder = p.parent()?.to_path_buf();
        let folder_id = id_of(&std::fs::metadata(&folder).ok()?);
        Some(Place { folder, folder_id, name: p.file_name()?.to_owned() }).filter(|p| valid_folder(&p.folder) && valid_name(&p.name))
    }

    pub fn path(&self) -> PathBuf {
        self.folder.join(&self.name)
    }
}

pub fn id_of(md: &std::fs::Metadata) -> Id {
    use std::os::unix::fs::MetadataExt;
    (md.dev(), md.ino())
}

/// One thing the user's own process was refused. There is no other request: the helper runs nothing, reads nothing back to the
/// app and changes no permissions of what is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// `verify`: read both back and compare them, as Settings asks for copies.
    Copy { from: Place, item: Id, to: Place, replace: Option<Id>, verify: bool },
    /// Also a rename. Between two disks: a copy, then the original goes.
    Move { from: Place, item: Id, to: Place, replace: Option<Id> },
    /// For good, with everything in it.
    Delete { at: Place, item: Id },
    /// The original of something a move has already copied: only while it is as it was then (length and time; `None`: a folder, and
    /// only when it is empty).
    RemoveMoved { at: Place, item: Id, file: Option<(u64, i64, i64)> },
    NewFolder { at: Place },
    NewFile { at: Place },
}

/// What the helper says, in the order it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// It runs, as root: the password question is over.
    Started,
    /// Bytes copied since the last one, and what is being worked on.
    Progress { bytes: u64, path: PathBuf },
    /// `path` could not be done; `errno` as the system gave it.
    Failed { step: u32, errno: i32, path: PathBuf },
    /// The step is over; `ok`: all of it was done.
    Step { step: u32, ok: bool },
    /// The job is over (nothing more comes).
    End,
}

/// An absolute path without `.`, `..`, empty parts or a slash at its end: it is used as it is given, never worked out.
fn valid_folder(p: &Path) -> bool {
    let b = p.as_os_str().as_bytes();
    b.len() <= MAX_PATH
        && b.first() == Some(&b'/')
        && !b.contains(&0)
        && (b.len() == 1 || b[1..].split(|&c| c == b'/').all(|part| !part.is_empty() && part != b"." && part != b".."))
}

fn valid_name(n: &OsStr) -> bool {
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= MAX_NAME && b != b"." && b != b".." && !b.contains(&0) && !b.contains(&b'/')
}

fn bad(what: &str) -> Error {
    Error::new(ErrorKind::InvalidData, what.to_string())
}

#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn u64(&mut self, n: u64) {
        self.0.extend(n.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.0.extend((b.len() as u32).to_le_bytes());
        self.0.extend(b);
    }
    fn id(&mut self, id: Id) {
        self.u64(id.0);
        self.u64(id.1);
    }
    fn place(&mut self, p: &Place) {
        self.bytes(p.folder.as_os_str().as_bytes());
        self.id(p.folder_id);
        self.bytes(p.name.as_bytes());
    }
    fn replace(&mut self, r: Option<Id>) {
        self.0.push(u8::from(r.is_some()));
        if let Some(id) = r {
            self.id(id);
        }
    }
}

struct In<'a>(&'a [u8]);

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (a, rest) = self.0.split_at_checked(n).ok_or_else(|| bad("cut short"))?;
        self.0 = rest;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn flag(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(bad("not a yes or a no")),
        }
    }
    fn bytes(&mut self, most: usize) -> Result<Vec<u8>> {
        let n = self.u32()? as usize;
        if n > most {
            return Err(bad("too long"));
        }
        Ok(self.take(n)?.to_vec())
    }
    fn id(&mut self) -> Result<Id> {
        Ok((self.u64()?, self.u64()?))
    }
    fn place(&mut self) -> Result<Place> {
        let folder = PathBuf::from(OsString::from_vec(self.bytes(MAX_PATH)?));
        let folder_id = self.id()?;
        let name = OsString::from_vec(self.bytes(MAX_NAME)?);
        if !valid_folder(&folder) {
            return Err(bad("not a plain absolute path"));
        }
        if !valid_name(&name) {
            return Err(bad("not a plain name"));
        }
        Ok(Place { folder, folder_id, name })
    }
    fn replace(&mut self) -> Result<Option<Id>> {
        if self.flag()? { self.id().map(Some) } else { Ok(None) }
    }
    fn end(&self) -> Result<()> {
        if self.0.is_empty() { Ok(()) } else { Err(bad("something after the end")) }
    }
}

fn put_step(o: &mut Out, step: &Step) {
    match step {
        Step::Copy { from, item, to, replace, verify } => {
            o.0.push(1);
            o.place(from);
            o.id(*item);
            o.place(to);
            o.replace(*replace);
            o.0.push(u8::from(*verify));
        }
        Step::Move { from, item, to, replace } => {
            o.0.push(2);
            o.place(from);
            o.id(*item);
            o.place(to);
            o.replace(*replace);
        }
        Step::Delete { at, item } => {
            o.0.push(3);
            o.place(at);
            o.id(*item);
        }
        Step::RemoveMoved { at, item, file } => {
            o.0.push(4);
            o.place(at);
            o.id(*item);
            o.0.push(u8::from(file.is_some()));
            if let Some((len, secs, nanos)) = file {
                o.u64(*len);
                o.u64(*secs as u64);
                o.u64(*nanos as u64);
            }
        }
        Step::NewFolder { at } => {
            o.0.push(5);
            o.place(at);
        }
        Step::NewFile { at } => {
            o.0.push(6);
            o.place(at);
        }
    }
}

fn get_step(i: &mut In) -> Result<Step> {
    Ok(match i.u8()? {
        1 => Step::Copy { from: i.place()?, item: i.id()?, to: i.place()?, replace: i.replace()?, verify: i.flag()? },
        2 => Step::Move { from: i.place()?, item: i.id()?, to: i.place()?, replace: i.replace()? },
        3 => Step::Delete { at: i.place()?, item: i.id()? },
        4 => {
            let (at, item) = (i.place()?, i.id()?);
            let file = if i.flag()? { Some((i.u64()?, i.u64()? as i64, i.u64()? as i64)) } else { None };
            Step::RemoveMoved { at, item, file }
        }
        5 => Step::NewFolder { at: i.place()? },
        6 => Step::NewFile { at: i.place()? },
        _ => return Err(bad("an unknown step")),
    })
}

pub fn write_job(to: &mut dyn Write, steps: &[Step]) -> Result<()> {
    let mut o = Out::default();
    o.0.extend((steps.len() as u32).to_le_bytes());
    for s in steps {
        put_step(&mut o, s);
    }
    if steps.len() > MAX_STEPS as usize || o.0.len() > MAX_JOB as usize {
        return Err(bad("too many steps for one job"));
    }
    to.write_all(MAGIC)?;
    to.write_all(&(o.0.len() as u32).to_le_bytes())?;
    to.write_all(&o.0)?;
    to.flush()
}

/// Reads a whole job, or refuses it. The pipe stays open after it: its end is how the app says "stop".
pub fn read_job(from: &mut dyn Read) -> Result<Vec<Step>> {
    let mut magic = [0; 8];
    from.read_exact(&mut magic)?;
    if magic != *MAGIC {
        return Err(bad("not a job of this version"));
    }
    let mut len = [0; 4];
    from.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    if len > MAX_JOB {
        return Err(bad("too big"));
    }
    let mut body = Vec::new();
    if from.take(len.into()).read_to_end(&mut body)? != len as usize {
        return Err(bad("cut short"));
    }
    let mut i = In(&body);
    let count = i.u32()?;
    if count == 0 || count > MAX_STEPS {
        return Err(bad("no sensible number of steps"));
    }
    let mut steps = Vec::new();
    for _ in 0..count {
        steps.push(get_step(&mut i)?);
    }
    i.end()?;
    Ok(steps)
}

pub fn write_answer(to: &mut dyn Write, a: &Answer) -> Result<()> {
    let mut o = Out::default();
    match a {
        Answer::Started => o.0.push(1),
        Answer::Progress { bytes, path } => {
            o.0.push(2);
            o.u64(*bytes);
            o.bytes(path.as_os_str().as_bytes());
        }
        Answer::Failed { step, errno, path } => {
            o.0.push(3);
            o.0.extend(step.to_le_bytes());
            o.0.extend(errno.to_le_bytes());
            o.bytes(path.as_os_str().as_bytes());
        }
        Answer::Step { step, ok } => {
            o.0.push(4);
            o.0.extend(step.to_le_bytes());
            o.0.push(u8::from(*ok));
        }
        Answer::End => o.0.push(5),
    }
    let mut all = (o.0.len() as u32).to_le_bytes().to_vec();
    all.extend(o.0);
    to.write_all(&all)?;
    to.flush()
}

pub fn read_answer(from: &mut dyn Read) -> Result<Answer> {
    let mut len = [0; 4];
    from.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    if len > MAX_ANSWER {
        return Err(bad("too big"));
    }
    let mut body = vec![0; len as usize];
    from.read_exact(&mut body)?;
    let mut i = In(&body);
    let path = |i: &mut In| i.bytes(MAX_ANSWER as usize).map(|b| PathBuf::from(OsString::from_vec(b)));
    let a = match i.u8()? {
        1 => Answer::Started,
        2 => Answer::Progress { bytes: i.u64()?, path: path(&mut i)? },
        3 => Answer::Failed { step: i.u32()?, errno: i.u32()? as i32, path: path(&mut i)? },
        4 => Answer::Step { step: i.u32()?, ok: i.flag()? },
        5 => Answer::End,
        _ => return Err(bad("an unknown answer")),
    };
    i.end()?;
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(folder: &[u8], name: &[u8]) -> Place {
        Place { folder: OsStr::from_bytes(folder).into(), folder_id: (7, u64::MAX), name: OsStr::from_bytes(name).into() }
    }

    fn every_step() -> Vec<Step> {
        let odd = place(b"/srv/new\nline \"quoted\" 'x' $(id) \\", b"\xff\xfe not utf-8\n;rm");
        let root = place(b"/", b"file");
        vec![
            Step::Copy { from: odd.clone(), item: (1, 2), to: root.clone(), replace: Some((3, 4)), verify: true },
            Step::Copy { from: root.clone(), item: (1, 2), to: odd.clone(), replace: None, verify: false },
            Step::Move { from: odd.clone(), item: (5, 6), to: root.clone(), replace: None },
            Step::Delete { at: odd.clone(), item: (0, 0) },
            Step::RemoveMoved { at: odd.clone(), item: (1, 1), file: Some((10, -5, 999)) },
            Step::RemoveMoved { at: root.clone(), item: (1, 1), file: None },
            Step::NewFolder { at: odd },
            Step::NewFile { at: root },
        ]
    }

    fn written(steps: &[Step]) -> Vec<u8> {
        let mut b = Vec::new();
        write_job(&mut b, steps).unwrap();
        b
    }

    #[test]
    fn a_job_arrives_as_it_was_written_with_any_name() {
        let b = written(&every_step());
        assert_eq!(read_job(&mut &b[..]).unwrap(), every_step());
        // (what follows the job is left in the pipe: it is the app's "stop")
        let mut more = b.clone();
        more.push(b'x');
        let mut rest = &more[..];
        read_job(&mut rest).unwrap();
        assert_eq!(rest, b"x");
    }

    #[test]
    fn a_job_cut_short_anywhere_is_refused() {
        let b = written(&every_step());
        for n in 0..b.len() {
            assert!(read_job(&mut &b[..n]).is_err(), "cut at {n}");
        }
        // the same with a length that agrees with what is there
        for n in 0..b.len() - 12 {
            let mut c = b[..12 + n].to_vec();
            c[8..12].copy_from_slice(&(n as u32).to_le_bytes());
            assert!(read_job(&mut &c[..]).is_err(), "body of {n}");
        }
    }

    #[test]
    fn a_damaged_or_foreign_job_is_refused() {
        let good = written(&[Step::NewFile { at: place(b"/a", b"b") }]);
        let changed = |at: usize, to: &[u8]| {
            let mut b = good.clone();
            b[at..at + to.len()].copy_from_slice(to);
            read_job(&mut &b[..])
        };
        assert!(changed(0, b"R").is_ok());
        assert!(changed(7, b"2").is_err(), "another version");
        assert!(changed(8, &u32::MAX.to_le_bytes()).is_err(), "a length past the limit");
        assert!(changed(12, &0u32.to_le_bytes()).is_err(), "no steps");
        assert!(changed(12, &2u32.to_le_bytes()).is_err(), "fewer steps than told");
        assert!(changed(12, &u32::MAX.to_le_bytes()).is_err(), "more steps than allowed");
        assert!(changed(16, &[0]).is_err(), "step 0");
        assert!(changed(16, &[7]).is_err(), "step 7");
        assert!(changed(17, &u32::MAX.to_le_bytes()).is_err(), "a path of 4 GB");
        // something after the last step
        let mut b = good.clone();
        b.push(0);
        let len = b.len() as u32 - 12;
        b[8..12].copy_from_slice(&len.to_le_bytes());
        assert!(read_job(&mut &b[..]).is_err());
        // a flag that is neither yes nor no
        let mut b = written(&[Step::Copy { from: place(b"/a", b"b"), item: (1, 1), to: place(b"/a", b"c"), replace: None, verify: false }]);
        *b.last_mut().unwrap() = 2;
        assert!(read_job(&mut &b[..]).is_err());
    }

    #[test]
    fn only_plain_absolute_paths_and_plain_names_are_taken() {
        let refused = |folder: &[u8], name: &[u8]| read_job(&mut &written(&[Step::NewFolder { at: place(folder, name) }])[..]).is_err();
        assert!(!refused(b"/", b"a") && !refused(b"/a/..b", b"...") && !refused(b"/a", b"~"));
        for folder in [&b""[..], b"a", b"./a", b"~/a", b"/a/", b"//a", b"/a//b", b"/a/./b", b"/a/../etc", b"/..", b"/a\0b", &[b'/'; 5000]] {
            assert!(refused(folder, b"x"), "{:?}", OsStr::from_bytes(folder));
        }
        for name in [&b""[..], b".", b"..", b"a/b", b"/", b"a\0", &[b'n'; 256]] {
            assert!(refused(b"/a", name), "{:?}", OsStr::from_bytes(name));
        }
    }

    #[test]
    fn answers_arrive_as_they_were_written_and_damaged_ones_do_not() {
        let path = PathBuf::from(OsStr::from_bytes(b"/x/\xff\n"));
        let all = [
            Answer::Started,
            Answer::Progress { bytes: u64::MAX, path: path.clone() },
            Answer::Failed { step: 3, errno: -1, path },
            Answer::Step { step: 0, ok: true },
            Answer::Step { step: 9, ok: false },
            Answer::End,
        ];
        let mut b = Vec::new();
        for a in &all {
            write_answer(&mut b, a).unwrap();
        }
        let mut r = &b[..];
        for a in &all {
            assert_eq!(&read_answer(&mut r).unwrap(), a);
        }
        assert!(read_answer(&mut r).is_err(), "the pipe's end is no answer");
        assert!(read_answer(&mut &[1, 0, 0, 0, 9][..]).is_err());
        assert!(read_answer(&mut &[2, 0, 0, 0, 5, 5][..]).is_err());
        assert!(read_answer(&mut &[255, 255, 255, 255, 5][..]).is_err());
    }

    #[test]
    fn a_place_is_absolute_and_the_root_folder_is_none() {
        let p = Place::of(Path::new("/usr/../etc-not-there")).map(|p| p.folder);
        // (`..` is not worked out here, so such a path is not taken at all)
        assert_eq!(p, None);
        assert_eq!(Place::of(Path::new("/")), None);
        assert_eq!(Place::of(Path::new("/tmp")).unwrap().path(), Path::new("/tmp"));
    }
}
