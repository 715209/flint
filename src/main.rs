mod apps;
mod capture;
mod clipboard;
mod compositor;
mod config;
mod extensions;
mod history;
mod ipc;
mod providers;
mod results;
mod screenshot;
mod search;
mod selector;
mod theme;
mod ui;

use std::process::ExitCode;

const USAGE: &str = "\
Usage: flint <command>

  daemon   Run the launcher in the background (start this once per session)
  toggle   Show the launcher, or hide it when it is open
  show [mode]
           Show the launcher, optionally in a provider mode
  hide     Hide the launcher
  quit     Stop the daemon
  screenshot region|window|screen
           Take a screenshot: pick an area, the focused window, or the focused output";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let line = args.join(" ");
    match args.first().map(String::as_str) {
        Some("daemon") => match ui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("flint: {e}");
                ExitCode::FAILURE
            }
        },
        Some(_) if ipc::Command::parse(&line).is_some() => {
            let command = ipc::Command::parse(&line).unwrap();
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
