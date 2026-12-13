//! Installed applications: desktop entry index, icons and launching.

use crate::config::Config;
use iced::widget::image;
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

/// Icons are rasterized once at index time to this many pixels per side.
pub const ICON_PX: u32 = 56;

/// Icon themes tried after the configured and GTK ones. Every lookup also falls back to
/// `hicolor` and the pixmaps directories.
const FALLBACK_THEMES: &[&str] = &["Adwaita", "breeze", "Papirus", "hicolor"];

/// Terminals tried when neither the config nor `$TERMINAL` names one, with the arguments
/// that make them run a command.
const TERMINALS: &[(&str, &[&str])] = &[
    ("foot", &[]),
    ("alacritty", &["-e"]),
    ("kitty", &[]),
    ("ghostty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("konsole", &["-e"]),
    ("gnome-terminal", &["--"]),
    ("kgx", &["--"]),
    ("ptyxis", &["--"]),
    ("xfce4-terminal", &["-x"]),
    ("footclient", &[]),
    ("xterm", &["-e"]),
];

/// Where a command line takes the file to open, and whether as a `file://` URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSlot {
    /// Index in the arguments the file is inserted at.
    at: usize,
    url: bool,
    /// Byte offset in that argument for a code inside one, as in `--file=%f`.
    within: Option<usize>,
}

/// One `[Desktop Action …]` of an app, e.g. "New Private Window".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopAction {
    /// `action:` and its name in the `Actions` key; the same across restarts.
    pub id: &'static str,
    pub name: &'static str,
    exec: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct App {
    /// Desktop file id without the `.desktop` suffix, e.g. `org.mozilla.firefox`.
    pub id: String,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub keywords: Vec<String>,
    pub wm_class: Option<String>,
    /// Working directory from the entry's `Path` key.
    pub path: Option<PathBuf>,
    /// Decoded RGBA icon, `ICON_PX` square, ready to draw without I/O.
    pub icon: Option<image::Handle>,
    /// Command line with desktop-entry field codes already removed.
    pub exec: Vec<String>,
    /// Where `exec` had its `%f %F %u %U`, if anywhere.
    pub file_slot: Option<FileSlot>,
    /// What the entry's `MimeType` key says it opens.
    pub mime_types: Vec<String>,
    pub actions: Vec<DesktopAction>,
    pub terminal: bool,
}

impl App {
    /// Whether the app says it takes files, by a field code or a `MimeType` key.
    pub fn opens_files(&self) -> bool {
        self.file_slot.is_some() || !self.mime_types.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct AppIndex {
    pub apps: Vec<App>,
    pub mime: MimeTypes,
}

/// The index as of the last scan, for providers that aim their rows at apps.
static CURRENT: RwLock<Option<Arc<AppIndex>>> = RwLock::new(None);

pub fn current() -> Arc<AppIndex> {
    CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap_or_default()
}

pub fn set_current(index: Arc<AppIndex>) {
    *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = Some(index);
}

impl AppIndex {
    /// Scans every XDG applications directory. Blocking; run off the UI thread.
    pub fn scan(config: &Config) -> Self {
        let entries = scan_dirs(&application_dirs(), &Env::current());
        let themes = icon_themes(config);
        let icons = parallel_map(&entries, |entry| {
            let path = resolve_icon(entry.icon.as_deref()?, &themes)?;
            load_icon(&path)
        });
        let apps = entries
            .into_iter()
            .zip(icons)
            .map(|(entry, icon)| App { icon, ..entry.app })
            .collect();
        Self {
            apps,
            mime: MimeTypes::load(&data_dirs()),
        }
    }

    /// Apps to open `path` with, as indices into [`Self::apps`]: the ones that name its
    /// type first, closest type first, then every other app that takes files.
    pub fn openers(&self, path: &str, dir: bool) -> Vec<usize> {
        let types = self.mime.of(path, dir);
        let rank = |app: &App| {
            types
                .iter()
                .position(|mime| app.mime_types.iter().any(|m| m == mime))
                .unwrap_or(types.len())
        };
        let mut apps: Vec<(usize, usize)> = self
            .apps
            .iter()
            .enumerate()
            .filter(|(_, app)| app.opens_files())
            .map(|(i, app)| (rank(app), i))
            .collect();
        // Stable: apps are already in name order.
        apps.sort_by_key(|(rank, _)| *rank);
        apps.into_iter().map(|(_, i)| i).collect()
    }

    /// Finds the app that owns a window `app_id` (desktop id, then `StartupWMClass`,
    /// case-insensitive).
    pub fn by_app_id(&self, app_id: &str) -> Option<&App> {
        let app_id = app_id.to_lowercase();
        let is = |s: &str| s.to_lowercase() == app_id;
        self.apps.iter().find(|a| is(&a.id)).or_else(|| {
            self.apps
                .iter()
                .find(|a| a.wm_class.as_deref().is_some_and(is))
        })
    }
}

/// Starts the app detached from flint, so it outlives the daemon.
pub fn launch(app: &App, config: &Config) -> io::Result<()> {
    run(app, &app.exec, config)
}

/// Starts one of the app's [`DesktopAction`]s.
pub fn launch_action(app: &App, action: &str, config: &Config) -> io::Result<()> {
    match app.actions.iter().find(|a| a.id == action) {
        Some(action) => run(app, &action.exec, config),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no action {action}", app.id),
        )),
    }
}

/// Starts the app on a file. One without a place for files gets the path as its last
/// argument.
pub fn launch_with_file(app: &App, file: &str, config: &Config) -> io::Result<()> {
    run(app, &with_file(&app.exec, app.file_slot, file), config)
}

fn with_file(exec: &[String], slot: Option<FileSlot>, file: &str) -> Vec<String> {
    let mut exec = exec.to_vec();
    let Some(slot) = slot else {
        if !exec.is_empty() {
            exec.push(file.to_owned());
        }
        return exec;
    };
    let file = if slot.url {
        file_uri(file)
    } else {
        file.to_owned()
    };
    match slot.within {
        Some(offset) => exec[slot.at].insert_str(offset, &file),
        None => exec.insert(slot.at, file),
    }
    exec
}

fn run(app: &App, exec: &[String], config: &Config) -> io::Result<()> {
    if exec.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no command to run", app.id),
        ));
    }
    let mut argv = Vec::new();
    if app.terminal {
        let env_terminal = std::env::var("TERMINAL").ok();
        argv = terminal_command(config.terminal.as_deref(), env_terminal.as_deref(), |bin| {
            find_executable(bin).is_some()
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no terminal emulator found; set `terminal` in the config",
            )
        })?;
    }
    argv.extend(exec.iter().cloned());
    spawn_detached(&argv, app.path.as_deref())
}

/// The command prefix that runs a program in a terminal: the configured one, else
/// `$TERMINAL`, else the first common terminal that is installed.
fn terminal_command(
    configured: Option<&str>,
    env_terminal: Option<&str>,
    installed: impl Fn(&str) -> bool,
) -> Option<Vec<String>> {
    for spec in [configured, env_terminal].into_iter().flatten() {
        let mut words: Vec<String> = spec.split_whitespace().map(str::to_owned).collect();
        match words.len() {
            0 => continue,
            // A bare program name: add the flag that makes it run a command.
            1 => {
                let bin = words[0].rsplit('/').next().unwrap_or_default();
                let args = TERMINALS
                    .iter()
                    .find(|(name, _)| *name == bin)
                    .map_or(&["-e"][..], |(_, args)| args);
                words.extend(args.iter().map(|a| a.to_string()));
            }
            _ => {}
        }
        return Some(words);
    }
    TERMINALS
        .iter()
        .find(|(name, _)| installed(name))
        .map(|(name, args)| {
            std::iter::once(name)
                .chain(args.iter())
                .map(|s| s.to_string())
                .collect()
        })
}

/// Spawns `argv` in its own session with null stdio, reparented to init so it is neither
/// killed with flint nor left behind as a zombie.
pub(crate) fn spawn_detached(argv: &[String], dir: Option<&Path>) -> io::Result<()> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let dir = dir.map(Path::to_owned).filter(|d| d.is_dir());
    if let Some(dir) = dir.or_else(|| dirs::home_dir().filter(|h| h.is_dir())) {
        command.current_dir(dir);
    }
    // SAFETY: the closure only calls async-signal-safe functions (setsid, fork, _exit).
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            // Fork once more: the intermediate process exits at once and is reaped
            // below, the grandchild execs the app. An exec failure is still reported
            // to `spawn` through std's close-on-exec pipe.
            match libc::fork() {
                -1 => Err(io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    command.spawn()?.wait()?;
    Ok(())
}

/// What decides whether and how an entry is shown.
struct Env {
    /// Preferred locales, best first, e.g. `["de_DE", "de"]`.
    locales: Vec<String>,
    /// `$XDG_CURRENT_DESKTOP` components.
    desktops: Vec<String>,
}

impl Env {
    fn current() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let mut locales = Vec::new();
        let language = var("LANGUAGE").unwrap_or_default();
        let lang = var("LC_ALL")
            .or_else(|| var("LC_MESSAGES"))
            .or_else(|| var("LANG"))
            .unwrap_or_default();
        for locale in language.split(':').chain([lang.as_str()]) {
            // `de_DE.UTF-8@euro` is looked up as `de_DE@euro`.
            let (locale, modifier) = match locale.split_once('@') {
                Some((l, m)) => (l, Some(m)),
                None => (locale, None),
            };
            let locale = locale.split('.').next().unwrap_or_default();
            if locale.is_empty() || locale == "C" || locale == "POSIX" {
                continue;
            }
            let locale = match modifier {
                Some(m) => format!("{locale}@{m}"),
                None => locale.to_owned(),
            };
            if !locales.contains(&locale) {
                locales.push(locale);
            }
        }
        let desktops = var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|d| !d.is_empty())
            .map(str::to_owned)
            .collect();
        Self { locales, desktops }
    }
}

/// An indexed entry whose icon has not been loaded yet.
struct Entry {
    app: App,
    /// The `Icon` key: an icon name or an absolute path.
    icon: Option<String>,
}

/// `applications` directories in XDG precedence order, most important first.
fn application_dirs() -> Vec<PathBuf> {
    let dirs = data_dirs().into_iter();
    dirs.map(|d| d.join("applications")).collect()
}

/// XDG data directories, most important first.
fn data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = dirs::data_dir() {
        dirs.push(home);
    }
    let system = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(
        system
            .split(':')
            .filter(|d| !d.is_empty())
            .map(PathBuf::from),
    );
    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// Reads the entries of `dirs`. The first directory that has a desktop id wins, even
/// when its entry is hidden, so users can mask system entries.
fn scan_dirs(dirs: &[PathBuf], env: &Env) -> Vec<Entry> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for dir in dirs {
        let mut files = Vec::new();
        collect_desktop_files(dir, dir, 0, &mut files);
        // Within one directory tree, the shallower file wins a clash of ids.
        files.sort();
        for (id, path) in files {
            if seen.contains(&id) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            seen.insert(id.clone());
            entries.extend(parse_entry(&id, &path, &text, env));
        }
    }
    entries.sort_by_cached_key(|e| (e.app.name.to_lowercase(), e.app.id.clone()));
    entries
}

/// Collects `(desktop id, path)` below `dir`; `foo/bar.desktop` has the id `foo-bar`.
fn collect_desktop_files(root: &Path, dir: &Path, depth: u32, out: &mut Vec<(String, PathBuf)>) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        // `metadata` follows symlinks: on NixOS everything here is a symlink.
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            if depth < 4 {
                collect_desktop_files(root, &path, depth + 1, out);
            }
            continue;
        }
        let id = path
            .strip_prefix(root)
            .ok()
            .and_then(|rel| rel.to_str())
            .and_then(|rel| rel.strip_suffix(".desktop"))
            .map(|rel| rel.replace('/', "-"));
        if let Some(id) = id {
            out.push((id, path));
        }
    }
}

/// One group of a desktop file, values still escaped.
struct Group<'a> {
    keys: HashMap<&'a str, &'a str>,
}

impl<'a> Group<'a> {
    /// Lenient on purpose: unknown groups, comments and malformed lines are skipped
    /// rather than rejecting the file.
    fn parse(text: &'a str, header: &str) -> Option<Self> {
        let mut keys = HashMap::new();
        let mut in_group = false;
        let mut found = false;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_group = line == header;
                found |= in_group;
            } else if in_group
                && !line.starts_with('#')
                && let Some((key, value)) = line.split_once('=')
            {
                // The first occurrence of a duplicated key wins.
                keys.entry(key.trim_end()).or_insert(value.trim_start());
            }
        }
        found.then_some(Self { keys })
    }

    fn string(&self, key: &str) -> Option<String> {
        self.keys
            .get(key)
            .map(|v| unescape(v).trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    fn bool(&self, key: &str) -> bool {
        self.keys.get(key).is_some_and(|v| *v == "true")
    }

    /// The raw value of `key` in the best available locale, else the unlocalized one.
    fn localized_raw(&self, key: &str, locales: &[String]) -> Option<&'a str> {
        locales
            .iter()
            .flat_map(|locale| locale_variants(locale))
            .find_map(|variant| self.keys.get(format!("{key}[{variant}]").as_str()))
            .or_else(|| self.keys.get(key))
            .copied()
    }

    fn localized(&self, key: &str, locales: &[String]) -> Option<String> {
        self.localized_raw(key, locales)
            .map(|v| unescape(v).trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    fn list(&self, key: &str) -> Option<Vec<String>> {
        self.keys.get(key).map(|v| split_list(v))
    }
}

/// Lookup order for `lang_COUNTRY@MODIFIER`: itself, `lang_COUNTRY`, `lang@MODIFIER`,
/// `lang`.
fn locale_variants(locale: &str) -> Vec<String> {
    let (base, modifier) = match locale.split_once('@') {
        Some((base, modifier)) => (base, Some(modifier)),
        None => (locale, None),
    };
    let lang = base.split('_').next().unwrap_or(base);
    let mut variants = Vec::new();
    let mut push = |v: String| {
        if !variants.contains(&v) {
            variants.push(v);
        }
    };
    if let Some(modifier) = modifier {
        push(format!("{base}@{modifier}"));
    }
    push(base.to_owned());
    if let Some(modifier) = modifier {
        push(format!("{lang}@{modifier}"));
    }
    push(lang.to_owned());
    variants
}

/// Undoes the value escapes `\s \n \t \r \\ \;`.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(c @ ('\\' | ';')) => out.push(c),
            Some(c) => {
                out.push('\\');
                out.push(c);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Splits a `;` separated list (`\;` is a literal semicolon), dropping empty items.
fn split_list(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut item = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            ';' => items.push(std::mem::take(&mut item)),
            '\\' => {
                item.push(c);
                item.extend(chars.next());
            }
            c => item.push(c),
        }
    }
    items.push(item);
    items
        .iter()
        .map(|i| unescape(i).trim().to_owned())
        .filter(|i| !i.is_empty())
        .collect()
}

/// Parses one desktop entry, returning `None` when it must not be shown.
fn parse_entry(id: &str, path: &Path, text: &str, env: &Env) -> Option<Entry> {
    let group = Group::parse(text, "[Desktop Entry]")?;
    if group.string("Type").as_deref() != Some("Application")
        || group.bool("NoDisplay")
        || group.bool("Hidden")
    {
        return None;
    }
    // The first current desktop named in either list decides.
    let only = group.list("OnlyShowIn");
    let not = group.list("NotShowIn").unwrap_or_default();
    let named = |list: &[String], d: &str| list.iter().any(|l| l.eq_ignore_ascii_case(d));
    let verdict = env.desktops.iter().find_map(|d| {
        if only.as_deref().is_some_and(|only| named(only, d)) {
            Some(true)
        } else if named(&not, d) {
            Some(false)
        } else {
            None
        }
    });
    if !verdict.unwrap_or(only.is_none()) {
        return None;
    }
    if let Some(try_exec) = group.string("TryExec") {
        find_executable(&try_exec)?;
    }
    let name = group.localized("Name", &env.locales)?;
    let icon = group.localized("Icon", &env.locales);
    let (exec, file_slot) = parse_exec(&group.string("Exec")?, &name, icon.as_deref(), path)?;
    let actions = group
        .list("Actions")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|id| {
            let group = Group::parse(text, &format!("[Desktop Action {id}]"))?;
            let name = group.localized("Name", &env.locales)?;
            let (exec, _) = parse_exec(&group.string("Exec")?, &name, icon.as_deref(), path)?;
            Some(DesktopAction {
                id: crate::extensions::intern(format!("action:{id}")),
                name: crate::extensions::intern(name),
                exec,
            })
        })
        .collect();
    Some(Entry {
        app: App {
            id: id.to_owned(),
            generic_name: group.localized("GenericName", &env.locales),
            comment: group.localized("Comment", &env.locales),
            keywords: group
                .localized_raw("Keywords", &env.locales)
                .map(split_list)
                .unwrap_or_default(),
            wm_class: group.string("StartupWMClass"),
            path: group
                .string("Path")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            icon: None,
            exec,
            file_slot,
            mime_types: group.list("MimeType").unwrap_or_default(),
            actions,
            terminal: group.bool("Terminal"),
            name,
        },
        icon,
    })
}

/// Splits an `Exec` value into arguments and removes its field codes: the first of
/// `%f %F %u %U` standing alone is remembered as the place for a file, the deprecated
/// codes vanish, and `%i`, `%c` and `%k` expand to the icon, name and desktop file. `None`
/// when no command is left.
fn parse_exec(
    exec: &str,
    name: &str,
    icon: Option<&str>,
    path: &Path,
) -> Option<(Vec<String>, Option<FileSlot>)> {
    let mut args = Vec::new();
    let mut slot = None;
    for arg in split_exec(exec)? {
        if let "%f" | "%F" | "%u" | "%U" = arg.as_str() {
            slot = slot.or(Some(FileSlot {
                at: args.len(),
                url: arg.eq_ignore_ascii_case("%u"),
                within: None,
            }));
            continue;
        }
        if arg == "%i" {
            if let Some(icon) = icon {
                args.push("--icon".to_owned());
                args.push(icon.to_owned());
            }
            continue;
        }
        if !arg.contains('%') {
            args.push(arg);
            continue;
        }
        let mut expanded = String::new();
        let mut within = None;
        let mut chars = arg.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                expanded.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => expanded.push('%'),
                Some('c') => expanded.push_str(name),
                Some('k') => expanded.push_str(&path.to_string_lossy()),
                Some(code @ ('f' | 'F' | 'u' | 'U')) if slot.is_none() && within.is_none() => {
                    within = Some((expanded.len(), code.eq_ignore_ascii_case(&'u')));
                }
                _ => {}
            }
        }
        if let Some((offset, url)) = within {
            slot = Some(FileSlot {
                at: args.len(),
                url,
                within: Some(offset),
            });
        }
        if !expanded.is_empty() || within.is_some() {
            args.push(expanded);
        }
    }
    (!args.is_empty()).then_some((args, slot))
}

pub(crate) fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(byte as char);
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

/// File types by name, from the shared MIME database.
#[derive(Debug, Clone, Default)]
pub struct MimeTypes {
    /// Lowercase file name, or its ending from a dot on (`.tar.gz`), to its type.
    names: HashMap<String, String>,
    /// A type to the types it is a kind of.
    parents: HashMap<String, Vec<String>>,
}

impl MimeTypes {
    fn load(data_dirs: &[PathBuf]) -> Self {
        let mut types = Self::default();
        for dir in data_dirs {
            let read = |file: &str| std::fs::read_to_string(dir.join("mime").join(file));
            types.add(
                &read("globs2").unwrap_or_default(),
                &read("subclasses").unwrap_or_default(),
            );
        }
        types
    }

    /// Adds a `globs2` and a `subclasses` file. What was added before wins, and so does
    /// the first of two lines for one name: `globs2` lists the heaviest first.
    fn add(&mut self, globs: &str, subclasses: &str) {
        for line in globs.lines() {
            let mut fields = line.split(':');
            let (Some(_weight), Some(mime), Some(glob)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let name = glob.strip_prefix('*').unwrap_or(glob);
            if line.starts_with('#') || name.is_empty() || name.contains(['*', '?', '[']) {
                continue;
            }
            self.names
                .entry(name.to_lowercase())
                .or_insert_with(|| mime.to_owned());
        }
        for line in subclasses.lines() {
            if let Some((mime, parent)) = line.split_once(' ') {
                let parents = self.parents.entry(mime.to_owned()).or_default();
                if !parents.iter().any(|p| p == parent) {
                    parents.push(parent.to_owned());
                }
            }
        }
    }

    /// The type of `path` going by its name alone, then what that is a kind of, closest
    /// first. Empty when the name says nothing.
    fn of(&self, path: &str, dir: bool) -> Vec<String> {
        if dir {
            return vec!["inode/directory".to_owned()];
        }
        let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
        let endings = name.match_indices('.').map(|(at, _)| &name[at..]);
        let Some(mime) = std::iter::once(name.as_str())
            .chain(endings)
            .find_map(|name| self.names.get(name))
        else {
            return Vec::new();
        };
        let mut types = vec![mime.clone()];
        let mut at = 0;
        while at < types.len() {
            let parents = self.parents.get(&types[at]).into_iter().flatten().cloned();
            let text = (types[at].starts_with("text/")).then(|| "text/plain".to_owned());
            for parent in parents.chain(text) {
                if !types.contains(&parent) {
                    types.push(parent);
                }
            }
            at += 1;
        }
        types
    }
}

/// Splits an `Exec` value following the quoting rules of the desktop entry spec. `None`
/// on an unterminated quote.
fn split_exec(exec: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut arg = String::new();
    let mut in_arg = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_arg = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('"' | '`' | '$' | '\\') => arg.push(c),
                            c => {
                                arg.push('\\');
                                arg.push(c);
                            }
                        },
                        c => arg.push(c),
                    }
                }
            }
            // Undefined by the spec outside quotes; like GLib, escape the next character.
            '\\' => {
                in_arg = true;
                arg.push(chars.next().unwrap_or('\\'));
            }
            c if c.is_ascii_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut arg));
                    in_arg = false;
                }
            }
            c => {
                in_arg = true;
                arg.push(c);
            }
        }
    }
    if in_arg {
        args.push(arg);
    }
    Some(args)
}

/// Finds an executable by absolute path or by name in `$PATH`.
fn find_executable(program: &str) -> Option<PathBuf> {
    let is_executable = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let path = PathBuf::from(program);
        return is_executable(&path).then_some(path);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| is_executable(path))
}

/// Icon themes to try, best first.
fn icon_themes(config: &Config) -> Vec<String> {
    let mut themes: Vec<String> = Vec::new();
    let candidates = config
        .icon_theme
        .clone()
        .into_iter()
        .chain(gtk_icon_theme())
        .chain(FALLBACK_THEMES.iter().map(|t| t.to_string()));
    for theme in candidates {
        if !theme.is_empty() && !themes.contains(&theme) {
            themes.push(theme);
        }
    }
    themes
}

/// The icon theme GTK apps use, from the GTK settings files.
fn gtk_icon_theme() -> Option<String> {
    let config = dirs::config_dir()?;
    ["gtk-4.0", "gtk-3.0"].iter().find_map(|gtk| {
        let text = std::fs::read_to_string(config.join(gtk).join("settings.ini")).ok()?;
        parse_gtk_icon_theme(&text)
    })
}

fn parse_gtk_icon_theme(settings: &str) -> Option<String> {
    settings.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "gtk-icon-theme-name")
            .then(|| value.trim().trim_matches('"').to_owned())
            .filter(|v| !v.is_empty())
    })
}

/// Resolves an `Icon` value (absolute path or themed icon name) to a file.
fn resolve_icon(icon: &str, themes: &[String]) -> Option<PathBuf> {
    if icon.starts_with('/') {
        let path = PathBuf::from(icon);
        return path.is_file().then_some(path);
    }
    // Some entries wrongly name the file instead of the icon.
    let name = [".png", ".svg", ".xpm"]
        .iter()
        .find_map(|ext| icon.strip_suffix(ext))
        .unwrap_or(icon);
    themes.iter().find_map(|theme| {
        freedesktop_icons::lookup(name)
            .with_size(ICON_PX as u16)
            .with_theme(theme)
            .with_cache()
            .find()
    })
}

/// Decodes a raster image or SVG file into an `ICON_PX` square RGBA image.
fn load_icon(path: &Path) -> Option<image::Handle> {
    let data = std::fs::read(path).ok()?;
    let is_svg = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
    let rgba = if is_svg {
        rasterize_svg(&data, path).or_else(|| rasterize_png(&data))
    } else {
        rasterize_png(&data).or_else(|| rasterize_svg(&data, path))
    }?;
    Some(image::Handle::from_rgba(ICON_PX, ICON_PX, rgba))
}

pub(crate) fn load_extension_icon(icon: &str, config: &Config) -> Option<image::Handle> {
    let themes = icon_themes(config);
    let path = resolve_icon(icon, &themes)?;
    load_icon(&path)
}

pub(crate) fn load_extension_grid_icon(
    icon: &str,
    config: &Config,
    max_edge: u32,
) -> Option<image::Handle> {
    let themes = icon_themes(config);
    let path = resolve_icon(icon, &themes)?;
    let data = std::fs::read(&path).ok()?;
    let is_svg = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"));
    if is_svg {
        rasterize_svg_grid(&data, &path, max_edge).or_else(|| rasterize_image_grid(&data, max_edge))
    } else {
        rasterize_image_grid(&data, max_edge).or_else(|| rasterize_svg_grid(&data, &path, max_edge))
    }
}

fn grid_dimensions(width: f32, height: f32, max_edge: u32) -> Option<(u32, u32)> {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return None;
    }
    let max_edge = max_edge.max(1) as f32;
    let scale = (max_edge / width.max(height)).min(1.0);
    Some((
        (width * scale).ceil().clamp(1.0, max_edge) as u32,
        (height * scale).ceil().clamp(1.0, max_edge) as u32,
    ))
}

fn rasterize_image_grid(data: &[u8], max_edge: u32) -> Option<image::Handle> {
    let source = ::image::load_from_memory(data).ok()?.into_rgba8();
    let (width, height) = grid_dimensions(source.width() as f32, source.height() as f32, max_edge)?;
    let resized = ::image::imageops::resize(
        &source,
        width,
        height,
        ::image::imageops::FilterType::CatmullRom,
    );
    Some(image::Handle::from_rgba(width, height, resized.into_raw()))
}

fn rasterize_svg_grid(data: &[u8], path: &Path, max_edge: u32) -> Option<image::Handle> {
    use resvg::{tiny_skia, usvg};
    let options = usvg::Options {
        resources_dir: path.parent().map(Path::to_path_buf),
        ..Default::default()
    };
    let tree = usvg::Tree::from_data(data, &options).ok()?;
    let size = tree.size();
    let (width, height) = grid_dimensions(size.width(), size.height(), max_edge)?;
    let scale = (max_edge.max(1) as f32 / size.width().max(size.height())).min(1.0);
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for pixel in pixmap.pixels() {
        let color = pixel.demultiply();
        rgba.extend_from_slice(&[color.red(), color.green(), color.blue(), color.alpha()]);
    }
    Some(image::Handle::from_rgba(width, height, rgba))
}

/// The size and offset that fit `width`x`height` centered into the icon square.
fn fit(width: f32, height: f32) -> Option<(f32, f32, f32)> {
    if !(width > 0.0 && height > 0.0) {
        return None;
    }
    let scale = ICON_PX as f32 / width.max(height);
    let (w, h) = (width * scale, height * scale);
    Some((
        scale,
        (ICON_PX as f32 - w) / 2.0,
        (ICON_PX as f32 - h) / 2.0,
    ))
}

fn rasterize_png(data: &[u8]) -> Option<Vec<u8>> {
    let source = ::image::load_from_memory(data).ok()?.into_rgba8();
    if source.dimensions() == (ICON_PX, ICON_PX) {
        return Some(source.into_raw());
    }
    let (scale, x, y) = fit(source.width() as f32, source.height() as f32)?;
    let width = ((source.width() as f32 * scale).round() as u32).clamp(1, ICON_PX);
    let height = ((source.height() as f32 * scale).round() as u32).clamp(1, ICON_PX);
    let resized = ::image::imageops::resize(
        &source,
        width,
        height,
        ::image::imageops::FilterType::CatmullRom,
    );
    let mut canvas = ::image::RgbaImage::new(ICON_PX, ICON_PX);
    ::image::imageops::replace(&mut canvas, &resized, x.round() as i64, y.round() as i64);
    Some(canvas.into_raw())
}

fn rasterize_svg(data: &[u8], path: &Path) -> Option<Vec<u8>> {
    use resvg::{tiny_skia, usvg};
    let options = usvg::Options {
        resources_dir: path.parent().map(Path::to_path_buf),
        ..Default::default()
    };
    let tree = usvg::Tree::from_data(data, &options).ok()?;
    let (scale, x, y) = fit(tree.size().width(), tree.size().height())?;
    let mut pixmap = tiny_skia::Pixmap::new(ICON_PX, ICON_PX)?;
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(x, y);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let mut rgba = Vec::with_capacity((ICON_PX * ICON_PX * 4) as usize);
    for pixel in pixmap.pixels() {
        let c = pixel.demultiply();
        rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    Some(rgba)
}

/// Maps `items` on all cores, keeping their order.
fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(items.len());
    let next = AtomicUsize::new(0);
    let mut results: Vec<Option<R>> = items.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else {
                            return done;
                        };
                        done.push((i, f(item)));
                    }
                })
            })
            .collect();
        for worker in workers {
            for (i, result) in worker.join().expect("icon worker panicked") {
                results[i] = Some(result);
            }
        }
    });
    results.into_iter().flatten().collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn env(locales: &[&str], desktops: &[&str]) -> Env {
        Env {
            locales: locales.iter().map(|s| s.to_string()).collect(),
            desktops: desktops.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn parse(body: &str) -> Option<Entry> {
        parse_with(body, &env(&[], &["niri"]))
    }

    fn parse_with(body: &str, env: &Env) -> Option<Entry> {
        let text = format!("[Desktop Entry]\nType=Application\nName=Test\n{body}\n");
        let path = Path::new("/usr/share/applications/test.desktop");
        parse_entry("test", path, &text, env)
    }

    /// The app a desktop file makes, for tests elsewhere.
    pub(crate) fn entry(id: &str, text: &str) -> App {
        let path = Path::new("/usr/share/applications/test.desktop");
        parse_entry(id, path, text, &env(&[], &[])).unwrap().app
    }

    fn exec(exec: &str) -> Option<Vec<String>> {
        let path = Path::new("/usr/share/applications/test.desktop");
        parse_exec(exec, "Test App", Some("test-icon"), path).map(|(args, _)| args)
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("flint-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, contents: &str) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn strips_file_and_url_field_codes() {
        assert_eq!(exec("firefox %u").unwrap(), ["firefox"]);
        assert_eq!(exec("gimp-2.10 %U").unwrap(), ["gimp-2.10"]);
        assert_eq!(
            exec("mpv --player-operation-mode=pseudo-gui -- %F").unwrap(),
            ["mpv", "--player-operation-mode=pseudo-gui", "--"]
        );
        assert_eq!(exec("app %f %d %D %n %N %v %m").unwrap(), ["app"]);
        assert_eq!(exec("app --file=%f \"%U\"").unwrap(), ["app", "--file="]);
    }

    #[test]
    fn a_file_goes_where_the_field_code_was() {
        let path = Path::new("/x.desktop");
        let command = |exec: &str, file: &str| {
            let (args, slot) = parse_exec(exec, "n", None, path).unwrap();
            with_file(&args, slot, file)
        };
        assert_eq!(
            command("mpv --player-operation-mode=pseudo-gui -- %F", "/a b.mkv"),
            [
                "mpv",
                "--player-operation-mode=pseudo-gui",
                "--",
                "/a b.mkv"
            ]
        );
        assert_eq!(
            command("firefox %u --name fx", "/a b.pdf"),
            ["firefox", "file:///a%20b.pdf", "--name", "fx"]
        );
        assert_eq!(
            command("app --file=%f --name=%c", "/a b"),
            ["app", "--file=/a b", "--name=n"]
        );
        // Only the first code is a place for the file.
        assert_eq!(command("app %f %U", "/a"), ["app", "/a"]);
        // No code: the file goes last.
        assert_eq!(command("app --flag", "/a"), ["app", "--flag", "/a"]);
    }

    #[test]
    fn reads_desktop_actions() {
        let body = "Exec=fx %u\nActions=new-window;private;broken;missing;\nMimeType=text/html;image/png;\n\
            [Desktop Action new-window]\nName=New Window\nName[de]=Neues Fenster\nExec=fx --new-window %u\n\
            [Desktop Action private]\nName=New Private Window\nExec=fx --private-window\n\
            [Desktop Action broken]\nName=No command\n\
            [Desktop Action unlisted]\nName=Unlisted\nExec=fx --unlisted";
        let app = parse_with(body, &env(&["de_DE"], &["niri"])).unwrap().app;
        assert_eq!(app.exec, ["fx"]);
        assert_eq!(app.mime_types, ["text/html", "image/png"]);
        assert!(app.opens_files());
        let actions: Vec<(&str, &str, &[String])> = app
            .actions
            .iter()
            .map(|a| (a.id, a.name, a.exec.as_slice()))
            .collect();
        assert_eq!(
            actions,
            [
                (
                    "action:new-window",
                    "Neues Fenster",
                    &["fx".to_owned(), "--new-window".to_owned()][..]
                ),
                (
                    "action:private",
                    "New Private Window",
                    &["fx".to_owned(), "--private-window".to_owned()][..]
                ),
            ]
        );
        assert!(!parse("Exec=steam").unwrap().app.opens_files());
    }

    #[test]
    fn apps_that_name_the_type_come_first() {
        let mut mime = MimeTypes::default();
        mime.add(
            "# comment\n60:text/rust:*.rs\n50:application/pdf:*.pdf\n50:text/x-makefile:makefile\n\
             50:application/x-compressed-tar:*.tar.gz\n50:application/gzip:*.gz\n50:text/x-readme:readme*\n",
            "application/x-compressed-tar application/gzip\n",
        );
        assert_eq!(mime.of("/src/Main.RS", false), ["text/rust", "text/plain"]);
        assert_eq!(
            mime.of("/src/Makefile", false),
            ["text/x-makefile", "text/plain"]
        );
        assert_eq!(
            mime.of("/a.tar.gz", false),
            ["application/x-compressed-tar", "application/gzip"]
        );
        assert_eq!(mime.of("/src", true), ["inode/directory"]);
        assert!(mime.of("/README", false).is_empty());

        let app = |id: &str, mime_types: &[&str], slot: bool| App {
            id: id.into(),
            mime_types: mime_types.iter().map(|m| m.to_string()).collect(),
            file_slot: slot.then_some(FileSlot {
                at: 1,
                url: false,
                within: None,
            }),
            ..App::default()
        };
        let index = AppIndex {
            apps: vec![
                app("archiver", &["application/gzip"], true),
                app("editor", &["text/plain"], true),
                app("game", &[], false),
                app("ide", &["text/rust"], true),
                app("player", &[], true),
            ],
            mime,
        };
        let ids = |path: &str, dir: bool| -> Vec<&str> {
            let apps = index.openers(path, dir).into_iter();
            apps.map(|i| index.apps[i].id.as_str()).collect()
        };
        assert_eq!(ids("/a.rs", false), ["ide", "editor", "archiver", "player"]);
        assert_eq!(
            ids("/a.bin", false),
            ["archiver", "editor", "ide", "player"]
        );
    }

    #[test]
    fn expands_icon_name_and_location_codes() {
        assert_eq!(
            exec("app %i --title %c --from=%k").unwrap(),
            [
                "app",
                "--icon",
                "test-icon",
                "--title",
                "Test App",
                "--from=/usr/share/applications/test.desktop"
            ]
        );
        let path = Path::new("/x.desktop");
        assert_eq!(parse_exec("app %i", "n", None, path).unwrap().0, ["app"]);
    }

    #[test]
    fn keeps_literal_percent_and_quoting() {
        assert_eq!(exec("app --zoom=100%%").unwrap(), ["app", "--zoom=100%"]);
        assert_eq!(
            exec(r#"sh -c "echo \"a b\" \$HOME" %u"#).unwrap(),
            ["sh", "-c", "echo \"a b\" $HOME"]
        );
        assert_eq!(
            exec(r#""/opt/My App/run" --flag"#).unwrap(),
            ["/opt/My App/run", "--flag"]
        );
        assert_eq!(
            exec("env  FOO=bar\tapp").unwrap(),
            ["env", "FOO=bar", "app"]
        );
    }

    #[test]
    fn rejects_empty_or_broken_exec() {
        assert_eq!(exec(""), None);
        assert_eq!(exec("%U"), None);
        assert_eq!(exec("app \"unterminated"), None);
    }

    #[test]
    fn reads_entry_fields() {
        let entry = parse(
            "GenericName=Web Browser\nComment=Browse\nKeywords=web;internet;;\n\
             StartupWMClass=TestClass\nIcon=test\nTerminal=true\nExec=test --new %U",
        )
        .unwrap();
        let app = entry.app;
        assert_eq!(app.id, "test");
        assert_eq!(app.name, "Test");
        assert_eq!(app.generic_name.as_deref(), Some("Web Browser"));
        assert_eq!(app.comment.as_deref(), Some("Browse"));
        assert_eq!(app.keywords, ["web", "internet"]);
        assert_eq!(app.wm_class.as_deref(), Some("TestClass"));
        assert_eq!(app.exec, ["test", "--new"]);
        assert!(app.terminal);
        assert_eq!(entry.icon.as_deref(), Some("test"));
    }

    #[test]
    fn filters_entries() {
        assert!(parse("Exec=true").is_some());
        assert!(parse("Exec=true\nNoDisplay=true").is_none());
        assert!(parse("Exec=true\nHidden=true").is_none());
        assert!(parse("Exec=true\nNoDisplay=false\nHidden=false").is_some());
        // No command, e.g. DBusActivatable only.
        assert!(parse("").is_none());

        let link = "[Desktop Entry]\nType=Link\nName=Link\nURL=https://example.org\n";
        assert!(parse_entry("l", Path::new("/l.desktop"), link, &env(&[], &[])).is_none());
        assert!(parse_entry("l", Path::new("/l.desktop"), "garbage", &env(&[], &[])).is_none());
    }

    #[test]
    fn filters_by_current_desktop() {
        assert!(parse("Exec=true\nOnlyShowIn=GNOME;KDE;").is_none());
        assert!(parse("Exec=true\nOnlyShowIn=GNOME;niri;").is_some());
        assert!(parse("Exec=true\nNotShowIn=niri;").is_none());
        assert!(parse("Exec=true\nNotShowIn=GNOME;").is_some());
        let gnome = env(&[], &["ubuntu", "GNOME"]);
        assert!(parse_with("Exec=true\nOnlyShowIn=GNOME;", &gnome).is_some());
        assert!(parse_with("Exec=true\nOnlyShowIn=GNOME;", &env(&[], &[])).is_none());
    }

    #[test]
    fn filters_by_try_exec() {
        assert!(parse("Exec=true\nTryExec=/bin/sh").is_some());
        assert!(parse("Exec=true\nTryExec=sh").is_some());
        assert!(parse("Exec=true\nTryExec=/nonexistent/flint-test-bin").is_none());
        assert!(parse("Exec=true\nTryExec=flint-test-no-such-binary").is_none());
        // Present but not executable.
        assert!(parse("Exec=true\nTryExec=/etc/passwd").is_none());
    }

    #[test]
    fn localizes_names() {
        let body = "Name[de]=Prüfung\nName[pt_BR]=Teste\nGenericName=Thing\n\
                    GenericName[de]=Ding\nComment[de]=Kommentar\nKeywords[de]=eins;zwei;\nExec=true";
        let german = parse_with(body, &env(&["de_DE", "de"], &[])).unwrap().app;
        assert_eq!(german.name, "Prüfung");
        assert_eq!(german.generic_name.as_deref(), Some("Ding"));
        assert_eq!(german.comment.as_deref(), Some("Kommentar"));
        assert_eq!(german.keywords, ["eins", "zwei"]);
        let german = parse_with(body, &env(&["de_DE"], &[])).unwrap().app;
        assert_eq!(german.name, "Prüfung");
        let brazilian = parse_with(body, &env(&["pt_BR"], &[])).unwrap().app;
        assert_eq!(brazilian.name, "Teste");
        let modifier = parse_with(body, &env(&["de_AT@euro"], &[])).unwrap().app;
        assert_eq!(modifier.name, "Prüfung");
        let french = parse_with(body, &env(&["fr_FR"], &[])).unwrap().app;
        assert_eq!(french.name, "Test");
        assert_eq!(french.generic_name.as_deref(), Some("Thing"));
    }

    #[test]
    fn parses_leniently() {
        let text = "# comment\n\n[Desktop Entry]\nType = Application\nName=A\\sB\nName=Dup\n\
                    Comment[de]=Nur deutsch\nKeywords=a\\;b;c;\nnot a key line\nExec=true\n\
                    [Desktop Action new]\nName=New Window\nExec=other\nNoDisplay=true\n";
        let path = Path::new("/a.desktop");
        let app = parse_entry("a", path, text, &env(&[], &[])).unwrap().app;
        assert_eq!(app.name, "A B");
        assert_eq!(app.comment, None);
        assert_eq!(app.keywords, ["a;b", "c"]);
        assert_eq!(app.exec, ["true"]);
        assert_eq!(
            locale_variants("sr_RS@latin"),
            ["sr_RS@latin", "sr_RS", "sr@latin", "sr"]
        );
    }

    #[test]
    fn dedupes_by_id_with_precedence() {
        let tmp = TempDir::new("scan");
        let entry = |name: &str, extra: &str| {
            format!("[Desktop Entry]\nType=Application\nName={name}\nExec=true\n{extra}\n")
        };
        tmp.write("home/applications/a.desktop", &entry("User A", ""));
        tmp.write("sys/applications/a.desktop", &entry("System A", ""));
        tmp.write("sys/applications/b.desktop", &entry("System B", ""));
        // A hidden user entry masks the system one.
        tmp.write("home/applications/c.desktop", &entry("C", "Hidden=true"));
        tmp.write("sys/applications/c.desktop", &entry("System C", ""));
        tmp.write("sys/applications/kde/d.desktop", &entry("Nested D", ""));
        tmp.write("sys/applications/mimeinfo.cache", "[MIME Cache]\n");

        let dirs = [
            tmp.0.join("home/applications"),
            tmp.0.join("missing/applications"),
            tmp.0.join("sys/applications"),
        ];
        let entries = scan_dirs(&dirs, &env(&[], &[]));
        let found: Vec<_> = entries
            .iter()
            .map(|e| (e.app.id.as_str(), e.app.name.as_str()))
            .collect();
        assert_eq!(
            found,
            [("kde-d", "Nested D"), ("b", "System B"), ("a", "User A")]
        );
    }

    #[test]
    fn by_app_id_matches_id_then_wm_class() {
        let app = |id: &str, wm_class: Option<&str>| App {
            id: id.into(),
            name: id.into(),
            generic_name: None,
            comment: None,
            keywords: Vec::new(),
            wm_class: wm_class.map(Into::into),
            path: None,
            icon: None,
            exec: Vec::new(),
            terminal: false,
            ..App::default()
        };
        let index = AppIndex {
            apps: vec![
                app("launcher", Some("org.mozilla.firefox")),
                app("org.mozilla.firefox", None),
                app("code", Some("Code")),
                app("steam", Some("steam_app")),
            ],
            ..AppIndex::default()
        };
        let id = |app_id: &str| index.by_app_id(app_id).map(|a| a.id.as_str());
        assert_eq!(id("org.mozilla.Firefox"), Some("org.mozilla.firefox"));
        assert_eq!(id("CODE"), Some("code"));
        assert_eq!(id("Steam_App"), Some("steam"));
        assert_eq!(id("unknown"), None);
    }

    #[test]
    fn picks_terminal() {
        let none = |_: &str| false;
        let cmd = |configured, env| terminal_command(configured, env, none).unwrap();
        assert_eq!(cmd(Some("alacritty -e"), Some("foot")), ["alacritty", "-e"]);
        assert_eq!(cmd(Some("  "), Some("foot")), ["foot"]);
        assert_eq!(
            cmd(None, Some("/usr/bin/wezterm")),
            ["/usr/bin/wezterm", "start", "--"]
        );
        assert_eq!(cmd(None, Some("myterm")), ["myterm", "-e"]);
        assert_eq!(terminal_command(None, None, none), None);
        let found = terminal_command(None, None, |bin| bin == "kitty" || bin == "xterm");
        assert_eq!(found.unwrap(), ["kitty"]);
    }

    #[test]
    fn reads_gtk_icon_theme() {
        let settings =
            "[Settings]\ngtk-theme-name=Adwaita-dark\ngtk-icon-theme-name = Papirus-Dark\n";
        assert_eq!(
            parse_gtk_icon_theme(settings).as_deref(),
            Some("Papirus-Dark")
        );
        assert_eq!(parse_gtk_icon_theme("[Settings]\n"), None);
    }

    #[test]
    fn theme_order_starts_with_config() {
        let config = Config {
            icon_theme: Some("Papirus".into()),
            ..Config::default()
        };
        let themes = icon_themes(&config);
        assert_eq!(themes[0], "Papirus");
        assert_eq!(themes.iter().filter(|t| *t == "Papirus").count(), 1);
        assert_eq!(themes.last().map(String::as_str), Some("hicolor"));
    }

    fn pixel(rgba: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * ICON_PX + x) * 4) as usize;
        rgba[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn rasterizes_svg_to_icon_square() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10">
            <rect width="20" height="10" fill="#ff0000"/></svg>"##;
        let rgba = rasterize_svg(svg.as_bytes(), Path::new("/icon.svg")).unwrap();
        assert_eq!(rgba.len(), (ICON_PX * ICON_PX * 4) as usize);
        // Wide images are centered vertically with transparent bars.
        assert_eq!(pixel(&rgba, ICON_PX / 2, ICON_PX / 2), [255, 0, 0, 255]);
        assert_eq!(pixel(&rgba, ICON_PX / 2, 2)[3], 0);
        assert_eq!(pixel(&rgba, ICON_PX / 2, ICON_PX - 3)[3], 0);
    }

    #[test]
    fn rasterizes_png_to_icon_square() {
        let source = ::image::RgbaImage::from_pixel(16, 32, ::image::Rgba([0, 255, 0, 255]));
        let mut png = Vec::new();
        source
            .write_to(&mut io::Cursor::new(&mut png), ::image::ImageFormat::Png)
            .unwrap();
        let rgba = rasterize_png(&png).unwrap();
        assert_eq!(rgba.len(), (ICON_PX * ICON_PX * 4) as usize);
        assert_eq!(pixel(&rgba, ICON_PX / 2, ICON_PX / 2), [0, 255, 0, 255]);
        assert_eq!(pixel(&rgba, 2, ICON_PX / 2)[3], 0);
        assert!(rasterize_png(b"not a png").is_none());
    }

    #[test]
    fn grid_thumbnail_dimensions_preserve_aspect_and_cap_the_long_edge() {
        assert_eq!(grid_dimensions(498.0, 280.0, 300), Some((300, 169)));
        assert_eq!(grid_dimensions(56.0, 28.0, 300), Some((56, 28)));
        assert_eq!(grid_dimensions(0.0, 20.0, 300), None);
    }

    #[test]
    fn loads_icons_from_absolute_paths() {
        let tmp = TempDir::new("icons");
        let svg = tmp.write(
            "icon.svg",
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>"#,
        );
        let themes = icon_themes(&Config::default());
        assert_eq!(
            resolve_icon(svg.to_str().unwrap(), &themes),
            Some(svg.clone())
        );
        assert_eq!(resolve_icon("/nonexistent/flint.png", &themes), None);
        assert!(load_icon(&svg).is_some());
        assert!(load_icon(&tmp.write("broken.png", "nope")).is_none());
    }

    #[test]
    fn parallel_map_keeps_order() {
        let items: Vec<u32> = (0..100).collect();
        assert_eq!(
            parallel_map(&items, |i| i * 2),
            (0..200).step_by(2).collect::<Vec<_>>()
        );
        assert!(parallel_map(&[] as &[u32], |i| *i).is_empty());
    }

    #[test]
    fn launches_detached_in_new_session() {
        let tmp = TempDir::new("launch");
        let out = tmp.0.join("sid");
        let app = App {
            id: "test".into(),
            name: "Test".into(),
            generic_name: None,
            comment: None,
            keywords: Vec::new(),
            wm_class: None,
            path: None,
            icon: None,
            exec: vec![
                "/bin/sh".into(),
                "-c".into(),
                // No `ps`: it is missing from the Nix build sandbox.
                "read -r _ _ _ _ _ sid _ < /proc/$$/stat; echo $sid > \"$0.tmp\" && mv \"$0.tmp\" \"$0\""
                    .into(),
                out.to_string_lossy().into_owned(),
            ],
            terminal: false,
            ..App::default()
        };
        launch(&app, &Config::default()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() {
            assert!(std::time::Instant::now() < deadline, "app never ran");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let child_sid: i32 = std::fs::read_to_string(&out)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: getsid(0) only reads the session id of this process.
        let own_sid = unsafe { libc::getsid(0) };
        assert_ne!(child_sid, own_sid);

        let missing = App {
            exec: vec!["/nonexistent/flint-test-bin".into()],
            ..app.clone()
        };
        assert!(launch(&missing, &Config::default()).is_err());
        let empty = App {
            exec: Vec::new(),
            ..app
        };
        assert!(launch(&empty, &Config::default()).is_err());
    }
}
