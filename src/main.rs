#![forbid(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;

use unwipe::cli::Cli;
use unwipe::error::UnwipeError;
use unwipe::run_in;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: failed to determine current directory: {err}");
            return ExitCode::from(1);
        }
    };

    match run_in(&cwd, cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if let Some(UnwipeError::HookBlocked { code, reason }) =
                err.downcast_ref::<UnwipeError>()
            {
                eprintln!("{reason}");
                return ExitCode::from(*code);
            }
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}
