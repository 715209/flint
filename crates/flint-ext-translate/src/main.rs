use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::Duration;

use flint_extension::{Action, Effect, Extension, Handle, Item, Target, Value, open_url, run};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

const ENDPOINT: &str = "https://translate.googleapis.com/translate_a/single";
const DEBOUNCE: Duration = Duration::from_millis(250);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const CACHE_SIZE: usize = 64;
const RESULT_KEY: &str = "translation:";
const WEB_PAGE: &str = "https://translate.google.com/";
const COPY: &str = "copy";
const OPEN: &str = "open";
const SWAP: &str = "swap";
const INVALID_RESPONSE: &str = "Unexpected response from Google Translate";

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .new_agent()
});

#[derive(Clone, PartialEq, Eq)]
struct Query {
    text: String,
    target: String,
}

fn valid_language(code: &str) -> bool {
    let mut parts = code.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.bytes().all(|byte| byte.is_ascii_alphabetic())
        && parts
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

fn parse_query(query: &str, mode: bool, default_target: &str) -> Option<Query> {
    let prefixed = query
        .strip_prefix("tr:")
        .and_then(|rest| rest.split_once(' '))
        .filter(|(target, _)| valid_language(target));
    let (text, target) = if let (true, Some((target, text))) = (mode, prefixed) {
        (text, target)
    } else if mode {
        (query, default_target)
    } else if let Some(text) = query.strip_prefix("tr ") {
        (text, default_target)
    } else {
        let (target, text) = query.strip_prefix("tr:")?.split_once(' ')?;
        if !valid_language(target) {
            return None;
        }
        (text, target)
    };
    let text = text.trim();
    (!text.is_empty()).then(|| Query {
        text: text.into(),
        target: target.into(),
    })
}

fn parse_response(payload: &Value) -> Result<(String, String), String> {
    let invalid = || INVALID_RESPONSE.to_owned();
    let segments = payload[0].as_array().ok_or_else(invalid)?;
    let source = payload[2]
        .as_str()
        .filter(|source| !source.is_empty())
        .ok_or_else(invalid)?;
    let mut translated = String::new();
    for segment in segments {
        translated.push_str(segment[0].as_str().ok_or_else(invalid)?);
    }
    if translated.is_empty() {
        return Err(invalid());
    }
    Ok((translated, source.into()))
}

fn fetch_translation(text: &str, target: &str) -> Result<(String, String), String> {
    let mut response = AGENT
        .get(ENDPOINT)
        .query_pairs([
            ("client", "gtx"),
            ("sl", "auto"),
            ("tl", target),
            ("dt", "t"),
            ("q", text),
        ])
        .call()
        .map_err(|error| error.to_string())?;
    let payload = serde_json::from_reader(response.body_mut().as_reader())
        .map_err(|error| error.to_string())?;
    parse_response(&payload)
}

/// The languages offered as targets; any other code still works when typed as `tr:<code>`.
const LANGUAGES: &[(&str, &str)] = &[
    ("ar", "Arabic"),
    ("cs", "Czech"),
    ("da", "Danish"),
    ("de", "German"),
    ("el", "Greek"),
    ("en", "English"),
    ("es", "Spanish"),
    ("fi", "Finnish"),
    ("fr", "French"),
    ("he", "Hebrew"),
    ("hi", "Hindi"),
    ("hu", "Hungarian"),
    ("id", "Indonesian"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("nl", "Dutch"),
    ("no", "Norwegian"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sv", "Swedish"),
    ("th", "Thai"),
    ("tr", "Turkish"),
    ("uk", "Ukrainian"),
    ("vi", "Vietnamese"),
    ("zh", "Chinese"),
];

fn language_name(code: &str) -> &str {
    let normalized = code.to_ascii_lowercase();
    match normalized.as_str() {
        "zh-cn" => return "Chinese (Simplified)",
        "zh-tw" => return "Chinese (Traditional)",
        _ => {}
    }
    let primary = normalized.split('-').next().unwrap_or_default();
    LANGUAGES
        .iter()
        .find(|(listed, _)| *listed == primary)
        .map_or(code, |(_, name)| name)
}

fn row(key: impl Into<String>, title: impl Into<String>) -> Item {
    Item::new(key, title).kind("Translate").score(200.0)
}

/// A row that only reports progress or an error; Enter keeps the launcher open.
fn status_row(key: &str, title: &str, label: &str) -> Item {
    row(key, title).add_action(Action::new("none", label))
}

fn web_url(text: &str, target: &str) -> String {
    let encode = |part| utf8_percent_encode(part, NON_ALPHANUMERIC);
    format!(
        "{WEB_PAGE}?sl=auto&tl={}&text={}&op=translate",
        encode(target),
        encode(text)
    )
}

#[derive(Default)]
struct State {
    /// The query, its row, the language it was translated to and the one it was in.
    cache: VecDeque<(Query, Item, String, String)>,
    active: Option<Query>,
    generation: u64,
    cancel: Option<Sender<()>>,
    result: Option<Item>,
    previous: Option<Item>,
}

impl State {
    fn cancel(&mut self) {
        self.generation += 1;
        self.cancel = None;
    }

    fn reset(&mut self) {
        self.cancel();
        self.active = None;
        self.result = None;
        self.previous = None;
    }

    fn update(&mut self, query: Option<Query>) -> (Vec<Item>, Option<Job>) {
        let Some(query) = query else {
            self.reset();
            return (Vec::new(), None);
        };
        let mut job = None;
        if self.active.as_ref() != Some(&query) {
            self.cancel();
            self.active = Some(query.clone());
            self.result = None;
            if let Some(index) = self.cache.iter().position(|(key, ..)| key == &query) {
                let entry = self.cache.remove(index).expect("cache entry exists");
                self.previous = Some(entry.1.clone());
                self.result = Some(entry.1.clone());
                self.cache.push_back(entry);
            } else {
                let (sender, receiver) = mpsc::channel();
                self.cancel = Some(sender);
                job = Some(Job {
                    query,
                    generation: self.generation,
                    receiver,
                });
            }
        }
        let item = self
            .result
            .as_ref()
            .or(self.previous.as_ref())
            .cloned()
            .unwrap_or_else(|| status_row("pending", "Translating…", "Wait"));
        (vec![item], job)
    }

    /// The web page for the translation shown in the row with this key.
    fn web_url(&self, key: &str) -> Option<String> {
        self.cache
            .iter()
            .rev()
            .find(|(_, item, ..)| item.key == key)
            .map(|(query, _, target, _)| web_url(&query.text, target))
    }

    /// The query that translates the row with this key back to the language it came from.
    fn swapped(&self, key: &str) -> Option<String> {
        let translated = key.strip_prefix(RESULT_KEY)?;
        self.cache
            .iter()
            .rev()
            .find(|(_, item, ..)| item.key == key)
            .filter(|(.., source)| valid_language(source))
            .map(|(.., source)| format!("tr:{source} {translated}"))
    }
}

struct Job {
    query: Query,
    generation: u64,
    receiver: Receiver<()>,
}

impl Job {
    fn run(
        self,
        state: &Mutex<State>,
        alt_target: &str,
        fetch: impl Fn(&str, &str) -> Result<(String, String), String>,
        changed: impl FnOnce(),
    ) {
        if self.receiver.recv_timeout(DEBOUNCE) != Err(RecvTimeoutError::Timeout)
            || state.lock().unwrap().generation != self.generation
        {
            return;
        }

        let Query { text, target } = &self.query;
        let translation = match fetch(text, target) {
            Ok((_, source))
                if source.eq_ignore_ascii_case(target)
                    && !source.eq_ignore_ascii_case(alt_target) =>
            {
                if state.lock().unwrap().generation != self.generation {
                    return;
                }
                fetch(text, alt_target).map(|(translated, _)| (translated, source, alt_target))
            }
            result => result.map(|(translated, source)| (translated, source, target.as_str())),
        };
        let result = translation.map(|(translated, source, target)| {
            let detail = format!("{} → {}", language_name(&source), language_name(target));
            let item = row(format!("{RESULT_KEY}{translated}"), translated)
                .detail(detail)
                .add_action(Action::new(COPY, "Copy"))
                .add_action(Action::new(SWAP, "Swap Languages"))
                .add_action(Action::new(OPEN, "Open in Google Translate"));
            (item, target.to_owned(), source)
        });

        {
            let mut state = state.lock().unwrap();
            if state.generation != self.generation {
                return;
            }
            state.cancel = None;
            state.result = Some(match result {
                Ok((item, target, source)) => {
                    state.previous = Some(item.clone());
                    state
                        .cache
                        .push_back((self.query, item.clone(), target, source));
                    if state.cache.len() > CACHE_SIZE {
                        state.cache.pop_front();
                    }
                    item
                }
                Err(error) => status_row("failed", "Translation failed", "Stay").detail(error),
            });
        }
        changed();
    }
}

struct Translate {
    handle: Option<Handle>,
    target: String,
    alt_target: String,
    state: Arc<Mutex<State>>,
    open: fn(&str),
}

impl Default for Translate {
    fn default() -> Self {
        Self {
            handle: None,
            target: "en".into(),
            alt_target: "nl".into(),
            state: Arc::default(),
            open: open_url,
        }
    }
}

impl Extension for Translate {
    fn init(&mut self, settings: &Value, handle: Handle) {
        for (name, target) in [
            ("target", &mut self.target),
            ("alt_target", &mut self.alt_target),
        ] {
            if let Some(value) = settings[name]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                *target = value.into();
            }
        }
        self.handle = Some(handle);
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        let (items, job) =
            self.state
                .lock()
                .unwrap()
                .update(parse_query(query, mode, &self.target));
        if let Some(job) = job
            && let Some(handle) = self.handle.clone()
        {
            let state = self.state.clone();
            let alt_target = self.alt_target.clone();
            thread::spawn(move || {
                job.run(&state, &alt_target, fetch_translation, || handle.changed())
            });
        }
        items
    }

    fn text_targets(&mut self, _action: &str, _text: &str) -> Vec<Target> {
        // The configured languages first, then the rest by name.
        let mut codes = vec![self.target.as_str(), self.alt_target.as_str()];
        let mut rest: Vec<_> = LANGUAGES.iter().collect();
        rest.sort_by_key(|(_, name)| *name);
        codes.extend(rest.into_iter().map(|(code, _)| *code));
        let mut targets: Vec<Target> = Vec::new();
        for code in codes {
            if !targets.iter().any(|target| target.key == code) {
                targets.push(Target::new(code, language_name(code)).detail(code));
            }
        }
        targets
    }

    fn run_on_text(&mut self, _action: &str, text: &str, target: Option<&str>) -> Effect {
        let target = target.unwrap_or(&self.target);
        let text = text.trim();
        if text.is_empty() || !valid_language(target) {
            return Effect::Stay;
        }
        // The translation arrives as a row of the main search.
        Effect::Query(format!("tr:{target} {text}"))
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        let Some(text) = key.strip_prefix(RESULT_KEY) else {
            return Effect::Stay;
        };
        match action {
            COPY => {
                if let Some(handle) = &self.handle {
                    handle.copy(text, false);
                }
            }
            SWAP => {
                return match self.state.lock().unwrap().swapped(key) {
                    Some(query) => Effect::Query(query),
                    None => Effect::Stay,
                };
            }
            OPEN => {
                let Some(url) = self.state.lock().unwrap().web_url(key) else {
                    return Effect::Stay;
                };
                let open = self.open;
                thread::spawn(move || open(&url));
            }
            _ => return Effect::Stay,
        }
        Effect::Hide
    }

    fn shown(&mut self) {
        self.state.lock().unwrap().reset();
    }
}

fn main() {
    #[expect(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    run(Translate::default());
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{self, Cursor, Write};

    use flint_extension::run_with;
    use serde_json::json;

    use super::*;

    fn query(text: &str, target: &str) -> Option<Query> {
        Some(Query {
            text: text.into(),
            target: target.into(),
        })
    }

    fn fetch_fixture(text: &str, target: &str) -> Result<(String, String), String> {
        match (text, target) {
            ("old", "nl") => Ok(("oud".into(), "en".into())),
            ("new", "nl") => Ok(("nieuw".into(), "en".into())),
            ("Morgen & Abend", "de") => Ok(("Morgen & Abend".into(), "de".into())),
            ("Morgen & Abend", "fr") => Ok(("Matin et soir".into(), "de".into())),
            _ => Err("offline".into()),
        }
    }

    #[test]
    fn parses_prefix_and_mode() {
        assert!(parse_query("tr hallo", false, "en") == query("hallo", "en"));
        assert!(parse_query("tr:de good morning", false, "en") == query("good morning", "de"));
        assert!(parse_query("tr:zh-CN hello", false, "en") == query("hello", "zh-CN"));
        for input in [
            "translate",
            "tree",
            "hello tr hallo",
            "tr:",
            "tr:de  ",
            "tr:! hello",
        ] {
            assert!(parse_query(input, false, "en").is_none(), "{input}");
        }
        assert!(parse_query("good morning", true, "nl") == query("good morning", "nl"));
        assert!(parse_query("tr:de hallo", true, "nl") == query("hallo", "de"));
        assert!(parse_query("tr:! hallo", true, "nl") == query("tr:! hallo", "nl"));
        assert!(parse_query("  ", true, "en").is_none());
    }

    #[test]
    fn text_action_lists_languages_and_asks_for_the_translation() {
        let mut translate = Translate::default();
        let targets = translate.text_targets("translate", "hallo");
        assert_eq!(targets[0], Target::new("en", "English").detail("en"));
        assert_eq!(targets[1], Target::new("nl", "Dutch").detail("nl"));
        assert_eq!(targets[2].title, "Arabic");
        assert_eq!(targets.len(), LANGUAGES.len());

        assert_eq!(
            translate.run_on_text("translate", " hallo daar ", Some("de")),
            Effect::Query("tr:de hallo daar".into())
        );
        assert!(parse_query("tr:de hallo daar", false, "en") == query("hallo daar", "de"));
        assert_eq!(
            translate.run_on_text("translate", "hallo", None),
            Effect::Query("tr:en hallo".into())
        );
        assert_eq!(
            translate.run_on_text("translate", "hallo", Some("not a language")),
            Effect::Stay
        );
    }

    #[test]
    fn parses_google_response_fixture() {
        let fixture = r#"[
          [["Guten Morgen! ", "Good morning! ", null, null, 10],
           ["Wie geht es dir?", "How are you?", null, null, 10]],
          null, "en"
        ]"#;
        assert_eq!(
            parse_response(&serde_json::from_str(fixture).unwrap()).unwrap(),
            ("Guten Morgen! Wie geht es dir?".into(), "en".into())
        );
        for payload in [json!([[], null, "en"]), json!(["not segments", null, "en"])] {
            assert_eq!(parse_response(&payload).unwrap_err(), INVALID_RESPONSE);
        }
    }

    #[test]
    fn cancels_debounce_on_new_and_ordinary_queries() {
        let state = Mutex::new(State::default());
        assert!(
            state
                .lock()
                .unwrap()
                .update(parse_query("ordinary", false, "en"))
                .0
                .is_empty()
        );
        let (items, old) = state.lock().unwrap().update(query("good", "de"));
        assert_eq!(items[0].title, "Translating…");
        let (_, latest) = state.lock().unwrap().update(query("good morning", "de"));
        let (items, job) = state
            .lock()
            .unwrap()
            .update(parse_query("ordinary", false, "en"));
        assert!(items.is_empty() && job.is_none());
        for canceled in [old.unwrap(), latest.unwrap()] {
            assert_eq!(
                canceled.receiver.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            );
            canceled.run(
                &state,
                "nl",
                |_, _| panic!("unexpected fetch"),
                || panic!("unexpected change"),
            );
        }
    }

    #[test]
    fn latest_in_flight_response_wins() {
        let state = Mutex::new(State::default());
        let (_, old) = state.lock().unwrap().update(query("old", "nl"));
        let (started, starting) = mpsc::channel();
        let (release, released) = mpsc::channel();
        thread::scope(|scope| {
            let state = &state;
            scope.spawn(move || {
                old.unwrap().run(
                    state,
                    "nl",
                    |text, target| {
                        started.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(3)).unwrap();
                        fetch_fixture(text, target)
                    },
                    || panic!("stale response should not notify Flint"),
                );
            });
            starting.recv_timeout(Duration::from_secs(3)).unwrap();
            let (_, new) = state.lock().unwrap().update(query("new", "nl"));
            new.unwrap().run(state, "nl", fetch_fixture, || {});
            release.send(()).unwrap();
        });
        let (items, job) = state.lock().unwrap().update(query("new", "nl"));
        assert_eq!(items[0].title, "nieuw");
        assert!(job.is_none());
        assert_eq!(state.lock().unwrap().cache.len(), 1);
    }

    #[test]
    fn falls_back_to_alt_target_and_reuses_cached_results() {
        let state = Mutex::new(State::default());
        let (_, job) = state.lock().unwrap().update(query("Morgen & Abend", "de"));
        let calls = RefCell::new(Vec::new());
        job.unwrap().run(
            &state,
            "fr",
            |text, target| {
                calls
                    .borrow_mut()
                    .push((text.to_owned(), target.to_owned()));
                fetch_fixture(text, target)
            },
            || {},
        );
        assert_eq!(
            calls.into_inner(),
            [
                ("Morgen & Abend".into(), "de".into()),
                ("Morgen & Abend".into(), "fr".into()),
            ]
        );
        let mut state = state.lock().unwrap();
        let (items, _) = state.update(query("Morgen & Abend", "de"));
        let item = &items[0];
        assert_eq!(item.title, "Matin et soir");
        assert_eq!(item.detail, "German → French");
        assert_eq!(item.kind.as_deref(), Some("Translate"));
        assert_eq!(
            item.actions,
            [
                Action::new("copy", "Copy"),
                Action::new("swap", "Swap Languages"),
                Action::new("open", "Open in Google Translate"),
            ]
        );
        assert!(item.action.is_none());
        assert_eq!(
            state.swapped(&item.key).as_deref(),
            Some("tr:de Matin et soir")
        );
        assert_eq!(state.swapped("translation:unknown"), None);
        assert_eq!(
            state.web_url(&item.key).as_deref(),
            Some(
                "https://translate.google.com/?sl=auto&tl=fr&text=Morgen%20%26%20Abend&op=translate"
            )
        );
        assert_eq!(state.web_url("translation:unknown"), None);
        assert_eq!(state.update(query("another query", "de")).0, items);
        state.reset();
        let (cached, job) = state.update(query("Morgen & Abend", "de"));
        assert_eq!(cached, items);
        assert!(job.is_none());
    }

    #[test]
    fn reports_network_and_incomplete_response_errors_without_retrying() {
        for error in ["offline", "incomplete response"] {
            let state = Mutex::new(State::default());
            let (_, job) = state.lock().unwrap().update(query("hallo", "en"));
            job.unwrap()
                .run(&state, "nl", |_, _| Err(error.into()), || {});
            let (items, job) = state.lock().unwrap().update(query("hallo", "en"));
            assert_eq!(items[0].title, "Translation failed");
            assert_eq!(items[0].detail, error);
            assert!(job.is_none());
        }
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
    fn copies_successful_result_and_hides_but_does_not_copy_status_rows() {
        let output = Output::default();
        run_with(
            Translate::default(),
            Cursor::new(
                br#"{"type":"init"}
{"type":"activate","key":"translation:Matin et soir","action":"copy"}
{"type":"activate","key":"failed","action":"none"}
{"type":"activate","key":"failed","action":"copy"}
{"type":"activate","key":"translation:Matin et soir","action":"unknown"}
{"type":"activate","key":"translation:not cached","action":"open"}
"#,
            ),
            output.clone(),
        );
        let bytes = output.0.lock().unwrap();
        let messages: Vec<Value> = str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            messages,
            [
                json!({"type":"copy","text":"Matin et soir","sensitive":false}),
                json!({"type":"done","effect":"hide"}),
                json!({"type":"done","effect":"stay"}),
                json!({"type":"done","effect":"stay"}),
                json!({"type":"done","effect":"stay"}),
                json!({"type":"done","effect":"stay"}),
            ]
        );
    }

    #[test]
    fn open_passes_the_translation_page_to_the_opener_and_hides() {
        static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut translate = Translate {
            open: |url| OPENED.lock().unwrap().push(url.to_owned()),
            ..Translate::default()
        };
        let (_, job) = translate.state.lock().unwrap().update(query("new", "nl"));
        job.unwrap()
            .run(&translate.state, "en", fetch_fixture, || {});
        assert_eq!(
            translate.run_action("translation:nieuw", "open"),
            Effect::Hide
        );
        for _ in 0..300 {
            if !OPENED.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            *OPENED.lock().unwrap(),
            ["https://translate.google.com/?sl=auto&tl=nl&text=new&op=translate"]
        );
    }
}
