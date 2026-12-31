//! A way through "Permission denied": what the user's own process was refused is offered once more with an administrator's password.
//!
//! On Windows this is the shell's work: the copy, delete and rename engines hand what they are refused to IFileOperation, which asks
//! "you'll need to provide administrator permission" and goes on elevated. So the question is asked down here on Linux too, where the
//! operation is, and everything in the app that copies, moves, deletes, renames or makes an item has it without knowing of it.
//!
//! HOW. The engine (`ops.rs`) does all it can as the user and collects the rest as [`Step`]s. The app's question names them; after a
//! "yes" this program is started once more through `pkexec`, polkit's prompt for a password, with [`helper::ARG`], gets the steps
//! through a pipe and does them ([`helper`]). `pkexec` is the only way to root here, and the helper ends with its one job: the next
//! refusal asks again. On a desktop with no program that asks for the password the app asks for it itself ([`terminal`]).
//!
//! Everything here blocks (a question, a password, the work): never on the interface's thread, where nothing is offered.

use std::io::{Error, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub mod helper;
mod job;
mod terminal;

pub use terminal::Asked;

pub(crate) use job::{Id, Place, Step};
use job::{Answer, id_of, read_answer, write_job};

/// What the user is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Copy,
    Move,
    /// The copies of a move between two disks are there; the originals cannot be removed.
    RemoveMoved,
    Rename,
    /// It was to be deleted for good anyway.
    Delete,
    /// It was to go to the trash. Root has a trash of its own, where the user would never find it, and an item put into the user's
    /// trash with root's rights could not be emptied or put back from there. So it is deleted for good, and the question must say so
    /// (Nautilus and Dolphin have no trash for what is done as administrator either).
    DeleteNotTrash,
    NewFolder,
    NewFile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub act: Act,
    /// What was refused.
    pub items: Vec<PathBuf>,
    /// The folder it is about: where the items go, or where they are.
    pub folder: PathBuf,
}

/// Asks the user, and waits for the answer; `cancel` turns true when the operation is cancelled meanwhile.
type Ask = Box<dyn Fn(Question, &AtomicBool) -> bool + Send + Sync>;

static ASK: OnceLock<Ask> = OnceLock::new();

/// The app's question. Without one (a command line, the tests) nothing is offered and a refusal is an error as it always was.
pub fn ask_with(ask: Ask) {
    let _ = ASK.set(ask);
}

/// Asks for what `pkexec` wants to know (the password) where no desktop program does; `gone` tells that nobody waits for the
/// answer any more. `None`: the person said no.
type AskSecret = Box<dyn Fn(&Asked, &dyn Fn() -> bool) -> Option<String> + Send + Sync>;

static ASK_SECRET: OnceLock<AskSecret> = OnceLock::new();

/// The app's password box. Without one `pkexec` is not given a terminal to ask on, and a desktop without an agent is told so.
pub fn ask_secret_with(ask: AskSecret) {
    let _ = ASK_SECRET.set(ask);
}

/// Why the refused steps could not be done as administrator, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotPossible(pub String);

impl std::fmt::Display for NotPossible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotPossible {}

/// How one step ended.
#[derive(Debug, Default)]
pub(crate) struct End {
    pub ok: bool,
    pub failures: Vec<(PathBuf, Error)>,
}

#[derive(Debug)]
pub(crate) enum Outcome {
    /// The user said no, to the app's question or to the password's: the refusal stands as it was.
    Declined,
    NotPossible(NotPossible),
    /// One end for each step.
    Ran(Vec<End>),
}

/// A refusal another user would not meet, as opposed to a full or read-only disk.
pub(crate) fn denied(e: &Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM))
}

/// Whether there is somebody to ask, and a thread that may wait for the answer.
fn offered() -> bool {
    #[cfg(test)]
    if tests::HOOK.with_borrow(Option::is_some) {
        return true;
    }
    // SAFETY: calls without arguments that cannot fail. The interface's thread is the process's first.
    let (root, interface) = unsafe { (libc::geteuid() == 0, libc::gettid() == libc::getpid()) };
    ASK.get().is_some() && !root && !interface
}

fn may(p: &Path, how: libc::c_int) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).is_ok_and(|p| unsafe { libc::faccessat(libc::AT_FDCWD, p.as_ptr(), how, libc::AT_EACCESS) } == 0)
}

/// Whether the user may not add, take away or rename `p` in its folder. Asked although the system has just refused: it says "not
/// permitted" for other reasons as well (a link on a FAT stick, a file marked unchangeable), which root would meet all the same.
pub(crate) fn out_of_reach(p: &Path) -> bool {
    let Some(folder) = p.parent() else { return false };
    if !may(folder, libc::W_OK | libc::X_OK) {
        return true;
    }
    // (a folder like /tmp: everybody writes, and only an item's owner takes it away)
    let me = unsafe { libc::geteuid() };
    let held = |d: &std::fs::Metadata| d.mode() & libc::S_ISVTX != 0 && d.uid() != me && std::fs::symlink_metadata(p).is_ok_and(|m| m.uid() != me);
    std::fs::metadata(folder).is_ok_and(|d| held(&d))
}

fn unreadable(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_symlink() && !may(p, if m.is_dir() { libc::R_OK | libc::X_OK } else { libc::R_OK }))
}

/// A folder the helper would refuse to take away ([`helper::KEPT`]): not offered either.
fn kept(p: &Path) -> bool {
    p.parent() == Some(Path::new("/")) && p.file_name().is_some_and(|n| helper::KEPT.iter().any(|k| n == *k))
}

/// The step that does as root what `e` refused, when that is the user's rights and root can help. `None`: an error like any other.
pub(crate) fn transfer_step(moving: bool, src: &Path, dst: &Path, replace: Option<Id>, verify: bool, e: &Error) -> Option<Step> {
    if !denied(e) || !offered() {
        return None;
    }
    let md = std::fs::symlink_metadata(src).ok()?;
    // (a folder that goes to another one is written to: its ".." changes)
    let leaves = moving && (out_of_reach(src) || md.is_dir() && !may(src, libc::W_OK));
    if !(leaves || unreadable(src) || out_of_reach(dst)) || moving && kept(src) {
        return None;
    }
    let (from, item, to) = (Place::of(src)?, id_of(&md), Place::of(dst)?);
    Some(if moving { Step::Move { from, item, to, replace } } else { Step::Copy { from, item, to, replace, verify } })
}

/// The same for a delete. `trash`: it was refused by a rename into the trash, which a folder the user may not write to refuses too.
pub(crate) fn delete_step(p: &Path, trash: bool, e: &Error) -> Option<Step> {
    if !denied(e) || !offered() || kept(p) {
        return None;
    }
    let md = std::fs::symlink_metadata(p).ok()?;
    let closed = md.is_dir() && (unreadable(p) || trash && !may(p, libc::W_OK));
    (closed || out_of_reach(p)).then_some(())?;
    Some(Step::Delete { at: Place::of(p)?, item: id_of(&md) })
}

/// A folder with something in it that was refused: the whole folder, whose own place may well be the user's to change.
pub(crate) fn whole_folder_step(p: &Path) -> Option<Step> {
    let md = std::fs::symlink_metadata(p).ok().filter(|_| offered() && !kept(p))?;
    Some(Step::Delete { at: Place::of(p)?, item: id_of(&md) })
}

/// The same for the original of a move that has been copied. `file`: what it was then.
pub(crate) fn remove_moved_step(p: &Path, item: Id, file: Option<(u64, i64, i64)>) -> Option<Step> {
    (offered() && !kept(p)).then_some(())?;
    Some(Step::RemoveMoved { at: Place::of(p)?, item, file })
}

/// Makes the new item `p` as root when the user agrees; `e` as it was otherwise.
pub(crate) fn make(p: &Path, folder: bool, e: Error) -> anyhow::Result<()> {
    if !denied(&e) || !offered() || !out_of_reach(p) {
        return Err(e.into());
    }
    let Some(at) = Place::of(p) else { return Err(e.into()) };
    let (act, step) = if folder { (Act::NewFolder, Step::NewFolder { at }) } else { (Act::NewFile, Step::NewFile { at }) };
    one(act, p, step, e)
}

/// Renames as root when the user agrees; `e` as it was otherwise.
pub(crate) fn rename(from: &Path, to: &Path, e: Error) -> anyhow::Result<()> {
    match transfer_step(true, from, to, None, false, &e) {
        Some(step) => one(Act::Rename, from, step, e),
        None => Err(e.into()),
    }
}

fn one(act: Act, p: &Path, step: Step, refused: Error) -> anyhow::Result<()> {
    let q = Question { act, items: vec![p.to_path_buf()], folder: p.parent().unwrap_or(Path::new("/")).to_path_buf() };
    match carry_out(q, &[step], &AtomicBool::new(false), &mut |_, _| {}) {
        Outcome::Declined => Err(refused.into()),
        Outcome::NotPossible(why) => Err(why.into()),
        Outcome::Ran(mut ends) => match ends.pop() {
            Some(End { ok: true, .. }) => Ok(()),
            // (told as what went wrong after the password, which the refusal it began with is not)
            Some(End { failures, .. }) => Err(failures.into_iter().next().map_or(refused.into(), |(_, e)| NotPossible(e.to_string()).into())),
            None => Err(refused.into()),
        },
    }
}

/// Asks the user, then has the helper do the steps. `progress` gets the bytes copied since the last call and the item.
pub(crate) fn carry_out(q: Question, steps: &[Step], cancel: &AtomicBool, progress: &mut dyn FnMut(u64, &Path)) -> Outcome {
    #[cfg(test)]
    if let Some(hook) = tests::HOOK.take() {
        let outcome = hook.carry_out(q, steps, cancel, progress);
        tests::HOOK.set(Some(hook));
        return outcome;
    }
    // (looked for first: a question whose "Continue" cannot work is not worth asking)
    let start = match Start::of_this_program() {
        Ok(start) => start,
        Err(why) => return Outcome::NotPossible(why),
    };
    match ASK.get() {
        Some(ask) if ask(q, cancel) && !cancel.load(Ordering::Relaxed) => start.run(steps, cancel, progress),
        _ => Outcome::Declined,
    }
}

/// The app's password box as [`Start::run_asking`] takes it.
type Secret<'a> = dyn Fn(&Asked, &dyn Fn() -> bool) -> Option<String> + Sync + 'a;

/// What is started, and through what.
struct Start {
    pkexec: PathBuf,
    program: PathBuf,
}

fn no_pkexec() -> NotPossible {
    NotPossible(crate::tr::tr("Yönetici izni istenemedi: bu sistemde pkexec (polkit) kurulu değil.").to_string())
}

fn not_started(why: &str) -> NotPossible {
    NotPossible(crate::tr::tr("Yönetici yardımcısı başlatılamadı: {why}").replace("{why}", why))
}

impl Start {
    fn of_this_program() -> Result<Start, NotPossible> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let pkexec = std::env::split_paths(&path).map(|d| d.join("pkexec")).find(|p| p.is_absolute() && p.is_file()).ok_or_else(no_pkexec)?;
        let exe = std::env::current_exe().map_err(|e| not_started(&e.to_string()))?;
        let var = |name| std::env::var_os(name).map(PathBuf::from);
        Ok(Start { pkexec, program: program(exe, var("APPIMAGE"), var("APPDIR")) })
    }

    fn run(&self, steps: &[Step], cancel: &AtomicBool, progress: &mut dyn FnMut(u64, &Path)) -> Outcome {
        match ASK_SECRET.get() {
            Some(ask) => self.run_asking(steps, cancel, progress, Some(&|asked, gone| ask(asked, gone))),
            None => self.run_asking(steps, cancel, progress, None),
        }
    }

    /// Starts the helper and waits for it. The password's window is the desktop's own (its polkit agent). Without one `pkexec` asks
    /// in the terminal it runs on: that is one of ours when the app can ask (`secret`, see [`terminal`]), and else that way of asking
    /// is turned off, since it would be the terminal this program was started from, which nobody sees.
    fn run_asking(&self, steps: &[Step], cancel: &AtomicBool, progress: &mut dyn FnMut(u64, &Path), secret: Option<&Secret>) -> Outcome {
        let terminal = secret.and_then(|_| terminal::Terminal::open().inspect_err(|e| log::warn!("administrator helper: no terminal for the password: {e}")).ok());
        let mut command = Command::new(&self.pkexec);
        match &terminal {
            Some(terminal) => terminal.give_to(&mut command),
            None => drop(command.arg("--disable-internal-agent")),
        }
        let child = command
            .arg(&self.program)
            .arg(helper::ARG)
            // (pkexec will not start at all with a shell it does not find in /etc/shells; its messages are read below, in English)
            .env_remove("SHELL")
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Outcome::NotPossible(no_pkexec()),
            Err(e) => return Outcome::NotPossible(not_started(&e.to_string())),
        };
        let (input, output, errors) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let said = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = errors.take(16 << 10).read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        let ended = AtomicBool::new(false);
        let user = std::env::var("USER").unwrap_or_default();
        let (talk, code, declined) = std::thread::scope(|scope| {
            // (what `pkexec` asks on our terminal is asked in the app; a desktop agent asks in its own window and nothing comes here)
            let asking = terminal.zip(secret).map(|(terminal, secret)| {
                let (ended, user) = (&ended, &user);
                scope.spawn(move || terminal.converse(ended, user, &mut |asked| secret(asked, &|| ended.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed))))
            });
            let talk = talk(input, output, steps, cancel, progress, &mut || {
                // (while the password is asked `pkexec` is still the user's to end; its question goes with it)
                let _ = child.kill();
            });
            let code = child.wait().ok().and_then(|s| s.code());
            ended.store(true, Ordering::Relaxed);
            (talk, code, asking.is_some_and(|a| a.join().unwrap_or(false)))
        });
        let said = said.join().unwrap_or_default();
        if !talk.started {
            log::info!("administrator helper: not started, pkexec ended with {code:?}: {}", said.trim());
            return if declined || cancel.load(Ordering::Relaxed) { Outcome::Declined } else { why_not(code, &said) };
        }
        if !talk.ended {
            log::warn!("administrator helper: ended early with {code:?}: {}", said.trim());
            if talk.ends.iter().all(|e| !e.ok && e.failures.is_empty()) {
                return Outcome::NotPossible(ended_early());
            }
        }
        log::info!("administrator helper: {} of {} step(s) done", talk.ends.iter().filter(|e| e.ok).count(), steps.len());
        Outcome::Ran(talk.ends)
    }
}

fn ended_early() -> NotPossible {
    NotPossible(crate::tr::tr("Yönetici yardımcısı işi bitirmeden kapandı").to_string())
}

/// The file root can start: this program's. An AppImage's program is in a mount only the user may read, so there it is the AppImage,
/// which hands its arguments on. (After an update the running program's file has gone, and a new one has its name.)
pub(crate) fn program(exe: PathBuf, appimage: Option<PathBuf>, appdir: Option<PathBuf>) -> PathBuf {
    if let (Some(image), Some(dir)) = (appimage, appdir)
        && image.is_absolute()
        && exe.starts_with(&dir)
    {
        return image;
    }
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(name) if !exe.exists() => name.into(),
        _ => exe,
    }
}

/// What it means that `pkexec` ended without starting the helper: 126, the password's window was closed; 127, everything else, told
/// apart by its message.
fn why_not(code: Option<i32>, said: &str) -> Outcome {
    if code == Some(126) {
        return Outcome::Declined;
    }
    let words = if said.contains("No authentication agent found") {
        crate::tr::tr("Yönetici izni istenemedi: parolayı soracak bir polkit kimlik doğrulama aracısı çalışmıyor. Masaüstünüzün aracısını başlatıp yeniden deneyin.")
    } else if said.contains("Not authorized") {
        crate::tr::tr("Yönetici izni verilmedi: parola kabul edilmedi ya da bu hesabın buna izni yok.")
    } else {
        let line = said.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string);
        return Outcome::NotPossible(not_started(&line.unwrap_or_else(|| format!("pkexec: {}", code.map_or("?".to_string(), |c| c.to_string())))));
    };
    Outcome::NotPossible(NotPossible(words.to_string()))
}

#[derive(Default)]
struct Talk {
    /// The helper ran: the password was right.
    started: bool,
    /// It said that it was done.
    ended: bool,
    ends: Vec<End>,
}

/// Sends the steps and hears how they go. The job is written only once the helper has said that it runs, so a pipe full of steps never
/// waits for somebody to type a password; `stop` ends the question when the operation is cancelled before that. Afterwards the pipe
/// that closes tells the helper to stop.
fn talk(input: impl Write, mut output: impl Read + Send + 'static, steps: &[Step], cancel: &AtomicBool, progress: &mut dyn FnMut(u64, &Path), stop: &mut dyn FnMut()) -> Talk {
    let mut talk = Talk::default();
    talk.ends.resize_with(steps.len(), End::default);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(a) = read_answer(&mut output) {
            if tx.send(a).is_err() {
                break;
            }
        }
    });
    let mut input = Some(input);
    let mut stopped = false;
    loop {
        if !stopped && cancel.load(Ordering::Relaxed) {
            stopped = true;
            input = None;
            if !talk.started {
                stop();
            }
        }
        let answer = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(answer) => answer,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return talk,
        };
        match answer {
            Answer::Started => {
                talk.started = true;
                // (an error here is a helper that is gone, which its silence tells next)
                if let Some(to) = &mut input
                    && let Err(e) = write_job(to, steps)
                {
                    log::warn!("administrator helper: the job could not be handed over: {e}");
                    input = None;
                }
            }
            Answer::Progress { bytes, path } => progress(bytes, &path),
            Answer::Failed { step, errno, path } => {
                if let Some(end) = talk.ends.get_mut(step as usize) {
                    end.failures.push((path, error_of(errno)));
                }
            }
            Answer::Step { step, ok } => {
                if let Some(end) = talk.ends.get_mut(step as usize) {
                    end.ok = ok && end.failures.is_empty();
                }
            }
            Answer::End => talk.ended = true,
        }
    }
}

fn error_of(errno: i32) -> Error {
    match errno {
        // ("stale file handle" to the user)
        libc::ESTALE => Error::other("it changed in the meantime, so it was left as it is"),
        _ => Error::from_raw_os_error(errno),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    thread_local! {
        /// Set by a test: who answers the question on this thread, and what does the work.
        pub(crate) static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }

    pub(crate) struct Hook {
        /// The user. What makes "root" able to do what the user is not (the test runs as one user) is done here as well.
        ask: Box<dyn Fn(&Question) -> bool>,
        /// `None`: the helper's code on a thread of this process, as this user; else a program in `pkexec`'s place.
        start: Option<Start>,
    }

    impl Hook {
        pub(super) fn carry_out(&self, q: Question, steps: &[Step], cancel: &AtomicBool, progress: &mut dyn FnMut(u64, &Path)) -> Outcome {
            if !(self.ask)(&q) {
                return Outcome::Declined;
            }
            let Some(start) = &self.start else {
                let (job_out, job_in) = std::io::pipe().unwrap();
                let (answers_out, mut answers_in) = std::io::pipe().unwrap();
                let helper = std::thread::spawn(move || {
                    let mut job = job_out;
                    job::write_answer(&mut answers_in, &Answer::Started).unwrap();
                    let steps = job::read_job(&mut job).unwrap();
                    let who = unsafe { helper::Who { uid: libc::getuid(), gid: libc::getgid() } };
                    helper::carry_out(&steps, who, &mut answers_in, &AtomicBool::new(false));
                });
                let t = talk(job_in, answers_out, steps, cancel, progress, &mut || {});
                helper.join().unwrap();
                assert!(t.started && t.ended);
                return Outcome::Ran(t.ends);
            };
            start.run(steps, cancel, progress)
        }
    }

    /// Runs `work` with `ask` as the user and the helper's code in this process. The questions that were asked come with the result.
    pub(crate) fn asking<T>(ask: impl Fn(&Question) -> bool + 'static, work: impl FnOnce() -> T) -> (T, Vec<Question>) {
        with_hook(None, ask, work)
    }

    fn with_hook<T>(start: Option<Start>, ask: impl Fn(&Question) -> bool + 'static, work: impl FnOnce() -> T) -> (T, Vec<Question>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        HOOK.set(Some(Hook {
            ask: Box::new(move |q| {
                seen.lock().unwrap().push(q.clone());
                ask(q)
            }),
            start,
        }));
        let done = work();
        HOOK.set(None);
        let asked = std::mem::take(&mut *asked.lock().unwrap());
        (done, asked)
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-elevate-{name}-{}", std::process::id()));
        if let Ok(rd) = std::fs::read_dir(&d) {
            rd.flatten().for_each(|e| set_mode(&e.path(), 0o755));
        }
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub(crate) fn set_mode(p: &Path, m: u32) {
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(m));
    }

    /// A program in `pkexec`'s place: a script with `body`.
    fn fake(d: &Path, body: &str) -> Start {
        let pkexec = d.join("pkexec");
        std::fs::write(&pkexec, format!("#!/bin/sh\n{body}\n")).unwrap();
        set_mode(&pkexec, 0o755);
        Start { pkexec, program: "/opt/its name/rustyfiles".into() }
    }

    /// Runs the script; tried again when another test's child, just being started, still holds the script open for writing.
    fn run(start: &Start, cancel: &AtomicBool) -> Outcome {
        let steps = [Step::NewFile { at: Place::of(Path::new("/tmp/x")).unwrap() }];
        for _ in 0..50 {
            match start.run(&steps, cancel, &mut |_, _| {}) {
                Outcome::NotPossible(why) if why.0.contains("os error 26") => std::thread::sleep(Duration::from_millis(20)),
                other => return other,
            }
        }
        panic!("the script stayed busy");
    }

    fn words(o: Outcome) -> String {
        match o {
            Outcome::NotPossible(why) => why.0,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_password_window_that_is_closed_is_a_no() {
        let d = scratch("dismissed");
        let start = fake(&d, "echo 'Error executing command as another user: Request dismissed' >&2; exit 126");
        assert!(matches!(run(&start, &AtomicBool::new(false)), Outcome::Declined));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn what_pkexec_cannot_do_is_told_in_words() {
        let d = scratch("words");
        let no = AtomicBool::new(false);
        let agent = fake(&d, "echo 'Error executing command as another user: No authentication agent found.' >&2; exit 127");
        assert!(words(run(&agent, &no)).contains("polkit kimlik doğrulama aracısı çalışmıyor"));
        let refused = fake(&d, "printf 'Error executing command as another user: Not authorized\\n\\nThis incident has been reported.\\n' >&2; exit 127");
        assert!(words(run(&refused, &no)).contains("parola kabul edilmedi"));
        let other = fake(&d, "echo 'Error getting authority: no polkitd' >&2; exit 127");
        assert!(words(run(&other, &no)).ends_with("Error getting authority: no polkitd"));
        assert!(words(run(&fake(&d, "exit 127"), &no)).ends_with("pkexec: 127"));
        // the helper's own refusal, and one that said nothing it should have
        assert!(words(run(&fake(&d, "exit 10"), &no)).ends_with("pkexec: 10"));
        assert!(words(run(&fake(&d, "echo hello; exit 0"), &no)).ends_with("pkexec: 0"));
        // it started and then died
        let died = fake(&d, r"printf '\001\000\000\000\001'; exit 1");
        assert_eq!(words(run(&died, &no)), ended_early().0);
        // no pkexec at all
        let none = Start { pkexec: d.join("not there"), program: "/x".into() };
        assert_eq!(words(run(&none, &no)), no_pkexec().0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_copy_that_cannot_be_offered_says_why_before_its_errors() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = scratch("why");
        std::fs::write(d.join("a"), b"a").unwrap();
        std::fs::create_dir(d.join("closed")).unwrap();
        set_mode(&d.join("closed"), 0o555);
        for _ in 0..50 {
            let start = fake(&d, "echo 'Error executing command as another user: No authentication agent found.' >&2; exit 127");
            let t = crate::fileops::Tracker::new(Box::new(|_, _, _| {}), Arc::default());
            let work = || crate::ops::transfer(crate::fileops::Transfer::Copy, &[d.join("a")], &d.join("closed"), &t);
            let said = with_hook(Some(start), |_| true, work).0.unwrap_err().to_string();
            // (another test's child, just being started, may still hold the script open: see `run`)
            if said.contains("os error 26") {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let (why, errors) = said.split_once('\n').unwrap();
            assert!(why.contains("polkit kimlik doğrulama aracısı çalışmıyor"), "{said}");
            assert!(errors.starts_with("1 item(s) failed:") && errors.contains("Permission denied"), "{said}");
            set_mode(&d.join("closed"), 0o755);
            std::fs::remove_dir_all(&d).unwrap();
            return;
        }
        panic!("the script stayed busy");
    }

    #[test]
    fn pkexec_gets_the_program_and_the_one_argument_and_no_terminal_question() {
        let d = scratch("args");
        let start = fake(&d, r#"printf '%s\n' "$#" "$1" "$2" "$3" "[$SHELL]" "$LC_ALL" > "${0%/*}/args"; exit 126"#);
        run(&start, &AtomicBool::new(false));
        let args = std::fs::read_to_string(d.join("args")).unwrap();
        assert_eq!(args.lines().collect::<Vec<_>>(), ["3", "--disable-internal-agent", "/opt/its name/rustyfiles", helper::ARG, "[]", "C"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A `pkexec` on a desktop without an agent: it asks on its terminal, as the real one does, and starts the helper or refuses.
    const ASKS: &str = r#"[ "$1" = --disable-internal-agent ] && { echo 'Error executing command as another user: No authentication agent found.' >&2; exit 127; }
printf '==== AUTHENTICATING FOR org.freedesktop.policykit.exec ====\nAuthenticating as: Ada Lovelace,,, (ada)\nPassword: ' > /dev/tty
IFS= read -r pw < /dev/tty
[ "$pw" = 'open sesame' ] || { printf 'Error executing command as another user: Not authorized\n' >&2; exit 127; }
printf '\001\000\000\000\001'; exit 1"#;

    fn run_asking(start: &Start, secret: &Secret) -> Outcome {
        let steps = [Step::NewFile { at: Place::of(Path::new("/tmp/x")).unwrap() }];
        for _ in 0..50 {
            match start.run_asking(&steps, &AtomicBool::new(false), &mut |_, _| {}, Some(secret)) {
                Outcome::NotPossible(why) if why.0.contains("os error 26") => std::thread::sleep(Duration::from_millis(20)),
                other => return other,
            }
        }
        panic!("the script stayed busy");
    }

    #[test]
    fn without_a_desktop_agent_the_app_asks_for_the_password_itself() {
        let d = scratch("asks");
        let start = fake(&d, ASKS);
        // nobody to ask: as it always was
        assert!(words(run(&start, &AtomicBool::new(false))).contains("polkit kimlik doğrulama aracısı çalışmıyor"));
        // the right password starts the helper (this one ends at once, which is how the test knows that it started)
        let asked = Mutex::new(Vec::new());
        let right = run_asking(&start, &|a, _| {
            asked.lock().unwrap().push(a.clone());
            Some("open sesame".into())
        });
        assert_eq!(words(right), ended_early().0);
        assert_eq!(*asked.lock().unwrap(), [Asked { prompt: "Password".into(), who: Some("ada".into()) }]);
        // a wrong one is told as that, and no answer is a no
        assert!(words(run_asking(&start, &|_, _| Some("guess".into()))).contains("parola kabul edilmedi"));
        assert!(matches!(run_asking(&start, &|_, _| None), Outcome::Declined));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cancelling_the_operation_takes_the_password_window_away() {
        let d = scratch("cancel");
        let start = fake(&d, "exec sleep 30");
        let cancel = Arc::new(AtomicBool::new(false));
        let (later, began) = (cancel.clone(), Instant::now());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            later.store(true, Ordering::Relaxed);
        });
        assert!(matches!(run(&start, &cancel), Outcome::Declined));
        assert!(began.elapsed() < Duration::from_secs(10));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn root_starts_the_appimage_and_not_the_program_in_its_mount() {
        let p = |s: &str| PathBuf::from(s);
        let exe = p("/tmp/.mount_rust/usr/bin/rustyfiles");
        assert_eq!(program(exe.clone(), Some(p("/home/a/rf.AppImage")), Some(p("/tmp/.mount_rust"))), p("/home/a/rf.AppImage"));
        // (another AppImage's variables, inherited from the program that started this one)
        assert_eq!(program(p("/usr/bin/rustyfiles"), Some(p("/home/a/other.AppImage")), Some(p("/tmp/.mount_other"))), p("/usr/bin/rustyfiles"));
        assert_eq!(program(exe.clone(), None, None), exe);
        assert_eq!(program(p("/not/there/rustyfiles (deleted)"), None, None), p("/not/there/rustyfiles"));
    }

    #[test]
    fn a_new_item_or_name_in_a_closed_folder_is_asked_about_and_then_made() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = scratch("closed");
        let closed = d.join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("old"), b"old").unwrap();
        let work = |yes: bool| {
            set_mode(&closed, 0o555);
            let open = closed.clone();
            let answer = move |_: &Question| {
                if yes {
                    set_mode(&open, 0o755);
                }
                yes
            };
            asking(answer, || {
                let folder = crate::fileops::new_folder(&closed, "folder");
                set_mode(&closed, 0o555);
                let file = crate::fileops::new_file(&closed, "file");
                set_mode(&closed, 0o555);
                let text = crate::fileops::new_text_file(&closed, "text.txt");
                set_mode(&closed, 0o555);
                (folder, file, text, crate::fileops::rename(&closed.join("old"), "new"))
            })
        };
        // no: each says what it always said
        let ((folder, file, text, renamed), asked) = work(false);
        for e in [folder.unwrap_err(), file.unwrap_err(), text.unwrap_err(), renamed.unwrap_err()] {
            assert_eq!(e.downcast_ref::<Error>().map(Error::kind), Some(std::io::ErrorKind::PermissionDenied));
        }
        assert_eq!(asked.iter().map(|q| q.act).collect::<Vec<_>>(), [Act::NewFolder, Act::NewFile, Act::NewFile, Act::Rename]);
        assert_eq!((&asked[3].items, &asked[3].folder), (&vec![closed.join("old")], &closed));
        // yes
        let ((folder, file, text, renamed), _) = work(true);
        assert_eq!((folder.unwrap(), file.unwrap(), text.unwrap()), (closed.join("folder"), closed.join("file"), closed.join("text.txt")));
        assert!(renamed.unwrap());
        assert!(closed.join("folder").is_dir() && closed.join("file").is_file() && closed.join("new").is_file() && !closed.join("old").exists());
        set_mode(&closed, 0o755);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_error_root_would_meet_too_is_not_asked_about() {
        let d = scratch("not-asked");
        std::fs::write(d.join("a"), b"a").unwrap();
        std::fs::write(d.join("b"), b"b").unwrap();
        let ((), asked) = asking(|_| true, || {
            assert!(crate::fileops::rename(&d.join("a"), "b").is_err());
            assert!(crate::fileops::rename(&d.join("missing"), "c").is_err());
            assert!(crate::fileops::new_file(&d, "a").is_err());
            // "not permitted" although the user may write there: a disk without links, a file marked unchangeable
            let eperm = Error::from_raw_os_error(libc::EPERM);
            assert_eq!(transfer_step(false, &d.join("a"), &d.join("c"), None, false, &eperm), None);
            assert_eq!(delete_step(&d.join("a"), false, &eperm), None);
            // the system's own folders
            let eacces = Error::from_raw_os_error(libc::EACCES);
            assert_eq!(delete_step(Path::new("/usr"), true, &eacces), None);
            assert_eq!(transfer_step(true, Path::new("/etc"), &d.join("etc"), None, false, &eacces), None);
        });
        assert_eq!(asked, []);
        // nobody to ask: nothing is offered
        assert_eq!(delete_step(Path::new("/usr/bin"), false, &Error::from_raw_os_error(libc::EACCES)), None);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
