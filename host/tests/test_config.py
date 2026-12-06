"""Config tests: python3 -m unittest discover -s host/tests"""
import os
import shutil
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
from framewall_host import config  # noqa: E402


class ConfigTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.env = mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": str(self.tmp), "APPDATA": str(self.tmp)})
        self.env.start()
        self.dir = self.tmp / "framewall"
        self.dir.mkdir()

    def tearDown(self):
        self.env.stop()
        shutil.rmtree(self.tmp)

    def test_defaults_without_a_file(self):
        cfg = config.load()
        self.assertEqual(cfg.port, 48389)
        self.assertIsNone(cfg.path)
        self.assertEqual(cfg.firewall_ports("tcp"), [48384, 48389, 48394, 48410])
        self.assertEqual(cfg.firewall_ports("udp"), [48395, 48398, 48399, 48400, 48402])

    def test_example_parses(self):
        example = Path(__file__).parent.parent / "config.example.toml"
        cfg = config.load(example)
        self.assertEqual([str(p) for p in cfg.presets],
                         ["2 1920x1080 144", "2 1920x1080 120", "2 1920x1080 108", "2 1920x1080 90"])
        self.assertEqual(cfg.physical, "all")

    def test_toml(self):
        (self.dir / "config.toml").write_text('port = 50000\nphysical = "primary"\nfec_percent = 40\n'
                                              'presets = ["3 2560x1440 90"]\n')
        cfg = config.load()
        self.assertEqual((cfg.port, cfg.physical, cfg.fec_percent), (50000, "primary", 40))
        self.assertEqual([(p.count, p.width, p.height, p.hz) for p in cfg.presets], [(3, 2560, 1440, 90)])

    def test_bad_preset(self):
        (self.dir / "config.toml").write_text('presets = ["two 1920x1080 144"]\n')
        with self.assertRaises(ValueError):
            config.load()

    @unittest.skipIf(config.WINDOWS or not shutil.which("bash"), "the old config is bash (Linux)")
    def test_migrate_legacy(self):
        (self.dir / "config").write_text('NAME="laptop wall"\nPORT=48500\nPHYSICAL=primary\nFEC_PERCENT=40\n'
                                         'PRESETS=(\n  "2 1920x1080 144"\n  "1 2560x1440 90"\n)\n')
        legacy = config.load()
        self.assertEqual((legacy.name, legacy.port), ("laptop wall", 48500))
        toml = config.migrate_legacy()
        self.assertEqual(toml, self.dir / "config.toml")
        self.assertFalse((self.dir / "config").exists())
        self.assertTrue((self.dir / "config.bash-old").exists())
        with open(toml, "rb") as f:
            tomllib.load(f)
        cfg = config.load()
        for attr in ("name", "port", "physical", "fec_percent", "presets"):
            self.assertEqual(getattr(cfg, attr), getattr(legacy, attr), attr)
        self.assertIsNone(config.migrate_legacy())   # only once


if __name__ == "__main__":
    unittest.main()
