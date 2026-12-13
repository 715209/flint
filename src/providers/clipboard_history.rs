//! Clipboard history provider: watches the Wayland clipboard and exposes a
//! searchable "Clipboard" mode.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iced::widget::{image as iced_image, svg};
use serde::{Deserialize, Serialize};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
};

use crate::config::Config;
use crate::search::Matcher;

use super::{Action, Context, Effect, Icon, Item, Layout, Mode, Notify, Provider, Shortcut};

const PASSWORD_MANAGER_HINT: &str = "x-kde-passwordManagerHint";
const MIME_PNG: &str = "image/png";
const PASTE: &str = "paste";
const PIN: &str = "pin";
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_SEARCH_BYTES: usize = 4096;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// Decoded thumbnail size in pixels (2x the 26px display slot).
const THUMB_PX: u32 = 52;
const SWATCH_PX: u32 = 26;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Text,
    Link,
    Color,
    Image,
}

impl EntryKind {
    fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Link => "Link",
            Self::Color => "Color",
            Self::Image => "Image",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageMeta {
    pub file: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub id: u64,
    pub kind: EntryKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageMeta>,
    pub timestamp: u64,
    /// Listed first and kept when the history is full.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
}

impl Entry {
    fn title(&self) -> String {
        match self.kind {
            EntryKind::Image => match &self.image {
                Some(meta) => format!("Image {} × {}", meta.width, meta.height),
                None => "Image".into(),
            },
            EntryKind::Text | EntryKind::Link | EntryKind::Color => {
                collapse_first_line(self.text.as_deref().unwrap_or(""))
            }
        }
    }
}

struct Store {
    dir: Option<PathBuf>,
    entries: Vec<Entry>,
    next_id: u64,
    /// Cached image thumbnails and color swatches, keyed by entry id.
    icons: HashMap<u64, iced_image::Handle>,
    /// Cached first `MAX_SEARCH_BYTES` (on a char boundary) of each text entry for fast filtering.
    search_prefixes: HashMap<u64, String>,
}

impl Store {
    fn load(dir: Option<PathBuf>) -> Self {
        let entries: Vec<Entry> = dir
            .as_deref()
            .and_then(|d| fs::read(d.join("history.json")).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let next_id = entries.iter().map(|e| e.id).max().unwrap_or(0) + 1;
        let mut icons = HashMap::new();
        let mut search_prefixes = HashMap::new();
        for entry in &entries {
            if let Some(text) = entry.text.as_deref() {
                search_prefixes.insert(entry.id, search_prefix(text));
                if entry.kind == EntryKind::Color
                    && let Some(handle) = color_swatch(text)
                {
                    icons.insert(entry.id, handle);
                }
            }
        }
        Self {
            dir,
            entries,
            next_id,
            icons,
            search_prefixes,
        }
    }

    fn record_text(&mut self, text: String, max_entries: usize, now: u64) -> bool {
        if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
            return false;
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.kind != EntryKind::Image && e.text.as_deref() == Some(text.as_str()))
        {
            let mut entry = self.entries.remove(pos);
            entry.timestamp = now;
            self.entries.insert(0, entry);
        } else {
            let kind = detect_text_kind(&text);
            let id = self.next_id;
            self.next_id += 1;
            self.search_prefixes.insert(id, search_prefix(&text));
            if kind == EntryKind::Color
                && let Some(handle) = color_swatch(&text)
            {
                self.icons.insert(id, handle);
            }
            self.entries.insert(
                0,
                Entry {
                    id,
                    kind,
                    text: Some(text),
                    image: None,
                    timestamp: now,
                    pinned: false,
                },
            );
        }
        let evicted_files = self.evict(max_entries);
        if self.save() {
            self.remove_files(&evicted_files);
        }
        true
    }

    fn record_image(
        &mut self,
        png: &[u8],
        width: u32,
        height: u32,
        thumb: iced_image::Handle,
        max_entries: usize,
        now: u64,
    ) -> bool {
        if png.is_empty() || png.len() > MAX_IMAGE_BYTES {
            return false;
        }
        if let Some(pos) = self.find_matching_image(png) {
            let mut entry = self.entries.remove(pos);
            entry.timestamp = now;
            self.icons.entry(entry.id).or_insert(thumb);
            self.entries.insert(0, entry);
        } else {
            let id = self.next_id;
            self.next_id += 1;
            let file = format!("{id}.png");
            if let Some(dir) = &self.dir
                && let Err(e) = write_private_file(dir, &dir.join(&file), png)
            {
                eprintln!("flint: cannot save clipboard image: {e}");
                return false;
            }
            self.icons.insert(id, thumb);
            self.entries.insert(
                0,
                Entry {
                    id,
                    kind: EntryKind::Image,
                    text: None,
                    image: Some(ImageMeta {
                        file,
                        width,
                        height,
                    }),
                    timestamp: now,
                    pinned: false,
                },
            );
        }
        let evicted_files = self.evict(max_entries);
        if self.save() {
            self.remove_files(&evicted_files);
        }
        true
    }

    fn find_matching_image(&self, png: &[u8]) -> Option<usize> {
        let dir = self.dir.as_deref()?;
        let target_len = png.len() as u64;
        self.entries.iter().position(|entry| {
            let Some(meta) = &entry.image else {
                return false;
            };
            let path = dir.join(&meta.file);
            fs::metadata(&path).is_ok_and(|m| m.len() == target_len)
                && fs::read(&path).is_ok_and(|bytes| bytes == png)
        })
    }

    fn evict(&mut self, max_entries: usize) -> Vec<String> {
        if self.entries.len() <= max_entries {
            return Vec::new();
        }
        // The oldest go first; pinned entries stay.
        let mut over = self.entries.len() - max_entries;
        let mut evicted = Vec::new();
        for at in (0..self.entries.len()).rev() {
            if over == 0 {
                break;
            }
            if !self.entries[at].pinned {
                evicted.push(self.entries.remove(at));
                over -= 1;
            }
        }
        let mut files = Vec::new();
        for entry in evicted {
            self.icons.remove(&entry.id);
            self.search_prefixes.remove(&entry.id);
            if let Some(meta) = entry.image {
                files.push(meta.file);
            }
        }
        files
    }

    /// Pins the entry, or unpins it when it was; `None` when there is no such entry.
    fn toggle_pin(&mut self, id: u64) -> Option<bool> {
        let entry = self.entries.iter_mut().find(|entry| entry.id == id)?;
        entry.pinned = !entry.pinned;
        Some(entry.pinned)
    }

    fn remove(&mut self, id: u64) -> Option<Vec<String>> {
        let pos = self.entries.iter().position(|entry| entry.id == id)?;
        let entry = self.entries.remove(pos);
        self.icons.remove(&entry.id);
        self.search_prefixes.remove(&entry.id);
        Some(entry.image.map(|meta| meta.file).into_iter().collect())
    }

    fn remove_files(&self, files: &[String]) {
        let Some(dir) = &self.dir else {
            return;
        };
        for file in files {
            let _ = fs::remove_file(dir.join(file));
        }
    }

    fn save(&self) -> bool {
        let Some(dir) = &self.dir else {
            return true;
        };
        let Ok(json) = serde_json::to_vec_pretty(&self.entries) else {
            return false;
        };
        if let Err(e) = write_private_file(dir, &dir.join("history.json"), &json) {
            eprintln!("flint: cannot save clipboard history: {e}");
            return false;
        }
        true
    }
}

pub struct ClipboardHistory {
    enabled: Arc<AtomicBool>,
    watcher_started: bool,
    notify: Notify,
    store: Arc<Mutex<Store>>,
    max_entries: Arc<AtomicUsize>,
    icon: svg::Handle,
}

impl ClipboardHistory {
    pub fn new(notify: Notify) -> Self {
        let cfg = Config::load().clipboard;
        let dir = data_dir();
        let store = Arc::new(Mutex::new(if cfg.enabled {
            Store::load(dir)
        } else {
            Store {
                dir: None,
                entries: Vec::new(),
                next_id: 1,
                icons: HashMap::new(),
                search_prefixes: HashMap::new(),
            }
        }));
        let mut provider = Self {
            enabled: Arc::new(AtomicBool::new(cfg.enabled)),
            watcher_started: false,
            notify,
            store,
            max_entries: Arc::new(AtomicUsize::new(cfg.max_entries)),
            icon: svg::Handle::from_memory(
                include_bytes!("../../assets/icons/clipboard.svg").as_slice(),
            ),
        };
        if cfg.enabled {
            provider.start_watcher();
        }
        provider
    }

    fn start_watcher(&mut self) {
        if self.watcher_started {
            return;
        }
        self.watcher_started = true;
        let store_bg = Arc::clone(&self.store);
        let enabled_bg = Arc::clone(&self.enabled);
        let max_bg = Arc::clone(&self.max_entries);
        let notify = self.notify.clone();
        std::thread::Builder::new()
            .name("flint-clipboard".into())
            .spawn(move || {
                {
                    let mut guard = store_bg.lock().expect("clipboard store lock poisoned");
                    if guard.dir.is_none() {
                        *guard = Store::load(data_dir());
                        if !guard.entries.is_empty() {
                            notify.changed();
                        }
                    }
                }
                load_existing_thumbnails(&store_bg, &notify);
                run_watcher(store_bg, enabled_bg, max_bg, notify);
            })
            .ok();
    }

    fn sync_config(&mut self, cfg: &crate::config::ClipboardConfig) {
        self.enabled.store(cfg.enabled, Ordering::Relaxed);
        self.max_entries.store(cfg.max_entries, Ordering::Relaxed);
        if cfg.enabled && !self.watcher_started {
            self.start_watcher();
        }
        let evicted = {
            let mut guard = self.store.lock().expect("clipboard store lock poisoned");
            if guard.entries.len() > cfg.max_entries {
                Some(guard.evict(cfg.max_entries))
            } else {
                None
            }
        };
        if let Some(evicted_files) = evicted {
            let store = Arc::clone(&self.store);
            std::thread::spawn(move || {
                let guard = store.lock().expect("clipboard store lock poisoned");
                if guard.save() {
                    guard.remove_files(&evicted_files);
                }
            });
        }
    }
}

impl Provider for ClipboardHistory {
    fn name(&self) -> &str {
        "clipboard"
    }

    fn learns(&self) -> bool {
        false
    }

    fn search(&mut self, query: &str, cx: &Context) -> Vec<Item> {
        self.sync_config(&cx.config.clipboard);
        if !cx.config.clipboard.enabled || query.trim().is_empty() {
            return Vec::new();
        }
        let title = "Clipboard history";
        let Some(matched) = Matcher::new(query).score(title) else {
            return Vec::new();
        };
        vec![Item {
            key: "open".into(),
            title: title.into(),
            highlight: matched.indices,
            detail: "Browse recent clipboard entries".into(),
            kind: "Command",
            actions: vec![Action::new("default", "Open")],
            enter: false,
            icon: Icon::Symbol(self.icon.clone()),
            preview: None,
            score: matched.score as f32,
        }]
    }

    fn mode(&self) -> Option<Mode<'_>> {
        self.enabled.load(Ordering::Relaxed).then_some(Mode {
            name: "clipboard",
            label: "Clipboard".into(),
            layout: Layout::List,
            placeholder: None,
        })
    }

    fn list(&mut self, query: &str, cx: &Context) -> Vec<Item> {
        self.sync_config(&cx.config.clipboard);
        if !cx.config.clipboard.enabled {
            return Vec::new();
        }
        let store = self.store.lock().expect("clipboard store lock poisoned");
        let now = unix_now();
        let query = query.trim();
        let mut matcher = (!query.is_empty()).then(|| Matcher::new(query));

        // Pinned entries first, each group newest first.
        let (pinned, rest): (Vec<&Entry>, Vec<&Entry>) =
            store.entries.iter().partition(|entry| entry.pinned);
        pinned
            .into_iter()
            .chain(rest)
            .filter_map(|entry| {
                let prefix = store.search_prefixes.get(&entry.id).map(String::as_str);
                let title = match entry.kind {
                    EntryKind::Image => entry.title(),
                    EntryKind::Text | EntryKind::Link | EntryKind::Color => {
                        collapse_first_line(prefix.unwrap_or(""))
                    }
                };
                let highlight = match &mut matcher {
                    None => Vec::new(),
                    Some(m) => {
                        if let Some(hit) = m.score(&title) {
                            hit.indices
                        } else if let Some(prefix) = prefix
                            && m.score(prefix).is_some()
                        {
                            Vec::new()
                        } else {
                            return None;
                        }
                    }
                };
                let icon = store
                    .icons
                    .get(&entry.id)
                    .cloned()
                    .map_or(Icon::None, Icon::Image);
                let detail = format!(
                    "{}{} · {}",
                    if entry.pinned { "Pinned · " } else { "" },
                    entry.kind.label(),
                    format_relative_time(now, entry.timestamp)
                );
                Some(Item {
                    key: entry.id.to_string(),
                    title,
                    highlight,
                    detail,
                    kind: "",
                    actions: vec![
                        Action::new("copy", "Copy"),
                        Action::new(PASTE, "Paste into Window"),
                        Action::new(PIN, if entry.pinned { "Unpin" } else { "Pin" }),
                        Action::new("delete", "Delete").shortcut(Shortcut::Delete),
                    ],
                    enter: false,
                    icon,
                    preview: None,
                    score: 0.0,
                })
            })
            .collect()
    }

    fn activate(&mut self, key: &str, action: &str, _cx: &Context) -> Effect {
        if key == "open" {
            return Effect::Enter("clipboard");
        }
        if action == "delete" {
            self.remove(key);
            return Effect::Stay;
        }
        let Ok(id) = key.parse::<u64>() else {
            return Effect::Hide;
        };
        if action == PIN {
            self.toggle_pin(id);
            return Effect::Stay;
        }
        let paste = action == PASTE;
        let (entry, dir) = {
            let store = self.store.lock().expect("clipboard store lock poisoned");
            (
                store.entries.iter().find(|e| e.id == id).cloned(),
                store.dir.clone(),
            )
        };
        let Some(entry) = entry else {
            return Effect::Hide;
        };
        match entry.kind {
            EntryKind::Image => {
                if let (Some(dir), Some(meta)) = (dir, entry.image) {
                    let path = dir.join(meta.file);
                    std::thread::spawn(move || match fs::read(&path) {
                        Ok(png) => {
                            crate::clipboard::copy(png, MIME_PNG, false);
                            if paste {
                                crate::typing::paste();
                            }
                        }
                        Err(e) => eprintln!("flint: cannot read clipboard image: {e}"),
                    });
                }
            }
            EntryKind::Text | EntryKind::Link | EntryKind::Color => {
                // Text is typed rather than pasted: terminals and editors disagree on the
                // paste key.
                match entry.text {
                    Some(text) if paste => crate::typing::type_text(text),
                    Some(text) => crate::clipboard::copy_text(text, false),
                    None => {}
                }
            }
        }
        Effect::Hide
    }
}

impl ClipboardHistory {
    fn toggle_pin(&mut self, id: u64) {
        let toggled = self
            .store
            .lock()
            .expect("clipboard store lock poisoned")
            .toggle_pin(id);
        if toggled.is_some() {
            let store = Arc::clone(&self.store);
            std::thread::spawn(move || {
                store.lock().expect("clipboard store lock poisoned").save();
            });
        }
    }

    fn remove(&mut self, key: &str) -> bool {
        let Ok(id) = key.parse::<u64>() else {
            return false;
        };
        let files = self
            .store
            .lock()
            .expect("clipboard store lock poisoned")
            .remove(id);
        let Some(files) = files else {
            return false;
        };
        let store = Arc::clone(&self.store);
        std::thread::spawn(move || {
            let store = store.lock().expect("clipboard store lock poisoned");
            if store.save() {
                store.remove_files(&files);
            }
        });
        true
    }
}

fn data_dir() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("flint/clipboard"))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn detect_text_kind(text: &str) -> EntryKind {
    let trimmed = text.trim();
    if is_url(trimmed) {
        EntryKind::Link
    } else if parse_hex_color(trimmed).is_some() {
        EntryKind::Color
    } else {
        EntryKind::Text
    }
}

fn is_url(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    for prefix in ["https://", "http://", "ftp://"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return !rest.is_empty();
        }
    }
    false
}

fn parse_hex_color(s: &str) -> Option<[u8; 4]> {
    let hex = s.strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    let nibble = |i: usize| u8::from_str_radix(&hex[i..i + 1], 16).ok().map(|n| n * 17);
    match hex.len() {
        3 => Some([nibble(0)?, nibble(1)?, nibble(2)?, 255]),
        6 => Some([byte(0)?, byte(2)?, byte(4)?, 255]),
        8 => Some([byte(0)?, byte(2)?, byte(4)?, byte(6)?]),
        _ => None,
    }
}

fn search_prefix(text: &str) -> String {
    if text.len() <= MAX_SEARCH_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_SEARCH_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn collapse_first_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_relative_time(now: u64, timestamp: u64) -> String {
    let age = now.saturating_sub(timestamp);
    if age < 60 {
        "just now".into()
    } else if age < 3600 {
        format!("{} min ago", age / 60)
    } else if age < 86_400 {
        format!("{} h ago", age / 3600)
    } else if age < 2 * 86_400 {
        "yesterday".into()
    } else {
        format!("{} days ago", age / 86_400)
    }
}

fn decode_png(bytes: &[u8]) -> Option<(u32, u32, iced_image::Handle)> {
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?;
    let width = img.width();
    let height = img.height();
    let thumb = img.thumbnail(THUMB_PX, THUMB_PX).to_rgba8();
    let handle = iced_image::Handle::from_rgba(thumb.width(), thumb.height(), thumb.into_raw());
    Some((width, height, handle))
}

fn color_swatch(text: &str) -> Option<iced_image::Handle> {
    let [r, g, b, a] = parse_hex_color(text.trim())?;
    let size = SWATCH_PX as usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let border = x == 0 || y == 0 || x + 1 == size || y + 1 == size;
            let corner = (x == 0 || x + 1 == size) && (y == 0 || y + 1 == size);
            if corner {
                continue;
            }
            let idx = (y * size + x) * 4;
            if border {
                rgba[idx] = r.saturating_sub(30);
                rgba[idx + 1] = g.saturating_sub(30);
                rgba[idx + 2] = b.saturating_sub(30);
                rgba[idx + 3] = a.max(160);
            } else {
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = a;
            }
        }
    }
    Some(iced_image::Handle::from_rgba(SWATCH_PX, SWATCH_PX, rgba))
}

fn load_existing_thumbnails(store: &Arc<Mutex<Store>>, notify: &Notify) {
    let pending: Vec<(u64, PathBuf)> = {
        let guard = store.lock().expect("clipboard store lock poisoned");
        let Some(dir) = &guard.dir else {
            return;
        };
        guard
            .entries
            .iter()
            .filter_map(|e| {
                let meta = e.image.as_ref()?;
                Some((e.id, dir.join(&meta.file)))
            })
            .collect()
    };
    let mut loaded = false;
    for (id, path) in pending {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Some((_, _, handle)) = decode_png(&bytes) else {
            continue;
        };
        let mut guard = store.lock().expect("clipboard store lock poisoned");
        if guard.entries.iter().any(|e| e.id == id) {
            guard.icons.insert(id, handle);
            loaded = true;
        }
    }
    if loaded {
        notify.changed();
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn write_private_file(dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    ensure_private_dir(dir)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionAction {
    Skip,
    ReadImage(&'static str),
    ReadText(&'static str),
}

fn choose_mime(mimes: &[String]) -> SelectionAction {
    if mimes.iter().any(|m| m == PASSWORD_MANAGER_HINT) {
        return SelectionAction::Skip;
    }
    if mimes.iter().any(|m| m == MIME_PNG) {
        return SelectionAction::ReadImage(MIME_PNG);
    }
    for candidate in TEXT_MIMES {
        if mimes.iter().any(|m| m == candidate) {
            return SelectionAction::ReadText(candidate);
        }
    }
    SelectionAction::Skip
}

// ---------------------------------------------------------------------------
// Wayland data-control watcher (ext-data-control-v1 with wlr fallback)
// ---------------------------------------------------------------------------

enum ActiveOffer {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

impl ActiveOffer {
    fn destroy(self) {
        match self {
            Self::Ext(o) => o.destroy(),
            Self::Wlr(o) => o.destroy(),
        }
    }
}

struct WatcherState {
    conn: Connection,
    store: Arc<Mutex<Store>>,
    enabled: Arc<AtomicBool>,
    max_entries: Arc<AtomicUsize>,
    notify: Notify,

    seat: Option<wl_seat::WlSeat>,
    ext_manager: Option<ExtDataControlManagerV1>,
    wlr_manager: Option<ZwlrDataControlManagerV1>,

    pending_mimes: HashMap<ObjectId, Vec<String>>,
    selection_offer: Option<ActiveOffer>,
    primary_offer: Option<ActiveOffer>,
    finished: bool,
}

impl WatcherState {
    fn handle_selection(&mut self, offer: Option<ActiveOffer>) {
        if let Some(prev) = self.selection_offer.take() {
            prev.destroy();
        }
        let Some(offer) = offer else {
            return;
        };
        let id = match &offer {
            ActiveOffer::Ext(o) => o.id(),
            ActiveOffer::Wlr(o) => o.id(),
        };
        let mimes = self.pending_mimes.remove(&id).unwrap_or_default();
        if !self.enabled.load(Ordering::Relaxed) {
            self.selection_offer = Some(offer);
            return;
        }
        let action = choose_mime(&mimes);
        match action {
            SelectionAction::Skip => {}
            SelectionAction::ReadImage(mime) => {
                if let Some(bytes) = self.receive(&offer, mime, MAX_IMAGE_BYTES)
                    && let Some((w, h, thumb)) = decode_png(&bytes)
                {
                    let max = self.max_entries.load(Ordering::Relaxed);
                    let changed = self
                        .store
                        .lock()
                        .expect("clipboard store lock poisoned")
                        .record_image(&bytes, w, h, thumb, max, unix_now());
                    if changed {
                        self.notify.changed();
                    }
                }
            }
            SelectionAction::ReadText(mime) => {
                if let Some(bytes) = self.receive(&offer, mime, MAX_TEXT_BYTES)
                    && let Ok(text) = String::from_utf8(bytes)
                {
                    let max = self.max_entries.load(Ordering::Relaxed);
                    let changed = self
                        .store
                        .lock()
                        .expect("clipboard store lock poisoned")
                        .record_text(text, max, unix_now());
                    if changed {
                        self.notify.changed();
                    }
                }
            }
        }
        self.selection_offer = Some(offer);
    }

    fn handle_primary_selection(&mut self, offer: Option<ActiveOffer>) {
        if let Some(prev) = self.primary_offer.take() {
            prev.destroy();
        }
        if let Some(offer) = offer {
            let id = match &offer {
                ActiveOffer::Ext(o) => o.id(),
                ActiveOffer::Wlr(o) => o.id(),
            };
            self.pending_mimes.remove(&id);
            self.primary_offer = Some(offer);
        }
    }

    fn receive(&self, offer: &ActiveOffer, mime: &str, max_bytes: usize) -> Option<Vec<u8>> {
        let (read_fd, write_fd) = create_pipe().ok()?;
        match offer {
            ActiveOffer::Ext(o) => o.receive(mime.to_owned(), write_fd.as_fd()),
            ActiveOffer::Wlr(o) => o.receive(mime.to_owned(), write_fd.as_fd()),
        }
        drop(write_fd);
        let _ = self.conn.flush();
        read_with_timeout(read_fd, max_bytes, READ_TIMEOUT)
    }
}

fn run_watcher(
    store: Arc<Mutex<Store>>,
    enabled: Arc<AtomicBool>,
    max_entries: Arc<AtomicUsize>,
    notify: Notify,
) {
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("flint: clipboard watcher cannot connect to Wayland: {e}");
            return;
        }
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = WatcherState {
        conn: conn.clone(),
        store,
        enabled,
        max_entries,
        notify,
        seat: None,
        ext_manager: None,
        wlr_manager: None,
        pending_mimes: HashMap::new(),
        selection_offer: None,
        primary_offer: None,
        finished: false,
    };

    if let Err(e) = queue.roundtrip(&mut state) {
        eprintln!("flint: clipboard watcher roundtrip failed: {e}");
        return;
    }

    let Some(seat) = state.seat.clone() else {
        eprintln!("flint: clipboard watcher found no wl_seat");
        return;
    };

    let _device_guard: Box<dyn std::any::Any> = if let Some(mgr) = state.ext_manager.clone() {
        Box::new(mgr.get_data_device(&seat, &qh, ()))
    } else if let Some(mgr) = state.wlr_manager.clone() {
        Box::new(mgr.get_data_device(&seat, &qh, ()))
    } else {
        eprintln!("flint: compositor supports neither ext-data-control nor wlr-data-control");
        return;
    };

    while !state.finished {
        if let Err(e) = queue.blocking_dispatch(&mut state) {
            eprintln!("flint: clipboard watcher disconnected: {e}");
            break;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WatcherState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()));
                }
                "ext_data_control_manager_v1" if state.ext_manager.is_none() => {
                    state.ext_manager = Some(registry.bind(name, 1, qh, ()));
                }
                "zwlr_data_control_manager_v1" if state.wlr_manager.is_none() => {
                    state.wlr_manager = Some(registry.bind(name, version.min(2), qh, ()));
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(WatcherState: ignore wl_seat::WlSeat);
delegate_noop!(WatcherState: ignore ExtDataControlManagerV1);
delegate_noop!(WatcherState: ignore ZwlrDataControlManagerV1);

impl Dispatch<ExtDataControlDeviceV1, ()> for WatcherState {
    fn event(
        state: &mut Self,
        device: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.pending_mimes.insert(id.id(), Vec::new());
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                state.handle_selection(id.map(ActiveOffer::Ext));
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                state.handle_primary_selection(id.map(ActiveOffer::Ext));
            }
            ext_data_control_device_v1::Event::Finished => {
                device.destroy();
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WatcherState, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for WatcherState {
    fn event(
        state: &mut Self,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some(mimes) = state.pending_mimes.get_mut(&offer.id())
        {
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for WatcherState {
    fn event(
        state: &mut Self,
        device: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.pending_mimes.insert(id.id(), Vec::new());
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.handle_selection(id.map(ActiveOffer::Wlr));
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                state.handle_primary_selection(id.map(ActiveOffer::Wlr));
            }
            zwlr_data_control_device_v1::Event::Finished => {
                device.destroy();
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WatcherState, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for WatcherState {
    fn event(
        state: &mut Self,
        offer: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some(mimes) = state.pending_mimes.get_mut(&offer.id())
        {
            mimes.push(mime_type);
        }
    }
}

fn create_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    let flags = unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((read_fd, write_fd))
}

fn read_with_timeout(fd: OwnedFd, max_bytes: usize, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let raw_fd = fd.as_raw_fd();
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];

    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            return None;
        }

        loop {
            let n = unsafe { libc::read(raw_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 {
                return Some(data);
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => return None,
                }
            }
            let n = n as usize;
            if data.len().saturating_add(n) > max_bytes {
                return None;
            }
            data.extend_from_slice(&buf[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("flint-clip-{label}-{}-{n}", std::process::id()))
    }

    fn sample_png(r: u8, g: u8, b: u8) -> Vec<u8> {
        use image::ImageEncoder;
        use image::codecs::png::PngEncoder;
        let rgba = [r, g, b, 255, r, g, b, 255];
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(&rgba, 2, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn kind_detection() {
        assert_eq!(
            detect_text_kind("https://github.com/715209/flint"),
            EntryKind::Link
        );
        assert_eq!(detect_text_kind("http://example.com"), EntryKind::Link);
        assert_eq!(
            detect_text_kind("ftp://files.example.com/a"),
            EntryKind::Link
        );
        assert_eq!(
            detect_text_kind("https://example.com extra words"),
            EntryKind::Text
        );
        assert_eq!(detect_text_kind("https://"), EntryKind::Text);

        assert_eq!(detect_text_kind("#7fc8ff"), EntryKind::Color);
        assert_eq!(detect_text_kind("#abc"), EntryKind::Color);
        assert_eq!(detect_text_kind("#7fc8ff80"), EntryKind::Color);
        assert_eq!(detect_text_kind("  #FFF  "), EntryKind::Color);
        assert_eq!(detect_text_kind("#12345"), EntryKind::Text);
        assert_eq!(detect_text_kind("#gggggg"), EntryKind::Text);

        assert_eq!(
            detect_text_kind("nix run github:715209/flint"),
            EntryKind::Text
        );
    }

    #[test]
    fn relative_time_formatting() {
        let now = 1_800_000_000;
        assert_eq!(format_relative_time(now, now), "just now");
        assert_eq!(format_relative_time(now, now - 59), "just now");
        assert_eq!(format_relative_time(now, now - 60), "1 min ago");
        assert_eq!(format_relative_time(now, now - 14 * 60), "14 min ago");
        assert_eq!(format_relative_time(now, now - 3600), "1 h ago");
        assert_eq!(format_relative_time(now, now - 5 * 3600), "5 h ago");
        assert_eq!(format_relative_time(now, now - 86_400), "yesterday");
        assert_eq!(format_relative_time(now, now - 86_400 - 3600), "yesterday");
        assert_eq!(format_relative_time(now, now - 2 * 86_400), "2 days ago");
        assert_eq!(format_relative_time(now, now - 7 * 86_400), "7 days ago");
    }

    #[test]
    fn password_hint_skips_selection() {
        let secret_text = vec![
            "text/plain;charset=utf-8".into(),
            "x-kde-passwordManagerHint".into(),
        ];
        assert_eq!(choose_mime(&secret_text), SelectionAction::Skip);

        let secret_img = vec!["image/png".into(), "x-kde-passwordManagerHint".into()];
        assert_eq!(choose_mime(&secret_img), SelectionAction::Skip);

        let img_and_text = vec!["text/plain".into(), "image/png".into()];
        assert_eq!(
            choose_mime(&img_and_text),
            SelectionAction::ReadImage("image/png")
        );

        let utf8 = vec!["text/plain".into(), "text/plain;charset=utf-8".into()];
        assert_eq!(
            choose_mime(&utf8),
            SelectionAction::ReadText("text/plain;charset=utf-8")
        );

        let utf8_str = vec!["UTF8_STRING".into()];
        assert_eq!(
            choose_mime(&utf8_str),
            SelectionAction::ReadText("UTF8_STRING")
        );

        let plain = vec!["text/plain".into()];
        assert_eq!(choose_mime(&plain), SelectionAction::ReadText("text/plain"));

        let unsupported = vec!["application/octet-stream".into()];
        assert_eq!(choose_mime(&unsupported), SelectionAction::Skip);
    }

    #[test]
    fn dedupe_moves_existing_entry_to_top() {
        let dir = temp_dir("dedupe");
        let mut store = Store::load(Some(dir.clone()));

        assert!(!store.record_text("   \n\t  ".into(), 10, 100));
        assert!(store.record_text("first".into(), 10, 100));
        assert!(store.record_text("second".into(), 10, 200));
        assert!(store.record_text("first".into(), 10, 300));

        assert_eq!(store.entries.len(), 2);
        assert_eq!(store.entries[0].text.as_deref(), Some("first"));
        assert_eq!(store.entries[0].timestamp, 300);
        assert_eq!(store.entries[1].text.as_deref(), Some("second"));

        let png = sample_png(10, 20, 30);
        let (w, h, thumb) = decode_png(&png).unwrap();
        assert!(store.record_image(&png, w, h, thumb.clone(), 10, 400));
        let img_id = store.entries[0].id;
        assert!(store.record_text("third".into(), 10, 500));
        assert!(store.record_image(&png, w, h, thumb, 10, 600));

        assert_eq!(store.entries.len(), 4);
        assert_eq!(store.entries[0].id, img_id);
        assert_eq!(store.entries[0].timestamp, 600);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pinned_entries_outlive_a_full_history() {
        let dir = temp_dir("pinned");
        let mut store = Store::load(Some(dir.clone()));
        assert!(store.record_text("keep".into(), 2, 100));
        let keep = store.entries[0].id;
        assert_eq!(store.toggle_pin(keep), Some(true));
        assert_eq!(store.toggle_pin(keep + 100), None);

        for (at, text) in ["one", "two", "three"].into_iter().enumerate() {
            assert!(store.record_text(text.into(), 2, 200 + at as u64));
        }
        let texts = |store: &Store| -> Vec<String> {
            store
                .entries
                .iter()
                .filter_map(|e| e.text.clone())
                .collect()
        };
        assert_eq!(texts(&store), ["three", "keep"]);

        // The pin survives a reload, and copying the text again keeps it.
        let mut store = Store::load(Some(dir.clone()));
        assert!(store.entries.iter().any(|e| e.id == keep && e.pinned));
        assert!(store.record_text("keep".into(), 2, 300));
        assert!(store.entries[0].pinned);

        assert_eq!(store.toggle_pin(keep), Some(false));
        assert!(store.record_text("four".into(), 2, 400));
        assert!(store.record_text("five".into(), 2, 500));
        assert_eq!(texts(&store), ["five", "four"]);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eviction_deletes_evicted_image_files() {
        let dir = temp_dir("evict");
        let mut store = Store::load(Some(dir.clone()));

        let png = sample_png(255, 0, 0);
        let (w, h, thumb) = decode_png(&png).unwrap();
        assert!(store.record_image(&png, w, h, thumb, 2, 100));
        let img_file = dir.join(&store.entries[0].image.as_ref().unwrap().file);
        assert!(img_file.exists());

        assert!(store.record_text("one".into(), 2, 200));
        assert!(img_file.exists());

        assert!(store.record_text("two".into(), 2, 300));
        assert_eq!(store.entries.len(), 2);
        assert!(!img_file.exists());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remove_drops_entries_caches_and_persists() {
        let dir = temp_dir("remove");
        let mut store = Store::load(Some(dir.clone()));
        assert!(store.record_text("remove this text".into(), 10, 100));
        let text_id = store.entries[0].id;
        let png = sample_png(64, 128, 192);
        let (w, h, thumb) = decode_png(&png).unwrap();
        assert!(store.record_image(&png, w, h, thumb, 10, 200));
        let image_entry = store.entries[0].clone();
        let image_id = image_entry.id;
        let image_file = dir.join(&image_entry.image.as_ref().unwrap().file);
        assert!(image_file.exists());
        assert!(store.icons.contains_key(&image_id));
        assert!(store.search_prefixes.contains_key(&text_id));

        assert!(store.remove(text_id).unwrap().is_empty());
        assert!(!store.search_prefixes.contains_key(&text_id));

        let files = store.remove(image_id).unwrap();
        assert_eq!(files, [image_entry.image.unwrap().file]);
        assert!(!store.icons.contains_key(&image_id));
        assert!(image_file.exists());
        assert!(store.save());
        store.remove_files(&files);
        assert!(!image_file.exists());

        let reloaded = Store::load(Some(dir.clone()));
        assert!(!reloaded.entries.iter().any(|entry| entry.id == text_id));
        assert!(!reloaded.entries.iter().any(|entry| entry.id == image_id));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remove_unknown_entry_returns_none() {
        let mut store = Store::load(None);
        assert!(store.remove(3).is_none());
    }

    #[test]
    fn persistence_round_trip_and_permissions() {
        let dir = temp_dir("persist");
        let mut store = Store::load(Some(dir.clone()));

        store.record_text("https://example.com".into(), 10, 100);
        store.record_text("#7fc8ff".into(), 10, 200);
        let png = sample_png(0, 128, 255);
        let (w, h, thumb) = decode_png(&png).unwrap();
        store.record_image(&png, w, h, thumb, 10, 300);

        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let json_mode = fs::metadata(dir.join("history.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(json_mode, 0o600);

        let img_name = store.entries[0].image.as_ref().unwrap().file.clone();
        let img_mode = fs::metadata(dir.join(&img_name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(img_mode, 0o600);

        let reloaded = Store::load(Some(dir.clone()));
        assert_eq!(reloaded.entries, store.entries);
        assert_eq!(reloaded.entries[0].kind, EntryKind::Image);
        assert_eq!(reloaded.entries[1].kind, EntryKind::Color);
        assert_eq!(reloaded.entries[2].kind, EntryKind::Link);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn list_filters_and_formats_entries() {
        let dir = temp_dir("list");
        let mut store = Store::load(Some(dir.clone()));
        let now = unix_now();
        store.record_text("first line\nsecond line".into(), 10, now);
        store.record_text("#7fc8ff".into(), 10, now);
        let png = sample_png(1, 2, 3);
        let (w, h, thumb) = decode_png(&png).unwrap();
        store.record_image(&png, w, h, thumb, 10, now);

        let mut provider = ClipboardHistory {
            enabled: Arc::new(AtomicBool::new(true)),
            watcher_started: true,
            notify: Notify::new(),
            store: Arc::new(Mutex::new(store)),
            max_entries: Arc::new(AtomicUsize::new(10)),
            icon: svg::Handle::from_memory(
                include_bytes!("../../assets/icons/clipboard.svg").as_slice(),
            ),
        };
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };

        let all = provider.list("", &cx);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].title, "Image 2 × 1");
        assert!(all[0].detail.starts_with("Image · "));
        assert!(matches!(all[0].icon, Icon::Image(_)));
        assert_eq!(all[1].title, "#7fc8ff");
        assert!(all[1].detail.starts_with("Color · "));
        assert_eq!(all[2].title, "first line");
        assert!(all[2].detail.starts_with("Text · "));

        let images = provider.list("image", &cx);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].title, "Image 2 × 1");

        let multiline = provider.list("second", &cx);
        assert_eq!(multiline.len(), 1);
        assert_eq!(multiline[0].title, "first line");

        let main_search = provider.search("clip", &cx);
        assert_eq!(main_search.len(), 1);
        assert_eq!(main_search[0].title, "Clipboard history");
        assert_eq!(main_search[0].kind, "Command");
        assert_eq!(main_search[0].actions[0].label, "Open");

        // Lowering max_entries prunes existing entries immediately and persists off-thread.
        let mut smaller_config = Config::default();
        smaller_config.clipboard.max_entries = 1;
        let smaller_cx = Context {
            config: &smaller_config,
            compositor: None,
        };
        let pruned = provider.list("", &smaller_cx);
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].title, "Image 2 × 1");
        let deadline = Instant::now() + Duration::from_secs(1);
        while Store::load(Some(dir.clone())).entries.len() != 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(Store::load(Some(dir.clone())).entries.len(), 1);

        // Disabling hides the mode and search row.
        smaller_config.clipboard.enabled = false;
        let disabled_cx = Context {
            config: &smaller_config,
            compositor: None,
        };
        assert!(provider.search("clip", &disabled_cx).is_empty());
        assert!(provider.mode().is_none());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn large_entry_search_is_capped_to_prefix() {
        let dir = temp_dir("large");
        let mut store = Store::load(Some(dir.clone()));
        let now = unix_now();

        // Multi-byte UTF-8 chars straddling the 4 KiB boundary, plus a tail token past 4 KiB.
        let mut big = String::from("header line\nnear_needle ");
        big.push_str(&"é".repeat(2500)); // 5000 bytes, well past MAX_SEARCH_BYTES
        big.push_str("\nfar_tail_needle");
        assert!(store.record_text(big.clone(), 10, now));

        let prefix = &store.search_prefixes[&store.entries[0].id];
        assert!(prefix.len() <= MAX_SEARCH_BYTES);
        assert_eq!(store.entries[0].text.as_deref(), Some(big.as_str()));

        let mut provider = ClipboardHistory {
            enabled: Arc::new(AtomicBool::new(true)),
            watcher_started: true,
            notify: Notify::new(),
            store: Arc::new(Mutex::new(store)),
            max_entries: Arc::new(AtomicUsize::new(10)),
            icon: svg::Handle::from_memory(
                include_bytes!("../../assets/icons/clipboard.svg").as_slice(),
            ),
        };
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };

        assert_eq!(provider.list("near_needle", &cx).len(), 1);
        assert!(provider.list("far_tail_needle", &cx).is_empty());

        fs::remove_dir_all(dir).unwrap();
    }
}
