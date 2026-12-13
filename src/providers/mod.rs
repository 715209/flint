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

pub(crate) mod calc;
pub(crate) mod clipboard_history;
pub(crate) mod dmenu;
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
    /// Footer label for Enter, e.g. "Run", "Copy result".
    pub action: &'static str,
    pub icon: Icon,
    pub preview: Option<std::path::PathBuf>,
    pub alt_action: Option<&'static str>,
    /// Ranking against apps/windows in the main search (nucleo scores). Ignored
    /// in a mode, where `list` order is kept.
    pub score: f32,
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
    Screenshot(Kind),
}

pub trait Provider: Send {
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

    /// Runs a row this provider produced.
    fn activate(&mut self, key: &str, cx: &Context) -> Effect;

    /// Handles Shift+Enter for a row with an alternate action.
    fn activate_alt(&mut self, _key: &str, _cx: &Context) -> Effect {
        Effect::Stay
    }

    /// Whether `remove` can delete this row (shows the Del hint).
    fn can_remove(&self, _key: &str) -> bool {
        false
    }

    /// Deletes a row this provider produced. Returns true if something was removed. Must not block.
    fn remove(&mut self, _key: &str) -> bool {
        false
    }

    /// Handles Enter when there is no row to activate.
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
    ];
    providers.extend(crate::extensions::load(notify, &Config::load()));
    providers
}

pub fn rank_mode(
    provider_index: usize,
    provider: &mut dyn Provider,
    query: &str,
    cx: &Context<'_>,
) -> Vec<crate::results::Row> {
    provider
        .list(query, cx)
        .into_iter()
        .take(MAX_MODE_ROWS)
        .map(|item| crate::results::Row {
            target: crate::results::Target::Provider {
                provider: provider_index,
                key: item.key,
            },
            title: item.title,
            highlight: item.highlight,
            detail: item.detail,
            kind: item.kind,
            action: item.action,
            icon: item.icon,
            preview: item.preview,
            alt_action: item.alt_action,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ordered;

    impl Provider for Ordered {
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
                    action: "Run",
                    icon: Icon::None,
                    preview: None,
                    alt_action: None,
                    score: 0.0,
                })
                .collect()
        }

        fn activate(&mut self, _key: &str, _cx: &Context) -> Effect {
            Effect::Hide
        }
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
        let rows = rank_mode(2, &mut provider, "", &cx);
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
}
