mod apps;
mod compositor;
mod config;
mod history;
mod ipc;
mod results;
mod search;
mod theme;
mod ui;

use std::process::ExitCode;

const USAGE: &str = "\
Usage: flint <command>

  daemon   Run the launcher in the background (start this once per session)
  toggle   Show the launcher, or hide it when it is open
  show     Show the launcher
  hide     Hide the launcher
  quit     Stop the daemon";

fn main() -> ExitCode {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("daemon") => match ui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("flint: {e}");
                ExitCode::FAILURE
            }
        },
        Some(command) if ipc::Command::parse(command).is_some() => {
            let command = ipc::Command::parse(command).unwrap();
            match ipc::send(command) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("flint: daemon is not running ({e}); start it with `flint daemon`");
                    ExitCode::FAILURE
                }
            }
        }
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
