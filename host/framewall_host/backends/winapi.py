"""The Windows APIs framewall's host needs, through ctypes (no extra modules):
display devices and their layout (user32), the GPU adapters (DXGI), active
display paths (QueryDisplayConfig) and the SudoVDA virtual display driver
(SetupAPI + DeviceIoControl).
"""
from __future__ import annotations

import ctypes
import uuid
from ctypes import POINTER, Structure, byref, c_int32, c_uint8, c_uint16, c_uint32, c_uint64, c_void_p, c_wchar, sizeof
from dataclasses import dataclass

WCHAR = c_wchar
DWORD = c_uint32
BOOL = c_int32
HANDLE = c_void_p

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
setupapi = ctypes.WinDLL("setupapi", use_last_error=True)


class WinError(OSError):
    pass


def _err(what: str, code: int | None = None) -> WinError:
    code = ctypes.get_last_error() if code is None else code
    return WinError(f"{what} failed: {ctypes.FormatError(code).strip()} ({code})")


def set_dpi_aware() -> None:
    """Per-monitor DPI aware: positions and sizes in physical pixels, as
    Sunshine sees them."""
    try:
        user32.SetProcessDpiAwarenessContext(c_void_p(-4))  # PER_MONITOR_AWARE_V2
    except (AttributeError, OSError):
        pass


# ---- display devices and modes (user32) ---------------------------------------

DISPLAY_DEVICE_ATTACHED_TO_DESKTOP = 0x1
DISPLAY_DEVICE_PRIMARY_DEVICE = 0x4
ENUM_CURRENT_SETTINGS = 0xFFFFFFFF
DM_POSITION = 0x20
DM_PELSWIDTH = 0x80000
DM_PELSHEIGHT = 0x100000
DM_DISPLAYFREQUENCY = 0x400000
CDS_UPDATEREGISTRY = 0x1
CDS_NORESET = 0x10000000
DISP_CHANGE = {0: "ok", 1: "restart needed", -1: "failed", -2: "bad mode", -3: "not updated", -4: "bad flags",
               -5: "bad parameter", -6: "bad dual view"}


class DISPLAY_DEVICEW(Structure):
    _fields_ = [("cb", DWORD), ("DeviceName", WCHAR * 32), ("DeviceString", WCHAR * 128),
                ("StateFlags", DWORD), ("DeviceID", WCHAR * 128), ("DeviceKey", WCHAR * 128)]


class POINTL(Structure):
    _fields_ = [("x", c_int32), ("y", c_int32)]


class DEVMODEW(Structure):
    # The display variant of the union after dmFields (same size as the printer one).
    _fields_ = [("dmDeviceName", WCHAR * 32), ("dmSpecVersion", c_uint16), ("dmDriverVersion", c_uint16),
                ("dmSize", c_uint16), ("dmDriverExtra", c_uint16), ("dmFields", DWORD),
                ("dmPosition", POINTL), ("dmDisplayOrientation", DWORD), ("dmDisplayFixedOutput", DWORD),
                ("dmColor", ctypes.c_int16), ("dmDuplex", ctypes.c_int16), ("dmYResolution", ctypes.c_int16),
                ("dmTTOption", ctypes.c_int16), ("dmCollate", ctypes.c_int16), ("dmFormName", WCHAR * 32),
                ("dmLogPixels", c_uint16), ("dmBitsPerPel", DWORD), ("dmPelsWidth", DWORD), ("dmPelsHeight", DWORD),
                ("dmDisplayFlags", DWORD), ("dmDisplayFrequency", DWORD), ("dmICMMethod", DWORD),
                ("dmICMIntent", DWORD), ("dmMediaType", DWORD), ("dmDitherType", DWORD), ("dmReserved1", DWORD),
                ("dmReserved2", DWORD), ("dmPanningWidth", DWORD), ("dmPanningHeight", DWORD)]


user32.EnumDisplayDevicesW.argtypes = [ctypes.c_wchar_p, DWORD, POINTER(DISPLAY_DEVICEW), DWORD]
user32.EnumDisplayDevicesW.restype = BOOL
user32.EnumDisplaySettingsExW.argtypes = [ctypes.c_wchar_p, DWORD, POINTER(DEVMODEW), DWORD]
user32.EnumDisplaySettingsExW.restype = BOOL
user32.ChangeDisplaySettingsExW.argtypes = [ctypes.c_wchar_p, POINTER(DEVMODEW), c_void_p, DWORD, c_void_p]
user32.ChangeDisplaySettingsExW.restype = ctypes.c_long


@dataclass
class Display:
    name: str            # \\.\DISPLAYn
    adapter: str         # the display adapter's description (for an IDD monitor: the IDD adapter)
    x: int
    y: int
    width: int
    height: int
    hz: int
    primary: bool


def displays() -> list[Display]:
    """Every display attached to the desktop, with its current position and mode."""
    out = []
    i = 0
    while True:
        dd = DISPLAY_DEVICEW()
        dd.cb = sizeof(dd)
        if not user32.EnumDisplayDevicesW(None, i, byref(dd), 0):
            break
        i += 1
        if not dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP:
            continue
        dm = DEVMODEW()
        dm.dmSize = sizeof(dm)
        if not user32.EnumDisplaySettingsExW(dd.DeviceName, ENUM_CURRENT_SETTINGS, byref(dm), 0):
            continue
        out.append(Display(dd.DeviceName, dd.DeviceString, dm.dmPosition.x, dm.dmPosition.y, dm.dmPelsWidth,
                           dm.dmPelsHeight, dm.dmDisplayFrequency, bool(dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE)))
    return out


def set_layout(changes: dict[str, dict]) -> list[str]:
    """Move displays and set modes, all at once. changes: name ->
    {"x", "y"[, "width", "height", "hz"]}. Returns problems (empty = all applied)."""
    problems = []
    for name, c in changes.items():
        dm = DEVMODEW()
        dm.dmSize = sizeof(dm)
        if not user32.EnumDisplaySettingsExW(name, ENUM_CURRENT_SETTINGS, byref(dm), 0):
            problems.append(f"{name}: not found")
            continue
        dm.dmFields = DM_POSITION
        dm.dmPosition.x, dm.dmPosition.y = c["x"], c["y"]
        if "width" in c:
            dm.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY
            dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency = c["width"], c["height"], c["hz"]
        r = user32.ChangeDisplaySettingsExW(name, byref(dm), None, CDS_UPDATEREGISTRY | CDS_NORESET, None)
        if r != 0:
            problems.append(f"{name}: {DISP_CHANGE.get(r, r)}")
    # Apply everything stored above in one go.
    r = user32.ChangeDisplaySettingsExW(None, None, None, 0, None)
    if r != 0:
        problems.append(f"apply: {DISP_CHANGE.get(r, r)}")
    return problems


# ---- active display paths (QueryDisplayConfig) -------------------------------------

class LUID(Structure):
    _fields_ = [("LowPart", DWORD), ("HighPart", c_int32)]

    def key(self) -> tuple[int, int]:
        return self.LowPart, self.HighPart


class DISPLAYCONFIG_PATH_SOURCE_INFO(Structure):
    _fields_ = [("adapterId", LUID), ("id", c_uint32), ("modeInfoIdx", c_uint32), ("statusFlags", c_uint32)]


class DISPLAYCONFIG_RATIONAL(Structure):
    _fields_ = [("Numerator", c_uint32), ("Denominator", c_uint32)]


class DISPLAYCONFIG_PATH_TARGET_INFO(Structure):
    _fields_ = [("adapterId", LUID), ("id", c_uint32), ("modeInfoIdx", c_uint32), ("outputTechnology", c_uint32),
                ("rotation", c_uint32), ("scaling", c_uint32), ("refreshRate", DISPLAYCONFIG_RATIONAL),
                ("scanLineOrdering", c_uint32), ("targetAvailable", BOOL), ("statusFlags", c_uint32)]


class DISPLAYCONFIG_PATH_INFO(Structure):
    _fields_ = [("sourceInfo", DISPLAYCONFIG_PATH_SOURCE_INFO), ("targetInfo", DISPLAYCONFIG_PATH_TARGET_INFO),
                ("flags", c_uint32)]


class DISPLAYCONFIG_MODE_INFO(Structure):
    _fields_ = [("infoType", c_uint32), ("id", c_uint32), ("adapterId", LUID), ("mode", c_uint64 * 6)]


class DISPLAYCONFIG_DEVICE_INFO_HEADER(Structure):
    _fields_ = [("type", c_uint32), ("size", c_uint32), ("adapterId", LUID), ("id", c_uint32)]


class DISPLAYCONFIG_SOURCE_DEVICE_NAME(Structure):
    _fields_ = [("header", DISPLAYCONFIG_DEVICE_INFO_HEADER), ("viewGdiDeviceName", WCHAR * 32)]


QDC_ONLY_ACTIVE_PATHS = 2
DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME = 1

user32.GetDisplayConfigBufferSizes.argtypes = [c_uint32, POINTER(c_uint32), POINTER(c_uint32)]
user32.GetDisplayConfigBufferSizes.restype = ctypes.c_long
user32.QueryDisplayConfig.argtypes = [c_uint32, POINTER(c_uint32), POINTER(DISPLAYCONFIG_PATH_INFO),
                                      POINTER(c_uint32), POINTER(DISPLAYCONFIG_MODE_INFO), c_void_p]
user32.QueryDisplayConfig.restype = ctypes.c_long
user32.DisplayConfigGetDeviceInfo.argtypes = [POINTER(DISPLAYCONFIG_DEVICE_INFO_HEADER)]
user32.DisplayConfigGetDeviceInfo.restype = ctypes.c_long
user32.SetDisplayConfig.argtypes = [c_uint32, c_void_p, c_uint32, c_void_p, c_uint32]
user32.SetDisplayConfig.restype = ctypes.c_long
SDC_TOPOLOGY_EXTEND = 0x00000004
SDC_APPLY = 0x00000080


def extend_desktop() -> None:
    """Switch the display topology to Extend. Windows sometimes mirrors a new
    (virtual) monitor onto an existing screen; mirrored, it has no desktop of
    its own (no \\\\.\\DISPLAYn) and Desktop Duplication can't capture it."""
    r = user32.SetDisplayConfig(0, None, 0, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND)
    if r:   # SetDisplayConfig returns the error code itself
        raise _err("SetDisplayConfig(extend)", r)


@dataclass
class Path:
    gdi_name: str                 # \\.\DISPLAYn of the source
    source_adapter: tuple[int, int]
    target_adapter: tuple[int, int]
    target_id: int


def active_paths() -> list[Path]:
    """The active display paths: which GPU (source adapter) drives each display."""
    for _ in range(3):   # the configuration can change between the two calls
        n_paths, n_modes = c_uint32(), c_uint32()
        if user32.GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, byref(n_paths), byref(n_modes)):
            return []
        paths = (DISPLAYCONFIG_PATH_INFO * n_paths.value)()
        modes = (DISPLAYCONFIG_MODE_INFO * n_modes.value)()
        r = user32.QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, byref(n_paths), paths, byref(n_modes), modes, None)
        if r == 122:   # ERROR_INSUFFICIENT_BUFFER
            continue
        if r:
            return []
        out = []
        for p in paths[:n_paths.value]:
            name = DISPLAYCONFIG_SOURCE_DEVICE_NAME()
            name.header.type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME
            name.header.size = sizeof(name)
            name.header.adapterId = p.sourceInfo.adapterId
            name.header.id = p.sourceInfo.id
            if user32.DisplayConfigGetDeviceInfo(byref(name.header)) == 0:
                out.append(Path(name.viewGdiDeviceName, p.sourceInfo.adapterId.key(), p.targetInfo.adapterId.key(),
                                p.targetInfo.id))
        return out
    return []


# ---- GPU adapters (DXGI, through its COM vtables) -------------------------------------

class GUID(Structure):
    _fields_ = [("Data1", c_uint32), ("Data2", c_uint16), ("Data3", c_uint16), ("Data4", c_uint8 * 8)]

    @classmethod
    def from_uuid(cls, u: uuid.UUID) -> "GUID":
        g = cls()
        ctypes.memmove(byref(g), u.bytes_le, 16)
        return g


class DXGI_ADAPTER_DESC1(Structure):
    _fields_ = [("Description", WCHAR * 128), ("VendorId", c_uint32), ("DeviceId", c_uint32), ("SubSysId", c_uint32),
                ("Revision", c_uint32), ("DedicatedVideoMemory", ctypes.c_size_t),
                ("DedicatedSystemMemory", ctypes.c_size_t), ("SharedSystemMemory", ctypes.c_size_t),
                ("AdapterLuid", LUID), ("Flags", c_uint32)]


@dataclass
class Adapter:
    description: str
    luid: tuple[int, int]
    vendor: int
    vram: int


def _vtbl(obj: c_void_p, index: int, restype, *argtypes):
    vtbl = ctypes.cast(obj, POINTER(POINTER(c_void_p))).contents
    return ctypes.WINFUNCTYPE(restype, c_void_p, *argtypes)(vtbl[index])


def adapters() -> list[Adapter]:
    """The hardware GPUs (no software rasterizer), from DXGI."""
    dxgi = ctypes.WinDLL("dxgi")
    iid = GUID.from_uuid(uuid.UUID("770aae78-f26f-4dba-a829-253c83d1b387"))  # IDXGIFactory1
    factory = c_void_p()
    if dxgi.CreateDXGIFactory1(byref(iid), byref(factory)) != 0:
        return []
    out = []
    try:
        i = 0
        while True:
            adapter = c_void_p()
            # IDXGIFactory1::EnumAdapters1 (vtable 12)
            if _vtbl(factory, 12, c_int32, c_uint32, POINTER(c_void_p))(factory, i, byref(adapter)) != 0:
                break
            i += 1
            desc = DXGI_ADAPTER_DESC1()
            # IDXGIAdapter1::GetDesc1 (vtable 10)
            _vtbl(adapter, 10, c_int32, POINTER(DXGI_ADAPTER_DESC1))(adapter, byref(desc))
            _vtbl(adapter, 2, c_uint32)(adapter)   # Release
            if desc.Flags & 2:   # DXGI_ADAPTER_FLAG_SOFTWARE
                continue
            out.append(Adapter(desc.Description, desc.AdapterLuid.key(), desc.VendorId, desc.DedicatedVideoMemory))
    finally:
        _vtbl(factory, 2, c_uint32)(factory)   # Release
    return out


# ---- SudoVDA (virtual displays) --------------------------------------------------------

def _ctl(function: int) -> int:   # CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_ANY_ACCESS)
    return (0x22 << 16) | (function << 2)


IOCTL_ADD_VIRTUAL_DISPLAY = _ctl(0x800)
IOCTL_REMOVE_VIRTUAL_DISPLAY = _ctl(0x801)
IOCTL_SET_RENDER_ADAPTER = _ctl(0x802)
IOCTL_GET_WATCHDOG = _ctl(0x803)
IOCTL_DRIVER_PING = _ctl(0x888)
IOCTL_GET_PROTOCOL_VERSION = _ctl(0x8FF)
SUVDA_INTERFACE_GUID = uuid.UUID("e5bcc234-1e0c-418a-a0d4-ef8b7501414d")
PROTOCOL = (0, 2)   # the major, minor this client speaks (sudovda-ioctl.h 0.2.x)
ADAPTER_NAME = "SudoMaker Virtual Display Adapter"


class VIRTUAL_DISPLAY_ADD_PARAMS(Structure):
    _fields_ = [("Width", c_uint32), ("Height", c_uint32), ("RefreshRate", c_uint32), ("MonitorGuid", GUID),
                ("DeviceName", ctypes.c_char * 14), ("SerialNumber", ctypes.c_char * 14)]


class VIRTUAL_DISPLAY_ADD_OUT(Structure):
    _fields_ = [("AdapterLuid", LUID), ("TargetId", c_uint32)]


class VIRTUAL_DISPLAY_GET_WATCHDOG_OUT(Structure):
    _fields_ = [("Timeout", c_uint32), ("Countdown", c_uint32)]


class SUVDA_PROTOCOL_VERSION(Structure):
    _fields_ = [("Major", c_uint8), ("Minor", c_uint8), ("Incremental", c_uint8), ("TestBuild", c_uint8)]


class SP_DEVICE_INTERFACE_DATA(Structure):
    _fields_ = [("cbSize", DWORD), ("InterfaceClassGuid", GUID), ("Flags", DWORD), ("Reserved", ctypes.c_size_t)]


setupapi.SetupDiGetClassDevsW.argtypes = [POINTER(GUID), ctypes.c_wchar_p, c_void_p, DWORD]
setupapi.SetupDiGetClassDevsW.restype = HANDLE
setupapi.SetupDiEnumDeviceInterfaces.argtypes = [HANDLE, c_void_p, POINTER(GUID), DWORD, POINTER(SP_DEVICE_INTERFACE_DATA)]
setupapi.SetupDiEnumDeviceInterfaces.restype = BOOL
setupapi.SetupDiGetDeviceInterfaceDetailW.argtypes = [HANDLE, POINTER(SP_DEVICE_INTERFACE_DATA), c_void_p, DWORD,
                                                      POINTER(DWORD), c_void_p]
setupapi.SetupDiGetDeviceInterfaceDetailW.restype = BOOL
setupapi.SetupDiDestroyDeviceInfoList.argtypes = [HANDLE]
kernel32.CreateFileW.argtypes = [ctypes.c_wchar_p, DWORD, DWORD, c_void_p, DWORD, DWORD, HANDLE]
kernel32.CreateFileW.restype = HANDLE
kernel32.DeviceIoControl.argtypes = [HANDLE, DWORD, c_void_p, DWORD, c_void_p, DWORD, POINTER(DWORD), c_void_p]
kernel32.DeviceIoControl.restype = BOOL
kernel32.CloseHandle.argtypes = [HANDLE]
kernel32.CreateMutexW.argtypes = [c_void_p, BOOL, ctypes.c_wchar_p]
kernel32.CreateMutexW.restype = HANDLE

INVALID_HANDLE_VALUE = c_void_p(-1).value


class SudoVDA:
    """A handle on the SudoVDA driver. Its watchdog removes every virtual
    display a few seconds after the last call, so call ping() regularly
    (every watchdog_timeout() / 3 seconds) while displays should stay."""

    def __init__(self):
        self.handle = self._open()
        major, minor, inc = self.protocol()
        if major != PROTOCOL[0] or minor < PROTOCOL[1]:
            self.close()
            raise WinError(f"SudoVDA driver protocol {major}.{minor}.{inc} isn't supported "
                           f"(framewall speaks {PROTOCOL[0]}.{PROTOCOL[1]}): install the driver framewall ships")

    @staticmethod
    def _open():
        guid = GUID.from_uuid(SUVDA_INTERFACE_GUID)
        info = setupapi.SetupDiGetClassDevsW(byref(guid), None, None, 0x2 | 0x10)  # PRESENT | DEVICEINTERFACE
        if info in (None, INVALID_HANDLE_VALUE):
            raise _err("SetupDiGetClassDevs")
        try:
            i = 0
            while True:
                data = SP_DEVICE_INTERFACE_DATA()
                data.cbSize = sizeof(data)
                if not setupapi.SetupDiEnumDeviceInterfaces(info, None, byref(guid), i, byref(data)):
                    break
                i += 1
                need = DWORD()
                setupapi.SetupDiGetDeviceInterfaceDetailW(info, byref(data), None, 0, byref(need), None)
                buf = ctypes.create_string_buffer(need.value)
                # SP_DEVICE_INTERFACE_DETAIL_DATA_W.cbSize: 8 on 64-bit, 6 on 32-bit
                ctypes.cast(buf, POINTER(DWORD))[0] = 8 if sizeof(c_void_p) == 8 else 6
                if not setupapi.SetupDiGetDeviceInterfaceDetailW(info, byref(data), buf, need, None, None):
                    continue
                path = ctypes.wstring_at(ctypes.addressof(buf) + 4)
                h = kernel32.CreateFileW(path, 0xC0000000, 0x3, None, 3, 0x80, None)  # RW, share RW, OPEN_EXISTING
                if h not in (None, INVALID_HANDLE_VALUE):
                    return h
        finally:
            setupapi.SetupDiDestroyDeviceInfoList(info)
        raise WinError("the SudoVDA virtual display driver isn't installed (run framewall's install.ps1)")

    def _ioctl(self, code: int, inp=None, out=None) -> None:
        got = DWORD()
        ok = kernel32.DeviceIoControl(self.handle, code, byref(inp) if inp is not None else None,
                                      sizeof(inp) if inp is not None else 0,
                                      byref(out) if out is not None else None, sizeof(out) if out is not None else 0,
                                      byref(got), None)
        if not ok:
            raise _err(f"SudoVDA ioctl {code:#x}")

    def protocol(self) -> tuple[int, int, int]:
        v = SUVDA_PROTOCOL_VERSION()
        self._ioctl(IOCTL_GET_PROTOCOL_VERSION, out=v)
        return v.Major, v.Minor, v.Incremental

    def watchdog_timeout(self) -> int:
        w = VIRTUAL_DISPLAY_GET_WATCHDOG_OUT()
        self._ioctl(IOCTL_GET_WATCHDOG, out=w)
        return w.Timeout

    def ping(self) -> None:
        self._ioctl(IOCTL_DRIVER_PING)

    def set_render_adapter(self, luid: tuple[int, int]) -> None:
        l = LUID(luid[0], luid[1])
        self._ioctl(IOCTL_SET_RENDER_ADAPTER, inp=l)

    def add(self, guid: uuid.UUID, width: int, height: int, hz: int, name: str, serial: str) -> tuple[tuple[int, int], int]:
        """Add a display (an existing GUID returns the display it already has).
        Returns (adapter LUID, target id)."""
        p = VIRTUAL_DISPLAY_ADD_PARAMS(width, height, hz * 1000, GUID.from_uuid(guid),
                                       name.encode()[:13], serial.encode()[:13])
        out = VIRTUAL_DISPLAY_ADD_OUT()
        self._ioctl(IOCTL_ADD_VIRTUAL_DISPLAY, inp=p, out=out)
        return out.AdapterLuid.key(), out.TargetId

    def remove(self, guid: uuid.UUID) -> bool:
        try:
            self._ioctl(IOCTL_REMOVE_VIRTUAL_DISPLAY, inp=GUID.from_uuid(guid))
            return True
        except WinError:
            return False

    def close(self) -> None:
        if self.handle not in (None, INVALID_HANDLE_VALUE):
            kernel32.CloseHandle(self.handle)
            self.handle = None


def gdi_name_of_target(adapter: tuple[int, int], target_id: int) -> str | None:
    for p in active_paths():
        if p.target_adapter == adapter and p.target_id == target_id:
            return p.gdi_name
    return None


def struct_sizes() -> dict[str, int]:
    """For a self-check against the C headers (64-bit)."""
    return {"DISPLAY_DEVICEW": sizeof(DISPLAY_DEVICEW), "DEVMODEW": sizeof(DEVMODEW),
            "DISPLAYCONFIG_PATH_INFO": sizeof(DISPLAYCONFIG_PATH_INFO),
            "DISPLAYCONFIG_MODE_INFO": sizeof(DISPLAYCONFIG_MODE_INFO),
            "DISPLAYCONFIG_SOURCE_DEVICE_NAME": sizeof(DISPLAYCONFIG_SOURCE_DEVICE_NAME),
            "DXGI_ADAPTER_DESC1": sizeof(DXGI_ADAPTER_DESC1), "VIRTUAL_DISPLAY_ADD_PARAMS": sizeof(VIRTUAL_DISPLAY_ADD_PARAMS),
            "VIRTUAL_DISPLAY_ADD_OUT": sizeof(VIRTUAL_DISPLAY_ADD_OUT), "SP_DEVICE_INTERFACE_DATA": sizeof(SP_DEVICE_INTERFACE_DATA)}


EXPECTED_SIZES = {"DISPLAY_DEVICEW": 840, "DEVMODEW": 220, "DISPLAYCONFIG_PATH_INFO": 72, "DISPLAYCONFIG_MODE_INFO": 64,
                  "DISPLAYCONFIG_SOURCE_DEVICE_NAME": 84, "DXGI_ADAPTER_DESC1": 312, "VIRTUAL_DISPLAY_ADD_PARAMS": 56,
                  "VIRTUAL_DISPLAY_ADD_OUT": 12, "SP_DEVICE_INTERFACE_DATA": 32}
