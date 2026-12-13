//! Control socket: `flint toggle` and friends talk to the resident daemon over it.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use crate::screenshot::Kind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Toggle,
    Show,
    Hide,
    Quit,
    Screenshot(Kind),
}

impl Command {
    /// Parses a command line such as `toggle` or `screenshot region`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut words = s.split_whitespace();
        let command = match (words.next()?, words.next()) {
            ("toggle", None) => Self::Toggle,
            ("show", None) => Self::Show,
            ("hide", None) => Self::Hide,
            ("quit", None) => Self::Quit,
            ("screenshot", Some(kind)) => Self::Screenshot(Kind::parse(kind)?),
            _ => return None,
        };
        words.next().is_none().then_some(command)
    }

    fn line(self) -> String {
        match self {
            Self::Toggle => "toggle".into(),
            Self::Show => "show".into(),
            Self::Hide => "hide".into(),
            Self::Quit => "quit".into(),
            Self::Screenshot(kind) => format!("screenshot {}", kind.as_str()),
        }
    }
}

pub fn socket_path() -> PathBuf {
    match dirs::runtime_dir() {
        Some(dir) => dir.join("flint.sock"),
        // Shared directory: keep one socket per user.
        None => {
            let uid = unsafe { libc::getuid() };
            std::env::temp_dir().join(format!("flint-{uid}.sock"))
        }
    }
}

/// Sends a command to the running daemon.
pub fn send(command: Command) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket_path())?;
    writeln!(stream, "{}", command.line())
}

/// Binds the control socket, replacing a stale one left by a crashed daemon.
/// Fails with `AddrInUse` when another daemon is alive.
pub fn bind() -> io::Result<UnixListener> {
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        return Err(io::ErrorKind::AddrInUse.into());
    }
    let _ = std::fs::remove_file(&path);
    UnixListener::bind(path)
}

/// Blocks forever, calling `on_command` for every command received.
pub fn serve(listener: UnixListener, mut on_command: impl FnMut(Command)) {
    for stream in listener.incoming().flatten() {
        let mut line = String::new();
        if BufReader::new(stream).read_line(&mut line).is_ok()
            && let Some(command) = Command::parse(&line)
        {
            on_command(command);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_round_trip_and_reject_junk() {
        let mut all = vec![Command::Toggle, Command::Show, Command::Hide, Command::Quit];
        all.extend(Kind::ALL.map(Command::Screenshot));
        for command in all {
            assert_eq!(Command::parse(&command.line()), Some(command));
        }
        for junk in [
            "",
            "screenshot",
            "screenshot moon",
            "toggle now",
            "screenshot region x",
        ] {
            assert_eq!(Command::parse(junk), None, "{junk:?}");
        }
    }
}
