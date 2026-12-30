//! The few settings of the desktop itself that more than one module follows (its sound theme, its icon theme): KDE's from
//! its `kdeglobals` files, the others' from GSettings. Asking GSettings starts a process, so everything here is for a worker.

use std::path::{Path, PathBuf};

/// Whether one of the names in `XDG_CURRENT_DESKTOP` ("ubuntu:GNOME", "KDE") is among `names`.
pub(crate) fn desktop_is(names: &[&str]) -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| named_in(&d, names))
}

fn named_in(current: &str, names: &[&str]) -> bool {
    current.split(':').any(|d| names.iter().any(|n| d.eq_ignore_ascii_case(n)))
}

/// The value of `key` in the group `[group]` of an ini file, as freedesktop's theme files are written (spaces around `=` allowed).
pub(crate) fn ini_value(text: &str, group: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name == group;
        } else if inside && let Some((k, v)) = line.split_once('=') && k.trim() == key {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// KDE's `key` in `[group]`: the user's choice, then what the global theme set (`kdedefaults`, Plasma 5.24 and later), then the
/// distribution's.
pub(crate) fn kde_value(group: &str, key: &str) -> Option<String> {
    kde_value_in(&crate::openwith::Dirs::from_env().config, group, key)
}

fn kde_value_in(config: &[PathBuf], group: &str, key: &str) -> Option<String> {
    let read = |p: &Path| ini_value(&std::fs::read_to_string(p).ok()?, group, key).filter(|v| !v.is_empty());
    let user = config.first()?;
    [user.join("kdeglobals"), user.join("kdedefaults/kdeglobals")]
        .iter()
        .find_map(|p| read(p))
        .or_else(|| config[1..].iter().find_map(|d| read(&d.join("kdeglobals"))))
}

/// All keys of a GSettings schema with their values as text (strings without their quotes). Empty without GSettings or the schema.
pub(crate) fn gsettings(schema: &str) -> Vec<(String, String)> {
    if !crate::on_path("gsettings") {
        return Vec::new();
    }
    std::process::Command::new("gsettings")
        .args(["list-recursively", schema])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| parse_gsettings(&String::from_utf8_lossy(&o.stdout), schema))
        .unwrap_or_default()
}

/// Lines of `gsettings list-recursively`: `org.gnome.desktop.sound theme-name 'freedesktop'`.
fn parse_gsettings(text: &str, schema: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.strip_prefix(schema)?.strip_prefix(' ')?.split_once(' '))
        .map(|(k, v)| (k.to_string(), v.trim().trim_matches('\'').to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_is_told_by_any_of_its_names() {
        assert!(named_in("ubuntu:GNOME", &["GNOME"]) && named_in("KDE", &["KDE"]) && named_in("X-Cinnamon", &["x-cinnamon"]));
        assert!(!named_in("Hyprland", &["GNOME", "KDE"]) && !named_in("", &["KDE"]) && !named_in("GNOME-Classic", &["GNOME"]));
    }

    #[test]
    fn gsettings_lines_give_the_values_of_the_schema() {
        let text = "org.gnome.desktop.sound event-sounds true\norg.gnome.desktop.sound theme-name 'My theme'\norg.gnome.desktop.sound.child x 1\n";
        let want = [("event-sounds", "true"), ("theme-name", "My theme")].map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(parse_gsettings(text, "org.gnome.desktop.sound"), want);
    }

    #[test]
    fn kdes_own_choice_comes_before_the_global_themes() {
        let base = std::env::temp_dir().join(format!("rf-desktop-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (user, system) = (base.join("user"), base.join("etc"));
        std::fs::create_dir_all(user.join("kdedefaults")).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        let dirs = [user.clone(), system.clone()];
        let theme = || kde_value_in(&dirs, "Icons", "Theme");
        assert_eq!(theme(), None);
        std::fs::write(system.join("kdeglobals"), "[Icons]\nTheme=distro\n").unwrap();
        assert_eq!(theme().as_deref(), Some("distro"));
        std::fs::write(user.join("kdedefaults/kdeglobals"), "[Icons]\nTheme=breeze-dark\n").unwrap();
        assert_eq!(theme().as_deref(), Some("breeze-dark"));
        std::fs::write(user.join("kdeglobals"), "[General]\nTheme=no\n[Icons]\n Theme = Papirus\n").unwrap();
        assert_eq!(theme().as_deref(), Some("Papirus"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
