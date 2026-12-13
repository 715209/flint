//! Control socket: `flint toggle` and friends talk to the resident daemon over it.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Toggle,
    Show,
    Hide,
    Quit,
}

impl Command {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "toggle" => Self::Toggle,
            "show" => Self::Show,
            "hide" => Self::Hide,
            "quit" => Self::Quit,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Show => "show",
            Self::Hide => "hide",
            Self::Quit => "quit",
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
    writeln!(stream, "{}", command.as_str())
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
