use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::cli::doctor::find_on_path;
use crate::cli::{ConfigAction, ConfigArgs, InitArgs, UninstallArgs, unix_now_secs};
use crate::config::{
    Config, install_cargo_wrapper, is_slim_wrapper_value, uninstall_cargo_wrapper,
};
use crate::paths::{AppPaths, normalize_path};
use crate::registry::with_registry_lock;
use crate::scan::scan_roots;
use crate::units::{
    format_byte_size, format_duration_secs, parse_byte_size, parse_optional_duration_secs,
};

const DEFAULT_SCAN_DEPTH: usize = 6;

pub(super) fn run_init(paths: &AppPaths, args: InitArgs) -> anyhow::Result<()> {
    let mut cfg = Config::load_or_default(paths)?;
    if let Some(size) = args.max_size.as_deref() {
        cfg.max_size_bytes = parse_byte_size(size)?;
    }
    if let Some(ttl) = args.ttl.as_deref() {
        cfg.ttl_secs = parse_optional_duration_secs(ttl)?;
    }

    let (wrapper_value, used_abs_fallback) = resolve_wrapper_value()?;
    let init_res = install_cargo_wrapper(paths, &wrapper_value)?;
    if let Some(inner) = init_res.preserved_inner_wrapper.as_deref()
        && !is_slim_wrapper_value(inner)
    {
        cfg.inner_wrapper = Some(inner.to_owned());
    }
    cfg.save(paths)?;

    print_init_summary(
        paths,
        &cfg,
        &init_res.cargo_config_path,
        &wrapper_value,
        used_abs_fallback,
    );

    if !args.scan.is_empty() {
        run_init_scan(paths, &cfg, &args.scan)?;
    }
    Ok(())
}

fn run_init_scan(paths: &AppPaths, cfg: &Config, scan_dirs: &[PathBuf]) -> anyhow::Result<()> {
    let now = unix_now_secs();
    let summary = with_registry_lock(paths, |reg| {
        Ok(scan_roots(scan_dirs, DEFAULT_SCAN_DEPTH, reg, cfg, now))
    })?;
    println!(
        "Scanned {} root(s): {} new, {} updated ({} total)",
        summary.roots_scanned,
        summary.discovered_new,
        summary.updated_existing,
        format_byte_size(summary.total_bytes_found)
    );
    Ok(())
}

fn print_init_summary(
    paths: &AppPaths,
    cfg: &Config,
    cargo_config_path: &Path,
    wrapper_value: &str,
    used_abs_fallback: bool,
) {
    println!("Cargo config updated: {}", cargo_config_path.display());
    println!("  rustc-wrapper = \"{wrapper_value}\"");
    if let Some(inner) = cfg.inner_wrapper.as_deref() {
        println!("Preserved inner wrapper: {inner}");
    }
    println!(
        "Saved config: {} (max_size={}, ttl={})",
        paths.config_file().display(),
        format_byte_size(cfg.max_size_bytes),
        format_opt_duration(cfg.ttl_secs)
    );
    if used_abs_fallback {
        println!(
            "Warning: 'cargo-slim' was not found on PATH; wrote absolute executable path. \
             Add cargo-slim to PATH and re-run 'cargo-slim init' to make Cargo config portable."
        );
    }
    if paths.cargo_home.join("config").is_file() && paths.cargo_home.join("config.toml").is_file() {
        println!(
            "Warning: both 'config' and 'config.toml' exist in {}; Cargo uses extensionless 'config'.",
            paths.cargo_home.display()
        );
    }
}

pub(super) fn run_uninstall(paths: &AppPaths, args: UninstallArgs) -> anyhow::Result<()> {
    let cfg = Config::load_or_default(paths)?;
    let changed = uninstall_cargo_wrapper(paths, cfg.inner_wrapper.as_deref())?;
    if changed {
        match cfg.inner_wrapper.as_deref() {
            Some(inner) => println!(
                "Restored rustc-wrapper to \"{inner}\" in {}",
                paths.cargo_config_file().display()
            ),
            None => println!(
                "Removed cargo-slim rustc-wrapper from {}",
                paths.cargo_config_file().display()
            ),
        }
    } else {
        println!(
            "Cargo config ({}) did not have cargo-slim configured as rustc-wrapper",
            paths.cargo_config_file().display()
        );
    }

    if args.purge_state {
        let removed_cfg = remove_dir_if_exists(&paths.config_dir)?;
        let removed_state = remove_dir_if_exists(&paths.state_dir)?;
        println!(
            "Purged state directories (config_dir={}, state_dir={})",
            if removed_cfg { "removed" } else { "absent" },
            if removed_state { "removed" } else { "absent" }
        );
    }
    Ok(())
}

pub(super) fn run_config(paths: &AppPaths, args: ConfigArgs) -> anyhow::Result<()> {
    let mut cfg = Config::load_or_default(paths)?;
    match args.action.unwrap_or(ConfigAction::Show) {
        ConfigAction::Show => print_config(paths, &cfg),
        ConfigAction::Set { key, value } => {
            cfg.set_key(&key, &value)?;
            cfg.save(paths)?;
            println!(
                "Updated config key '{key}' in {}",
                paths.config_file().display()
            );
        }
    }
    Ok(())
}

fn print_config(paths: &AppPaths, cfg: &Config) {
    println!("Config file: {}", paths.config_file().display());
    println!("enabled = {}", cfg.enabled);
    println!("max_size = {}", format_byte_size(cfg.max_size_bytes));
    println!("ttl = {}", format_opt_duration(cfg.ttl_secs));
    println!(
        "incremental_ttl = {}",
        format_opt_duration(cfg.incremental_ttl_secs)
    );
    println!(
        "grace_period = {}",
        format_duration_secs(cfg.grace_period_secs)
    );
    println!("scan_grace = {}", format_duration_secs(cfg.scan_grace_secs));
    println!(
        "prune_old_incremental_sessions = {}",
        cfg.prune_old_incremental_sessions
    );
    println!("debounce_secs = {}", cfg.debounce_secs);
    println!(
        "inner_wrapper = {}",
        cfg.inner_wrapper.as_deref().unwrap_or("<none>")
    );
}

fn resolve_wrapper_value() -> anyhow::Result<(String, bool)> {
    if find_on_path("cargo-slim").is_some() {
        return Ok(("cargo-slim".to_owned(), false));
    }
    let exe = std::env::current_exe().context("failed to determine current executable path")?;
    let normalized = normalize_path(&exe);
    Ok((normalized.to_string_lossy().into_owned(), true))
}

fn remove_dir_if_exists(dir: &Path) -> anyhow::Result<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    fs::remove_dir_all(dir).with_context(|| format!("failed to remove {}", dir.display()))?;
    Ok(true)
}

fn format_opt_duration(secs: Option<u64>) -> String {
    match secs {
        Some(s) => format_duration_secs(s),
        None => "off".to_owned(),
    }
}
