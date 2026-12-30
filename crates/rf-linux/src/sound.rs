//! The desktop's own sounds, looked up by name in the user's sound theme (freedesktop's Sound Theme and Sound Naming
//! specifications): what the user hears for the same event in other programs, and nothing when the theme has no sound for it, no
//! theme is installed, or the desktop's event sounds are off. rf-win's `sound` plays Windows' sound scheme the same way.
//!
//! The file is found here rather than by `canberra-gtk-play`, which knows the same rules: that one is a GTK program (it needs a
//! display and is often not installed), while every PipeWire or PulseAudio desktop has a player for a plain file.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::desktop_settings::{desktop_is, gsettings, ini_value, kde_value};

/// "Notification.Default" on Windows. It is played as a long copy ends, for which the naming specification has `complete-…`
/// (`complete` is what the common themes ship), and when another computer offers a file: a theme without it has the general
/// `message` or, older ones, only the sound of an information dialog.
const NOTIFY: &[&str] = &["complete", "message", "dialog-information"];
/// "Critical Stop" on Windows. The specification's one sound for "an error condition".
const ERROR: &[&str] = &["dialog-error"];

/// The notification sound, without waiting for it.
pub fn notify() {
    play(NOTIFY);
}

/// The error sound, without waiting for it.
pub fn error() {
    play(ERROR);
}

fn play(names: &'static [&'static str]) {
    // (rf-win's `notify` and `error` do not look at this; it is set to keep a test copy quiet, which these are part of)
    if std::env::var_os("RUSTYFILES_MUTE").is_some() {
        return;
    }
    // A thread for the whole of it: the settings may need a process, the lookup reads the disk, and the player has to be waited
    // for or it stays behind as a zombie.
    let _ = std::thread::Builder::new().name("rf-sound".into()).spawn(move || {
        let Some(theme) = sound_theme() else { return };
        let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|n| set(n)).unwrap_or_default();
        let data = crate::openwith::Dirs::from_env().data;
        match find(names, &theme, &locale, &data) {
            Some(file) => {
                if !play_file(&file) {
                    log::debug!("sound: no player could play {}", file.display());
                }
            }
            None => log::debug!("sound: the theme {theme} has no sound for {}", names[0]),
        }
    });
}

/// The user's sound theme; `None` when the desktop's event sounds are turned off.
fn sound_theme() -> Option<String> {
    if desktop_is(&["KDE"]) {
        return kde_theme(kde_value("Sounds", "Enable"), kde_value("Sounds", "Theme"));
    }
    // (Cinnamon and MATE keep settings of their own; the others, and a bare window manager, share GNOME's)
    let schema = if desktop_is(&["X-Cinnamon", "Cinnamon"]) {
        "org.cinnamon.desktop.sound"
    } else if desktop_is(&["MATE"]) {
        "org.mate.sound"
    } else {
        "org.gnome.desktop.sound"
    };
    gsettings_theme(&gsettings(schema))
}

fn kde_theme(enabled: Option<String>, theme: Option<String>) -> Option<String> {
    // (`ocean` is Plasma 6's own default, which it does not write down)
    (enabled.as_deref() != Some("false")).then(|| theme.unwrap_or_else(|| "ocean".into()))
}

fn gsettings_theme(settings: &[(String, String)]) -> Option<String> {
    let value = |key: &str| settings.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    (value("event-sounds") != Some("false")).then(|| value("theme-name").filter(|t| !t.is_empty()).unwrap_or("freedesktop").to_string())
}

// ---------------------------------------------------------------------------------------------------------------------
// The lookup
// ---------------------------------------------------------------------------------------------------------------------

/// The file of the first of `names` that the theme has a sound for. `data`: the data folders, most important first.
fn find(names: &[&str], theme: &str, locale: &str, data: &[PathBuf]) -> Option<PathBuf> {
    let bases: Vec<PathBuf> = data.iter().map(|d| d.join("sounds")).collect();
    let themes = with_parents(theme, &bases);
    let locales = locales(locale);
    for name in names {
        for (theme, dirs) in &themes {
            if let Some(file) = in_theme(name, theme, dirs, &locales, &bases) {
                // (a file `complete.disabled` is the user's, or the theme's, way to have no sound for the event)
                return file.extension().is_none_or(|e| e != "disabled").then_some(file);
            }
        }
    }
    None
}

/// The theme and what it inherits, in the order they are asked, each with its folders: the theme, its parents with theirs, then
/// `freedesktop`, which every theme falls back to, and last the sounds that lie outside any theme (named "" here).
fn with_parents(theme: &str, bases: &[PathBuf]) -> Vec<(String, Vec<String>)> {
    fn add(theme: &str, bases: &[PathBuf], out: &mut Vec<(String, Vec<String>)>) {
        // (a theme may name itself or its child as its parent; a name is one folder, never a path)
        if theme.is_empty() || theme.starts_with('.') || theme.contains('/') || out.iter().any(|(t, _)| t == theme) {
            return;
        }
        let Some(index) = bases.iter().find_map(|b| std::fs::read_to_string(b.join(theme).join("index.theme")).ok()) else { return };
        let list = |key: &str| -> Vec<String> {
            let v = ini_value(&index, "Sound Theme", key).unwrap_or_default();
            // (the specification says commas; a few themes use the semicolons of desktop files)
            v.split([',', ';']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
        };
        let mut dirs: Vec<String> = list("Directories").into_iter().filter(|d| !d.starts_with('/') && !d.split('/').any(|c| c == "..")).collect();
        // Stereo before the ones made for no output in particular; the ones for a surround set are left out, as the player would
        // have to mix them down.
        let rank = |d: &String| match ini_value(&index, d, "OutputProfile").as_deref() {
            Some("stereo") => 0,
            None | Some("") => 1,
            Some(_) => 2,
        };
        dirs.retain(|d| rank(d) < 2);
        dirs.sort_by_key(rank);
        out.push((theme.to_string(), dirs));
        for parent in list("Inherits") {
            add(&parent, bases, out);
        }
    }
    let mut out = Vec::new();
    // `freedesktop` is asked last even when a parent in the middle names it: only the theme being itself puts it first
    add(theme, bases, &mut out);
    if theme != "freedesktop" {
        out.retain(|(t, _)| t != "freedesktop");
        add("freedesktop", bases, &mut out);
    }
    out.push((String::new(), vec![String::new()]));
    out
}

/// The folders a localized sound may be in, most exact first, "C", and last the theme's folder itself: `de_AT.UTF-8@euro` gives
/// `de_AT@euro`, `de_AT`, `de`.
fn locales(locale: &str) -> Vec<String> {
    let (rest, modifier) = locale.split_once('@').map_or((locale, None), |(r, m)| (r, Some(m)));
    let base = rest.split('.').next().unwrap_or_default();
    let mut out = Vec::new();
    if !base.is_empty() && base != "POSIX" && !base.contains('/') && !base.starts_with('.') {
        out.extend(modifier.filter(|m| !m.contains('/')).map(|m| format!("{base}@{m}")));
        out.push(base.to_string());
        out.extend(base.split_once('_').map(|(l, _)| l.to_string()));
    }
    out.retain(|l| l != "C");
    out.extend(["C".to_string(), String::new()]);
    out
}

/// `name` in one theme, then what is left of it without its last `-word`: a theme's own general sound comes before its parent's
/// exact one, so that the sounds keep one style.
fn in_theme(name: &str, theme: &str, dirs: &[String], locales: &[String], bases: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        for base in bases {
            let folder = base.join(theme).join(dir);
            if !folder.is_dir() {
                continue;
            }
            let mut name = name;
            loop {
                for locale in locales {
                    for ext in ["disabled", "oga", "ogg", "wav"] {
                        let file = folder.join(locale).join(format!("{name}.{ext}"));
                        if file.is_file() {
                            return Some(file);
                        }
                    }
                }
                let Some((shorter, _)) = name.rsplit_once('-') else { break };
                name = shorter;
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------------------------------
// The player
// ---------------------------------------------------------------------------------------------------------------------

/// The programs that can play `file`, best first. PipeWire's and PulseAudio's are told it is an event sound, which goes by the
/// "System sounds" volume; `aplay` (bare ALSA) reads WAV alone.
fn players(file: &Path) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut out = vec![
        ("pw-play", vec!["--media-role=Notification"]),
        ("paplay", vec!["--property=media.role=event"]),
        ("canberra-gtk-play", vec!["--file"]),
    ];
    if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")) {
        out.push(("aplay", vec!["--quiet"]));
    }
    out
}

/// Plays `file` to its end with the first player that is installed and works (`pw-play` may be there without PipeWire running).
fn play_file(file: &Path) -> bool {
    players(file).into_iter().filter(|(program, _)| crate::on_path(program)).any(|(program, args)| {
        Command::new(program)
            .args(args)
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Scratch {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("rf-sound-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn file(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        /// A theme in the data folder `data` with one folder, `stereo`.
        fn theme(&self, data: &str, name: &str, inherits: &str) {
            let inherits = if inherits.is_empty() { String::new() } else { format!("Inherits={inherits}\n") };
            self.file(&format!("{data}/sounds/{name}/index.theme"), &format!("[Sound Theme]\nName=x\n{inherits}Directories=stereo\n\n[stereo]\nOutputProfile=stereo\n"));
        }
        /// What is found, relative to this folder, with the data folders `user` and `system`.
        fn find(&self, names: &[&str], theme: &str, locale: &str) -> Option<String> {
            find(names, theme, locale, &[self.0.join("user"), self.0.join("system")]).map(|p| p.strip_prefix(&self.0).unwrap().to_string_lossy().into_owned())
        }
    }

    #[test]
    fn a_sound_is_taken_from_the_theme_then_its_parents_then_freedesktop() {
        let s = Scratch::new("parents");
        s.theme("system", "freedesktop", "");
        s.theme("system", "base", "");
        s.theme("system", "mine", "base");
        assert_eq!(s.find(&["complete"], "mine", ""), None, "no sound at all");
        s.file("system/sounds/freedesktop/stereo/complete.oga", "");
        assert_eq!(s.find(&["complete"], "mine", "").as_deref(), Some("system/sounds/freedesktop/stereo/complete.oga"), "never named as a parent");
        s.file("system/sounds/base/stereo/complete.oga", "");
        assert_eq!(s.find(&["complete"], "mine", "").as_deref(), Some("system/sounds/base/stereo/complete.oga"));
        s.file("system/sounds/mine/stereo/complete.wav", "");
        assert_eq!(s.find(&["complete"], "mine", "").as_deref(), Some("system/sounds/mine/stereo/complete.wav"));
        assert_eq!(s.find(&["complete"], "not-installed", "").as_deref(), Some("system/sounds/freedesktop/stereo/complete.oga"));
    }

    #[test]
    fn freedesktop_comes_after_every_other_parent() {
        let s = Scratch::new("last");
        s.theme("system", "freedesktop", "");
        s.theme("system", "other", "");
        s.theme("system", "mine", "freedesktop,other");
        s.file("system/sounds/freedesktop/stereo/a.oga", "");
        s.file("system/sounds/other/stereo/a.oga", "");
        assert_eq!(s.find(&["a"], "mine", "").as_deref(), Some("system/sounds/other/stereo/a.oga"));
    }

    #[test]
    fn themes_that_inherit_each_other_end() {
        let s = Scratch::new("loop");
        s.theme("system", "a", "b,a,../../x,,");
        s.theme("system", "b", "a");
        s.file("system/sounds/b/stereo/x.oga", "");
        assert_eq!(s.find(&["x"], "a", "").as_deref(), Some("system/sounds/b/stereo/x.oga"));
        assert_eq!(s.find(&["y"], "a", ""), None);
        assert_eq!(s.find(&["y"], "../a", ""), None, "a theme is a name, not a path");
    }

    #[test]
    fn the_users_folder_comes_before_the_systems_and_oga_before_wav() {
        let s = Scratch::new("order");
        s.theme("system", "freedesktop", "");
        s.file("system/sounds/freedesktop/stereo/dialog-error.oga", "");
        s.file("user/sounds/freedesktop/stereo/dialog-error.wav", "");
        assert_eq!(s.find(&["dialog-error"], "freedesktop", "").as_deref(), Some("user/sounds/freedesktop/stereo/dialog-error.wav"), "one theme spread over both");
        s.file("user/sounds/freedesktop/stereo/dialog-error.ogg", "");
        assert_eq!(s.find(&["dialog-error"], "freedesktop", "").as_deref(), Some("user/sounds/freedesktop/stereo/dialog-error.ogg"));
        s.file("user/sounds/freedesktop/stereo/dialog-error.oga", "");
        assert_eq!(s.find(&["dialog-error"], "freedesktop", "").as_deref(), Some("user/sounds/freedesktop/stereo/dialog-error.oga"));
        s.file("user/sounds/freedesktop/stereo/dialog-error.disabled", "");
        assert_eq!(s.find(&["dialog-error"], "freedesktop", ""), None, "turned off, the system's one is not played instead");
        assert_eq!(s.find(&["dialog-error", "message"], "freedesktop", ""), None, "nor another sound");
    }

    #[test]
    fn a_shorter_name_in_the_theme_comes_before_the_parents_exact_one() {
        let s = Scratch::new("dashes");
        s.theme("system", "freedesktop", "");
        s.theme("system", "mine", "");
        s.file("system/sounds/freedesktop/stereo/message-new-email.oga", "");
        s.file("system/sounds/mine/stereo/message.oga", "");
        assert_eq!(s.find(&["message-new-email"], "mine", "").as_deref(), Some("system/sounds/mine/stereo/message.oga"));
        // the next name is asked only when no theme has the first
        assert_eq!(s.find(&["complete", "message"], "mine", "").as_deref(), Some("system/sounds/mine/stereo/message.oga"));
        s.file("system/sounds/freedesktop/stereo/complete.oga", "");
        assert_eq!(s.find(&["complete", "message"], "mine", "").as_deref(), Some("system/sounds/freedesktop/stereo/complete.oga"));
    }

    #[test]
    fn output_profiles_and_sounds_outside_a_theme() {
        let s = Scratch::new("profiles");
        s.file("system/sounds/mine/index.theme", "[Sound Theme]\nDirectories = plain, five, stereo, ../../etc\n[five]\nOutputProfile=5.1\n[stereo]\nOutputProfile=stereo\n[plain]\nContext=Alert\n");
        s.file("system/sounds/mine/five/a.oga", "");
        assert_eq!(s.find(&["a"], "mine", ""), None, "made for six speakers");
        s.file("system/sounds/mine/plain/a.oga", "");
        assert_eq!(s.find(&["a"], "mine", "").as_deref(), Some("system/sounds/mine/plain/a.oga"));
        s.file("system/sounds/mine/stereo/a.oga", "");
        assert_eq!(s.find(&["a"], "mine", "").as_deref(), Some("system/sounds/mine/stereo/a.oga"));
        s.file("user/sounds/b.wav", "");
        assert_eq!(s.find(&["b"], "mine", "").as_deref(), Some("user/sounds/b.wav"), "unthemed, the last resort");
    }

    #[test]
    fn a_spoken_sound_is_the_one_of_the_users_language() {
        assert_eq!(locales("de_AT.UTF-8@euro"), ["de_AT@euro", "de_AT", "de", "C", ""]);
        assert_eq!(locales("tr"), ["tr", "C", ""]);
        for none in ["", "C", "C.UTF-8", "POSIX", "../x"] {
            assert_eq!(locales(none), ["C", ""], "{none:?}");
        }
        let s = Scratch::new("locale");
        s.theme("system", "freedesktop", "");
        s.file("system/sounds/freedesktop/stereo/a.oga", "");
        s.file("system/sounds/freedesktop/stereo/de/a.oga", "");
        assert_eq!(s.find(&["a"], "freedesktop", "de_DE.UTF-8").as_deref(), Some("system/sounds/freedesktop/stereo/de/a.oga"));
        assert_eq!(s.find(&["a"], "freedesktop", "fr_FR.UTF-8").as_deref(), Some("system/sounds/freedesktop/stereo/a.oga"));
    }

    #[test]
    fn a_broken_theme_is_no_theme() {
        let s = Scratch::new("broken");
        s.theme("system", "freedesktop", "");
        s.file("system/sounds/freedesktop/stereo/a.oga", "");
        std::fs::create_dir_all(s.0.join("system/sounds/bad/stereo")).unwrap();
        std::fs::write(s.0.join("system/sounds/bad/index.theme"), [0xFF, 0xFE, b'[', 0]).unwrap();
        s.file("system/sounds/bad/stereo/a.oga", "");
        assert_eq!(s.find(&["a"], "bad", "").as_deref(), Some("system/sounds/freedesktop/stereo/a.oga"));
    }

    #[test]
    fn the_desktops_switch_turns_the_sounds_off() {
        let set = |v: &[(&str, &str)]| v.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        assert_eq!(gsettings_theme(&set(&[("event-sounds", "true"), ("theme-name", "Yaru")])).as_deref(), Some("Yaru"));
        assert_eq!(gsettings_theme(&set(&[("event-sounds", "false"), ("theme-name", "Yaru")])), None);
        assert_eq!(gsettings_theme(&[]).as_deref(), Some("freedesktop"), "a desktop without GSettings");
        assert_eq!(gsettings_theme(&set(&[("theme-name", "")])).as_deref(), Some("freedesktop"));
        assert_eq!(kde_theme(None, None).as_deref(), Some("ocean"));
        assert_eq!(kde_theme(Some("true".into()), Some("mine".into())).as_deref(), Some("mine"));
        assert_eq!(kde_theme(Some("false".into()), Some("mine".into())), None);
    }

    #[test]
    fn bare_alsa_is_asked_for_a_wav_alone() {
        let has_aplay = |f: &str| players(Path::new(f)).iter().any(|(p, _)| *p == "aplay");
        assert!(has_aplay("a.wav") && has_aplay("a.WAV") && !has_aplay("a.oga"));
    }

    /// Makes a noise: `RUSTYFILES_TEST_SOUND=1 cargo test -p rf-linux sound::`. A WAV made here, played to its end.
    #[test]
    fn a_wav_is_played() {
        if std::env::var_os("RUSTYFILES_TEST_SOUND").is_none() {
            return;
        }
        let s = Scratch::new("play");
        let rate = 22_050u32;
        let samples: Vec<i16> = (0..rate / 4).map(|i| ((i as f32 * 660.0 * std::f32::consts::TAU / rate as f32).sin() * 3000.0) as i16).collect();
        let len = samples.len() as u32 * 2;
        let mut wav = Vec::new();
        for part in [b"RIFF".as_slice(), &(36 + len).to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes(), &1u16.to_le_bytes(), &1u16.to_le_bytes()] {
            wav.extend_from_slice(part);
        }
        for part in [rate.to_le_bytes().as_slice(), &(rate * 2).to_le_bytes(), &2u16.to_le_bytes(), &16u16.to_le_bytes(), b"data", &len.to_le_bytes()] {
            wav.extend_from_slice(part);
        }
        wav.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        let file = s.0.join("a.wav");
        std::fs::write(&file, wav).unwrap();
        let started = std::time::Instant::now();
        assert!(play_file(&file), "one of the players works");
        assert!(started.elapsed().as_millis() >= 200, "waited for its end: {:?}", started.elapsed());
        assert!(!play_file(&s.0.join("missing.wav")), "a file that is not there is no success");
    }
}
