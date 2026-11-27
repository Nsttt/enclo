//! The `enclo` binary. All of it is in the library, so the subcommands can be
//! tested without starting a process. See `cli.rs`.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    enclo_cli::cli::main(&args)
}
