"""wlroots-style compositors: niri, Sway, Hyprland, and others that speak
the wlr protocols (labwc, Wayfire, river, COSMIC, ...).

- Screens are read and moved with wlr-output-management, through `wlr-randr`.
- Virtual monitors: Sway's and Hyprland's own headless outputs there,
  vkms (see vkms.py) everywhere else (wlr_virtual.py).
- Sunshine captures with wlr-screencopy (`capture = wlr`); its
  `output_name = workspace` (sunshine/0006) combines the screens in the
  wall's rectangle into one stream.
"""
from __future__ import annotations

import json
import os
import shutil
import time

from ..config import Preset
from ..plan import Screen
from . import HostError, wlr_virtual
from .linux import LinuxBackend
from .linux import run as _run

# wlr-output-management transforms that swap width and height
_ROTATED = {"90", "270", "flipped-90", "flipped-270"}


def compositor_name() -> str:
    if os.environ.get("NIRI_SOCKET"):
        return "niri"
    if wlr_virtual.hyprland_signature():
        return "Hyprland"
    if wlr_virtual.sway_socket():
        return "Sway"
    desk = os.environ.get("XDG_CURRENT_DESKTOP", "").split(":")[0]
    return desk or "The compositor"


class WlrBackend(LinuxBackend):
    name = "wlr"
    capture = "wlr"

    @property
    def compositor_label(self) -> str:
        return compositor_name()

    @property
    def virt(self):
        if not hasattr(self, "_virt"):
            self._virt = wlr_virtual.pick()
        return self._virt

    # ---- screens -------------------------------------------------------------
    def _outputs(self) -> list[dict]:
        r = _run("wlr-randr", "--json", timeout=10)
        if r.returncode != 0:
            raise HostError(f"wlr-randr failed: {r.stderr.strip() or r.returncode} "
                            "(does this compositor support wlr-output-management?)")
        try:
            return json.loads(r.stdout)
        except ValueError:
            raise HostError("wlr-randr printed something that isn't JSON")

    @staticmethod
    def parse_screens(outputs: list[dict], ours: set[str],
                      modes: dict[str, tuple[int, int]] | None = None) -> list[Screen]:
        out = []
        for o in outputs:
            if not o.get("enabled", True):
                continue
            mode = next((m for m in o.get("modes", []) if m.get("current")), None)
            if not mode and o["name"] in (modes or {}):
                w, h = modes[o["name"]]
                mode = {"width": w, "height": h}
            if not mode:
                continue
            w, h = mode["width"], mode["height"]
            if str(o.get("transform", "normal")) in _ROTATED:
                w, h = h, w
            scale = o.get("scale") or 1
            name = o["name"]
            pos = o.get("position") or {"x": 0, "y": 0}
            out.append(Screen(name, pos["x"], pos["y"], round(w / scale), round(h / scale), scale,
                              # HEADLESS-n, FRAMEWALL-n: a compositor's own virtual outputs
                              physical=name not in ours and not name.startswith(("HEADLESS-", "FRAMEWALL-")),
                              ours=name in ours, primary=False))
        phys = [s for s in out if s.physical]
        if phys:   # no "primary" in wlr: the screen at 0,0, else the top-left one
            min(phys, key=lambda s: (s.x != 0 or s.y != 0, s.y, s.x)).primary = True
        return out

    def screens(self) -> list[Screen]:
        return self.parse_screens(self._outputs(), self.virt.ours(), self.virt.modes())

    def add_virtuals(self, preset: Preset) -> list[str]:
        try:
            self.virt.add(preset.count)
        except BaseException:
            self.remove_virtuals()
            raise
        # The compositor sees them as hotplugged monitors: wait until it uses them.
        deadline = time.monotonic() + 15
        while True:
            names = self.virt.expected(preset.count)
            enabled = {o["name"] for o in self._outputs() if o.get("enabled", True)}
            if len(names) == preset.count and all(n in enabled for n in names):
                return names
            if time.monotonic() > deadline:
                self.remove_virtuals()
                raise HostError(f"the virtual monitors ({' '.join(names) or 'none'}) didn't appear "
                                f"in {compositor_name()} within 15 s")
            time.sleep(0.2)

    def remove_virtuals(self) -> None:
        self.virt.remove()

    def apply_positions(self, positions, preset, virtual_names) -> None:
        # One call, one configuration: compositors may rearrange screens moved
        # one at a time, and Sunshine maps the mouse using the positions at
        # capture start.
        args = []
        hypr = isinstance(self.virt, wlr_virtual.HyprlandVirtuals)
        for name, (x, y) in positions.items():
            if preset and name in virtual_names and hypr:
                self.virt.set_mode(name, preset.width, preset.height, preset.hz, x, y)
                continue
            args += ["--output", name, "--pos", f"{x},{y}"]
            if preset and name in virtual_names:
                args += ["--custom-mode", f"{preset.width}x{preset.height}@{preset.hz}Hz", "--scale", "1"]
        if args:
            r = _run("wlr-randr", *args, timeout=15)
            if r.returncode != 0:
                raise HostError(f"wlr-randr couldn't arrange the screens: {r.stderr.strip() or r.returncode}")
        if preset:
            time.sleep(1)

    def warn_sandbox(self, preset: Preset) -> str | None:
        scaled = [s.name for s in self.screens() if s.physical and s.scale != 1]
        if scaled:
            return (f"{' '.join(scaled)} use display scaling: the wall may be cut off or offset "
                    "(set them to 100% for streaming)")
        return None

    # ---- service ----------------------------------------------------------------
    def check(self) -> None:
        if not shutil.which("wlr-randr"):
            raise HostError("wlr-randr not found (install wlr-randr)")
        self._outputs()
        self.virt.check()

    def service_status(self) -> str:
        lines = [self.service_units()]
        for s in self.screens():
            tag = " [primary]" if s.primary else " [virtual]" if s.ours else "" if s.physical else " [other virtual]"
            lines.append(f"{s.name}{tag}: {s.width}x{s.height} at {s.x},{s.y}"
                         + (f" (scale {s.scale})" if s.scale != 1 else ""))
        lines.append(self.virt.status())
        return "\n".join(p for p in lines if p)
