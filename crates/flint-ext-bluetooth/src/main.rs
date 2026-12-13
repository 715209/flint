mod bluez;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use flint_extension::{Effect, Extension, Handle, Item, Value, run};

const POWER: &str = "power";
const SETTLE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
struct Device {
    title: String,
    connected: bool,
    icon: &'static str,
    battery: Option<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Snapshot {
    adapter: Option<String>,
    powered: bool,
    devices: HashMap<String, Device>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Action {
    adapter: String,
    key: String,
    target: bool,
    power_on_first: bool,
}

impl Action {
    fn settled(&self, snapshot: &Snapshot) -> bool {
        if self.key == POWER {
            snapshot.adapter.as_deref() == Some(&self.adapter) && snapshot.powered == self.target
        } else {
            snapshot.devices.get(&self.key).is_some_and(|d| d.connected) == self.target
        }
    }

    fn execute<B: Commands>(&self, bus: &B) -> Result<(), B::Error> {
        if self.key == POWER {
            return bus.set_power(&self.adapter, self.target);
        }
        if self.power_on_first {
            bus.set_power(&self.adapter, true)?;
        }
        bus.set_connected(&self.key, self.target)
    }
}

trait Commands {
    type Error;

    fn set_power(&self, adapter: &str, powered: bool) -> Result<(), Self::Error>;
    fn set_connected(&self, device: &str, connected: bool) -> Result<(), Self::Error>;
}

#[derive(Default)]
struct State {
    snapshot: Snapshot,
    pending: Option<Action>,
    failed: HashSet<String>,
}

impl State {
    fn replace(&mut self, snapshot: Snapshot) -> bool {
        if self.snapshot == snapshot {
            return false;
        }
        self.failed
            .retain(|path| snapshot.devices.get(path).is_some_and(|d| !d.connected));
        self.snapshot = snapshot;
        true
    }

    fn begin(&mut self, key: &str) -> Option<Action> {
        if self.pending.is_some() {
            return None;
        }
        let adapter = self.snapshot.adapter.clone()?;
        let target = if key == POWER {
            !self.snapshot.powered
        } else {
            !self.snapshot.devices.get(key)?.connected
        };
        let action = Action {
            adapter,
            key: key.to_owned(),
            target,
            power_on_first: key != POWER && target && !self.snapshot.powered,
        };
        self.failed.remove(key);
        self.pending = Some(action.clone());
        Some(action)
    }

    fn finish(&mut self, action: Action) {
        if action.key != POWER
            && action.target
            && !action.settled(&self.snapshot)
            && self.snapshot.devices.contains_key(&action.key)
        {
            self.failed.insert(action.key);
        }
        self.pending = None;
    }

    fn rows(&self, query: &str, mode: bool) -> Vec<Item> {
        if !mode && query.is_empty() {
            return Vec::new();
        }
        let mut rows = Vec::new();
        if mode && self.snapshot.adapter.is_some() {
            let on = self.snapshot.powered;
            rows.push(
                Item::new(POWER, "Bluetooth")
                    .detail(if on { "On" } else { "Off" })
                    .action(if on { "Turn off" } else { "Turn on" })
                    .icon("bluetooth"),
            );
        }
        let mut devices: Vec<_> = self.snapshot.devices.iter().collect();
        devices.sort_by_cached_key(|(path, device)| {
            (!device.connected, device.title.to_lowercase(), *path)
        });
        rows.extend(
            devices
                .into_iter()
                .map(|(path, device)| self.device_row(path, device)),
        );
        if mode && !query.is_empty() {
            let query = query.to_lowercase();
            rows.retain(|item| item.title.to_lowercase().contains(&query));
        }
        rows
    }

    fn device_row(&self, path: &str, device: &Device) -> Item {
        let pending = self.pending.as_ref().filter(|action| action.key == path);
        let detail = match pending {
            Some(action) if action.target => "Connecting…".into(),
            Some(_) => "Disconnecting…".into(),
            None if device.connected => device.battery.map_or_else(
                || "Connected".into(),
                |battery| format!("Connected · {battery}%"),
            ),
            None if self.failed.contains(path) => "Failed to connect".into(),
            None => "Not connected".into(),
        };
        let disconnect = pending.map_or(device.connected, |action| !action.target);
        Item::new(path, &device.title)
            .detail(detail)
            .action(if disconnect { "Disconnect" } else { "Connect" })
            .icon(device.icon)
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    updated: Condvar,
}

impl Shared {
    fn publish(&self, snapshot: Snapshot, handle: &Handle) {
        if self.state.lock().unwrap().replace(snapshot) {
            self.updated.notify_all();
            handle.changed();
        }
    }

    fn act(&self, action: Action, handle: Handle) {
        handle.changed();
        if let Err(error) = bluez::command_bus().and_then(|bus| action.execute(&bus)) {
            eprintln!("flint-ext-bluetooth: action failed: {error}");
        }
        let (mut state, _) = self
            .updated
            .wait_timeout_while(self.state.lock().unwrap(), SETTLE_TIMEOUT, |state| {
                !action.settled(&state.snapshot)
            })
            .unwrap();
        state.finish(action);
        drop(state);
        handle.changed();
    }
}

#[derive(Default)]
struct Bluetooth {
    shared: Arc<Shared>,
    handle: Option<Handle>,
}

impl Extension for Bluetooth {
    fn init(&mut self, _settings: &Value, handle: Handle) {
        self.handle = Some(handle.clone());
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            if let Err(error) = bluez::watch(|snapshot| shared.publish(snapshot, &handle)) {
                eprintln!("flint-ext-bluetooth: BlueZ watcher stopped: {error}");
            }
            shared.publish(Snapshot::default(), &handle);
        });
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        self.shared.state.lock().unwrap().rows(query, mode)
    }

    fn activate(&mut self, key: &str) -> Effect {
        if let Some(handle) = self.handle.clone()
            && let Some(action) = self.shared.state.lock().unwrap().begin(key)
        {
            let shared = Arc::clone(&self.shared);
            thread::spawn(move || shared.act(action, handle));
        }
        Effect::Stay
    }
}

fn main() {
    run(Bluetooth::default());
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::bluez::tests::{MAX, MOUSE, PRO, fixture};

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Power(String, bool),
        Connect(String, bool),
    }

    #[derive(Default)]
    struct FakeBus {
        calls: RefCell<Vec<Call>>,
        fail_connect: bool,
    }

    impl Commands for FakeBus {
        type Error = &'static str;

        fn set_power(&self, adapter: &str, powered: bool) -> Result<(), Self::Error> {
            self.calls
                .borrow_mut()
                .push(Call::Power(adapter.into(), powered));
            Ok(())
        }

        fn set_connected(&self, device: &str, connected: bool) -> Result<(), Self::Error> {
            self.calls
                .borrow_mut()
                .push(Call::Connect(device.into(), connected));
            if self.fail_connect {
                return Err("timed out");
            }
            Ok(())
        }
    }

    fn row(state: &State, key: &str) -> Item {
        state
            .rows("", true)
            .into_iter()
            .find(|row| row.key == key)
            .unwrap()
    }

    #[test]
    fn builds_ordered_mode_rows_and_unscored_search_rows() {
        let mut state = State::default();
        assert!(state.replace(fixture(true)));
        assert!(!state.replace(fixture(true)));
        let rows = state.rows("", true);
        let summary: Vec<_> = rows
            .iter()
            .map(|r| (r.key.as_str(), r.detail.as_str(), r.action.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [
                (POWER, "On", Some("Turn off")),
                (MAX, "Connected · 80%", Some("Disconnect")),
                (MOUSE, "Connected", Some("Disconnect")),
                (PRO, "Not connected", Some("Connect")),
            ]
        );
        assert_eq!(
            state.rows("aIrPoDs", true),
            [rows[1].clone(), rows[3].clone()]
        );
        assert!(state.rows("", false).is_empty());
        let search = state.rows("airpods", false);
        assert_eq!(search, rows[1..]);
        assert!(search.iter().all(|r| r.score.is_none()));
    }

    #[test]
    fn connect_powers_on_first_and_waits_for_live_state() {
        let mut state = State::default();
        state.replace(fixture(false));
        assert_eq!(row(&state, POWER).action.as_deref(), Some("Turn on"));
        let action = state.begin(PRO).unwrap();
        let bus = FakeBus::default();
        assert_eq!(row(&state, PRO).detail, "Connecting…");
        assert!(bus.calls.borrow().is_empty());
        action.execute(&bus).unwrap();
        assert_eq!(
            bus.calls.into_inner(),
            [
                Call::Power("/org/bluez/hci0".into(), true),
                Call::Connect(PRO.into(), true),
            ]
        );
        state.replace(fixture(true));
        assert!(!action.settled(&state.snapshot));
        let mut connected = fixture(true);
        connected.devices.get_mut(PRO).unwrap().connected = true;
        assert!(state.replace(connected));
        assert!(action.settled(&state.snapshot));
        state.finish(action);
        assert_eq!(row(&state, PRO).detail, "Connected · 30%");
        assert_eq!(row(&state, POWER).detail, "On");
    }

    #[test]
    fn disconnect_and_turn_off() {
        let mut state = State::default();
        state.replace(fixture(true));
        let action = state.begin(MAX).unwrap();
        assert_eq!(row(&state, MAX).detail, "Disconnecting…");
        assert!(state.begin(MAX).is_none());
        let bus = FakeBus::default();
        action.execute(&bus).unwrap();
        let mut disconnected = fixture(true);
        disconnected.devices.get_mut(MAX).unwrap().connected = false;
        state.replace(disconnected);
        assert!(action.settled(&state.snapshot));
        state.finish(action);
        assert_eq!(row(&state, MAX).detail, "Not connected");
        let action = state.begin(POWER).unwrap();
        action.execute(&bus).unwrap();
        assert_eq!(
            bus.calls.into_inner(),
            [
                Call::Connect(MAX.into(), false),
                Call::Power("/org/bluez/hci0".into(), false),
            ]
        );
        state.replace(fixture(false));
        assert!(action.settled(&state.snapshot));
        state.finish(action);
        assert_eq!(row(&state, POWER).detail, "Off");
    }

    #[test]
    fn failed_connection_stays_visible_and_can_be_retried() {
        let mut state = State::default();
        state.replace(fixture(true));
        let action = state.begin(PRO).unwrap();
        let bus = FakeBus {
            fail_connect: true,
            ..FakeBus::default()
        };
        assert_eq!(action.execute(&bus), Err("timed out"));
        assert!(!action.settled(&state.snapshot));
        state.finish(action);
        assert_eq!(row(&state, PRO).detail, "Failed to connect");
        state.begin(PRO).unwrap();
        assert_eq!(row(&state, PRO).detail, "Connecting…");
    }
}
