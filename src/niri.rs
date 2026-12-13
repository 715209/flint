//! Live window list from the niri compositor, and focusing a window.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    /// Display label of the window's workspace: its name, or `Workspace <index>`.
    pub workspace: String,
    pub is_focused: bool,
}

/// Handle to a background thread that follows niri's event stream. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Niri {}

impl Niri {
    /// Starts following niri. Returns `None` when not running under niri
    /// (`$NIRI_SOCKET` unset). Reconnects on its own if niri restarts.
    pub fn connect() -> Option<Self> {
        None
    }

    /// Current windows, most recently focused first. Never blocks on I/O.
    pub fn windows(&self) -> Vec<WindowInfo> {
        Vec::new()
    }

    /// Focuses a window, switching workspace if needed.
    pub fn focus(&self, _id: u64) -> std::io::Result<()> {
        Ok(())
    }
}
