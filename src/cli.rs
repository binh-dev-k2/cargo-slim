use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};

mod doctor;
mod ops;
mod setup;
mod status;

#[derive(Debug, Parser)]
#[command(
    name = "cargo-slim",
    bin_name = "cargo-slim",
    version,
    about = "Automatic global Cargo target directory cache manager"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Install cargo-slim as Cargo's global rustc-wrapper
    Init(InitArgs),
    /// Remove cargo-slim from Cargo config and optionally purge state
    Uninstall(UninstallArgs),
    /// Show managed Cargo target directories and cache usage
    Status(StatusArgs),
    /// Run garbage collection on managed Cargo target directories
    Gc(GcArgs),
    /// Discover existing Cargo target directories under the given paths
    Scan(ScanArgs),
    /// Pin a project's target directory to exempt it from eviction
    Pin(PinArgs),
    /// Unpin a project's target directory
    Unpin(PinArgs),
    /// View or modify cargo-slim configuration
    Config(ConfigArgs),
    /// Check installation health and prune dead registry entries
    Doctor,
    /// Internal background janitor process
    #[command(hide = true)]
    Janitor(JanitorArgs),
}

#[derive(Debug, Args)]
struct InitArgs {
    #[arg(long, value_name = "SIZE")]
    max_size: Option<String>,
    #[arg(long, value_name = "DUR")]
    ttl: Option<String>,
    #[arg(long, value_name = "DIR")]
    scan: Vec<PathBuf>,
}

#[derive(Debug, Args)]
struct UninstallArgs {
    #[arg(long)]
    purge_state: bool,
}

#[derive(Debug, Args)]
struct StatusArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct GcArgs {
    #[arg(long)]
    dry_run: bool,
    #[arg(long, value_name = "SIZE")]
    max_size: Option<String>,
    #[arg(long, value_name = "DUR")]
    older_than: Option<String>,
    #[arg(long)]
    ignore_grace: bool,
}

#[derive(Debug, Args)]
struct ScanArgs {
    #[arg(required = true, value_name = "PATH")]
    paths: Vec<PathBuf>,
    #[arg(long, default_value_t = 6, value_name = "N")]
    max_depth: usize,
}

#[derive(Debug, Args)]
struct PinArgs {
    #[arg(value_name = "PATH")]
    path: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct ConfigArgs {
    #[command(subcommand)]
    action: Option<ConfigAction>,
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Show current effective configuration
    Show,
    /// Set a configuration key to a new value
    Set { key: String, value: String },
}

#[derive(Debug, Args)]
struct JanitorArgs {
    #[arg(long, value_name = "PATH")]
    target: PathBuf,
}

pub fn run_cli(args: Vec<OsString>) -> ExitCode {
    let cli = match Cli::try_parse_from(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            let code = if err.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
            let _ = err.print();
            return code;
        }
    };

    match dispatch(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("cargo-slim error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(command: Commands) -> anyhow::Result<()> {
    let paths = crate::paths::AppPaths::resolve()?;
    match command {
        Commands::Init(args) => setup::run_init(&paths, args),
        Commands::Uninstall(args) => setup::run_uninstall(&paths, args),
        Commands::Status(args) => status::run_status(&paths, args),
        Commands::Gc(args) => ops::run_gc(&paths, args),
        Commands::Scan(args) => ops::run_scan(&paths, args),
        Commands::Pin(args) => ops::run_pin(&paths, args, true),
        Commands::Unpin(args) => ops::run_pin(&paths, args, false),
        Commands::Config(args) => setup::run_config(&paths, args),
        Commands::Doctor => doctor::run_doctor(&paths),
        Commands::Janitor(args) => ops::run_janitor_cmd(&paths, args),
    }
}

pub(super) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let os_args = std::iter::once("cargo-slim")
            .chain(args.iter().copied())
            .map(OsString::from);
        Cli::try_parse_from(os_args)
    }

    #[test]
    fn parses_all_subcommands_and_flags() {
        assert!(parse(&["init", "--max-size", "5G", "--ttl", "7d", "--scan", "."]).is_ok());
        assert!(parse(&["uninstall", "--purge-state"]).is_ok());
        assert!(parse(&["status", "--json"]).is_ok());
        assert!(
            parse(&[
                "gc",
                "--dry-run",
                "--max-size",
                "1G",
                "--older-than",
                "3d",
                "--ignore-grace"
            ])
            .is_ok()
        );
        assert!(parse(&["scan", "/a", "/b", "--max-depth", "4"]).is_ok());
        assert!(parse(&["scan"]).is_err());
        assert!(parse(&["pin"]).is_ok());
        assert!(parse(&["unpin", "proj"]).is_ok());
        assert!(parse(&["config"]).is_ok());
        assert!(parse(&["config", "show"]).is_ok());
        assert!(parse(&["config", "set", "ttl", "7d"]).is_ok());
        assert!(parse(&["doctor"]).is_ok());
        assert!(parse(&["janitor", "--target", "target"]).is_ok());
    }

    #[test]
    fn run_cli_handles_help_cleanly() {
        let code = run_cli(vec![OsString::from("cargo-slim"), OsString::from("--help")]);
        assert_eq!(code, ExitCode::SUCCESS);
    }
}
