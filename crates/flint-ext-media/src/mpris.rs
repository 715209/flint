use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::Duration;

use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator, connection::Builder, fdo::DBusProxy};
use zbus::message::{Message, Type};
use zbus::zvariant::{OwnedValue, Value};

use super::{Command, MprisBackend, Playback, Player, Request};

const NAMESPACE: &str = "org.mpris.MediaPlayer2";
const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const FIELDS: [&str; 4] = ["Metadata", "PlaybackStatus", "Shuffle", "Volume"];

type Properties = HashMap<String, OwnedValue>;

pub(super) struct SessionBus {
    connection: Connection,
    update_pending: Arc<AtomicBool>,
}

impl SessionBus {
    pub(super) fn connect(sender: mpsc::Sender<Request>) -> zbus::Result<Self> {
        let connection = Builder::session()?
            .method_timeout(Duration::from_secs(1))
            .build()?;
        let messages = MessageIterator::from(&connection);
        let daemon = DBusProxy::new(&connection)?;
        let changes = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(PATH)?
            .interface(PROPERTIES)?
            .member("PropertiesChanged")?
            .arg(0, PLAYER)?
            .build();
        let owners = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.DBus")?
            .path("/org/freedesktop/DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg0ns(NAMESPACE)?
            .build();
        daemon.add_match_rule(changes.clone())?;
        daemon.add_match_rule(owners.clone())?;

        let update_pending = Arc::new(AtomicBool::new(false));
        let pending = Arc::clone(&update_pending);
        thread::spawn(move || {
            for message in messages {
                let Ok(message) = message else {
                    break;
                };
                if is_update(&message, &changes, &owners)
                    && !pending.swap(true, Ordering::Relaxed)
                    && sender.send(Request::BusUpdate).is_err()
                {
                    return;
                }
            }
            let _ = sender.send(Request::Disconnected);
        });
        Ok(Self {
            connection,
            update_pending,
        })
    }

    pub(super) fn consume_update(&self) {
        self.update_pending.store(false, Ordering::Relaxed);
    }

    fn playback(&self, destination: &str) -> zbus::Result<Playback> {
        let reply = self.connection.call_method(
            Some(destination),
            PATH,
            Some(PROPERTIES),
            "GetAll",
            &(PLAYER,),
        )?;
        Ok(parse_metadata(reply.body().deserialize()?))
    }

    fn toggle_shuffle(&self, destination: &str) -> zbus::Result<()> {
        let reply = self.connection.call_method(
            Some(destination),
            PATH,
            Some(PROPERTIES),
            "Get",
            &(PLAYER, "Shuffle"),
        )?;
        let value: OwnedValue = reply.body().deserialize()?;
        let shuffle = bool::try_from(value)?;
        self.connection.call_method(
            Some(destination),
            PATH,
            Some(PROPERTIES),
            "Set",
            &(PLAYER, "Shuffle", Value::from(!shuffle)),
        )?;
        Ok(())
    }
}

impl MprisBackend for SessionBus {
    fn players(&self) -> Vec<Player> {
        let Ok(daemon) = DBusProxy::new(&self.connection) else {
            return vec![];
        };
        let Ok(names) = daemon.list_names() else {
            return vec![];
        };
        let mut names = names
            .iter()
            .filter_map(|name| player_id(name.as_str()).map(|id| (id, name.as_str())))
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
            .into_iter()
            .filter_map(|(name, destination)| {
                Some(Player {
                    name: name.to_owned(),
                    playback: self.playback(destination).ok()?,
                })
            })
            .collect()
    }

    fn command(&self, name: &str, command: Command) {
        let destination = format!("{PREFIX}{name}");
        let method = match command {
            Command::Play => "Play",
            Command::Pause => "Pause",
            Command::PlayPause => "PlayPause",
            Command::Next => "Next",
            Command::Previous => "Previous",
            Command::Stop => "Stop",
            Command::Shuffle => {
                let _ = self.toggle_shuffle(&destination);
                return;
            }
            Command::Switch => return,
        };
        let _ = self.connection.call_method(
            Some(destination.as_str()),
            PATH,
            Some(PLAYER),
            method,
            &(),
        );
    }
}

fn player_id(name: &str) -> Option<&str> {
    let id = name.strip_prefix(PREFIX)?;
    (!id.is_empty() && id != "playerctld" && !id.starts_with("playerctld.")).then_some(id)
}

fn is_update(message: &Message, properties: &MatchRule<'_>, owners: &MatchRule<'_>) -> bool {
    if properties.matches(message).unwrap_or(false) {
        let body = message.body();
        let Ok((_, changed, invalidated)) = body.deserialize::<(&str, Properties, Vec<&str>)>()
        else {
            return false;
        };
        return FIELDS
            .iter()
            .any(|field| changed.contains_key(*field) || invalidated.contains(field));
    }
    owners.matches(message).unwrap_or(false)
        && message
            .body()
            .deserialize::<(&str, &str, &str)>()
            .is_ok_and(|(name, _, _)| player_id(name).is_some())
}

fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn text(properties: &Properties, key: &str) -> String {
    properties
        .get(key)
        .and_then(|value| <&str>::try_from(value).ok())
        .map(normalized)
        .unwrap_or_default()
}

fn parse_metadata(mut properties: Properties) -> Playback {
    let mut metadata = properties
        .remove("Metadata")
        .and_then(|value| Properties::try_from(value).ok())
        .unwrap_or_default();
    let artist = metadata
        .remove("xesam:artist")
        .and_then(|value| Vec::<String>::try_from(value).ok())
        .map(|artists| normalized(&artists.join(", ")))
        .unwrap_or_default();
    Playback {
        title: text(&metadata, "xesam:title"),
        artist,
        album: text(&metadata, "xesam:album"),
        status: text(&properties, "PlaybackStatus"),
        shuffle: properties
            .get("Shuffle")
            .and_then(|value| bool::try_from(value).ok()),
        volume: properties
            .get("Volume")
            .and_then(|value| f64::try_from(value).ok())
            .filter(|value| value.is_finite()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    #[test]
    fn parses_typed_metadata_with_unicode_and_multiple_artists() {
        let metadata = HashMap::from([
            ("xesam:title".to_owned(), owned("Café\nMix")),
            ("xesam:artist".to_owned(), owned(vec!["Björk", "Arca"])),
            ("xesam:album".to_owned(), owned("Album")),
        ]);
        assert_eq!(
            parse_metadata(HashMap::from([
                ("Metadata".into(), metadata.into()),
                ("PlaybackStatus".into(), owned("Playing")),
                ("Shuffle".into(), owned(true)),
                ("Volume".into(), owned(0.6_f64)),
            ])),
            Playback {
                title: "Café Mix".into(),
                artist: "Björk, Arca".into(),
                album: "Album".into(),
                status: "Playing".into(),
                shuffle: Some(true),
                volume: Some(0.6),
            }
        );
    }

    #[test]
    fn accepts_missing_properties_and_ignores_wrong_types() {
        assert_eq!(parse_metadata(Properties::new()), Playback::default());
        assert_eq!(
            parse_metadata(HashMap::from([
                ("Metadata".into(), owned("invalid")),
                ("PlaybackStatus".into(), owned("Paused")),
                ("Shuffle".into(), owned(false)),
                ("Volume".into(), owned("unknown")),
            ])),
            Playback {
                status: "Paused".into(),
                shuffle: Some(false),
                ..Default::default()
            }
        );
    }

    #[test]
    fn only_lists_mpris_players_and_ignores_playerctld() {
        assert_eq!(player_id("org.mpris.MediaPlayer2.spotify"), Some("spotify"));
        assert_eq!(
            player_id("org.mpris.MediaPlayer2.firefox.instance123"),
            Some("firefox.instance123")
        );
        for name in [
            ":1.14",
            "org.mpris.MediaPlayer2",
            "org.mpris.MediaPlayer2.playerctld",
            "org.mpris.MediaPlayer2.playerctld.instance123",
        ] {
            assert_eq!(player_id(name), None);
        }
    }
}
