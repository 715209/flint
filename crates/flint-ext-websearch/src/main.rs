use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use flint_extension::{Action, Effect, Extension, Handle, Item, Target, Value, open_url, run};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use url::{Host, Url};

const ENGINES: &[(&str, &str, &str)] = &[
    ("g", "Google", "https://www.google.com/search?q={query}"),
    ("ddg", "DuckDuckGo", "https://duckduckgo.com/?q={query}"),
    ("gh", "GitHub", "https://github.com/search?q={query}"),
    (
        "yt",
        "YouTube",
        "https://www.youtube.com/results?search_query={query}",
    ),
    (
        "w",
        "Wikipedia",
        "https://en.wikipedia.org/w/index.php?search={query}",
    ),
    (
        "nix",
        "NixOS packages",
        "https://search.nixos.org/packages?query={query}",
    ),
    (
        "nixopt",
        "NixOS options",
        "https://search.nixos.org/options?query={query}",
    ),
    (
        "hm",
        "Home Manager options",
        "https://home-manager-options.extranix.com/?query={query}",
    ),
    ("crates", "crates.io", "https://crates.io/search?q={query}"),
    (
        "rs",
        "docs.rs",
        "https://docs.rs/releases/search?query={query}",
    ),
];
const OPEN: &str = "open";
const COPY_LINK: &str = "copy-link";
const OPEN_PRIVATE: &str = "open-private";
const SEARCH: &str = "search";
const SEARCH_WITH: &str = "search-with";
const QUERY_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn web_authority(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    rest.split(['/', '?', '#'])
        .next()
        .filter(|host| !host.is_empty())
}

fn direct_url(query: &str) -> Option<String> {
    if query.is_empty()
        || query.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return None;
    }
    let has_scheme = web_authority(query).is_some();
    let url = if has_scheme {
        query.to_owned()
    } else {
        format!("https://{query}")
    };
    let authority = web_authority(&url)?;
    let parsed = Url::parse(&url).ok()?;
    if parsed.port() == Some(0) {
        return None;
    }
    if has_scheme {
        return Some(url);
    }
    if authority.contains(['@', '%']) {
        return None;
    }
    let Host::Domain(host) = parsed.host()? else {
        return None;
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    let (_, tld) = host.rsplit_once('.')?;
    let valid_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    (host.len() <= 253
        && host.split('.').all(valid_label)
        && ((tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()))
            || tld.starts_with("xn--")))
    .then_some(url)
}

struct WebSearch<Open> {
    engines: HashMap<String, (String, String)>,
    default: String,
    open: Open,
    handle: Option<Handle>,
    /// The command that opens a URL in a private window, once it is known.
    private: Arc<Mutex<Option<Vec<String>>>>,
}

impl<Open> WebSearch<Open> {
    fn new(settings: &Value, open: Open) -> Self {
        let mut search = Self {
            engines: HashMap::new(),
            default: String::new(),
            open,
            handle: None,
            private: Arc::default(),
        };
        search.configure(settings);
        search
    }

    fn configure(&mut self, settings: &Value) {
        let mut engines: HashMap<String, (String, String)> = ENGINES
            .iter()
            .map(|&(keyword, name, template)| {
                (keyword.to_owned(), (name.to_owned(), template.to_owned()))
            })
            .collect();
        if let Some(configured) = settings.get("engines").and_then(Value::as_object) {
            for (keyword, template) in configured {
                if keyword.is_empty() || keyword.contains(char::is_whitespace) {
                    continue;
                }
                if let Some(template) = template.as_str().filter(|template| {
                    template.contains("{query}") && web_authority(template).is_some()
                }) {
                    engines
                        .entry(keyword.clone())
                        .and_modify(|(_, existing)| template.clone_into(existing))
                        .or_insert_with(|| (keyword.clone(), template.to_owned()));
                }
            }
        }
        self.default = settings
            .get("default")
            .and_then(Value::as_str)
            .filter(|keyword| engines.contains_key(*keyword))
            .unwrap_or("g")
            .to_owned();
        self.engines = engines;
    }
}

impl<Open> WebSearch<Open> {
    fn private_command(&self) -> Option<Vec<String>> {
        self.private
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Adds the private window action when there is a browser to open one.
    fn with_private(&self, item: Item) -> Item {
        if self.private_command().is_some() {
            item.add_action(Action::new(OPEN_PRIVATE, "Open in Private Window"))
        } else {
            item
        }
    }
}

/// The option that makes a browser open a private window, by the browser's name.
fn private_flag(browser: &str) -> Option<&'static str> {
    let browser = browser.to_lowercase();
    let named = |names: &[&str]| names.iter().any(|name| browser.contains(name));
    if named(&["firefox", "librewolf", "zen", "floorp", "waterfox"]) {
        Some("--private-window")
    } else if named(&["edge"]) {
        Some("--inprivate")
    } else if named(&["chrom", "brave", "vivaldi", "opera"]) {
        Some("--incognito")
    } else {
        None
    }
}

/// The command a desktop entry runs: its first `Exec` line without the field codes, so a
/// wrapper such as `flatpak run <app>` stays whole.
fn exec_command(entry: &str) -> Option<Vec<String>> {
    let exec = entry
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))?
        .trim();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted => word.extend(chars.next()),
            c if c.is_whitespace() && !quoted => {
                if started || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                started = false;
            }
            c => word.push(c),
        }
    }
    if started || !word.is_empty() {
        words.push(word);
    }
    words.retain(|word| !is_field_code(word));
    // Flatpak marks where the files go with `@@u … @@`.
    words.retain(|word| !word.starts_with("@@"));
    (!words.first()?.is_empty()).then_some(words)
}

fn is_field_code(word: &str) -> bool {
    let mut chars = word.chars();
    chars.next() == Some('%')
        && chars.next().is_some_and(char::is_alphabetic)
        && chars.next().is_none()
}

/// The default browser with its private window option, when it is a browser known to
/// have one.
fn default_browser_private_command() -> Option<Vec<String>> {
    let output = Command::new("xdg-settings")
        .args(["get", "default-web-browser"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let id = String::from_utf8(output.stdout).ok()?;
    let id = id.trim();
    let flag = private_flag(id)?;
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")));
    let dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    let entry = home
        .into_iter()
        .chain(dirs.split(':').map(PathBuf::from))
        .find_map(|dir| std::fs::read_to_string(dir.join("applications").join(id)).ok())?;
    Some(with_flag(exec_command(&entry)?, flag))
}

/// Adds `flag` to the command, ahead of a `--` that ends its options.
fn with_flag(mut command: Vec<String>, flag: &str) -> Vec<String> {
    let at = command
        .iter()
        .position(|word| word == "--")
        .unwrap_or(command.len());
    command.insert(at, flag.to_owned());
    command
}

fn open_private(command: &[String], url: &str) {
    let Some((program, args)) = command.split_first() else {
        return;
    };
    let child = Command::new(program)
        .args(args)
        .arg(url)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(error) = child.and_then(|mut child| child.wait()) {
        eprintln!("flint-ext-websearch: cannot open a private window: {error}");
    }
}

impl<Open: FnOnce(&str) + Clone + Send + 'static> Extension for WebSearch<Open> {
    fn init(&mut self, settings: &Value, handle: Handle) {
        self.configure(settings);
        self.handle = Some(handle);
        let configured: Option<Vec<String>> = settings
            .get("private_command")
            .and_then(Value::as_array)
            .map(|words| {
                words
                    .iter()
                    .filter_map(|word| word.as_str().map(str::to_owned))
                    .collect()
            })
            .filter(|command: &Vec<String>| !command.is_empty());
        let private = Arc::clone(&self.private);
        // Asking for the default browser runs a shell script; keep it off the query thread.
        thread::spawn(move || {
            let command = configured.or_else(default_browser_private_command);
            *private.lock().unwrap_or_else(|e| e.into_inner()) = command;
        });
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        let query = query.trim();
        if mode || query.is_empty() {
            return Vec::new();
        }
        if let Some((keyword, terms)) = query.split_once(' ')
            && let Some((name, template)) = self.engines.get(keyword)
            && !terms.trim().is_empty()
        {
            let terms = terms.trim();
            let item = search_item(
                template,
                terms,
                format!("Search {name} for “{terms}”"),
                10000.0,
            );
            return vec![self.with_private(item)];
        }

        // Searching for anything else is an action of the text row.
        direct_url(query)
            .map(|url| web_item(url, format!("Open {query}"), "Open").score(10000.0))
            .map(|item| self.with_private(item))
            .into_iter()
            .collect()
    }

    fn text_targets(&mut self, action: &str, _text: &str) -> Vec<Target> {
        if action != SEARCH_WITH {
            return Vec::new();
        }
        let mut engines: Vec<_> = self.engines.iter().collect();
        engines
            .sort_by_key(|(keyword, (name, _))| (**keyword != self.default, name.to_lowercase()));
        engines
            .into_iter()
            .map(|(keyword, (name, _))| Target::new(keyword, name).detail(keyword))
            .collect()
    }

    fn run_on_text(&mut self, action: &str, text: &str, target: Option<&str>) -> Effect {
        let keyword = match (action, target) {
            (SEARCH, _) => self.default.as_str(),
            (SEARCH_WITH, Some(keyword)) => keyword,
            _ => return Effect::Stay,
        };
        let (Some((_, template)), false) = (self.engines.get(keyword), text.trim().is_empty())
        else {
            return Effect::Stay;
        };
        let url = search_url(template, text.trim());
        let open = self.open.clone();
        thread::spawn(move || open(&url));
        Effect::Hide
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        match action {
            OPEN => {
                let open = self.open.clone();
                let url = key.to_owned();
                thread::spawn(move || open(&url));
            }
            COPY_LINK => {
                if let Some(handle) = &self.handle {
                    handle.copy(key, false);
                }
            }
            OPEN_PRIVATE => {
                let Some(command) = self.private_command() else {
                    return Effect::Stay;
                };
                let url = key.to_owned();
                thread::spawn(move || open_private(&command, &url));
            }
            _ => return Effect::Stay,
        }
        Effect::Hide
    }
}

/// A row whose key is the URL that Enter opens.
fn web_item(url: impl Into<String>, title: String, open_label: &str) -> Item {
    Item::new(url, title)
        .kind("Web")
        .add_action(Action::new(OPEN, open_label))
        .add_action(Action::new(COPY_LINK, "Copy link"))
}

fn search_url(template: &str, terms: &str) -> String {
    let query = utf8_percent_encode(terms, QUERY_ENCODE_SET).to_string();
    template.replace("{query}", &query)
}

fn search_item(template: &str, terms: &str, title: String, score: f32) -> Item {
    web_item(search_url(template, terms), title, "Search").score(score)
}

fn main() {
    run(WebSearch::new(&Value::Null, open_url));
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_extension::run_with;
    use std::io::{self, Cursor, Write};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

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

    fn extension(settings: &str) -> WebSearch<impl FnOnce(&str) + Clone> {
        let settings = settings.parse().unwrap();
        WebSearch::new(&settings, |_: &str| {})
    }

    #[test]
    fn prefix_search_encodes_only_the_terms() {
        let mut ext = extension("{}");
        let rows = ext.query("gh  Rust & café/+?# ~_.- ", false);
        assert_eq!(
            rows,
            [web_item(
                "https://github.com/search?q=Rust%20%26%20caf%C3%A9%2F%2B%3F%23%20~_.-",
                "Search GitHub for “Rust & café/+?# ~_.-”".into(),
                "Search",
            )
            .score(10000.0)]
        );
    }

    #[test]
    fn built_in_engines() {
        let mut ext = extension("{}");
        for (keyword, host, path) in [
            ("g", "www.google.com", "/search"),
            ("ddg", "duckduckgo.com", "/"),
            ("gh", "github.com", "/search"),
            ("yt", "www.youtube.com", "/results"),
            ("w", "en.wikipedia.org", "/w/index.php"),
            ("nix", "search.nixos.org", "/packages"),
            ("nixopt", "search.nixos.org", "/options"),
            ("hm", "home-manager-options.extranix.com", "/"),
            ("crates", "crates.io", "/search"),
            ("rs", "docs.rs", "/releases/search"),
        ] {
            let rows = ext.query(&format!("{keyword} flint"), false);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].score, Some(10000.0));
            let url = Url::parse(&rows[0].key).unwrap();
            assert_eq!(url.host_str(), Some(host));
            assert_eq!(url.path(), path);
        }
    }

    #[test]
    fn plain_text_gets_no_row_and_is_searched_as_a_text_action() {
        let (send, recv) = mpsc::channel();
        let mut ext = WebSearch::new(&Value::Null, move |url: &str| {
            send.send(url.to_owned()).unwrap()
        });
        for query in ["gh", "gh   ", "unknown something", "  "] {
            assert!(ext.query(query, false).is_empty(), "{query}");
        }
        assert!(ext.query("g text", true).is_empty());

        let mut opened = |action, text, target| {
            assert_eq!(ext.run_on_text(action, text, target), Effect::Hide);
            recv.recv_timeout(Duration::from_secs(1)).unwrap()
        };
        assert_eq!(
            opened("search", " unknown something ", None),
            "https://www.google.com/search?q=unknown%20something"
        );
        assert_eq!(
            opened("search-with", "flint", Some("gh")),
            "https://github.com/search?q=flint"
        );
        for (action, text, target) in [
            ("search", "  ", None),
            ("search-with", "flint", None),
            ("search-with", "flint", Some("nope")),
            ("other", "flint", None),
        ] {
            assert_eq!(ext.run_on_text(action, text, target), Effect::Stay);
        }
        assert!(recv.try_recv().is_err());
    }

    #[test]
    fn engines_are_the_targets_with_the_default_first() {
        let mut ext = extension(r#"{"default": "ddg"}"#);
        let targets = ext.text_targets("search-with", "hi");
        assert_eq!(targets.len(), ENGINES.len());
        assert_eq!(targets[0], Target::new("ddg", "DuckDuckGo").detail("ddg"));
        assert_eq!(targets[1].title, "crates.io");
        assert!(ext.text_targets("search", "hi").is_empty());
    }

    #[test]
    fn private_window_needs_a_known_browser() {
        assert_eq!(private_flag("firefox.desktop"), Some("--private-window"));
        assert_eq!(private_flag("zen-beta.desktop"), Some("--private-window"));
        assert_eq!(
            private_flag("chromium-browser.desktop"),
            Some("--incognito")
        );
        assert_eq!(private_flag("brave-browser.desktop"), Some("--incognito"));
        assert_eq!(private_flag("microsoft-edge.desktop"), Some("--inprivate"));
        assert_eq!(private_flag("org.kde.dolphin.desktop"), None);

        let entry = "[Desktop Entry]\nName=Firefox\nExec=firefox --name firefox %U\n";
        assert_eq!(
            exec_command(entry).unwrap(),
            ["firefox", "--name", "firefox"]
        );
        let quoted = "Exec=\"/opt/my browser/run\" %u\n";
        assert_eq!(exec_command(quoted).unwrap(), ["/opt/my browser/run"]);
        let flatpak = "Exec=/usr/bin/flatpak run --branch=stable --command=firefox --file-forwarding org.mozilla.firefox @@u %u @@\n";
        assert_eq!(
            exec_command(flatpak).unwrap(),
            [
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "--command=firefox",
                "--file-forwarding",
                "org.mozilla.firefox"
            ]
        );
        assert_eq!(exec_command("Name=None\n"), None);
        let chromium = exec_command("Exec=chromium -- %U\n").unwrap();
        assert_eq!(
            with_flag(chromium, "--incognito"),
            ["chromium", "--incognito", "--"]
        );
    }

    #[test]
    fn the_private_window_action_shows_once_a_command_is_known() {
        let mut ext = extension("{}");
        let labels = |ext: &mut WebSearch<_>| -> Vec<String> {
            ext.query("g hi", false)[0]
                .actions
                .iter()
                .map(|action| action.label.clone())
                .collect()
        };
        assert_eq!(labels(&mut ext), ["Search", "Copy link"]);
        assert!(matches!(
            ext.run_action("https://example.com", OPEN_PRIVATE),
            Effect::Stay
        ));

        *ext.private.lock().unwrap() = Some(vec!["true".into()]);
        assert_eq!(
            labels(&mut ext),
            ["Search", "Copy link", "Open in Private Window"]
        );
        assert!(matches!(
            ext.run_action("https://example.com", OPEN_PRIVATE),
            Effect::Hide
        ));
    }

    #[test]
    fn settings_add_and_override_engines_and_select_default() {
        let mut ext = extension(
            r#"{
            "engines": {"g": "https://example.com/{query}", "wiki": "https://example.org/search?term={query}"},
            "default": "wiki"
        }"#,
        );
        let first = &ext.query("g hi", false)[0];
        assert_eq!(first.key, "https://example.com/hi");
        assert_eq!(first.title, "Search Google for “hi”");
        let added = &ext.query("wiki hi", false)[0];
        assert_eq!(added.key, "https://example.org/search?term=hi");
        assert_eq!(added.title, "Search wiki for “hi”");
        assert_eq!(ext.text_targets("search-with", "hi")[0].key, "wiki");
    }

    #[test]
    fn direct_domain_is_the_only_row() {
        let rows = extension("{}").query("example.com", false);
        assert_eq!(
            rows,
            [web_item("https://example.com", "Open example.com".into(), "Open").score(10000.0)]
        );
    }

    #[test]
    fn detects_web_urls_and_domains() {
        for (query, expected) in [
            (
                "https://example.com/search?q=a%20b",
                "https://example.com/search?q=a%20b",
            ),
            ("http://localhost:8090", "http://localhost:8090"),
            ("http://[::1]:8090", "http://[::1]:8090"),
            (
                "sub.example.com:443/path",
                "https://sub.example.com:443/path",
            ),
            ("bücher.de", "https://bücher.de"),
        ] {
            assert_eq!(direct_url(query).as_deref(), Some(expected), "{query}");
        }
        for query in [
            "launcher",
            "gh example.com",
            "1.23",
            "localhost",
            "foo..com",
            "-example.com",
            "example.com:abc",
            "example.com:0",
            "https:///path",
            "user@example.com",
            "file:///etc/passwd",
            "www.example.com\\path",
            "exa%6dple.com",
        ] {
            assert_eq!(direct_url(query), None, "{query}");
        }
    }

    #[test]
    fn open_passes_url_to_opener_and_hides() {
        let (send, recv) = mpsc::channel();
        let mut ext = WebSearch::new(&Value::Null, move |url: &str| {
            send.send(url.to_owned()).unwrap()
        });
        assert_eq!(ext.run_action("https://example.com", "open"), Effect::Hide);
        assert_eq!(
            recv.recv_timeout(Duration::from_secs(1)).unwrap(),
            "https://example.com"
        );
        assert_eq!(
            ext.run_action("https://example.com", "unknown"),
            Effect::Stay
        );
        assert!(recv.try_recv().is_err());
    }

    fn ext_search_actions() -> Vec<Action> {
        extension("{}").query("g hi", false).remove(0).actions
    }

    #[test]
    fn rows_open_first_and_copy_link_copies_without_opening() {
        let rows = extension("{}").query("example.com", false);
        assert_eq!(
            rows[0].actions,
            [
                Action::new("open", "Open"),
                Action::new("copy-link", "Copy link"),
            ]
        );
        assert_eq!(
            ext_search_actions(),
            [
                Action::new("open", "Search"),
                Action::new("copy-link", "Copy link"),
            ]
        );
        assert!(rows.iter().all(|row| row.action.is_none()));

        let output = Output::default();
        run_with(
            WebSearch::new(&Value::Null, |_: &str| panic!("copy must not open")),
            Cursor::new(
                br#"{"type":"init"}
{"type":"activate","key":"https://example.com","action":"copy-link"}
"#,
            ),
            output.clone(),
        );
        let bytes = output.0.lock().unwrap();
        let messages: Vec<Value> = str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect();
        assert_eq!(
            messages,
            [
                r#"{"type":"copy","text":"https://example.com","sensitive":false}"#,
                r#"{"type":"done","effect":"hide"}"#,
            ]
            .map(|message| message.parse::<Value>().unwrap())
        );
    }
}
