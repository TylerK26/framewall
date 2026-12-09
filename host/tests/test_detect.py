"""Which backend detect() picks: python3 -m unittest discover -s host/tests"""
import os
import sys
import unittest
from pathlib import Path
from unittest import mock

HOST = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HOST))
from framewall_host.backends import detect  # noqa: E402
from framewall_host.config import Config  # noqa: E402

CLEAR = ("FRAMEWALL_BACKEND", "FRAMEWALL_DEFAULT_BACKEND", "XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP",
         "NIRI_SOCKET", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE")


@unittest.skipIf(sys.platform == "win32", "Linux desktops")
class DetectTest(unittest.TestCase):
    def name(self, **env):
        base = {k: v for k, v in os.environ.items() if k not in CLEAR}
        with mock.patch.dict(os.environ, {**base, **env}, clear=True):
            return detect(Config()).name

    def test_desktops(self):
        self.assertEqual(self.name(XDG_CURRENT_DESKTOP="KDE"), "kwin")
        self.assertEqual(self.name(XDG_CURRENT_DESKTOP="ubuntu:GNOME"), "gnome")
        self.assertEqual(self.name(XDG_CURRENT_DESKTOP="niri"), "wlr")
        self.assertEqual(self.name(NIRI_SOCKET="/run/user/1000/niri.sock"), "wlr")

    def test_current_desktop_beats_a_stale_session_desktop(self):
        # The user manager kept Plasma's XDG_SESSION_DESKTOP into a niri login.
        self.assertEqual(self.name(XDG_CURRENT_DESKTOP="niri", XDG_SESSION_DESKTOP="KDE"), "wlr")

    def test_service_default_and_override(self):
        # The service installed on niri, started without the session's variables.
        self.assertEqual(self.name(FRAMEWALL_DEFAULT_BACKEND="wlr"), "wlr")
        # ...but logging into Plasma later picks KWin.
        self.assertEqual(self.name(FRAMEWALL_DEFAULT_BACKEND="wlr", XDG_CURRENT_DESKTOP="KDE"), "kwin")
        self.assertEqual(self.name(FRAMEWALL_BACKEND="gnome", XDG_CURRENT_DESKTOP="KDE"), "gnome")
        self.assertEqual(self.name(), "kwin")


if __name__ == "__main__":
    unittest.main()
