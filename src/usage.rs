//! What the user picked before: which rows, for which typed text, and with which action.
//! Kept next to the launch history in `$XDG_STATE_HOME/flint`.

use crate::history::{History, write_atomic};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// Typed text longer than this is not learned from.
const MAX_QUERY_CHARS: usize = 16;
/// Remembered actions kept; the ones used longest ago go first.
const MAX_ACTIONS: usize = 2048;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Chosen {
    action: String,
    /// Counts up with every choice, so the oldest can be dropped.
    order: u64,
}

#[derive(Debug, Default)]
pub struct Usage {
    /// How often a row was run, by [`crate::results::Row::id`].
    uses: History,
    /// How often a row was run for a typed text and each of its beginnings.
    picks: History,
    /// The action last picked for a row.
    actions: HashMap<String, Chosen>,
    actions_path: Option<PathBuf>,
    /// How often a target was picked, by what it was picked for.
    targets: History,
}

impl Usage {
    pub fn load() -> Self {
        let actions_path = History::path().map(|path| path.with_file_name("actions.json"));
        let actions = actions_path
            .as_deref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            uses: History::load_named("usage.json"),
            picks: History::load_named("picks.json"),
            targets: History::load_named("targets.json"),
            actions,
            actions_path,
        }
    }

    /// Records that row `id` was run after typing `query`.
    pub fn record(&mut self, id: &str, query: &str) {
        self.uses.record(id);
        let query = fold(query);
        if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
            return;
        }
        let keys: Vec<String> = query
            .char_indices()
            .map(|(at, c)| pick_key(&query[..at + c.len_utf8()], id))
            .collect();
        self.picks.record_all(keys.iter().map(String::as_str));
    }

    /// How much row `id` was run before, as [`History::frecency`].
    pub fn uses(&self, id: &str) -> f32 {
        self.uses.frecency(id)
    }

    /// How much row `id` was run before for text starting with `query`.
    pub fn picks(&self, id: &str, query: &str) -> f32 {
        let query = fold(query);
        if query.is_empty() {
            return 0.0;
        }
        self.picks.frecency(&pick_key(&query, id))
    }

    /// Records that `target` was picked within `scope`.
    pub fn aim(&mut self, scope: &str, target: &str) {
        self.targets.record(&pick_key(scope, target));
    }

    /// How much `target` was picked within `scope` before.
    pub fn aimed(&self, scope: &str, target: &str) -> f32 {
        self.targets.frecency(&pick_key(scope, target))
    }

    /// Remembers `action` as what Enter runs on row `id`.
    pub fn choose(&mut self, id: &str, action: &str) {
        let order = self.actions.values().map(|c| c.order).max().unwrap_or(0) + 1;
        self.actions.insert(
            id.to_owned(),
            Chosen {
                action: action.to_owned(),
                order,
            },
        );
        if self.actions.len() > MAX_ACTIONS {
            let mut orders: Vec<u64> = self.actions.values().map(|c| c.order).collect();
            orders.sort_unstable();
            let cut = orders[orders.len() - MAX_ACTIONS / 2];
            self.actions.retain(|_, chosen| chosen.order >= cut);
        }
        let Some(path) = &self.actions_path else {
            return;
        };
        let saved = serde_json::to_vec_pretty(&self.actions)
            .map_err(std::io::Error::from)
            .and_then(|json| write_atomic(path, &json));
        if let Err(e) = saved {
            eprintln!("flint: cannot save chosen actions: {e}");
        }
    }

    /// The action last picked for row `id`.
    pub fn chosen(&self, id: &str) -> Option<&str> {
        self.actions.get(id).map(|chosen| chosen.action.as_str())
    }
}

fn fold(query: &str) -> String {
    query.trim().to_lowercase()
}

fn pick_key(query: &str, id: &str) -> String {
    format!("{query}\t{id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_are_learned_for_the_typed_text_and_its_beginnings() {
        let mut usage = Usage::default();
        usage.record("app/steam", " Ste ");
        assert!(usage.picks("app/steam", "s") > 0.0);
        assert!(usage.picks("app/steam", "STE") > 0.0);
        assert_eq!(usage.picks("app/steam", "stea"), 0.0);
        assert_eq!(usage.picks("app/firefox", "s"), 0.0);
        assert_eq!(usage.picks("app/steam", ""), 0.0);
        assert!(usage.uses("app/steam") > 0.0);
    }

    #[test]
    fn targets_are_remembered_within_their_scope() {
        let mut usage = Usage::default();
        usage.aim("files/open-with/pdf", "firefox");
        assert!(usage.aimed("files/open-with/pdf", "firefox") > 0.0);
        assert_eq!(usage.aimed("files/open-with/txt", "firefox"), 0.0);
        assert_eq!(usage.aimed("files/open-with/pdf", "mpv"), 0.0);
    }

    #[test]
    fn long_text_counts_as_use_only() {
        let mut usage = Usage::default();
        usage.record("web/x", "a rather long search text");
        assert_eq!(usage.picks("web/x", "a"), 0.0);
        assert!(usage.uses("web/x") > 0.0);
    }

    #[test]
    fn the_last_chosen_action_wins_and_old_ones_are_dropped() {
        let mut usage = Usage::default();
        usage.choose("a", "copy");
        usage.choose("a", "open");
        assert_eq!(usage.chosen("a"), Some("open"));
        for i in 0..=MAX_ACTIONS {
            usage.choose(&format!("row{i}"), "copy");
        }
        assert!(usage.actions.len() <= MAX_ACTIONS);
        assert_eq!(usage.chosen("a"), None);
        assert_eq!(usage.chosen(&format!("row{MAX_ACTIONS}")), Some("copy"));
    }
}
