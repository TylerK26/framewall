"""Layout planner tests: python3 -m unittest discover -s host/tests"""
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
from framewall_host.plan import Screen, plan, shifted  # noqa: E402


def scr(name, x, y, w, h, **kw):
    return Screen(name, x, y, w, h, **kw)


class PlanTest(unittest.TestCase):
    def test_single_screen(self):
        p = plan([scr("eDP-1", 0, 0, 1920, 1200, primary=True)], ["v1", "v2"], 1920, 1080)
        self.assertEqual(p.wall, (5760, 1200))
        self.assertEqual(p.block, (1920, 1200))
        self.assertEqual(p.region, (0, 0, 5760, 1200))
        self.assertEqual(p.positions, {"eDP-1": (1920, 0), "v1": (0, 60), "v2": (3840, 60)})
        self.assertEqual(p.saved, {"eDP-1": (0, 0)})

    def test_two_screens_keep_arrangement(self):
        s = [scr("DP-1", 0, 0, 2560, 1440, primary=True), scr("DP-2", 2560, 200, 1920, 1080)]
        p = plan(s, ["v1", "v2", "v3"], 1920, 1080)
        self.assertEqual(p.block, (4480, 1440))
        self.assertEqual(p.positions["DP-1"], (1920, 0))
        self.assertEqual(p.positions["DP-2"], (1920 + 2560, 200))
        self.assertEqual(p.positions["v1"], (0, 180))
        self.assertEqual(p.positions["v2"], (1920 + 4480, 180))
        self.assertEqual(p.positions["v3"], (1920 + 4480 + 1920, 180))
        self.assertEqual(p.wall, (1920 * 3 + 4480, 1440))

    def test_excluded_screen_wall_to_the_right(self):
        s = [scr("DP-1", 0, 0, 2560, 1440, primary=True), scr("HDMI-A-1", 2560, 0, 1920, 1080)]
        p = plan(s, ["v1", "v2"], 1920, 1080, physical="primary")
        self.assertEqual(p.region[0], 4480)
        self.assertEqual(p.positions["DP-1"], (4480 + 1920, 0))
        self.assertNotIn("HDMI-A-1", p.positions)
        self.assertEqual(p.saved["HDMI-A-1"], (2560, 0))

    def test_none_and_unknown(self):
        s = [scr("eDP-1", 0, 0, 1920, 1200)]
        p = plan(s, ["v1"], 1920, 1080, physical="none")
        self.assertEqual(p.positions, {"v1": (1920, 0)})
        p = plan(s, ["v1"], 1920, 1080, physical="DP-9")
        self.assertTrue(any("DP-9" in w for w in p.warnings))

    def test_ignores_leftover_wall_monitors_and_scaling_warning(self):
        s = [scr("eDP-1", 0, 0, 1280, 800, scale=1.5), scr("Virtual-wall1", 1280, 0, 1920, 1080, physical=False, ours=True)]
        p = plan(s, ["Virtual-wall1"], 1920, 1080)
        self.assertEqual(p.region, (0, 0, 3200, 1080))
        self.assertTrue(any("150%" in w for w in p.warnings))

    def test_shifted_keeps_primary_at_origin(self):
        p = plan([scr("\\\\.\\DISPLAY1", 0, 0, 1920, 1200, primary=True)], ["a", "b"], 1920, 1080)
        q = shifted(p, -1920, 0)
        self.assertEqual(q.positions["\\\\.\\DISPLAY1"], (0, 0))
        self.assertEqual(q.region, (-1920, 0, 5760, 1200))


if __name__ == "__main__":
    unittest.main()
