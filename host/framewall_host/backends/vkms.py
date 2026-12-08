"""Virtual monitors from the kernel's vkms driver, for compositors that
can't make their own (niri today). A vkms connector looks like a monitor
plugged into a display-only device: every compositor drives it like a real
screen, renders it on its own GPU, and can capture it.

Making them needs root, so a small system helper does it
(host/vkms-helper, socket-activated: it runs only when asked, and can only
plug and unplug framewall's vkms connectors). It creates one vkms device
once and then only plugs and unplugs its connectors: removing a display
device while the compositor uses it can crash the compositor (niri 26.04
does), so the device stays until the next reboot.
"""
from __future__ import annotations

import re
import socket
from pathlib import Path

from . import HostError

SOCKET = "/run/framewall-vkms.sock"
INSTANCE = "framewall"          # /sys/kernel/config/vkms/<INSTANCE>
MAX_CONNECTORS = 8              # created up front; `plug N` connects the first N
DRM = Path("/sys/class/drm")


def request(cmd: str, timeout: float = 15) -> str:
    """Send one command to the helper; return its reply (without "ok")."""
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(SOCKET)
            s.sendall(cmd.encode() + b"\n")
            reply = b""
            while not reply.endswith(b"\n"):
                chunk = s.recv(4096)
                if not chunk:
                    break
                reply += chunk
    except FileNotFoundError:
        raise HostError("framewall's virtual monitor helper isn't installed "
                        "(run host/install.sh again and say yes to the vkms helper)")
    except PermissionError:
        raise HostError(f"no permission for {SOCKET}: the vkms helper was installed for another user "
                        "(reinstall it for this user: sudo host/vkms-helper/install.sh $USER)")
    except OSError as e:
        raise HostError(f"the vkms helper didn't answer ({e}); see journalctl -u 'framewall-vkms@*'")
    text = reply.decode(errors="replace").strip()
    if text == "ok" or text.startswith("ok "):
        return text[3:]
    raise HostError(f"vkms helper: {text or 'no answer'}")


def available() -> bool:
    return Path(SOCKET).exists()


def plug(count: int) -> None:
    if not 1 <= count <= MAX_CONNECTORS:
        raise HostError(f"vkms: 1 to {MAX_CONNECTORS} virtual monitors, not {count}")
    request(f"plug {count}")


def unplug() -> None:
    request("unplug")


def _card() -> Path | None:
    """framewall's vkms card: vkms names its device after the configfs
    instance (/sys/devices/faux/framewall)."""
    for card in sorted(DRM.glob("card[0-9]*")):
        if "-" in card.name:
            continue
        dev = (card / "device").resolve()
        if dev.name == INSTANCE and dev.parent.name == "faux":
            return card
    return None


def connectors(connected_only: bool = False) -> list[str]:
    """framewall's vkms connector names, as compositors name the outputs
    (Virtual-1, Virtual-2, ... in plug order)."""
    card = _card()
    if not card:
        return []
    names = []
    for c in card.parent.glob(card.name + "-*"):
        name = c.name[len(card.name) + 1:]
        if connected_only and (c / "status").read_text().strip() != "connected":
            continue
        names.append(name)
    return sorted(names, key=lambda n: [int(x) if x.isdigit() else x for x in re.split(r"(\d+)", n)])
