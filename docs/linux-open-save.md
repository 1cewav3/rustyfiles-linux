# rustyfiles as the Open and Save window of other programs (Linux)

Browsers, Flatpak apps and many other programs ask the desktop portal (`xdg-desktop-portal`) for a file. The portal can hand
that question to rustyfiles, which shows its own window with your tabs, sidebar and previews. Programs that don't use the portal
keep their own window.

Nothing changes until you choose rustyfiles yourself.

## Turn it on

You need `xdg-desktop-portal` 1.17 or newer, which reads `portals.conf`.

1. Install rustyfiles from its .deb or .rpm package. With the AppImage or a build of your own, [add the two files](#without-a-package) first.
2. Open `~/.config/xdg-desktop-portal/portals.conf`, or make it. Add the line under `[preferred]`, and keep the lines that are there:

   ```ini
   [preferred]
   org.freedesktop.impl.portal.FileChooser=rustyfiles
   ```

   Your desktop can have a file of its own, such as `/usr/share/xdg-desktop-portal/gnome-portals.conf`. Yours is read instead of
   it, not added to it. Copy its lines into yours first, or the portal's other windows can change too.
3. Sign out and in again.

Settings > rustyfiles and Windows > Open and Save windows says whether it worked. To go back, take the line out and sign in again.

Some programs ask for the portal only when they are told to. Firefox: set `widget.use-xdg-desktop-portal.file-picker` to `1` in
`about:config`. GTK 3 programs: start them with `GTK_USE_PORTAL=1`.

## Without a package

Put these two files in place.

`~/.local/share/xdg-desktop-portal/portals/rustyfiles.portal` is [this file](../packaging/linux/rustyfiles.portal). That folder is
read by `xdg-desktop-portal` 1.22.1. If yours is older and doesn't find the file there, put it in
`/usr/share/xdg-desktop-portal/portals/`, which needs administrator rights.

`~/.local/share/dbus-1/services/org.freedesktop.impl.portal.desktop.rustyfiles.service`, with the full path of your rustyfiles or
its AppImage:

```ini
[D-BUS Service]
Name=org.freedesktop.impl.portal.desktop.rustyfiles
Exec=/home/me/Apps/rustyfiles.AppImage --portal
```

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
