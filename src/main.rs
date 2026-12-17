use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use cargo_slim::janitor::run_janitor;
use cargo_slim::paths::AppPaths;
use cargo_slim::wrapper::{DispatchMode, classify_argv, run_wrapper};

const DEFAULT_SETTLE_SECS: u64 = 3;
const DEFAULT_LOCK_WAIT_TIMEOUT_SECS: u64 = 120;

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    match classify_argv(&argv) {
        DispatchMode::Wrapper { rustc, args } => run_wrapper(rustc, args),
        DispatchMode::Cli(cli_args) => run_cli_stub(&cli_args),
    }
}

fn run_cli_stub(cli_args: &[OsString]) -> ExitCode {
    if cli_args.get(1).and_then(|s| s.to_str()) == Some("janitor")
        && cli_args.get(2).and_then(|s| s.to_str()) == Some("--target")
        && let Some(target) = cli_args.get(3)
    {
        return match AppPaths::resolve().and_then(|paths| {
            run_janitor(
                &paths,
                Path::new(target),
                DEFAULT_SETTLE_SECS,
                DEFAULT_LOCK_WAIT_TIMEOUT_SECS,
            )
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("cargo-slim janitor error: {err:#}");
                ExitCode::FAILURE
            }
        };
    }

    eprintln!("cargo-slim CLI not wired yet");
    ExitCode::FAILURE
}
