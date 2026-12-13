mod mpris;

use std::sync::{Arc, RwLock, mpsc};
use std::thread;

use flint_extension::{Action, Effect, Extension, Handle, Item, Value, run};
use unicode_casefold::UnicodeCaseFold;

use mpris::SessionBus;

/// The key scope of the rows inside a player.
const INSIDE: &str = "player";
const FOCUS: &str = "focus";

#[derive(Clone, Debug, Default, PartialEq)]
struct Playback {
    title: String,
    artist: String,
    album: String,
    status: String,
    shuffle: Option<bool>,
    volume: Option<f64>,
}

#[derive(Debug, PartialEq)]
struct Player {
    name: String,
    playback: Playback,
}

#[derive(Debug, Default, PartialEq)]
struct State {
    names: Vec<String>,
    active: Option<Player>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
    Shuffle,
    Stop,
    Switch,
}

impl Command {
    fn key(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
            Self::PlayPause => "play-pause",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::Shuffle => "shuffle",
            Self::Stop => "stop",
            Self::Switch => "switch",
        }
    }

    fn control(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Play => ("Play", "Play", "media-playback-start"),
            Self::Pause => ("Pause", "Pause", "media-playback-pause"),
            Self::Next => ("Next track", "Next", "media-skip-forward"),
            Self::Previous => ("Previous track", "Previous", "media-skip-backward"),
            Self::Shuffle => ("Shuffle", "Shuffle", "media-playlist-shuffle"),
            Self::Stop | Self::Switch | Self::PlayPause => {
                unreachable!("not a standalone control")
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::PlayPause => "Play/Pause",
            Self::Stop => "Stop",
            Self::Switch => "Switch",
            _ => self.control().1,
        }
    }

    fn action(self) -> Action {
        Action::new(self.key(), self.label())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Refresh,
    BusUpdate,
    Disconnected,
    Action(Command, String),
}

trait MprisBackend {
    fn players(&self) -> Vec<Player>;
    fn command(&self, name: &str, command: Command);
}

#[derive(Default)]
struct Controller {
    selected: Option<String>,
}

impl Controller {
    fn refresh(&mut self, backend: &impl MprisBackend) -> State {
        let mut players = backend.players();
        let names = players.iter().map(|player| player.name.clone()).collect();
        let selected = self
            .selected
            .as_ref()
            .and_then(|name| players.iter().position(|player| &player.name == name));
        if selected.is_none() {
            self.selected = None;
        }
        let active = selected
            .or_else(|| players.iter().position(|p| p.playback.status == "Playing"))
            .or_else(|| (!players.is_empty()).then_some(0))
            .map(|index| players.swap_remove(index));
        State { names, active }
    }

    fn perform(&mut self, backend: &impl MprisBackend, command: Command, name: String) {
        if command == Command::Switch {
            self.selected = Some(name);
        } else {
            backend.command(&name, command);
        }
    }
}

#[derive(Default)]
struct Media {
    state: Arc<RwLock<State>>,
    requests: Option<mpsc::Sender<Request>>,
}

impl Media {
    fn send(&self, request: Request) {
        if let Some(sender) = &self.requests {
            let _ = sender.send(request);
        }
    }
}

impl Extension for Media {
    fn init(&mut self, _settings: &Value, handle: Handle) {
        let (sender, receiver) = mpsc::channel();
        self.requests = Some(sender.clone());
        let state = Arc::clone(&self.state);
        self.send(Request::Refresh);
        thread::spawn(move || work(state, handle, sender, receiver));
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        let state = self.state.read().expect("media state lock poisoned");
        rows(&state, query.trim(), mode)
    }

    fn activate(&mut self, key: &str) -> Effect {
        scope_effect(key.split(':').next().unwrap_or_default())
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        let mut parts = key.splitn(3, ':');
        let scope = parts.next().unwrap_or_default();
        let listed = matches!(scope, "mode" | INSIDE);
        if action == FOCUS {
            // `firefox.instance_1_23` is a window of `firefox`.
            return match parts.nth(1).and_then(|name| name.split('.').next()) {
                Some(app) if !app.is_empty() => Effect::Focus(app.to_owned()),
                _ => scope_effect(scope),
            };
        }
        let command = match action {
            "play" => Some(Command::Play),
            "pause" => Some(Command::Pause),
            "next" => Some(Command::Next),
            "previous" => Some(Command::Previous),
            "shuffle" => Some(Command::Shuffle),
            "stop" => Some(Command::Stop),
            "play-pause" if listed => Some(Command::PlayPause),
            "switch" if listed => Some(Command::Switch),
            _ => None,
        };
        if matches!(scope, "search" | "mode" | INSIDE)
            && let (Some(command), Some(name)) = (command, parts.nth(1))
            && !name.is_empty()
        {
            self.send(Request::Action(command, name.to_owned()));
        }
        scope_effect(scope)
    }

    fn shown(&mut self) {
        self.send(Request::Refresh);
    }
}

fn work(
    state: Arc<RwLock<State>>,
    handle: Handle,
    sender: mpsc::Sender<Request>,
    receiver: mpsc::Receiver<Request>,
) {
    let mut controller = Controller::default();
    let mut backend = None;
    while let Ok(request) = receiver.recv() {
        if request == Request::Disconnected {
            backend = None;
        } else if backend.is_none() {
            match SessionBus::connect(sender.clone()) {
                Ok(bus) => backend = Some(bus),
                Err(error) => eprintln!("flint-ext-media: cannot watch MPRIS: {error}"),
            }
        }
        let next = if let Some(bus) = &backend {
            match request {
                Request::Action(command, name) => controller.perform(bus, command, name),
                Request::BusUpdate => bus.consume_update(),
                Request::Refresh | Request::Disconnected => {}
            }
            controller.refresh(bus)
        } else {
            State::default()
        };
        let mut current = state.write().expect("media state lock poisoned");
        if *current != next {
            *current = next;
            drop(current);
            handle.changed();
        }
    }
}

fn scope_effect(scope: &str) -> Effect {
    if matches!(scope, "mode" | INSIDE) {
        Effect::Stay
    } else {
        Effect::Hide
    }
}

fn player_label(player: &str) -> String {
    let name = player.split('.').next().unwrap_or_default();
    let mut starts_word = true;
    name.chars()
        .map(|c| {
            let result = if starts_word {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            starts_word = !c.is_ascii_alphabetic();
            result
        })
        .collect()
}

fn join(parts: &[&str], separator: &str) -> String {
    parts
        .iter()
        .copied()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

fn row(scope: &str, command: Command, player: &str, title: impl Into<String>) -> Item {
    Item::new(format!("{scope}:{}:{player}", command.key()), title)
}

/// A player's controls as the rows inside it, one for each of its actions.
fn inside(mut item: Item, player: &str) -> Item {
    item.children = item
        .actions
        .iter()
        .map(|action| {
            let child = Item::new(format!("{INSIDE}:{}:{player}", action.id), &action.label)
                .add_action(action.clone());
            match control_icon(&action.id) {
                Some(icon) => child.icon(icon),
                None => child,
            }
        })
        .collect();
    item
}

fn control_icon(action: &str) -> Option<&'static str> {
    Some(match action {
        "play" | "play-pause" => "media-playback-start",
        "pause" => "media-playback-pause",
        "next" => "media-skip-forward",
        "previous" => "media-skip-backward",
        "shuffle" => "media-playlist-shuffle",
        "stop" => "media-playback-stop",
        _ => return None,
    })
}

/// The row's own command first (what Enter runs), then the active player's other controls.
fn actions(first: Action, toggle: Command, shuffle: bool) -> Vec<Action> {
    let mut actions = vec![first];
    let covers_toggle = actions[0].id == Command::PlayPause.key();
    for command in [
        toggle,
        Command::Next,
        Command::Previous,
        Command::Shuffle,
        Command::Stop,
    ] {
        let skip = command.key() == actions[0].id
            || (command == toggle && covers_toggle)
            || (command == Command::Shuffle && !shuffle);
        if !skip {
            actions.push(command.action());
        }
    }
    actions.push(Action::new(FOCUS, "Focus Player Window"));
    actions
}

fn control(
    scope: &str,
    command: Command,
    player: &str,
    title: Option<String>,
    toggle: Command,
    shuffle: bool,
) -> Item {
    let (label, _, icon) = command.control();
    let mut item = row(
        scope,
        command,
        player,
        title.unwrap_or_else(|| label.into()),
    )
    .icon(icon);
    item.actions = actions(command.action(), toggle, shuffle);
    item
}

fn rows(state: &State, query: &str, mode: bool) -> Vec<Item> {
    let Some(Player { name, playback }) = &state.active else {
        return if mode {
            vec![
                Item::new("mode:noop", "No media playing")
                    .detail("Start a media player to control playback")
                    .kind("Media"),
            ]
        } else {
            vec![]
        };
    };
    let label = player_label(name);
    let toggle = if playback.status == "Playing" {
        Command::Pause
    } else {
        Command::Play
    };
    let verb = toggle.label();
    let shuffles = playback.shuffle.is_some();
    if !mode {
        if query.is_empty() {
            return vec![];
        }
        let track = join(&[&playback.title, &playback.artist], " — ");
        let detail = join(&[&track, &label], " · ");
        return [
            (toggle, format!("{verb} {label} — Music")),
            (Command::Next, format!("Next track (Skip) · {label}")),
            (Command::Previous, format!("Previous track · {label}")),
        ]
        .into_iter()
        .map(|(command, title)| {
            control("search", command, name, Some(title), toggle, shuffles).detail(&detail)
        })
        .collect();
    }

    let detail = join(
        &[&playback.artist, &playback.album, &playback.status],
        " · ",
    );
    let title = if playback.title.is_empty() {
        &label
    } else {
        &playback.title
    };
    let mut now_playing = row("mode", Command::PlayPause, name, title)
        .detail(detail)
        .kind(label);
    now_playing.actions = actions(
        Action::new(Command::PlayPause.key(), verb),
        toggle,
        shuffles,
    );
    let mut rows = vec![
        inside(now_playing, name),
        control("mode", toggle, name, None, toggle, shuffles),
        control("mode", Command::Next, name, None, toggle, shuffles),
        control("mode", Command::Previous, name, None, toggle, shuffles),
    ];
    if let Some(shuffle) = playback.shuffle {
        let shuffle = if shuffle { "On" } else { "Off" };
        rows.push(control(
            "mode",
            Command::Shuffle,
            name,
            Some(format!("Shuffle: {shuffle}")),
            toggle,
            shuffles,
        ));
    }
    rows.extend(
        state
            .names
            .iter()
            .filter(|other| *other != name)
            .map(|other| {
                let mut item = row(
                    "mode",
                    Command::Switch,
                    other,
                    format!("Switch to {}", player_label(other)),
                );
                // Another player's state is unknown here, so it gets the toggle.
                item.actions = [
                    Command::Switch,
                    Command::PlayPause,
                    Command::Next,
                    Command::Previous,
                    Command::Stop,
                ]
                .map(Command::action)
                .to_vec();
                inside(item, other)
            }),
    );
    if !query.is_empty() {
        let query = query.case_fold().collect::<String>();
        rows.retain(|item| {
            item.title.case_fold().collect::<String>().contains(&query)
                || item.detail.case_fold().collect::<String>().contains(&query)
        });
    }
    rows
}

fn main() {
    run(Media::default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FakeMpris {
        entries: Vec<(&'static str, Playback)>,
        commands: RefCell<Vec<(String, Command)>>,
    }

    impl MprisBackend for FakeMpris {
        fn players(&self) -> Vec<Player> {
            self.entries
                .iter()
                .map(|(name, playback)| Player {
                    name: (*name).into(),
                    playback: playback.clone(),
                })
                .collect()
        }

        fn command(&self, name: &str, command: Command) {
            self.commands.borrow_mut().push((name.into(), command));
        }
    }

    fn playback(status: &str, shuffle: Option<bool>) -> Playback {
        Playback {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            status: status.into(),
            shuffle,
            volume: Some(0.55),
        }
    }

    fn media(entries: Vec<(&'static str, Playback)>) -> Media {
        let backend = FakeMpris {
            entries,
            ..Default::default()
        };
        Media {
            state: Arc::new(RwLock::new(Controller::default().refresh(&backend))),
            ..Default::default()
        }
    }

    fn labels(row: &Item) -> Vec<(&str, &str)> {
        row.actions
            .iter()
            .map(|action| (action.id.as_str(), action.label.as_str()))
            .collect()
    }

    fn titles(rows: &[Item]) -> Vec<&str> {
        rows.iter().map(|row| row.title.as_str()).collect()
    }

    #[test]
    fn player_label_omits_instance_suffix() {
        assert_eq!(player_label("spotify"), "Spotify");
        assert_eq!(player_label("firefox.instance123"), "Firefox");
        assert_eq!(player_label("vlc-media"), "Vlc-Media");
    }

    #[test]
    fn search_returns_scoreless_play_pause_and_track_controls() {
        let mut media = media(vec![("spotify", playback("Playing", Some(false)))]);
        assert!(media.query("  ", false).is_empty());
        let rows = media.query("pause spotify", false);
        assert_eq!(
            titles(&rows),
            [
                "Pause Spotify — Music",
                "Next track (Skip) · Spotify",
                "Previous track · Spotify"
            ]
        );
        assert!(
            rows.iter()
                .all(|row| row.detail == "Song — Artist · Spotify" && row.score.is_none())
        );
        assert_eq!(rows[0].icon.as_deref(), Some("media-playback-pause"));
        assert_eq!(
            labels(&rows[0]),
            [
                ("pause", "Pause"),
                ("next", "Next"),
                ("previous", "Previous"),
                ("shuffle", "Shuffle"),
                ("stop", "Stop"),
                ("focus", "Focus Player Window"),
            ]
        );
        assert_eq!(
            labels(&rows[1]),
            [
                ("next", "Next"),
                ("pause", "Pause"),
                ("previous", "Previous"),
                ("shuffle", "Shuffle"),
                ("stop", "Stop"),
                ("focus", "Focus Player Window"),
            ]
        );
        assert!(rows.iter().all(|row| row.action.is_none()));
    }

    #[test]
    fn mode_lists_and_filters_playing_controls() {
        let mut media = media(vec![
            ("spotify", playback("Playing", Some(true))),
            ("firefox.instance123", playback("Paused", None)),
        ]);
        let rows = media.query("", true);
        assert_eq!(
            titles(&rows),
            [
                "Song",
                "Pause",
                "Next track",
                "Previous track",
                "Shuffle: On",
                "Switch to Firefox"
            ]
        );
        assert_eq!(rows[0].detail, "Artist · Album · Playing");
        assert_eq!(
            labels(&rows[0]),
            [
                ("play-pause", "Pause"),
                ("next", "Next"),
                ("previous", "Previous"),
                ("shuffle", "Shuffle"),
                ("stop", "Stop"),
                ("focus", "Focus Player Window"),
            ]
        );
        assert_eq!(labels(&rows[4])[0], ("shuffle", "Shuffle"));
        assert_eq!(
            labels(&rows[5]),
            [
                ("switch", "Switch"),
                ("play-pause", "Play/Pause"),
                ("next", "Next"),
                ("previous", "Previous"),
                ("stop", "Stop"),
            ]
        );
        assert_eq!(rows[0].kind.as_deref(), Some("Spotify"));
        assert_eq!(media.query("ALBUM", true), rows[..1]);
        assert_eq!(media.query("firefox", true), rows[5..]);
        assert!(media.query("nothing matches", true).is_empty());
    }

    #[test]
    fn mode_filter_case_folds_unicode() {
        let mut paused = playback("Paused", None);
        paused.title = "Straße".into();
        let mut media = media(vec![("spotify", paused)]);
        assert_eq!(titles(&media.query("STRASSE", true)), ["Straße"]);
    }

    #[test]
    fn paused_rows_use_play_and_show_shuffle_off() {
        let mut media = media(vec![("spotify", playback("Paused", Some(false)))]);
        assert_eq!(media.query("play", false)[0].title, "Play Spotify — Music");
        let rows = media.query("", true);
        assert_eq!(rows[1].title, "Play");
        assert_eq!(rows[4].title, "Shuffle: Off");
    }

    #[test]
    fn mode_omits_shuffle_when_unsupported_and_falls_back_to_player_label() {
        let mut media = media(vec![
            (
                "firefox.instance123",
                Playback {
                    status: "Stopped".into(),
                    ..Default::default()
                },
            ),
            ("spotify", playback("Paused", Some(false))),
        ]);
        let rows = media.query("", true);
        assert_eq!(
            titles(&rows),
            [
                "Firefox",
                "Play",
                "Next track",
                "Previous track",
                "Switch to Spotify"
            ]
        );
        assert_eq!(
            labels(&rows[1]),
            [
                ("play", "Play"),
                ("next", "Next"),
                ("previous", "Previous"),
                ("stop", "Stop"),
                ("focus", "Focus Player Window"),
            ]
        );
        assert_eq!(rows[0].detail, "Stopped");
    }

    #[test]
    fn no_player_only_shows_placeholder_in_mode() {
        let mut media = Media::default();
        assert!(media.query("music", false).is_empty());
        assert_eq!(titles(&media.query("", true)), ["No media playing"]);
    }

    #[test]
    fn user_selection_overrides_first_playing_then_falls_back_when_it_exits() {
        let mut backend = FakeMpris {
            entries: vec![
                ("firefox.instance123", playback("Paused", None)),
                ("spotify", playback("Playing", Some(false))),
                ("vlc", playback("Playing", None)),
            ],
            ..Default::default()
        };
        let mut controller = Controller::default();
        assert_eq!(controller.refresh(&backend).active.unwrap().name, "spotify");
        controller.perform(&backend, Command::Switch, "firefox.instance123".into());
        assert_eq!(
            controller.refresh(&backend).active.unwrap().name,
            "firefox.instance123"
        );
        assert!(backend.commands.borrow().is_empty());
        backend.entries.remove(0);
        assert_eq!(controller.refresh(&backend).active.unwrap().name, "spotify");
        assert!(controller.selected.is_none());
        backend
            .entries
            .iter_mut()
            .for_each(|entry| entry.1.status = "Paused".into());
        assert_eq!(controller.refresh(&backend).active.unwrap().name, "spotify");
        backend.entries.clear();
        assert_eq!(controller.refresh(&backend), State::default());
    }

    #[test]
    fn players_list_their_controls_as_rows_inside_them() {
        let mut media = media(vec![
            ("spotify", playback("Playing", Some(false))),
            ("vlc", playback("Paused", None)),
        ]);
        let rows = media.query("", true);
        let inside = |row: &Item| -> Vec<(String, String)> {
            row.children
                .iter()
                .map(|child| {
                    assert_eq!(
                        labels(child),
                        [(child.actions[0].id.as_str(), &*child.title)]
                    );
                    (child.key.clone(), child.title.clone())
                })
                .collect()
        };
        let keyed = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(key, title)| ((*key).to_owned(), (*title).to_owned()))
                .collect()
        };
        assert_eq!(
            inside(&rows[0]),
            keyed(&[
                ("player:play-pause:spotify", "Pause"),
                ("player:next:spotify", "Next"),
                ("player:previous:spotify", "Previous"),
                ("player:shuffle:spotify", "Shuffle"),
                ("player:stop:spotify", "Stop"),
                ("player:focus:spotify", "Focus Player Window"),
            ])
        );
        assert_eq!(
            rows[0].children[0].icon.as_deref(),
            Some("media-playback-start")
        );
        let switch = rows.last().unwrap();
        assert_eq!(switch.title, "Switch to Vlc");
        assert_eq!(
            inside(switch)[0],
            keyed(&[("player:switch:vlc", "Switch")])[0]
        );
        assert_eq!(inside(switch).len(), 5);
        // The plain control rows are what they do; there is nothing inside them.
        assert!(
            rows[1..rows.len() - 1]
                .iter()
                .all(|row| row.children.is_empty())
        );
        assert!(
            media
                .query("pause", false)
                .iter()
                .all(|row| row.children.is_empty())
        );

        let (sender, receiver) = mpsc::channel();
        media.requests = Some(sender);
        assert_eq!(
            media.run_action("player:play-pause:spotify", "play-pause"),
            Effect::Stay
        );
        assert_eq!(
            media.run_action("player:switch:vlc", "switch"),
            Effect::Stay
        );
        assert_eq!(
            receiver.try_iter().collect::<Vec<_>>(),
            [
                Request::Action(Command::PlayPause, "spotify".into()),
                Request::Action(Command::Switch, "vlc".into()),
            ]
        );
    }

    #[test]
    fn activation_enqueues_typed_commands_and_keeps_effects() {
        let (sender, receiver) = mpsc::channel();
        let mut media = Media {
            requests: Some(sender),
            ..Default::default()
        };
        let mut run = |key, action| media.run_action(key, action);
        assert_eq!(run("search:pause:spotify", "pause"), Effect::Hide);
        assert_eq!(run("mode:play-pause:spotify", "play-pause"), Effect::Stay);
        assert_eq!(run("mode:next:spotify", "next"), Effect::Stay);
        assert_eq!(run("mode:shuffle:spotify", "shuffle"), Effect::Stay);
        assert_eq!(run("mode:next:spotify", "stop"), Effect::Stay);
        assert_eq!(
            run("mode:play-pause:firefox.instance_1_23", "focus"),
            Effect::Focus("firefox".into())
        );
        assert_eq!(run("search:next:spotify", "previous"), Effect::Hide);
        assert_eq!(run("mode:switch:firefox.instance123", "next"), Effect::Stay);
        assert_eq!(
            run("mode:switch:firefox.instance123", "switch"),
            Effect::Stay
        );
        assert_eq!(run("search:switch:spotify", "switch"), Effect::Hide);
        assert_eq!(run("search:pause:spotify", "play-pause"), Effect::Hide);
        assert_eq!(run("mode:next:spotify", "unknown"), Effect::Stay);
        assert_eq!(media.activate("mode:noop"), Effect::Stay);
        media.shown();

        let backend = FakeMpris::default();
        let mut controller = Controller::default();
        for _ in 0..8 {
            let Request::Action(command, name) = receiver.try_recv().unwrap() else {
                panic!("expected an action");
            };
            controller.perform(&backend, command, name);
        }
        let sent = |command, name: &str| (name.to_owned(), command);
        assert_eq!(
            *backend.commands.borrow(),
            [
                sent(Command::Pause, "spotify"),
                sent(Command::PlayPause, "spotify"),
                sent(Command::Next, "spotify"),
                sent(Command::Shuffle, "spotify"),
                sent(Command::Stop, "spotify"),
                sent(Command::Previous, "spotify"),
                sent(Command::Next, "firefox.instance123"),
            ]
        );
        assert_eq!(controller.selected.as_deref(), Some("firefox.instance123"));
        assert_eq!(receiver.try_recv(), Ok(Request::Refresh));
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    }
}
