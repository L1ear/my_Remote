"""One authenticated desktop session. Private socket protocol with wayland.rs."""
import os
from pathlib import Path
import tempfile
import struct
import sys
import subprocess
import uuid

import dbus
import gi
from dbus.mainloop.glib import DBusGMainLoop

gi.require_version("Gst", "1.0")
from gi.repository import GLib, Gst

SERVICE = "org.freedesktop.portal.Desktop"
ROOT = "/org/freedesktop/portal/desktop"


def token():
    return "lucidesk_" + uuid.uuid4().hex


def request(bus, method, *args, **options):
    # Subscribe before the call so even an immediate denial is delivered.
    loop = GLib.MainLoop()
    result = []

    def response(code, values):
        result.append((code, values))
        loop.quit()

    handle = token()
    sender = bus.get_unique_name()[1:].replace(".", "_")
    path = f"{ROOT}/request/{sender}/{handle}"
    match = bus.add_signal_receiver(
        response, "Response", "org.freedesktop.portal.Request", SERVICE, path
    )
    try:
        if method(*args, dict(options, handle_token=handle)) != path:
            raise RuntimeError("Unexpected portal request handle")
        if not result:
            loop.run()
        code, values = result[0]
        if code:
            raise RuntimeError(f"Remote desktop request declined or failed ({code})")
        return values
    finally:
        match.remove()


class Controls:
    def __init__(self, desktop, session, node, size, devices):
        self.desktop = desktop
        self.session = session
        self.node = node
        self.size = size
        self.devices = devices
        self.held = set()
        self.pending = b""

    def dispatch(self, line):
        kind, *fields = line.split()
        if kind == b"release":
            for event, code in list(self.held):
                self.button(event, code, False)
        elif kind in (b"key", b"button"):
            self.button(kind, int(fields[0]), int(fields[1]))
        elif self.devices & 2:
            x, y = map(float, fields)
            if kind == b"move" and self.size:
                w, h = self.size
                self.desktop.NotifyPointerMotionAbsolute(
                    self.session, {}, self.node, x * w, y * h
                )
            elif kind == b"wheel":
                self.desktop.NotifyPointerAxis(self.session, {"finish": True}, x, y)

    def button(self, kind, code, pressed):
        if kind == b"key" and self.devices & 1:
            notify = self.desktop.NotifyKeyboardKeysym
        elif kind == b"button" and self.devices & 2:
            notify = self.desktop.NotifyPointerButton
        else:
            return
        notify(self.session, {}, code, int(pressed))
        if pressed:
            self.held.add((kind, code))
        else:
            self.held.discard((kind, code))

    def read(self, fd, condition):
        data = os.read(fd, 4096)
        if not data:
            return GLib.SOURCE_REMOVE
        lines = (self.pending + data).split(b"\n")
        self.pending = lines.pop()
        # Keep the newest absolute position within each contiguous motion
        # burst. Always flush before button, key, scroll and release events.
        for i, line in enumerate(lines):
            if (line.startswith(b"move ") and i + 1 < len(lines)
                    and lines[i + 1].startswith(b"move ") and not self.held):
                continue
            self.dispatch(line)
        return GLib.SOURCE_CONTINUE


def stream(bus, session, controls, fd, native):
    loop = GLib.MainLoop()
    bus.add_signal_receiver(
        lambda *_: loop.quit(), "Closed", "org.freedesktop.portal.Session", SERVICE, session
    )
    GLib.io_add_watch(0, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP, controls.read)
    if native:
        with subprocess.Popen([native, str(fd), str(controls.node)],
                              pass_fds=(fd,), stdin=subprocess.DEVNULL) as child:
            os.close(fd)
            def finished():
                if child.poll() is not None:
                    loop.quit()
                    return False
                return True
            GLib.timeout_add(250, finished)
            try:
                loop.run()
            finally:
                if child.poll() is None:
                    child.terminate()
        return
    pipeline = Gst.parse_launch(
        f"pipewiresrc fd={int(fd)} path={int(controls.node)} do-timestamp=true ! "
        "videoconvert ! video/x-raw,format=BGRA ! "
        "fdsink name=out fd=1 sync=false async=false enable-last-sample=false"
    )

    # Emit only the header in Python. The same streaming thread immediately
    # writes the GstBuffer to the private socket, avoiding a 32 MiB Python
    # bytes allocation and copy per UHD frame. Do not queue or drop after
    # the probe: every header must be followed by exactly one BGRA payload.
    def frame_header(pad, info):
        try:
            caps = pad.get_current_caps().get_structure(0)
            w, h = (caps.get_value(k) for k in ("width", "height"))
            if not controls.size:
                controls.size = (w, h)
            if info.get_buffer().get_size() != w * h * 4:
                raise ValueError("Unexpected PipeWire stride")
            if os.write(1, struct.pack("<II", w, h)) != 8:
                raise OSError("Short frame header")
        except Exception:
            # A partial frame cannot be recovered on this stream.
            os._exit(1)
        return Gst.PadProbeReturn.OK

    sink = pipeline.get_by_name("out")
    sink.get_static_pad("sink").add_probe(Gst.PadProbeType.BUFFER, frame_header)
    messages = pipeline.get_bus()
    messages.add_signal_watch()
    def failed(_, message):
        print(message.parse_error()[0], file=sys.stderr)
        loop.quit()

    messages.connect("message::error", failed)
    messages.connect("message::eos", lambda *_: loop.quit())
    try:
        if pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            raise RuntimeError("PipeWire capture failed")
        loop.run()
    finally:
        pipeline.set_state(Gst.State.NULL)


def restore_options(obj, scope):
    if not scope:
        return None, {}
    try:
        version = dbus.Interface(obj, "org.freedesktop.DBus.Properties").Get(
            "org.freedesktop.portal.RemoteDesktop", "version")
        if version < 2:
            return None, {}
        folder = Path.home() / ".config/my_Remote/wayland-grants"
        folder.mkdir(mode=0o700, exist_ok=True)
        if folder.is_symlink() or folder.stat().st_mode & 0o077:
            return None, {}
        path = folder / scope
        options = {"persist_mode": dbus.UInt32(2)}
        if path.exists():
            # Consume once, even when the next permission request is rejected.
            value = path.read_text(encoding="utf-8")
            path.unlink()
            options["restore_token"] = dbus.String(str(uuid.UUID(value)))
        return path, options
    except (OSError, ValueError, dbus.DBusException):
        return None, {}


def save_grant(path, value):
    if not path or not value:
        return
    try:
        value = str(uuid.UUID(str(value)))
        with tempfile.NamedTemporaryFile(dir=path.parent, delete=False, mode="w") as f:
            try:
                f.write(value)
                f.close()
                os.replace(f.name, path)
            finally:
                Path(f.name).unlink(missing_ok=True)
    except (OSError, ValueError):
        print("Could not persist Wayland grant", file=sys.stderr)


def main():
    DBusGMainLoop(set_as_default=True)
    # Also close the portal if the parent dies during consent or an idle stream.
    GLib.io_add_watch(0, GLib.PRIORITY_HIGH, GLib.IO_HUP, lambda *_: os._exit(0))
    Gst.init(None)
    bus = dbus.SessionBus(private=True)
    obj = bus.get_object(SERVICE, ROOT)
    desktop = dbus.Interface(obj, "org.freedesktop.portal.RemoteDesktop")
    cast = dbus.Interface(obj, "org.freedesktop.portal.ScreenCast")
    created = request(bus, desktop.CreateSession, session_handle_token=token())
    session = dbus.ObjectPath(created["session_handle"])
    path, options = restore_options(obj, sys.argv[1] if len(sys.argv) >= 2 else "")
    request(bus, desktop.SelectDevices, session, types=dbus.UInt32(3), **options)
    # Opt in only when the viewer is also being sent a standard pointer.
    cursor_mode = 1 if os.environ.get("LUCIDESK_LOCAL_POINTER") == "1" else 2
    native = None
    if cursor_mode == 1 and len(sys.argv) >= 3 and os.access(sys.argv[2], os.X_OK):
        modes = dbus.Interface(obj, "org.freedesktop.DBus.Properties").Get(
            "org.freedesktop.portal.ScreenCast", "AvailableCursorModes")
        if modes & 4 and os.environ.get("LUCIDESK_POINTER_METADATA") == "1":
            native, cursor_mode = sys.argv[2], 4
    request(bus, cast.SelectSources, session, types=dbus.UInt32(1),
            multiple=False, cursor_mode=dbus.UInt32(cursor_mode))
    granted = request(bus, desktop.Start, session, "")
    save_grant(path, granted.get("restore_token"))
    node, props = granted["streams"][0]
    controls = Controls(desktop, session, node, props.get("size"), granted.get("devices", 0))
    fd = cast.OpenPipeWireRemote(session, {}).take()
    stream(bus, session, controls, fd, native)


if __name__ == "__main__":
    main()
