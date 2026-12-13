//! Launcher providers contribute searchable rows and optional dedicated modes.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use iced::futures::StreamExt;
use iced::futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use iced::widget::{image, svg};
use serde::Deserialize;

use crate::compositor::Compositor;
use crate::config::Config;
use crate::screenshot::Kind;
use crate::usage::Usage;

pub(crate) mod calc;
pub(crate) mod clipboard_history;
pub(crate) mod dmenu;
pub(crate) mod files;
pub(crate) mod screenshot;

const MAX_MODE_ROWS: usize = 50;

static RECEIVER: Mutex<Option<UnboundedReceiver<()>>> = Mutex::new(None);

#[derive(Clone)]
pub struct Notify {
    sender: UnboundedSender<()>,
}

impl Notify {
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded();
        *RECEIVER.lock().expect("provider receiver lock poisoned") = Some(receiver);
        Self { sender }
    }

    pub fn changed(&self) {
        let _ = self.sender.unbounded_send(());
    }
}

pub fn changes() -> iced::futures::stream::BoxStream<'static, ()> {
    let receiver = RECEIVER
        .lock()
        .expect("provider receiver lock poisoned")
        .take();
    match receiver {
        Some(receiver) => receiver.boxed(),
        None => iced::futures::stream::empty().boxed(),
    }
}

/// What a provider row looks like and how it is run.
pub struct Item {
    /// Provider-defined; handed back to `activate`.
    pub key: String,
    pub title: String,
    /// Char indices of `title` to highlight, ascending.
    pub highlight: Vec<u32>,
    pub detail: String,
    /// Right-hand label, e.g. "Command".
    pub kind: &'static str,
    /// What the row can do. The first runs on Enter; never empty.
    pub actions: Vec<Action>,
    /// Whether the row can be stepped into; its provider then answers [`Provider::children`].
    pub enter: bool,
    pub icon: Icon,
    pub preview: Option<std::path::PathBuf>,
    /// Ranking against apps/windows in the main search (nucleo scores). Ignored
    /// in a mode, where `list` order is kept.
    pub score: f32,
}

/// A key that runs an action directly, without picking it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    ShiftEnter,
    Delete,
}

impl Shortcut {
    pub fn label(self) -> &'static str {
        match self {
            Self::ShiftEnter => "⇧↵",
            Self::Delete => "Del",
        }
    }
}

/// One thing a row can do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    /// Provider-defined; handed back to `activate`.
    pub id: &'static str,
    /// Shown to the user, e.g. "Run", "Copy result".
    pub label: &'static str,
    pub shortcut: Option<Shortcut>,
    /// What the action needs picked before it can run, named as the empty target tile
    /// shows it, e.g. "Workspace".
    pub target: Option<&'static str>,
}

/// Something an action can be aimed at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// Handed back to `activate_on`.
    pub key: String,
    pub title: String,
    pub detail: String,
}

impl Action {
    pub const fn new(id: &'static str, label: &'static str) -> Self {
        Self {
            id,
            label,
            shortcut: None,
            target: None,
        }
    }

    pub const fn target(mut self, kind: &'static str) -> Self {
        self.target = Some(kind);
        self
    }

    pub const fn shortcut(mut self, shortcut: Shortcut) -> Self {
        self.shortcut = Some(shortcut);
        self
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    #[default]
    List,
    Grid,
}

#[derive(Clone)]
pub enum Icon {
    None,
    Image(image::Handle),
    Symbol(svg::Handle),
}

pub struct Mode<'a> {
    pub name: &'static str,
    pub label: Cow<'a, str>,
    pub layout: Layout,
    pub placeholder: Option<Cow<'a, str>>,
}

pub struct Context<'a> {
    #[allow(dead_code)]
    pub config: &'a Config,
    #[allow(dead_code)]
    pub compositor: Option<&'a Arc<dyn Compositor>>,
}

pub enum Effect {
    Hide,
    Stay,
    Enter(&'static str),
    /// Steps into the row the action ran on, as the Right arrow does.
    Browse,
    /// Replaces what is typed and keeps the launcher open.
    Query(String),
    Screenshot(Kind),
}

pub trait Provider: Send {
    /// Stable name, unique among providers; part of the ids usage is remembered under.
    fn name(&self) -> &str;

    /// Whether what the user runs here may be remembered. Not for rows that hold the
    /// user's own data (clipboard entries, piped-in lines) or never come back.
    fn learns(&self) -> bool {
        true
    }

    /// Whether rows the user runs more often should be listed first. Not for providers
    /// whose order means something (newest first) or that rank by their own history.
    fn ranks_by_use(&self) -> bool {
        true
    }

    /// Rows merged into the main search. Called on every keystroke: must not block (read cached state only).
    fn search(&mut self, _query: &str, _cx: &Context) -> Vec<Item> {
        Vec::new()
    }

    /// The mode this provider owns, if any.
    fn mode(&self) -> Option<Mode<'_>> {
        None
    }

    /// Rows inside the provider's mode, in display order, filtered by `query` (may be empty).
    fn list(&mut self, _query: &str, _cx: &Context) -> Vec<Item> {
        Vec::new()
    }

    /// Runs `action` (an [`Action::id`] the row listed) on a row this provider produced.
    /// Must not block.
    fn activate(&mut self, key: &str, action: &str, cx: &Context) -> Effect;

    /// What `action` (one with an [`Action::target`]) can be aimed at on this row.
    fn targets(&mut self, _key: &str, _action: &str, _cx: &Context) -> Vec<Choice> {
        Vec::new()
    }

    /// What this provider has of `kind` (an [`Action::target`], e.g. "File") for `query`,
    /// as targets for rows that are not its own; `None` when it has no such thing. Called
    /// on every keystroke: must not block.
    fn choices(&mut self, _kind: &str, _query: &str, _cx: &Context) -> Option<Vec<Choice>> {
        None
    }

    /// One of this provider's `choices` was used as the target of another row.
    fn chose(&mut self, _key: &str) {}

    /// Runs `action` on a row with the picked [`Choice::key`]. Must not block.
    fn activate_on(&mut self, key: &str, action: &str, _target: &str, cx: &Context) -> Effect {
        self.activate(key, action, cx)
    }

    /// What this provider can do with any text the user typed, offered on the Text row.
    /// Called on every keystroke: must not block.
    fn text_actions(&self) -> Vec<Action> {
        Vec::new()
    }

    /// The one of `text_actions` that Enter should run before the user picked another.
    fn text_default(&self) -> Option<&str> {
        None
    }

    /// What a text action with an [`Action::target`] can be aimed at for `text`.
    fn text_targets(&mut self, _action: &str, _text: &str, _cx: &Context) -> Vec<Choice> {
        Vec::new()
    }

    /// Runs one of `text_actions` on `text`, with the picked [`Choice::key`] when the
    /// action takes a target. Must not block.
    fn act_on_text(
        &mut self,
        _action: &str,
        _text: &str,
        _target: Option<&str>,
        _cx: &Context,
    ) -> Effect {
        Effect::Stay
    }

    /// Handles Enter when there is no row to activate.
    /// What stepping into the row `key` lists, narrowed by `query`, best first. `None` once
    /// the row is gone or cannot be stepped into. Runs on every keystroke, like `list`.
    fn children(&mut self, _key: &str, _query: &str, _cx: &Context) -> Option<Vec<Item>> {
        None
    }

    fn activate_empty(&mut self, _query: &str, _cx: &Context) -> Option<Effect> {
        None
    }

    /// Called when the launcher is shown, e.g. to refresh cached state in the background.
    fn shown(&mut self) {}
}

/// Every provider, in registration order. New providers add one line here.
pub fn all(notify: Notify, dmenu: dmenu::Dmenu) -> Vec<Box<dyn Provider>> {
    let mut providers: Vec<Box<dyn Provider>> = vec![
        Box::new(calc::Calculator::new()),
        Box::new(screenshot::Screenshots),
        Box::new(dmenu),
        Box::new(clipboard_history::ClipboardHistory::new(notify.clone())),
        Box::new(files::Files::new(notify.clone())),
    ];
    providers.extend(crate::extensions::load(notify, &Config::load()));
    providers
}

pub fn rank_mode(
    provider_index: usize,
    provider: &mut dyn Provider,
    query: &str,
    usage: &Usage,
    cx: &Context<'_>,
) -> Vec<crate::results::Row> {
    let items = provider.list(query, cx);
    let mut rows: Vec<crate::results::Row> = items
        .into_iter()
        .map(|item| crate::results::provider_row(provider_index, provider.name(), item, usage))
        .collect();
    if provider.ranks_by_use() {
        // Stable, so rows never run keep the provider's order.
        let learned = |row: &crate::results::Row| match query.trim().is_empty() {
            true => usage.uses(&row.id),
            false => usage.picks(&row.id, query),
        };
        rows.sort_by(|a, b| learned(b).total_cmp(&learned(a)));
    }
    rows.truncate(MAX_MODE_ROWS);
    rows
}

/// The rows inside the row `key` of a provider, in the provider's order.
pub fn rank_children(
    provider_index: usize,
    provider: &mut dyn Provider,
    key: &str,
    query: &str,
    usage: &Usage,
    cx: &Context<'_>,
) -> Option<Vec<crate::results::Row>> {
    let mut rows: Vec<crate::results::Row> = provider
        .children(key, query, cx)?
        .into_iter()
        .map(|item| crate::results::provider_row(provider_index, provider.name(), item, usage))
        .collect();
    rows.truncate(MAX_MODE_ROWS);
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ordered;

    impl Provider for Ordered {
        fn name(&self) -> &str {
            "ordered"
        }

        fn mode(&self) -> Option<Mode<'_>> {
            Some(Mode {
                name: "ordered",
                label: "Ordered".into(),
                layout: Layout::List,
                placeholder: None,
            })
        }

        fn list(&mut self, _query: &str, _cx: &Context) -> Vec<Item> {
            ["third", "first", "second"]
                .into_iter()
                .map(|title| Item {
                    key: title.into(),
                    title: title.into(),
                    highlight: Vec::new(),
                    detail: String::new(),
                    kind: "Test",
                    actions: vec![Action::new("default", "Run")],
                    enter: false,
                    icon: Icon::None,
                    preview: None,
                    score: 0.0,
                })
                .collect()
        }

        fn children(&mut self, key: &str, query: &str, cx: &Context) -> Option<Vec<Item>> {
            (key == "first").then(|| {
                let mut rows = self.list(query, cx);
                rows.retain(|row| row.title.contains(query));
                rows
            })
        }

        fn activate(&mut self, _key: &str, _action: &str, _cx: &Context) -> Effect {
            Effect::Hide
        }
    }

    #[test]
    fn children_keep_the_providers_order_and_stop_at_a_row_without_any() {
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let usage = Usage::default();
        let inside = |key: &str, query: &str| -> Option<Vec<String>> {
            rank_children(1, &mut Ordered, key, query, &usage, &cx)
                .map(|rows| rows.into_iter().map(|row| row.title).collect())
        };
        assert_eq!(inside("first", "").unwrap(), ["third", "first", "second"]);
        assert_eq!(inside("first", "ir").unwrap(), ["third", "first"]);
        assert!(inside("first", "zzz").unwrap().is_empty());
        assert!(inside("second", "").is_none());
    }

    #[test]
    fn mode_rows_keep_list_order() {
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let mut provider = Ordered;
        assert_eq!(provider.mode().unwrap().name, "ordered");
        let rows = rank_mode(2, &mut provider, "", &Usage::default(), &cx);
        assert_eq!(
            rows.iter()
                .map(|row| row.title.as_str())
                .collect::<Vec<_>>(),
            ["third", "first", "second"]
        );
        assert!(rows.iter().all(|row| matches!(
            &row.target,
            crate::results::Target::Provider { provider: 2, .. }
        )));
    }

    #[test]
    fn mode_rows_run_before_come_first() {
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let titles = |usage: &Usage, query: &str| -> Vec<String> {
            rank_mode(0, &mut Ordered, query, usage, &cx)
                .into_iter()
                .map(|row| row.title)
                .collect()
        };
        let mut usage = Usage::default();
        usage.record("ordered/second", "se");
        assert_eq!(titles(&usage, ""), ["second", "third", "first"]);
        assert_eq!(titles(&usage, "s"), ["second", "third", "first"]);
        // Learned for other text only: the provider's order stands.
        assert_eq!(titles(&usage, "x"), ["third", "first", "second"]);
    }
}
