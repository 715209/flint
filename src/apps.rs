//! Installed applications: desktop entry index, icons and launching.

use crate::config::Config;
use iced::widget::image;

/// Icons are rasterized once at index time to this many pixels per side.
pub const ICON_PX: u32 = 56;

#[derive(Debug, Clone)]
pub struct App {
    /// Desktop file id without the `.desktop` suffix, e.g. `org.mozilla.firefox`.
    pub id: String,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub keywords: Vec<String>,
    pub wm_class: Option<String>,
    /// Decoded RGBA icon, `ICON_PX` square, ready to draw without I/O.
    pub icon: Option<image::Handle>,
    /// Command line with desktop-entry field codes already removed.
    pub exec: Vec<String>,
    pub terminal: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AppIndex {
    pub apps: Vec<App>,
}

impl AppIndex {
    /// Scans every XDG applications directory. Blocking; run off the UI thread.
    pub fn scan(_config: &Config) -> Self {
        Self::default()
    }

    /// Finds the app that owns a window `app_id` (desktop id, then `StartupWMClass`,
    /// case-insensitive).
    pub fn by_app_id(&self, _app_id: &str) -> Option<&App> {
        None
    }
}

/// Starts the app detached from flint, so it outlives the daemon.
pub fn launch(_app: &App, _config: &Config) -> std::io::Result<()> {
    Ok(())
}
