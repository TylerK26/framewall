"""Windows 10/11: virtual monitors from the SudoVDA driver, screens moved with
ChangeDisplaySettingsEx, and the patched Sunshine's `output_name = workspace`
(sunshine/0004) captures the wall's rectangle across several displays.

SudoVDA removes its virtual monitors a few seconds after the program that
made them stops talking to it, so `framewall serve` keeps them: it holds the
driver, runs Sunshine, and does `up`/`down`'s monitor requests over a named
pipe. If it dies, the virtual monitors go with it.

When Windows mirrors a new virtual monitor onto an existing screen instead of
extending the desktop onto it (seen on a single-screen laptop), `up` switches
the display topology to Extend: a mirrored monitor has no desktop of its own
to capture.

`serve` starts at login from the HKCU Run key (no admin rights needed).
"""
from __future__ import annotations

import getpass
import logging
import logging.handlers
import os
import secrets
import subprocess
import sys
import threading
import time
import uuid
from multiprocessing.connection import Client, Listener
from pathlib import Path

from ..config import Config, Preset
from ..plan import Plan, Screen, shifted
from . import Backend, EncoderChoice, HostError
from . import winapi

RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
RUN_VALUE = "framewall"
PIPE = rf"\\.\pipe\framewall-{getpass.getuser()}"
GUID_NS = uuid.UUID("6f1c1d3e-5b0a-4b8e-9a51-6672616d6577")   # framewall's virtual monitor GUIDs
CREATE_NO_WINDOW = 0x08000000
DETACHED_PROCESS = 0x00000008
CREATE_NEW_PROCESS_GROUP = 0x00000200

log = logging.getLogger("framewall")


def monitor_guid(i: int) -> uuid.UUID:
    """The same GUID for virtual monitor i every time, so Windows remembers its
    settings (e.g. display scaling) between sessions."""
    return uuid.uuid5(GUID_NS, f"wall{i}")


class WindowsBackend(Backend):
    name = "windows"

    def __init__(self, cfg: Config):
        super().__init__(cfg)
        winapi.set_dpi_aware()

    # ---- paths -------------------------------------------------------------------
    @property
    def key_file(self) -> Path:
        return self.cfg.sunshine_dir / "control.key"

    @property
    def virtual_file(self) -> Path:
        return self.cfg.sunshine_dir / "virtual-displays"

    @property
    def creds(self) -> Path:
        return self.cfg.sunshine_dir / "credentials"

    def self_command(self) -> list[str]:
        exe = Path(sys.executable)
        pyw = exe.with_name("pythonw.exe")   # no console window when Sunshine runs it
        return [str(pyw if pyw.exists() else exe), os.path.realpath(sys.argv[0])]

    # ---- GPU and encoder ----------------------------------------------------------
    # Desktop Duplication reads a display on the GPU it's attached to, so the
    # virtual monitors render on the GPU of the primary screen (SudoVDA's render
    # adapter) and Sunshine captures and encodes there too.

    def capture_adapter(self) -> winapi.Adapter | None:
        ads = winapi.adapters()
        paths = winapi.active_paths()
        primary = next((d for d in winapi.displays() if d.primary), None)
        primary_luid = next((p.source_adapter for p in paths if primary and p.gdi_name == primary.name), None)
        driving = {p.source_adapter for p in paths}

        # SudoVDA's own adapter is listed under the render GPU's name, with its
        # vendor and VRAM: prefer the GPU driving the primary screen, then one
        # driving any screen, then the most VRAM (max keeps the first on ties).
        def rank(a: winapi.Adapter):
            return (a.luid == primary_luid, a.luid in driving, a.vram)

        if self.cfg.adapter:
            named = [a for a in ads if a.description == self.cfg.adapter]
            if not named:
                raise HostError(f"no GPU named '{self.cfg.adapter}' (GPUs: {', '.join(a.description for a in ads)})")
            return max(named, key=rank)
        return max(ads, key=rank, default=None)

    def pick_encoder(self) -> EncoderChoice:
        ad = self.capture_adapter()
        conf = []
        if ad:
            conf.append(f"adapter_name = {ad.description}")
        enc = self.cfg.encoder
        if enc != "auto":
            conf.append(f"encoder = {enc}")
        why = "" if enc == "auto" else f" (set in {self.cfg.path or 'the config'})"
        where = ad.description if ad else "an unknown GPU"
        return EncoderChoice(enc, f"the wall renders and is captured on {where}: encoder {enc}{why}", conf, {})

    def sunshine_conf(self, choice: EncoderChoice) -> list[str]:
        return [
            "capture = ddx",
            "output_name = workspace",
            # framewall arranges the displays itself; Sunshine mustn't change them.
            "dd_configuration_option = disabled",
            *choice.conf,
            # Sunshine's identity in framewall's folder (the panel editor reads it).
            f"pkey = {self.creds / 'cakey.pem'}",
            f"cert = {self.creds / 'cacert.pem'}",
        ]

    # ---- screens ----------------------------------------------------------------
    def _ours(self) -> set[str]:
        try:
            return set(self.virtual_file.read_text().split())
        except OSError:
            return set()

    def screens(self) -> list[Screen]:
        ours = self._ours()
        out = []
        for d in winapi.displays():
            virtual = d.adapter == winapi.ADAPTER_NAME or d.name in ours
            # Windows positions are physical pixels, and so is Desktop
            # Duplication: display scaling doesn't change the wall's geometry.
            out.append(Screen(d.name, d.x, d.y, d.width, d.height, 1.0, physical=not virtual,
                              ours=virtual, primary=d.primary, label=f"{d.name} ({d.adapter})"))
        return out

    def add_virtuals(self, preset: Preset) -> list[str]:
        r = self._request({"op": "add", "count": preset.count, "width": preset.width, "height": preset.height,
                           "hz": preset.hz})
        return r["names"]

    def remove_virtuals(self) -> None:
        try:
            self._request({"op": "remove"})
        except HostError:
            pass   # serve isn't running: its monitors are gone with it

    def place(self, plan: Plan, preset: Preset, virtual_names: list[str]) -> Plan:
        # Windows keeps the primary screen at 0,0: move the whole plan instead.
        primary = next((s for s in self.screens() if s.primary), None)
        if primary and primary.name in plan.positions:
            x, y = plan.positions[primary.name]
            return shifted(plan, primary.x - x, primary.y - y)
        return plan

    def apply_positions(self, positions, preset, virtual_names) -> None:
        changes: dict[str, dict] = {}
        for name, (x, y) in positions.items():
            c = {"x": x, "y": y}
            if preset and name in virtual_names:
                c.update(width=preset.width, height=preset.height, hz=preset.hz)
            changes[name] = c
        for problem in winapi.set_layout(changes):
            log.warning("display layout: %s", problem)
            print(f"framewall: warning: display layout: {problem}", file=sys.stderr)
        if preset:
            time.sleep(1)

    # ---- the control pipe ---------------------------------------------------------
    def _key(self, create: bool = False) -> bytes:
        try:
            return self.key_file.read_bytes()
        except OSError:
            if not create:
                raise HostError("the framewall service isn't running (run `framewall install`, or log in again)")
        key = secrets.token_bytes(32)
        self.cfg.sunshine_dir.mkdir(parents=True, exist_ok=True)
        self.key_file.write_bytes(key)
        return key

    def _request(self, msg: dict, timeout: float = 30) -> dict:
        try:
            conn = Client(PIPE, family="AF_PIPE", authkey=self._key())
        except (OSError, EOFError) as e:
            raise HostError(f"the framewall service isn't running (run `framewall install`, or log in again): {e}")
        with conn:
            conn.send(msg)
            if not conn.poll(timeout):
                raise HostError(f"framewall serve didn't answer '{msg['op']}'")
            reply = conn.recv()
        if "error" in reply:
            raise HostError(reply["error"])
        return reply

    # ---- service --------------------------------------------------------------------
    def check(self) -> None:
        try:
            winapi.SudoVDA().close()
        except winapi.WinError as e:
            raise HostError(str(e))

    def _serve_cmd(self) -> list[str]:
        return [*self.self_command(), "serve"]

    def _stop_running(self) -> None:
        try:
            self._request({"op": "quit"}, timeout=15)
        except HostError:
            return
        for _ in range(50):   # until its pipe is gone
            try:
                Client(PIPE, family="AF_PIPE", authkey=self._key()).close()
            except (OSError, EOFError, HostError):
                return
            time.sleep(0.1)

    def install_service(self) -> None:
        import winreg
        cmd = subprocess.list2cmdline(self._serve_cmd())
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY, 0, winreg.KEY_SET_VALUE) as k:
            winreg.SetValueEx(k, RUN_VALUE, 0, winreg.REG_SZ, cmd)
        self._stop_running()
        subprocess.Popen(self._serve_cmd(), creationflags=DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
                         close_fds=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):   # wait until it answers
            try:
                self._request({"op": "status"}, timeout=2)
                return
            except HostError:
                time.sleep(0.2)
        raise HostError(f"framewall serve didn't start (see {self.cfg.sunshine_dir / 'framewall.log'})")

    def uninstall_service(self) -> None:
        import winreg
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY, 0, winreg.KEY_SET_VALUE) as k:
                winreg.DeleteValue(k, RUN_VALUE)
        except OSError:
            pass
        self._stop_running()

    def service_status(self) -> str:
        try:
            st = self._request({"op": "status"}, timeout=5)
            lines = [f"framewall serve: running (pid {st['pid']}), Sunshine "
                     f"{'running' if st['sunshine'] else 'not running'}"
                     + (f", virtual monitors: {' '.join(st['names'])}" if st["names"] else "")]
        except HostError:
            lines = ["framewall serve: not running"]
        for s in self.screens():
            lines.append(f"{s.label}{' [primary]' if s.primary else ''}{' [virtual]' if s.ours else ''}: "
                         f"{s.width}x{s.height} at {s.x},{s.y}")
        return "\n".join(lines)

    def serve(self, conf_path: str, env: dict[str, str]) -> None:
        self.creds.mkdir(parents=True, exist_ok=True)
        Supervisor(self, conf_path, env).run()


class Supervisor:
    """`framewall serve` on Windows: holds SudoVDA (pinging its watchdog), runs
    Sunshine (restarting it if it fails), and answers up/down's requests."""

    def __init__(self, be: WindowsBackend, conf_path: str, env: dict[str, str]):
        self.be, self.conf_path, self.env = be, conf_path, env
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.guids: list[uuid.UUID] = []
        self.names: list[str] = []
        self.sunshine: subprocess.Popen | None = None

    def run(self) -> None:
        setup_logging(self.be.cfg.sunshine_dir / "framewall.log")
        mutex = winapi.kernel32.CreateMutexW(None, False, "Local\\framewall-serve")
        if winapi.ctypes.get_last_error() == 183:   # ERROR_ALREADY_EXISTS
            raise HostError("framewall serve is already running")
        try:
            self.vda = winapi.SudoVDA()
        except winapi.WinError as e:
            log.error("%s", e)
            raise HostError(str(e))
        ad = self.be.capture_adapter()
        if ad:
            try:
                self.vda.set_render_adapter(ad.luid)
                log.info("virtual monitors render on %s", ad.description)
            except winapi.WinError as e:
                log.warning("can't choose the GPU for the virtual monitors: %s", e)
        timeout = self.vda.watchdog_timeout()
        log.info("SudoVDA watchdog: %s s", timeout)
        threading.Thread(target=self._ping, args=(timeout,), daemon=True).start()
        threading.Thread(target=self._listen, daemon=True).start()
        try:
            self._run_sunshine()
        finally:
            self.stop.set()
            with self.lock:
                self._remove_all()
            self.vda.close()
            winapi.kernel32.CloseHandle(mutex)
            log.info("stopped")

    def _ping(self, timeout: int) -> None:
        interval = max(0.5, timeout / 3) if timeout else 1.0
        failures = 0
        while not self.stop.wait(interval):
            try:
                with self.lock:
                    self.vda.ping()
                failures = 0
            except winapi.WinError as e:
                failures += 1
                log.warning("SudoVDA ping failed (%d): %s", failures, e)

    def _run_sunshine(self) -> None:
        exe = str(self.be.cfg.sunshine)
        while not self.stop.is_set():
            log.info("starting %s", exe)
            self.sunshine = subprocess.Popen([exe, self.conf_path], env={**os.environ, **self.env},
                                             cwd=str(Path(exe).parent), creationflags=CREATE_NO_WINDOW,
                                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                             stderr=subprocess.DEVNULL)
            code = self.sunshine.wait()
            self.sunshine = None
            if self.stop.is_set():
                break
            log.warning("Sunshine exited (%s); restarting in 5 s", code)
            with self.lock:
                self._remove_all()   # a wall left over from the session it was streaming
            self.stop.wait(5)

    def _listen(self) -> None:
        key = self.be._key(create=True)
        with Listener(PIPE, family="AF_PIPE", authkey=key) as listener:
            while not self.stop.is_set():
                try:
                    conn = listener.accept()
                except (OSError, EOFError) as e:   # e.g. a client with the wrong key
                    log.warning("control pipe: %s", e)
                    continue
                threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def _handle(self, conn) -> None:
        with conn:
            try:
                msg = conn.recv()
                op = msg.get("op")
                if op == "add":
                    with self.lock:
                        names = self._add(msg["count"], msg["width"], msg["height"], msg["hz"])
                    conn.send({"names": names})
                elif op == "remove":
                    with self.lock:
                        self._remove_all()
                    conn.send({})
                elif op == "status":
                    conn.send({"pid": os.getpid(), "names": list(self.names), "sunshine": self.sunshine is not None})
                elif op == "quit":
                    conn.send({})
                    log.info("quit requested")
                    self.stop.set()
                    if self.sunshine:
                        self.sunshine.terminate()
                else:
                    conn.send({"error": f"unknown request {op!r}"})
            except (HostError, winapi.WinError) as e:
                log.error("%s", e)
                try:
                    conn.send({"error": str(e)})
                except OSError:
                    pass
            except (OSError, EOFError):
                pass

    def _add(self, count: int, width: int, height: int, hz: int) -> list[str]:
        self._remove_all()
        for i in range(1, count + 1):
            guid = monitor_guid(i)
            adapter, target = self.vda.add(guid, width, height, hz, f"framewall {i}", f"FW{i:02d}")
            self.guids.append(guid)
            name = None
            extended = False
            for k in range(50):   # until Windows shows it as a display
                name = winapi.gdi_name_of_target(adapter, target)
                if name:
                    break
                if k == 10 and not extended:
                    # After ~1 s: Windows mirrored it onto an existing screen
                    # (its path then shows under the render GPU, sharing that
                    # screen's source). Give it a desktop of its own.
                    extended = True
                    log.info("virtual monitor %d isn't a display of its own: switching Windows to Extend", i)
                    try:
                        winapi.extend_desktop()
                    except winapi.WinError as e:
                        log.warning("%s", e)
                time.sleep(0.1)
            if not name:
                self._remove_all()
                raise HostError(f"virtual monitor {i} never appeared (Windows didn't extend the desktop onto it; "
                                "try Win+P > Extend, then start the stream again)")
            self.names.append(name)
            log.info("virtual monitor %d: %s %dx%d@%d", i, name, width, height, hz)
        self.be.virtual_file.write_text("\n".join(self.names) + "\n")
        return list(self.names)

    def _remove_all(self) -> None:
        if not self.guids:
            return
        for g in self.guids:
            self.vda.remove(g)
        log.info("removed virtual monitors %s", " ".join(self.names))
        gone = set(self.names)
        self.guids.clear()
        self.names.clear()
        self.be.virtual_file.unlink(missing_ok=True)
        for _ in range(30):   # until Windows has let go of them
            if not gone & {d.name for d in winapi.displays()}:
                break
            time.sleep(0.1)


def setup_logging(path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    h = logging.handlers.RotatingFileHandler(path, maxBytes=1 << 20, backupCount=2, encoding="utf-8")
    h.setFormatter(logging.Formatter("%(asctime)s %(levelname)s %(message)s"))
    log.addHandler(h)
    log.setLevel(logging.INFO)
