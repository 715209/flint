//! Control socket: `flint toggle` and friends talk to the resident daemon over it.

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};

use serde::{Deserialize, Serialize};

use crate::screenshot::Kind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Toggle,
    Show(Option<String>),
    Hide,
    Quit,
    Screenshot(Kind),
}

#[derive(Debug, Clone)]
pub enum Event {
    Command(Command),
    Dmenu(DmenuSession),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmenuRequest {
    pub lines: Vec<String>,
    pub prompt: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DmenuSession {
    pub request: Arc<DmenuRequest>,
    pub reply: mpsc::Sender<Option<String>>,
}

const DMENU_PREFIX: &str = "dmenu ";

impl Command {
    /// Parses a command line such as `toggle` or `show clipboard`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut words = s.split_whitespace();
        let first = words.next()?;
        let second = words.next();
        let command = match (first, second) {
            ("toggle", None) => Self::Toggle,
            ("show", mode) => Self::Show(mode.map(str::to_owned)),
            ("hide", None) => Self::Hide,
            ("quit", None) => Self::Quit,
            ("screenshot", Some(kind)) => Self::Screenshot(Kind::parse(kind)?),
            _ => return None,
        };
        words.next().is_none().then_some(command)
    }

    fn line(&self) -> String {
        match self {
            Self::Toggle => "toggle".into(),
            Self::Show(None) => "show".into(),
            Self::Show(Some(mode)) => format!("show {mode}"),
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

/// Sends one request and waits on the same connection for a JSON string or null.
pub fn dmenu(request: DmenuRequest) -> io::Result<Option<String>> {
    let stream = UnixStream::connect(socket_path())?;
    request_dmenu(stream, &request)
}

fn request_dmenu(mut stream: UnixStream, request: &DmenuRequest) -> io::Result<Option<String>> {
    stream.write_all(DMENU_PREFIX.as_bytes())?;
    write_frame(&mut stream, request)?;
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(serde_json::from_str(&line)?)
}

fn write_frame(stream: impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut stream = BufWriter::new(stream);
    serde_json::to_writer(&mut stream, value)?;
    stream.write_all(b"\n")?;
    stream.flush()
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

/// Blocks forever, calling `on_event` for every request received.
pub fn serve(listener: UnixListener, mut on_event: impl FnMut(Event)) {
    for stream in listener.incoming().flatten() {
        serve_connection(stream, &mut on_event);
    }
}

fn serve_connection(mut stream: UnixStream, on_event: &mut impl FnMut(Event)) {
    let mut line = String::new();
    if BufReader::new(&mut stream).read_line(&mut line).is_err() {
        return;
    }
    if let Some(json) = line.strip_prefix(DMENU_PREFIX) {
        let Ok(request) = serde_json::from_str(json) else {
            return;
        };
        let (reply, receiver) = mpsc::channel();
        on_event(Event::Dmenu(DmenuSession {
            request: Arc::new(request),
            reply,
        }));
        std::thread::spawn(move || {
            let _ = write_frame(stream, &receiver.recv().unwrap_or(None));
        });
    } else if let Some(command) = Command::parse(&line) {
        on_event(Event::Command(command));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmenu_requests_and_replies_round_trip() {
        for answer in [None, Some(""), Some("null"), Some("café\t\"雪\"")] {
            let (client, server) = UnixStream::pair().unwrap();
            let make_request = || DmenuRequest {
                lines: vec!["".into(), "café\t\"雪\"".into(), "null".into()],
                prompt: Some("Pick\na \"line\"".into()),
            };
            let responder = std::thread::spawn(move || {
                serve_connection(server, &mut |event| {
                    let Event::Dmenu(session) = event else {
                        panic!("expected a dmenu session");
                    };
                    assert_eq!(*session.request, make_request());
                    session.reply.send(answer.map(str::to_owned)).unwrap();
                });
            });
            assert_eq!(
                request_dmenu(client, &make_request()).unwrap().as_deref(),
                answer
            );
            responder.join().unwrap();
        }
    }

    #[test]
    fn commands_round_trip_and_reject_junk() {
        let mut all = vec![
            Command::Toggle,
            Command::Show(None),
            Command::Show(Some("clipboard".into())),
            Command::Hide,
            Command::Quit,
        ];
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
            "show a b",
        ] {
            assert_eq!(Command::parse(junk), None, "{junk:?}");
        }
        assert_eq!(Command::parse("show"), Some(Command::Show(None)));
        assert_eq!(
            Command::parse("show clipboard"),
            Some(Command::Show(Some("clipboard".into())))
        );
    }
}
