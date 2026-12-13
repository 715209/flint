from dataclasses import dataclass
import json
import subprocess
import threading
import time

from flint_extension import Extension


ADAPTER = "org.bluez.Adapter1"
DEVICE = "org.bluez.Device1"
BATTERY = "org.bluez.Battery1"
ICONS = {
    "audio-card": "audio-headphones",
    "audio-headphones": "audio-headphones",
    "audio-headset": "audio-headphones",
    "input-mouse": "input-mouse",
    "input-keyboard": "input-keyboard",
    "phone": "phone",
}
BUS_ERRORS = (OSError, subprocess.SubprocessError)


@dataclass(frozen=True)
class Device:
    title: str
    connected: bool
    icon: str
    battery: int | None


@dataclass(frozen=True)
class State:
    adapter: str | None
    powered: bool
    devices: dict[str, Device]


def parse_state(payload):
    objects, = json.loads(payload)["data"]
    adapter = min(
        (path for path, interfaces in objects.items() if ADAPTER in interfaces),
        key=lambda path: (path != "/org/bluez/hci0", path),
        default=None,
    )
    if adapter is None:
        return State(None, False, {})

    def prop(properties, name, default=None):
        return properties.get(name, {}).get("data", default)

    powered = prop(objects[adapter][ADAPTER], "Powered", False)
    devices = {}
    for path, interfaces in objects.items():
        props = interfaces.get(DEVICE, {})
        if not path.startswith(adapter + "/") or not prop(props, "Paired"):
            continue
        devices[path] = Device(
            title=prop(props, "Alias") or prop(props, "Name") or path.rsplit("/", 1)[-1],
            connected=prop(props, "Connected", False),
            icon=ICONS.get(prop(props, "Icon"), "bluetooth"),
            battery=prop(interfaces.get(BATTERY, {}), "Percentage"),
        )
    return State(adapter, powered, devices)


def busctl(*args, timeout):
    return subprocess.run(
        ["busctl", "--system", f"--timeout={timeout}s", *args],
        check=True,
        capture_output=True,
        text=True,
        timeout=timeout,
    ).stdout


def read_state():
    try:
        return parse_state(busctl(
            "--json=short", "call", "org.bluez", "/",
            "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", timeout=2,
        ))
    except BUS_ERRORS + (ValueError, KeyError, TypeError, AttributeError):
        return None


def set_power(adapter, powered):
    busctl("set-property", "org.bluez", adapter, ADAPTER, "Powered", "b",
           "true" if powered else "false", timeout=15)


def device_row(path, device, target, failed):
    disconnect = device.connected if target is None else not target
    if target is not None:
        detail = "Connecting…" if target else "Disconnecting…"
    elif device.connected:
        detail = "Connected"
        if device.battery is not None:
            detail += f" · {device.battery}%"
    elif failed:
        detail = "Failed to connect"
    else:
        detail = "Not connected"
    return {
        "key": path,
        "title": device.title,
        "detail": detail,
        "action": "Disconnect" if disconnect else "Connect",
        "icon": device.icon,
    }


class Bluetooth(Extension):
    def __init__(self):
        self._lock = threading.Lock()
        self._bus_lock = threading.Lock()
        self._state = State(None, False, {})
        self._refreshing = False
        self._pending = None
        self._failed = set()

    def on_query(self, query, mode):
        if not mode and not query:
            return []
        with self._lock:
            state = self._state
            pending = self._pending
            failed = self._failed.copy()

        rows = []
        if mode and state.adapter is not None:
            rows.append({
                "key": "power",
                "title": "Bluetooth",
                "detail": "On" if state.powered else "Off",
                "action": "Turn off" if state.powered else "Turn on",
                "icon": "bluetooth",
            })
        for path, device in sorted(
            state.devices.items(),
            key=lambda entry: (not entry[1].connected, entry[1].title.casefold(), entry[0]),
        ):
            target = pending[1] if pending is not None and path == pending[0] else None
            rows.append(device_row(path, device, target, path in failed))
        if mode:
            rows = [row for row in rows if query.casefold() in row["title"].casefold()]
        return rows

    def on_shown(self):
        with self._lock:
            if self._refreshing or self._pending is not None:
                return
            self._refreshing = True
        threading.Thread(target=self._refresh, daemon=True).start()

    def _refresh(self):
        with self._bus_lock:
            state = read_state()
            with self._lock:
                self._refreshing = False
                updated = state is not None and state != self._state
                if updated:
                    self._update_state(state)
        if updated:
            self.changed()

    def _update_state(self, state):
        self._state = state
        self._failed.intersection_update(
            path for path, device in state.devices.items() if not device.connected
        )

    def on_activate(self, key):
        with self._lock:
            state = self._state
            if self._pending is not None or state.adapter is None:
                return "stay"
            if key != "power" and key not in state.devices:
                return "stay"
            target = not (state.powered if key == "power" else state.devices[key].connected)
            self._pending = (key, target)
            self._failed.discard(key)
        threading.Thread(target=self._act, args=(key, target), daemon=True).start()
        return "stay"

    def _act(self, key, target):
        self.changed()
        with self._bus_lock:
            with self._lock:
                state = self._state
            try:
                if state.adapter is not None:
                    if key == "power":
                        set_power(state.adapter, target)
                    elif key in state.devices:
                        if target and not state.powered:
                            set_power(state.adapter, True)
                        method = "Connect" if target else "Disconnect"
                        busctl("call", "org.bluez", key, DEVICE, method, timeout=15)
            except BUS_ERRORS:
                pass

            settled = False
            deadline = time.monotonic() + 1
            while True:
                snapshot = read_state()
                if snapshot is not None:
                    state = snapshot
                    if key == "power":
                        settled = state.adapter is not None and state.powered == target
                    else:
                        device = state.devices.get(key)
                        settled = (device is not None and device.connected) == target
                if settled or time.monotonic() >= deadline:
                    break
                time.sleep(0.15)

            with self._lock:
                self._update_state(state)
                if key != "power" and target and not settled and key in state.devices:
                    self._failed.add(key)
                self._pending = None
        self.changed()


if __name__ == "__main__":
    Bluetooth().run()
