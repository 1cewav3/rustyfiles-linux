//! "Open with…" on Linux, where there is no chooser of the system's to hand a file to (the portal's needs a window of the
//! desktop's toolkit to sit on, and many desktops have none): the programs for the file's type as a menu, the same ones in the
//! same order as the "Open with" of the right-click menu, and under "Choose another app" every other program.
//!
//! Windows shows its own chooser from the same places (`rf_win::shell::open_with`).

use std::path::PathBuf;

use gpui::{App, Pixels, Point, Window};
use rf_ui::IconName as L;

use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::t;

/// Opens the menu at `at` in `window`. The programs are read on a background thread (every `.desktop` file on the PC), so the
/// menu comes a moment after the click. A file whose type no program takes still gets the list of all programs.
pub fn show(path: PathBuf, at: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let items = vec![path];
    let Some(ext) = rf_win::openwith::ext_for_items(&items) else {
        // (the programs are found by the name's ending, as everywhere in this program: a name without one has none to offer)
        log::info!("open with: {} has no extension, nothing to offer", items[0].display());
        return;
    };
    let task = cx.background_executor().spawn({
        let ext = ext.clone();
        async move { (rf_win::openwith::handlers(&ext), rf_win::openwith::other_apps(&ext)) }
    });
    window
        .spawn(cx, async move |cx| {
            let (apps, others) = task.await;
            let _ = cx.update(|window, cx| {
                let mut rows: Vec<Item> = apps.iter().map(|app| crate::ctx_menu::open_with_row(app, ext.clone(), items.clone(), cx)).collect();
                let rest: Vec<Item> = others.iter().map(|app| crate::ctx_menu::open_with_row(app, ext.clone(), items.clone(), cx)).collect();
                if rows.is_empty() {
                    rows = rest;
                } else if !rest.is_empty() {
                    rows.push(Item::sub(t!("Başka bir uygulama seç"), MenuIcon::Lucide(L::LayoutGrid), rest));
                }
                if !rows.is_empty() {
                    fluent_menu::show(Menu { quick: Vec::new(), items: rows }, at, window, cx);
                }
            });
        })
        .detach();
}

/// Where the menu opens when a key or the command palette asked for it, and the pointer may be anywhere: a third of the way down
/// the middle of the window, where the palette itself was.
pub fn middle_of(window: &Window) -> Point<Pixels> {
    let size = window.viewport_size();
    gpui::point(size.width / 2. - gpui::px(140.), size.height / 3.)
}
