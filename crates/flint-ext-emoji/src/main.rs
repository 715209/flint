use std::borrow::Cow;

use flint_extension::{Action, Effect, Extension, Handle, Item, Value, run};

const COPY: &str = "copy";
const TYPE: &str = "type";
const COPY_NAME: &str = "copy-name";
const COPY_CODE_POINT: &str = "copy-code-point";

const SYMBOLS: &[(&str, &str)] = &[
    ("✓", "check mark"),
    ("✗", "ballot x"),
    ("✘", "heavy ballot x"),
    ("←", "leftwards arrow"),
    ("↑", "upwards arrow"),
    ("→", "rightwards arrow"),
    ("↓", "downwards arrow"),
    ("↔", "left right arrow"),
    ("↕", "up down arrow"),
    ("⇒", "rightwards double arrow"),
    ("±", "plus-minus sign"),
    ("×", "multiplication sign"),
    ("÷", "division sign"),
    ("−", "minus sign"),
    ("≠", "not equal to"),
    ("≈", "almost equal to"),
    ("≤", "less-than or equal to"),
    ("≥", "greater-than or equal to"),
    ("∞", "infinity"),
    ("√", "square root"),
    ("∑", "n-ary summation"),
    ("∫", "integral"),
    ("€", "euro sign"),
    ("¢", "cent sign"),
    ("£", "pound sign"),
    ("¥", "yen sign"),
    ("₹", "indian rupee sign"),
    ("₩", "won sign"),
    ("₽", "ruble sign"),
    ("©", "copyright sign"),
    ("®", "registered sign"),
    ("°", "degree sign"),
    ("™", "trade mark sign"),
    ("•", "bullet"),
    ("…", "horizontal ellipsis"),
];

fn aliases(character: &str) -> &'static [&'static str] {
    match character {
        "❤" => &["love", "heavy black heart"],
        "🎉" => &["celebrate"],
        "✅" => &["check", "tick", "white heavy check mark"],
        "✓" => &["tick"],
        "✗" => &["cross"],
        _ => &[],
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn is_presentation_mark(character: char) -> bool {
    matches!(character, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

fn normalize_symbol(raw: &str) -> Cow<'_, str> {
    if raw.contains(is_presentation_mark) {
        Cow::Owned(
            raw.chars()
                .filter(|&character| !is_presentation_mark(character))
                .collect(),
        )
    } else {
        Cow::Borrowed(raw)
    }
}

struct Entry {
    character: &'static str,
    symbol: Cow<'static, str>,
    name: &'static str,
    phrases: Vec<Vec<String>>,
}

impl Entry {
    fn new(
        character: &'static str,
        name: &'static str,
        keywords: impl Iterator<Item = &'static str>,
    ) -> Self {
        let phrases = std::iter::once(name)
            .chain(keywords)
            .chain(aliases(character).iter().copied())
            .map(|phrase| words(&phrase.to_lowercase()).map(str::to_owned).collect())
            .collect();
        Self {
            character,
            symbol: normalize_symbol(character),
            name,
            phrases,
        }
    }

    fn matches(&self, terms: &[&str]) -> bool {
        terms.iter().all(|term| {
            self.phrases
                .iter()
                .flatten()
                .any(|word| word.starts_with(term))
        })
    }

    fn rank(&self, terms: &[&str]) -> (bool, bool, bool) {
        let exact_phrase = self.phrases.iter().any(|phrase| phrase == terms);
        let name_match = terms
            .iter()
            .all(|term| self.phrases[0].iter().any(|word| word.starts_with(term)));
        let exact_words = terms
            .iter()
            .all(|term| self.phrases.iter().flatten().any(|word| word == term));
        (!exact_phrase, !name_match, !exact_words)
    }
}

struct Emoji {
    catalog: Vec<Entry>,
    handle: Option<Handle>,
}

impl Emoji {
    fn new() -> Self {
        let mut catalog: Vec<_> = emojis::iter()
            .map(|emoji| {
                let sequence = emoji.as_str();
                let character = sequence
                    .strip_suffix('\u{fe0f}')
                    .filter(|base| base.chars().count() == 1)
                    .unwrap_or(sequence);
                let name = SYMBOLS
                    .iter()
                    .find(|&&(symbol, _)| character == symbol)
                    .map_or_else(|| emoji.name(), |&(_, name)| name);
                Entry::new(character, name, emoji.shortcodes())
            })
            .collect();
        for &(character, name) in SYMBOLS {
            if !catalog.iter().any(|entry| entry.character == character) {
                catalog.push(Entry::new(character, name, std::iter::empty()));
            }
        }
        Self {
            catalog,
            handle: None,
        }
    }

    fn symbol_matches(&self, query: &str) -> Vec<&Entry> {
        let symbol = normalize_symbol(query);
        if symbol.is_empty() {
            return Vec::new();
        }
        let mut exact = Vec::new();
        let mut partial = Vec::new();
        for entry in &self.catalog {
            if entry.symbol == symbol {
                exact.push(entry);
            } else if entry.symbol.contains(symbol.as_ref()) {
                partial.push(entry);
            }
        }
        if exact.is_empty() { partial } else { exact }
    }
}

impl Extension for Emoji {
    fn init(&mut self, _settings: &Value, handle: Handle) {
        self.handle = Some(handle);
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        let query = if mode {
            query
        } else if let Some(query) = query.strip_prefix(':') {
            query
        } else {
            return Vec::new();
        }
        .trim();
        let limit = if mode { 50 } else { 8 };
        let lowered = query.to_lowercase();
        let terms: Vec<_> = words(&lowered).collect();
        let matches = if !terms.is_empty() {
            let mut matches: Vec<_> = self
                .catalog
                .iter()
                .filter(|entry| entry.matches(&terms))
                .collect();
            matches.sort_by_key(|entry| entry.rank(&terms));
            matches
        } else if !query.is_empty() {
            self.symbol_matches(query)
        } else {
            self.catalog.iter().take(limit).collect()
        };
        matches
            .into_iter()
            .take(limit)
            .enumerate()
            .map(|(index, entry)| {
                let item = Item::new(
                    entry.character,
                    format!("{} {}", entry.character, entry.name.to_lowercase()),
                )
                .add_action(Action::new(COPY, "Copy"))
                .add_action(Action::new(TYPE, "Type into Window"))
                .add_action(Action::new(COPY_NAME, "Copy name"))
                .add_action(Action::new(COPY_CODE_POINT, "Copy code point"));
                if mode {
                    item
                } else {
                    item.score(300.0 - index as f32)
                }
            })
            .collect()
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        let text = match action {
            TYPE => {
                if let Some(handle) = &self.handle {
                    handle.type_text(key);
                }
                return Effect::Hide;
            }
            COPY => key.to_owned(),
            COPY_NAME => {
                let Some(entry) = self.catalog.iter().find(|entry| entry.character == key) else {
                    return Effect::Stay;
                };
                entry.name.to_lowercase()
            }
            COPY_CODE_POINT => code_points(key),
            _ => return Effect::Stay,
        };
        if let Some(handle) = &self.handle {
            handle.copy(&text, false);
        }
        Effect::Hide
    }
}

fn code_points(text: &str) -> String {
    text.chars()
        .map(|c| format!("U+{:04X}", c as u32))
        .collect::<Vec<_>>()
        .join(" ")
}

fn main() {
    run(Emoji::new());
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_extension::run_with;
    use std::io::{self, Cursor, Write};
    use std::sync::{Arc, Mutex};

    #[test]
    fn all_query_words_must_match_word_prefixes() {
        let mut ext = Emoji::new();
        let rows = ext.query("FACE grin", true);
        assert_eq!(rows[0].title, "😀 grinning face");
        assert_eq!(
            rows[0].actions,
            [
                Action::new("copy", "Copy"),
                Action::new("type", "Type into Window"),
                Action::new("copy-name", "Copy name"),
                Action::new("copy-code-point", "Copy code point"),
            ]
        );
        assert!(rows[0].action.is_none());
        assert!(ext.query("rinn face", true).is_empty());
        assert!(ext.query("grin nonexistent", true).is_empty());
    }

    #[test]
    fn aliases_and_shortcodes() {
        let mut ext = Emoji::new();
        for (query, character) in [
            ("thumb u", "👍"),
            ("heart", "❤"),
            ("tada", "🎉"),
            ("shrug", "🤷"),
            ("satisfied", "😆"),
            ("love", "❤"),
        ] {
            assert!(
                ext.query(query, true)
                    .iter()
                    .any(|item| item.key == character),
                "{query}"
            );
        }
    }

    #[test]
    fn hyphenated_name_matches_in_both_modes() {
        let mut ext = Emoji::new();
        for (query, mode) in [("t-shirt", true), (":t-shirt", false)] {
            assert_eq!(ext.query(query, mode)[0].title, "👕 t-shirt");
        }
    }

    #[test]
    fn common_symbols() {
        let mut ext = Emoji::new();
        for (query, character) in [
            ("check mark", "✓"),
            ("ballot x", "✗"),
            ("rightwards arrow", "→"),
            ("plus minus", "±"),
            ("euro sign", "€"),
            ("multiplication sign", "×"),
            ("division sign", "÷"),
        ] {
            assert!(
                ext.query(query, true)
                    .iter()
                    .any(|item| item.key == character),
                "{query}"
            );
        }
    }

    #[test]
    fn symbol_only_queries_match_characters_instead_of_listing_defaults() {
        let mut ext = Emoji::new();
        for (query, mode, character) in [("±", true, "±"), (":±", false, "±"), ("→", true, "→")]
        {
            let rows = ext.query(query, mode);
            assert_eq!(rows.len(), 1, "{query}");
            assert_eq!(rows[0].key, character);
        }
        assert!(ext.query(":??", false).is_empty());
        assert_eq!(ext.query(":", false).len(), 8);
    }

    #[test]
    fn pasted_symbol_ignores_variation_selectors_and_joiners() {
        let mut ext = Emoji::new();
        for (query, mode) in [
            ("❤️", true),
            (":❤\u{fe0e}", false),
            (":❤\u{fe0f}\u{200d}", false),
        ] {
            let rows = ext.query(query, mode);
            assert_eq!(rows.len(), 1, "{query}");
            assert_eq!(rows[0].key, "❤");
        }
        assert!(ext.query(":\u{fe0f}", false).is_empty());
        assert_eq!(ext.query("❤️‍🔥", true)[0].key, "❤️‍🔥");
    }

    #[test]
    fn mode_cap() {
        let rows = Emoji::new().query("", true);
        assert_eq!(rows.len(), 50);
        assert_eq!(rows[0].score, None);
    }

    #[test]
    fn main_search_requires_colon_and_prioritizes_exact_match() {
        let mut ext = Emoji::new();
        assert!(ext.query("fire", false).is_empty());
        let rows = ext.query(":fire", false);
        assert_eq!(rows[0].title, "🔥 fire");
        assert!(rows[0].score > rows[1].score);
        assert_eq!(ext.query(":face", false).len(), 8);
    }

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn actions_copy_character_name_or_code_points_and_hide() {
        let input = Cursor::new(concat!(
            "{\"type\":\"init\",\"settings\":{}}\n",
            "{\"type\":\"activate\",\"key\":\"🔥\",\"action\":\"type\"}\n",
            "{\"type\":\"activate\",\"key\":\"🔥\",\"action\":\"copy\"}\n",
            "{\"type\":\"activate\",\"key\":\"🔥\",\"action\":\"copy-name\"}\n",
            "{\"type\":\"activate\",\"key\":\"❤️‍🔥\",\"action\":\"copy-code-point\"}\n",
            "{\"type\":\"activate\",\"key\":\"not in the catalog\",\"action\":\"copy-name\"}\n",
            "{\"type\":\"activate\",\"key\":\"🔥\",\"action\":\"unknown\"}\n",
        ));
        let output = Output::default();
        run_with(Emoji::new(), input, output.clone());
        let bytes = output.0.lock().unwrap();
        let messages: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect();
        let message = |text: String| text.parse::<Value>().unwrap();
        let copy = |text| {
            message(format!(
                r#"{{"type":"copy","text":"{text}","sensitive":false}}"#
            ))
        };
        let done = |effect| message(format!(r#"{{"type":"done","effect":"{effect}"}}"#));
        assert_eq!(
            messages,
            [
                message(r#"{"type":"type","text":"🔥"}"#.into()),
                done("hide"),
                copy("🔥"),
                done("hide"),
                copy("fire"),
                done("hide"),
                copy("U+2764 U+FE0F U+200D U+1F525"),
                done("hide"),
                done("stay"),
                done("stay"),
            ]
        );
    }
}
