//! Whether the desktop asks for a dark or a light look, as the settings portal reports it.

use std::sync::atomic::{AtomicU8, Ordering};

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

use crate::config::ThemeMode;

const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

/// The portal's `color-scheme` value: 0 no preference, 1 dark, 2 light.
static SCHEME: AtomicU8 = AtomicU8::new(0);

/// What the desktop prefers, if it says.
pub fn preferred() -> Option<ThemeMode> {
    scheme_theme(SCHEME.load(Ordering::Relaxed))
}

fn scheme_theme(scheme: u8) -> Option<ThemeMode> {
    match scheme {
        1 => Some(ThemeMode::Dark),
        2 => Some(ThemeMode::Light),
        _ => None,
    }
}

/// Follows the preference from a background thread for as long as the daemon runs.
pub fn watch() {
    std::thread::spawn(|| {
        if let Err(error) = follow() {
            eprintln!("flint: cannot follow the system color scheme: {error}");
        }
    });
}

fn follow() -> zbus::Result<()> {
    let connection = Connection::session()?;
    let settings = Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )?;
    // Subscribed before the first read so a change in between is not missed.
    let changes = settings.receive_signal("SettingChanged")?;
    let value: OwnedValue = settings
        .call("ReadOne", &(NAMESPACE, KEY))
        // Portals before version 2 only have `Read`.
        .or_else(|_| settings.call("Read", &(NAMESPACE, KEY)))?;
    store(&value);
    for change in changes {
        let body = change.body();
        if let Ok((namespace, key, value)) = body.deserialize::<(&str, &str, Value<'_>)>()
            && namespace == NAMESPACE
            && key == KEY
        {
            store(&value);
        }
    }
    Ok(())
}

fn store(value: &Value<'_>) {
    if let Some(scheme) = scheme(value) {
        SCHEME.store(scheme, Ordering::Relaxed);
    }
}

/// `Read` wraps the number in one more variant than `ReadOne` does.
fn scheme(value: &Value<'_>) -> Option<u8> {
    match value {
        Value::U32(scheme) => u8::try_from(*scheme).ok(),
        Value::Value(inner) => scheme(inner),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_scheme_through_nested_variants() {
        assert_eq!(scheme(&Value::U32(2)), Some(2));
        assert_eq!(scheme(&Value::Value(Box::new(Value::U32(1)))), Some(1));
        assert_eq!(scheme(&Value::Str("dark".into())), None);
    }

    #[test]
    fn no_preference_is_not_a_theme() {
        assert_eq!(scheme_theme(0), None);
        assert_eq!(scheme_theme(1), Some(ThemeMode::Dark));
        assert_eq!(scheme_theme(2), Some(ThemeMode::Light));
    }
}
