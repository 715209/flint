use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;

use flint_extension::{Effect, Extension, Handle, Item, Value, run};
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

fn open_url(url: &str) {
    let child = Command::new("xdg-open")
        .arg(url)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let result = child.and_then(|mut child| child.wait());
    if let Err(error) = result {
        eprintln!("websearch: xdg-open failed: {error}");
    }
}

struct WebSearch<Open> {
    engines: HashMap<String, (String, String)>,
    default: String,
    open: Open,
}

impl<Open> WebSearch<Open> {
    fn new(settings: &Value, open: Open) -> Self {
        let mut search = Self {
            engines: HashMap::new(),
            default: String::new(),
            open,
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

impl<Open: FnOnce(&str) + Clone + Send + 'static> Extension for WebSearch<Open> {
    fn init(&mut self, settings: &Value, _handle: Handle) {
        self.configure(settings);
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
            return vec![search_item(
                template,
                terms,
                format!("Search {name} for “{terms}”"),
                10000.0,
            )];
        }

        let mut rows = Vec::new();
        if let Some(url) = direct_url(query) {
            rows.push(
                Item::new(url, format!("Open {query}"))
                    .kind("Web")
                    .action("Open")
                    .score(10000.0),
            );
        }
        rows.push(search_item(
            &self.engines[&self.default].1,
            query,
            format!("Search the web for “{query}”"),
            1.0,
        ));
        rows
    }

    fn activate(&mut self, key: &str) -> Effect {
        let open = self.open.clone();
        let url = key.to_owned();
        thread::spawn(move || open(&url));
        Effect::Hide
    }
}

fn search_item(template: &str, terms: &str, title: String, score: f32) -> Item {
    let query = utf8_percent_encode(terms, QUERY_ENCODE_SET).to_string();
    Item::new(template.replace("{query}", &query), title)
        .kind("Web")
        .action("Search")
        .score(score)
}

fn main() {
    run(WebSearch::new(&Value::Null, open_url));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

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
            [Item::new(
                "https://github.com/search?q=Rust%20%26%20caf%C3%A9%2F%2B%3F%23%20~_.-",
                "Search GitHub for “Rust & café/+?# ~_.-”",
            )
            .kind("Web")
            .action("Search")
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
    fn falls_back_for_unrecognized_or_empty_prefix() {
        let mut ext = extension("{}");
        for (query, encoded) in [
            ("gh", "gh"),
            ("gh   ", "gh"),
            ("unknown something", "unknown%20something"),
        ] {
            let rows = ext.query(query, false);
            assert_eq!(
                rows,
                [Item::new(
                    format!("https://www.google.com/search?q={encoded}"),
                    format!("Search the web for “{}”", query.trim()),
                )
                .kind("Web")
                .action("Search")
                .score(1.0)]
            );
        }
        assert!(ext.query("  ", false).is_empty());
        assert!(ext.query("g text", true).is_empty());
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
        assert_eq!(
            ext.query("hi", false)[0].key,
            "https://example.org/search?term=hi"
        );
    }

    #[test]
    fn direct_domain_keeps_fallback_row() {
        let rows = extension("{}").query("example.com", false);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            Item::new("https://example.com", "Open example.com")
                .kind("Web")
                .action("Open")
                .score(10000.0)
        );
        assert_eq!(rows[1].score, Some(1.0));
        assert_eq!(rows[1].key, "https://www.google.com/search?q=example.com");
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
    fn activation_passes_url_to_opener_and_hides() {
        let (send, recv) = mpsc::channel();
        let mut ext = WebSearch::new(&Value::Null, move |url: &str| {
            send.send(url.to_owned()).unwrap()
        });
        assert_eq!(ext.activate("https://example.com"), Effect::Hide);
        assert_eq!(
            recv.recv_timeout(Duration::from_secs(1)).unwrap(),
            "https://example.com"
        );
    }
}
