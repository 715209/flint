import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import Mock, patch

from main import ADAPTER, DEVICE, Bluetooth, Device, parse_state


FIXTURE = Path(__file__).with_name("test_bluez_objects.json").read_text()
HCI = "/org/bluez/hci0"
MAX = HCI + "/dev_02_00_00_00_00_01"
PRO = HCI + "/dev_02_00_00_00_00_02"
MOUSE = HCI + "/dev_02_00_00_00_00_03"


def snapshot(*, powered=True, connected=None):
    payload = json.loads(FIXTURE)
    objects = payload["data"][0]
    objects[HCI][ADAPTER]["Powered"]["data"] = powered
    for key in (MAX, PRO, MOUSE):
        if not powered or (connected is not None and key in connected):
            objects[key][DEVICE]["Connected"]["data"] = powered and connected[key]
    return reply(json.dumps(payload))


def reply(stdout=""):
    return subprocess.CompletedProcess(["busctl"], 0, stdout, "")


class BluetoothTest(unittest.TestCase):
    def setUp(self):
        self.bluetooth = Bluetooth()
        self.bluetooth.changed = Mock()
        run_patch = patch("main.subprocess.run")
        thread_patch = patch("main.threading.Thread")
        self.addCleanup(run_patch.stop)
        self.addCleanup(thread_patch.stop)
        self.run = run_patch.start()
        self.threads = thread_patch.start()
        self.run.return_value = reply(FIXTURE)

    def finish_worker(self):
        worker = self.threads.call_args.kwargs
        self.threads.return_value.start.assert_called()
        self.assertTrue(worker["daemon"])
        worker["target"](*worker.get("args", ()))

    def show(self, initial=FIXTURE):
        self.run.return_value = reply(initial)
        self.bluetooth.on_shown()
        self.finish_worker()

    def details(self):
        return {row["key"]: row["detail"] for row in self.bluetooth.on_query("", True)}

    def test_parse_managed_objects(self):
        state = parse_state(FIXTURE)
        self.assertEqual(state.adapter, HCI)
        self.assertTrue(state.powered)
        self.assertEqual(state.devices, {
            MAX: Device("Brian's AirPods Max", True, "audio-headphones", 80),
            PRO: Device("Brian's AirPods Pro", False, "bluetooth", 30),
            MOUSE: Device("MX Master 3S", True, "input-mouse", None),
        })

    def test_background_refresh_rows_and_filtering(self):
        self.bluetooth.on_shown()
        self.bluetooth.on_shown()
        self.threads.assert_called_once()
        self.run.assert_not_called()
        self.finish_worker()
        self.bluetooth.changed.assert_called_once()
        self.show()
        self.bluetooth.changed.assert_called_once()
        self.run.reset_mock()

        rows = self.bluetooth.on_query("", True)
        self.assertEqual(
            [(r["key"], r["title"], r["detail"], r["action"]) for r in rows],
            [
                ("power", "Bluetooth", "On", "Turn off"),
                (MAX, "Brian's AirPods Max", "Connected · 80%", "Disconnect"),
                (MOUSE, "MX Master 3S", "Connected", "Disconnect"),
                (PRO, "Brian's AirPods Pro", "Not connected", "Connect"),
            ],
        )
        self.assertEqual(self.bluetooth.on_query("aIrPoDs", True), [rows[1], rows[3]])
        self.assertEqual(self.bluetooth.on_query("", False), [])
        search = self.bluetooth.on_query("airpods", False)
        self.assertEqual(search, rows[1:])
        self.assertTrue(all("score" not in r for r in search))
        self.run.assert_not_called()

    def test_connect_powers_on_and_polls_for_state(self):
        self.show(snapshot(powered=False).stdout)
        self.assertEqual(self.details()["power"], "Off")
        self.run.reset_mock()
        self.bluetooth.changed.reset_mock()
        self.assertEqual(self.bluetooth.on_activate(PRO), "stay")
        self.assertEqual(self.details()[PRO], "Connecting…")
        self.run.assert_not_called()
        self.run.side_effect = [reply(), reply(), reply(FIXTURE), snapshot(connected={PRO: True})]
        with patch("main.time.sleep") as sleep:
            self.finish_worker()
        self.assertEqual(sleep.call_count, 1)
        commands = [call.args[0] for call in self.run.call_args_list]
        self.assertEqual(commands[0], ["busctl", "--system", "--timeout=15s",
                                       "set-property", "org.bluez", HCI, ADAPTER, "Powered", "b", "true"])
        self.assertEqual(commands[1], ["busctl", "--system", "--timeout=15s",
                                       "call", "org.bluez", PRO, DEVICE, "Connect"])
        self.assertEqual(commands[2:], [
            ["busctl", "--system", "--timeout=2s", "--json=short", "call", "org.bluez", "/",
             "org.freedesktop.DBus.ObjectManager", "GetManagedObjects"],
        ] * 2)
        self.assertEqual(self.details()[PRO], "Connected · 30%")
        self.assertEqual(self.details()["power"], "On")
        self.assertEqual(self.bluetooth.changed.call_count, 2)

    def test_disconnect_and_turn_off(self):
        self.show()
        self.run.reset_mock()
        self.threads.reset_mock()
        self.assertEqual(self.bluetooth.on_activate(MAX), "stay")
        self.assertEqual(self.details()[MAX], "Disconnecting…")
        self.assertEqual(self.bluetooth.on_activate(MAX), "stay")
        self.threads.assert_called_once()
        self.run.side_effect = [reply(), snapshot(connected={MAX: False})]
        self.finish_worker()
        self.assertEqual(self.run.call_args_list[0].args[0][-2:], [DEVICE, "Disconnect"])
        self.assertEqual(self.details()[MAX], "Not connected")

        self.run.reset_mock()
        self.assertEqual(self.bluetooth.on_activate("power"), "stay")
        self.run.assert_not_called()
        self.run.side_effect = [reply(), snapshot(powered=False)]
        self.finish_worker()
        self.assertEqual(self.run.call_args_list[0].args[0][-3:], ["Powered", "b", "false"])
        row = self.bluetooth.on_query("", True)[0]
        self.assertEqual((row["detail"], row["action"]), ("Off", "Turn on"))

    def test_failed_connection_stays_visible_and_can_be_retried(self):
        self.show()
        self.run.side_effect = [subprocess.TimeoutExpired("busctl", 15), reply(FIXTURE)]
        self.assertEqual(self.bluetooth.on_activate(PRO), "stay")
        with patch("main.time.monotonic", side_effect=[0, 1]):
            self.finish_worker()
        self.assertEqual(self.details()[PRO], "Failed to connect")
        self.assertEqual(self.bluetooth.on_activate(PRO), "stay")
        self.assertEqual(self.details()[PRO], "Connecting…")


if __name__ == "__main__":
    unittest.main()
