//! User configuration, read from `$XDG_CONFIG_HOME/flint/config.toml` on every show.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Whatever the desktop prefers, dark when it does not say.
    #[default]
    Auto,
    Dark,
    Light,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub theme: ThemeMode,
    /// Accent color as `#rrggbb`.
    pub accent: String,
    /// Panel width in logical pixels.
    pub width: f32,
    pub max_results: usize,
    /// Fade the launcher in and slide the selection between rows.
    pub animations: bool,
    /// How solid the panels are, from 0 (see-through) to 1 (opaque).
    pub opacity: f32,
    /// Ask the compositor to blur what is behind the panels.
    pub blur: bool,
    /// Show the available keys under the tiles.
    pub key_hints: bool,
    /// Terminal used for `Terminal=true` desktop entries, e.g. `"alacritty -e"`.
    pub terminal: Option<String>,
    /// Icon theme name; when unset the GTK theme, then common themes, are tried.
    pub icon_theme: Option<String>,
    /// Where screenshots are saved; defaults to `Screenshots` in the pictures folder.
    pub screenshot_dir: Option<String>,
    pub extensions: ExtensionsConfig,
    /// Clipboard history settings.
    pub clipboard: ClipboardConfig,
    /// File search settings.
    pub files: FilesConfig,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ExtensionsConfig {
    pub disabled: Vec<String>,
    #[serde(flatten)]
    pub settings: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClipboardConfig {
    pub enabled: bool,
    pub max_entries: usize,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesConfig {
    pub enabled: bool,
    /// Folders to index; `~` is the home folder.
    pub roots: Vec<String>,
    /// File and folder names to skip, besides hidden and git-ignored ones.
    pub exclude: Vec<String>,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            roots: vec!["~".into()],
            exclude: ["node_modules", "target", "result"].map(Into::into).into(),
        }
    }
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_entries: 100,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Auto,
            accent: "#7fc8ff".into(),
            width: 640.0,
            max_results: 8,
            animations: true,
            opacity: 0.85,
            blur: true,
            key_hints: false,
            terminal: None,
            icon_theme: None,
            screenshot_dir: None,
            extensions: ExtensionsConfig::default(),
            clipboard: ClipboardConfig::default(),
            files: FilesConfig::default(),
        }
    }
}

impl Config {
    pub fn path() -> Option<std::path::PathBuf> {
        Some(dirs::config_dir()?.join("flint/config.toml"))
    }

    /// Loads the config, falling back to defaults when the file is missing or invalid.
    pub fn load() -> Self {
        let Some(text) = Self::path().and_then(|p| std::fs::read_to_string(p).ok()) else {
            return Self::default();
        };
        toml::from_str(&text).unwrap_or_else(|e| {
            eprintln!("flint: invalid config, using defaults: {e}");
            Self::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extension_disablement_and_settings() {
        let config: Config = toml::from_str(
            r#"
                [extensions]
                disabled = ["spotify"]

                [extensions.translate]
                target = "en"
            "#,
        )
        .unwrap();

        assert_eq!(config.extensions.disabled, ["spotify"]);
        assert_eq!(
            config.extensions.settings["translate"]["target"].as_str(),
            Some("en")
        );
    }
}
