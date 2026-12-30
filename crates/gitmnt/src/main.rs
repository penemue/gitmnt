//! gitmnt — mount a git repository as a read-only filesystem.
//!
//! `main` returns an [`ExitCode`] instead of calling `std::process::exit`, so
//! `run_mount` finishes explicit unmount, stops and joins the NFS TCP server,
//! and drops all RAII handles deterministically before process exit.

mod cli;
mod run;

use std::process::ExitCode;

fn main() -> ExitCode {
    let code = match cli::parse_args(std::env::args_os().skip(1)) {
        Ok(action) => execute(action),
        Err(err) => {
            eprint!("{}", err.render());
            2
        }
    };
    ExitCode::from(code)
}

fn execute(action: cli::CliAction) -> u8 {
    match action {
        cli::CliAction::Help(cli::HelpTopic::General) => {
            print!("{}", cli::general_help());
            0
        }
        cli::CliAction::Help(cli::HelpTopic::Unmount) => {
            print!("{}", cli::unmount_help());
            0
        }
        cli::CliAction::Version => {
            println!("{}", cli::version_line());
            0
        }
        cli::CliAction::Unmount(args) => match run::run_unmount(&args) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("gitmnt: {err}");
                1
            }
        },
        cli::CliAction::Mount(args) => match run::run_mount(&args) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("gitmnt: {err}");
                1
            }
        },
    }
}
