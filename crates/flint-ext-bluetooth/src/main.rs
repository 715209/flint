mod bluez;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use flint_extension::{Action, Effect, Extension, Handle, Item, Value, run};

const POWER: &str = "power";
const TOGGLE: &str = "toggle";
const FORGET: &str = "forget";
const SCAN: &str = "scan";
const SCAN_TIME: Duration = Duration::from_secs(30);
/// Between the action and the device in the key of a row inside a device.
const CHILD: char = '@';
const SETTLE_TIMEOUT: Duration = Duration::from_secs(1);
/// Forget runs only when it is chosen a second time, inside this window after the first.
const FORGET_DELAY: Duration = Duration::from_millis(300);
const FORGET_WINDOW: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
struct Device {
    title: String,
    paired: bool,
    connected: bool,
    icon: &'static str,
    battery: Option<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Snapshot {
    adapter: Option<String>,
    powered: bool,
    /// The adapter is looking for new devices.
    scanning: bool,
    devices: HashMap<String, Device>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Operation {
    adapter: String,
    key: String,
    target: bool,
    power_on_first: bool,
    forget: bool,
    /// Pair and trust the device before connecting.
    pair: bool,
}

impl Operation {
    fn settled(&self, snapshot: &Snapshot) -> bool {
        if self.forget {
            !snapshot.devices.contains_key(&self.key)
        } else if self.key == POWER {
            snapshot.adapter.as_deref() == Some(&self.adapter) && snapshot.powered == self.target
        } else {
            snapshot.devices.get(&self.key).is_some_and(|d| d.connected) == self.target
        }
    }

    fn execute<B: Commands>(&self, bus: &B) -> Result<(), B::Error> {
        if self.forget {
            return bus.remove_device(&self.adapter, &self.key);
        }
        if self.key == POWER {
            return bus.set_power(&self.adapter, self.target);
        }
        if self.power_on_first {
            bus.set_power(&self.adapter, true)?;
        }
        if self.pair {
            bus.pair(&self.key)?;
        }
        bus.set_connected(&self.key, self.target)
    }
}

trait Commands {
    type Error;

    fn set_power(&self, adapter: &str, powered: bool) -> Result<(), Self::Error>;
    fn set_connected(&self, device: &str, connected: bool) -> Result<(), Self::Error>;
    fn pair(&self, device: &str) -> Result<(), Self::Error>;
    fn remove_device(&self, adapter: &str, device: &str) -> Result<(), Self::Error>;
}

enum Forget {
    Ignored,
    Armed,
    Run(Operation),
}

#[derive(Default)]
struct State {
    snapshot: Snapshot,
    pending: Option<Operation>,
    failed: HashSet<String>,
    /// The device whose Forget was chosen once, and when.
    forget_armed: Option<(String, Instant)>,
    last_query: Option<(String, bool)>,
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

    fn begin(&mut self, key: &str) -> Option<Operation> {
        self.forget_armed = None;
        if self.pending.is_some() {
            return None;
        }
        let adapter = self.snapshot.adapter.clone()?;
        let target = if key == POWER {
            !self.snapshot.powered
        } else {
            !self.snapshot.devices.get(key)?.connected
        };
        let action = Operation {
            adapter,
            key: key.to_owned(),
            target,
            power_on_first: key != POWER && target && !self.snapshot.powered,
            forget: false,
            pair: self
                .snapshot
                .devices
                .get(key)
                .is_some_and(|device| !device.paired),
        };
        self.failed.remove(key);
        self.pending = Some(action.clone());
        Some(action)
    }

    /// The first call for a device only arms; a second one inside the window removes it.
    fn forget(&mut self, key: &str, now: Instant) -> Forget {
        if self.pending.is_some() || !self.snapshot.devices.contains_key(key) {
            self.forget_armed = None;
            return Forget::Ignored;
        }
        let Some(adapter) = self.snapshot.adapter.clone() else {
            return Forget::Ignored;
        };
        let armed_for = self
            .forget_armed
            .as_ref()
            .filter(|(armed, _)| armed == key)
            .map(|(_, at)| now.duration_since(*at));
        match armed_for {
            Some(elapsed) if elapsed < FORGET_DELAY => Forget::Ignored,
            Some(elapsed) if elapsed <= FORGET_WINDOW => {
                self.forget_armed = None;
                let action = Operation {
                    adapter,
                    key: key.to_owned(),
                    target: false,
                    power_on_first: false,
                    forget: true,
                    pair: false,
                };
                self.pending = Some(action.clone());
                Forget::Run(action)
            }
            _ => {
                self.forget_armed = Some((key.to_owned(), now));
                Forget::Armed
            }
        }
    }

    /// Drops an armed Forget once its window has passed.
    fn expire_forget(&mut self, now: Instant) -> bool {
        let expired = self
            .forget_armed
            .as_ref()
            .is_some_and(|(_, at)| now.duration_since(*at) > FORGET_WINDOW);
        if expired {
            self.forget_armed = None;
        }
        expired
    }

    fn query_changed(&mut self, query: &str, mode: bool) {
        if self
            .last_query
            .as_ref()
            .is_some_and(|(last, last_mode)| last != query || *last_mode != mode)
        {
            self.forget_armed = None;
        }
        self.last_query = Some((query.to_owned(), mode));
    }

    fn finish(&mut self, action: Operation) {
        if action.key != POWER
            && !action.forget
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
            let scanning = on && self.snapshot.scanning;
            let mut power = Item::new(POWER, "Bluetooth")
                .detail(match (on, scanning) {
                    (true, true) => "On · Looking for new devices…",
                    (true, false) => "On",
                    (false, _) => "Off",
                })
                .add_action(Action::new(TOGGLE, if on { "Turn off" } else { "Turn on" }))
                .icon("bluetooth");
            if !scanning {
                power = power.add_action(Action::new(SCAN, "Scan for New Devices"));
            }
            rows.push(power);
        }
        // Devices that were only found show in the Bluetooth mode, below the known ones.
        let mut devices: Vec<_> = self
            .snapshot
            .devices
            .iter()
            .filter(|(_, device)| mode || device.paired)
            .collect();
        devices.sort_by_cached_key(|(path, device)| {
            (
                !device.connected,
                !device.paired,
                device.title.to_lowercase(),
                *path,
            )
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
        let armed = pending.is_none()
            && self
                .forget_armed
                .as_ref()
                .is_some_and(|(armed, _)| armed == path);
        let detail = match pending {
            Some(action) if action.forget => "Forgetting…".into(),
            Some(action) if action.pair => "Pairing…".into(),
            Some(action) if action.target => "Connecting…".into(),
            Some(_) => "Disconnecting…".into(),
            None if armed => "Choose Forget again to remove this device".into(),
            None if device.connected => device.battery.map_or_else(
                || "Connected".into(),
                |battery| format!("Connected · {battery}%"),
            ),
            None if self.failed.contains(path) && !device.paired => "Failed to pair".into(),
            None if self.failed.contains(path) => "Failed to connect".into(),
            None if !device.paired => "New device".into(),
            None => "Not connected".into(),
        };
        if !device.paired {
            return Item::new(path, &device.title)
                .detail(&detail)
                .add_action(Action::new(TOGGLE, "Pair"))
                .icon(device.icon);
        }
        let disconnect = pending.map_or(device.connected, |action| !action.target);
        let toggle = if disconnect { "Disconnect" } else { "Connect" };
        let forget = if armed {
            "Confirm forget"
        } else {
            "Forget device"
        };
        Item::new(path, &device.title)
            .detail(&detail)
            .add_action(Action::new(TOGGLE, toggle))
            .add_action(Action::new(FORGET, forget))
            .icon(device.icon)
            .child(
                Item::new(child_key(TOGGLE, path), toggle)
                    .detail(&detail)
                    .add_action(Action::new(TOGGLE, toggle))
                    .icon(device.icon),
            )
            .child(
                // The title stays put while the action asks again, so a filter keeps the row.
                Item::new(child_key(FORGET, path), "Forget device")
                    .detail(if armed {
                        detail.as_str()
                    } else {
                        "Removes the pairing"
                    })
                    .add_action(Action::new(FORGET, forget))
                    .icon("edit-delete"),
            )
    }
}

/// The key of the row inside a device that runs `action` on it.
fn child_key(action: &str, device: &str) -> String {
    format!("{action}{CHILD}{device}")
}

/// The device a row belongs to: the device's own row, or one inside it.
fn device_key(key: &str) -> &str {
    key.split_once(CHILD).map_or(key, |(_, device)| device)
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

    fn act(&self, action: Operation, handle: Handle) {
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
        let mut state = self.shared.state.lock().unwrap();
        state.query_changed(query, mode);
        state.rows(query, mode)
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        let key = device_key(key);
        let Some(handle) = self.handle.clone() else {
            return Effect::Stay;
        };
        let shared = Arc::clone(&self.shared);
        let mut state = self.shared.state.lock().unwrap();
        let operation = match action {
            TOGGLE => state.begin(key),
            SCAN => {
                if let (false, Some(adapter)) =
                    (state.snapshot.scanning, state.snapshot.adapter.clone())
                {
                    thread::spawn(move || {
                        if let Err(error) = bluez::scan(&adapter, SCAN_TIME) {
                            eprintln!("flint-ext-bluetooth: scan failed: {error}");
                        }
                    });
                }
                return Effect::Stay;
            }
            FORGET if key != POWER => match state.forget(key, Instant::now()) {
                Forget::Run(operation) => Some(operation),
                Forget::Armed => {
                    thread::spawn(move || {
                        thread::sleep(FORGET_WINDOW + Duration::from_millis(50));
                        if shared.state.lock().unwrap().expire_forget(Instant::now()) {
                            handle.changed();
                        }
                    });
                    return Effect::Stay;
                }
                Forget::Ignored => None,
            },
            _ => None,
        };
        drop(state);
        if let Some(operation) = operation {
            thread::spawn(move || shared.act(operation, handle));
        }
        Effect::Stay
    }

    fn shown(&mut self) {
        self.shared.state.lock().unwrap().forget_armed = None;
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
        Remove(String, String),
        Pair(String),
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

        fn pair(&self, device: &str) -> Result<(), Self::Error> {
            self.calls.borrow_mut().push(Call::Pair(device.into()));
            Ok(())
        }

        fn remove_device(&self, adapter: &str, device: &str) -> Result<(), Self::Error> {
            self.calls
                .borrow_mut()
                .push(Call::Remove(adapter.into(), device.into()));
            Ok(())
        }
    }

    fn labels(row: &Item) -> Vec<(&str, &str)> {
        row.actions
            .iter()
            .map(|action| (action.id.as_str(), action.label.as_str()))
            .collect()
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
            .map(|r| (r.key.as_str(), r.detail.as_str(), labels(r)))
            .collect();
        let forget = (FORGET, "Forget device");
        assert_eq!(
            summary,
            [
                (
                    POWER,
                    "On",
                    vec![(TOGGLE, "Turn off"), (SCAN, "Scan for New Devices")]
                ),
                (MAX, "Connected · 80%", vec![(TOGGLE, "Disconnect"), forget]),
                (MOUSE, "Connected", vec![(TOGGLE, "Disconnect"), forget]),
                (PRO, "Not connected", vec![(TOGGLE, "Connect"), forget]),
            ]
        );
        assert!(rows.iter().all(|r| r.action.is_none() && !r.confirm));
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
    fn found_devices_show_in_the_mode_and_pair_before_connecting() {
        const NEW: &str = "/org/bluez/hci0/dev_02_00_00_00_00_09";
        let mut snapshot = fixture(true);
        snapshot.scanning = true;
        snapshot.devices.insert(
            NEW.into(),
            Device {
                title: "Buds".into(),
                paired: false,
                connected: false,
                icon: "bluetooth",
                battery: None,
            },
        );
        let mut state = State::default();
        state.replace(snapshot);

        let power = row(&state, POWER);
        assert_eq!(power.detail, "On · Looking for new devices…");
        assert_eq!(labels(&power), [(TOGGLE, "Turn off")]);
        let rows = state.rows("", true);
        let found = rows.last().unwrap();
        assert_eq!(
            (found.key.as_str(), found.detail.as_str()),
            (NEW, "New device")
        );
        assert_eq!(labels(found), [(TOGGLE, "Pair")]);
        assert!(found.children.is_empty());
        assert!(state.rows("buds", false).iter().all(|row| row.key != NEW));

        let operation = state.begin(NEW).unwrap();
        assert_eq!(row(&state, NEW).detail, "Pairing…");
        let bus = FakeBus::default();
        operation.execute(&bus).unwrap();
        assert_eq!(
            bus.calls.into_inner(),
            [Call::Pair(NEW.into()), Call::Connect(NEW.into(), true)]
        );
        state.finish(operation);
        assert_eq!(row(&state, NEW).detail, "Failed to pair");
    }

    #[test]
    fn a_device_lists_its_actions_as_rows_inside_it() {
        let mut state = State::default();
        state.replace(fixture(true));
        assert!(row(&state, POWER).children.is_empty());
        let inside: Vec<_> = row(&state, MAX)
            .children
            .iter()
            .map(|r| (r.key.clone(), r.title.clone(), r.detail.clone()))
            .collect();
        assert_eq!(
            inside,
            [
                (
                    format!("toggle@{MAX}"),
                    "Disconnect".into(),
                    "Connected · 80%".into()
                ),
                (
                    format!("forget@{MAX}"),
                    "Forget device".into(),
                    "Removes the pairing".into()
                ),
            ]
        );
        for child in row(&state, MAX).children {
            assert_eq!(
                labels(&child),
                [(child.actions[0].id.as_str(), &*child.title)]
            );
            assert_eq!(device_key(&child.key), MAX);
        }
        assert_eq!(device_key(MAX), MAX);
        assert_eq!(device_key(POWER), POWER);

        assert!(matches!(state.forget(MAX, Instant::now()), Forget::Armed));
        let forget = &row(&state, MAX).children[1];
        assert_eq!(forget.title, "Forget device");
        assert_eq!(labels(forget), [(FORGET, "Confirm forget")]);
        assert_eq!(forget.detail, "Choose Forget again to remove this device");
    }

    #[test]
    fn connect_powers_on_first_and_waits_for_live_state() {
        let mut state = State::default();
        state.replace(fixture(false));
        assert_eq!(labels(&row(&state, POWER))[0], (TOGGLE, "Turn on"));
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

    #[test]
    fn forget_needs_a_second_choice_inside_the_window() {
        let mut state = State::default();
        state.replace(fixture(true));
        let start = Instant::now();
        let after = |millis| start + Duration::from_millis(millis);

        assert!(matches!(state.forget(POWER, start), Forget::Ignored));
        assert!(matches!(
            state.forget("/org/bluez/gone", start),
            Forget::Ignored
        ));
        assert!(matches!(state.forget(PRO, start), Forget::Armed));
        assert_eq!(
            row(&state, PRO).detail,
            "Choose Forget again to remove this device"
        );
        assert_eq!(
            labels(&row(&state, PRO)),
            [(TOGGLE, "Connect"), (FORGET, "Confirm forget")]
        );
        assert_eq!(labels(&row(&state, MAX))[1], (FORGET, "Forget device"));

        // A repeated key press right after the first one does not confirm.
        assert!(matches!(state.forget(PRO, after(299)), Forget::Ignored));
        // Too late: this arms again instead of removing.
        assert!(!state.expire_forget(after(10_000)));
        assert!(matches!(state.forget(PRO, after(10_001)), Forget::Armed));
        assert!(state.expire_forget(after(20_002)));
        assert_eq!(row(&state, PRO).detail, "Not connected");
        // Another device, another query, or Enter each drop the armed state.
        assert!(matches!(state.forget(PRO, after(21_000)), Forget::Armed));
        assert!(matches!(state.forget(MAX, after(22_000)), Forget::Armed));
        assert!(matches!(state.forget(PRO, after(23_000)), Forget::Armed));
        state.query_changed("", true);
        state.query_changed("", true);
        assert!(state.forget_armed.is_some());
        state.query_changed("air", true);
        assert!(matches!(state.forget(PRO, after(24_000)), Forget::Armed));
        let toggle = state.begin(MOUSE).unwrap();
        assert!(state.forget_armed.is_none());
        assert!(matches!(state.forget(PRO, after(25_000)), Forget::Ignored));
        state.finish(toggle);

        assert!(matches!(state.forget(PRO, after(26_000)), Forget::Armed));
        let Forget::Run(operation) = state.forget(PRO, after(27_000)) else {
            panic!("the second choice should remove the device");
        };
        assert_eq!(row(&state, PRO).detail, "Forgetting…");
        assert!(state.begin(PRO).is_none());
        let bus = FakeBus::default();
        operation.execute(&bus).unwrap();
        assert_eq!(
            bus.calls.into_inner(),
            [Call::Remove("/org/bluez/hci0".into(), PRO.into())]
        );
        assert!(!operation.settled(&state.snapshot));
        let mut removed = fixture(true);
        removed.devices.remove(PRO);
        state.replace(removed);
        assert!(operation.settled(&state.snapshot));
        state.finish(operation);
        assert!(state.pending.is_none() && state.failed.is_empty());
        assert!(state.rows("", true).iter().all(|row| row.key != PRO));
    }
}
