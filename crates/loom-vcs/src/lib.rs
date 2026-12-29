//! The `loom-vcs` command line: parsing, the JSON envelope, the closed rules and their exit codes, and every
//! command's table. The binary is a thin `main` over [`run`].

pub mod cli;
pub mod commands;
pub mod facts;

use std::process::ExitCode;

pub use self::cli::{Env, Printed, run};

/// Runs the process's command line and prints the reply.
pub fn main() -> ExitCode {
    let printed = cli::run_os(&commands::registry(), std::env::args_os().skip(1).collect(), &cli::Env::from_process());
    print!("{}", printed.stdout);
    eprint!("{}", printed.stderr);
    ExitCode::from(printed.code)
}
