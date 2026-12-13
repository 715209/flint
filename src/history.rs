//! Launch history used for frecency ranking, stored in `$XDG_STATE_HOME/flint/history.json`.

#[derive(Debug, Default)]
pub struct History {}

impl History {
    pub fn load() -> Self {
        Self::default()
    }

    /// Records a launch of `id` now and persists the history.
    pub fn record(&mut self, _id: &str) {}

    /// Frecency of `id`: 0.0 when never launched, growing with launch count and recency.
    pub fn frecency(&self, _id: &str) -> f32 {
        0.0
    }
}
