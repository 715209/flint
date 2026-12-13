//! Launch history used for frecency ranking, stored in `$XDG_STATE_HOME/flint/history.json`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Entries kept; beyond this the least used half is dropped.
const MAX_ENTRIES: usize = 8192;

/// A launch counts half as much after this long.
const HALF_LIFE_SECS: f64 = 7.0 * 24.0 * 3600.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// Total launches.
    count: u32,
    /// Launch count with every launch decayed to `last`.
    score: f64,
    /// Unix seconds of the latest launch.
    last: u64,
}

#[derive(Debug, Default)]
pub struct History {
    entries: HashMap<String, Entry>,
    path: Option<PathBuf>,
}

impl History {
    pub fn path() -> Option<PathBuf> {
        Some(dirs::state_dir()?.join("flint/history.json"))
    }

    pub fn load() -> Self {
        Self::load_from(Self::path())
    }

    /// A separate history kept in `name` next to the launch history.
    pub fn load_named(name: &str) -> Self {
        Self::load_from(Self::path().map(|path| path.with_file_name(name)))
    }

    fn load_from(path: Option<PathBuf>) -> Self {
        let entries = path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self { entries, path }
    }

    /// Records a launch of `id` now and persists the history.
    pub fn record(&mut self, id: &str) {
        self.record_all([id]);
    }

    /// Records a launch of every id now and persists the history once.
    pub fn record_all<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        let now = now();
        for id in ids {
            self.record_at(id, now);
        }
        self.prune(now);
        if let Err(e) = self.save() {
            eprintln!("flint: cannot save history: {e}");
        }
    }

    fn prune(&mut self, now: u64) {
        if self.entries.len() <= MAX_ENTRIES {
            return;
        }
        let mut ids: Vec<(f32, String)> = self
            .entries
            .keys()
            .map(|id| (self.frecency_at(id, now), id.clone()))
            .collect();
        ids.sort_by(|a, b| b.0.total_cmp(&a.0));
        let keep: std::collections::HashSet<String> = ids
            .into_iter()
            .take(MAX_ENTRIES / 2)
            .map(|(_, id)| id)
            .collect();
        self.entries.retain(|id, _| keep.contains(id));
    }

    /// Frecency of `id`: 0.0 when never launched, growing with launch count and recency.
    pub fn frecency(&self, id: &str) -> f32 {
        self.frecency_at(id, now())
    }

    fn record_at(&mut self, id: &str, now: u64) {
        let entry = self.entries.entry(id.to_owned()).or_insert(Entry {
            count: 0,
            score: 0.0,
            last: now,
        });
        entry.score = entry.score * decay(now.saturating_sub(entry.last)) + 1.0;
        entry.count = entry.count.saturating_add(1);
        entry.last = entry.last.max(now);
    }

    fn frecency_at(&self, id: &str, now: u64) -> f32 {
        self.entries.get(id).map_or(0.0, |e| {
            (e.score * decay(now.saturating_sub(e.last))) as f32
        })
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let json = serde_json::to_vec_pretty(&self.entries)?;
        write_atomic(path, &json)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn decay(age_secs: u64) -> f64 {
    0.5f64.powf(age_secs as f64 / HALF_LIFE_SECS)
}

/// Writes to a sibling temp file and renames it over `path`, so readers never see a
/// partial file.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 3600;
    const T0: u64 = 1_800_000_000;

    #[test]
    fn never_launched_is_zero() {
        assert_eq!(History::default().frecency_at("a", T0), 0.0);
    }

    #[test]
    fn the_least_used_half_is_dropped_when_full() {
        let mut h = History::default();
        for i in 0..=MAX_ENTRIES {
            h.record_at(&format!("once{i}"), T0);
        }
        h.record_at("often", T0);
        h.record_at("often", T0);
        h.prune(T0);
        assert!(h.entries.len() <= MAX_ENTRIES);
        assert!(h.frecency_at("often", T0) > 0.0);
    }

    #[test]
    fn more_launches_rank_higher() {
        let mut h = History::default();
        h.record_at("often", T0);
        h.record_at("often", T0 + 1);
        h.record_at("once", T0 + 2);
        assert!(h.frecency_at("often", T0 + 3) > h.frecency_at("once", T0 + 3));
    }

    #[test]
    fn recent_launches_rank_higher() {
        let mut h = History::default();
        h.record_at("old", T0);
        h.record_at("new", T0 + 10 * DAY);
        let now = T0 + 10 * DAY;
        assert!(h.frecency_at("new", now) > h.frecency_at("old", now));
    }

    #[test]
    fn recency_can_beat_count() {
        let mut h = History::default();
        for i in 0..3 {
            h.record_at("old", T0 + i);
        }
        let now = T0 + 60 * DAY;
        h.record_at("new", now);
        assert!(h.frecency_at("new", now) > h.frecency_at("old", now));
    }

    #[test]
    fn halves_after_half_life() {
        let mut h = History::default();
        h.record_at("a", T0);
        let f = h.frecency_at("a", T0 + 7 * DAY);
        assert!((f - 0.5).abs() < 1e-6);
    }

    #[test]
    fn persists_and_reloads() {
        let dir = std::env::temp_dir().join(format!("flint-history-{}", std::process::id()));
        let path = dir.join("nested/history.json");
        let mut h = History::load_from(Some(path.clone()));
        h.record("firefox");
        h.record("firefox");
        h.record("foot");

        let reloaded = History::load_from(Some(path.clone()));
        assert_eq!(reloaded.entries["firefox"].count, 2);
        assert!(reloaded.frecency("firefox") > reloaded.frecency("foot"));
        assert!(reloaded.frecency("foot") > 0.0);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftovers, ["history.json"]);

        std::fs::write(&path, b"not json").unwrap();
        assert!(History::load_from(Some(path)).entries.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
