//! Files and folders: an in-memory index of the configured folders, plus browsing by path.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iced::widget::svg;

use crate::apps::{self, AppIndex};
use crate::config::FilesConfig;
use crate::history::History;
use crate::results::words_start_with;
use crate::search::Matcher;

use super::{
    Action, Choice, Context, Effect, Icon, Item, Layout, MAX_MODE_ROWS, Mode, Notify, Provider,
};

const MODE: &str = "files";
/// The index is rebuilt when the launcher is shown and it is older than this.
const MAX_AGE: Duration = Duration::from_secs(60);
const MAX_ENTRIES: usize = 500_000;
/// Files only join the main search for a query at least this long, and this many at most.
const MIN_MAIN_QUERY: usize = 3;
const MAX_MAIN_ROWS: usize = 3;

/// In the main search a file named exactly as typed goes before the web address the same
/// text could be read as (`flake.nix`).
const EXACT_NAME_SCORE: f32 = 20_000.0;

const OPEN: &str = "open";
const BROWSE: &str = "browse";
const REVEAL: &str = "reveal";
const COPY: &str = "copy";
const OPEN_WITH: &str = "open-with";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// Absolute.
    path: String,
    /// Byte offset of the file name in `path`.
    name_at: usize,
    dir: bool,
}

impl Entry {
    fn new(path: &Path, dir: bool) -> Option<Self> {
        let path = path.to_str()?.to_owned();
        let name_at = path.rfind('/').map_or(0, |slash| slash + 1);
        Some(Self { path, name_at, dir })
    }

    fn name(&self) -> &str {
        &self.path[self.name_at..]
    }

    fn parent(&self) -> &str {
        match self.name_at {
            0 | 1 => "/",
            at => &self.path[..at - 1],
        }
    }
}

#[derive(Default)]
struct Index {
    entries: Vec<Entry>,
    scanned: Option<Instant>,
    scanning: bool,
}

pub struct Files {
    index: Arc<Mutex<Index>>,
    config: FilesConfig,
    history: History,
    notify: Notify,
    home: String,
    file_icon: svg::Handle,
    folder_icon: svg::Handle,
}

impl Files {
    pub fn new(notify: Notify) -> Self {
        let files = Self {
            index: Arc::default(),
            config: crate::config::Config::load().files,
            history: History::load_named("files.json"),
            notify,
            home: dirs::home_dir()
                .and_then(|home| home.to_str().map(str::to_owned))
                .unwrap_or_default(),
            file_icon: svg::Handle::from_memory(
                include_bytes!("../../assets/icons/file.svg").as_slice(),
            ),
            folder_icon: svg::Handle::from_memory(
                include_bytes!("../../assets/icons/folder.svg").as_slice(),
            ),
        };
        files.rescan();
        files
    }

    fn sync_config(&mut self, config: &FilesConfig) {
        if self.config != *config {
            self.config = config.clone();
            self.index.lock().expect("file index lock poisoned").scanned = None;
            self.rescan();
        }
    }

    /// The configured roots as absolute paths; a relative one is taken from the home folder.
    fn roots(&self) -> Vec<String> {
        self.config
            .roots
            .iter()
            .map(|root| {
                let root = expand(root, &self.home);
                let root = match root.starts_with('/') {
                    true => root,
                    false => format!("{}/{root}", self.home),
                };
                match root.trim_end_matches('/') {
                    "" => "/".to_owned(),
                    root => root.to_owned(),
                }
            })
            .collect()
    }

    /// Rebuilds the index on a background thread, unless one is already at it.
    fn rescan(&self) {
        if !self.config.enabled {
            return;
        }
        {
            let mut index = self.index.lock().expect("file index lock poisoned");
            if index.scanning {
                return;
            }
            index.scanning = true;
        }
        let roots: Vec<PathBuf> = self.roots().into_iter().map(PathBuf::from).collect();
        let exclude = self.config.exclude.clone();
        let index = Arc::clone(&self.index);
        let notify = self.notify.clone();
        std::thread::spawn(move || {
            let entries = scan(&roots, &exclude);
            let mut index = index.lock().expect("file index lock poisoned");
            index.entries = entries;
            index.scanned = Some(Instant::now());
            index.scanning = false;
            drop(index);
            notify.changed();
        });
    }

    fn item(&self, path: &str, name_at: usize, dir: bool, highlight: Vec<u32>, score: f32) -> Item {
        let entry = Entry {
            path: path.to_owned(),
            name_at,
            dir,
        };
        Item {
            key: path.to_owned(),
            title: entry.name().to_owned(),
            highlight,
            detail: shorten(entry.parent(), &self.home),
            kind: if dir { "Folder" } else { "File" },
            actions: if dir {
                vec![
                    Action::new(OPEN, "Open"),
                    Action::new(OPEN_WITH, "Open With…").target("Application"),
                    Action::new(BROWSE, "Browse"),
                    Action::new(COPY, "Copy Path"),
                ]
            } else {
                vec![
                    Action::new(OPEN, "Open"),
                    Action::new(OPEN_WITH, "Open With…").target("Application"),
                    Action::new(REVEAL, "Show in Folder"),
                    Action::new(COPY, "Copy Path"),
                ]
            },
            enter: dir,
            icon: Icon::Symbol(if dir {
                self.folder_icon.clone()
            } else {
                self.file_icon.clone()
            }),
            preview: None,
            score,
        }
    }

    fn entry_item(&self, entry: &Entry, highlight: Vec<u32>, score: f32) -> Item {
        self.item(&entry.path, entry.name_at, entry.dir, highlight, score)
    }

    /// The folder a path-like query points into, listed and filtered by what follows the
    /// last slash.
    fn browse(&self, query: &str) -> Vec<Item> {
        browse(&expand(query, &self.home))
            .into_iter()
            .enumerate()
            .filter_map(|(i, (path, dir, highlight))| {
                let entry = Entry::new(&path, dir)?;
                Some(self.entry_item(&entry, highlight, 1000.0 - i as f32))
            })
            .collect()
    }

    fn boost(&self, entry: &Entry) -> f32 {
        1.0 + self.history.frecency(&entry.path).min(10.0) * 0.05
    }

    /// Indexed entries matching `query`, best first.
    fn matches(&self, query: &str, strong: bool, limit: usize) -> Vec<Item> {
        let index = self.index.lock().expect("file index lock poisoned");
        let mut matcher = Matcher::new(query);
        // Names split into words at punctuation, so the query has to as well.
        let words: String = query
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        let mut hits: Vec<(f32, &Entry, Vec<u32>)> = index
            .entries
            .iter()
            .filter_map(|entry| {
                if let Some(hit) = matcher.score(entry.name()) {
                    if strong && !words_start_with(entry.name(), &words) {
                        return None;
                    }
                    // Only a name with a dot can be read as a web address; without one an
                    // app of the same name keeps its place.
                    let score = if strong
                        && query.contains('.')
                        && entry.name().eq_ignore_ascii_case(query)
                    {
                        EXACT_NAME_SCORE + self.boost(entry)
                    } else {
                        hit.score as f32 * self.boost(entry)
                    };
                    return Some((score, entry, hit.indices));
                }
                if strong {
                    return None;
                }
                // Words may also match folders on the way; that counts for less.
                let below_home = entry.path.strip_prefix(&self.home);
                let hit = matcher.score(below_home.unwrap_or(&entry.path))?;
                Some((
                    hit.score as f32 * 0.5 * self.boost(entry),
                    entry,
                    Vec::new(),
                ))
            })
            .collect();
        hits.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.path.len().cmp(&b.1.path.len()))
        });
        hits.truncate(limit);
        hits.into_iter()
            .map(|(score, entry, highlight)| self.entry_item(entry, highlight, score))
            .collect()
    }

    /// What the mode shows before anything is typed: what was opened lately, then the roots'
    /// own contents.
    fn recent(&self) -> Vec<Item> {
        let index = self.index.lock().expect("file index lock poisoned");
        let roots = self.roots();
        let mut rows: Vec<(f32, &Entry)> = index
            .entries
            .iter()
            .filter_map(|entry| {
                let frecency = self.history.frecency(&entry.path);
                (frecency > 0.0 || roots.iter().any(|root| root == entry.parent()))
                    .then_some((frecency, entry))
            })
            .collect();
        rows.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.dir.cmp(&a.1.dir))
                .then_with(|| a.1.name().to_lowercase().cmp(&b.1.name().to_lowercase()))
        });
        rows.truncate(MAX_MODE_ROWS);
        rows.into_iter()
            .map(|(_, entry)| self.entry_item(entry, Vec::new(), 0.0))
            .collect()
    }
}

impl Provider for Files {
    fn name(&self) -> &str {
        MODE
    }

    fn ranks_by_use(&self) -> bool {
        false
    }

    fn search(&mut self, query: &str, cx: &Context) -> Vec<Item> {
        self.sync_config(&cx.config.files);
        let query = query.trim();
        if !self.config.enabled || query.is_empty() {
            return Vec::new();
        }
        if is_path(query) {
            return self.browse(query);
        }
        let mut items = Vec::new();
        let title = "Files";
        if let Some(matched) = Matcher::new(query).score(title) {
            items.push(Item {
                key: String::new(),
                title: title.into(),
                highlight: matched.indices,
                detail: "Search files and folders".into(),
                kind: "Command",
                actions: vec![Action::new(OPEN, "Open")],
                enter: false,
                icon: Icon::Symbol(self.folder_icon.clone()),
                preview: None,
                score: matched.score as f32,
            });
        }
        if query.chars().count() >= MIN_MAIN_QUERY {
            // Kept under an app or window that matches as well.
            items.extend(
                self.matches(query, true, MAX_MAIN_ROWS)
                    .into_iter()
                    .map(|item| Item {
                        score: if item.score >= EXACT_NAME_SCORE {
                            item.score
                        } else {
                            item.score * 0.8
                        },
                        ..item
                    }),
            );
        }
        items
    }

    fn mode(&self) -> Option<Mode<'_>> {
        self.config.enabled.then_some(Mode {
            name: MODE,
            label: "Files".into(),
            layout: Layout::List,
            placeholder: Some("Search files, or type a path".into()),
        })
    }

    fn list(&mut self, query: &str, cx: &Context) -> Vec<Item> {
        self.sync_config(&cx.config.files);
        let query = query.trim();
        if !self.config.enabled {
            Vec::new()
        } else if query.is_empty() {
            self.recent()
        } else if is_path(query) {
            self.browse(query)
        } else {
            self.matches(query, false, MAX_MODE_ROWS)
        }
    }

    fn children(&mut self, key: &str, query: &str, _cx: &Context) -> Option<Vec<Item>> {
        let filter = query.trim();
        // No name has a slash in it; as part of the path it would list another folder.
        Path::new(key).is_dir().then(|| match filter.contains('/') {
            true => Vec::new(),
            false => self.browse(&format!("{key}/{filter}")),
        })
    }

    fn activate(&mut self, key: &str, action: &str, _cx: &Context) -> Effect {
        if key.is_empty() {
            return Effect::Enter(MODE);
        }
        match action {
            BROWSE => return Effect::Browse,
            COPY => crate::clipboard::copy_text(key.to_owned(), false),
            REVEAL => reveal(key.to_owned()),
            _ => open(key),
        }
        self.history.record(key);
        Effect::Hide
    }

    fn targets(&mut self, key: &str, action: &str, _cx: &Context) -> Vec<Choice> {
        if action != OPEN_WITH {
            return Vec::new();
        }
        openers(&apps::current(), key, Path::new(key).is_dir())
    }

    fn chose(&mut self, key: &str) {
        self.history.record(key);
    }

    fn activate_on(&mut self, key: &str, action: &str, target: &str, cx: &Context) -> Effect {
        if action != OPEN_WITH {
            return self.activate(key, action, cx);
        }
        let index = apps::current();
        let Some(app) = index.apps.iter().find(|app| app.id == target) else {
            return Effect::Stay;
        };
        match apps::launch_with_file(app, key, cx.config) {
            Ok(()) => self.history.record(key),
            Err(e) => eprintln!("flint: cannot open {key} with {}: {e}", app.id),
        }
        Effect::Hide
    }

    fn choices(&mut self, kind: &str, query: &str, cx: &Context) -> Option<Vec<Choice>> {
        if kind != "File" || !self.config.enabled {
            return None;
        }
        let items = self.list(query, cx).into_iter();
        Some(
            items
                .map(|item| Choice {
                    key: item.key,
                    title: item.title,
                    detail: item.detail,
                })
                .collect(),
        )
    }

    fn shown(&mut self) {
        let stale = {
            let index = self.index.lock().expect("file index lock poisoned");
            index.scanned.is_none_or(|at| at.elapsed() > MAX_AGE)
        };
        if stale {
            self.rescan();
        }
    }
}

/// The apps `path` can be opened with as targets, the ones that name its type first.
fn openers(index: &AppIndex, path: &str, dir: bool) -> Vec<Choice> {
    let apps = index.openers(path, dir).into_iter();
    apps.map(|i| &index.apps[i])
        .map(|app| Choice {
            key: app.id.clone(),
            title: app.name.clone(),
            detail: app.generic_name.clone().unwrap_or_default(),
        })
        .collect()
}

/// Whether `query` names a place rather than something to search for.
fn is_path(query: &str) -> bool {
    query.starts_with('/') || query == "~" || query.starts_with("~/")
}

fn expand(path: &str, home: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => format!("{home}/"),
        Some(rest) if rest.starts_with('/') => format!("{home}{rest}"),
        _ => path.to_owned(),
    }
}

fn shorten(path: &str, home: &str) -> String {
    match path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_owned(),
    }
}

/// Everything under `roots`, without hidden, git-ignored and `exclude`d entries.
fn scan(roots: &[PathBuf], exclude: &[String]) -> Vec<Entry> {
    let Some((first, rest)) = roots.split_first() else {
        return Vec::new();
    };
    let mut builder = ignore::WalkBuilder::new(first);
    for root in rest {
        builder.add(root);
    }
    let exclude = exclude.to_vec();
    builder
        .require_git(false)
        .filter_entry(move |entry| {
            entry.depth() == 0
                || entry
                    .file_name()
                    .to_str()
                    .is_none_or(|name| !exclude.iter().any(|skip| skip == name))
        })
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() > 0)
        .filter_map(|entry| {
            // A link counts as what it points at, but is not walked into.
            let dir = entry.path().is_dir();
            Entry::new(entry.path(), dir)
        })
        .take(MAX_ENTRIES)
        .collect()
}

/// The entries of the folder `path` points into, as (path, is a folder, highlight). What
/// follows the last slash filters them; hidden entries only show once it starts with a dot.
fn browse(path: &str) -> Vec<(PathBuf, bool, Vec<u32>)> {
    let (folder, filter) = path.rsplit_once('/').unwrap_or(("", path));
    let folder = if folder.is_empty() { "/" } else { folder };
    let Ok(read) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut matcher = (!filter.is_empty()).then(|| Matcher::new(filter));
    let mut rows: Vec<(u32, String, PathBuf, bool, Vec<u32>)> = read
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with('.') && !filter.starts_with('.') {
                return None;
            }
            let (score, highlight) = match &mut matcher {
                None => (0, Vec::new()),
                Some(matcher) => {
                    let hit = matcher.score(&name)?;
                    (hit.score, hit.indices)
                }
            };
            let path = entry.path();
            let dir = path.is_dir();
            Some((score, name.to_lowercase(), path, dir, highlight))
        })
        .collect();
    rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| a.1.cmp(&b.1))
    });
    rows.truncate(MAX_MODE_ROWS);
    rows.into_iter()
        .map(|(_, _, path, dir, highlight)| (path, dir, highlight))
        .collect()
}

fn open(path: &str) {
    if let Err(e) = crate::apps::spawn_detached(&["xdg-open".into(), path.into()], None) {
        eprintln!("flint: cannot open {path}: {e}");
    }
}

/// Asks the file manager to show `path` selected in its folder, or opens the folder when
/// no file manager answers.
fn reveal(path: String) {
    std::thread::spawn(move || {
        let shown = std::process::Command::new("dbus-send")
            .args([
                "--session",
                "--print-reply",
                "--dest=org.freedesktop.FileManager1",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("array:string:{}", apps::file_uri(&path)),
                "string:",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !shown && let Some(parent) = Path::new(&path).parent().and_then(Path::to_str) {
            open(parent);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder with a few files that is removed again when dropped.
    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str, files: &[&str]) -> Self {
            let root =
                std::env::temp_dir().join(format!("flint-files-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "").unwrap();
            }
            Self(root)
        }

        fn files(&self, entries: Vec<Entry>) -> Files {
            Files {
                index: Arc::new(Mutex::new(Index {
                    entries,
                    scanned: Some(Instant::now()),
                    scanning: false,
                })),
                config: FilesConfig::default(),
                history: History::default(),
                notify: Notify::new(),
                home: self.0.to_str().unwrap().to_owned(),
                file_icon: svg::Handle::from_memory(b"<svg/>".as_slice()),
                folder_icon: svg::Handle::from_memory(b"<svg/>".as_slice()),
            }
        }

        fn scan(&self) -> Vec<Entry> {
            scan(std::slice::from_ref(&self.0), &["node_modules".to_owned()])
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        let mut names: Vec<&str> = entries.iter().map(Entry::name).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn scan_skips_hidden_ignored_and_excluded() {
        let tree = Tree::new(
            "scan",
            &[
                "notes/invoice.pdf",
                ".cache/junk",
                "node_modules/pkg/index.js",
                "code/build/out.o",
                "code/main.rs",
            ],
        );
        std::fs::write(tree.0.join("code/.gitignore"), "build/\n").unwrap();
        let entries = tree.scan();
        assert_eq!(names(&entries), ["code", "invoice.pdf", "main.rs", "notes"]);
        let code = entries.iter().find(|e| e.name() == "code").unwrap();
        assert!(code.dir);
        assert_eq!(code.parent(), tree.0.to_str().unwrap());
    }

    #[test]
    fn main_search_only_takes_word_start_matches() {
        let tree = Tree::new("strong", &["invoice-march.pdf", "reinvoiced.txt"]);
        let files = tree.files(tree.scan());
        let titles = |strong| -> Vec<String> {
            files
                .matches("invoice", strong, 10)
                .into_iter()
                .map(|item| item.title)
                .collect()
        };
        assert_eq!(titles(true), ["invoice-march.pdf"]);
        let exact = files.matches("invoice-march.pdf", true, 10);
        assert_eq!(exact.len(), 1);
        assert_eq!(titles(false).len(), 2);
    }

    #[test]
    fn a_file_named_as_typed_outranks_everything() {
        let tree = Tree::new("exact", &["flake.nix", "flake.nix.bak", "Music/a.mp3"]);
        let mut files = tree.files(tree.scan());
        let config = crate::config::Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let rows = files.search("flake.nix", &cx);
        let score = |title: &str| rows.iter().find(|row| row.title == title).unwrap().score;
        assert!(score("flake.nix") >= EXACT_NAME_SCORE);
        assert!(score("flake.nix.bak") < 10_000.0);
        // Not lost behind longer names that match as well.
        assert_eq!(files.matches("flake.nix", true, 1)[0].title, "flake.nix");
        // A plain name is no web address, so an app called the same stays ahead.
        let rows = files.search("music", &cx);
        assert!(rows.iter().all(|row| row.score < 10_000.0) && !rows.is_empty());
    }

    #[test]
    fn folders_on_the_way_match_in_the_mode() {
        let tree = Tree::new("path", &["taxes/2025/summary.pdf", "summary.txt"]);
        let files = tree.files(tree.scan());
        let found = files.matches("taxes summary", false, 10);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "summary.pdf");
        assert_eq!(found[0].detail, "~/taxes/2025");
    }

    #[test]
    fn browse_lists_a_folder_and_filters_by_the_last_part() {
        let tree = Tree::new("browse", &["b.txt", "a/inner.txt", ".hidden"]);
        let root = tree.0.to_str().unwrap();
        let list = |query: &str| -> Vec<String> {
            browse(&format!("{root}/{query}"))
                .into_iter()
                .map(|(path, ..)| path.file_name().unwrap().to_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(list(""), ["a", "b.txt"]);
        assert_eq!(list("b"), ["b.txt"]);
        assert_eq!(list(".h"), [".hidden"]);
        assert_eq!(list("a/"), ["inner.txt"]);
        assert!(list("missing/").is_empty());
    }

    #[test]
    fn folders_can_be_stepped_into_and_list_their_contents() {
        let tree = Tree::new("children", &["docs/a.txt", "docs/deep/b.txt", "c.txt"]);
        let mut files = tree.files(tree.scan());
        let config = crate::config::Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let rows = files.list("~/", &cx);
        let enters: Vec<(&str, bool)> = rows
            .iter()
            .map(|row| (row.title.as_str(), row.enter))
            .collect();
        assert_eq!(enters, [("docs", true), ("c.txt", false)]);

        let docs = tree.0.join("docs");
        let docs = docs.to_str().unwrap();
        assert!(matches!(files.activate(docs, BROWSE, &cx), Effect::Browse));
        let titles =
            |rows: Vec<Item>| -> Vec<String> { rows.into_iter().map(|row| row.title).collect() };
        let inside = files.children(docs, "", &cx).unwrap();
        assert!(inside[0].enter && !inside[1].enter);
        assert_eq!(titles(inside), ["deep", "a.txt"]);
        assert_eq!(titles(files.children(docs, "a", &cx).unwrap()), ["a.txt"]);
        assert!(files.children(docs, "../", &cx).unwrap().is_empty());
        assert!(files.children(docs, "deep/", &cx).unwrap().is_empty());
        let deep = format!("{docs}/deep");
        assert_eq!(titles(files.children(&deep, "", &cx).unwrap()), ["b.txt"]);
        assert!(files.children(&format!("{docs}/a.txt"), "", &cx).is_none());
        assert!(files.children(&format!("{docs}/gone"), "", &cx).is_none());
    }

    #[test]
    fn paths_expand_and_shorten() {
        assert_eq!(expand("~", "/home/u"), "/home/u/");
        assert_eq!(expand("~/a b", "/home/u"), "/home/u/a b");
        assert_eq!(expand("/etc", "/home/u"), "/etc");
        assert_eq!(shorten("/home/u/a", "/home/u"), "~/a");
        assert_eq!(shorten("/home/user2/a", "/home/u"), "/home/user2/a");
        assert!(is_path("~/x") && is_path("/") && !is_path("~x") && !is_path("a/b"));
        assert_eq!(apps::file_uri("/a b/é.txt"), "file:///a%20b/%C3%A9.txt");
    }
}
