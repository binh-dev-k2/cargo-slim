use std::path::PathBuf;

use anyhow::Context;
use serde::Serialize;

use crate::cli::{StatusArgs, unix_now_secs};
use crate::config::Config;
use crate::paths::AppPaths;
use crate::registry::{Registry, RegistryEntry, TargetState, measure_target_dir};
use crate::safety::is_target_locked;
use crate::units::{format_byte_size, format_duration_secs};

#[derive(Debug, Serialize)]
struct StatusReportJson {
    managed_bytes: u64,
    max_size_bytes: u64,
    pinned_bytes: u64,
    total_reclaimed_bytes: u64,
    projects: Vec<ProjectStatusJson>,
}

#[derive(Debug, Serialize)]
struct ProjectStatusJson {
    target_dir: PathBuf,
    project_root: Option<PathBuf>,
    size_bytes: u64,
    last_used_at: u64,
    pinned: bool,
    state: &'static str,
    locked: bool,
    exists: bool,
}

pub(super) fn run_status(paths: &AppPaths, args: StatusArgs) -> anyhow::Result<()> {
    let cfg = Config::load_or_default(paths)?;
    let reg = Registry::load(paths)?;
    let now = unix_now_secs();
    let report = build_status_report(&reg, &cfg, now);

    if args.json {
        let json =
            serde_json::to_string_pretty(&report).context("failed to serialize status JSON")?;
        println!("{json}");
    } else {
        print_human_status(&report, now);
    }
    Ok(())
}

fn build_status_report(reg: &Registry, cfg: &Config, now: u64) -> StatusReportJson {
    let mut managed_bytes = 0u64;
    let mut pinned_bytes = 0u64;
    let mut projects = Vec::with_capacity(reg.entries.len());

    for entry in reg.entries.values() {
        let row = measure_entry(entry, cfg, now);
        if row.exists {
            if row.pinned {
                pinned_bytes = pinned_bytes.saturating_add(row.size_bytes);
            } else {
                managed_bytes = managed_bytes.saturating_add(row.size_bytes);
            }
        }
        projects.push(row);
    }

    projects.sort_by(|a, b| {
        b.last_used_at
            .cmp(&a.last_used_at)
            .then_with(|| a.target_dir.cmp(&b.target_dir))
    });

    StatusReportJson {
        managed_bytes,
        max_size_bytes: cfg.max_size_bytes,
        pinned_bytes,
        total_reclaimed_bytes: reg.total_reclaimed_bytes,
        projects,
    }
}

fn measure_entry(entry: &RegistryEntry, cfg: &Config, now: u64) -> ProjectStatusJson {
    let exists = entry.target_dir.exists();
    let size_bytes = if exists {
        measure_target_dir(&entry.target_dir).total_bytes
    } else {
        0
    };
    let locked = exists && is_target_locked(&entry.target_dir);
    let state = state_str(Registry::classify_state(entry, cfg, now, locked));

    ProjectStatusJson {
        target_dir: entry.target_dir.clone(),
        project_root: entry.project_root.clone(),
        size_bytes,
        last_used_at: entry.last_used_at,
        pinned: entry.pinned,
        state,
        locked,
        exists,
    }
}

fn state_str(state: TargetState) -> &'static str {
    match state {
        TargetState::Pinned => "pinned",
        TargetState::Active => "active",
        TargetState::Warm => "warm",
        TargetState::Cooling => "cooling",
        TargetState::Stale => "stale",
    }
}

fn print_human_status(report: &StatusReportJson, now: u64) {
    let bar = render_progress_bar(report.managed_bytes, report.max_size_bytes, 24);
    println!("{bar}");
    println!(
        "Managed: {} / {}",
        format_byte_size(report.managed_bytes),
        format_byte_size(report.max_size_bytes)
    );
    println!("Pinned: {}", format_byte_size(report.pinned_bytes));
    println!(
        "Lifetime reclaimed: {}",
        format_byte_size(report.total_reclaimed_bytes)
    );

    if report.projects.is_empty() {
        println!("\nNo managed target directories registered yet.");
        return;
    }

    println!("\n{:<9} {:>10} {:>8}  PATH", "STATE", "SIZE", "AGE");
    for proj in &report.projects {
        let state = if proj.exists { proj.state } else { "missing" };
        let age = format_duration_secs(now.saturating_sub(proj.last_used_at));
        let size = format_byte_size(proj.size_bytes);
        let display_path = proj.target_dir.display();
        println!("{state:<9} {size:>10} {age:>8}  {display_path}");
    }
}

fn render_progress_bar(used: u64, max: u64, width: usize) -> String {
    let pct = if max == 0 {
        if used == 0 { 0.0 } else { 100.0 }
    } else {
        (used as f64 / max as f64) * 100.0
    };
    let filled = if max == 0 {
        if used == 0 { 0 } else { width }
    } else {
        let ratio = (used as f64 / max as f64).clamp(0.0, 1.0);
        ((ratio * width as f64).round() as usize).min(width)
    };
    let empty = width.saturating_sub(filled);
    format!("[{}{}] {:.1}%", "#".repeat(filled), ".".repeat(empty), pct)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_bar_clamps_fill_and_shows_true_over_budget_percentage() {
        assert_eq!(
            render_progress_bar(200, 100, 24),
            "[########################] 200.0%"
        );
        assert_eq!(render_progress_bar(50, 100, 10), "[#####.....] 50.0%");
        assert_eq!(render_progress_bar(0, 0, 4), "[....] 0.0%");
    }
}
