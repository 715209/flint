//! Sends keys to the window that gets the keyboard back once the launcher is gone, through
//! `wtype` (the compositor's virtual keyboard).

use std::process::{Command, Stdio};
use std::time::Duration;

/// Long enough for the launcher to close and the window under it to take the keyboard.
const HANDOVER: Duration = Duration::from_millis(200);

/// Types `text` into the focused window after the launcher has closed.
pub fn type_text(text: String) {
    if !text.is_empty() {
        send(vec!["--".into(), text]);
    }
}

/// Presses Ctrl+V in the focused window after the launcher has closed.
pub fn paste() {
    send(["-M", "ctrl", "v", "-m", "ctrl"].map(String::from).to_vec());
}

fn send(args: Vec<String>) {
    std::thread::spawn(move || {
        std::thread::sleep(HANDOVER);
        let status = Command::new("wtype")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status();
        match status {
            Ok(status) if status.success() => {}
            Ok(status) => eprintln!("flint: wtype failed: {status}"),
            Err(e) => eprintln!("flint: cannot run wtype: {e}"),
        }
    });
}
