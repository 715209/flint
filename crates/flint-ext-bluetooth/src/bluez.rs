use std::collections::HashMap;
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator, connection::Builder};
use zbus::fdo::ManagedObjects;
use zbus::message::{Message, Type};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Error, MatchRule, Result};

use crate::{Commands, Device, Snapshot};

const BLUEZ: &str = "org.bluez";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const BATTERY: &str = "org.bluez.Battery1";
const HCI0: &str = "/org/bluez/hci0";

type Properties = HashMap<String, OwnedValue>;

fn property<'a, T: TryFrom<&'a OwnedValue>>(props: &'a Properties, name: &str) -> Option<T> {
    T::try_from(props.get(name)?).ok()
}

fn snapshot(objects: &ManagedObjects) -> Snapshot {
    let Some((adapter, props)) = objects
        .iter()
        .filter_map(|(path, interfaces)| Some((path.as_str(), interfaces.get(ADAPTER)?)))
        .min_by_key(|(path, _)| (*path != HCI0, *path))
    else {
        return Snapshot::default();
    };

    let prefix = format!("{adapter}/");
    let devices = objects
        .iter()
        .filter_map(|(path, interfaces)| {
            let path = path.as_str();
            let props = interfaces.get(DEVICE)?;
            if !path.starts_with(&prefix) {
                return None;
            }
            let paired = property::<bool>(props, "Paired").unwrap_or(false);
            let name = property::<&str>(props, "Name").filter(|name| !name.is_empty());
            // A found device that does not say what it is cannot be told from the rest.
            if !paired && name.is_none() {
                return None;
            }
            let title = property::<&str>(props, "Alias")
                .filter(|alias| !alias.is_empty())
                .or(name)
                .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
            let icon = match property::<&str>(props, "Icon") {
                Some("audio-card" | "audio-headphones" | "audio-headset") => "audio-headphones",
                Some("input-mouse") => "input-mouse",
                Some("input-keyboard") => "input-keyboard",
                Some("phone") => "phone",
                _ => "bluetooth",
            };
            let battery = interfaces
                .get(BATTERY)
                .and_then(|props| property(props, "Percentage"));
            Some((
                path.to_owned(),
                Device {
                    title: title.to_owned(),
                    paired,
                    connected: property(props, "Connected").unwrap_or(false),
                    icon,
                    battery,
                },
            ))
        })
        .collect();

    Snapshot {
        adapter: Some(adapter.to_owned()),
        powered: property(props, "Powered").unwrap_or(false),
        scanning: property(props, "Discovering").unwrap_or(false),
        devices,
    }
}

fn read_snapshot(bus: &Connection) -> Result<Snapshot> {
    match bus.call_method(
        Some(BLUEZ),
        "/",
        Some(OBJECT_MANAGER),
        "GetManagedObjects",
        &(),
    ) {
        Ok(reply) => Ok(snapshot(&reply.body().deserialize()?)),
        Err(Error::MethodError(name, _, _))
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
            ) =>
        {
            Ok(Snapshot::default())
        }
        Err(error) => Err(error),
    }
}

fn relevant_signal(signal: &Message) -> bool {
    if signal.message_type() != Type::Signal {
        return false;
    }
    let header = signal.header();
    match (
        header.interface().map(|name| name.as_str()),
        header.member().map(|name| name.as_str()),
    ) {
        (Some(OBJECT_MANAGER), Some("InterfacesAdded" | "InterfacesRemoved"))
        | (Some(DBUS), Some("NameOwnerChanged")) => true,
        (Some(PROPERTIES), Some("PropertiesChanged")) => {
            let body = signal.body();
            let Ok((interface, changed, invalidated)) =
                body.deserialize::<(&str, Properties, Vec<&str>)>()
            else {
                return false;
            };
            let names: &[&str] = match interface {
                ADAPTER => &["Powered", "Discovering"],
                DEVICE => &["Alias", "Name", "Paired", "Connected", "Icon"],
                BATTERY => &["Percentage"],
                _ => return false,
            };
            names
                .iter()
                .any(|name| changed.contains_key(*name) || invalidated.contains(name))
        }
        _ => false,
    }
}

pub(crate) fn watch(publish: impl Fn(Snapshot)) -> Result<()> {
    let signals = Builder::system()?
        .method_timeout(Duration::from_secs(2))
        .build()?;
    let reader = Builder::system()?
        .method_timeout(Duration::from_secs(2))
        .build()?;
    let messages = MessageIterator::from(&signals);
    let dbus = zbus::blocking::fdo::DBusProxy::new(&signals)?;
    for rule in [
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BLUEZ)?
            .interface(PROPERTIES)?
            .member("PropertiesChanged")?
            .build(),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BLUEZ)?
            .interface(OBJECT_MANAGER)?
            .build(),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS)?
            .interface(DBUS)?
            .member("NameOwnerChanged")?
            .add_arg(BLUEZ)?
            .build(),
    ] {
        dbus.add_match_rule(rule)?;
    }

    let refresh = || match read_snapshot(&reader) {
        Ok(snapshot) => publish(snapshot),
        Err(error) => eprintln!("flint-ext-bluetooth: cannot read BlueZ state: {error}"),
    };
    // Subscribe first so changes during the initial snapshot also trigger a refresh.
    refresh();
    for message in messages {
        if relevant_signal(&message?) {
            refresh();
        }
    }
    Ok(())
}

pub(crate) fn command_bus() -> Result<Connection> {
    Builder::system()?
        .method_timeout(Duration::from_secs(15))
        .build()
}

impl Commands for Connection {
    type Error = Error;

    fn set_power(&self, adapter: &str, powered: bool) -> Result<()> {
        self.call_method(
            Some(BLUEZ),
            adapter,
            Some(PROPERTIES),
            "Set",
            &(ADAPTER, "Powered", Value::Bool(powered)),
        )?;
        Ok(())
    }

    fn set_connected(&self, device: &str, connected: bool) -> Result<()> {
        let method = if connected { "Connect" } else { "Disconnect" };
        self.call_method(Some(BLUEZ), device, Some(DEVICE), method, &())?;
        Ok(())
    }

    fn pair(&self, device: &str) -> Result<()> {
        self.call_method(Some(BLUEZ), device, Some(DEVICE), "Pair", &())?;
        self.call_method(
            Some(BLUEZ),
            device,
            Some(PROPERTIES),
            "Set",
            &(DEVICE, "Trusted", Value::Bool(true)),
        )?;
        Ok(())
    }

    fn remove_device(&self, adapter: &str, device: &str) -> Result<()> {
        let device = ObjectPath::try_from(device).map_err(zbus::Error::from)?;
        self.call_method(
            Some(BLUEZ),
            adapter,
            Some(ADAPTER),
            "RemoveDevice",
            &(device,),
        )?;
        Ok(())
    }
}

/// Looks for new devices for `duration`. BlueZ stops looking when the connection that
/// asked goes away, so this holds it until then.
pub(crate) fn scan(adapter: &str, duration: Duration) -> Result<()> {
    let bus = command_bus()?;
    bus.set_power(adapter, true)?;
    bus.call_method(Some(BLUEZ), adapter, Some(ADAPTER), "StartDiscovery", &())?;
    std::thread::sleep(duration);
    bus.call_method(Some(BLUEZ), adapter, Some(ADAPTER), "StopDiscovery", &())?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use zbus::names::OwnedInterfaceName;
    use zbus::zvariant::{OwnedObjectPath, Str};

    use super::*;

    const HCI1: &str = "/org/bluez/hci1";
    pub(crate) const MAX: &str = "/org/bluez/hci0/dev_02_00_00_00_00_01";
    pub(crate) const PRO: &str = "/org/bluez/hci0/dev_02_00_00_00_00_02";
    pub(crate) const MOUSE: &str = "/org/bluez/hci0/dev_02_00_00_00_00_03";
    const SPEAKER: &str = "/org/bluez/hci0/dev_02_00_00_00_00_04";

    fn props<const N: usize>(values: [(&str, OwnedValue); N]) -> Properties {
        HashMap::from_iter(values.map(|(name, value)| (name.into(), value)))
    }

    fn text(value: &'static str) -> OwnedValue {
        Str::from(value).into()
    }

    fn managed_objects(powered: bool) -> ManagedObjects {
        let mut objects = ManagedObjects::new();
        let mut add = |path, interface: &'static str, props| {
            objects
                .entry(OwnedObjectPath::try_from(path).unwrap())
                .or_default()
                .insert(OwnedInterfaceName::try_from(interface).unwrap(), props);
        };
        add(HCI0, ADAPTER, props([("Powered", powered.into())]));
        add(HCI1, ADAPTER, props([("Powered", true.into())]));
        add(
            MAX,
            DEVICE,
            props([
                ("Alias", text("Brian's AirPods Max")),
                ("Name", text("AirPods Max")),
                ("Icon", text("audio-headset")),
                ("Paired", true.into()),
                ("Connected", powered.into()),
            ]),
        );
        add(MAX, BATTERY, props([("Percentage", 80u8.into())]));
        add(
            PRO,
            DEVICE,
            props([
                ("Name", text("Brian's AirPods Pro")),
                ("Paired", true.into()),
                ("Connected", false.into()),
            ]),
        );
        add(PRO, BATTERY, props([("Percentage", 30u8.into())]));
        add(
            MOUSE,
            DEVICE,
            props([
                ("Alias", text("MX Master 3S")),
                ("Icon", text("input-mouse")),
                ("Paired", true.into()),
                ("Connected", powered.into()),
            ]),
        );
        add(SPEAKER, DEVICE, props([("Paired", false.into())]));
        add(
            "/org/bluez/hci1/dev_02_00_00_00_00_05",
            DEVICE,
            props([("Paired", true.into())]),
        );
        objects
    }

    pub(crate) fn fixture(powered: bool) -> Snapshot {
        snapshot(&managed_objects(powered))
    }

    #[test]
    fn parse_managed_objects_reply() {
        let method = Message::method_call("/", "GetManagedObjects")
            .unwrap()
            .build(&())
            .unwrap();
        let reply = Message::method_return(&method.header())
            .unwrap()
            .build(&managed_objects(true))
            .unwrap();
        let decoded = snapshot(&reply.body().deserialize().unwrap());
        assert_eq!(decoded.adapter.as_deref(), Some(HCI0));
        assert!(decoded.powered);
        assert_eq!(decoded.devices.len(), 3);
        assert_eq!(
            decoded.devices[MAX],
            Device {
                title: "Brian's AirPods Max".into(),
                paired: true,
                connected: true,
                icon: "audio-headphones",
                battery: Some(80),
            }
        );
        assert_eq!(
            decoded.devices[PRO],
            Device {
                title: "Brian's AirPods Pro".into(),
                paired: true,
                connected: false,
                icon: "bluetooth",
                battery: Some(30),
            }
        );
        assert_eq!(decoded.devices[MOUSE].battery, None);
    }

    #[test]
    fn identifies_row_affecting_signals() {
        let changed = |interface, properties: Properties, invalidated: Vec<&str>| {
            Message::signal(MAX, PROPERTIES, "PropertiesChanged")
                .unwrap()
                .build(&(interface, properties, invalidated))
                .unwrap()
        };
        assert!(relevant_signal(&changed(
            DEVICE,
            props([("Connected", true.into())]),
            vec![]
        )));
        assert!(relevant_signal(&changed(
            BATTERY,
            props([]),
            vec!["Percentage"]
        )));
        assert!(!relevant_signal(&changed(
            DEVICE,
            props([("RSSI", (-60i16).into())]),
            vec![]
        )));
        let removed = Message::signal("/", OBJECT_MANAGER, "InterfacesRemoved")
            .unwrap()
            .build(&(OwnedObjectPath::try_from(MAX).unwrap(), vec![DEVICE]))
            .unwrap();
        assert!(relevant_signal(&removed));
    }
}
