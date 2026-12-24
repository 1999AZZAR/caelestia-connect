"""Animated widgets must stop asking for frames once they settle."""

import pytest

gi = pytest.importorskip("gi")
gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import GLib, Gtk  # noqa: E402

if not Gtk.init_check():
    pytest.skip("no display", allow_module_level=True)

from caelestia_connect.ui.controls import Slider, Switch  # noqa: E402
from caelestia_connect.ui.media import CoverVisualiser  # noqa: E402
from caelestia_connect.ui.theme import Theme  # noqa: E402


def pump(seconds: float) -> None:
    context = GLib.MainContext.default()
    deadline = GLib.get_monotonic_time() + int(seconds * 1e6)
    while GLib.get_monotonic_time() < deadline:
        context.iteration(False)
        GLib.usleep(2000)


def test_widgets_animate_only_while_something_moves() -> None:
    theme = Theme()
    switch, slider, cover = Switch(theme), Slider(theme, wavy=True), CoverVisualiser(theme)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    for widget in (switch, slider, cover):
        box.append(widget)
    window = Gtk.Window(child=box, default_width=320)
    window.present()
    pump(2)
    widgets = (switch, slider, cover)
    assert not any(w._ticking for w in widgets)

    switch.set_active(True)
    slider.set_value(0.6)
    assert switch._ticking and slider._ticking
    pump(2)
    assert switch._pos == 1.0 and abs(slider._shown - 0.6) < 1e-3
    assert not any(w._ticking for w in widgets)

    slider.animate_wave = cover.playing = True
    pump(0.5)
    assert slider._ticking and cover._ticking
    slider.animate_wave = cover.playing = False
    pump(3)
    assert not any(w._ticking for w in widgets)
    window.destroy()
