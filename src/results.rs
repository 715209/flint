//! Turns a query into the ranked list of rows the launcher shows.

use crate::apps::AppIndex;
use crate::compositor::WindowInfo;
use crate::history::History;
use crate::providers::{Action, Context, Icon, Item, Provider};
use crate::search::Matcher;
use crate::usage::Usage;
use std::path::PathBuf;

/// Upper bound on ranked results kept per query; the list scrolls within these.
const MAX_RESULTS: usize = 50;

/// A row picked often for the typed text scores up to this many times more on top.
const MAX_PICK_BOOST: f32 = 4.0;

/// Id of the window action that takes a workspace as its target.
pub const MOVE_TO_WORKSPACE: &str = "move-to-workspace";
/// Id of the window action that takes an output as its target.
pub const MOVE_TO_MONITOR: &str = "move-to-monitor";
/// Id of the app action that takes a file as its target.
pub const OPEN_FILE: &str = "open-file";

#[derive(Debug, Clone)]
pub enum Target {
    /// Index into [`AppIndex::apps`].
    App(usize),
    Window(u64),
    Provider {
        provider: usize,
        key: String,
    },
    /// What was typed, as a subject of its own.
    Text(String),
}

#[derive(Clone)]
pub struct Row {
    /// What usage of the row is remembered under; the same across restarts where the
    /// thing is. A window goes by its app, since window ids don't last.
    pub id: String,
    pub target: Target,
    pub title: String,
    /// Char indices of `title` to highlight, ascending.
    pub highlight: Vec<u32>,
    pub detail: String,
    pub kind: &'static str,
    /// The first runs on Enter; never empty.
    pub actions: Vec<Action>,
    /// Whether the Right arrow steps into the row.
    pub enter: bool,
    pub icon: Icon,
    pub preview: Option<PathBuf>,
}

pub fn rank(
    query: &str,
    index: &AppIndex,
    windows: &[WindowInfo],
    history: &History,
    usage: &Usage,
    providers: &mut [Box<dyn Provider>],
    cx: &Context<'_>,
) -> Vec<Row> {
    let query = query.trim();
    let mut scored: Vec<(f32, Row)> = Vec::new();

    if query.is_empty() {
        // Most used apps first; open windows are only shown once the user types.
        for (i, app) in index.apps.iter().enumerate() {
            scored.push((
                history.frecency(&app.id),
                app_row(i, index, Vec::new(), usage, cx.config.files.enabled),
            ));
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
            scored.push((
                score * boost,
                app_row(i, index, highlight, usage, cx.config.files.enabled),
            ));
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
                    id: format!("window/{}", window.app_id),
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
                        Action::new(MOVE_TO_MONITOR, "Move to Monitor…").target("Monitor"),
                        Action::new("fullscreen", "Toggle Fullscreen"),
                        Action::new("maximize", "Toggle Maximized"),
                        Action::new("floating", "Toggle Floating"),
                        Action::new("screenshot", "Screenshot"),
                    ],
                    enter: false,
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
            let score = item.score;
            let row = provider_row(provider, provider_impl.name(), item, usage);
            let boost = match provider_impl.ranks_by_use() {
                true => 1.0 + usage.uses(&row.id).min(10.0) * 0.05,
                false => 1.0,
            };
            scored.push((score * boost, row));
        }
    }
    // What was picked for this text before counts for more than how well it matches.
    for (score, row) in &mut scored {
        *score *= 1.0 + usage.picks(&row.id, query).min(MAX_PICK_BOOST);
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
    let mut rows: Vec<Row> = scored.into_iter().map(|(_, row)| row).collect();
    if !query.is_empty() {
        // Always last: one Up from the top, and never above something that matched.
        rows.truncate(MAX_RESULTS - 1);
        rows.push(crate::text::row(query, providers, usage));
    }
    rows.truncate(MAX_RESULTS);
    rows
}

pub(crate) fn provider_row(provider: usize, name: &str, item: Item, usage: &Usage) -> Row {
    let id = format!("{name}/{}", item.key);
    let actions = remembered(&id, item.actions, usage);
    Row {
        id,
        target: Target::Provider {
            provider,
            key: item.key,
        },
        title: item.title,
        highlight: item.highlight,
        detail: item.detail,
        kind: item.kind,
        actions,
        enter: item.enter,
        icon: item.icon,
        preview: item.preview,
    }
}

/// `actions` with the one picked last time for row `id` first: it is what Enter runs.
fn remembered(id: &str, mut actions: Vec<Action>, usage: &Usage) -> Vec<Action> {
    if let Some(at) = usage
        .chosen(id)
        .and_then(|chosen| actions.iter().position(|action| action.id == chosen))
    {
        actions[..=at].rotate_right(1);
    }
    actions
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

fn app_row(i: usize, index: &AppIndex, highlight: Vec<u32>, usage: &Usage, files: bool) -> Row {
    let app = &index.apps[i];
    let id = format!("app/{}", app.id);
    let mut actions = vec![Action::new("open", "Open")];
    actions.extend(app.actions.iter().map(|a| Action::new(a.id, a.name)));
    // Its targets come from the file index.
    if files && app.opens_files() {
        actions.push(Action::new(OPEN_FILE, "Open File…").target("File"));
    }
    Row {
        actions: remembered(&id, actions, usage),
        id,
        target: Target::App(i),
        title: app.name.clone(),
        highlight,
        detail: app
            .generic_name
            .clone()
            .or_else(|| app.comment.clone())
            .unwrap_or_default(),
        kind: "Application",
        enter: false,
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
        let usage = Usage::default();
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let mut providers = vec![Box::new(Screenshots) as Box<dyn Provider>];
        assert!(rank("", &index, &[], &history, &usage, &mut providers, &cx).is_empty());
        let rows = rank("shot", &index, &[], &history, &usage, &mut providers, &cx);
        assert_eq!(rows.len(), 4);
        assert!(rows[..3].iter().all(|r| r.kind == "Command"));
        let rows = rank(
            "shot reg",
            &index,
            &[],
            &history,
            &usage,
            &mut providers,
            &cx,
        );
        assert!(matches!(
            &rows[0].target,
            Target::Provider { key, .. } if key == "region"
        ));
    }

    #[test]
    fn what_was_picked_for_the_text_before_comes_first() {
        let (index, history) = (AppIndex::default(), History::default());
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let mut providers = vec![Box::new(Screenshots) as Box<dyn Provider>];
        let mut ids = |usage: &Usage, query: &str| -> Vec<String> {
            rank(query, &index, &[], &history, usage, &mut providers, &cx)
                .into_iter()
                .map(|row| row.id)
                .collect()
        };
        let mut usage = Usage::default();
        let other = ids(&usage, "sh").remove(2);
        usage.record(&other, "sho");
        assert_eq!(ids(&usage, "sh")[0], other);
    }

    #[test]
    fn the_action_picked_last_time_goes_first() {
        let item = || Item {
            key: "a.txt".into(),
            title: "a.txt".into(),
            highlight: Vec::new(),
            detail: String::new(),
            kind: "File",
            actions: vec![
                Action::new("open", "Open"),
                Action::new("reveal", "Show in Folder"),
                Action::new("copy", "Copy Path"),
            ],
            enter: false,
            icon: Icon::None,
            preview: None,
            score: 0.0,
        };
        let ids = |usage: &Usage| -> Vec<&str> {
            provider_row(0, "files", item(), usage)
                .actions
                .iter()
                .map(|action| action.id)
                .collect()
        };
        let mut usage = Usage::default();
        assert_eq!(ids(&usage), ["open", "reveal", "copy"]);
        usage.choose("files/a.txt", "copy");
        assert_eq!(ids(&usage), ["copy", "open", "reveal"]);
        // An action the row no longer offers changes nothing.
        usage.choose("files/a.txt", "gone");
        assert_eq!(ids(&usage), ["open", "reveal", "copy"]);
    }

    #[test]
    fn an_app_lists_its_own_actions_and_remembers_the_one_picked() {
        let text = "[Desktop Entry]\nType=Application\nName=Fx\nExec=fx %u\nActions=private;\n\
            [Desktop Action private]\nName=New Private Window\nExec=fx --private-window\n";
        let index = AppIndex {
            apps: vec![
                crate::apps::tests::entry("fx", text),
                crate::apps::tests::entry(
                    "game",
                    "[Desktop Entry]\nType=Application\nName=Game\nExec=game\n",
                ),
            ],
            ..AppIndex::default()
        };
        let labels = |usage: &Usage, app: usize| -> Vec<&str> {
            let row = app_row(app, &index, Vec::new(), usage, true);
            row.actions.iter().map(|action| action.label).collect()
        };
        let mut usage = Usage::default();
        assert_eq!(
            labels(&usage, 0),
            ["Open", "New Private Window", "Open File…"]
        );
        assert_eq!(labels(&usage, 1), ["Open"]);
        usage.choose("app/fx", "action:private");
        assert_eq!(
            labels(&usage, 0),
            ["New Private Window", "Open", "Open File…"]
        );
        let row = app_row(0, &index, Vec::new(), &usage, true);
        assert_eq!(row.actions[2].target, Some("File"));
        let row = app_row(0, &index, Vec::new(), &usage, false);
        assert_eq!(row.actions.len(), 2);
    }

    #[test]
    fn typed_text_is_always_the_last_row() {
        let (index, history) = (AppIndex::default(), History::default());
        let usage = Usage::default();
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let mut providers = vec![Box::new(Screenshots) as Box<dyn Provider>];
        let mut rank = |query| rank(query, &index, &[], &history, &usage, &mut providers, &cx);
        assert!(rank("  ").is_empty());

        let rows = rank(" nothing matches this ");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "Text");
        assert_eq!(rows[0].title, "nothing matches this");
        assert!(matches!(&rows[0].target, Target::Text(text) if text == "nothing matches this"));

        let rows = rank("shot");
        assert!(rows.len() > 1);
        assert_eq!(rows.iter().filter(|row| row.kind == "Text").count(), 1);
        assert_eq!(rows.last().unwrap().kind, "Text");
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
