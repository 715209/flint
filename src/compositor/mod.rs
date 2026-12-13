//! Compositor integration. Everything compositor-specific lives behind [`Compositor`], so the
//! UI and search never name niri (or, later, Hyprland) directly.

mod niri;

use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    /// Compositor-specific id, only meaningful to the backend that produced it.
    pub id: u64,
    pub title: String,
    pub app_id: String,
    /// Display label of the window's workspace: its name, or `Workspace <index>`.
    pub workspace: String,
    pub is_focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    /// Compositor-specific id, only meaningful to the backend that produced it.
    pub id: u64,
    /// Its name, or `Workspace <index>`.
    pub label: String,
    /// Name of the output it is on, if any.
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    /// As `wl_output` reports it, e.g. `DP-1`.
    pub name: String,
    /// Make and model.
    pub description: String,
}

/// A window state that is switched on and off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowState {
    Fullscreen,
    Maximized,
    Floating,
}

pub trait Compositor: Send + Sync {
    /// Current windows, most recently focused first. Must not block on I/O: backends keep
    /// the list current from a background thread.
    fn windows(&self) -> Vec<WindowInfo>;

    /// Focuses a window, switching workspace if needed.
    fn focus(&self, id: u64) -> std::io::Result<()>;

    /// Asks a window to close.
    fn close(&self, id: u64) -> std::io::Result<()>;

    /// Workspaces a window can be moved to, in display order. May ask the compositor.
    fn workspaces(&self) -> Vec<WorkspaceInfo>;

    /// Moves a window to a workspace from [`Compositor::workspaces`].
    fn move_to_workspace(&self, window: u64, workspace: u64) -> std::io::Result<()>;

    /// Outputs a window can be moved to, by name. May ask the compositor.
    fn outputs(&self) -> Vec<OutputInfo>;

    /// Moves a window to an output from [`Compositor::outputs`].
    fn move_to_output(&self, window: u64, output: &str) -> std::io::Result<()>;

    /// Switches a window state on, or off when it is on.
    fn toggle(&self, window: u64, state: WindowState) -> std::io::Result<()>;

    /// Name of the output that has focus, as `wl_output` reports it.
    fn focused_output(&self) -> Option<String>;

    /// Takes a screenshot of a window, to the clipboard and the compositor's screenshot
    /// folder.
    fn screenshot_window(&self, id: u64) -> std::io::Result<()>;
}

/// Picks the backend for the running compositor, or `None` when it is unsupported
/// (the launcher then only lists apps).
pub fn detect() -> Option<Arc<dyn Compositor>> {
    niri::Niri::connect().map(|c| Arc::new(c) as Arc<dyn Compositor>)
}
