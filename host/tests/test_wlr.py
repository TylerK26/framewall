"""wlr backend and vkms helper tests (fake sysfs/configfs): python3 -m unittest discover -s host/tests"""
import importlib.machinery
import importlib.util
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

HOST = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HOST))
from framewall_host.backends import vkms  # noqa: E402
from framewall_host.backends.wlr import WlrBackend  # noqa: E402


def load_helper():
    path = HOST / "vkms-helper" / "framewall-vkms-helper"
    loader = importlib.machinery.SourceFileLoader("fw_vkms_helper", str(path))
    spec = importlib.util.spec_from_loader("fw_vkms_helper", loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def out(name, x, y, w, h, scale=1.0, transform="normal", enabled=True):
    return {"name": name, "enabled": enabled, "position": {"x": x, "y": y}, "scale": scale,
            "transform": transform, "modes": [{"width": w, "height": h, "refresh": 60.0, "current": True}]}


class ParseScreensTest(unittest.TestCase):
    def test_mode_from_backend_when_output_lists_none(self):
        # Hyprland's headless outputs come without modes over wlr-output-management.
        bare = {"name": "FRAMEWALL-1", "enabled": True, "position": {"x": 1920, "y": 0}, "modes": []}
        s = WlrBackend.parse_screens([out("eDP-1", 0, 0, 1920, 1200), bare], {"FRAMEWALL-1"},
                                     {"FRAMEWALL-1": (1920, 1080)})
        self.assertEqual([(x.name, x.width, x.height, x.ours) for x in s],
                         [("eDP-1", 1920, 1200, False), ("FRAMEWALL-1", 1920, 1080, True)])
        self.assertEqual(len(WlrBackend.parse_screens([bare], set())), 0)

    def test_physical_virtual_and_primary(self):
        s = WlrBackend.parse_screens([out("DP-1", 1920, 0, 2560, 1440), out("eDP-1", 0, 0, 1920, 1200),
                                      out("Virtual-1", 4480, 0, 1920, 1080), out("HEADLESS-1", 0, 2000, 800, 600),
                                      out("HDMI-A-1", 0, 0, 1920, 1080, enabled=False)], {"Virtual-1"})
        by = {x.name: x for x in s}
        self.assertNotIn("HDMI-A-1", by)
        self.assertTrue(by["eDP-1"].primary and by["eDP-1"].physical)
        self.assertFalse(by["DP-1"].primary)
        self.assertTrue(by["Virtual-1"].ours and not by["Virtual-1"].physical)
        self.assertFalse(by["HEADLESS-1"].physical or by["HEADLESS-1"].ours)

    def test_scale_and_rotation(self):
        s = WlrBackend.parse_screens([out("DP-1", 0, 0, 3840, 2160, scale=2.0),
                                      out("DP-2", 1920, 0, 1920, 1080, transform="90")], set())
        self.assertEqual((s[0].width, s[0].height), (1920, 1080))
        self.assertEqual((s[1].width, s[1].height), (1080, 1920))

    def test_primary_without_screen_at_origin(self):
        s = WlrBackend.parse_screens([out("DP-2", 2000, 0, 100, 100), out("DP-1", 500, 0, 100, 100)], set())
        self.assertTrue(next(x for x in s if x.name == "DP-1").primary)


class FakeSysfsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def test_connectors(self):
        drm = self.tmp / "class" / "drm"
        faux = self.tmp / "devices" / "faux" / "framewall"
        gpu = self.tmp / "devices" / "pci0000:00" / "0000:00:02.0"
        for d in (drm, faux, gpu):
            d.mkdir(parents=True)
        (drm / "card0").mkdir()
        (drm / "card0" / "device").symlink_to(faux)
        (drm / "card1").mkdir()
        (drm / "card1" / "device").symlink_to(gpu)
        for i, st in ((1, "connected"), (2, "disconnected"), (10, "connected")):
            c = drm / f"card0-Virtual-{i}"
            c.mkdir()
            (c / "status").write_text(st + "\n")
        (drm / "card1-eDP-1").mkdir()
        old, vkms.DRM = vkms.DRM, drm
        try:
            self.assertEqual(vkms.connectors(), ["Virtual-1", "Virtual-2", "Virtual-10"])
            self.assertEqual(vkms.connectors(connected_only=True), ["Virtual-1", "Virtual-10"])
        finally:
            vkms.DRM = old

    def test_helper(self):
        h = load_helper()
        cfg = self.tmp / "vkms"
        cfg.mkdir()
        h.CONFIGFS, h.INSTANCE = str(cfg), str(cfg / "framewall")
        self.assertEqual(h.handle("status\n"), "ok absent")
        self.assertEqual(h.handle("unplug\n"), "ok")
        self.assertFalse((cfg / "framewall").exists())   # unplug never creates the device
        self.assertTrue(h.handle("plug 9").startswith("error"))
        self.assertTrue(h.handle("plug -1").startswith("error"))
        self.assertTrue(h.handle("plug 2 3").startswith("error"))
        self.assertTrue(h.handle("rm -rf /").startswith("error"))
        # the real configfs makes these when the directories are made
        for i in range(h.MAX):
            (cfg / "framewall" / "connectors" / f"connector{i}").mkdir(parents=True)
            (cfg / "framewall" / "connectors" / f"connector{i}" / "status").write_text("1")
        (cfg / "framewall" / "enabled").write_text("0")
        self.assertEqual(h.handle("plug 2"), "ok")
        self.assertEqual((cfg / "framewall" / "enabled").read_text(), "1")
        self.assertEqual(h.handle("status"), "ok connected=2")
        link = cfg / "framewall" / "connectors" / "connector1" / "possible_encoders" / "encoder1"
        self.assertTrue(link.is_symlink())
        self.assertEqual(os.readlink(link), str(cfg / "framewall" / "encoders" / "encoder1"))
        self.assertEqual(h.handle("plug 3"), "ok")   # device already there: only connectors change
        self.assertEqual(h.handle("status"), "ok connected=3")
        self.assertEqual(h.handle("unplug"), "ok")
        self.assertEqual(h.handle("status"), "ok connected=0")
        self.assertTrue((cfg / "framewall").is_dir())   # never removed by a socket command


if __name__ == "__main__":
    unittest.main()
