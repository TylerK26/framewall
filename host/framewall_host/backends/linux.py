"""What every Linux backend shares: the GPU the compositor draws on (and so
the encoder), and the systemd user service that runs Sunshine.
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess
from pathlib import Path

from . import Backend, EncoderChoice

VENDORS = {"0x10de": "NVIDIA", "0x8086": "Intel", "0x1002": "AMD"}
SERVICE = "framewall.service"


def run(*args: str, check: bool = False, timeout: float | None = 30) -> subprocess.CompletedProcess:
    return subprocess.run(args, capture_output=True, text=True, check=check, timeout=timeout)


def read(path: Path) -> str:
    try:
        return path.read_text().strip()
    except OSError:
        return ""


def render_node(dev: Path) -> str | None:
    for n in sorted((dev / "drm").glob("renderD*")):
        return f"/dev/dri/{n.name}"
    return None


def cards():
    for n in sorted(Path("/sys/class/drm").glob("card[0-9]*")):
        if "-" not in n.name:   # not a connector
            yield n


def card_driver(card: Path) -> str:
    """The kernel driver of a DRM card (i915, amdgpu, nvidia, vkms, ...)."""
    drv = card / "device" / "driver"
    if drv.exists():
        return drv.resolve().name
    m = re.search(r"^DRIVER=(.*)$", read(card / "device" / "uevent"), re.M)
    return m.group(1) if m else ""


def dmabuf_main_device() -> Path | None:
    """The compositor's linux-dmabuf main device (wayland-info, from
    wayland-utils), as its sysfs device: the GPU it draws on."""
    if not shutil.which("wayland-info"):
        return None
    try:
        out = run("wayland-info", timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    m = re.search(r"main device: 0x([0-9A-Fa-f]+)", out)
    if not m:
        return None
    d = int(m.group(1), 16)
    maj = ((d >> 8) & 0xFFF) | ((d >> 32) & ~0xFFF)
    mnr = (d & 0xFF) | ((d >> 12) & ~0xFF)
    for n in Path("/sys/class/drm").iterdir():
        if read(n / "dev") == f"{maj}:{mnr}":
            return (n / "device").resolve()
    return None


def boot_gpu() -> Path | None:
    for card in cards():
        if read(card / "device" / "boot_vga") == "1":
            return (card / "device").resolve()
    return None


class LinuxBackend(Backend):
    """Sunshine must encode on the GPU the compositor draws on: the
    compositor hands it the screen as GPU buffers that only that GPU can
    read. On a hybrid laptop that GPU changes with the MUX mode (integrated,
    hybrid: Intel; discrete: NVIDIA), so `serve` works it out every time the
    service starts."""

    capture = "?"          # Sunshine's `capture` for this desktop

    def compositor_gpu(self) -> Path | None:
        return dmabuf_main_device() or boot_gpu()

    def _has_nvenc(self) -> bool:
        """Whether the patched Sunshine was built with CUDA (sunshine/build.sh records it)."""
        build = Path(self.cfg.sunshine).parent.parent / "share" / "framewall-build"
        return "cuda=ON" in read(build).splitlines()

    def pick_encoder(self) -> EncoderChoice:
        cfg = self.cfg
        if cfg.adapter:
            dev = Path(f"/sys/class/drm/{Path(cfg.adapter).name}/device")
            dev = dev.resolve() if dev.exists() else None
            node = cfg.adapter
        else:
            dev = self.compositor_gpu()
            node = render_node(dev) if dev else None
        vendor = read(dev / "vendor") if dev else ""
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
        if vendor:   # tells Sunshine which GPU the compositor's frames come from (patch 0002)
            env["SUNSHINE_CAPTURE_GPU_VENDOR"] = vendor
        return EncoderChoice(enc, f"{self.compositor_label} draws on {node or 'an unknown GPU'}{vname}: "
                                  f"encoder {enc}{why}", conf, env)

    compositor_label = "The compositor"

    def sunshine_conf(self, choice: EncoderChoice) -> list[str]:
        return [f"capture = {self.capture}", "output_name = workspace", f"encoder = {choice.encoder}", *choice.conf]

    # ---- service ----------------------------------------------------------------
    def install_service(self) -> None:
        unit_dir = Path.home() / ".config" / "systemd" / "user"
        unit_dir.mkdir(parents=True, exist_ok=True)
        cmd = " ".join(self.self_command())
        # The desktop is detected each time the service starts (it starts at
        # every login), so one install covers every desktop you log into.
        # FRAMEWALL_BACKEND set when installing pins one instead.
        pin = os.environ.get("FRAMEWALL_BACKEND")
        backend = f"FRAMEWALL_BACKEND={pin}" if pin else f"FRAMEWALL_DEFAULT_BACKEND={self.name}"
        (unit_dir / SERVICE).write_text(f"""[Unit]
Description=framewall: Sunshine monitor wall (virtual monitors on demand)
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Environment={backend}
ExecStart={cmd} serve
ExecStopPost={cmd} down
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
""")
        run("systemctl", "--user", "daemon-reload")
        run("systemctl", "--user", "enable", SERVICE)
        run("systemctl", "--user", "restart", SERVICE)

    def uninstall_service(self) -> None:
        run("systemctl", "--user", "disable", "--now", SERVICE)
        (Path.home() / ".config" / "systemd" / "user" / SERVICE).unlink(missing_ok=True)
        run("systemctl", "--user", "daemon-reload")

    def service_units(self) -> str:
        return run("systemctl", "--user", "list-units", "--all", "--no-legend", "framewall*").stdout.rstrip()

    def serve(self, conf_path: str, env: dict[str, str]) -> None:
        os.environ.update(env)
        os.execv(str(self.cfg.sunshine), [str(self.cfg.sunshine), conf_path])
