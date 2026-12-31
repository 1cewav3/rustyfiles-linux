# rustyfiles as the Open and Save window of other programs (Linux)

Browsers, Flatpak apps and many other programs ask the desktop portal (`xdg-desktop-portal`) for a file. The portal can hand
that question to rustyfiles, which shows its own window with your tabs, sidebar and previews. Programs that don't use the portal
keep their own window.

Nothing changes until you choose rustyfiles yourself.

## Turn it on

Settings > rustyfiles and Windows > Open and Save windows has the switch. Turn it on, then sign out and in again: the portal
reads its settings when it starts. You need `xdg-desktop-portal` 1.17 or newer, and 1.22.1 or newer if rustyfiles did not come
from its .deb or .rpm package (an AppImage, a build of your own).

Some programs ask for the portal only when they are told to. Firefox: set `widget.use-xdg-desktop-portal.file-picker` to `1` in
`about:config`. GTK 3 programs: start them with `GTK_USE_PORTAL=1`.

## What the switch writes

Only files in your own folders, and no password is asked.

- In `~/.config/xdg-desktop-portal/portals.conf` (or your own file for your desktop there, such as `kde-portals.conf`, when you
  have one), this line under `[preferred]`:

  ```ini
  [preferred]
  org.freedesktop.impl.portal.FileChooser=rustyfiles
  ```

  A line that gave the Open and Save window to another program is kept as a comment, and turning the switch off takes the
  line out and puts that one back. If you had no file, your desktop's own one (such as
  `/usr/share/xdg-desktop-portal/gnome-portals.conf`) is copied first: yours is read instead of it, not added to it, and the
  portal's other windows should stay as they are.
- When rustyfiles did not come from a package, also `~/.local/share/xdg-desktop-portal/portals/rustyfiles.portal`
  ([this file](../packaging/linux/rustyfiles.portal)) and
  `~/.local/share/dbus-1/services/org.freedesktop.impl.portal.desktop.rustyfiles.service`, which tells the session bus where
  your rustyfiles or its AppImage is:

  ```ini
  [D-BUS Service]
  Name=org.freedesktop.impl.portal.desktop.rustyfiles
  Exec=/home/me/Apps/rustyfiles.AppImage --portal
  ```

  These two stay when the switch is turned off: without the line in `portals.conf` nothing uses them. If your portal is older
  than 1.22.1 it does not look in your own folder: put the `.portal` file in `/usr/share/xdg-desktop-portal/portals/` yourself,
  which needs administrator rights.

## How it works

The session bus starts `rustyfiles --portal` when a program first asks for a file. That process has no window. For each request it
starts `rustyfiles --pick <socket>`, which shows the window, or hands the request to the rustyfiles that runs already. It ends after
two minutes without a request, and the bus starts it again for the next one.
[file_chooser.rs](../crates/rf-linux/src/file_chooser.rs) is the bus's side, [portal.rs](../crates/rf-app/src/portal.rs) starts the
windows and [picker.rs](../crates/rf-app/src/picker.rs) is the window, the same one as on Windows.

Not there yet:

- The window doesn't stay above the program that asked.
- Extra choices a program adds, such as an encoding, aren't shown. They are answered with what the program set.
- Only one folder can be picked at a time.
- A filter that names a file type goes by the names the desktop knows for that type, not by what is in the file.

## Try it by hand

This asks the way the portal does, and needs none of the steps above. Use a [test copy](contributing/testing.md#start-a-test-copy)
so that your settings stay as they are.

```sh
export RUSTYFILES_CONFIG_DIR=$(mktemp -d) RUSTYFILES_MULTI_INSTANCE=1 RUSTYFILES_MUTE=1
target/release/rustyfiles --portal &
busctl --user --timeout=600 call org.freedesktop.impl.portal.desktop.rustyfiles /org/freedesktop/portal/desktop \
  org.freedesktop.impl.portal.FileChooser OpenFile 'osssa{sv}' /org/freedesktop/portal/desktop/request/test/1 '' '' 'Pick a picture' \
  2 multiple b true filters 'a(sa(us))' 1 Pictures 2 0 '*.png' 1 image/jpeg
kill %1
```

`ua{sv} 0 …` is a pick with its addresses, `1` a cancel and `2` a request that ended in another way.
