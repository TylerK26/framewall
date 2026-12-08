"""GNOME (Mutter, Wayland).

- Virtual monitors: Mutter's own, one per "virtual" screencast stream
  (gnome_monitors.py keeps them open, as the user unit
  framewall-gnome-monitors). No root helper, nothing to install but
  PyGObject and GStreamer's PipeWire plugin.
- Screens are read and moved with org.gnome.Mutter.DisplayConfig, the
  interface GNOME Settings uses (temporary configurations only: nothing is
  saved to monitors.xml, and there's no "keep these settings?" prompt).
- Sunshine captures the wall's rectangle with one Mutter area screencast
  (`capture = mutter`, sunshine/0007).
"""
from __future__ import annotations

import os
import shutil
import sys
import time
from pathlib import Path

from ..config import Preset
from ..plan import Screen
from . import HostError
from .linux import LinuxBackend
from .linux import run as _run
from .wlr_virtual import natural, runtime_dir

DC = "org.gnome.Mutter.DisplayConfig"
UNIT = "framewall-gnome-monitors"
VIRTUAL_PRODUCT = "Virtual remote monitor"   # what Mutter calls RecordVirtual's monitors
_SWAPPED = {1, 3, 5, 7}                      # 90, 270, flipped-90, flipped-270
HOLDER = Path(__file__).with_name("gnome_monitors.py")


def state_file() -> Path:
    """Our monitors' connector names (Mutter numbers them; names aren't reused)."""
    return runtime_dir() / "framewall-gnome-monitors"


class GnomeBackend(LinuxBackend):
    name = "gnome"
    capture = "mutter"
    compositor_label = "Mutter"

    # ---- D-Bus ---------------------------------------------------------------
    def _bus(self):
        if not hasattr(self, "_conn"):
            try:
                from gi.repository import Gio
                self._conn = Gio.bus_get_sync(Gio.BusType.SESSION)
            except Exception as e:
                raise HostError(f"can't reach the session bus ({e}); is python-gobject installed?")
        return self._conn

    def _call(self, method: str, args=None, ret: str | None = None):
        from gi.repository import Gio, GLib
        try:
            r = self._bus().call_sync(DC, "/org/gnome/Mutter/DisplayConfig", DC, method, args,
                                      GLib.VariantType(ret) if ret else None,
                                      Gio.DBusCallFlags.NONE, 10000, None)
        except GLib.Error as e:
            raise HostError(f"Mutter: {method} failed: {e.message}")
        return r.unpack() if r is not None else None

    def current_state(self) -> tuple:
        """GetCurrentState: (serial, monitors, logical monitors, properties)."""
        return self._call("GetCurrentState", None, "(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})")

    def _apply(self, serial: int, logical: list, props: dict) -> None:
        from gi.repository import GLib
        self._call("ApplyMonitorsConfig",
                   GLib.Variant("(uua(iiduba(ssa{sv}))a{sv})", (serial, 1, logical, props)))   # 1: temporary

    # ---- screens ---------------------------------------------------------------
    @staticmethod
    def _monitors(state: tuple) -> dict[str, dict]:
        """connector -> {product, label, mode: (id, w, h)}"""
        out = {}
        for (connector, _vendor, product, _serial), modes, props in state[1]:
            cur = next((m for m in modes if m[6].get("is-current")), None)
            out[connector] = {"product": product, "label": props.get("display-name", ""),
                              "mode": (cur[0], cur[1], cur[2]) if cur else None}
        return out

    @staticmethod
    def ours() -> list[str]:
        try:
            return state_file().read_text().split()
        except OSError:
            return []

    @classmethod
    def parse_screens(cls, state: tuple, ours: list[str]) -> list[Screen]:
        mons = cls._monitors(state)
        logical_layout = state[3].get("layout-mode", 1) == 1   # 1: logical pixels, 2: physical
        out = []
        for x, y, scale, transform, primary, members, _props in state[2]:
            name = members[0][0]
            mode = mons.get(name, {}).get("mode")
            if not mode:
                continue
            w, h = mode[1], mode[2]
            if transform in _SWAPPED:
                w, h = h, w
            if logical_layout:
                w, h = round(w / scale), round(h / scale)
            product = mons[name]["product"]
            out.append(Screen(name, x, y, w, h, scale,
                              physical=product != VIRTUAL_PRODUCT and name not in ours,
                              primary=primary, label=mons[name]["label"], ours=name in ours))
        return out

    def screens(self) -> list[Screen]:
        return self.parse_screens(self.current_state(), self.ours())

    @staticmethod
    def layout(state: tuple, positions: dict[str, tuple[int, int]]) -> tuple[list, dict]:
        """ApplyMonitorsConfig's logical monitors and properties: every
        logical monitor Mutter has now (it wants them all), with the given
        ones moved, shifted so the layout starts at 0,0 (Mutter refuses
        others). Names Mutter doesn't have (anymore) are left out: naming one
        crashes some Mutter versions."""
        mons = GnomeBackend._monitors(state)
        placed = []
        for x, y, scale, transform, primary, members, _props in state[2]:
            name = members[0][0]
            x, y = positions.get(name, (x, y))
            placed.append([x, y, scale, transform, primary,
                           [(c[0], mons[c[0]]["mode"][0], {}) for c in members if mons.get(c[0], {}).get("mode")]])
        if not placed:
            return [], {}
        dx = min(p[0] for p in placed)
        dy = min(p[1] for p in placed)
        logical = [(x - dx, y - dy, s, t, p, m) for x, y, s, t, p, m in placed if m]
        props = {}
        if state[3].get("supports-changing-layout-mode"):
            from gi.repository import GLib
            props["layout-mode"] = GLib.Variant("u", state[3].get("layout-mode", 1))
        return logical, props

    def apply_positions(self, positions, preset, virtual_names) -> None:
        # One configuration for all screens: Sunshine maps the mouse using the
        # positions at capture start. The virtual monitors already have the
        # preset's mode (the holder asked for it).
        state = self.current_state()
        logical, props = self.layout(state, positions)
        if logical:
            self._apply(state[0], logical, props)
        if preset:
            time.sleep(1)

    # ---- virtual monitors --------------------------------------------------------
    def _virtual_connectors(self) -> list[str]:
        return [c for c, m in self._monitors(self.current_state()).items() if m["product"] == VIRTUAL_PRODUCT]

    def add_virtuals(self, preset: Preset) -> list[str]:
        before = set(self._virtual_connectors())
        # The holder must reach this session's bus (the user manager's
        # environment may lack it).
        bus = os.environ.get("DBUS_SESSION_BUS_ADDRESS")
        r = _run("systemd-run", "--user", "--quiet", "--collect", f"--unit={UNIT}",
                 *([f"--setenv=DBUS_SESSION_BUS_ADDRESS={bus}"] if bus else []),
                 sys.executable, str(HOLDER), str(preset.count), str(preset.width), str(preset.height), str(preset.hz))
        if r.returncode != 0:
            raise HostError(f"couldn't start {UNIT}: {r.stderr.strip() or r.returncode}")
        deadline = time.monotonic() + 15
        while True:
            new = sorted((c for c in self._virtual_connectors() if c not in before), key=natural)
            if len(new) >= preset.count:
                new = new[:preset.count]
                state_file().write_text("".join(n + "\n" for n in new))
                # Mutter lays new monitors out itself: wait until they're placed.
                if all(n in {s.name for s in self.screens()} for n in new):
                    return new
            active = _run("systemctl", "--user", "is-active", f"{UNIT}.service").stdout.strip()
            if active not in ("active", "activating") or time.monotonic() > deadline:
                self.remove_virtuals()
                raise HostError(f"Mutter's virtual monitors didn't appear (journalctl --user -u {UNIT})")
            time.sleep(0.2)

    def remove_virtuals(self) -> None:
        ours = set(self.ours())
        _run("systemctl", "--user", "stop", f"{UNIT}.service")
        _run("systemctl", "--user", "reset-failed", f"{UNIT}.service")
        # Wait until Mutter has dropped them: `down` moves the screens next.
        deadline = time.monotonic() + 5
        while ours and time.monotonic() < deadline:
            try:
                if not ours & set(self._virtual_connectors()):
                    break
            except HostError:
                break
            time.sleep(0.1)
        state_file().unlink(missing_ok=True)

    def warn_sandbox(self, preset: Preset) -> str | None:
        scaled = [s.label or s.name for s in self.screens() if s.physical and s.scale != 1]
        if scaled:
            return (f"{', '.join(scaled)} use display scaling: the wall may be cut off or offset "
                    "(set them to 100% for streaming)")
        return None

    # ---- service ----------------------------------------------------------------
    def check(self) -> None:
        if not shutil.which("systemd-run"):
            raise HostError("systemd-run not found")
        r = _run(sys.executable, "-c", "import gi; gi.require_version('Gst', '1.0'); from gi.repository import Gst;"
                 "Gst.init(None); import sys; sys.exit(Gst.ElementFactory.find('pipewiresrc') is None)")
        if r.returncode != 0:
            raise HostError("the virtual monitors need PyGObject and GStreamer's PipeWire plugin "
                            "(e.g. pacman -S python-gobject gst-plugin-pipewire; "
                            "apt install python3-gi gir1.2-gstreamer-1.0 gstreamer1.0-pipewire)")
        self.current_state()

    def service_status(self) -> str:
        lines = [self.service_units()]
        for s in self.screens():
            tag = " [primary]" if s.primary else " [virtual]" if s.ours else "" if s.physical else " [other virtual]"
            label = f" ({s.label})" if s.label and s.physical else ""
            lines.append(f"{s.name}{label}{tag}: {s.width}x{s.height} at {s.x},{s.y}"
                         + (f" (scale {s.scale:g})" if s.scale != 1 else ""))
        return "\n".join(p for p in lines if p)
