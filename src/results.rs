//! Turns a query into the ranked list of rows the launcher shows.

use crate::apps::AppIndex;
use crate::compositor::WindowInfo;
use crate::history::History;
use crate::providers::{Action, Context, Icon, Item, Provider};
use crate::search::Matcher;
use std::path::PathBuf;

/// Upper bound on ranked results kept per query; the list scrolls within these.
const MAX_RESULTS: usize = 50;

/// Id of the window action that takes a workspace as its target.
pub const MOVE_TO_WORKSPACE: &str = "move-to-workspace";

#[derive(Debug, Clone)]
pub enum Target {
    /// Index into [`AppIndex::apps`].
    App(usize),
    Window(u64),
    Provider {
        provider: usize,
        key: String,
    },
}

#[derive(Clone)]
pub struct Row {
    pub target: Target,
    pub title: String,
    /// Char indices of `title` to highlight, ascending.
    pub highlight: Vec<u32>,
    pub detail: String,
    pub kind: &'static str,
    /// The first runs on Enter; never empty.
    pub actions: Vec<Action>,
    pub icon: Icon,
    pub preview: Option<PathBuf>,
}

pub fn rank(
    query: &str,
    index: &AppIndex,
    windows: &[WindowInfo],
    history: &History,
    providers: &mut [Box<dyn Provider>],
    cx: &Context<'_>,
) -> Vec<Row> {
    let query = query.trim();
    let mut scored: Vec<(f32, Row)> = Vec::new();

    if query.is_empty() {
        // Most used apps first; open windows are only shown once the user types.
        for (i, app) in index.apps.iter().enumerate() {
            scored.push((history.frecency(&app.id), app_row(i, index, Vec::new())));
        }
        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.title.to_lowercase().cmp(&b.1.title.to_lowercase()))
        });
    } else {
        let mut matcher = Matcher::new(query);
        for (i, app) in index.apps.iter().enumerate() {
            let name = matcher.score(&app.name);
            // Secondary fields count for less than the name, never highlight, and only
            // match on word starts: fuzzy hits in a long comment are noise.
            let secondary = app
                .generic_name
                .iter()
                .chain(app.keywords.iter())
                .chain(app.comment.iter())
                .filter(|s| words_start_with(s, query))
                .filter_map(|s| matcher.score(s))
                .map(|m| m.score)
                .max();
            let (score, highlight) = match (name, secondary) {
                (Some(n), s) if n.score as f32 >= s.unwrap_or(0) as f32 * 0.6 => {
                    (n.score as f32, n.indices)
                }
                (_, Some(s)) => (s as f32 * 0.6, Vec::new()),
                (Some(n), None) => (n.score as f32, n.indices),
                (None, None) => continue,
            };
            let boost = 1.0 + history.frecency(&app.id).min(10.0) * 0.05;
            scored.push((score * boost, app_row(i, index, highlight)));
        }
        for window in windows {
            let app_name = index.by_app_id(&window.app_id).map(|a| a.name.as_str());
            let title = matcher.score(&window.title);
            let by_app = app_name
                .into_iter()
                .chain(Some(window.app_id.as_str()))
                .filter_map(|s| matcher.score(s))
                .map(|m| m.score)
                .max();
            let (score, highlight) = match (title, by_app) {
                (Some(t), a) if t.score >= a.unwrap_or(0) => (t.score as f32, t.indices),
                (_, Some(a)) => (a as f32, Vec::new()),
                _ => continue,
            };
            scored.push((
                // Slightly below an equally matching app, so the app row stays on top.
                score * 0.95,
                Row {
                    target: Target::Window(window.id),
                    title: if window.title.is_empty() {
                        app_name.unwrap_or(&window.app_id).to_string()
                    } else {
                        window.title.clone()
                    },
                    highlight,
                    detail: window.workspace.clone(),
                    kind: "Window",
                    actions: vec![
                        Action::new("focus", "Focus"),
                        Action::new("close", "Close"),
                        Action::new(MOVE_TO_WORKSPACE, "Move to Workspace…").target("Workspace"),
                    ],
                    icon: index
                        .by_app_id(&window.app_id)
                        .and_then(|a| a.icon.clone())
                        .map_or(Icon::None, Icon::Image),
                    preview: None,
                },
            ));
        }
    }

    for (provider, provider_impl) in providers.iter_mut().enumerate() {
        for item in provider_impl.search(query, cx) {
            scored.push((item.score, provider_row(provider, item)));
        }
    }
    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0).then_with(|| {
            if query.is_empty() {
                a.1.title.to_lowercase().cmp(&b.1.title.to_lowercase())
            } else {
                std::cmp::Ordering::Equal
            }
        })
    });
    scored.truncate(MAX_RESULTS);
    scored.into_iter().map(|(_, row)| row).collect()
}

fn provider_row(provider: usize, item: Item) -> Row {
    Row {
        target: Target::Provider {
            provider,
            key: item.key,
        },
        title: item.title,
        highlight: item.highlight,
        detail: item.detail,
        kind: item.kind,
        actions: item.actions,
        icon: item.icon,
        preview: item.preview,
    }
}

/// Whether every word of `query` starts some word of `text`, ignoring case and accents.
pub(crate) fn words_start_with(text: &str, query: &str) -> bool {
    let fold = |s: &str| -> String {
        s.chars()
            .map(nucleo_matcher::chars::normalize)
            .flat_map(char::to_lowercase)
            .collect()
    };
    let text = fold(text);
    query.split_whitespace().all(|q| {
        let q = fold(q);
        text.split(|c: char| !c.is_alphanumeric())
            .any(|word| word.starts_with(&q))
    })
}

fn app_row(i: usize, index: &AppIndex, highlight: Vec<u32>) -> Row {
    let app = &index.apps[i];
    Row {
        target: Target::App(i),
        title: app.name.clone(),
        highlight,
        detail: app
            .generic_name
            .clone()
            .or_else(|| app.comment.clone())
            .unwrap_or_default(),
        kind: "Application",
        actions: vec![Action::new("open", "Open")],
        icon: app.icon.clone().map_or(Icon::None, Icon::Image),
        preview: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::providers::screenshot::Screenshots;

    #[test]
    fn screenshot_commands_appear_only_when_searched() {
        let (index, history) = (AppIndex::default(), History::default());
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let mut providers = vec![Box::new(Screenshots) as Box<dyn Provider>];
        assert!(rank("", &index, &[], &history, &mut providers, &cx).is_empty());
        let rows = rank("shot", &index, &[], &history, &mut providers, &cx);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.kind == "Command"));
        let rows = rank("shot reg", &index, &[], &history, &mut providers, &cx);
        assert!(matches!(
            &rows[0].target,
            Target::Provider { key, .. } if key == "region"
        ));
    }

    #[test]
    fn secondary_fields_match_on_word_starts_only() {
        assert!(words_start_with("Web Browser", "bro"));
        assert!(words_start_with("Streaming/Recording Software", "rec soft"));
        assert!(words_start_with("Éditeur de texte", "editeur"));
        assert!(!words_start_with("Remote Desktop", "tmux"));
        assert!(!words_start_with("Logitech Unifying Receiver", "fire"));
    }
}
