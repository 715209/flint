use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::apps;
use crate::providers::{
    Action, Choice, Context, Effect, Icon, Item, Layout, Mode, Notify, Provider, Shortcut,
};
#[cfg(test)]
use crate::search::Match;
use crate::search::Matcher;

use super::host::{Activation, Done, Host, ProcessAction, ProcessItem, Snapshot};
use super::icon_cache::IconCache;
use super::manifest::{Command, Manifest};

const MODE_KEY: &str = "\0extension-mode";
const COMMAND_KEY_PREFIX: &str = "\0extension-command:";
const ITEM_KEY_PREFIX: &str = "\0extension-item:";
const CONFIRM_DETAIL: &str = "Press Enter again to confirm";
const CONFIRM_DELAY: Duration = Duration::from_millis(300);

static INTERNER: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();

pub struct ExtensionProvider {
    manifest: Manifest,
    host: Option<Host>,
    icons: IconCache,
    armed: Option<(String, Instant)>,
    /// The application to focus once the running activation has returned.
    focus: Option<String>,
    last_query: Option<String>,
    last_sent: Option<(String, bool, u64)>,
    text_actions: Vec<Action>,
    /// What each text action was last aimed at, shown when the extension answers late.
    text_targets: HashMap<String, Vec<Choice>>,
    /// The query the process was last asked, to ask again from inside one of its rows.
    asked: Option<(String, bool)>,
    /// The rows stepped into, as last seen, for when what is typed outside stops matching.
    entered: HashMap<String, ProcessItem>,
}

impl ExtensionProvider {
    pub fn new(manifest: Manifest, notify: Notify, icons: IconCache) -> Self {
        Self::with_bundled_dir(manifest, notify, icons, super::manifest::bundled_dir())
    }

    fn with_bundled_dir(
        manifest: Manifest,
        notify: Notify,
        icons: IconCache,
        bundled_dir: Option<PathBuf>,
    ) -> Self {
        let command_icons = manifest
            .commands
            .iter()
            .filter_map(|command| command.icon.clone())
            .collect::<Vec<_>>();
        if !command_icons.is_empty() {
            let icons = icons.clone();
            std::thread::spawn(move || {
                for icon in command_icons {
                    icons.resolve(Some(&icon));
                }
            });
        }
        let host = Host::new(&manifest, notify.clone(), icons.clone(), bundled_dir);
        let text_actions = manifest
            .text_actions
            .iter()
            .map(|action| Action {
                id: intern(action.id.clone()),
                label: intern(action.label.clone()),
                shortcut: None,
                target: action.target.clone().map(intern),
            })
            .collect();
        Self {
            text_actions,
            text_targets: HashMap::new(),
            entered: HashMap::new(),
            manifest,
            host,
            icons,
            armed: None,
            focus: None,
            last_query: None,
            last_sent: None,
            asked: None,
        }
    }

    fn query_changed(&mut self, query: &str) {
        if self
            .last_query
            .as_deref()
            .is_some_and(|previous| previous != query)
        {
            self.armed = None;
        }
        self.last_query = Some(query.to_owned());
    }

    fn should_send(&mut self, query: &str, mode: bool, generation: u64) -> bool {
        let current = (query.to_owned(), mode, generation);
        if self.last_sent.as_ref() == Some(&current) {
            return false;
        }
        self.last_sent = Some(current);
        self.asked = Some((query.to_owned(), mode));
        true
    }

    /// Asks again for the rows a level was entered from, once they may have changed.
    fn ask_again(&mut self) {
        let Some((query, mode)) = self.asked.clone() else {
            return;
        };
        let generation = self.host.as_ref().map_or(0, Host::changed_generation);
        if self.should_send(&query, mode, generation)
            && let Some(host) = &mut self.host
        {
            host.query(&query, mode);
        }
    }

    fn command_key(index: usize) -> String {
        format!("{COMMAND_KEY_PREFIX}{index}")
    }

    fn command_index(key: &str) -> Option<usize> {
        key.strip_prefix(COMMAND_KEY_PREFIX)?.parse().ok()
    }

    fn item_key(key: &str) -> String {
        format!("{ITEM_KEY_PREFIX}{key}")
    }

    fn item_key_value(key: &str) -> Option<&str> {
        key.strip_prefix(ITEM_KEY_PREFIX)
    }

    fn command_item(&self, index: usize, command: &Command, matcher: &mut Matcher) -> Option<Item> {
        let matched = matcher.score(&command.title)?;
        let key = Self::command_key(index);
        Some(Item {
            key: key.clone(),
            title: command.title.clone(),
            highlight: matched.indices,
            detail: self.detail_for(&key, &command.detail),
            kind: "Command",
            actions: vec![Action::new("default", "Run")],
            enter: false,
            icon: self.icons.get(command.icon.as_deref()),
            preview: None,
            score: matched.score as f32,
        })
    }

    fn process_item(
        &self,
        item: ProcessItem,
        matcher: &mut Matcher,
        mode: bool,
        score_is_current: bool,
    ) -> Option<Item> {
        let (score, highlight) = if mode {
            (0.0, Vec::new())
        } else if let Some(score) = item.score {
            if !score_is_current {
                return None;
            }
            (score, Vec::new())
        } else {
            let matched = matcher.score(&item.title)?;
            (matched.score as f32, matched.indices)
        };
        let key = Self::item_key(&item.key);
        Some(Item {
            key: key.clone(),
            title: item.title,
            highlight,
            detail: self.detail_for(&key, &item.detail),
            kind: intern(item.kind.unwrap_or_else(|| self.manifest.title.to_owned())),
            actions: item_actions(item.action, item.alt_action, item.actions),
            enter: !item.children.is_empty(),
            icon: if mode && self.manifest.layout == Layout::Grid {
                self.icons.get_grid_thumbnail(item.icon.as_deref())
            } else {
                self.icons.get(item.icon.as_deref())
            },
            preview: item.preview.map(PathBuf::from),
            score,
        })
    }

    /// The rows inside `parent` that match `query`: in the extension's order while nothing
    /// is typed, best match first after.
    fn child_items(&self, parent: ProcessItem, query: &str) -> Vec<Item> {
        let query = query.trim();
        let mut matcher = Matcher::new(query);
        let mut rows: Vec<Item> = parent
            .children
            .into_iter()
            .filter_map(|item| {
                let item = ProcessItem {
                    score: None,
                    ..item
                };
                self.process_item(item, &mut matcher, false, true)
            })
            .collect();
        if !query.is_empty() {
            rows.sort_by(|a, b| b.score.total_cmp(&a.score));
        }
        rows
    }

    fn detail_for(&self, key: &str, detail: &str) -> String {
        if self
            .armed
            .as_ref()
            .is_some_and(|(armed, _)| armed.split(ARMED_ACTION_SEPARATOR).next() == Some(key))
        {
            CONFIRM_DETAIL.into()
        } else {
            detail.into()
        }
    }

    fn mode_item(&self, matcher: &mut Matcher) -> Option<Item> {
        if !self.manifest.mode {
            return None;
        }
        let matched = matcher.score(self.manifest.title)?;
        Some(Item {
            key: MODE_KEY.into(),
            title: self.manifest.title.into(),
            highlight: matched.indices,
            detail: String::new(),
            kind: "Extension",
            actions: vec![Action::new("default", "Open")],
            enter: false,
            icon: Icon::None,
            preview: None,
            score: matched.score as f32,
        })
    }

    fn confirmed(&mut self, key: &str, confirm: bool) -> bool {
        self.confirmed_at(key, confirm, Instant::now())
    }

    fn confirmed_at(&mut self, key: &str, confirm: bool, now: Instant) -> bool {
        let armed_at = self
            .armed
            .as_ref()
            .filter(|(armed_key, _)| armed_key == key)
            .map(|(_, armed_at)| *armed_at);
        if !confirm {
            self.armed = None;
            return false;
        }

        match armed_at {
            None => {
                self.armed = Some((key.into(), now));
                true
            }
            Some(armed_at) if now.duration_since(armed_at) < CONFIRM_DELAY => true,
            Some(_) => {
                self.armed = None;
                false
            }
        }
    }

    fn activate_command(&mut self, index: usize, command: &Command) -> Effect {
        let key = Self::command_key(index);
        if self.confirmed(&key, command.confirm) {
            return Effect::Stay;
        }
        match apps::spawn_detached(&command.run, Some(&self.manifest.path)) {
            Ok(()) => Effect::Hide,
            Err(error) => {
                eprintln!(
                    "flint: cannot run extension command {}: {error}",
                    command.title
                );
                Effect::Hide
            }
        }
    }

    fn activate_item(&mut self, key: &str, action: &str) -> Effect {
        let Some(item_key) = Self::item_key_value(key) else {
            self.armed = None;
            return Effect::Hide;
        };
        let Some(item) = self
            .host
            .as_ref()
            .and_then(Host::snapshot)
            .and_then(|snapshot| find_item(snapshot.items, item_key))
            // A row stepped into may be hidden by what is typed outside it.
            .or_else(|| find_item(self.entered.values().cloned().collect(), item_key))
        else {
            self.armed = None;
            return Effect::Hide;
        };
        let activation = if !item.actions.is_empty() {
            Activation::Listed(action)
        } else if action == ALT_ACTION {
            Activation::AltAction
        } else {
            Activation::Action
        };
        let actions = item_actions(item.action, item.alt_action, item.actions);
        if !actions.iter().any(|listed| listed.id == action) {
            return Effect::Stay;
        }
        // Armed per action, so confirming one never runs another.
        if self.confirmed(
            &format!("{key}{ARMED_ACTION_SEPARATOR}{action}"),
            item.confirm,
        ) {
            return Effect::Stay;
        }
        match self
            .host
            .as_mut()
            .and_then(|host| host.activate(item_key, activation))
        {
            Some(done) => {
                let effect = self.map_effect(done);
                if matches!(effect, Effect::Stay) {
                    self.last_sent = None;
                }
                effect
            }
            None => Effect::Hide,
        }
    }

    fn map_effect(&mut self, done: Done) -> Effect {
        if done.effect.as_deref() == Some("focus") {
            self.focus = done.app;
            return Effect::Hide;
        }
        match (done.effect.as_deref(), done.query) {
            (Some("stay"), _) => Effect::Stay,
            (Some("enter"), _) => Effect::Enter(self.manifest.name),
            (Some("query"), Some(query)) => Effect::Query(query),
            _ => Effect::Hide,
        }
    }
}

impl ExtensionProvider {
    fn activate_row(&mut self, key: &str, action: &str) -> Effect {
        if key == MODE_KEY {
            self.armed = None;
            return Effect::Enter(self.manifest.name);
        }
        if let Some(index) = Self::command_index(key) {
            let Some(command) = self.manifest.commands.get(index).cloned() else {
                self.armed = None;
                return Effect::Hide;
            };
            return self.activate_command(index, &command);
        }
        self.activate_item(key, action)
    }
}

/// The window of the application an extension named: the one whose app id is that name,
/// or else contains it or is contained in it (`firefox` for `org.mozilla.firefox`).
fn app_window(windows: &[crate::compositor::WindowInfo], app: &str) -> Option<u64> {
    let app = app.to_lowercase();
    if app.is_empty() {
        return None;
    }
    let ids = || {
        windows
            .iter()
            .map(|window| (window.id, window.app_id.to_lowercase()))
    };
    ids()
        .find(|(_, id)| *id == app)
        .or_else(|| {
            ids().find(|(_, id)| {
                !id.is_empty()
                    && (id.rsplit('.').next() == Some(app.as_str())
                        || id.contains(&app)
                        || app.contains(id.as_str()))
            })
        })
        .map(|(id, _)| id)
}

impl Provider for ExtensionProvider {
    fn name(&self) -> &str {
        self.manifest.name
    }

    fn search(&mut self, query: &str, _cx: &Context<'_>) -> Vec<Item> {
        self.query_changed(query);
        if query.trim().is_empty() {
            return Vec::new();
        }
        let mut matcher = Matcher::new(query);
        let mut rows = self
            .manifest
            .commands
            .iter()
            .enumerate()
            .filter_map(|(index, command)| self.command_item(index, command, &mut matcher))
            .collect::<Vec<_>>();
        if let Some(item) = self.mode_item(&mut matcher) {
            rows.push(item);
        }

        if self.manifest.search {
            let generation = self.host.as_ref().map_or(0, Host::changed_generation);
            let should_send = self.should_send(query, false, generation);
            if should_send
                && !query.is_empty()
                && let Some(host) = &mut self.host
            {
                host.query(query, false);
            }
            let latest_id = self.host.as_ref().map_or(0, Host::latest_id);
            if let Some(snapshot) =
                snapshot_for_mode(self.host.as_ref().and_then(Host::snapshot), false)
            {
                rows.extend(snapshot.items.into_iter().filter_map(|item| {
                    self.process_item(item, &mut matcher, false, snapshot.id == latest_id)
                }));
            }
        }
        rows
    }

    fn mode(&self) -> Option<Mode<'_>> {
        self.manifest.mode.then_some(Mode {
            name: self.manifest.name,
            label: self.manifest.title.into(),
            layout: self.manifest.layout,
            placeholder: self.manifest.placeholder.as_deref().map(Into::into),
        })
    }

    fn list(&mut self, query: &str, _cx: &Context<'_>) -> Vec<Item> {
        self.query_changed(query);
        let generation = self.host.as_ref().map_or(0, Host::changed_generation);
        if self.should_send(query, true, generation)
            && let Some(host) = &mut self.host
        {
            host.query(query, true);
        }
        let Some(snapshot) = snapshot_for_mode(self.host.as_ref().and_then(Host::snapshot), true)
        else {
            return Vec::new();
        };
        let mut matcher = Matcher::new(query);
        snapshot
            .items
            .into_iter()
            .filter_map(|item| self.process_item(item, &mut matcher, true, true))
            .collect()
    }

    fn activate(&mut self, key: &str, action: &str, cx: &Context<'_>) -> Effect {
        let effect = self.activate_row(key, action);
        if let (Some(app), Some(compositor)) = (self.focus.take(), cx.compositor) {
            match app_window(&compositor.windows(), &app) {
                Some(id) => {
                    if let Err(e) = compositor.focus(id) {
                        eprintln!("flint: failed to focus window {id}: {e}");
                    }
                }
                None => eprintln!("flint: no window of {app} to focus"),
            }
        }
        effect
    }

    fn text_actions(&self) -> Vec<Action> {
        self.text_actions.clone()
    }

    fn text_default(&self) -> Option<&str> {
        let action = self.manifest.text_actions.iter().find(|a| a.default)?;
        Some(&action.id)
    }

    fn text_targets(&mut self, action: &str, text: &str, _cx: &Context<'_>) -> Vec<Choice> {
        let answer = self
            .host
            .as_mut()
            .and_then(|host| host.text_targets(action, text));
        if let Some(targets) = answer {
            let choices = targets
                .into_iter()
                .map(|target| Choice {
                    key: target.key,
                    title: target.title,
                    detail: target.detail,
                })
                .collect();
            self.text_targets.insert(action.to_owned(), choices);
        }
        self.text_targets.get(action).cloned().unwrap_or_default()
    }

    fn act_on_text(
        &mut self,
        action: &str,
        text: &str,
        target: Option<&str>,
        _cx: &Context<'_>,
    ) -> Effect {
        if !self.text_actions.iter().any(|listed| listed.id == action) {
            return Effect::Stay;
        }
        match self
            .host
            .as_mut()
            .and_then(|host| host.text_action(action, text, target))
        {
            Some(done) => self.map_effect(done),
            None => Effect::Hide,
        }
    }

    fn children(&mut self, key: &str, query: &str, _cx: &Context<'_>) -> Option<Vec<Item>> {
        let key = Self::item_key_value(key)?;
        self.ask_again();
        let snapshot = self.host.as_ref().and_then(Host::snapshot)?;
        let filtered = self
            .asked
            .as_ref()
            .is_some_and(|(asked, _)| !asked.trim().is_empty());
        let found = find_item(snapshot.items, key).filter(|item| !item.children.is_empty());
        let parent = keep_entered(&mut self.entered, key, found, filtered)?;
        Some(self.child_items(parent, query))
    }

    fn shown(&mut self) {
        self.entered.clear();
        self.armed = None;
        self.last_query = None;
        self.last_sent = None;
        self.asked = None;
        if let Some(host) = &mut self.host {
            host.shown();
        }
    }
}

const ARMED_ACTION_SEPARATOR: char = '\n';
const DEFAULT_ACTION: &str = "default";
const ALT_ACTION: &str = "alt";

/// An item's actions: its `actions` list, or the older `action`/`alt_action` pair.
fn item_actions(
    action: Option<String>,
    alt_action: Option<String>,
    actions: Vec<ProcessAction>,
) -> Vec<Action> {
    if !actions.is_empty() {
        return actions
            .into_iter()
            .map(|action| Action {
                id: intern(action.id),
                label: intern(action.label),
                shortcut: match action.shortcut.as_deref() {
                    Some("shift+enter") => Some(Shortcut::ShiftEnter),
                    Some("delete") => Some(Shortcut::Delete),
                    _ => None,
                },
                target: None,
            })
            .collect();
    }
    let mut listed = vec![Action::new(
        DEFAULT_ACTION,
        intern(action.unwrap_or_else(|| "Open".into())),
    )];
    if let Some(label) = alt_action {
        listed.push(Action::new(ALT_ACTION, intern(label)).shortcut(Shortcut::ShiftEnter));
    }
    listed
}

/// The item with `key`, at any depth.
/// The row stepped into: as `found` now, or as last seen when a filter may be what hides it.
/// Without a filter a missing row is gone.
fn keep_entered(
    entered: &mut HashMap<String, ProcessItem>,
    key: &str,
    found: Option<ProcessItem>,
    filtered: bool,
) -> Option<ProcessItem> {
    match found {
        Some(item) => {
            entered.insert(key.to_owned(), item.clone());
            Some(item)
        }
        None if filtered => entered.get(key).cloned(),
        None => {
            entered.remove(key);
            None
        }
    }
}

fn find_item(items: Vec<ProcessItem>, key: &str) -> Option<ProcessItem> {
    items.into_iter().find_map(|item| {
        if item.key == key {
            Some(item)
        } else {
            find_item(item.children, key)
        }
    })
}

pub(crate) fn intern(value: String) -> &'static str {
    let strings = INTERNER.get_or_init(|| Mutex::new(HashSet::new()));
    let mut strings = strings.lock().expect("extension string interner poisoned");
    if let Some(existing) = strings.get(value.as_str()) {
        return existing;
    }
    let value = Box::leak(value.into_boxed_str());
    strings.insert(value);
    value
}

fn snapshot_for_mode(snapshot: Option<Snapshot>, mode: bool) -> Option<Snapshot> {
    snapshot.filter(|snapshot| snapshot.mode == mode)
}

#[cfg(test)]
fn scoreless_match(query: &str, title: &str) -> Option<Match> {
    Matcher::new(query).score(title)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    use iced::futures::StreamExt;

    use super::*;
    use crate::config::Config;
    use crate::extensions::host::ProcessItem;

    static TEST_NOTIFY_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn the_named_application_picks_its_window() {
        let window = |id, app_id: &str| crate::compositor::WindowInfo {
            id,
            title: String::new(),
            app_id: app_id.into(),
            workspace: String::new(),
            is_focused: false,
        };
        let windows = [
            window(1, ""),
            window(2, "com.mitchellh.ghostty"),
            window(3, "org.mozilla.firefox"),
            window(4, "Spotify"),
        ];
        assert_eq!(app_window(&windows, "spotify"), Some(4));
        assert_eq!(app_window(&windows, "firefox"), Some(3));
        assert_eq!(app_window(&windows, "vlc"), None);
        assert_eq!(app_window(&windows, ""), None);
    }

    fn test_manifest(commands: Vec<Command>) -> Manifest {
        Manifest {
            name: "test",
            title: "Test",
            path: PathBuf::from("/tmp"),
            exec: None,
            search: false,
            mode: true,
            layout: crate::providers::Layout::List,
            placeholder: None,
            commands,
            text_actions: Vec::new(),
            settings: serde_json::json!({}),
        }
    }

    fn command(confirm: bool) -> Command {
        Command {
            title: "Danger".into(),
            detail: "Details".into(),
            run: vec!["/bin/true".into()],
            confirm,
            icon: None,
        }
    }

    fn test_context(config: &Config) -> Context<'_> {
        Context {
            config,
            compositor: None,
        }
    }

    #[test]
    fn actions_come_from_the_list_or_the_older_pair() {
        let legacy = item_actions(
            Some("Copy link".into()),
            Some("Copy GIF".into()),
            Vec::new(),
        );
        assert_eq!(
            legacy,
            [
                Action::new("default", "Copy link"),
                Action::new("alt", "Copy GIF").shortcut(Shortcut::ShiftEnter),
            ]
        );
        let listed = item_actions(
            Some("ignored".into()),
            None,
            vec![
                ProcessAction {
                    id: "toggle".into(),
                    label: "Disconnect".into(),
                    shortcut: None,
                },
                ProcessAction {
                    id: "forget".into(),
                    label: "Forget".into(),
                    shortcut: Some("delete".into()),
                },
            ],
        );
        assert_eq!(
            listed,
            [
                Action::new("toggle", "Disconnect"),
                Action::new("forget", "Forget").shortcut(Shortcut::Delete),
            ]
        );
    }

    #[test]
    fn interner_reuses_the_same_static_string() {
        let first = intern("extension-kind-test".into());
        let second = intern(String::from("extension-kind-test"));
        assert!(std::ptr::eq(first, second));
    }

    #[test]
    fn empty_main_search_has_no_extension_rows() {
        let _guard = TEST_NOTIFY_LOCK.lock().unwrap();
        let notify = Notify::new();
        let config = Config::default();
        let context = test_context(&config);
        let icons = IconCache::new(config.clone(), notify.clone());
        let mut provider =
            ExtensionProvider::new(test_manifest(vec![command(false)]), notify, icons);

        assert!(provider.search(" \t ", &context).is_empty());
    }

    #[test]
    fn snapshots_are_only_used_for_their_query_mode() {
        let main_search = Snapshot {
            id: 1,
            mode: false,
            items: Vec::new(),
        };
        let mode_search = Snapshot {
            id: 2,
            mode: true,
            items: Vec::new(),
        };

        assert!(snapshot_for_mode(Some(main_search.clone()), false).is_some());
        assert!(snapshot_for_mode(Some(main_search), true).is_none());
        assert!(snapshot_for_mode(Some(mode_search.clone()), true).is_some());
        assert!(snapshot_for_mode(Some(mode_search), false).is_none());
    }

    #[test]
    fn scoreless_items_are_rematched_against_the_current_query() {
        let matching = scoreless_match("helo", "Hello world").unwrap();
        let stale = scoreless_match("xyz", "Hello world");
        assert!(!matching.indices.is_empty());
        assert!(stale.is_none());
    }

    #[test]
    fn confirmation_arms_resets_and_requires_a_second_activation() {
        let _guard = TEST_NOTIFY_LOCK.lock().unwrap();
        let notify = Notify::new();
        let config = Config::default();
        let context = test_context(&config);
        let icons = IconCache::new(config.clone(), notify.clone());
        let mut provider =
            ExtensionProvider::new(test_manifest(vec![command(true)]), notify, icons);
        let key = ExtensionProvider::command_key(0);

        assert!(matches!(
            provider.activate(&key, "default", &context),
            Effect::Stay
        ));
        assert_eq!(
            provider.search("Danger", &context)[0].detail,
            CONFIRM_DETAIL
        );
        assert!(matches!(
            provider.activate(&key, "default", &context),
            Effect::Stay
        ));
        provider.armed = Some((key.clone(), Instant::now() - Duration::from_millis(300)));
        assert!(matches!(
            provider.activate(&key, "default", &context),
            Effect::Hide
        ));
        assert!(provider.armed.is_none());

        assert!(matches!(
            provider.activate(&key, "default", &context),
            Effect::Stay
        ));
        provider.search("different", &context);
        assert!(provider.armed.is_none());
        assert!(matches!(
            provider.activate(&key, "default", &context),
            Effect::Stay
        ));
        provider.shown();
        assert!(provider.armed.is_none());
        assert!(matches!(
            provider.activate(&key, "default", &context),
            Effect::Stay
        ));
        assert!(matches!(
            provider.activate(MODE_KEY, "default", &context),
            Effect::Enter("test")
        ));
        assert!(provider.armed.is_none());
    }

    #[test]
    fn confirmation_waits_300ms_before_accepting_second_press() {
        let _guard = TEST_NOTIFY_LOCK.lock().unwrap();
        let notify = Notify::new();
        let config = Config::default();
        let icons = IconCache::new(config.clone(), notify.clone());
        let mut provider = ExtensionProvider::new(test_manifest(Vec::new()), notify, icons);
        let start = Instant::now();

        assert!(provider.confirmed_at("confirm", true, start));
        assert!(provider.confirmed_at("confirm", true, start + Duration::from_millis(299)));
        assert!(provider.armed.is_some());
        assert!(!provider.confirmed_at("confirm", true, start + Duration::from_millis(300)));
        assert!(provider.armed.is_none());
    }

    #[test]
    fn process_rows_use_interned_defaults_and_rematched_scores() {
        let _guard = TEST_NOTIFY_LOCK.lock().unwrap();
        let notify = Notify::new();
        let config = Config::default();
        let icons = IconCache::new(config.clone(), notify.clone());
        let provider = ExtensionProvider::new(test_manifest(Vec::new()), notify, icons);
        let mut matcher = Matcher::new("hello");
        let row = provider
            .process_item(
                ProcessItem {
                    key: "key".into(),
                    title: "Hello result".into(),
                    detail: String::new(),
                    kind: None,
                    action: None,
                    alt_action: None,
                    actions: Vec::new(),
                    icon: None,
                    preview: None,
                    score: None,
                    confirm: false,
                    children: Vec::new(),
                },
                &mut matcher,
                false,
                true,
            )
            .unwrap();
        assert_eq!(row.kind, "Test");
        assert_eq!(row.actions[0].label, "Open");
        assert!(!row.highlight.is_empty());

        let mut matcher = Matcher::new("unmatched");
        assert!(
            provider
                .process_item(
                    ProcessItem {
                        key: "key".into(),
                        title: "Hello result".into(),
                        detail: String::new(),
                        kind: None,
                        action: None,
                        alt_action: None,
                        actions: Vec::new(),
                        icon: None,
                        preview: None,
                        score: None,
                        confirm: false,
                        children: Vec::new(),
                    },
                    &mut matcher,
                    false,
                    true,
                )
                .is_none()
        );

        let mut matcher = Matcher::new("hello");
        assert!(
            provider
                .process_item(
                    ProcessItem {
                        key: "scored".into(),
                        title: "Hello result".into(),
                        detail: String::new(),
                        kind: None,
                        action: None,
                        alt_action: None,
                        actions: Vec::new(),
                        icon: None,
                        preview: None,
                        score: Some(100.0),
                        confirm: false,
                        children: Vec::new(),
                    },
                    &mut matcher,
                    false,
                    false,
                )
                .is_none()
        );
    }

    fn process_item(key: &str, title: &str, children: Vec<ProcessItem>) -> ProcessItem {
        ProcessItem {
            key: key.into(),
            title: title.into(),
            detail: String::new(),
            kind: None,
            action: None,
            alt_action: None,
            actions: Vec::new(),
            icon: None,
            preview: None,
            score: None,
            confirm: false,
            children,
        }
    }

    #[test]
    fn rows_with_children_can_be_stepped_into() {
        let _guard = TEST_NOTIFY_LOCK.lock().unwrap();
        let notify = Notify::new();
        let config = Config::default();
        let icons = IconCache::new(config.clone(), notify.clone());
        let provider = ExtensionProvider::new(test_manifest(Vec::new()), notify, icons);
        let device = || {
            process_item(
                "device",
                "Headphones",
                vec![
                    process_item("device/toggle", "Disconnect", Vec::new()),
                    process_item(
                        "device/forget",
                        "Forget device",
                        vec![process_item("device/forget/sure", "Really", Vec::new())],
                    ),
                ],
            )
        };
        let mut matcher = Matcher::new("");
        let mut row = |item| {
            provider
                .process_item(item, &mut matcher, true, true)
                .unwrap()
        };
        assert!(row(device()).enter);
        assert!(!row(process_item("plain", "Plain", Vec::new())).enter);

        let titles = |query: &str| -> Vec<(String, bool)> {
            provider
                .child_items(device(), query)
                .into_iter()
                .map(|item| (item.title, item.enter))
                .collect()
        };
        assert_eq!(
            titles(""),
            [("Disconnect".into(), false), ("Forget device".into(), true)]
        );
        assert_eq!(titles(" forg "), [("Forget device".into(), true)]);
        assert!(titles("zzz").is_empty());

        let found = |key: &str| find_item(vec![device()], key).map(|item| item.title);
        assert_eq!(found("device").as_deref(), Some("Headphones"));
        assert_eq!(found("device/forget/sure").as_deref(), Some("Really"));
        assert_eq!(found("missing"), None);
    }

    #[test]
    fn a_row_stepped_into_stays_when_the_filter_outside_stops_matching() {
        let mut entered = HashMap::new();
        let player = || {
            process_item(
                "player",
                "Song",
                vec![process_item("next", "Next", Vec::new())],
            )
        };
        let title = |item: Option<ProcessItem>| item.map(|item| item.title);

        // Never seen: nothing to fall back on.
        assert_eq!(
            title(keep_entered(&mut entered, "player", None, true)),
            None
        );
        assert_eq!(
            title(keep_entered(&mut entered, "player", Some(player()), true)).as_deref(),
            Some("Song")
        );
        // The track changed and the filter no longer matches it.
        assert_eq!(
            title(keep_entered(&mut entered, "player", None, true)).as_deref(),
            Some("Song")
        );
        // Without a filter the row is really gone, and stays gone.
        assert_eq!(
            title(keep_entered(&mut entered, "player", None, false)),
            None
        );
        assert_eq!(
            title(keep_entered(&mut entered, "player", None, true)),
            None
        );
    }

    #[test]
    fn example_process_answers_queries_notifies_and_returns_stay() {
        let _guard = TEST_NOTIFY_LOCK.lock().unwrap();
        if !std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            eprintln!("skipping Python extension integration test: python3 not found");
            return;
        }
        let notify = Notify::new();
        let config = Config::default();
        let context = test_context(&config);
        let icons = IconCache::new(config.clone(), notify.clone());
        let manifest = Manifest {
            name: "hello",
            title: "Hello",
            path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/examples/hello"),
            exec: Some(vec!["python3".into(), "main.py".into()]),
            search: true,
            mode: true,
            layout: crate::providers::Layout::List,
            placeholder: None,
            commands: Vec::new(),
            text_actions: Vec::new(),
            settings: serde_json::json!({}),
        };
        let bundled_dir = Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("extensions"));
        let mut provider =
            ExtensionProvider::with_bundled_dir(manifest, notify.clone(), icons, bundled_dir);

        let mut changes = crate::providers::changes();
        let (send, receive) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let changed = iced::futures::executor::block_on(changes.next()).is_some();
            let _ = send.send(changed);
        });
        provider.search("hello", &context);
        let notified = receive.recv_timeout(Duration::from_secs(5)).is_ok();
        if !notified {
            notify.changed();
        }
        waiter.join().unwrap();
        assert!(notified, "example process did not notify after results");

        let rows = provider.search("hello", &context);
        assert_eq!(provider.host.as_ref().unwrap().latest_id(), 1);
        assert!(
            rows.iter()
                .any(|row| row.title == "Hello from an extension")
        );
        provider.search("hello", &context);
        assert_eq!(provider.host.as_ref().unwrap().latest_id(), 1);
        assert!(matches!(
            provider.activate(
                &ExtensionProvider::item_key("hello-result"),
                "default",
                &context
            ),
            Effect::Stay
        ));
        assert!(provider.last_sent.is_none());
        provider.search("hello", &context);
        assert_eq!(provider.host.as_ref().unwrap().latest_id(), 2);
    }
}
