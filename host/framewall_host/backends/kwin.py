"""KDE Plasma 6 (Wayland): virtual monitors from krfb-virtualmonitor, screens
moved with kscreen-doctor, and the patched Sunshine's KWin capture
(`output_name = workspace`, sunshine/0001) captures the wall's rectangle.
"""
from __future__ import annotations

import base64
import json
import os
import re
import shutil
import subprocess
import time
from pathlib import Path

from ..config import Config, Preset
from ..plan import Screen
from . import Backend, EncoderChoice, HostError

VENDORS = {"0x10de": "NVIDIA", "0x8086": "Intel", "0x1002": "AMD"}
SERVICE = "framewall.service"


def _run(*args: str, check: bool = False) -> subprocess.CompletedProcess:
    return subprocess.run(args, capture_output=True, text=True, check=check)


def _read(path: Path) -> str:
    try:
        return path.read_text().strip()
    except OSError:
        return ""


class KWinBackend(Backend):
    name = "kwin"

    # ---- GPU and encoder ----------------------------------------------------
    # Sunshine must encode on the GPU KWin draws on: KWin hands it the screen
    # as GPU buffers that only that GPU can read. On a hybrid laptop that GPU
    # changes with the MUX mode (integrated, hybrid: Intel; discrete:
    # NVIDIA), so `serve` works it out every time the service starts.

    @staticmethod
    def _render_node(dev: Path) -> str | None:
        for n in sorted((dev / "drm").glob("renderD*")):
            return f"/dev/dri/{n.name}"
        return None

    @staticmethod
    def _cards():
        for n in sorted(Path("/sys/class/drm").glob("card[0-9]*")):
            if "-" not in n.name:   # not a connector
                yield n

    def compositor_gpu(self) -> Path | None:
        """The GPU KWin draws on, as its sysfs device. Tries, in order:
          1. the compositor's linux-dmabuf main device (wayland-info, from wayland-utils)
          2. KWin's OpenGL vendor, matched to a GPU of that vendor, preferring
             one with a screen connected
          3. the boot GPU"""
        if shutil.which("wayland-info"):
            m = re.search(r"main device: 0x([0-9A-Fa-f]+)", _run("wayland-info").stdout)
            if m:
                d = int(m.group(1), 16)
                maj = ((d >> 8) & 0xFFF) | ((d >> 32) & ~0xFFF)
                mnr = (d & 0xFF) | ((d >> 12) & ~0xFF)
                for n in Path("/sys/class/drm").iterdir():
                    if _read(n / "dev") == f"{maj}:{mnr}":
                        return (n / "device").resolve()
        info = ""
        for q in ("qdbus6", "qdbus"):
            if shutil.which(q):
                info = _run(q, "org.kde.KWin", "/KWin", "supportInformation").stdout
                if info:
                    break
        m = re.search(r"^OpenGL vendor string: (.*)$", info, re.M)
        gl = m.group(1) if m else ""
        want = ("0x10de" if "NVIDIA" in gl else "0x8086" if "Intel" in gl else
                "0x1002" if any(a in gl for a in ("AMD", "ATI", "Advanced Micro")) else "")
        if want:
            first = None
            for card in self._cards():
                dev = (card / "device").resolve()
                if _read(dev / "vendor") != want:
                    continue
                first = first or dev
                for c in card.parent.glob(card.name + "-*"):
                    if _read(c / "status") == "connected":
                        return dev
            if first:
                return first
        for card in self._cards():
            if _read(card / "device" / "boot_vga") == "1":
                return (card / "device").resolve()
        return None

    def _has_nvenc(self) -> bool:
        """Whether the patched Sunshine was built with CUDA (sunshine/build.sh records it)."""
        build = Path(self.cfg.sunshine).parent.parent / "share" / "framewall-build"
        return "cuda=ON" in _read(build).splitlines()

    def pick_encoder(self) -> EncoderChoice:
        cfg = self.cfg
        if cfg.adapter:
            dev = Path(f"/sys/class/drm/{Path(cfg.adapter).name}/device")
            dev = dev.resolve() if dev.exists() else None
            node = cfg.adapter
        else:
            dev = self.compositor_gpu()
            node = self._render_node(dev) if dev else None
        vendor = _read(dev / "vendor") if dev else ""
        enc = cfg.encoder
        if enc == "auto":
            enc = {"0x10de": "nvenc" if self._has_nvenc() else "vulkan",
                   "0x8086": "vaapi", "0x1002": "vaapi"}.get(vendor, "software")
        why = "" if cfg.encoder == "auto" else f" (set in {cfg.path or 'the config'})"
        if cfg.encoder == "auto" and vendor == "0x10de" and enc == "vulkan":
            why = " (this Sunshine has no NVENC: rebuild it with the CUDA toolkit installed)"
        vname = f" ({VENDORS.get(vendor, f'vendor {vendor}')})" if vendor else ""
        conf = []
        # NVENC finds its GPU through CUDA; the others take the render node.
        if enc in ("vaapi", "vulkan") and node:
            conf.append(f"adapter_name = {node}")
        if enc == "vaapi" and cfg.vaapi_quality != "auto":
            conf.append(f"vaapi_quality = {cfg.vaapi_quality}")
        env = {}
        if vendor:   # tells Sunshine which GPU KWin's frames come from (patch 0002)
            env["SUNSHINE_CAPTURE_GPU_VENDOR"] = vendor
        return EncoderChoice(enc, f"KWin draws on {node or 'an unknown GPU'}{vname}: encoder {enc}{why}", conf, env)

    def sunshine_conf(self, choice: EncoderChoice) -> list[str]:
        return ["capture = kwin", "output_name = workspace", f"encoder = {choice.encoder}", *choice.conf]

    # ---- screens --------------------------------------------------------------
    def _json(self) -> dict:
        out = _run("kscreen-doctor", "-j").stdout
        try:
            return json.loads(out)
        except ValueError:
            return {"outputs": []}

    def screens(self) -> list[Screen]:
        extra = os.environ.get("FRAMEWALL_EXTRA_PHYSICAL", "").split()  # test hook: treat outputs as physical
        out, priority = [], {}
        for o in self._json().get("outputs", []):
            # KWin leaves "enabled" out for virtual outputs: treat missing as true.
            if not (o.get("enabled", True) and o.get("connected", True)):
                continue
            size = next((m["size"] for m in o.get("modes", []) if m["id"] == o.get("currentModeId")), None)
            if not size:
                continue
            sw, sh = size["width"], size["height"]
            if o.get("rotation") in (2, 8):   # rotated left/right
                sw, sh = sh, sw
            scale = o.get("scale", 1) or 1
            name = o["name"]
            out.append(Screen(name, o["pos"]["x"], o["pos"]["y"], round(sw / scale), round(sh / scale), scale,
                              physical=not name.startswith("Virtual-") or name in extra,
                              ours=name.startswith("Virtual-wall"),
                              primary=False))
            priority[name] = o.get("priority") or 99
        phys = [s for s in out if s.physical]
        if phys:   # the primary screen: KWin's priority 1
            min(phys, key=lambda s: priority[s.name]).primary = True
        return out

    @staticmethod
    def _sandbox() -> list[str]:
        """krfb-virtualmonitor also serves each virtual monitor over VNC, on
        every network interface (it has no option to listen locally only),
        guarded by a password VNC cuts to 8 characters. framewall only needs
        the monitor, so krfb runs in its own empty network namespace: its VNC
        port exists there, but nothing (not even this PC) can reach it. KWin,
        PipeWire and D-Bus are reached through socket files, which a network
        namespace doesn't affect. Needs unprivileged user namespaces."""
        cmd = ["unshare", "--user", "--map-current-user", "--net"]
        if subprocess.run([*cmd, "true"], capture_output=True).returncode == 0:
            return cmd
        return []

    def warn_sandbox(self, preset: Preset) -> str | None:
        if self._sandbox():
            return None
        return ("can't isolate krfb's VNC servers (user namespaces are off): TCP ports "
                f"5911-{5910 + preset.count} show the virtual monitors; keep them closed in your firewall")

    @staticmethod
    def _wait_for(name: str) -> bool:
        for _ in range(75):
            outs = re.sub(r"\x1b\[[0-9;]*m", "", _run("kscreen-doctor", "-o").stdout)
            if re.search(rf"Output: \d+ {re.escape(name)} ", outs):
                return True
            time.sleep(0.2)
        return False

    def add_virtuals(self, preset: Preset) -> list[str]:
        sandbox = self._sandbox()
        names = []
        for i in range(1, preset.count + 1):
            name = f"Virtual-wall{i}"
            password = base64.b64encode(os.urandom(12)).decode()
            subprocess.run(["systemd-run", "--user", "--quiet", "--collect", f"--unit=framewall-vmon{i}", *sandbox,
                            "krfb-virtualmonitor", "--name", f"wall{i}",
                            "--resolution", f"{preset.width}x{preset.height}", "--scale", "1",
                            "--password", password, "--port", str(5910 + i)], check=True)
            if not self._wait_for(name):
                self.remove_virtuals()
                raise HostError(f"{name} never appeared (journalctl --user -u framewall-vmon{i})")
            if preset.hz != 60:
                # krfb makes 60 Hz outputs; other rates are a KWin custom mode.
                _run("kscreen-doctor", f"output.{name}.addCustomMode.{preset.width}.{preset.height}."
                                       f"{preset.hz * 1000}.full")
            names.append(name)
        return names

    def remove_virtuals(self) -> None:
        _run("systemctl", "--user", "stop", "framewall-vmon*.service")

    def apply_positions(self, positions, preset, virtual_names) -> None:
        # One call: KWin reshuffles screens moved one at a time, and Sunshine
        # maps the mouse using the positions at capture start.
        args = []
        for name, (x, y) in positions.items():
            args.append(f"output.{name}.position.{x},{y}")
            if preset and name in virtual_names and preset.hz != 60:
                args.append(f"output.{name}.mode.{preset.width}x{preset.height}@{preset.hz}")
        if args:
            _run("kscreen-doctor", *args)
        if preset:
            time.sleep(1)

    # ---- service ----------------------------------------------------------------
    def check(self) -> None:
        if not shutil.which("krfb-virtualmonitor"):
            raise HostError("krfb-virtualmonitor not found (install krfb)")
        if not shutil.which("kscreen-doctor"):
            raise HostError("kscreen-doctor not found (install kscreen)")

    def install_service(self) -> None:
        unit_dir = Path.home() / ".config" / "systemd" / "user"
        unit_dir.mkdir(parents=True, exist_ok=True)
        cmd = " ".join(self.self_command())
        (unit_dir / SERVICE).write_text(f"""[Unit]
Description=framewall: Sunshine monitor wall (virtual monitors on demand)
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Environment=FRAMEWALL_BACKEND={self.name}
ExecStart={cmd} serve
ExecStopPost={cmd} down
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
""")
        _run("systemctl", "--user", "daemon-reload")
        _run("systemctl", "--user", "enable", SERVICE)
        _run("systemctl", "--user", "restart", SERVICE)

    def uninstall_service(self) -> None:
        _run("systemctl", "--user", "disable", "--now", SERVICE)
        (Path.home() / ".config" / "systemd" / "user" / SERVICE).unlink(missing_ok=True)
        _run("systemctl", "--user", "daemon-reload")

    def service_status(self) -> str:
        units = _run("systemctl", "--user", "list-units", "--all", "--no-legend", "framewall*").stdout.rstrip()
        outs = re.sub(r"\x1b\[[0-9;]*m", "", _run("kscreen-doctor", "-o").stdout)
        geo = "\n".join(l for l in outs.splitlines() if re.match(r"^Output|.*Geometry", l))
        return "\n".join(p for p in (units, geo) if p)

    def serve(self, conf_path: str, env: dict[str, str]) -> None:
        os.environ.update(env)
        os.execv(str(self.cfg.sunshine), [str(self.cfg.sunshine), conf_path])
