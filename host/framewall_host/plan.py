"""Where every screen of a wall goes. Platform neutral: backends describe
their screens as Screen objects and apply the positions.

The wall is side by side: the physical screens in it keep their arrangement
(as one block), and the virtual monitors are split left and right of that
block, vertically centred. Screens left out stay put, and the wall is placed
to their right.
"""
from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class Screen:
    name: str                 # what the backend calls it (KWin output name, \\.\DISPLAYn, ...)
    x: int
    y: int
    width: int                # logical size (mode size / scale, rotated)
    height: int
    scale: float = 1.0
    physical: bool = True
    primary: bool = False
    label: str = ""           # a friendlier name to show, if any
    ours: bool = False        # one of framewall's own virtual monitors

    @property
    def right(self) -> int:
        return self.x + self.width

    @property
    def bottom(self) -> int:
        return self.y + self.height


@dataclass
class Plan:
    wall: tuple[int, int]                       # wall size (= stream size)
    block: tuple[int, int]                      # size of the physical screens' block
    region: tuple[int, int, int, int]           # rectangle Sunshine captures: x y w h
    positions: dict[str, tuple[int, int]]       # every screen of the wall -> its new top-left
    saved: dict[str, tuple[int, int]]           # original position of every physical screen
    warnings: list[str] = field(default_factory=list)
    wall_names: list[str] = field(default_factory=list)  # wall screens, left to right


def select_physical(screens: list[Screen], spec: str) -> tuple[list[Screen], list[str]]:
    """The physical screens PHYSICAL selects: all | primary | none | "NAME ..."."""
    warnings = []
    phys = [s for s in screens if s.physical]
    words = spec.split()
    if words in ([], ["all"]):
        return phys, warnings
    if words in (["primary"], ["auto"]):
        prim = [s for s in phys if s.primary] or phys[:1]
        return prim[:1], warnings
    if words == ["none"]:
        return [], warnings
    names = {s.name for s in screens}
    for w in words:
        if w not in names:
            warnings.append(f"screen {w} not found (screens: {' '.join(sorted(names))})")
    return [s for s in screens if s.name in words], warnings


def plan(screens: list[Screen], virtual_names: list[str], width: int, height: int,
         physical: str = "all") -> Plan:
    """Plan a wall of len(virtual_names) WIDTHxHEIGHT virtual monitors around
    the physical screens PHYSICAL selects. `screens` is the arrangement before
    the virtual monitors were added (framewall's own ones in it are ignored;
    other virtual screens count as screens left out of the wall)."""
    screens = [s for s in screens if not s.ours and s.name not in virtual_names]
    inc, warnings = select_physical(screens, physical)
    inc_names = {s.name for s in inc}
    excluded = [s for s in screens if s.name not in inc_names]

    for s in inc:
        if abs(s.scale - 1) > 1e-3:
            warnings.append(f"{s.label or s.name} uses {round(s.scale * 100)}% scaling; the wall assumes 100%")
    if inc:
        bx0, by0 = min(s.x for s in inc), min(s.y for s in inc)
        bw, bh = max(s.right for s in inc) - bx0, max(s.bottom for s in inc) - by0
    else:
        bx0 = by0 = bw = bh = 0

    n = len(virtual_names)
    left = n // 2
    H = max(height if n else 0, bh)
    rel: dict[str, tuple[int, int]] = {}
    x = 0
    for v in virtual_names[:left]:
        rel[v] = (x, (H - height) // 2)
        x += width
    bpos = (x, (H - bh) // 2)
    x += bw
    for v in virtual_names[left:]:
        rel[v] = (x, (H - height) // 2)
        x += width
    W = x

    ox = max((s.right for s in excluded), default=0)
    oy = 0
    positions: dict[str, tuple[int, int]] = {}
    saved: dict[str, tuple[int, int]] = {}
    for s in inc:
        positions[s.name] = (ox + bpos[0] + s.x - bx0, oy + bpos[1] + s.y - by0)
        saved[s.name] = (s.x, s.y)
    for s in excluded:     # the compositor may nudge these too; put them back as well
        saved[s.name] = (s.x, s.y)
    for v in virtual_names:
        positions[v] = (ox + rel[v][0], oy + rel[v][1])
    order = virtual_names[:left] + sorted(inc_names, key=lambda nm: positions[nm]) + virtual_names[left:]
    return Plan((W, H), (bw, bh), (ox, oy, W, H), positions, saved, warnings, order)


def shifted(p: Plan, dx: int, dy: int) -> Plan:
    """The same plan moved by (dx, dy): for desktops that pin a screen at a
    position (Windows keeps the primary screen at 0,0)."""
    pos = {k: (x + dx, y + dy) for k, (x, y) in p.positions.items()}
    rx, ry, rw, rh = p.region
    return Plan(p.wall, p.block, (rx + dx, ry + dy, rw, rh), pos, p.saved, p.warnings, p.wall_names)


def bbox(screens: list[Screen]) -> tuple[int, int, int, int] | None:
    if not screens:
        return None
    x0, y0 = min(s.x for s in screens), min(s.y for s in screens)
    return x0, y0, max(s.right for s in screens) - x0, max(s.bottom for s in screens) - y0


def app_name(preset, block: tuple[int, int], wall: tuple[int, int]) -> str:
    """The Sunshine app name for a preset. framewall-vr reads the stream size
    and refresh rate from it ("... @RATE ... (WxH)"), and from "+BWxBH" (the
    physical-screen block) works out where every monitor sits in the stream,
    with the same layout rules as plan(). "row" names the side-by-side layout."""
    return (f"Wall {preset.count}x{preset.width}x{preset.height}@{preset.hz} row "
            f"+{block[0]}x{block[1]} ({wall[0]}x{wall[1]})")
