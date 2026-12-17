use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::Config;
use crate::gc::discovery::{
    collect_stage1_actions, dir_activity_mtime, discover_doc_or_ide_dirs,
    discover_incremental_dirs, discover_profile_dirs, measure_dir_bytes,
};
use crate::gc::{GcAction, GcActionKind, GcOptions, GcPlan};
use crate::registry::{Registry, RegistryEntry, measure_target_dir};
use crate::safety::{is_target_locked, validate_target_dir};

#[derive(Debug, Clone)]
struct Candidate {
    target_dir: PathBuf,
    last_used_at: u64,
    total_bytes: u64,
}

#[derive(Default)]
struct PlanBuilder {
    actions: Vec<GcAction>,
    missing_targets: Vec<PathBuf>,
    measured_sizes: HashMap<PathBuf, u64>,
    managed_initial: HashMap<PathBuf, u64>,
    whole_deleted: HashSet<PathBuf>,
    managed_bytes_before: u64,
    pinned_bytes: u64,
}

impl PlanBuilder {
    fn managed_bytes_remaining(&self) -> u64 {
        let reclaimed: u64 = self
            .actions
            .iter()
            .filter(|a| self.managed_initial.contains_key(&a.target_dir))
            .map(|a| a.estimated_bytes)
            .sum();
        self.managed_bytes_before.saturating_sub(reclaimed)
    }

    fn is_covered(&self, target_dir: &Path, path: &Path) -> bool {
        self.whole_deleted.contains(target_dir)
            || self
                .actions
                .iter()
                .any(|a| a.target_dir == target_dir && path.starts_with(&a.path))
    }

    fn schedule_subdir(&mut self, action: GcAction) {
        if self.is_covered(&action.target_dir, &action.path) {
            return;
        }
        self.actions.retain(|existing| {
            !(existing.target_dir == action.target_dir && existing.path.starts_with(&action.path))
        });
        self.actions.push(action);
    }

    fn schedule_whole_target(&mut self, target_dir: PathBuf, total_bytes: u64, reason: &str) {
        if self.whole_deleted.contains(&target_dir) {
            return;
        }
        self.actions.retain(|a| a.target_dir != target_dir);
        self.whole_deleted.insert(target_dir.clone());
        self.actions.push(GcAction {
            target_dir: target_dir.clone(),
            path: target_dir,
            kind: GcActionKind::DeleteWholeTarget,
            estimated_bytes: total_bytes,
            reason: reason.to_owned(),
        });
    }

    fn finish(self) -> (GcPlan, HashMap<PathBuf, u64>) {
        let managed_bytes_after_est = self.managed_bytes_remaining();
        let plan = GcPlan {
            actions: self.actions,
            missing_targets: self.missing_targets,
            managed_bytes_before: self.managed_bytes_before,
            managed_bytes_after_est,
            pinned_bytes: self.pinned_bytes,
        };
        (plan, self.measured_sizes)
    }
}

pub(crate) fn build_gc_plan(
    registry: &Registry,
    cfg: &Config,
    opts: &GcOptions,
    now: u64,
) -> GcPlan {
    build_gc_plan_with_sizes(registry, cfg, opts, now).0
}

pub(crate) fn build_gc_plan_with_sizes(
    registry: &Registry,
    cfg: &Config,
    opts: &GcOptions,
    now: u64,
) -> (GcPlan, HashMap<PathBuf, u64>) {
    let mut builder = PlanBuilder::default();
    if cfg.prune_old_incremental_sessions
        && let Some(active) = opts.active_target.as_deref()
    {
        for action in collect_stage1_actions(active) {
            builder.schedule_subdir(action);
        }
    }

    let candidates = collect_candidates(registry, cfg, opts, now, &mut builder);
    apply_ttl_passes(&candidates, cfg, opts, now, &mut builder);

    let max_size = opts.max_size_override.unwrap_or(cfg.max_size_bytes);
    apply_budget_passes(&candidates, max_size, &mut builder);

    builder.finish()
}

fn collect_candidates(
    registry: &Registry,
    cfg: &Config,
    opts: &GcOptions,
    now: u64,
    builder: &mut PlanBuilder,
) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for entry in registry.entries.values() {
        if !entry.target_dir.exists() {
            builder.missing_targets.push(entry.target_dir.clone());
            continue;
        }
        let total_bytes = measure_target_dir(&entry.target_dir).total_bytes;
        builder
            .measured_sizes
            .insert(entry.target_dir.clone(), total_bytes);
        if entry.pinned {
            builder.pinned_bytes = builder.pinned_bytes.saturating_add(total_bytes);
            continue;
        }
        builder.managed_bytes_before = builder.managed_bytes_before.saturating_add(total_bytes);
        builder
            .managed_initial
            .insert(entry.target_dir.clone(), total_bytes);
        if is_evictable(entry, cfg, opts, now) {
            candidates.push(Candidate {
                target_dir: entry.target_dir.clone(),
                last_used_at: entry.last_used_at,
                total_bytes,
            });
        }
    }
    candidates.sort_by(|a, b| {
        a.last_used_at
            .cmp(&b.last_used_at)
            .then_with(|| a.target_dir.cmp(&b.target_dir))
    });
    candidates
}

fn is_evictable(entry: &RegistryEntry, cfg: &Config, opts: &GcOptions, now: u64) -> bool {
    if entry.pinned || validate_target_dir(&entry.target_dir).is_err() {
        return false;
    }
    if is_target_locked(&entry.target_dir) {
        return false;
    }
    if !opts.ignore_grace && now.saturating_sub(entry.last_used_at) <= cfg.grace_period_secs {
        return false;
    }
    if !opts.ignore_scan_grace && entry.scan_grace_until.is_some_and(|until| now < until) {
        return false;
    }
    true
}

fn apply_ttl_passes(
    candidates: &[Candidate],
    cfg: &Config,
    opts: &GcOptions,
    now: u64,
    builder: &mut PlanBuilder,
) {
    let effective_ttl = opts.older_than_override.unwrap_or(cfg.ttl_secs);
    for cand in candidates {
        let age = now.saturating_sub(cand.last_used_at);
        if effective_ttl.is_some_and(|ttl| age > ttl) {
            builder.schedule_whole_target(
                cand.target_dir.clone(),
                cand.total_bytes,
                "target exceeded TTL",
            );
        } else if cfg.incremental_ttl_secs.is_some_and(|inc| age > inc) {
            for inc_dir in discover_incremental_dirs(&cand.target_dir) {
                let estimated_bytes = measure_dir_bytes(&inc_dir);
                builder.schedule_subdir(GcAction {
                    target_dir: cand.target_dir.clone(),
                    path: inc_dir,
                    kind: GcActionKind::DeleteIncremental,
                    estimated_bytes,
                    reason: "incremental cache exceeded incremental_ttl".to_owned(),
                });
            }
        }
    }
}

fn apply_budget_passes(candidates: &[Candidate], max_size: u64, builder: &mut PlanBuilder) {
    if builder.managed_bytes_remaining() <= max_size {
        return;
    }
    run_subdir_pass(
        candidates,
        max_size,
        builder,
        GcActionKind::DeleteIncremental,
        "evicting incremental cache for global size budget",
        discover_incremental_dirs,
    );
    run_subdir_pass(
        candidates,
        max_size,
        builder,
        GcActionKind::DeleteDocOrIde,
        "evicting doc/IDE cache for global size budget",
        discover_doc_or_ide_dirs,
    );
    run_subdir_pass(
        candidates,
        max_size,
        builder,
        GcActionKind::DeleteOldProfile,
        "evicting older profile directory for global size budget",
        discover_older_profiles,
    );
    run_whole_target_pass(candidates, max_size, builder);
}

fn run_whole_target_pass(candidates: &[Candidate], max_size: u64, builder: &mut PlanBuilder) {
    for cand in candidates {
        if builder.managed_bytes_remaining() <= max_size {
            break;
        }
        if !builder.whole_deleted.contains(&cand.target_dir) {
            builder.schedule_whole_target(
                cand.target_dir.clone(),
                cand.total_bytes,
                "evicting whole target for global size budget",
            );
        }
    }
}

fn run_subdir_pass<F>(
    candidates: &[Candidate],
    max_size: u64,
    builder: &mut PlanBuilder,
    kind: GcActionKind,
    reason: &str,
    discover: F,
) where
    F: Fn(&Path) -> Vec<PathBuf>,
{
    for cand in candidates {
        if builder.managed_bytes_remaining() <= max_size {
            break;
        }
        if builder.whole_deleted.contains(&cand.target_dir) {
            continue;
        }
        for path in discover(&cand.target_dir) {
            if builder.managed_bytes_remaining() <= max_size {
                break;
            }
            if builder.is_covered(&cand.target_dir, &path) {
                continue;
            }
            let estimated_bytes = measure_dir_bytes(&path);
            builder.schedule_subdir(GcAction {
                target_dir: cand.target_dir.clone(),
                path,
                kind,
                estimated_bytes,
                reason: reason.to_owned(),
            });
        }
    }
}

fn discover_older_profiles(target_dir: &Path) -> Vec<PathBuf> {
    let mut profiles: Vec<(SystemTime, PathBuf)> = discover_profile_dirs(target_dir)
        .into_iter()
        .map(|dir| (dir_activity_mtime(&dir), dir))
        .collect();
    if profiles.len() <= 1 {
        return Vec::new();
    }
    profiles.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let delete_count = profiles.len().saturating_sub(1);
    profiles
        .into_iter()
        .take(delete_count)
        .map(|(_, dir)| dir)
        .collect()
}
