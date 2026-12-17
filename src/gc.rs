use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::registry::{Registry, measure_target_dir};
use crate::safety::{SafetyError, safe_remove_subdir, safe_remove_whole_target};

mod discovery;
mod planner;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcOptions {
    pub max_size_override: Option<u64>,
    pub older_than_override: Option<Option<u64>>,
    pub ignore_grace: bool,
    pub ignore_scan_grace: bool,
    pub active_target: Option<PathBuf>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GcActionKind {
    PruneIncrementalSession,
    DeleteIncremental,
    DeleteDocOrIde,
    DeleteOldProfile,
    DeleteWholeTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcAction {
    pub target_dir: PathBuf,
    pub path: PathBuf,
    pub kind: GcActionKind,
    pub estimated_bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPlan {
    pub actions: Vec<GcAction>,
    pub missing_targets: Vec<PathBuf>,
    pub managed_bytes_before: u64,
    pub managed_bytes_after_est: u64,
    pub pinned_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub actions_executed: usize,
    pub actions_skipped_locked: usize,
    pub bytes_reclaimed: u64,
    pub plan: GcPlan,
}

pub fn plan_gc(registry: &Registry, cfg: &Config, opts: &GcOptions, now: u64) -> GcPlan {
    planner::build_gc_plan(registry, cfg, opts, now)
}

pub fn execute_gc(registry: &mut Registry, cfg: &Config, opts: &GcOptions, now: u64) -> GcReport {
    let (plan, measured_sizes) = planner::build_gc_plan_with_sizes(registry, cfg, opts, now);
    if opts.dry_run {
        return GcReport {
            actions_executed: 0,
            actions_skipped_locked: 0,
            bytes_reclaimed: 0,
            plan,
        };
    }

    for missing in &plan.missing_targets {
        registry.entries.remove(missing);
    }

    let stats = execute_plan_actions(registry, &plan.actions);
    refresh_surviving_entries(
        registry,
        &measured_sizes,
        &stats.modified_targets,
        &stats.deleted_targets,
    );
    registry.total_reclaimed_bytes = registry
        .total_reclaimed_bytes
        .saturating_add(stats.bytes_reclaimed);
    registry.last_gc_at = Some(now);

    GcReport {
        actions_executed: stats.actions_executed,
        actions_skipped_locked: stats.actions_skipped_locked,
        bytes_reclaimed: stats.bytes_reclaimed,
        plan,
    }
}

#[derive(Default)]
struct ExecStats {
    actions_executed: usize,
    actions_skipped_locked: usize,
    bytes_reclaimed: u64,
    modified_targets: HashSet<PathBuf>,
    deleted_targets: HashSet<PathBuf>,
}

fn execute_plan_actions(registry: &mut Registry, actions: &[GcAction]) -> ExecStats {
    let mut stats = ExecStats::default();
    for action in actions {
        if stats.deleted_targets.contains(&action.target_dir) {
            continue;
        }
        match run_action(action) {
            Ok(reclaimed) => {
                stats.actions_executed += 1;
                stats.bytes_reclaimed = stats.bytes_reclaimed.saturating_add(reclaimed);
                if action.kind == GcActionKind::DeleteWholeTarget {
                    stats.deleted_targets.insert(action.target_dir.clone());
                    registry.entries.remove(&action.target_dir);
                } else {
                    stats.modified_targets.insert(action.target_dir.clone());
                }
            }
            Err(SafetyError::TargetLocked) => stats.actions_skipped_locked += 1,
            Err(_) => {
                if action.target_dir.exists() {
                    stats.modified_targets.insert(action.target_dir.clone());
                } else {
                    stats.deleted_targets.insert(action.target_dir.clone());
                    registry.entries.remove(&action.target_dir);
                }
            }
        }
    }
    stats
}

fn run_action(action: &GcAction) -> Result<u64, SafetyError> {
    match action.kind {
        GcActionKind::DeleteWholeTarget => safe_remove_whole_target(&action.target_dir),
        GcActionKind::PruneIncrementalSession
        | GcActionKind::DeleteIncremental
        | GcActionKind::DeleteDocOrIde
        | GcActionKind::DeleteOldProfile => safe_remove_subdir(&action.target_dir, &action.path),
    }
}

fn refresh_surviving_entries(
    registry: &mut Registry,
    measured_sizes: &HashMap<PathBuf, u64>,
    modified_targets: &HashSet<PathBuf>,
    deleted_targets: &HashSet<PathBuf>,
) {
    for (target, &size) in measured_sizes {
        if !deleted_targets.contains(target)
            && !modified_targets.contains(target)
            && let Some(entry) = registry.entries.get_mut(target)
        {
            entry.cached_size_bytes = size;
        }
    }
    for target in modified_targets {
        if !deleted_targets.contains(target)
            && let Some(entry) = registry.entries.get_mut(target)
        {
            entry.cached_size_bytes = measure_target_dir(target).total_bytes;
        }
    }
}
