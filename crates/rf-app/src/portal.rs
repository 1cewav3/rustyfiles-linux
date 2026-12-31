//! `rustyfiles --portal`: the process that answers the desktop portal when a program asks for a file (issues 4566 and 4658; the bus's
//! side is `rf_linux::file_chooser`). It has no window: for each request it starts `rustyfiles --pick <socket>`, as the dialog DLL
//! does on Windows with a pipe, so a rustyfiles that runs already shows the window at once, and a picker that ends badly takes no
//! other request with it.

use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use rf_win::file_chooser::{self, Mode, Pick, Picked, Setup};
use rustyfiles_dialog::proto;

/// Answers until the session ends, or until nobody has asked for a while in a process the bus started. The process's exit code.
pub fn run() -> i32 {
    match file_chooser::serve(Arc::new(pick), file_chooser::idle_limit(), file_chooser::pickers_run) {
        Ok(()) => 0,
        // (the session ended, and its bus with it)
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => 0,
        Err(e) => {
            log::warn!("portal: {e}");
            1
        }
    }
}

fn pick(pick: &Pick, closed: &UnixStream) -> Picked {
    match ask(pick, closed) {
        Ok(Some(answer)) => picked(answer, pick),
        // (taken back: nobody reads this)
        Ok(None) => Picked::Cancelled,
        Err(e) => {
            log::warn!("portal: the window for a request did not answer: {e}");
            Picked::Failed
        }
    }
}

fn ask(pick: &Pick, closed: &UnixStream) -> std::io::Result<Option<proto::Response>> {
    let start = |socket: &std::path::Path| {
        Command::new(std::env::current_exe()?)
            .arg("--pick")
            .arg(socket)
            // (they say how this process was started, not that one)
            .env_remove("DBUS_STARTER_ADDRESS")
            .env_remove("DBUS_STARTER_BUS_TYPE")
            .stdin(Stdio::null())
            .spawn()
    };
    let Some(mut picker) = file_chooser::connect(start, closed)? else { return Ok(None) };
    proto::write_msg(&mut picker, &request(pick))?;
    // (when it was taken back, letting go of the socket closes the window)
    if file_chooser::wait(&picker, closed) { proto::read_msg(&mut picker).map(Some) } else { Ok(None) }
}

fn request(pick: &Pick) -> proto::Request {
    proto::Request {
        mode: match pick.mode {
            Mode::Open => proto::Mode::Open,
            Mode::Save => proto::Mode::Save,
            Mode::Folder => proto::Mode::Folder,
        },
        multi: pick.multi,
        title: pick.title.clone(),
        ok_label: pick.ok_label.clone(),
        folder: pick.folder.as_ref().map(|f| f.to_string_lossy().into_owned()),
        file_name: pick.file_name.clone(),
        filters: pick.filters.iter().map(|f| proto::Filter { name: f.name.clone(), spec: f.spec.clone() }).collect(),
        filter_index: pick.filter as u32 + 1,
        // the portal has no question of its own: a program writes over the file it is given
        overwrite_prompt: pick.mode == Mode::Save,
        app: pick.app.clone(),
        folder_from_app: Some(pick.folder.is_some()),
        ..Default::default()
    }
}

fn picked(answer: proto::Response, pick: &Pick) -> Picked {
    if !answer.ok || answer.paths.is_empty() {
        return Picked::Cancelled;
    }
    Picked::Files { uris: answer.paths, filter: (answer.filter_index.max(1) as usize - 1).min(pick.filters.len()) }
}

/// Settings' "Open and Save windows": how the desktop portal is set up, as it was found last.
static SETUP: AtomicU8 = AtomicU8::new(0);

/// The setup, and a look at the disk for the next time it is asked for: the user edits `portals.conf` beside this window.
pub fn setup() -> Setup {
    static LOOKED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let mut looked = LOOKED.lock().unwrap_or_else(|e| e.into_inner());
    if looked.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1)) {
        *looked = Some(std::time::Instant::now());
        let _ = std::thread::Builder::new().name("portal-setup".into()).spawn(refresh_setup);
    }
    match SETUP.load(Ordering::Relaxed) {
        0 => Setup::NotInstalled,
        1 => Setup::NotChosen,
        _ => Setup::Chosen,
    }
}

/// Settings' switch: makes rustyfiles the Open and Save window of other programs, or takes that back. The files are written on a
/// background thread; the windows are drawn again when the switch's new state is known, and a failure is told in `window`.
pub fn turn(on: bool, window: gpui::AnyWindowHandle, cx: &mut gpui::App) {
    let work = cx.background_executor().spawn(async move {
        let done = file_chooser::turn(on);
        refresh_setup();
        done
    });
    cx.spawn(async move |cx| {
        let done = work.await;
        cx.update(|cx| {
            if let Err(e) = done {
                log::warn!("portal: the switch could not be turned {}: {e}", if on { "on" } else { "off" });
                let _ = window.update(cx, |_, window, cx| crate::prompt::notice(crate::t!("Aç / Kaydet pencerelerinde rustyfiles"), e.to_string(), window, cx));
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

pub fn refresh_setup() {
    let now = file_chooser::setup();
    SETUP.store(match now {
        Setup::NotInstalled => 0,
        Setup::NotChosen => 1,
        Setup::Chosen => 2,
    }, Ordering::Relaxed);
    crate::FILE_DIALOGS.store(now == Setup::Chosen, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_reaches_the_picker_whole_and_its_answer_comes_back() {
        let asked = Pick {
            mode: Mode::Save,
            title: "Save".into(),
            folder: Some("/data".into()),
            file_name: "a.png".into(),
            filters: vec![file_chooser::Filter { name: "PNG".into(), spec: "*.png".into() }, file_chooser::Filter { name: "All".into(), spec: "*".into() }],
            filter: 1,
            ..Default::default()
        };
        let r = request(&asked);
        assert_eq!((r.mode, r.overwrite_prompt, r.filter_index, r.folder.as_deref(), r.folder_from_app), (proto::Mode::Save, true, 2, Some("/data"), Some(true)));
        assert!(!request(&Pick::default()).overwrite_prompt);
        let answer = |ok, filter_index| proto::Response { ok, paths: vec!["file:///data/a.png".into()], filter_index, windows: false };
        assert_eq!(picked(answer(true, 2), &asked), Picked::Files { uris: vec!["file:///data/a.png".into()], filter: 1 });
        assert_eq!(picked(answer(false, 2), &asked), Picked::Cancelled);
    }
}
