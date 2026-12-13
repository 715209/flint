//! Fuzzy matching.

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Utf32Str};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Higher is better.
    pub score: u32,
    /// Char indices into the haystack that matched, ascending, for highlighting.
    pub indices: Vec<u32>,
}

pub struct Matcher {
    pattern: Pattern,
    matcher: nucleo_matcher::Matcher,
    chars: Vec<char>,
}

impl Matcher {
    /// Prepares a matcher for `query` (smart case, unicode normalization).
    ///
    /// Whitespace separates words that must all match, in any order.
    pub fn new(query: &str) -> Self {
        Self {
            pattern: Pattern::new(
                query,
                CaseMatching::Smart,
                Normalization::Smart,
                AtomKind::Fuzzy,
            ),
            matcher: nucleo_matcher::Matcher::new(Config::DEFAULT),
            chars: Vec::new(),
        }
    }

    /// Scores `haystack`, or `None` when it does not match.
    pub fn score(&mut self, haystack: &str) -> Option<Match> {
        // One slot per `char` (rather than per grapheme) keeps the indices usable with
        // `str::chars`.
        let haystack = if haystack.is_ascii() {
            Utf32Str::Ascii(haystack.as_bytes())
        } else {
            self.chars.clear();
            self.chars.extend(haystack.chars());
            Utf32Str::Unicode(&self.chars)
        };
        let mut indices = Vec::new();
        let score = self
            .pattern
            .indices(haystack, &mut self.matcher, &mut indices)?;
        indices.sort_unstable();
        indices.dedup();
        Some(Match { score, indices })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matched(query: &str, haystack: &str) -> Option<String> {
        let m = Matcher::new(query).score(haystack)?;
        let chars: Vec<char> = haystack.chars().collect();
        Some(m.indices.iter().map(|&i| chars[i as usize]).collect())
    }

    #[test]
    fn indices_point_at_matched_chars() {
        let m = Matcher::new("efox").score("Firefox").unwrap();
        assert_eq!(m.indices, vec![3, 4, 5, 6]);
        assert_eq!(matched("ff", "Firefox").as_deref(), Some("Ff"));
    }

    #[test]
    fn indices_are_char_indices_for_non_ascii() {
        let m = Matcher::new("cafe").score("Über Café").unwrap();
        assert_eq!(m.indices, vec![5, 6, 7, 8]);
    }

    #[test]
    fn smart_case() {
        assert!(Matcher::new("fire").score("Firefox").is_some());
        assert!(Matcher::new("Fire").score("Firefox").is_some());
        assert!(Matcher::new("FIRE").score("Firefox").is_none());
    }

    #[test]
    fn words_match_in_any_order() {
        let m = Matcher::new("code vs").score("VS Code").unwrap();
        assert_eq!(m.indices, vec![0, 1, 3, 4, 5, 6]);
    }

    #[test]
    fn non_match_and_ranking() {
        let mut m = Matcher::new("term");
        assert!(m.score("Firefox").is_none());
        let exact = m.score("Terminal").unwrap().score;
        let scattered = m.score("Text Editor Remote").unwrap().score;
        assert!(exact > scattered);
    }

    #[test]
    fn empty_query_matches_everything() {
        let m = Matcher::new("").score("Firefox").unwrap();
        assert!(m.indices.is_empty());
    }
}
