//! An icon of the desktop's icon theme by its name (freedesktop's Icon Theme specification): the picture file for a size.
//!
//! The app draws files and folders with icons of its own, so this is only for a name somebody chose, such as a folder's icon. Asking
//! for the theme's name may start a process and the search looks for many files: for a worker only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::desktop_settings::{desktop_is, gsettings, ini_value, kde_value};

/// How long the theme's name, and what was found in it, are used before the desktop is asked again.
const KEEP: Duration = Duration::from_secs(60);

struct Known {
    at: Instant,
    theme: String,
    found: HashMap<(String, u32), Option<PathBuf>>,
}

static KNOWN: parking_lot::Mutex<Option<Known>> = parking_lot::Mutex::new(None);

/// The file of the icon `name`, best for `size` pixels, in the desktop's icon theme.
pub(crate) fn file(name: &str, size: u32) -> Option<PathBuf> {
    // (held through the search: the rows of one folder ask for the same few names at once)
    let mut known = KNOWN.lock();
    if known.as_ref().is_none_or(|k| k.at.elapsed() > KEEP) {
        *known = Some(Known { at: Instant::now(), theme: desktop_theme(), found: HashMap::new() });
    }
    let known = known.as_mut()?;
    let theme = &known.theme;
    known.found.entry((name.to_string(), size)).or_insert_with(|| find(name, size, theme, &base_dirs())).clone()
}

fn desktop_theme() -> String {
    if desktop_is(&["KDE"]) {
        // (Plasma's own default, which it does not write down)
        return kde_value("Icons", "Theme").unwrap_or_else(|| "breeze".into());
    }
    let schema = if desktop_is(&["X-Cinnamon", "Cinnamon"]) {
        "org.cinnamon.desktop.interface"
    } else if desktop_is(&["MATE"]) {
        "org.mate.interface"
    } else {
        "org.gnome.desktop.interface"
    };
    gsettings(schema)
        .into_iter()
        .find(|(k, v)| k == "icon-theme" && !v.is_empty())
        .map(|(_, v)| v)
        .or_else(|| {
            let gtk = crate::openwith::Dirs::from_env().config.first()?.join("gtk-3.0/settings.ini");
            ini_value(&std::fs::read_to_string(gtk).ok()?, "Settings", "gtk-icon-theme-name")
        })
        .or_else(|| kde_value("Icons", "Theme"))
        .unwrap_or_default()
}

/// Where themes are installed, most important first.
fn base_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".icons"));
    let data = crate::openwith::Dirs::from_env().data;
    home.into_iter().chain(data.iter().map(|d| d.join("icons"))).chain(data.iter().map(|d| d.join("pixmaps"))).collect()
}

/// `name` in the theme, then in what it inherits, then in hicolor, and last outside any theme.
fn find(name: &str, size: u32, theme: &str, bases: &[PathBuf]) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return None;
    }
    let mut asked = Vec::new();
    in_theme(name, size, theme, bases, &mut asked)
        .or_else(|| in_theme(name, size, "hicolor", bases, &mut asked))
        .or_else(|| bases.iter().find_map(|b| with_ext(b, name)))
}

fn in_theme(name: &str, size: u32, theme: &str, bases: &[PathBuf], asked: &mut Vec<String>) -> Option<PathBuf> {
    // (themes that inherit each other; a theme's name is one folder, never a path)
    if theme.is_empty() || theme.contains('/') || theme.starts_with('.') || asked.iter().any(|t| t == theme) {
        return None;
    }
    asked.push(theme.to_string());
    let homes: Vec<PathBuf> = bases.iter().map(|b| b.join(theme)).filter(|d| d.is_dir()).collect();
    let index = homes.iter().find_map(|d| std::fs::read_to_string(d.join("index.theme")).ok())?;
    let index = Index::parse(&index);
    index
        .dirs_for(size)
        .iter()
        .find_map(|dir| homes.iter().find_map(|h| with_ext(&h.join(dir), name)))
        .or_else(|| index.inherits.iter().find_map(|t| in_theme(name, size, t, bases, asked)))
}

/// (a theme's XPM pictures are not read by our decoders)
fn with_ext(dir: &Path, name: &str) -> Option<PathBuf> {
    ["png", "svg", "svgz"].iter().map(|e| dir.join(format!("{name}.{e}"))).find(|p| p.is_file())
}

/// What of an `index.theme` the search needs.
#[derive(Default)]
struct Index {
    inherits: Vec<String>,
    dirs: Vec<Dir>,
}

struct Dir {
    path: String,
    /// The sizes its icons are made for, in pixels (its scale counted in).
    min: u32,
    max: u32,
}

impl Index {
    /// Read once from top to bottom: large themes have hundreds of folders, each a group of its own.
    fn parse(text: &str) -> Index {
        let mut groups: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
        let mut group = "";
        for line in text.lines().map(str::trim) {
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                group = name;
            } else if let Some((k, v)) = line.split_once('=') {
                groups.entry(group).or_default().insert(k.trim(), v.trim());
            }
        }
        let list = |key: &str| -> Vec<String> {
            let v = groups.get("Icon Theme").and_then(|g| g.get(key)).copied().unwrap_or_default();
            v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
        };
        let mut paths = list("Directories");
        paths.extend(list("ScaledDirectories"));
        let dirs = paths
            .into_iter()
            .filter(|p| !p.starts_with('/') && !p.split('/').any(|c| c == ".."))
            .filter_map(|path| {
                let g = groups.get(path.as_str())?;
                let number = |key: &str| g.get(key).and_then(|v| v.parse::<u32>().ok());
                let size = number("Size")?;
                let (min, max) = match g.get("Type").copied() {
                    Some("Fixed") => (size, size),
                    Some("Scalable") => (number("MinSize").unwrap_or(size), number("MaxSize").unwrap_or(size)),
                    _ => {
                        let by = number("Threshold").unwrap_or(2);
                        (size.saturating_sub(by), size.saturating_add(by))
                    }
                };
                let scale = number("Scale").unwrap_or(1).max(1);
                Some(Dir { path, min: min.saturating_mul(scale), max: max.saturating_mul(scale) })
            })
            .collect();
        Index { inherits: list("Inherits"), dirs }
    }

    /// The folders in the order to look in for `size`: made for it, then the nearest larger one (a picture is made smaller well),
    /// then the nearest smaller.
    fn dirs_for(&self, size: u32) -> Vec<&str> {
        let mut dirs: Vec<&Dir> = self.dirs.iter().collect();
        dirs.sort_by_key(|d| {
            if size < d.min {
                (1, d.min - size)
            } else if size > d.max {
                (2, size - d.max)
            } else {
                (0, 0)
            }
        });
        dirs.into_iter().map(|d| d.path.as_str()).collect()
    }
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
            let d = std::env::temp_dir().join(format!("rf-theme-icons-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn file(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        fn find(&self, name: &str, size: u32, theme: &str) -> Option<String> {
            find(name, size, theme, &[self.0.join("user"), self.0.join("system")]).map(|p| p.strip_prefix(&self.0).unwrap().to_string_lossy().into_owned())
        }
    }

    const INDEX: &str = "[Icon Theme]\nName=T\nInherits=parent\nDirectories=places/16,places/48,places/big\nScaledDirectories=places/16@2\n\n\
        [places/16]\nSize=16\nType=Fixed\n[places/16@2]\nSize=16\nScale=2\nType=Fixed\n[places/48]\nSize=48\n[places/big]\nSize=64\nMinSize=64\nMaxSize=256\nType=Scalable\n";

    #[test]
    fn the_size_nearest_to_the_one_asked_is_taken_larger_ones_first() {
        let index = Index::parse(INDEX);
        assert_eq!(index.dirs_for(16)[0], "places/16");
        assert_eq!(index.dirs_for(32)[0], "places/16@2", "an icon of 16 at twice the scale has 32 pixels");
        assert_eq!(index.dirs_for(50)[0], "places/48", "within the threshold");
        assert_eq!(index.dirs_for(20), ["places/16@2", "places/48", "places/big", "places/16"]);
        assert_eq!(index.dirs_for(200)[0], "places/big");
        assert_eq!(index.dirs_for(500), ["places/big", "places/48", "places/16@2", "places/16"]);
    }

    #[test]
    fn a_name_is_looked_up_in_the_theme_its_parents_hicolor_and_pixmaps() {
        let s = Scratch::new("chain");
        s.file("system/mine/index.theme", INDEX);
        s.file("system/parent/index.theme", &INDEX.replace("Inherits=parent", "Inherits=mine"));
        s.file("system/hicolor/index.theme", INDEX);
        assert_eq!(s.find("folder-red", 48, "mine"), None);
        s.file("system/folder-red.png", "");
        assert_eq!(s.find("folder-red", 48, "mine").as_deref(), Some("system/folder-red.png"), "outside any theme");
        s.file("system/hicolor/places/16/folder-red.png", "");
        assert_eq!(s.find("folder-red", 48, "mine").as_deref(), Some("system/hicolor/places/16/folder-red.png"));
        s.file("system/parent/places/16/folder-red.svg", "");
        assert_eq!(s.find("folder-red", 48, "mine").as_deref(), Some("system/parent/places/16/folder-red.svg"));
        s.file("system/mine/places/16/folder-red.svg", "");
        assert_eq!(s.find("folder-red", 48, "mine").as_deref(), Some("system/mine/places/16/folder-red.svg"), "the theme's own before a better size elsewhere");
        s.file("user/mine/places/48/folder-red.svg", "");
        assert_eq!(s.find("folder-red", 48, "mine").as_deref(), Some("user/mine/places/48/folder-red.svg"), "the user's part of the theme");
        assert_eq!(s.find("folder-red", 48, "not-installed").as_deref(), Some("system/hicolor/places/16/folder-red.png"));
    }

    #[test]
    fn a_name_is_no_way_out_of_the_theme() {
        let s = Scratch::new("paths");
        s.file("system/mine/index.theme", "[Icon Theme]\nDirectories=../other,/etc,ok\n[../other]\nSize=48\n[/etc]\nSize=48\n[ok]\nSize=48\n");
        s.file("system/other/a.png", "");
        s.file("system/a/b.png", "");
        assert_eq!(s.find("a", 48, "mine"), None);
        assert_eq!(s.find("a/b", 48, "mine"), None);
        assert_eq!(s.find("../other/a", 48, "mine"), None);
        assert_eq!(s.find("a", 48, "../system/mine"), None);
        assert_eq!(s.find("", 48, "mine"), None);
    }

    #[test]
    fn a_broken_index_is_passed_over() {
        let s = Scratch::new("broken");
        s.file("system/mine/index.theme", "Directories=a\n[Icon Theme\nInherits=\n[a]\nSize=x\n");
        s.file("system/mine/a/x.png", "");
        assert_eq!(s.find("x", 48, "mine"), None);
    }
}
