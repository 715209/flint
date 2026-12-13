use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use flint_extension::{Action, Effect, Extension, Handle, Item, Shortcut, Value, open_url, run};
use serde_json::{Value as JsonValue, json};
use url::Url;

const DEFAULT_BASE_URL: &str = "https://api.klipy.com";
const DEFAULT_CONTENT_FILTER: &str = "medium";
const DEFAULT_PER_PAGE: usize = 24;
const QUERY_DEBOUNCE: Duration = Duration::from_millis(350);
const TRENDING_TTL: Duration = Duration::from_secs(30 * 60);
const QUERY_CACHE_SIZE: usize = 50;
const DOWNLOAD_THREADS: usize = 4;
const MAX_CACHE_BYTES: u64 = 200 * 1024 * 1024;
const CHANGE_INTERVAL: Duration = Duration::from_millis(100);
const TRENDING_KEY: &str = "@trending";
const SEARCH: &str = "search";
const COPY_LINK: &str = "copy-link";
const COPY_GIF: &str = "copy-gif";
const SAVE: &str = "save";
const OPEN: &str = "open";

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .new_agent()
});

#[derive(Clone)]
struct Settings {
    api_key: Option<String>,
    content_filter: String,
    locale: Option<String>,
    per_page: usize,
    base_url: String,
}

impl Settings {
    fn from_value(value: &Value) -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        Self::from_value_with_paths(value, &config_home, &home)
    }

    fn from_value_with_paths(value: &Value, config_home: &Path, home: &Path) -> Self {
        let api_key = resolve_api_key(value, config_home, home);
        let content_filter = value
            .get("content_filter")
            .and_then(JsonValue::as_str)
            .filter(|filter| matches!(*filter, "off" | "low" | "medium" | "high"))
            .unwrap_or(DEFAULT_CONTENT_FILTER)
            .to_owned();
        let locale = value
            .get("locale")
            .and_then(JsonValue::as_str)
            .filter(|locale| {
                locale.len() == 2 && locale.bytes().all(|byte| byte.is_ascii_alphabetic())
            })
            .map(str::to_ascii_uppercase);
        let per_page = value
            .get("per_page")
            .and_then(JsonValue::as_u64)
            .map_or(DEFAULT_PER_PAGE, |value| value.clamp(8, 50) as usize);
        let base_url = value
            .get("base_url")
            .and_then(JsonValue::as_str)
            .filter(|base| !base.trim().is_empty())
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/')
            .to_owned();
        Self {
            api_key,
            content_filter,
            locale,
            per_page,
            base_url,
        }
    }
}

fn resolve_api_key(value: &Value, config_home: &Path, home: &Path) -> Option<String> {
    if let Some(key) = value
        .get("api_key")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        return Some(key.to_owned());
    }

    let explicit_path = value
        .get("api_key_file")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let (path, is_explicit) = if let Some(file) = explicit_path {
        let path = if let Some(file) = file.strip_prefix("~/") {
            if !home.is_absolute() {
                return None;
            }
            home.join(file)
        } else {
            PathBuf::from(file)
        };
        if !path.is_absolute() {
            return None;
        }
        (path, true)
    } else {
        let config_home = if config_home.is_absolute() {
            config_home.to_path_buf()
        } else if home.is_absolute() {
            home.join(".config")
        } else {
            return None;
        };
        (config_home.join("flint/klipy-api-key"), false)
    };

    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(_) => {
            if is_explicit {
                eprintln!("Could not read KLIPY API key file: {}", path.display());
            }
            return None;
        }
    };
    let key = contents.trim();
    (!key.is_empty()).then(|| key.to_owned())
}

#[derive(Clone, Default)]
struct Formats {
    gif: Option<String>,
    webp: Option<String>,
    jpg: Option<String>,
}

impl Formats {
    fn parse(value: Option<&JsonValue>) -> Self {
        let parse = |format: &str| {
            value
                .and_then(|value| value.get(format))
                .and_then(|value| value.get("url"))
                .and_then(JsonValue::as_str)
                .filter(|url| valid_media_url(url))
                .map(str::to_owned)
        };
        Self {
            gif: parse("gif"),
            webp: parse("webp"),
            jpg: parse("jpg"),
        }
    }
}

#[derive(Clone, Default)]
struct FileVariants {
    hd: Formats,
    md: Formats,
    sm: Formats,
    xs: Formats,
}

impl FileVariants {
    fn parse(value: Option<&JsonValue>) -> Self {
        Self {
            hd: Formats::parse(value.and_then(|value| value.get("hd"))),
            md: Formats::parse(value.and_then(|value| value.get("md"))),
            sm: Formats::parse(value.and_then(|value| value.get("sm"))),
            xs: Formats::parse(value.and_then(|value| value.get("xs"))),
        }
    }

    fn still_thumbnail(&self) -> Option<(String, String, String)> {
        self.xs
            .jpg
            .as_ref()
            .map(|url| (url.clone(), "xs".into(), "jpg".into()))
            .or_else(|| {
                self.sm
                    .jpg
                    .as_ref()
                    .map(|url| (url.clone(), "sm".into(), "jpg".into()))
            })
    }

    fn preview(&self) -> Option<(String, String, String)> {
        self.sm
            .webp
            .as_ref()
            .map(|url| (url.clone(), "sm".into(), "webp".into()))
            .or_else(|| {
                self.sm
                    .gif
                    .as_ref()
                    .map(|url| (url.clone(), "sm".into(), "gif".into()))
            })
            .or_else(|| {
                self.xs
                    .webp
                    .as_ref()
                    .map(|url| (url.clone(), "xs".into(), "webp".into()))
            })
    }

    fn share_link(&self) -> Option<&str> {
        self.md
            .gif
            .as_deref()
            .or(self.hd.gif.as_deref())
            .or(self.sm.gif.as_deref())
    }

    fn copy_gif(&self) -> Option<(String, String, String)> {
        self.md
            .gif
            .as_ref()
            .map(|url| (url.clone(), "md".into(), "gif".into()))
            .or_else(|| {
                self.sm
                    .gif
                    .as_ref()
                    .map(|url| (url.clone(), "sm".into(), "gif".into()))
            })
    }
}

#[derive(Clone)]
struct GifEntry {
    slug: String,
    title: String,
    files: FileVariants,
    icon_path: Option<PathBuf>,
    preview_path: Option<PathBuf>,
}

impl GifEntry {
    fn item(&self) -> Item {
        let mut item = Item::new(format!("gif:{}", self.slug), self.title.clone())
            .kind("GIFs")
            .add_action(Action::new(COPY_LINK, "Copy link"));
        if let Some(path) = &self.icon_path {
            item = item.icon(path.to_string_lossy().into_owned());
        }
        if let Some(path) = &self.preview_path {
            item = item.preview(path.to_string_lossy().into_owned());
        }
        if self.files.copy_gif().is_some() {
            item = item
                .add_action(Action::new(COPY_GIF, "Copy GIF").shortcut(Shortcut::ShiftEnter))
                .add_action(Action::new(SAVE, "Save to Downloads"));
        }
        item.add_action(Action::new(OPEN, "Open in browser"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApiError {
    RateLimit,
    Failed,
}

impl ApiError {
    fn item(self) -> Item {
        match self {
            Self::RateLimit => Item::new("rate-limit", "KLIPY rate limit reached")
                .detail("Test keys allow 100 requests per hour")
                .kind("GIFs"),
            Self::Failed => Item::new("request-failed", "KLIPY request failed").kind("GIFs"),
        }
    }
}

#[derive(Default)]
struct State {
    cache: VecDeque<(String, Vec<GifEntry>)>,
    trending: Option<(Instant, Vec<GifEntry>)>,
    current_key: Option<String>,
    current_results: Vec<GifEntry>,
    current_error: Option<ApiError>,
    remembered_query: Option<String>,
    generation: u64,
    request_pending: bool,
    in_flight_downloads: HashSet<PathBuf>,
    copy_requested: HashSet<PathBuf>,
    last_changed: Option<Instant>,
    notification_pending: bool,
}

struct Gifs {
    settings: Settings,
    customer_id: String,
    cache_dir: PathBuf,
    state: Arc<Mutex<State>>,
    query_sender: Option<Sender<QueryRequest>>,
    download_sender: Option<Sender<DownloadTask>>,
    handle: Option<Handle>,
}

impl Default for Gifs {
    fn default() -> Self {
        Self {
            settings: Settings::from_value(&json!({})),
            customer_id: String::new(),
            cache_dir: PathBuf::new(),
            state: Arc::new(Mutex::new(State::default())),
            query_sender: None,
            download_sender: None,
            handle: None,
        }
    }
}

impl Extension for Gifs {
    fn init(&mut self, settings: &Value, handle: Handle) {
        self.settings = Settings::from_value(settings);
        let data_dir = xdg_data_home().join("flint/gifs");
        let cache_dir = xdg_cache_home().join("flint/gifs");
        let _ = fs::create_dir_all(&data_dir);
        let _ = fs::create_dir_all(&cache_dir);
        self.customer_id = customer_id(&data_dir);
        self.cache_dir = cache_dir;
        prune_cache(&self.cache_dir);
        self.handle = Some(handle.clone());

        let (query_sender, query_receiver) = mpsc::channel();
        let (download_sender, download_receiver) = mpsc::channel();
        self.query_sender = Some(query_sender);
        self.download_sender = Some(download_sender.clone());
        start_download_workers(download_receiver, self.state.clone(), handle.clone());
        start_query_worker(
            query_receiver,
            self.settings.clone(),
            self.customer_id.clone(),
            self.cache_dir.clone(),
            download_sender,
            self.state.clone(),
            handle.clone(),
        );
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        if !mode {
            let Some(term) = search_prefix(query) else {
                return Vec::new();
            };
            return vec![
                Item::new(
                    format!("search:{term}"),
                    format!("Search KLIPY for “{term}”"),
                )
                .kind("GIFs")
                .add_action(Action::new(SEARCH, "Search"))
                .score(200.0),
            ];
        }

        if self.settings.api_key.is_none() {
            return vec![missing_key_item()];
        }

        let query = query.trim();
        let term = {
            let mut state = self.state.lock().expect("KLIPY state lock poisoned");
            if query.is_empty() {
                state.remembered_query.clone().unwrap_or_default()
            } else {
                state.remembered_query = None;
                query.to_owned()
            }
        };
        let trending = term.is_empty();
        let key = if trending {
            TRENDING_KEY.to_owned()
        } else {
            format!("search:{term}")
        };

        let now = Instant::now();
        let mut request = None;
        let items = {
            let mut state = self.state.lock().expect("KLIPY state lock poisoned");
            let changed = state.current_key.as_deref() != Some(key.as_str());
            let cached = if changed {
                cached_results(&mut state, &key, trending, now)
            } else {
                None
            };
            let refresh_trending = trending
                && !state.request_pending
                && state.current_error.is_none()
                && state
                    .trending
                    .as_ref()
                    .is_none_or(|(fetched, _)| now.duration_since(*fetched) >= TRENDING_TTL);

            if changed || refresh_trending {
                let cache_hit = cached.is_some();
                state.generation = state.generation.wrapping_add(1);
                state.current_key = Some(key.clone());
                if let Some(cached) = cached {
                    state.current_results = cached;
                }
                state.current_error = None;
                state.request_pending = false;
                if !cache_hit {
                    state.request_pending = true;
                    request = Some(QueryRequest {
                        key: key.clone(),
                        term: term.clone(),
                        trending,
                        generation: state.generation,
                    });
                }
            }
            items_from_state(&state)
        };
        if let Some(request) = request
            && self
                .query_sender
                .as_ref()
                .is_some_and(|sender| sender.send(request).is_err())
        {
            let mut state = self.state.lock().expect("KLIPY state lock poisoned");
            state.request_pending = false;
        }
        items
    }

    fn shown(&mut self) {
        let mut state = self.state.lock().expect("KLIPY state lock poisoned");
        state.remembered_query = None;
        state.current_key = None;
        state.current_results.clear();
        state.current_error = None;
        state.request_pending = false;
        state.generation = state.generation.wrapping_add(1);
    }

    // Status rows list no actions, so Enter on them arrives here.
    fn activate(&mut self, _key: &str) -> Effect {
        Effect::Stay
    }

    fn run_on_text(&mut self, _action: &str, text: &str, _target: Option<&str>) -> Effect {
        self.state
            .lock()
            .expect("KLIPY state lock poisoned")
            .remembered_query = Some(text.trim().to_owned());
        Effect::Enter
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        if let Some(query) = key.strip_prefix("search:") {
            self.state
                .lock()
                .expect("KLIPY state lock poisoned")
                .remembered_query = Some(query.to_owned());
            return Effect::Enter;
        }
        let Some(slug) = key.strip_prefix("gif:") else {
            return Effect::Stay;
        };
        let entry = self
            .state
            .lock()
            .expect("KLIPY state lock poisoned")
            .current_results
            .iter()
            .find(|entry| entry.slug == slug)
            .cloned();
        let Some(entry) = entry else {
            return Effect::Stay;
        };
        match action {
            COPY_LINK => self.copy_link(entry),
            COPY_GIF => self.copy_gif(entry),
            SAVE => self.save(entry),
            OPEN => {
                if let Some(url) = entry.files.share_link().map(str::to_owned) {
                    thread::spawn(move || open_url(&url));
                }
                Effect::Hide
            }
            _ => Effect::Stay,
        }
    }
}

impl Gifs {
    fn copy_link(&self, entry: GifEntry) -> Effect {
        let Some(url) = entry.files.share_link().map(str::to_owned) else {
            return Effect::Stay;
        };
        if let Some(handle) = self.handle.as_ref() {
            handle.copy(&url, false);
        }
        if let Some(api_key) = self.settings.api_key.clone() {
            let settings = self.settings.clone();
            let customer_id = self.customer_id.clone();
            let slug = entry.slug;
            let query = self.current_query();
            thread::spawn(move || send_share(&settings, &api_key, &customer_id, &slug, &query));
        }
        Effect::Hide
    }

    fn copy_gif(&self, entry: GifEntry) -> Effect {
        let Some((url, size, ext)) = entry.files.copy_gif() else {
            return Effect::Stay;
        };
        let path = media_path(&self.cache_dir, &entry.slug, &size, &ext);
        if path.is_file() {
            if let Some(handle) = &self.handle {
                handle.copy_file(&path.to_string_lossy(), "image/gif");
            }
            return Effect::Hide;
        }
        let enqueue = {
            let mut state = self.state.lock().expect("KLIPY state lock poisoned");
            if state.in_flight_downloads.insert(path.clone()) {
                true
            } else {
                state.copy_requested.insert(path.clone());
                false
            }
        };
        if !enqueue {
            return Effect::Hide;
        }
        let Some(sender) = &self.download_sender else {
            self.state
                .lock()
                .expect("KLIPY state lock poisoned")
                .in_flight_downloads
                .remove(&path);
            return Effect::Hide;
        };
        let task = DownloadTask {
            url,
            path: path.clone(),
            slug: entry.slug,
            kind: DownloadKind::Copy,
        };
        if sender.send(task).is_err() {
            self.state
                .lock()
                .expect("KLIPY state lock poisoned")
                .in_flight_downloads
                .remove(&path);
        }
        Effect::Hide
    }

    fn save(&self, entry: GifEntry) -> Effect {
        let Some((url, size, ext)) = entry.files.copy_gif() else {
            return Effect::Stay;
        };
        let cached = media_path(&self.cache_dir, &entry.slug, &size, &ext);
        thread::spawn(move || {
            let folder = downloads_dir();
            if let Err(error) = fs::create_dir_all(&folder) {
                eprintln!("flint-ext-gifs: cannot use {}: {error}", folder.display());
                return;
            }
            let path = free_path(&folder, &entry.slug, &ext);
            let saved = download_media(&url, &cached) && fs::copy(&cached, &path).is_ok();
            if !saved {
                let _ = fs::remove_file(&path);
                eprintln!("flint-ext-gifs: cannot save {}", path.display());
            }
        });
        Effect::Hide
    }

    fn current_query(&self) -> String {
        self.state
            .lock()
            .expect("KLIPY state lock poisoned")
            .current_key
            .as_deref()
            .and_then(|key| key.strip_prefix("search:"))
            .unwrap_or_default()
            .to_owned()
    }
}

/// The user's downloads folder: `XDG_DOWNLOAD_DIR`, from the environment or from
/// `user-dirs.dirs`, or else `~/Downloads`.
fn downloads_dir() -> PathBuf {
    let home = xdg_home("HOME", "");
    if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    fs::read_to_string(xdg_home("XDG_CONFIG_HOME", ".config").join("user-dirs.dirs"))
        .ok()
        .and_then(|dirs| configured_downloads(&dirs, &home))
        .unwrap_or_else(|| home.join("Downloads"))
}

fn configured_downloads(dirs: &str, home: &Path) -> Option<PathBuf> {
    let value = dirs
        .lines()
        .find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?
        .trim()
        .trim_matches('"');
    match value.strip_prefix("$HOME") {
        Some(rest) => Some(home.join(rest.trim_start_matches('/'))),
        None if value.starts_with('/') => Some(PathBuf::from(value)),
        None => None,
    }
}

/// `name.extension` in `folder`, numbered when that is taken.
fn free_path(folder: &Path, name: &str, extension: &str) -> PathBuf {
    let mut path = folder.join(format!("{name}.{extension}"));
    let mut number = 1;
    // Creating the file claims the name, so a save still downloading keeps it.
    while let Err(error) = fs::File::create_new(&path) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            break;
        }
        path = folder.join(format!("{name}-{number}.{extension}"));
        number += 1;
    }
    path
}

fn missing_key_item() -> Item {
    Item::new("missing-api-key", "Add a KLIPY API key")
        .detail("Put your KLIPY key in ~/.config/flint/klipy-api-key")
        .kind("GIFs")
}

fn search_prefix(query: &str) -> Option<&str> {
    let term = query.strip_prefix("gif ")?.trim();
    (!term.is_empty()).then_some(term)
}

fn valid_media_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn parse_response(payload: &JsonValue, cache_dir: &Path) -> Result<Vec<GifEntry>, ApiError> {
    let entries = payload
        .get("data")
        .and_then(|data| data.get("data"))
        .and_then(JsonValue::as_array)
        .ok_or(ApiError::Failed)?;
    Ok(entries
        .iter()
        .filter_map(|entry| parse_entry(entry, cache_dir))
        .collect())
}

fn parse_entry(value: &JsonValue, cache_dir: &Path) -> Option<GifEntry> {
    let slug = value.get("slug")?.as_str()?.trim();
    if !valid_slug(slug) {
        return None;
    }
    let files = FileVariants::parse(value.get("file"));
    files.share_link()?;
    let title = value
        .get("title")
        .and_then(JsonValue::as_str)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(slug)
        .to_owned();
    let icon_path = files.still_thumbnail().and_then(|(_, size, ext)| {
        let path = media_path(cache_dir, slug, &size, &ext);
        path.is_file().then_some(path)
    });
    let preview_path = files.preview().and_then(|(_, size, ext)| {
        let path = media_path(cache_dir, slug, &size, &ext);
        path.is_file().then_some(path)
    });
    Some(GifEntry {
        slug: slug.to_owned(),
        title,
        files,
        icon_path,
        preview_path,
    })
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn cached_results(
    state: &mut State,
    key: &str,
    trending: bool,
    now: Instant,
) -> Option<Vec<GifEntry>> {
    if trending {
        return state
            .trending
            .as_ref()
            .filter(|(fetched, _)| now.duration_since(*fetched) < TRENDING_TTL)
            .map(|(_, entries)| entries.clone());
    }
    let index = state
        .cache
        .iter()
        .position(|(cached_key, _)| cached_key == key)?;
    let cached = state.cache.remove(index)?;
    let results = cached.1.clone();
    state.cache.push_back(cached);
    Some(results)
}

fn items_from_state(state: &State) -> Vec<Item> {
    if let Some(error) = state.current_error {
        return vec![error.item()];
    }
    state.current_results.iter().map(GifEntry::item).collect()
}

fn xdg_data_home() -> PathBuf {
    xdg_home("XDG_DATA_HOME", ".local/share")
}

fn xdg_cache_home() -> PathBuf {
    xdg_home("XDG_CACHE_HOME", ".cache")
}

fn xdg_home(variable: &str, fallback: &str) -> PathBuf {
    let path = std::env::var_os(variable)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(fallback)))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    std::path::absolute(path).unwrap_or_else(|_| PathBuf::from("."))
}

fn customer_id(data_dir: &Path) -> String {
    let path = data_dir.join("customer_id");
    if let Ok(value) = fs::read_to_string(&path) {
        let value = value.trim();
        if value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return value.to_owned();
        }
    }
    let id = random_hex();
    if fs::create_dir_all(data_dir).is_ok() {
        let _ = fs::write(path, &id);
    }
    id
}

fn random_hex() -> String {
    let mut bytes = [0_u8; 16];
    let random = fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !random {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        bytes.copy_from_slice(&now.to_le_bytes());
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::with_capacity(32);
    for byte in bytes {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 0x0f) as usize] as char);
    }
    id
}

fn prune_cache(cache_dir: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut files = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            metadata
                .is_file()
                .then(|| (entry.path(), metadata.len(), metadata.modified().ok()))
        })
        .collect::<Vec<_>>();
    let mut total = files.iter().map(|(_, size, _)| *size).sum::<u64>();
    if total <= MAX_CACHE_BYTES {
        return;
    }
    files.sort_by_key(|(_, _, modified)| modified.unwrap_or(SystemTime::UNIX_EPOCH));
    for (path, size, _) in files {
        if total <= MAX_CACHE_BYTES {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

fn media_path(cache_dir: &Path, slug: &str, size: &str, extension: &str) -> PathBuf {
    cache_dir.join(format!("{slug}-{size}.{extension}"))
}

struct QueryRequest {
    key: String,
    term: String,
    trending: bool,
    generation: u64,
}

#[derive(Clone, Copy)]
enum DownloadKind {
    Thumbnail,
    Preview,
    Copy,
}

struct DownloadTask {
    url: String,
    path: PathBuf,
    slug: String,
    kind: DownloadKind,
}

fn start_query_worker(
    receiver: Receiver<QueryRequest>,
    settings: Settings,
    customer_id: String,
    cache_dir: PathBuf,
    download_sender: Sender<DownloadTask>,
    state: Arc<Mutex<State>>,
    handle: Handle,
) {
    let _ = thread::Builder::new()
        .name("flint-gifs-query".into())
        .spawn(move || {
            query_worker(
                receiver,
                settings,
                customer_id,
                cache_dir,
                download_sender,
                state,
                handle,
            )
        })
        .ok();
}

fn query_worker(
    receiver: Receiver<QueryRequest>,
    settings: Settings,
    customer_id: String,
    cache_dir: PathBuf,
    download_sender: Sender<DownloadTask>,
    state: Arc<Mutex<State>>,
    handle: Handle,
) {
    loop {
        let mut request = match receiver.recv() {
            Ok(request) => request,
            Err(_) => return,
        };
        loop {
            match receiver.recv_timeout(QUERY_DEBOUNCE) {
                Ok(next) => request = next,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let current = {
            let state = state.lock().expect("KLIPY state lock poisoned");
            state.generation == request.generation
                && state.current_key.as_deref() == Some(request.key.as_str())
        };
        if !current {
            continue;
        }
        let result = fetch_results(&settings, &customer_id, &request, &cache_dir);
        let entries = {
            let mut state = state.lock().expect("KLIPY state lock poisoned");
            if state.generation != request.generation
                || state.current_key.as_deref() != Some(request.key.as_str())
            {
                continue;
            }
            state.request_pending = false;
            match result {
                Ok(entries) => {
                    if request.trending {
                        state.trending = Some((Instant::now(), entries.clone()));
                    } else {
                        state.cache.retain(|(key, _)| key != &request.key);
                        state
                            .cache
                            .push_back((request.key.clone(), entries.clone()));
                        while state.cache.len() > QUERY_CACHE_SIZE {
                            state.cache.pop_front();
                        }
                    }
                    state.current_error = None;
                    state.current_results = entries.clone();
                    Some(entries)
                }
                Err(error) => {
                    state.current_error = Some(error);
                    state.current_results.clear();
                    None
                }
            }
        };
        if let Some(entries) = entries {
            schedule_downloads(&entries, &cache_dir, &download_sender, &state);
        }
        notify_changed(&state, &handle);
    }
}

fn fetch_results(
    settings: &Settings,
    customer_id: &str,
    request: &QueryRequest,
    cache_dir: &Path,
) -> Result<Vec<GifEntry>, ApiError> {
    let api_key = settings.api_key.as_deref().ok_or(ApiError::Failed)?;
    let url = build_api_url(
        settings,
        api_key,
        customer_id,
        if request.trending {
            None
        } else {
            Some(&request.term)
        },
    )?;
    let mut response = AGENT
        .get(url.as_str())
        .call()
        .map_err(|error| match error {
            ureq::Error::StatusCode(429) => ApiError::RateLimit,
            _ => ApiError::Failed,
        })?;
    let payload =
        serde_json::from_reader(response.body_mut().as_reader()).map_err(|_| ApiError::Failed)?;
    parse_response(&payload, cache_dir)
}

fn schedule_downloads(
    entries: &[GifEntry],
    cache_dir: &Path,
    sender: &Sender<DownloadTask>,
    state: &Arc<Mutex<State>>,
) {
    let mut tasks = Vec::new();
    for entry in entries {
        if entry.icon_path.is_none()
            && let Some((url, size, extension)) = entry.files.still_thumbnail()
        {
            tasks.push(DownloadTask {
                url,
                path: media_path(cache_dir, &entry.slug, &size, &extension),
                slug: entry.slug.clone(),
                kind: DownloadKind::Thumbnail,
            });
        }
        if entry.preview_path.is_none()
            && let Some((url, size, extension)) = entry.files.preview()
        {
            tasks.push(DownloadTask {
                url,
                path: media_path(cache_dir, &entry.slug, &size, &extension),
                slug: entry.slug.clone(),
                kind: DownloadKind::Preview,
            });
        }
    }
    for task in tasks {
        let should_send = {
            let mut state = state.lock().expect("KLIPY state lock poisoned");
            !task.path.is_file() && state.in_flight_downloads.insert(task.path.clone())
        };
        let path = task.path.clone();
        if should_send && sender.send(task).is_err() {
            state
                .lock()
                .expect("KLIPY state lock poisoned")
                .in_flight_downloads
                .remove(&path);
            return;
        }
    }
}

fn start_download_workers(
    receiver: Receiver<DownloadTask>,
    state: Arc<Mutex<State>>,
    handle: Handle,
) {
    let receiver = Arc::new(Mutex::new(receiver));
    for number in 0..DOWNLOAD_THREADS {
        let receiver = receiver.clone();
        let state = state.clone();
        let handle = handle.clone();
        let _ = thread::Builder::new()
            .name(format!("flint-gifs-download-{number}"))
            .spawn(move || {
                loop {
                    let task = receiver
                        .lock()
                        .expect("KLIPY download queue lock poisoned")
                        .recv();
                    let Ok(task) = task else {
                        return;
                    };
                    let success = download_media(&task.url, &task.path);
                    let (changed, copy_requested) = {
                        let mut state = state.lock().expect("KLIPY state lock poisoned");
                        state.in_flight_downloads.remove(&task.path);
                        let copy_requested = state.copy_requested.remove(&task.path);
                        let changed = success
                            && update_entry_path(
                                &mut state,
                                &task.slug,
                                task.kind,
                                task.path.clone(),
                            );
                        (changed, copy_requested)
                    };
                    if success && (matches!(task.kind, DownloadKind::Copy) || copy_requested) {
                        handle.copy_file(&task.path.to_string_lossy(), "image/gif");
                    } else if changed {
                        notify_changed(&state, &handle);
                    }
                }
            });
    }
}

fn download_media(url: &str, path: &Path) -> bool {
    if path.is_file() {
        return true;
    }
    let Ok(mut response) = AGENT.get(url).call() else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    // One temporary file per download, so two fetching the same file don't share it.
    static DOWNLOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = path.with_extension(format!(
        "{}.{}-{}.tmp",
        path.extension().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        DOWNLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut file = match fs::File::create(&temp) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut body = response.body_mut().as_reader();
    if std::io::copy(&mut body, &mut file).is_err() {
        let _ = fs::remove_file(temp);
        return false;
    }
    drop(file);
    if fs::rename(&temp, path).is_err() {
        let _ = fs::remove_file(temp);
        return false;
    }
    true
}

fn update_entry_path(state: &mut State, slug: &str, kind: DownloadKind, path: PathBuf) -> bool {
    if matches!(kind, DownloadKind::Copy) {
        return false;
    }
    let mut changed = false;
    for (_, entries) in &mut state.cache {
        for entry in entries.iter_mut().filter(|entry| entry.slug == slug) {
            changed |= set_entry_path(entry, kind, path.clone());
        }
    }
    if let Some((_, entries)) = &mut state.trending {
        for entry in entries.iter_mut().filter(|entry| entry.slug == slug) {
            changed |= set_entry_path(entry, kind, path.clone());
        }
    }
    for entry in state
        .current_results
        .iter_mut()
        .filter(|entry| entry.slug == slug)
    {
        changed |= set_entry_path(entry, kind, path.clone());
    }
    changed
}

fn set_entry_path(entry: &mut GifEntry, kind: DownloadKind, path: PathBuf) -> bool {
    let slot = match kind {
        DownloadKind::Thumbnail => &mut entry.icon_path,
        DownloadKind::Preview => &mut entry.preview_path,
        DownloadKind::Copy => return false,
    };
    if slot.as_ref() == Some(&path) {
        return false;
    }
    *slot = Some(path);
    true
}

fn notify_changed(state: &Arc<Mutex<State>>, handle: &Handle) {
    let (notify_now, delay) = {
        let mut state = state.lock().expect("KLIPY state lock poisoned");
        let now = Instant::now();
        match state.last_changed {
            None => {
                state.last_changed = Some(now);
                (true, None)
            }
            Some(last_changed) if now.duration_since(last_changed) >= CHANGE_INTERVAL => {
                state.last_changed = Some(now);
                (true, None)
            }
            Some(last_changed) if !state.notification_pending => {
                state.notification_pending = true;
                (
                    false,
                    Some(CHANGE_INTERVAL.saturating_sub(now.duration_since(last_changed))),
                )
            }
            Some(_) => (false, None),
        }
    };
    if notify_now {
        handle.changed();
    } else if let Some(delay) = delay {
        let state = state.clone();
        let handle = handle.clone();
        thread::spawn(move || {
            thread::sleep(delay);
            let should_notify = {
                let mut state = state.lock().expect("KLIPY state lock poisoned");
                if state.notification_pending {
                    state.notification_pending = false;
                    state.last_changed = Some(Instant::now());
                    true
                } else {
                    false
                }
            };
            if should_notify {
                handle.changed();
            }
        });
    }
}

fn build_api_url(
    settings: &Settings,
    api_key: &str,
    customer_id: &str,
    query: Option<&str>,
) -> Result<Url, ApiError> {
    let mut url = Url::parse(&settings.base_url).map_err(|_| ApiError::Failed)?;
    {
        let mut path = url.path_segments_mut().map_err(|_| ApiError::Failed)?;
        path.pop_if_empty();
        path.extend(["api", "v1", api_key, "gifs"]);
        path.push(if query.is_some() {
            "search"
        } else {
            "trending"
        });
    }
    let mut pairs = url.query_pairs_mut();
    pairs.append_pair("page", "1");
    pairs.append_pair("per_page", &settings.per_page.to_string());
    pairs.append_pair("customer_id", customer_id);
    pairs.append_pair("content_filter", &settings.content_filter);
    if let Some(locale) = &settings.locale {
        pairs.append_pair("locale", locale);
    }
    pairs.append_pair("format_filter", "gif,webp,jpg");
    if let Some(query) = query {
        pairs.append_pair("q", query);
    }
    drop(pairs);
    Ok(url)
}

fn send_share(settings: &Settings, api_key: &str, customer_id: &str, slug: &str, query: &str) {
    let Ok(mut url) = Url::parse(&settings.base_url) else {
        return;
    };
    {
        let Ok(mut path) = url.path_segments_mut() else {
            return;
        };
        path.pop_if_empty();
        path.extend(["api", "v1", api_key, "gifs", "share"]);
        path.push(slug);
    }
    let body = json!({
        "customer_id": customer_id,
        "q": query,
    })
    .to_string();
    let _ = AGENT
        .post(url.as_str())
        .header("content-type", "application/json")
        .send(body.as_bytes());
}

fn main() {
    #[expect(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    run(Gifs::default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "flint-ext-gifs-key-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const FULL_FIXTURE: &str = r#"
        {
          "result": true,
          "data": {
            "data": [{
              "id": 8041071659142944,
              "slug": "hello-hi-662",
              "title": "Hello",
              "file": {
                "hd": {"gif": {"url": "https://media.example/hd.gif"}},
                "md": {"gif": {"url": "https://media.example/md.gif"}},
                "sm": {
                  "webp": {"url": "https://media.example/sm.webp"},
                  "gif": {"url": "https://media.example/sm.gif"},
                  "jpg": {"url": "https://media.example/sm.jpg"}
                },
                "xs": {"jpg": {"url": "https://media.example/xs.jpg"}}
              }
            }]
          }
        }
    "#;

    #[test]
    fn downloads_folder_follows_user_dirs_and_saved_names_do_not_clash() {
        let home = Path::new("/home/me");
        let dirs = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/dl\"\n";
        assert_eq!(configured_downloads(dirs, home), Some(home.join("dl")));
        assert_eq!(
            configured_downloads("XDG_DOWNLOAD_DIR=\"/data/dl\"\n", home),
            Some(PathBuf::from("/data/dl"))
        );
        assert_eq!(
            configured_downloads("XDG_DOWNLOAD_DIR=\"dl\"\n", home),
            None
        );
        assert_eq!(configured_downloads("", home), None);

        let folder = std::env::temp_dir().join(format!("flint-gifs-save-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        assert_eq!(free_path(&folder, "wave", "gif"), folder.join("wave.gif"));
        fs::write(folder.join("wave.gif"), b"").unwrap();
        assert_eq!(free_path(&folder, "wave", "gif"), folder.join("wave-1.gif"));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn parses_complete_and_sparse_fixture_results() {
        let full: JsonValue = serde_json::from_str(FULL_FIXTURE).unwrap();
        let entries = parse_response(&full, Path::new("/missing/cache")).unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.slug, "hello-hi-662");
        assert_eq!(
            entry.files.share_link(),
            Some("https://media.example/md.gif")
        );
        assert_eq!(
            entry.files.still_thumbnail(),
            Some((
                "https://media.example/xs.jpg".into(),
                "xs".into(),
                "jpg".into()
            ))
        );
        assert_eq!(
            entry.files.preview(),
            Some((
                "https://media.example/sm.webp".into(),
                "sm".into(),
                "webp".into()
            ))
        );

        let sparse: JsonValue = json!({
            "data": {
                "data": [
                    {"slug": "sparse", "file": {"sm": {"gif": {"url": "https://media.example/sm.gif"}}}},
                    {"slug": "empty", "file": {}},
                    {"file": {"md": {"gif": {"url": "https://media.example/md.gif"}}}}
                ]
            }
        });
        let entries = parse_response(&sparse, Path::new("/missing/cache")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "sparse");
        assert_eq!(entries[0].files.preview().unwrap().1, "sm");
        assert_eq!(entries[0].files.copy_gif().unwrap().2, "gif");
    }

    #[test]
    fn builds_encoded_search_and_trending_urls_with_clamped_settings() {
        let settings = Settings::from_value(&json!({
            "api_key": "key",
            "base_url": "http://127.0.0.1:8080/",
            "per_page": 100,
            "locale": "us",
            "content_filter": "low"
        }));
        assert_eq!(settings.per_page, 50);
        assert_eq!(settings.locale.as_deref(), Some("US"));
        let search =
            build_api_url(&settings, "key/part", "customer id", Some("cats & dogs")).unwrap();
        assert!(search.path().contains("key%2Fpart"));
        let pairs = search.query_pairs().collect::<Vec<_>>();
        assert!(pairs.contains(&("q".into(), "cats & dogs".into())));
        assert!(pairs.contains(&("per_page".into(), "50".into())));
        assert!(pairs.contains(&("format_filter".into(), "gif,webp,jpg".into())));
        assert!(pairs.contains(&("locale".into(), "US".into())));

        let trending = build_api_url(&settings, "key", "customer", None).unwrap();
        assert!(trending.path().ends_with("/gifs/trending"));
        assert!(!trending.query_pairs().any(|(key, _)| key == "q"));
    }

    #[test]
    fn media_format_fallbacks_follow_klipy_preferences() {
        let files = FileVariants {
            hd: Formats {
                gif: Some("hd.gif".into()),
                ..Formats::default()
            },
            md: Formats::default(),
            sm: Formats {
                gif: Some("sm.gif".into()),
                jpg: Some("sm.jpg".into()),
                ..Formats::default()
            },
            xs: Formats {
                webp: Some("xs.webp".into()),
                jpg: Some("xs.jpg".into()),
                ..Formats::default()
            },
        };
        assert_eq!(
            files.still_thumbnail(),
            Some(("xs.jpg".into(), "xs".into(), "jpg".into()))
        );
        assert_eq!(
            files.preview(),
            Some(("sm.gif".into(), "sm".into(), "gif".into()))
        );
        assert_eq!(files.share_link(), Some("hd.gif"));
        assert_eq!(
            files.copy_gif(),
            Some(("sm.gif".into(), "sm".into(), "gif".into()))
        );
    }

    #[test]
    fn detects_prefix_and_returns_missing_key_row() {
        assert_eq!(search_prefix("gif cat"), Some("cat"));
        assert_eq!(search_prefix("gif   cat "), Some("cat"));
        assert_eq!(search_prefix("gif "), None);
        assert_eq!(search_prefix("cat"), None);

        let item = missing_key_item();
        assert_eq!(item.title, "Add a KLIPY API key");
        assert_eq!(
            item.detail,
            "Put your KLIPY key in ~/.config/flint/klipy-api-key"
        );
    }

    #[test]
    fn reads_and_trims_explicit_api_key_file() {
        let temp_dir = TestDir::new();
        let file = temp_dir.path().join("klipy-key");
        fs::write(&file, " key\n").unwrap();
        let value = json!({"api_key_file": file.to_string_lossy().into_owned()});

        assert_eq!(
            resolve_api_key(&value, temp_dir.path(), temp_dir.path()),
            Some("key".into())
        );
    }

    #[test]
    fn inline_api_key_takes_precedence_over_file() {
        let temp_dir = TestDir::new();
        let file = temp_dir.path().join("klipy-key");
        fs::write(&file, "file-key").unwrap();
        let value = json!({
            "api_key": " inline-key ",
            "api_key_file": file.to_string_lossy().into_owned()
        });

        assert_eq!(
            resolve_api_key(&value, temp_dir.path(), temp_dir.path()),
            Some("inline-key".into())
        );
    }

    #[test]
    fn missing_explicit_api_key_file_returns_none() {
        let temp_dir = TestDir::new();
        let config_home = temp_dir.path().join("config");
        let default_key = config_home.join("flint/klipy-api-key");
        fs::create_dir_all(default_key.parent().unwrap()).unwrap();
        fs::write(default_key, "default-key").unwrap();
        let missing_file = temp_dir.path().join("missing-key");
        let value = json!({"api_key_file": missing_file.to_string_lossy().into_owned()});

        assert_eq!(resolve_api_key(&value, &config_home, temp_dir.path()), None);
    }

    #[test]
    fn reads_default_api_key_from_config_home() {
        let temp_dir = TestDir::new();
        let config_home = temp_dir.path().join("config");
        let key_file = config_home.join("flint/klipy-api-key");
        fs::create_dir_all(key_file.parent().unwrap()).unwrap();
        fs::write(key_file, " default-key\n").unwrap();

        assert_eq!(
            resolve_api_key(&json!({}), &config_home, temp_dir.path()),
            Some("default-key".into())
        );
    }

    #[test]
    fn reads_api_key_file_from_home_config_when_config_home_is_relative() {
        let temp_dir = TestDir::new();
        let home = temp_dir.path().join("home");
        let key_file = home.join(".config/flint/klipy-api-key");
        fs::create_dir_all(key_file.parent().unwrap()).unwrap();
        fs::write(key_file, "home-key").unwrap();

        assert_eq!(
            resolve_api_key(&json!({}), Path::new("relative-config"), &home),
            Some("home-key".into())
        );
    }

    #[test]
    fn expands_tilde_in_api_key_file_path() {
        let temp_dir = TestDir::new();
        let home = temp_dir.path().join("home");
        let key_file = home.join("secrets/klipy");
        fs::create_dir_all(key_file.parent().unwrap()).unwrap();
        fs::write(key_file, "tilde-key").unwrap();
        let value = json!({"api_key_file": "~/secrets/klipy"});

        assert_eq!(
            resolve_api_key(&value, temp_dir.path(), &home),
            Some("tilde-key".into())
        );
    }

    #[test]
    fn ignores_relative_api_key_file_path() {
        let temp_dir = TestDir::new();
        let config_home = temp_dir.path().join("config");
        let default_key = config_home.join("flint/klipy-api-key");
        fs::create_dir_all(default_key.parent().unwrap()).unwrap();
        fs::write(default_key, "default-key").unwrap();
        let value = json!({"api_key_file": "relative/klipy-key"});

        assert_eq!(resolve_api_key(&value, &config_home, temp_dir.path()), None);
    }

    #[test]
    fn query_keeps_previous_results_until_an_uncached_request_finishes() {
        let mut gifs = Gifs::default();
        gifs.settings.api_key = Some("key".into());
        {
            let mut state = gifs.state.lock().unwrap();
            state.current_key = Some("search:old".into());
            state.current_results.push(GifEntry {
                slug: "previous".into(),
                title: "Previous result".into(),
                files: FileVariants::default(),
                icon_path: None,
                preview_path: None,
            });
        }

        let items = gifs.query("new query", true);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Previous result");

        let state = gifs.state.lock().unwrap();
        assert_eq!(state.current_key.as_deref(), Some("search:new query"));
        assert!(state.request_pending);
        assert_eq!(state.current_results[0].slug, "previous");
    }

    #[test]
    fn gif_rows_list_copy_and_open_actions_and_keep_enter_effects() {
        let full: JsonValue = serde_json::from_str(FULL_FIXTURE).unwrap();
        let entries = parse_response(&full, Path::new("/missing/cache")).unwrap();
        let item = entries[0].item();
        assert_eq!(
            item.actions,
            [
                Action::new("copy-link", "Copy link"),
                Action::new("copy-gif", "Copy GIF").shortcut(Shortcut::ShiftEnter),
                Action::new("save", "Save to Downloads"),
                Action::new("open", "Open in browser"),
            ]
        );
        assert!(item.action.is_none() && item.alt_action.is_none());

        let mut gifs = Gifs::default();
        gifs.state.lock().unwrap().current_results = entries;
        assert_eq!(gifs.run_action(&item.key, "copy-link"), Effect::Hide);
        assert_eq!(gifs.run_action(&item.key, "unknown"), Effect::Stay);
        assert_eq!(gifs.run_action("gif:gone", "copy-link"), Effect::Stay);
        assert_eq!(gifs.activate("rate-limit"), Effect::Stay);

        let search = &gifs.query("gif cat", false)[0];
        assert_eq!(search.actions, [Action::new("search", "Search")]);
        assert_eq!(gifs.run_action(&search.key, "search"), Effect::Enter);
        assert_eq!(
            gifs.state.lock().unwrap().remembered_query.as_deref(),
            Some("cat")
        );
    }

    #[test]
    fn typed_text_enters_the_mode_searching_for_it() {
        let mut gifs = Gifs::default();
        assert_eq!(gifs.run_on_text("search", " cat ", None), Effect::Enter);
        assert_eq!(
            gifs.state.lock().unwrap().remembered_query.as_deref(),
            Some("cat")
        );
    }

    #[test]
    fn remembered_query_is_cleared_after_user_types_in_mode() {
        let mut gifs = Gifs::default();
        gifs.settings.api_key = Some("key".into());
        gifs.state.lock().unwrap().remembered_query = Some("cat".into());

        gifs.query("", true);
        assert_eq!(
            gifs.state.lock().unwrap().current_key.as_deref(),
            Some("search:cat")
        );

        gifs.query("dog", true);
        gifs.query("", true);
        assert_eq!(
            gifs.state.lock().unwrap().current_key.as_deref(),
            Some(TRENDING_KEY)
        );
    }

    #[test]
    fn validates_settings_defaults_and_filter_options() {
        let temp_dir = TestDir::new();
        let config_home = temp_dir.path().join("config");
        let home = temp_dir.path().join("home");
        let settings = Settings::from_value_with_paths(&json!({}), &config_home, &home);
        assert_eq!(settings.per_page, 24);
        assert_eq!(settings.content_filter, "medium");
        assert_eq!(settings.base_url, DEFAULT_BASE_URL);
        assert_eq!(settings.api_key, None);
        let settings = Settings::from_value_with_paths(
            &json!({
                "content_filter": "invalid",
                "per_page": 1,
                "locale": "eng"
            }),
            &config_home,
            &home,
        );
        assert_eq!(settings.content_filter, "medium");
        assert_eq!(settings.per_page, 8);
        assert_eq!(settings.locale, None);
    }
}
