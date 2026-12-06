"""framewall's host settings: config.toml, its defaults and where things live.

Linux:   ~/.config/framewall/config.toml   (state in ~/.config/framewall/sunshine)
Windows: %APPDATA%\\framewall\\config.toml (state in %APPDATA%\\framewall\\sunshine)

Older Linux installs have a bash `config` instead; it's read (through bash)
when there's no config.toml, and `framewall install` converts it.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

WINDOWS = sys.platform == "win32"
DEFAULT_PORT = 48389


def config_dir() -> Path:
    if WINDOWS:
        return Path(os.environ.get("APPDATA") or Path.home() / "AppData" / "Roaming") / "framewall"
    return Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "framewall"


def install_dir() -> Path:
    """Windows: where install.ps1 put framewall (the folder holding host/)."""
    return Path(__file__).resolve().parent.parent.parent


def default_sunshine() -> Path:
    if WINDOWS:
        return install_dir() / "sunshine" / "sunshine.exe"
    return Path.home() / ".local" / "opt" / "sunshine-wall" / "bin" / "sunshine"


@dataclass
class Preset:
    count: int
    width: int
    height: int
    hz: int

    def __str__(self) -> str:
        return f"{self.count} {self.width}x{self.height} {self.hz}"


def parse_preset(text: str) -> Preset:
    """"COUNT WIDTHxHEIGHT REFRESH" -> Preset."""
    parts = text.split()
    if len(parts) == 4 and parts[3] == "row":   # older configs named the (only) layout
        parts = parts[:3]
    if len(parts) == 4:
        raise ValueError(f"preset '{text}': the '{parts[3]}' layout is gone (walls are side by side now); "
                         "drop it from the preset")
    m = re.fullmatch(r"(\d+) (\d+)x(\d+) (\d+)", " ".join(parts))
    if not m:
        raise ValueError(f"bad preset '{text}' (expected: COUNT WIDTHxHEIGHT REFRESH)")
    return Preset(*(int(g) for g in m.groups()))


@dataclass
class Config:
    name: str = field(default_factory=lambda: f"{socket.gethostname().split('.')[0]} wall")
    port: int = DEFAULT_PORT
    sunshine: Path = field(default_factory=default_sunshine)
    encoder: str = "auto"            # auto | vaapi | nvenc | vulkan | software (Linux);
                                     # auto | nvenc | amdvce | quicksync | software (Windows)
    adapter: str = ""                # Linux: render node; Windows: GPU name (as in Device Manager)
    vaapi_quality: str = "speed"     # Linux, vaapi: speed | balanced | quality | auto
    fec_percent: int | None = None
    physical: str = "all"            # all | primary | "NAME NAME..." | none
    presets: list[Preset] = field(default_factory=lambda: [parse_preset("2 1920x1080 144"),
                                                           parse_preset("2 1920x1080 108")])
    sunshine_dir: Path = field(default_factory=lambda: config_dir() / "sunshine")
    extra_sunshine_config: str = ""
    path: Path | None = None         # the file it was read from

    def firewall_ports(self, proto: str) -> list[int]:
        """Ports the headset needs: Sunshine's HTTPS, HTTP and RTSP and the
        panel editor (PORT + 5) over TCP; video, control, audio, microphone and
        foveation (PORT + 6) over UDP. The web UI (PORT + 1) is for this PC only."""
        p = self.port
        if proto == "tcp":
            return [p - 5, p, p + 5, p + 21]
        return [p + 6, p + 9, p + 10, p + 11, p + 13]


KEYS = {  # TOML key -> (Config attribute, legacy bash variable)
    "name": ("name", "NAME"),
    "port": ("port", "PORT"),
    "sunshine": ("sunshine", "SUNSHINE"),
    "encoder": ("encoder", "ENCODER"),
    "adapter": ("adapter", "ADAPTER"),
    "vaapi_quality": ("vaapi_quality", "VAAPI_QUALITY"),
    "fec_percent": ("fec_percent", "FEC_PERCENT"),
    "physical": ("physical", "PHYSICAL"),
    "presets": ("presets", "PRESETS"),
    "sunshine_dir": ("sunshine_dir", "SUNSHINE_DIR"),
    "extra_sunshine_config": ("extra_sunshine_config", "EXTRA_SUNSHINE_CONFIG"),
}


def _apply(cfg: Config, values: dict, source: str) -> Config:
    for key, value in values.items():
        if key not in KEYS:
            raise ValueError(f"{source}: unknown setting '{key}'")
        attr = KEYS[key][0]
        if attr == "presets":
            if isinstance(value, str):
                value = [value]
            value = [parse_preset(str(p)) for p in value]
        elif attr == "physical" and isinstance(value, list):
            value = " ".join(value)
        elif attr in ("sunshine", "sunshine_dir"):
            value = Path(os.path.expandvars(os.path.expanduser(str(value))))
        elif attr == "port":
            value = int(value)
        elif attr == "fec_percent":
            value = int(value) if str(value).strip() else None
        else:
            value = str(value)
        setattr(cfg, attr, value)
    return cfg


def _read_legacy(path: Path) -> dict:
    """The old bash config, sourced by bash (it may run commands such as
    $(hostname -s)); returns the TOML-style keys it set."""
    names = [v for _, v in KEYS.values()]
    script = (
        'set -e; . "$1" >/dev/null\n'
        'for v in ' + " ".join(n for n in names if n != "PRESETS") + '; do\n'
        '  [[ -v $v ]] && printf "%s\\0%s\\0" "$v" "${!v}"\n'
        'done\n'
        '[[ -v PRESETS ]] && for p in "${PRESETS[@]}"; do printf "PRESETS\\0%s\\0" "$p"; done\n'
        'true\n'
    )
    out = subprocess.run(["bash", "-c", script, "framewall-config", str(path)],
                         check=True, capture_output=True).stdout.decode()
    fields = out.split("\0")[:-1]
    back = {v: k for k, (_, v) in KEYS.items()}
    values: dict = {}
    for var, val in zip(fields[::2], fields[1::2]):
        key = back[var]
        if key == "presets":
            values.setdefault("presets", []).append(val)
        else:
            values[key] = val
    return values


def load(path: Path | None = None) -> Config:
    """Read config.toml (or the old bash config). Missing file: the defaults."""
    cfg = Config()
    toml = path or config_dir() / "config.toml"
    legacy = config_dir() / "config"
    if toml.exists():
        with open(toml, "rb") as f:
            _apply(cfg, tomllib.load(f), str(toml))
        cfg.path = toml
    elif path is None and not WINDOWS and legacy.exists() and shutil.which("bash"):
        _apply(cfg, _read_legacy(legacy), str(legacy))
        cfg.path = legacy
    return cfg


def _toml_value(v) -> str:
    if isinstance(v, list):
        return "[\n" + "".join(f"    {_toml_value(x)},\n" for x in v) + "]"
    if isinstance(v, int):
        return str(v)
    return json.dumps(str(v))   # a JSON string is a valid TOML basic string


def to_toml(cfg: Config, header: str = "") -> str:
    """cfg as config.toml text (only settings that differ from the defaults,
    plus the presets)."""
    base = Config()
    lines = [header] if header else []
    for key, (attr, _) in KEYS.items():
        v, d = getattr(cfg, attr), getattr(base, attr)
        if attr == "presets":
            v = [str(p) for p in v]
        elif v == d:
            continue
        if v is None:
            continue
        if isinstance(v, Path):
            v = str(v)
        lines.append(f"{key} = {_toml_value(v)}")
    return "\n".join(lines) + "\n"


def migrate_legacy() -> Path | None:
    """Write config.toml from the old bash config, if there's only the latter.
    The old file is kept (renamed config.bash-old). Returns the new path."""
    toml, legacy = config_dir() / "config.toml", config_dir() / "config"
    if WINDOWS or toml.exists() or not legacy.exists():
        return None
    cfg = Config()
    _apply(cfg, _read_legacy(legacy), str(legacy))
    toml.write_text(to_toml(cfg, f"# framewall host config, converted from {legacy.name} "
                                 "(see config.example.toml for every setting)."))
    legacy.rename(legacy.with_name("config.bash-old"))
    return toml
