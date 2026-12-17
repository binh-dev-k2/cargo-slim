use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use walkdir::WalkDir;

use crate::gc::{GcAction, GcActionKind};
use crate::safety::{has_cargo_target_marker, is_target_locked, validate_target_dir};

pub(crate) fn measure_dir_bytes(path: &Path) -> u64 {
    WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|meta| meta.len())
        .sum()
}

pub(crate) fn dir_activity_mtime(dir: &Path) -> SystemTime {
    let max_file_mtime = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .filter_map(|meta| meta.modified().ok())
        .max();

    max_file_mtime
        .or_else(|| fs::symlink_metadata(dir).ok()?.modified().ok())
        .unwrap_or(UNIX_EPOCH)
}

pub(crate) fn discover_profile_dirs(target_dir: &Path) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    for child in read_non_symlink_subdirs(target_dir) {
        if is_profile_dir(&child) {
            profiles.push(child);
            continue;
        }
        let name = file_name_lossy(&child);
        if is_doc_or_ide_name(&name) || has_cargo_target_marker(&child) {
            continue;
        }
        for sub in read_non_symlink_subdirs(&child) {
            if is_profile_dir(&sub) {
                profiles.push(sub);
            }
        }
    }
    profiles.sort();
    profiles
}

pub(crate) fn discover_doc_or_ide_dirs(target_dir: &Path) -> Vec<PathBuf> {
    read_non_symlink_subdirs(target_dir)
        .into_iter()
        .filter(|dir| is_doc_or_ide_name(&file_name_lossy(dir)))
        .collect()
}

pub(crate) fn discover_incremental_dirs(target_dir: &Path) -> Vec<PathBuf> {
    discover_profile_dirs(target_dir)
        .into_iter()
        .map(|profile| profile.join("incremental"))
        .filter(|inc| is_non_symlink_dir(inc))
        .collect()
}

pub(crate) fn collect_stage1_actions(active_target: &Path) -> Vec<GcAction> {
    let Ok(canon_target) = validate_target_dir(active_target) else {
        return Vec::new();
    };
    if is_target_locked(&canon_target) {
        return Vec::new();
    }

    let mut actions = Vec::new();
    for inc_dir in discover_incremental_dirs(&canon_target) {
        for crate_dir in read_non_symlink_subdirs(&inc_dir) {
            collect_crate_sessions(&canon_target, &crate_dir, &mut actions);
        }
    }
    actions
}

fn collect_crate_sessions(target_dir: &Path, crate_dir: &Path, out: &mut Vec<GcAction>) {
    let mut completed: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for session_dir in read_non_symlink_subdirs(crate_dir) {
        let name = file_name_lossy(&session_dir);
        if name.ends_with("-working") {
            out.push(make_session_action(
                target_dir,
                session_dir,
                "abandoned working incremental session",
            ));
        } else if name.starts_with("s-") {
            completed.push((dir_activity_mtime(&session_dir), name, session_dir));
        }
    }

    completed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let prune_count = completed.len().saturating_sub(1);
    for (_, _, session_dir) in completed.into_iter().take(prune_count) {
        out.push(make_session_action(
            target_dir,
            session_dir,
            "superseded incremental session",
        ));
    }
}

fn make_session_action(target_dir: &Path, path: PathBuf, reason: &str) -> GcAction {
    let estimated_bytes = measure_dir_bytes(&path);
    GcAction {
        target_dir: target_dir.to_path_buf(),
        path,
        kind: GcActionKind::PruneIncrementalSession,
        estimated_bytes,
        reason: reason.to_owned(),
    }
}

fn read_non_symlink_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
        })
        .map(|entry| entry.path())
        .collect();
    subdirs.sort();
    subdirs
}

fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn is_profile_dir(dir: &Path) -> bool {
    let name = file_name_lossy(dir);
    matches!(name.as_str(), "debug" | "release")
        || is_non_symlink_dir(&dir.join("deps"))
        || is_non_symlink_dir(&dir.join("incremental"))
        || is_non_symlink_dir(&dir.join(".fingerprint"))
}

fn is_doc_or_ide_name(name: &str) -> bool {
    matches!(name, "doc" | "rust-analyzer" | "rls") || name.starts_with("flycheck")
}

fn file_name_lossy(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}
