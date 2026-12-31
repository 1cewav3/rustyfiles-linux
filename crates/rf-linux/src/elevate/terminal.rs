//! A terminal of our own for `pkexec`, so that the password can be asked on a desktop that has no program to ask for it.
//!
//! WHY. `pkexec` has the desktop's polkit agent ask for the password. Many desktops have none running: a bare compositor (niri,
//! sway, river), a window manager, a session someone put together themselves. There `pkexec` falls back to asking in the terminal
//! it was started from, and a program started from a launcher has no terminal, so it ended with "No authentication agent found"
//! and nothing a person could do about it in the window.
//!
//! HOW. `pkexec` is given a terminal that nobody sees, a pseudo-terminal whose other end this program holds. With a desktop agent
//! nothing is ever written there. Without one, `pkexec`'s own question appears on it ("Password: "), [`Terminal::converse`] reads
//! it, has the app ask in its window, and types the answer in, as a person at a terminal would. The password is checked by polkit
//! and PAM as always; this program only carries it across and keeps nothing.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long the terminal has to be still before its last line counts as a question: `pkexec` writes the question and only then
/// switches the terminal to hide what is typed, which throws away what was typed before.
const STILL: Duration = Duration::from_millis(250);

/// What is asked on the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The question as written, without its colon: "Password" most often, anything a PAM module asks otherwise.
    pub prompt: String,
    /// The account whose password it is, when the terminal said so.
    pub who: Option<String>,
}

pub(crate) struct Terminal {
    ours: File,
    theirs: CString,
}

impl Terminal {
    pub(crate) fn open() -> std::io::Result<Terminal> {
        let last = std::io::Error::last_os_error;
        // SAFETY: plain libc calls on a descriptor owned from the first line on; `name` is as long as it is said to be
        unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(last());
            }
            let ours = File::from_raw_fd(fd);
            if libc::grantpt(fd) != 0 || libc::unlockpt(fd) != 0 {
                return Err(last());
            }
            let mut name = [0 as libc::c_char; 128];
            if libc::ptsname_r(fd, name.as_mut_ptr(), name.len()) != 0 {
                return Err(last());
            }
            // Nothing typed is ever written back: the password would come out of our end again.
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) == 0 {
                t.c_lflag &= !(libc::ECHO | libc::ECHONL);
                libc::tcsetattr(fd, libc::TCSANOW, &t);
            }
            Ok(Terminal { ours, theirs: CStr::from_ptr(name.as_ptr()).to_owned() })
        }
    }

    /// Makes this the terminal `cmd` runs on (its `/dev/tty`). Its input and output stay what they are.
    pub(crate) fn give_to(&self, cmd: &mut Command) {
        let theirs = self.theirs.clone();
        // SAFETY: between fork and exec only calls that are safe there (setsid, open, ioctl, close), on memory made before
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let fd = libc::open(theirs.as_ptr(), libc::O_RDWR);
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // (the first terminal the first process of a session opens is the session's on Linux; said by name for where it is not)
                libc::ioctl(fd, libc::TIOCSCTTY, 0);
                libc::close(fd);
                Ok(())
            });
        }
    }

    /// Reads the terminal until `ended` and answers what is asked on it with `answer`. No answer ends the program on the terminal
    /// (Ctrl+C, as a person would), and that is what this returns: whether the person said no.
    pub(crate) fn converse(mut self, ended: &AtomicBool, user: &str, answer: &mut dyn FnMut(&Asked) -> Option<String>) -> bool {
        let (mut text, mut last, mut declined) = (String::new(), Instant::now(), false);
        let mut buf = [0u8; 1024];
        while !ended.load(Ordering::Relaxed) {
            let mut fds = [libc::pollfd { fd: self.ours.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            // SAFETY: one valid pollfd
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 1, 50) };
            if n > 0 && fds[0].revents & libc::POLLIN != 0 {
                match self.ours.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        text.push_str(&String::from_utf8_lossy(&buf[..n]).replace('\r', ""));
                        last = Instant::now();
                    }
                    _ => std::thread::sleep(Duration::from_millis(30)),
                }
            } else if n > 0 {
                // (nobody has the other end open at the moment: between the start and `pkexec` opening it, and after it ended)
                std::thread::sleep(Duration::from_millis(30));
            }
            if declined || last.elapsed() < STILL {
                continue;
            }
            let Some(question) = question(&text) else { continue };
            let reply = match identity(&text, user) {
                Some(n) if question.starts_with("Choose identity") => Some(n.to_string()),
                _ => answer(&Asked { prompt: question.trim_end_matches(':').to_string(), who: who(&text) }),
            };
            text.clear();
            match reply {
                Some(reply) => {
                    let mut bytes = reply.into_bytes();
                    bytes.push(b'\n');
                    let _ = self.ours.write_all(&bytes);
                    // (not left in memory longer than it takes)
                    bytes.fill(0);
                }
                None => {
                    declined = true;
                    let _ = self.ours.write_all(b"\x03");
                }
            }
        }
        declined
    }
}

/// The question the terminal waits with: its last line, when that is not a finished one.
fn question(text: &str) -> Option<&str> {
    let line = text.rsplit('\n').next()?.trim();
    (!line.is_empty()).then_some(line)
}

/// Whose password is asked: "Authenticating as: Ada Lovelace,,, (ada)" is ada.
fn who(text: &str) -> Option<String> {
    let said = text.lines().rev().find_map(|l| l.trim().strip_prefix("Authenticating as:"))?.trim();
    let name = match said.rsplit_once('(') {
        Some((_, account)) if account.ends_with(')') => account.trim_end_matches(')'),
        _ => said.split(',').next().unwrap_or(said),
    };
    (!name.trim().is_empty()).then(|| name.trim().to_string())
}

/// Which of the accounts offered is taken where polkit lets several administrators answer ("Choose identity to authenticate as
/// (1-2):"): the person's own, else the first.
fn identity(text: &str, user: &str) -> Option<u32> {
    let offered: Vec<(u32, &str)> = text.lines().filter_map(|l| l.trim().split_once('.')).filter_map(|(n, name)| Some((n.trim().parse().ok()?, name.trim()))).collect();
    let own = |name: &str| name == user || name.ends_with(&format!("({user})"));
    offered.iter().find(|(_, name)| own(name)).or(offered.first()).map(|(n, _)| *n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "==== AUTHENTICATING FOR org.freedesktop.policykit.exec ====\nAuthentication is needed to run `/usr/bin/rustyfiles --as-administrator' as the super user\nAuthenticating as: Ada Lovelace,,, (ada)\nPassword: ";
    const SEVERAL: &str = "==== AUTHENTICATING FOR org.freedesktop.policykit.exec ====\nMultiple identities can be used for authentication:\n 1.  Charles Babbage,,, (charles)\n 2.  Ada Lovelace,,, (ada)\nChoose identity to authenticate as (1-2): ";

    #[test]
    fn the_last_unfinished_line_is_the_question() {
        assert_eq!(question(ONE), Some("Password:"));
        assert_eq!(question("==== AUTHENTICATING FOR x ====\n"), None);
        assert_eq!(question(""), None);
        assert_eq!(question("Verification code: "), Some("Verification code:"));
    }

    #[test]
    fn the_account_is_read_from_what_the_terminal_says() {
        assert_eq!(who(ONE).as_deref(), Some("ada"));
        assert_eq!(who("Authenticating as: root\nPassword: ").as_deref(), Some("root"));
        assert_eq!(who("Password: "), None);
    }

    #[test]
    fn of_several_administrators_the_person_is_chosen_else_the_first() {
        assert_eq!(identity(SEVERAL, "ada"), Some(2));
        assert_eq!(identity(SEVERAL, "grace"), Some(1));
        assert_eq!(identity(" 1.  root\n 2.  ada\nChoose identity to authenticate as (1-2): ", "ada"), Some(2));
        assert_eq!(identity(ONE, "ada"), None);
    }

    /// A program on the terminal as `pkexec` is: it asks on `/dev/tty` and reads the answer there.
    fn on_terminal(script: &str, answer: Option<&str>) -> (std::process::ExitStatus, Vec<Asked>, bool) {
        let terminal = Terminal::open().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script).stdin(std::process::Stdio::null());
        terminal.give_to(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let (ended, mut asked) = (AtomicBool::new(false), Vec::new());
        let (status, declined) = std::thread::scope(|s| {
            let talk = s.spawn(|| {
                terminal.converse(&ended, "ada", &mut |a| {
                    asked.push(a.clone());
                    answer.map(str::to_string)
                })
            });
            let status = child.wait().unwrap();
            ended.store(true, Ordering::Relaxed);
            (status, talk.join().unwrap())
        });
        (status, asked, declined)
    }

    #[test]
    fn a_question_on_the_terminal_is_asked_and_its_answer_typed_in() {
        let script = "printf 'Authenticating as: Ada Lovelace,,, (ada)\\nPassword: ' > /dev/tty; IFS= read -r pw < /dev/tty; [ \"$pw\" = 'open sesame' ]";
        let (status, asked, declined) = on_terminal(script, Some("open sesame"));
        assert!(status.success() && !declined, "{status:?}");
        assert_eq!(asked, [Asked { prompt: "Password".into(), who: Some("ada".into()) }]);
        let (status, ..) = on_terminal(script, Some("wrong"));
        assert_eq!(status.code(), Some(1));
    }

    #[test]
    fn several_administrators_are_chosen_from_without_asking_and_then_the_password_is_asked() {
        let script = "printf ' 1.  root\\n 2.  ada\\nChoose identity to authenticate as (1-2): ' > /dev/tty; read -r n < /dev/tty; printf 'Authenticating as: ada\\nPassword: ' > /dev/tty; read -r pw < /dev/tty; [ \"$n$pw\" = 2secret ]";
        let (status, asked, _) = on_terminal(script, Some("secret"));
        assert!(status.success(), "{status:?}");
        assert_eq!(asked.len(), 1);
    }

    #[test]
    fn no_answer_ends_the_program_that_asks() {
        use std::os::unix::process::ExitStatusExt;
        let began = Instant::now();
        let (status, asked, declined) = on_terminal("printf 'Password: ' > /dev/tty; read -r pw < /dev/tty; sleep 30", None);
        assert!(declined && asked.len() == 1);
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    /// The real `pkexec`, on a desktop where no agent runs: it asks on our terminal, and "no" ends it. Run by hand
    /// (`-- --ignored`): where an agent runs, its window comes up instead and has to be closed. Nothing is started as root.
    #[test]
    #[ignore]
    fn the_real_pkexec_asks_on_our_terminal_and_takes_no_for_an_answer() {
        use std::os::unix::process::ExitStatusExt;
        let terminal = Terminal::open().unwrap();
        let mut cmd = Command::new("pkexec");
        cmd.arg("/bin/true").env("LC_ALL", "C").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
        terminal.give_to(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let (ended, mut asked) = (AtomicBool::new(false), Vec::new());
        let (status, declined) = std::thread::scope(|s| {
            let talk = s.spawn(|| {
                terminal.converse(&ended, &std::env::var("USER").unwrap_or_default(), &mut |a| {
                    asked.push(a.clone());
                    None
                })
            });
            let status = child.wait().unwrap();
            ended.store(true, Ordering::Relaxed);
            (status, talk.join().unwrap())
        });
        println!("asked: {asked:?}, ended with {status:?}");
        assert!(declined && asked.len() == 1 && asked[0].prompt == "Password", "{asked:?}");
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    }

    #[test]
    fn what_is_typed_does_not_come_back_and_a_program_that_asks_nothing_is_left_alone() {
        let (status, asked, declined) = on_terminal("echo to nobody > /dev/tty; exit 3", Some("never"));
        assert_eq!((status.code(), asked.len(), declined), (Some(3), 0, false));
        // the answer is not written back to our end, where the next question would be read
        let script = "printf 'Password: ' > /dev/tty; read -r pw < /dev/tty; sleep 0.6; printf 'Again: ' > /dev/tty; read -r again < /dev/tty";
        let (_, asked, _) = on_terminal(script, Some("hunter2"));
        assert_eq!(asked.iter().map(|a| a.prompt.as_str()).collect::<Vec<_>>(), ["Password", "Again"]);
    }
}
