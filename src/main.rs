use std::ffi::OsString;
use std::process::ExitCode;

use cargo_slim::cli::run_cli;
use cargo_slim::wrapper::{DispatchMode, classify_argv, run_wrapper};

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    match classify_argv(&argv) {
        DispatchMode::Wrapper { rustc, args } => run_wrapper(rustc, args),
        DispatchMode::Cli(cli_args) => run_cli(cli_args),
    }
}
