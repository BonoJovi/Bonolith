#!/usr/bin/python3
# Use the system python3 explicitly so we pick up python3-gi from the
# distro package (linuxbrew's python3 typically lacks PyGObject bindings).
"""Bonolith word register / edit dialog (GTK3).

Used in place of `zenity --forms` so we can re-activate the host IME each
time focus enters an Entry. GTK creates a fresh input context per
GtkEntry, which is exactly why zenity loses 日本語 ON after Tab; here we
hook focus-in-event on every Entry and trigger an IME-activate action.

Args (positional + optional):
    backend             "ibus" or "fcitx5"
    --mode {register,edit}
                        Register (default): empty fields, title 単語登録.
                        Edit: prefill fields, title 単語編集.
    --reading TEXT      Initial reading (edit mode)
    --surface TEXT      Initial surface (edit mode)

stdout: "<reading>|<surface>" on OK, nothing on Cancel.
exit:   0 on OK, 1 on Cancel, 2 on invalid args (argparse),
        3 when the dialog itself could not run (missing GTK3 bindings,
        unexpected error). On 3 the last stderr line is a one-line,
        user-facing reason that the engine shows in its error notice.
"""

import argparse
import ctypes
import os
import subprocess
import sys


def _gtk3_libdir():
    """Directory of the libgtk-3 this process loads, or None."""
    try:
        ctypes.CDLL("libgtk-3.so.0")
        with open("/proc/self/maps", encoding="utf-8") as maps:
            for line in maps:
                path = line.split(maxsplit=5)[-1].strip()
                if os.path.basename(path).startswith("libgtk-3.so"):
                    return os.path.dirname(os.path.realpath(path))
    except OSError:
        pass
    return None


def _gtk3_im_module_paths():
    """Map GTK3 IM context ids to their module files from immodules.cache.

    Reads the cache GTK3 itself would (gtk_rc_get_im_module_file):
    $GTK_IM_MODULE_FILE, else $GTK_EXE_PREFIX/lib/gtk-3.0/3.0.0/, else
    the distro libdir.
    """
    if os.environ.get("GTK_IM_MODULE_FILE"):
        caches = [os.environ["GTK_IM_MODULE_FILE"]]
    elif os.environ.get("GTK_EXE_PREFIX"):
        caches = [os.path.join(os.environ["GTK_EXE_PREFIX"], "lib",
                               "gtk-3.0", "3.0.0", "immodules.cache")]
    else:
        # GTK3 reads GTK_LIBDIR/gtk-3.0/3.0.0/immodules.cache, GTK_LIBDIR
        # being the directory libgtk-3 itself lives in. Load the library
        # this process will use (gi loads the same one) and ask where it
        # came from, rather than guessing from the distro layout.
        libdir = _gtk3_libdir()
        caches = ([os.path.join(libdir, "gtk-3.0", "3.0.0", "immodules.cache")]
                  if libdir else [])
    paths = {}
    for cache in caches:
        try:
            with open(cache, encoding="utf-8") as f:
                module = None
                for line in f:
                    line = line.strip()
                    if not line.startswith('"'):
                        continue
                    fields = line.split('"')
                    # A module path line is one lone quoted string; the
                    # context lines after it start with the quoted id.
                    if len(fields) == 3:
                        module = fields[1]
                    elif module:
                        paths.setdefault(fields[1], module)
        except OSError:
            continue
    return paths


def _drop_unloadable_im_modules():
    """Remove GTK_IM_MODULE entries whose GTK3 module can't be loaded.

    GTK3 takes the first *registered* id of a colon list, and if loading
    that module fails it falls back to GtkIMContextSimple instead of the
    next id. Must run before Gtk is imported.
    """
    value = os.environ.get("GTK_IM_MODULE", "")
    if ":" not in value:
        return
    paths = _gtk3_im_module_paths()
    ids = [i for i in value.split(":") if i]
    # Unregistered ids are skipped by GTK itself; test the first
    # registered one and drop it if its module won't load.
    for i in list(ids):
        if i not in paths:
            continue
        try:
            ctypes.CDLL(paths[i])
            break
        except OSError:
            ids.remove(i)
    os.environ["GTK_IM_MODULE"] = ":".join(ids)
    if not ids:
        del os.environ["GTK_IM_MODULE"]


_drop_unloadable_im_modules()

# Exit code for "the dialog could not run" — distinct from 1 (Cancel) so
# the engine can tell a missing dependency from the user closing the
# dialog. Without it an ImportError exits 1 like Cancel and the menu
# click looks like it did nothing (e.g. right after an OS reinstall that
# dropped python3-gi).
EXIT_DIALOG_FAILED = 3


def _fail(message):
    print(message, file=sys.stderr)
    sys.exit(EXIT_DIALOG_FAILED)


try:
    import gi  # noqa: E402

    gi.require_version("Gtk", "3.0")
    from gi.repository import Gio, GLib, Gtk  # noqa: E402
except (ImportError, ValueError) as exc:
    _fail("GTK3 の Python バインディングが見つかりません。"
          "`sudo apt install python3-gi gir1.2-gtk-3.0` でインストールしてください。"
          f"（{exc}）")


class _IBusActivator:
    """Turn Bonolith 日本語ON via its session-bus control surface.

    We do NOT inject synthetic keys (the old xdotool approach): xdotool is
    X11-only and absent on Wayland, so on Ubuntu 26.04/GNOME-Wayland the
    keystroke never reached the engine and every field stayed OFF. Nor does
    IBus' own DBus API flip a focused IC from another process.

    Instead Bonolith exposes `org.bonolith.Control` on the session bus. `ForceEnable`
    opens a short window; the engine adopts it through IBus' own focus/key
    callbacks (which fire the same on X11 and Wayland), so each GtkEntry —
    which gets a fresh input context — lands 日本語ON idempotently. We clear
    the window when the dialog closes so other apps aren't forced ON.
    """

    _NAME = "org.bonolith.Control"
    _PATH = "/org/bonolith/Control"

    def __init__(self):
        self._bus = None

    def _call(self, method):
        try:
            if self._bus is None:
                self._bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            self._bus.call_sync(
                self._NAME, self._PATH, self._NAME, method,
                None, None, Gio.DBusCallFlags.NONE, 500, None,
            )
        except Exception as exc:
            print(f"ibus {method} failed: {exc}", file=sys.stderr)

    def activate(self):
        self._call("ForceEnable")

    def clear(self):
        self._call("ForceEnableClear")


class _Fcitx5Activator:
    """Activate focused input context via fcitx5-remote CLI."""

    def activate(self):
        try:
            subprocess.Popen(
                ["fcitx5-remote", "-o"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except Exception as exc:
            print(f"fcitx5 activate failed: {exc}", file=sys.stderr)

    def clear(self):
        pass


def make_activate(backend):
    if backend == "ibus":
        return _IBusActivator()
    if backend == "fcitx5":
        return _Fcitx5Activator()
    raise ValueError(f"unknown backend: {backend!r}")


class WordDialog(Gtk.Dialog):
    def __init__(self, activator, mode, init_reading, init_surface):
        title = "Bonolith: 単語登録" if mode == "register" else "Bonolith: 単語編集"
        super().__init__(title=title)
        self.set_default_size(420, 0)
        self.set_resizable(False)
        self.add_buttons(
            "キャンセル", Gtk.ResponseType.CANCEL,
            "OK", Gtk.ResponseType.OK,
        )
        self.set_default_response(Gtk.ResponseType.OK)

        self.activator = activator

        box = self.get_content_area()
        box.set_spacing(8)
        box.set_border_width(12)

        intro_text = (
            "ユーザー辞書に新しい単語を登録します"
            if mode == "register"
            else "ユーザー辞書のエントリを編集します"
        )
        intro = Gtk.Label(label=intro_text, halign=Gtk.Align.START)
        box.pack_start(intro, False, False, 0)

        grid = Gtk.Grid(column_spacing=10, row_spacing=8)
        box.pack_start(grid, True, True, 0)

        grid.attach(Gtk.Label(label="よみ (ひらがな):", halign=Gtk.Align.START), 0, 0, 1, 1)
        self.reading_entry = Gtk.Entry(hexpand=True)
        self.reading_entry.set_activates_default(True)
        if init_reading:
            self.reading_entry.set_text(init_reading)
        grid.attach(self.reading_entry, 1, 0, 1, 1)

        grid.attach(Gtk.Label(label="単語:", halign=Gtk.Align.START), 0, 1, 1, 1)
        self.surface_entry = Gtk.Entry(hexpand=True)
        self.surface_entry.set_activates_default(True)
        if init_surface:
            self.surface_entry.set_text(init_surface)
        grid.attach(self.surface_entry, 1, 1, 1, 1)

        self.reading_entry.connect("focus-in-event", self._on_focus_in)
        self.surface_entry.connect("focus-in-event", self._on_focus_in)

        self.show_all()

    def _on_focus_in(self, _widget, _event):
        # Re-open the force-on window when focus enters this Entry. The first
        # shot covers the common case; the second guards against a *late*
        # focus-out of the previous Entry (observed on Ubuntu 26.04) racing in
        # afterwards. ForceEnable is idempotent, so firing it repeatedly — and
        # for every field — is harmless and keeps the window fresh.
        GLib.timeout_add(80, self._activate_once)
        GLib.timeout_add(300, self._activate_once)
        return False  # propagate

    def _activate_once(self):
        self.activator.activate()
        return False  # one-shot


def main(argv):
    parser = argparse.ArgumentParser(prog="bonolith_word_register.py")
    parser.add_argument("backend", choices=["ibus", "fcitx5"])
    parser.add_argument("--mode", choices=["register", "edit"], default="register")
    parser.add_argument("--reading", default="")
    parser.add_argument("--surface", default="")
    args = parser.parse_args(argv[1:])

    activator = make_activate(args.backend)

    dialog = WordDialog(activator, args.mode, args.reading, args.surface)
    # Open the force-on window before the window maps so the engine's first
    # focus_in (which may fire before any focus-in handler runs) already sees
    # it and the first field lands 日本語ON without a keystroke.
    activator.activate()
    try:
        response = dialog.run()
    finally:
        # Close the window so other apps aren't left forced ON.
        activator.clear()

    if response != Gtk.ResponseType.OK:
        dialog.destroy()
        return 1

    reading = dialog.reading_entry.get_text().strip()
    surface = dialog.surface_entry.get_text().strip()
    dialog.destroy()

    if not reading or not surface:
        return 1
    print(f"{reading}|{surface}")
    return 0


if __name__ == "__main__":
    try:
        code = main(sys.argv)
    except Exception as exc:  # pylint: disable=broad-except
        import traceback

        traceback.print_exc()
        _fail(f"単語登録ダイアログでエラーが発生しました: {exc!r}")
    sys.exit(code)
