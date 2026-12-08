#!/usr/bin/env python3
"""framewall's virtual monitors on GNOME, as one long-running process.

    gnome_monitors.py COUNT WIDTH HEIGHT HZ

Mutter makes a virtual monitor for each "virtual" screencast stream
(org.gnome.Mutter.ScreenCast RecordVirtual), sized and timed by the format
its PipeWire consumer asks for, and removes it when the stream or the D-Bus
client goes away. This process asks for COUNT of them and consumes each
stream with GStreamer, so the monitors live exactly as long as it does:
`framewall down` stops it (it runs as the user unit framewall-gnome-monitors).

Each stream is paused once it has its format: the monitor stays, and Mutter
stops copying its frames for us (Sunshine captures the wall separately).

Standalone on purpose (only GLib/GStreamer, no framewall imports), so it can
run from any Python that has PyGObject.
"""
from __future__ import annotations

import os
import signal
import sys

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gio, GLib, Gst  # noqa: E402

SC = "org.gnome.Mutter.ScreenCast"


def log(*a) -> None:
    print("framewall-gnome-monitors:", *a, file=sys.stderr, flush=True)


class Holder:
    def __init__(self, count: int, w: int, h: int, hz: int):
        self.count, self.w, self.h, self.hz = count, w, h, hz
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.loop = GLib.MainLoop()
        self.pipelines: list[Gst.Pipeline] = []
        self.negotiated = 0
        self.status = 0
        self.session = ""
        # Keep the streams flowing (debugging; costs a frame copy per refresh).
        self.keep_playing = bool(os.environ.get("FRAMEWALL_GNOME_KEEP_PLAYING"))

    def call(self, path: str, iface: str, method: str, args, ret: str | None = "(o)"):
        return self.bus.call_sync(SC, path, iface, method, args,
                                  GLib.VariantType(ret) if ret else None,
                                  Gio.DBusCallFlags.NONE, 10000, None)

    def quit(self, status: int) -> None:
        self.status = self.status or status
        self.loop.quit()

    # ---- streams ----------------------------------------------------------------
    def on_stream_added(self, _conn, _sender, path, _iface, _signal, params, _data) -> None:
        node = params.unpack()[0]
        # framerate=0/1 + max-framerate: Mutter offers variable-rate streams only.
        desc = (f"pipewiresrc path={node} ! "
                f"video/x-raw,format=BGRx,width={self.w},height={self.h},"
                f"framerate=0/1,max-framerate={self.hz}/1 ! "
                "fakesink sync=false async=false signal-handoffs=true name=sink")
        p = Gst.parse_launch(desc)
        p.get_bus().add_signal_watch()
        p.get_bus().connect("message::error", self.on_error)
        sink = p.get_by_name("sink")
        sink.connect("handoff", self.on_first_frame, p)
        p.set_state(Gst.State.PLAYING)
        self.pipelines.append(p)
        log(f"stream {path} -> PipeWire node {node}")

    def on_first_frame(self, sink, _buf, _pad, pipeline) -> None:
        sink.disconnect_by_func(self.on_first_frame)
        GLib.idle_add(self.negotiated_one, pipeline)

    def negotiated_one(self, pipeline) -> bool:
        if not self.keep_playing:
            pipeline.set_state(Gst.State.PAUSED)
        self.negotiated += 1
        if self.negotiated == self.count:
            log(f"{self.count} virtual monitors ready ({self.w}x{self.h}@{self.hz})")
        return False

    def on_error(self, _bus, msg) -> None:
        err, dbg = msg.parse_error()
        log(f"stream error: {err.message} ({dbg})")
        self.quit(1)

    def on_closed(self, *_a) -> None:
        log("Mutter closed the session")
        self.session = ""
        self.quit(1)

    # ---- run --------------------------------------------------------------------
    def start(self) -> None:
        self.session = self.call("/org/gnome/Mutter/ScreenCast", SC, "CreateSession",
                                 GLib.Variant("(a{sv})", ({},))).unpack()[0]
        self.bus.signal_subscribe(SC, SC + ".Session", "Closed", self.session, None,
                                  Gio.DBusSignalFlags.NONE, self.on_closed, None)
        for _ in range(self.count):
            stream = self.call(self.session, SC + ".Session", "RecordVirtual",
                               GLib.Variant("(a{sv})", ({"cursor-mode": GLib.Variant("u", 1),   # embedded
                                                         "is-platform": GLib.Variant("b", True)},))).unpack()[0]
            self.bus.signal_subscribe(SC, SC + ".Stream", "PipeWireStreamAdded", stream, None,
                                      Gio.DBusSignalFlags.NONE, self.on_stream_added, None)
        self.call(self.session, SC + ".Session", "Start", None, ret=None)

    def stop(self) -> None:
        for p in self.pipelines:
            p.set_state(Gst.State.NULL)
        if self.session:
            try:
                self.call(self.session, SC + ".Session", "Stop", None, ret=None)
            except GLib.Error:
                pass

    def run(self) -> int:
        try:
            gi.require_version("GLibUnix", "2.0")
            from gi.repository import GLibUnix
            signal_add = GLibUnix.signal_add
        except (ImportError, ValueError):
            signal_add = GLib.unix_signal_add
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal_add(GLib.PRIORITY_DEFAULT, sig, lambda: self.quit(0) or False)
        try:
            self.start()
        except GLib.Error as e:
            log(f"Mutter refused the virtual monitors: {e.message}")
            return 1
        self.loop.run()
        self.stop()
        return self.status


def main(argv: list[str]) -> int:
    try:
        count, w, h, hz = (int(a) for a in argv)
    except ValueError:
        print(__doc__.strip().split("\n\n")[1], file=sys.stderr)
        return 2
    Gst.init(None)
    return Holder(count, w, h, hz).run()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
