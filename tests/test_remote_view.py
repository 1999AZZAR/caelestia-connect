"""The touchpad drives the device's pointer as soon as the cursor is over it."""

import pytest

gi = pytest.importorskip("gi")
gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import GLib, Gtk  # noqa: E402

if not Gtk.init_check():
    pytest.skip("no display", allow_module_level=True)

from caelestia_connect.ui.remote import SENSITIVITY, RemoteView  # noqa: E402


class FakeApp:
    def __init__(self) -> None:
        self.calls = []

    def plugin(self, _device, plugin, action, **args) -> None:
        self.calls.append((plugin, action, args))


class FakeClick:
    def get_current_button(self) -> int:
        return 1


def flush() -> None:
    context = GLib.MainContext.default()
    deadline = GLib.get_monotonic_time() + 100_000
    while GLib.get_monotonic_time() < deadline:
        context.iteration(False)


def test_hovering_moves_the_pointer_without_a_button() -> None:
    app = FakeApp()
    view = RemoteView(app, None)
    view.device = {"id": "phone"}

    view._enter(None, 100, 100)
    view._motion(None, 100, 100)
    flush()
    assert app.calls == []

    view._motion(None, 110, 95)
    flush()
    assert app.calls == [("remotecontrol", "move", {"dx": 10 * SENSITIVITY, "dy": -5 * SENSITIVITY})]

    # Coming back in somewhere else must not make the pointer jump.
    app.calls.clear()
    view._leave(None)
    view._enter(None, 300, 20)
    view._motion(None, 300, 20)
    flush()
    assert app.calls == []


def test_a_click_taps_but_a_held_move_does_not() -> None:
    app = FakeApp()
    view = RemoteView(app, None)
    view.device = {"id": "phone"}

    view._pressed(None, 1, 50, 50)
    view._click(FakeClick(), 1, 51, 50)
    assert app.calls == [("remotecontrol", "command", {"body": {"singleclick": True}})]

    app.calls.clear()
    view._pressed(None, 1, 50, 50)
    view._click(FakeClick(), 1, 90, 50)
    assert app.calls == []
