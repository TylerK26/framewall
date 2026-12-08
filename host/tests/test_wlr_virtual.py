"""Virtual monitor sources of the wlr backend (fake runtime dir, fake swaymsg/hyprctl)."""
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HOST = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HOST))
from framewall_host.backends import wlr_virtual  # noqa: E402

# A swaymsg stand-in: outputs live in a JSON file; create_output adds
# HEADLESS-<next>, "output X unplug" removes X.
FAKE_SWAYMSG = r'''#!/usr/bin/env python3
import json, os, sys
state = os.environ["FAKE_SWAY_STATE"]
outs = json.load(open(state))
a = sys.argv[1:]
if a[:2] == ["-t", "get_outputs"]:
    print(json.dumps([{"name": n} for n in outs["names"]]))
elif a == ["create_output"]:
    outs["n"] += 1
    outs["names"].append(f"HEADLESS-{outs['n']}")
    print(json.dumps([{"success": True}]))
elif len(a) == 3 and a[0] == "output" and a[2] == "unplug":
    outs["names"].remove(a[1])
    print(json.dumps([{"success": True}]))
else:
    sys.exit(2)
json.dump(outs, open(state, "w"))
'''


class SocketDiscovery(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.run = Path(self.tmp.name)
        env = {k: v for k, v in os.environ.items() if k not in ("SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE", "NIRI_SOCKET", "FRAMEWALL_VIRTUAL")}
        env["XDG_RUNTIME_DIR"] = str(self.run)
        self.env = mock.patch.dict(os.environ, env, clear=True)
        self.env.start()

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def test_sway_socket_of_a_running_sway_only(self):
        uid = os.getuid()
        (self.run / f"sway-ipc.{uid}.999999999.sock").touch()   # dead pid
        self.assertIsNone(wlr_virtual.sway_socket())
        live = self.run / f"sway-ipc.{uid}.{os.getpid()}.sock"
        live.touch()
        self.assertEqual(wlr_virtual.sway_socket(), str(live))

    def test_hyprland_signature_of_a_running_instance(self):
        dead = self.run / "hypr" / "dead_sig"
        dead.mkdir(parents=True)
        (dead / "hyprland.lock").write_text("999999999\nwayland-1\n")
        (dead / ".socket.sock").touch()
        self.assertIsNone(wlr_virtual.hyprland_signature())
        live = self.run / "hypr" / "live_sig"
        live.mkdir()
        (live / "hyprland.lock").write_text(f"{os.getpid()}\nwayland-1\n")
        (live / ".socket.sock").touch()
        self.assertEqual(wlr_virtual.hyprland_signature(), "live_sig")

    def test_pick(self):
        self.assertIsInstance(wlr_virtual.pick(), wlr_virtual.VkmsVirtuals)
        (self.run / f"sway-ipc.{os.getuid()}.{os.getpid()}.sock").touch()
        self.assertIsInstance(wlr_virtual.pick(), wlr_virtual.SwayVirtuals)
        with mock.patch.dict(os.environ, {"FRAMEWALL_VIRTUAL": "vkms"}):
            self.assertIsInstance(wlr_virtual.pick(), wlr_virtual.VkmsVirtuals)
        with mock.patch.dict(os.environ, {"NIRI_SOCKET": "/x"}):   # niri: always vkms
            self.assertIsInstance(wlr_virtual.pick(), wlr_virtual.VkmsVirtuals)


class SwayVirtuals(unittest.TestCase):
    def test_add_remember_remove(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            bin_dir = d / "bin"
            bin_dir.mkdir()
            (bin_dir / "swaymsg").write_text(FAKE_SWAYMSG)
            (bin_dir / "swaymsg").chmod(0o755)
            state = d / "outputs.json"
            state.write_text(json.dumps({"n": 1, "names": ["eDP-1", "HEADLESS-1"]}))
            env = {"XDG_RUNTIME_DIR": str(d), "PATH": f"{bin_dir}:{os.environ['PATH']}", "FAKE_SWAY_STATE": str(state)}
            with mock.patch.dict(os.environ, env):
                v = wlr_virtual.SwayVirtuals("/fake.sock")
                v.add(2)
                self.assertEqual(v.expected(2), ["HEADLESS-2", "HEADLESS-3"])
                # A later `down` is another process: it reads the names back.
                v2 = wlr_virtual.SwayVirtuals("/fake.sock")
                self.assertEqual(v2.ours(), {"HEADLESS-2", "HEADLESS-3"})
                v2.remove()
                self.assertEqual(json.loads(state.read_text())["names"], ["eDP-1", "HEADLESS-1"])
                self.assertEqual(v2.ours(), set())


# A hyprctl stand-in for Hyprland 0.57 with a Lua config: `keyword` is an
# unknown request, `eval` records the Lua it was given.
FAKE_HYPRCTL = r'''#!/usr/bin/env python3
import json, os, sys
a = sys.argv[1:]
if a[:3] == ["-j", "monitors", "all"]:
    print(json.dumps([{"name": "eDP-1", "width": 1920, "height": 1200},
                      {"name": "FRAMEWALL-1", "width": 1920, "height": 1080}]))
elif a[:1] == ["keyword"]:
    print("unknown request")
elif a[:1] == ["eval"]:
    open(os.environ["FAKE_HYPR_LOG"], "a").write(a[1] + "\n")
    print("ok")
else:
    sys.exit(2)
'''


class HyprlandVirtuals(unittest.TestCase):
    def test_lua_config_mode_and_sizes(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "hyprctl").write_text(FAKE_HYPRCTL)
            (d / "hyprctl").chmod(0o755)
            log = d / "eval.log"
            with mock.patch.dict(os.environ, {"PATH": f"{d}:{os.environ['PATH']}", "FAKE_HYPR_LOG": str(log)}):
                v = wlr_virtual.HyprlandVirtuals("sig")
                v.set_mode("FRAMEWALL-1", 1920, 1080, 144, -1920, 60)
                self.assertEqual(log.read_text().strip(),
                                 'hl.monitor({output = "FRAMEWALL-1", mode = "1920x1080@144", '
                                 'position = "-1920x60", scale = 1})')
                # wlr-output-management shows Hyprland's headless outputs without modes.
                self.assertEqual(v.modes(), {"FRAMEWALL-1": (1920, 1080)})


if __name__ == "__main__":
    unittest.main()
