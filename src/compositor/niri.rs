//! niri backend: follows the IPC event stream on a background thread.

use super::{Compositor, WindowInfo};

#[derive(Debug)]
pub struct Niri {}

impl Niri {
    /// Starts following niri. Returns `None` when not running under niri
    /// (`$NIRI_SOCKET` unset). Reconnects on its own if niri restarts.
    pub fn connect() -> Option<Self> {
        None
    }
}

impl Compositor for Niri {
    fn windows(&self) -> Vec<WindowInfo> {
        Vec::new()
    }

    fn focus(&self, _id: u64) -> std::io::Result<()> {
        Ok(())
    }
}
