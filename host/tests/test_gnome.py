"""GNOME backend tests (fake Mutter DisplayConfig state): python3 -m unittest discover -s host/tests"""
import os
import sys
import tempfile
import unittest
from pathlib import Path

HOST = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HOST))
from framewall_host.backends import gnome  # noqa: E402
from framewall_host.backends.gnome import GnomeBackend  # noqa: E402

try:
    import gi  # noqa: F401
    HAVE_GI = True
except ImportError:
    HAVE_GI = False


def monitor(connector, w, h, product="DELL U2720Q", hz=60.0, label="Dell 27\""):
    mode_id = f"{w}x{h}@{hz:.3f}"
    return ((connector, "DEL", product, "0x01"),
            [(mode_id, w, h, hz, 1.0, [1.0, 2.0], {"is-current": True}),
             ("640x480@60.000", 640, 480, 60.0, 1.0, [1.0], {})],
            {"display-name": label})


def logical(x, y, connector, scale=1.0, transform=0, primary=False, product="DELL U2720Q"):
    return (x, y, scale, transform, primary, [(connector, "DEL", product, "0x01")], {})


def state(monitors, logicals, layout_mode=1, changeable=False):
    props = {"layout-mode": layout_mode}
    if changeable:
        props["supports-changing-layout-mode"] = True
    return (7, monitors, logicals, props)


V = gnome.VIRTUAL_PRODUCT


class ParseScreensTest(unittest.TestCase):
    def test_kinds_and_primary(self):
        st = state([monitor("eDP-1", 1920, 1200, label="Built-in display"), monitor("DP-1", 2560, 1440),
                    monitor("Meta-4", 1920, 1080, V, 144.0), monitor("Meta-2", 1920, 1080, V)],
                   [logical(0, 0, "eDP-1", primary=True), logical(1920, 0, "DP-1"),
                    logical(4480, 0, "Meta-4"), logical(6400, 0, "Meta-2")])
        by = {s.name: s for s in GnomeBackend.parse_screens(st, ["Meta-4"])}
        self.assertTrue(by["eDP-1"].primary and by["eDP-1"].physical)
        self.assertEqual(by["eDP-1"].label, "Built-in display")
        self.assertTrue(by["DP-1"].physical and not by["DP-1"].primary)
        self.assertTrue(by["Meta-4"].ours and not by["Meta-4"].physical)
        # Someone else's virtual monitor (gnome-remote-desktop): not physical, not ours.
        self.assertFalse(by["Meta-2"].physical or by["Meta-2"].ours)

    def test_scale_and_rotation(self):
        st = state([monitor("eDP-1", 2880, 1800), monitor("DP-1", 2560, 1440)],
                   [logical(0, 0, "eDP-1", scale=2.0), logical(1440, 0, "DP-1", transform=1)])
        by = {s.name: s for s in GnomeBackend.parse_screens(st, [])}
        self.assertEqual((by["eDP-1"].width, by["eDP-1"].height, by["eDP-1"].scale), (1440, 900, 2.0))
        self.assertEqual((by["DP-1"].width, by["DP-1"].height), (1440, 2560))

    def test_physical_layout_mode_keeps_pixels(self):
        st = state([monitor("eDP-1", 2880, 1800)], [logical(0, 0, "eDP-1", scale=2.0)], layout_mode=2)
        s = GnomeBackend.parse_screens(st, [])[0]
        self.assertEqual((s.width, s.height), (2880, 1800))


class LayoutTest(unittest.TestCase):
    def setUp(self):
        self.st = state([monitor("eDP-1", 1920, 1200), monitor("DP-1", 2560, 1440),
                         monitor("Meta-4", 1920, 1080, V, 144.0)],
                        [logical(0, 0, "eDP-1", primary=True), logical(1920, 0, "DP-1"),
                         logical(4480, 0, "Meta-4")])

    def test_all_monitors_current_modes_shifted_to_origin(self):
        lm, props = GnomeBackend.layout(self.st, {"Meta-4": (-1920, 60), "eDP-1": (0, 0)})
        by = {m[5][0][0]: m for m in lm}
        self.assertEqual(set(by), {"eDP-1", "DP-1", "Meta-4"})   # untouched DP-1 is still listed
        self.assertEqual(by["Meta-4"][:2], (0, 60))
        self.assertEqual(by["eDP-1"][:2], (1920, 0))
        self.assertEqual(by["DP-1"][:2], (3840, 0))
        self.assertEqual(by["Meta-4"][5], [("Meta-4", "1920x1080@144.000", {})])
        self.assertTrue(by["eDP-1"][4])
        self.assertEqual(props, {})

    def test_unknown_names_ignored(self):
        # A saved layout naming a monitor that's gone (Mutter crashed on those).
        lm, _ = GnomeBackend.layout(self.st, {"Meta-1": (5000, 0), "DP-1": (1920, 0)})
        self.assertNotIn("Meta-1", [m[5][0][0] for m in lm])
        self.assertEqual(len(lm), 3)

    @unittest.skipUnless(HAVE_GI, "needs PyGObject")
    def test_layout_mode_passed_when_changeable(self):
        st = state(self.st[1], self.st[2], layout_mode=2, changeable=True)
        _, props = GnomeBackend.layout(st, {})
        self.assertEqual(props["layout-mode"].unpack(), 2)


class StateFileTest(unittest.TestCase):
    def test_ours_roundtrip(self):
        with tempfile.TemporaryDirectory() as d:
            old = os.environ.get("XDG_RUNTIME_DIR")
            os.environ["XDG_RUNTIME_DIR"] = d
            try:
                self.assertEqual(GnomeBackend.ours(), [])
                gnome.state_file().write_text("Meta-3\nMeta-4\n")
                self.assertEqual(GnomeBackend.ours(), ["Meta-3", "Meta-4"])
            finally:
                if old is None:
                    del os.environ["XDG_RUNTIME_DIR"]
                else:
                    os.environ["XDG_RUNTIME_DIR"] = old


if __name__ == "__main__":
    unittest.main()
