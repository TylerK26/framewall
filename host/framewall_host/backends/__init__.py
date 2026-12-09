"""Desktop backends: what differs between KDE Plasma (kwin), the wlroots-style
compositors (wlr: niri, Sway, Hyprland, ...), GNOME, and Windows.

A backend creates and removes the virtual monitors, reads and moves the
screens, picks the GPU and encoder, writes its part of sunshine.conf and
runs Sunshine as a login service. Everything else (presets, the wall layout,
apps.json, the commands) is shared, in cli.py and plan.py.
"""
from __future__ import annotations

import os
import sys
from dataclasses import dataclass, field

from ..config import Config, Preset
from ..plan import Plan, Screen


class HostError(Exception):
    """A problem to report to the user (no traceback)."""


@dataclass
class EncoderChoice:
    encoder: str                       # Sunshine's `encoder`
    describe: str                      # one line for `status` / the log
    conf: list[str] = field(default_factory=list)   # extra sunshine.conf lines
    env: dict[str, str] = field(default_factory=dict)  # extra environment for Sunshine


class Backend:
    name = "?"

    def __init__(self, cfg: Config):
        self.cfg = cfg

    # ---- setup ---------------------------------------------------------------
    def check(self) -> None:
        """Raise HostError if something framewall needs is missing."""

    def self_command(self) -> list[str]:
        """How Sunshine and the service run this program."""
        return [os.path.realpath(sys.argv[0])]

    def pick_encoder(self) -> EncoderChoice:
        raise NotImplementedError

    def sunshine_conf(self, choice: EncoderChoice) -> list[str]:
        """This desktop's sunshine.conf lines (capture method, output, ...)."""
        raise NotImplementedError

    def sunshine_env(self, choice: EncoderChoice) -> dict[str, str]:
        return dict(choice.env)

    # ---- screens -------------------------------------------------------------
    def screens(self) -> list[Screen]:
        """Every enabled screen, physical and virtual, with its position."""
        raise NotImplementedError

    def add_virtuals(self, preset: Preset) -> list[str]:
        """Create preset.count virtual monitors; return their screen names."""
        raise NotImplementedError

    def remove_virtuals(self) -> None:
        raise NotImplementedError

    def place(self, plan: Plan, preset: Preset, virtual_names: list[str]) -> Plan:
        """Desktop-specific changes to a plan before it's applied (e.g. keep
        the primary screen at 0,0)."""
        return plan

    def apply_positions(self, positions: dict[str, tuple[int, int]], preset: Preset | None,
                        virtual_names: list[str]) -> None:
        """Move the screens, all in one go. With a preset: also give the
        virtual monitors its refresh rate."""
        raise NotImplementedError

    # ---- service -------------------------------------------------------------
    def install_service(self) -> None:
        raise NotImplementedError

    def uninstall_service(self) -> None:
        raise NotImplementedError

    def service_status(self) -> str:
        return ""

    def serve(self, conf_path: str, env: dict[str, str]) -> None:
        """Run Sunshine (doesn't return while it runs)."""
        raise NotImplementedError

    def warn_sandbox(self, preset: Preset) -> str | None:
        return None


def detect(cfg: Config) -> Backend:
    """The backend for this desktop. FRAMEWALL_BACKEND overrides it; the
    login service sets FRAMEWALL_DEFAULT_BACKEND (the desktop `framewall
    install` ran on) for when the session's variables don't say."""
    want = os.environ.get("FRAMEWALL_BACKEND", "")
    if not want:
        if sys.platform == "win32":
            want = "windows"
        else:
            # XDG_CURRENT_DESKTOP first: the service's environment can keep an
            # earlier session's XDG_SESSION_DESKTOP (e.g. KDE in a niri login).
            desk = (os.environ.get("XDG_CURRENT_DESKTOP") or os.environ.get("XDG_SESSION_DESKTOP") or "").lower()
            if "kde" in desk or "plasma" in desk:
                want = "kwin"
            elif "gnome" in desk:
                want = "gnome"
            elif (os.environ.get("NIRI_SOCKET") or os.environ.get("SWAYSOCK")
                  or os.environ.get("HYPRLAND_INSTANCE_SIGNATURE")
                  or any(d in desk for d in ("niri", "sway", "hyprland", "labwc", "wayfire", "river", "cosmic"))):
                want = "wlr"
            else:   # e.g. a systemd service without the session's variables
                want = os.environ.get("FRAMEWALL_DEFAULT_BACKEND") or "kwin"
    if want == "kwin":
        from .kwin import KWinBackend
        return KWinBackend(cfg)
    if want == "wlr":
        from .wlr import WlrBackend
        return WlrBackend(cfg)
    if want == "gnome":
        from .gnome import GnomeBackend
        return GnomeBackend(cfg)
    if want == "windows":
        from .windows import WindowsBackend
        return WindowsBackend(cfg)
    raise HostError(f"the {want} desktop isn't supported yet (KDE Plasma, GNOME, niri, Sway, Hyprland "
                    "and other wlroots-style compositors, and Windows are)")
