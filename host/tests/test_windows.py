"""Windows backend tests, runnable anywhere: winapi (ctypes.WinDLL at import)
is replaced by a stand-in module. python3 -m unittest discover -s host/tests"""
import sys
import tempfile
import types
import unittest
from dataclasses import dataclass
from pathlib import Path
from unittest import mock

HOST = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HOST))


@dataclass
class Adapter:
    description: str
    luid: tuple
    vendor: int
    vram: int


@dataclass
class Display:
    name: str
    primary: bool


@dataclass
class Path_:
    gdi_name: str
    source_adapter: tuple


class WinError(OSError):
    pass


def _fake_winapi():
    m = types.ModuleType("framewall_host.backends.winapi")
    m.WinError = WinError
    m.Adapter = Adapter
    m.set_dpi_aware = lambda: None
    m.adapters = lambda: []
    m.displays = lambda: []
    m.active_paths = lambda: []
    m.gdi_name_of_target = lambda adapter, target: None
    m.extend_desktop = lambda: None
    return m


# Import windows.py against the stand-in, then take the stand-in out of
# sys.modules again so nothing else picks it up.
_real = sys.modules.get("framewall_host.backends.winapi")
sys.modules["framewall_host.backends.winapi"] = _fake_winapi()
try:
    from framewall_host.backends import windows  # noqa: E402
    from framewall_host.config import Config  # noqa: E402
finally:
    if _real is None:
        del sys.modules["framewall_host.backends.winapi"]
    else:
        sys.modules["framewall_host.backends.winapi"] = _real
winapi = windows.winapi

INTEL = (69403, 0)
SUDOVDA = (16151910, 0)
NVIDIA = (70000, 0)


class FakeVDA:
    def __init__(self):
        self.added, self.removed = [], []

    def add(self, guid, w, h, hz, name, serial):
        self.added.append(guid)
        return SUDOVDA, 259 + len(self.added)

    def remove(self, guid):
        self.removed.append(guid)


class AddVirtualsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        cfg = Config()
        cfg.sunshine_dir = Path(self.tmp.name)
        self.sup = windows.Supervisor(windows.WindowsBackend(cfg), "", {})
        self.sup.vda = FakeVDA()
        self.extends = 0
        self.patches = [mock.patch.object(windows.time, "sleep", lambda s: None)]
        for p in self.patches:
            p.start()

    def tearDown(self):
        for p in self.patches:
            p.stop()
        self.tmp.cleanup()

    def _extend(self):
        self.extends += 1

    def test_mirrored_monitor_gets_extended_once(self):
        # Mirrored: no display of its own until the topology is Extend.
        def name_of(adapter, target):
            return f"\\\\.\\DISPLAY{target - 245}" if self.extends else None
        with mock.patch.object(winapi, "gdi_name_of_target", name_of), \
             mock.patch.object(winapi, "extend_desktop", self._extend):
            names = self.sup._add(2, 1920, 1080, 144)
        self.assertEqual(names, ["\\\\.\\DISPLAY15", "\\\\.\\DISPLAY16"])
        self.assertEqual(self.extends, 1)   # the second one extended by itself

    def test_no_extend_when_windows_extends_by_itself(self):
        with mock.patch.object(winapi, "gdi_name_of_target", lambda a, t: f"\\\\.\\DISPLAY{t}"), \
             mock.patch.object(winapi, "extend_desktop", self._extend):
            self.sup._add(1, 1920, 1080, 144)
        self.assertEqual(self.extends, 0)

    def test_never_appears(self):
        with mock.patch.object(winapi, "gdi_name_of_target", lambda a, t: None), \
             mock.patch.object(winapi, "extend_desktop", self._extend):
            with self.assertRaisesRegex(windows.HostError, "Win\\+P"):
                self.sup._add(1, 1920, 1080, 144)
        self.assertEqual(self.extends, 1)
        self.assertEqual(len(self.sup.vda.removed), 1)


class CaptureAdapterTest(unittest.TestCase):
    """SudoVDA's adapter has the render GPU's name, vendor and VRAM."""

    def backend(self, adapter=""):
        cfg = Config()
        cfg.adapter = adapter
        return windows.WindowsBackend(cfg)

    def run_with(self, be, ads, paths, primary="\\\\.\\DISPLAY1"):
        with mock.patch.object(winapi, "adapters", lambda: ads), \
             mock.patch.object(winapi, "active_paths", lambda: paths), \
             mock.patch.object(winapi, "displays", lambda: [Display(primary, True)] if primary else []):
            return be.capture_adapter()

    def test_named_gpu_prefers_the_one_driving_a_screen(self):
        ads = [Adapter("Intel Arc 140T", SUDOVDA, 0x8086, 128), Adapter("Intel Arc 140T", INTEL, 0x8086, 128)]
        got = self.run_with(self.backend("Intel Arc 140T"), ads, [Path_("\\\\.\\DISPLAY1", INTEL)])
        self.assertEqual(got.luid, INTEL)

    def test_fallback_prefers_a_driving_gpu_over_a_same_size_twin(self):
        ads = [Adapter("Intel Arc 140T", SUDOVDA, 0x8086, 128), Adapter("Intel Arc 140T", INTEL, 0x8086, 128)]
        got = self.run_with(self.backend(), ads, [Path_("\\\\.\\DISPLAY3", INTEL)], primary=None)
        self.assertEqual(got.luid, INTEL)

    def test_primary_screen_gpu_wins_over_vram(self):
        ads = [Adapter("NVIDIA RTX 5060", NVIDIA, 0x10de, 8192), Adapter("Intel Arc 140T", INTEL, 0x8086, 128)]
        got = self.run_with(self.backend(), ads, [Path_("\\\\.\\DISPLAY1", INTEL)])
        self.assertEqual(got.luid, INTEL)

    def test_named_gpu_without_a_screen(self):
        ads = [Adapter("NVIDIA RTX 5060", NVIDIA, 0x10de, 8192), Adapter("Intel Arc 140T", INTEL, 0x8086, 128)]
        got = self.run_with(self.backend("NVIDIA RTX 5060"), ads, [Path_("\\\\.\\DISPLAY1", INTEL)])
        self.assertEqual(got.luid, NVIDIA)
        with self.assertRaises(windows.HostError):
            self.run_with(self.backend("Radeon"), ads, [])


if __name__ == "__main__":
    unittest.main()
