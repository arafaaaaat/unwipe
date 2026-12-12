#![forbid(unsafe_code)]

use anyhow::Context;
use clap::Parser;

use unwipe::cli::Cli;
use unwipe::run_in;

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cwd = std::env::current_dir().context("failed to determine current directory")?;
    run_in(&cwd, cli)
}
