use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::ExtensionsConfig;
use crate::providers::Layout;

#[derive(Debug, Clone)]
pub struct Manifest {
    pub name: &'static str,
    pub title: &'static str,
    pub path: PathBuf,
    pub exec: Option<Vec<String>>,
    pub search: bool,
    pub mode: bool,
    pub layout: Layout,
    pub placeholder: Option<String>,
    pub commands: Vec<Command>,
    pub text_actions: Vec<TextAction>,
    pub settings: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct Command {
    pub title: String,
    pub detail: String,
    pub run: Vec<String>,
    pub confirm: bool,
    pub icon: Option<String>,
}

/// Something the extension can do with whatever the user typed.
#[derive(Debug, Clone, Deserialize)]
pub struct TextAction {
    pub id: String,
    pub label: String,
    /// What the action needs picked first, named as the empty target tile shows it.
    pub target: Option<String>,
    /// Listed ahead of Copy, so Enter runs it on text nothing else matches.
    #[serde(default)]
    pub default: bool,
}

#[derive(Deserialize)]
struct RawManifest {
    name: String,
    title: String,
    exec: Option<Vec<String>>,
    #[serde(default)]
    search: bool,
    #[serde(default)]
    mode: bool,
    #[serde(default)]
    layout: Layout,
    #[serde(default)]
    placeholder: Option<String>,
    #[serde(default, rename = "command")]
    commands: Vec<RawCommand>,
    #[serde(default, rename = "text_action")]
    text_actions: Vec<TextAction>,
}

#[derive(Deserialize)]
struct RawCommand {
    title: String,
    #[serde(default)]
    detail: String,
    run: Vec<String>,
    #[serde(default)]
    confirm: bool,
    icon: Option<String>,
}

pub fn discovery_dirs() -> Vec<PathBuf> {
    let mut dirs = bundled_dir().into_iter().collect::<Vec<_>>();
    if let Some(config) = dirs::config_dir() {
        dirs.push(config.join("flint/extensions"));
    }
    dirs
}

pub fn bundled_dir() -> Option<PathBuf> {
    std::env::var_os("FLINT_EXTENSIONS_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(absolute_or_raw)
        .or_else(default_bundled_dir)
}

fn absolute_or_raw(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn default_bundled_dir() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    Some(exe_dir.parent()?.join("share/flint/extensions"))
}

pub fn discover(dirs: &[PathBuf], config: &ExtensionsConfig) -> Vec<Manifest> {
    let disabled: HashSet<&str> = config.disabled.iter().map(String::as_str).collect();
    let mut selected = BTreeMap::<String, Manifest>::new();

    for root in dirs {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!(
                    "flint: cannot read extensions directory {}: {error}",
                    root.display()
                );
                continue;
            }
        };
        let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest_path = path.join("manifest.toml");
            let text = match fs::read_to_string(&manifest_path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    eprintln!(
                        "flint: cannot read extension manifest {}: {error}",
                        manifest_path.display()
                    );
                    continue;
                }
            };
            match parse(&manifest_path, &text) {
                Ok(manifest) => {
                    let settings = config.settings.get(manifest.name);
                    let settings = settings
                        .and_then(|value| serde_json::to_value(value).ok())
                        .unwrap_or_else(|| serde_json::json!({}));
                    selected.insert(
                        manifest.name.to_owned(),
                        Manifest {
                            settings,
                            ..manifest
                        },
                    );
                }
                Err(error) => {
                    eprintln!(
                        "flint: ignoring extension manifest {}: {error}",
                        manifest_path.display()
                    );
                }
            }
        }
    }

    selected
        .into_iter()
        .filter(|(name, _)| !disabled.contains(name.as_str()))
        .map(|(_, manifest)| manifest)
        .collect()
}

fn parse(path: &Path, text: &str) -> Result<Manifest, String> {
    let raw: RawManifest =
        toml::from_str(text).map_err(|error| format!("invalid TOML: {error}"))?;
    if !valid_name(&raw.name) {
        return Err("name must contain only lowercase ASCII letters, digits, and hyphens".into());
    }
    if raw.title.trim().is_empty() {
        return Err("title must not be empty".into());
    }
    if raw
        .exec
        .as_ref()
        .is_some_and(|exec| exec.is_empty() || exec[0].trim().is_empty())
    {
        return Err("exec must start with a non-empty program".into());
    }
    let mut commands = Vec::with_capacity(raw.commands.len());
    for command in raw.commands {
        if command.title.trim().is_empty() {
            return Err("command title must not be empty".into());
        }
        if command.run.is_empty() || command.run[0].trim().is_empty() {
            return Err(format!(
                "command {:?} must have a non-empty run program",
                command.title
            ));
        }
        commands.push(Command {
            title: command.title,
            detail: command.detail,
            run: command.run,
            confirm: command.confirm,
            icon: command.icon,
        });
    }
    for (index, action) in raw.text_actions.iter().enumerate() {
        if action.id.trim().is_empty() || action.label.trim().is_empty() {
            return Err("text_action needs a non-empty id and label".into());
        }
        if raw.text_actions[..index]
            .iter()
            .any(|earlier| earlier.id == action.id)
        {
            return Err(format!("text_action id {:?} is used twice", action.id));
        }
    }
    if !raw.text_actions.is_empty() && raw.exec.is_none() {
        return Err("text_action needs exec: the program runs it".into());
    }
    Ok(Manifest {
        name: Box::leak(raw.name.into_boxed_str()),
        title: Box::leak(raw.title.into_boxed_str()),
        path: path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        exec: raw.exec,
        search: raw.search,
        mode: raw.mode,
        layout: raw.layout,
        placeholder: raw.placeholder,
        commands,
        text_actions: raw.text_actions,
        settings: serde_json::json!({}),
    })
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "flint-extensions-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn extension(&self, root: &str, folder: &str, text: &str) -> PathBuf {
            let path = self.0.join(root).join(folder);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("manifest.toml"), text).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn manifest(name: &str, title: &str) -> String {
        format!("name = {name:?}\ntitle = {title:?}\n")
    }

    #[test]
    fn relative_bundled_directory_becomes_absolute() {
        let current_dir = std::env::current_dir().unwrap();
        assert_eq!(
            absolute_or_raw(PathBuf::from("relative/extensions")),
            current_dir.join("relative/extensions")
        );
    }

    #[test]
    fn validates_manifest_fields_and_commands() {
        let dir = TempDir::new();
        let path = dir.0.join("manifest.toml");
        let parsed = parse(
            &path,
            r#"
                name = "hello"
                title = "Hello"
                exec = ["python3", "main.py"]
                mode = true

                [[command]]
                title = "Say hello"
                run = ["true"]
                confirm = true
            "#,
        )
        .unwrap();
        assert_eq!(parsed.name, "hello");
        assert_eq!(parsed.title, "Hello");
        assert!(parsed.mode);
        assert!(parsed.commands[0].confirm);

        assert!(parse(&path, &manifest("Bad_name", "Bad")).is_err());
        assert!(parse(&path, &manifest("empty-title", " ")).is_err());
        assert!(
            parse(
                &path,
                "name = \"empty-command\"\ntitle = \"Empty\"\nexec = []\n"
            )
            .is_err()
        );
        assert!(
            parse(
                &path,
                "name = \"bad-run\"\ntitle = \"Bad Run\"\n[[command]]\ntitle = \"Run\"\nrun = []\n",
            )
            .is_err()
        );
    }

    #[test]
    fn parses_text_actions_with_and_without_a_target() {
        let path = PathBuf::from("/tmp/manifest.toml");
        let head = "name = \"t\"\ntitle = \"T\"\n";
        let exec = "exec = [\"t\"]\n";
        let search = "[[text_action]]\nid = \"search\"\nlabel = \"Search\"\n";
        let to = "[[text_action]]\nid = \"to\"\nlabel = \"Translate to…\"\ntarget = \"Language\"\n";
        let parsed = parse(&path, &format!("{head}{exec}{search}{to}")).unwrap();
        assert_eq!(parsed.text_actions.len(), 2);
        assert_eq!(parsed.text_actions[0].id, "search");
        assert_eq!(parsed.text_actions[0].target, None);
        assert_eq!(parsed.text_actions[1].target.as_deref(), Some("Language"));

        assert!(
            parse(&path, &format!("{head}{exec}"))
                .unwrap()
                .text_actions
                .is_empty()
        );
        // Nothing would run it.
        assert!(parse(&path, &format!("{head}{search}")).is_err());
        assert!(parse(&path, &format!("{head}{exec}{search}{search}")).is_err());
        assert!(
            parse(
                &path,
                &format!("{head}{exec}[[text_action]]\nid = \"\"\nlabel = \"x\"\n")
            )
            .is_err()
        );
    }

    #[test]
    fn parses_grid_layout_and_placeholder_with_list_defaults() {
        let path = PathBuf::from("/tmp/manifest.toml");
        let parsed = parse(
            &path,
            "name = \"gifs\"\ntitle = \"GIFs\"\nlayout = \"grid\"\nplaceholder = \"Search KLIPY\"\n",
        )
        .unwrap();
        assert_eq!(parsed.layout, Layout::Grid);
        assert_eq!(parsed.placeholder.as_deref(), Some("Search KLIPY"));

        let parsed = parse(&path, &manifest("list", "List")).unwrap();
        assert_eq!(parsed.layout, Layout::List);
        assert_eq!(parsed.placeholder, None);
    }

    #[test]
    fn later_directories_override_earlier_manifests_and_disabled_are_skipped() {
        let temp = TempDir::new();
        let first = temp.0.join("first");
        let second = temp.0.join("second");
        temp.extension("first", "hello", &manifest("hello", "First"));
        temp.extension("first", "disabled", &manifest("disabled", "Disabled"));
        temp.extension("second", "hello", &manifest("hello", "Second"));
        temp.extension("second", "invalid", &manifest("Bad_name", "Invalid"));
        let config = ExtensionsConfig {
            disabled: vec!["disabled".into()],
            settings: BTreeMap::new(),
        };

        let manifests = discover(&[first, second], &config);
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].name, "hello");
        assert_eq!(manifests[0].title, "Second");
        assert!(manifests[0].path.ends_with("second/hello"));
    }

    #[test]
    fn attaches_json_settings_to_discovered_extension() {
        let temp = TempDir::new();
        temp.extension("root", "hello", &manifest("hello", "Hello"));
        let mut settings = BTreeMap::new();
        settings.insert(
            "hello".into(),
            toml::Value::Table(
                [("language".into(), toml::Value::String("en".into()))]
                    .into_iter()
                    .collect(),
            ),
        );
        let config = ExtensionsConfig {
            disabled: Vec::new(),
            settings,
        };

        let manifests = discover(&[temp.0.join("root")], &config);
        assert_eq!(manifests[0].settings["language"], "en");
    }
}
