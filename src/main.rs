mod appearance;
mod apps;
mod capture;
mod caret;
mod clipboard;
mod compositor;
mod config;
mod extensions;
mod grid;
mod history;
mod ipc;
mod providers;
mod results;
mod screenshot;
mod search;
mod selector;
mod text;
mod theme;
mod typing;
mod ui;
mod usage;

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

const DMENU_USAGE: &str = "Usage: flint dmenu [-p|--prompt TEXT] [-i] [-l N] [--dmenu]";

const USAGE: &str = "\
Usage: flint <command>

  daemon   Run the launcher in the background (start this once per session)
  toggle   Show the launcher, or hide it when it is open
  show [mode]
           Show the launcher, optionally in a provider mode
  dmenu [-p|--prompt TEXT]
           Pick a line from stdin and print it to stdout
  hide     Hide the launcher
  quit     Stop the daemon
  screenshot region|window|screen
           Take a screenshot: pick an area, the focused window, or the focused output";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let line = args.join(" ");
    match args.first().map(String::as_str) {
        Some("daemon") => {
            limit_malloc_arenas();
            match ui::run() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("flint: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("dmenu") => match dmenu_prompt(&args[1..]) {
            Ok(prompt) => match run_dmenu(prompt) {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::FAILURE,
                Err(e) => {
                    eprintln!("flint dmenu: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(()) => {
                eprintln!("{DMENU_USAGE}");
                ExitCode::from(2)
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

fn limit_malloc_arenas() {
    #[cfg(target_env = "gnu")]
    {
        // Renderer threads are recreated on every show, and each new thread's arena retains freed memory.
        let _ = unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) };
    }
}

fn dmenu_prompt(args: &[String]) -> Result<Option<String>, ()> {
    let mut prompt = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--prompt" => prompt = Some(args.next().ok_or(())?.clone()),
            "-i" | "--dmenu" => {}
            "-l" => {
                args.next().ok_or(())?.parse::<u32>().map_err(|_| ())?;
            }
            _ => return Err(()),
        }
    }
    Ok(prompt)
}

fn run_dmenu(prompt: Option<String>) -> io::Result<bool> {
    let lines = io::stdin().lock().lines().collect::<io::Result<Vec<_>>>()?;
    if let Some(selection) = ipc::dmenu(ipc::DmenuRequest { lines, prompt })? {
        writeln!(io::stdout().lock(), "{selection}")?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmenu_parses_prompt_and_ignored_compatibility_flags() {
        let parse =
            |args: &[&str]| dmenu_prompt(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(parse(&[]), Ok(None));
        assert_eq!(
            parse(&["-p", "Pick a line"]),
            Ok(Some("Pick a line".into()))
        );
        assert_eq!(
            parse(&["--dmenu", "--prompt", "Pick", "-i", "-l", "10"]),
            Ok(Some("Pick".into()))
        );
        for invalid in [
            &["--unknown"][..],
            &["-p"],
            &["--prompt"],
            &["-l"],
            &["-l", "bogus"],
            &["positional"],
        ] {
            assert_eq!(parse(invalid), Err(()));
        }
    }
}
