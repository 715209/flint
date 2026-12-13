//! Fuzzy matching.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Higher is better.
    pub score: u32,
    /// Char indices into the haystack that matched, ascending, for highlighting.
    pub indices: Vec<u32>,
}

pub struct Matcher {}

impl Matcher {
    /// Prepares a matcher for `query` (smart case, unicode normalization).
    pub fn new(_query: &str) -> Self {
        Self {}
    }

    /// Scores `haystack`, or `None` when it does not match.
    pub fn score(&mut self, _haystack: &str) -> Option<Match> {
        None
    }
}
