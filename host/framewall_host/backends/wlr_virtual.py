"""Where the wlr backend's virtual monitors come from.

- Sway and Hyprland make virtual outputs themselves (`swaymsg create_output`,
  `hyprctl output create headless`): no root helper needed.
- Everywhere else (niri, labwc, Wayfire, ...): vkms, through framewall's
  helper (vkms.py).

FRAMEWALL_VIRTUAL=vkms uses vkms on Sway and Hyprland too.
"""
from __future__ import annotations

import json
import os
import re
import subprocess
from pathlib import Path

from . import HostError, vkms


def natural(name: str) -> list:
    return [int(x) if x.isdigit() else x for x in re.split(r"(\d+)", name)]


def runtime_dir() -> Path:
    return Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}")


def _alive(pid: str) -> bool:
    return pid.isdigit() and Path(f"/proc/{pid}").exists()


def sway_socket() -> str | None:
    """Sway's IPC socket: $SWAYSOCK, else the one in the runtime dir of a
    running Sway (a systemd service may not have the variable)."""
    sock = os.environ.get("SWAYSOCK")
    if sock and Path(sock).exists():
        return sock
    for p in sorted(runtime_dir().glob(f"sway-ipc.{os.getuid()}.*.sock")):
        if _alive(p.name.split(".")[2]):
            return str(p)
    return None


def hyprland_signature() -> str | None:
    """Hyprland's instance: $HYPRLAND_INSTANCE_SIGNATURE, else the running
    instance in $XDG_RUNTIME_DIR/hypr."""
    sig = os.environ.get("HYPRLAND_INSTANCE_SIGNATURE")
    if sig:
        return sig
    for d in sorted((runtime_dir() / "hypr").glob("*"), key=lambda p: p.stat().st_mtime, reverse=True):
        try:
            pid = (d / "hyprland.lock").read_text().split()[0]
        except (OSError, IndexError):
            continue
        if _alive(pid) and (d / ".socket.sock").exists():
            return d.name
    return None


def _run(args: list[str], env: dict[str, str]) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(args, capture_output=True, text=True, timeout=15, env={**os.environ, **env})
    except FileNotFoundError:
        raise HostError(f"{args[0]} not found")


class VkmsVirtuals:
    label = "vkms"

    def ours(self) -> set[str]:
        return set(vkms.connectors())

    def add(self, count: int) -> None:
        vkms.plug(count)

    def expected(self, count: int) -> list[str]:
        return vkms.connectors(connected_only=True)[:count]

    def remove(self) -> None:
        if vkms.available():
            try:
                vkms.unplug()
            except HostError:
                pass

    def check(self) -> None:
        if not vkms.available():
            raise HostError("framewall's virtual monitor helper isn't installed: run host/install.sh "
                            "and say yes to the vkms helper")

    def modes(self) -> dict[str, tuple[int, int]]:
        """Sizes of virtual outputs that wlr-output-management shows without a mode."""
        return {}

    def status(self) -> str:
        if not vkms.available():
            return "vkms helper: not installed"
        try:
            return f"vkms helper: {vkms.request('status') or 'ok'}"
        except HostError as e:
            return str(e)


class SwayVirtuals:
    """Sway's headless outputs (HEADLESS-1, -2, ...: Sway picks the numbers,
    so the ones framewall made are kept in a file until `down`)."""
    label = "Sway headless outputs"

    def __init__(self, sock: str):
        self.env = {"SWAYSOCK": sock}
        self.state = runtime_dir() / "framewall-sway-outputs"

    def _msg(self, *args: str) -> subprocess.CompletedProcess:
        return _run(["swaymsg", *args], self.env)

    def _outputs(self) -> set[str]:
        r = self._msg("-t", "get_outputs", "-r")
        if r.returncode != 0:
            raise HostError(f"swaymsg failed: {r.stderr.strip() or r.stdout.strip()}")
        return {o["name"] for o in json.loads(r.stdout)}

    def ours(self) -> set[str]:
        try:
            return set(self.state.read_text().split())
        except OSError:
            return set()

    def add(self, count: int) -> None:
        before = self._outputs()
        made: list[str] = []
        try:
            for _ in range(count):
                r = self._msg("create_output")
                if r.returncode != 0:
                    raise HostError(f"Sway couldn't create a virtual output: {r.stdout.strip() or r.stderr.strip()}")
                new = sorted(self._outputs() - before - set(made), key=natural)
                made += new
        finally:
            if made:
                self.state.write_text("\n".join(made) + "\n")

    def expected(self, count: int) -> list[str]:
        return sorted(self.ours(), key=natural)[:count]

    def remove(self) -> None:
        for name in self.ours():
            self._msg("output", name, "unplug")
        self.state.unlink(missing_ok=True)

    def check(self) -> None:
        self._outputs()

    def modes(self) -> dict[str, tuple[int, int]]:
        """Sizes of virtual outputs that wlr-output-management shows without a mode."""
        return {}

    def status(self) -> str:
        return f"virtual monitors: {self.label}"


class HyprlandVirtuals:
    """Hyprland's headless outputs, named FRAMEWALL-1, -2, ..."""
    label = "Hyprland headless outputs"
    prefix = "FRAMEWALL-"

    def __init__(self, signature: str):
        self.env = {"HYPRLAND_INSTANCE_SIGNATURE": signature}

    def _ctl(self, *args: str) -> subprocess.CompletedProcess:
        return _run(["hyprctl", *args], self.env)

    def _outputs(self) -> list[dict]:
        r = self._ctl("-j", "monitors", "all")
        if r.returncode != 0:
            raise HostError(f"hyprctl failed: {r.stderr.strip() or r.stdout.strip()}")
        return json.loads(r.stdout)

    def ours(self) -> set[str]:
        try:
            return {m["name"] for m in self._outputs() if m["name"].startswith(self.prefix)}
        except HostError:
            return set()

    def add(self, count: int) -> None:
        for i in range(1, count + 1):
            r = self._ctl("output", "create", "headless", f"{self.prefix}{i}")
            if r.returncode != 0 or "ok" not in r.stdout:
                raise HostError(f"Hyprland couldn't create a virtual output: {r.stdout.strip() or r.stderr.strip()}")

    def expected(self, count: int) -> list[str]:
        return [f"{self.prefix}{i}" for i in range(1, count + 1)]

    def modes(self) -> dict[str, tuple[int, int]]:
        # Hyprland lists its headless outputs over wlr-output-management
        # with no modes at all.
        try:
            return {m["name"]: (m["width"], m["height"]) for m in self._outputs()
                    if m["name"].startswith(self.prefix)}
        except (HostError, ValueError, KeyError):
            return {}

    def set_mode(self, name: str, width: int, height: int, hz: int, x: int, y: int) -> None:
        # Hyprland's monitor rules, rather than wlr-output-management, for a
        # mode it has never seen: `keyword monitor` with a hyprlang config,
        # hl.monitor{} with a Lua one (Hyprland 0.57+, where `keyword` is an
        # "unknown request").
        r = self._ctl("keyword", "monitor", f"{name},{width}x{height}@{hz},{x}x{y},1")
        if r.returncode == 0 and r.stdout.strip() == "ok":
            return
        lua = (f'hl.monitor({{output = "{name}", mode = "{width}x{height}@{hz}", '
               f'position = "{x}x{y}", scale = 1}})')
        r2 = self._ctl("eval", lua)
        if r2.returncode == 0 and r2.stdout.strip() == "ok":
            return
        raise HostError(f"Hyprland couldn't set {name} to {width}x{height}@{hz}: "
                        f"{r.stdout.strip() or r.stderr.strip()}; {r2.stdout.strip() or r2.stderr.strip()}")

    def remove(self) -> None:
        for name in self.ours():
            self._ctl("output", "remove", name)

    def check(self) -> None:
        self._outputs()

    def status(self) -> str:
        return f"virtual monitors: {self.label}"


def pick():
    """The virtual monitor source for the running compositor."""
    if os.environ.get("FRAMEWALL_VIRTUAL", "").lower() != "vkms" and not os.environ.get("NIRI_SOCKET"):
        if sig := hyprland_signature():
            return HyprlandVirtuals(sig)
        if sock := sway_socket():
            return SwayVirtuals(sock)
    return VkmsVirtuals()
