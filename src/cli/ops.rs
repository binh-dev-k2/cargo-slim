use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::cli::{GcArgs, JanitorArgs, PinArgs, ScanArgs, unix_now_secs};
use crate::config::Config;
use crate::gc::{GcActionKind, GcOptions, GcPlan, execute_gc, plan_gc};
use crate::janitor::run_janitor;
use crate::paths::AppPaths;
use crate::registry::{Registry, with_registry_lock};
use crate::safety::{find_outer_target_dir, validate_target_dir};
use crate::scan::scan_roots;
use crate::units::{format_byte_size, parse_byte_size, parse_optional_duration_secs};

const JANITOR_SETTLE_SECS: u64 = 3;
const JANITOR_LOCK_WAIT_TIMEOUT_SECS: u64 = 120;

pub(super) fn run_gc(paths: &AppPaths, args: GcArgs) -> anyhow::Result<()> {
    let cfg = Config::load_or_default(paths)?;
    let max_size_override = args.max_size.as_deref().map(parse_byte_size).transpose()?;
    let older_than_override = args
        .older_than
        .as_deref()
        .map(parse_optional_duration_secs)
        .transpose()?;
    let opts = GcOptions {
        max_size_override,
        older_than_override,
        ignore_grace: args.ignore_grace,
        ignore_scan_grace: true,
        active_target: None,
        dry_run: args.dry_run,
    };
    let now = unix_now_secs();

    if args.dry_run {
        let reg = Registry::load(paths)?;
        let plan = plan_gc(&reg, &cfg, &opts, now);
        print_plan_actions(&plan);
        print_dry_run_summary(&plan);
        return Ok(());
    }

    let report = with_registry_lock(paths, |reg| Ok(execute_gc(reg, &cfg, &opts, now)))?;
    print_plan_actions(&report.plan);
    let managed_after = report
        .plan
        .managed_bytes_before
        .saturating_sub(report.bytes_reclaimed);
    println!(
        "GC complete: {} executed, {} skipped (locked), reclaimed {}, managed {} -> {}, pinned {}",
        report.actions_executed,
        report.actions_skipped_locked,
        format_byte_size(report.bytes_reclaimed),
        format_byte_size(report.plan.managed_bytes_before),
        format_byte_size(managed_after),
        format_byte_size(report.plan.pinned_bytes),
    );
    Ok(())
}

fn print_plan_actions(plan: &GcPlan) {
    for action in &plan.actions {
        println!(
            "  [{:<11}] {:>10}  {}  ({})",
            action_label(action.kind),
            format_byte_size(action.estimated_bytes),
            action.path.display(),
            action.reason
        );
    }
}

fn print_dry_run_summary(plan: &GcPlan) {
    let est_reclaim: u64 = plan.actions.iter().map(|a| a.estimated_bytes).sum();
    println!(
        "Dry run: {} action(s) planned, estimated reclaim {}, managed {} -> {}, pinned {}",
        plan.actions.len(),
        format_byte_size(est_reclaim),
        format_byte_size(plan.managed_bytes_before),
        format_byte_size(plan.managed_bytes_after_est),
        format_byte_size(plan.pinned_bytes),
    );
}

fn action_label(kind: GcActionKind) -> &'static str {
    match kind {
        GcActionKind::PruneIncrementalSession => "inc-session",
        GcActionKind::DeleteIncremental => "incremental",
        GcActionKind::DeleteDocOrIde => "doc-or-ide",
        GcActionKind::DeleteOldProfile => "old-profile",
        GcActionKind::DeleteWholeTarget => "whole-target",
    }
}

pub(super) fn run_scan(paths: &AppPaths, args: ScanArgs) -> anyhow::Result<()> {
    let valid_roots = filter_valid_scan_roots(&args.paths)?;
    let cfg = Config::load_or_default(paths)?;
    let now = unix_now_secs();
    let summary = with_registry_lock(paths, |reg| {
        Ok(scan_roots(&valid_roots, args.max_depth, reg, &cfg, now))
    })?;
    println!(
        "Scanned {} root(s): {} discovered, {} updated ({} total)",
        summary.roots_scanned,
        summary.discovered_new,
        summary.updated_existing,
        format_byte_size(summary.total_bytes_found)
    );
    Ok(())
}

fn filter_valid_scan_roots(roots: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let mut valid_roots = Vec::with_capacity(roots.len());
    for root in roots {
        if root.is_dir() {
            valid_roots.push(root.clone());
        } else {
            eprintln!(
                "cargo-slim: warning: skipping scan root {} (not an existing directory)",
                root.display()
            );
        }
    }
    if valid_roots.is_empty() {
        bail!("no valid scan root directories provided");
    }
    Ok(valid_roots)
}

pub(super) fn run_pin(paths: &AppPaths, args: PinArgs, pinned: bool) -> anyhow::Result<()> {
    let raw = match args.path {
        Some(p) => p,
        None => std::env::current_dir().context("failed to determine current working directory")?,
    };
    let target = resolve_target_arg(&raw)?;
    let now = unix_now_secs();
    let updated = with_registry_lock(paths, |reg| Ok(reg.set_pinned(&target, pinned, now)))?;
    if !updated {
        bail!(
            "target is not registered in cargo-slim: {}",
            target.display()
        );
    }
    let verb = if pinned { "Pinned" } else { "Unpinned" };
    println!("{verb}: {}", target.display());
    Ok(())
}

fn resolve_target_arg(raw: &Path) -> anyhow::Result<PathBuf> {
    let abs = std::path::absolute(raw).unwrap_or_else(|_| raw.to_path_buf());
    if let Some(outer) = find_outer_target_dir(&abs) {
        return Ok(outer);
    }
    if let Ok(valid) = validate_target_dir(&abs) {
        return Ok(valid);
    }
    for ancestor in abs.ancestors() {
        if ancestor.join("Cargo.toml").is_file() {
            let candidate = ancestor.join("target");
            if let Ok(valid) = validate_target_dir(&candidate) {
                return Ok(valid);
            }
        }
    }
    bail!(
        "could not locate a valid Cargo target directory at or above {}",
        raw.display()
    )
}

pub(super) fn run_janitor_cmd(paths: &AppPaths, args: JanitorArgs) -> anyhow::Result<()> {
    run_janitor(
        paths,
        &args.target,
        JANITOR_SETTLE_SECS,
        JANITOR_LOCK_WAIT_TIMEOUT_SECS,
    )
}
