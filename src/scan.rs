use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::config::Config;
use crate::paths::normalize_path;
use crate::registry::{Registry, RegistryEntry, measure_target_dir};
use crate::safety::validate_cargo_target_for_scan;

const IGNORED_DIRS: &[&str] = &["node_modules"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScanSummary {
    pub roots_scanned: usize,
    pub discovered_new: usize,
    pub updated_existing: usize,
    pub total_bytes_found: u64,
}

pub fn scan_roots(
    roots: &[PathBuf],
    max_depth: usize,
    registry: &mut Registry,
    cfg: &Config,
    now: u64,
) -> ScanSummary {
    let mut summary = ScanSummary::default();
    let mut seen = HashSet::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        summary.roots_scanned += 1;
        scan_single_root(root, max_depth, registry, cfg, now, &mut seen, &mut summary);
    }
    summary
}

fn scan_single_root(
    root: &Path,
    max_depth: usize,
    registry: &mut Registry,
    cfg: &Config,
    now: u64,
    seen: &mut HashSet<PathBuf>,
    summary: &mut ScanSummary,
) {
    let mut it = WalkDir::new(root)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter();
    while let Some(res) = it.next() {
        let Ok(entry) = res else {
            continue;
        };
        let ft = entry.file_type();
        if ft.is_symlink() {
            if ft.is_dir() {
                it.skip_current_dir();
            }
            continue;
        }
        if !ft.is_dir() {
            continue;
        }
        if entry.depth() > 0 && is_ignored_dir(entry.file_name()) {
            it.skip_current_dir();
            continue;
        }
        if let Some(canon_target) = validate_cargo_target_for_scan(entry.path()) {
            it.skip_current_dir();
            if seen.insert(canon_target.clone()) {
                record_discovered_target(canon_target, registry, cfg, now, summary);
            }
        }
    }
}

fn is_ignored_dir(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.starts_with('.') || IGNORED_DIRS.contains(&s))
}

fn record_discovered_target(
    canon_target: PathBuf,
    registry: &mut Registry,
    cfg: &Config,
    now: u64,
    summary: &mut ScanSummary,
) {
    let measurement = measure_target_dir(&canon_target);
    let project_root = canon_target
        .parent()
        .filter(|p| p.join("Cargo.toml").is_file())
        .map(normalize_path);

    if let Some(existing) = registry.entries.get_mut(&canon_target) {
        existing.cached_size_bytes = measurement.total_bytes;
        existing.last_used_at = existing
            .last_used_at
            .max(measurement.max_mtime_secs.unwrap_or(0));
        if project_root.is_some() {
            existing.project_root = project_root;
        }
        summary.updated_existing += 1;
    } else {
        registry.entries.insert(
            canon_target.clone(),
            RegistryEntry {
                target_dir: canon_target,
                project_root,
                last_used_at: measurement.max_mtime_secs.unwrap_or(now),
                cached_size_bytes: measurement.total_bytes,
                pinned: false,
                scan_grace_until: Some(now.saturating_add(cfg.scan_grace_secs)),
            },
        );
        summary.discovered_new += 1;
    }
    summary.total_bytes_found = summary
        .total_bytes_found
        .saturating_add(measurement.total_bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tempfile::tempdir;

    use crate::paths::canonical_key;
    use crate::registry::RegistryEntry;

    const VALID_CACHEDIR_TAG: &str =
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag.\n";

    fn write_cachedir_tag(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("CACHEDIR.TAG"), VALID_CACHEDIR_TAG).unwrap();
    }

    fn write_file_with_mtime(path: &Path, bytes: &[u8], mtime_secs: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
        let ts = UNIX_EPOCH + Duration::from_secs(mtime_secs);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(ts)
            .unwrap();
    }

    #[cfg(unix)]
    fn try_create_dir_symlink(link: &Path, target: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn try_create_dir_symlink(link: &Path, target: &Path) -> bool {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => true,
            Err(err)
                if err.kind() == std::io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(1314) =>
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                    .is_ok_and(|out| out.status.success())
            }
            Err(err) => panic!("unexpected symlink error: {err}"),
        }
    }

    #[test]
    fn scan_discovers_outer_targets_infers_mtime_sets_24h_grace_and_skips_nested_and_git() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("workspace");
        fs::create_dir_all(&ws).unwrap();

        let real_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let now = real_now + 100_000;
        let inferred_mtime = real_now + 10_000;

        // bad_proj: Cargo.toml + CACHEDIR.TAG in the same directory -> must be rejected.
        let bad_proj = ws.join("bad_proj");
        write_cachedir_tag(&bad_proj);
        write_file_with_mtime(
            &bad_proj.join("Cargo.toml"),
            b"[package]\nname = \"bad\"\n",
            inferred_mtime,
        );

        // proj_a: valid target/ with nested target/rust-analyzer/ -> counts as 1 entry.
        let proj_a = ws.join("proj_a");
        fs::create_dir_all(&proj_a).unwrap();
        fs::write(proj_a.join("Cargo.toml"), "[package]\nname = \"proj_a\"\n").unwrap();
        let target_a = proj_a.join("target");
        write_cachedir_tag(&target_a);
        let ra_target = target_a.join("rust-analyzer");
        write_cachedir_tag(&ra_target);
        write_file_with_mtime(
            &target_a.join("debug").join("deps").join("a.rlib"),
            &vec![1u8; 400],
            inferred_mtime - 200,
        );
        write_file_with_mtime(
            &ra_target.join("debug").join("ra.rlib"),
            &vec![2u8; 250],
            inferred_mtime,
        );
        // Keep CACHEDIR.TAG timestamps from overshadowing inferred_mtime.
        for tag in [
            target_a.join("CACHEDIR.TAG"),
            ra_target.join("CACHEDIR.TAG"),
        ] {
            fs::File::options()
                .write(true)
                .open(tag)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(inferred_mtime - 500))
                .unwrap();
        }

        // proj_b/.git/target -> skipped because .git is pruned.
        let git_target = ws.join("proj_b").join(".git").join("target");
        write_cachedir_tag(&git_target);
        write_file_with_mtime(&git_target.join("ignored.bin"), &[9u8; 100], inferred_mtime);

        // node_modules and .venv -> skipped.
        let nm_target = ws.join("node_modules").join("pkg").join("target");
        write_cachedir_tag(&nm_target);
        let venv_target = ws.join(".venv").join("pkg").join("target");
        write_cachedir_tag(&venv_target);

        // Symlink to valid target outside workspace -> skipped.
        let external_target = dir.path().join("external").join("target");
        write_cachedir_tag(&external_target);
        let symlink_in_ws = ws.join("linked_target");
        let _ = try_create_dir_symlink(&symlink_in_ws, &external_target);

        let missing_root = dir.path().join("does_not_exist");
        let file_root = dir.path().join("plain_file.txt");
        fs::write(&file_root, b"hello").unwrap();

        let mut registry = Registry::default();
        let cfg = Config::default();
        let summary = scan_roots(
            &[missing_root, file_root, ws.clone()],
            6,
            &mut registry,
            &cfg,
            now,
        );

        assert_eq!(summary.roots_scanned, 1);
        assert_eq!(summary.discovered_new, 1);
        assert_eq!(summary.updated_existing, 0);
        assert_eq!(registry.entries.len(), 1);

        let expected_key = canonical_key(&target_a).unwrap();
        let expected_root = canonical_key(&proj_a).unwrap();
        let entry = registry.entries.get(&expected_key).unwrap();
        assert_eq!(entry.target_dir, expected_key);
        assert_eq!(entry.project_root.as_ref(), Some(&expected_root));
        assert!(!entry.pinned);
        assert_eq!(entry.scan_grace_until, Some(now + 24 * 3_600));
        assert_eq!(entry.last_used_at, inferred_mtime);
        assert!(entry.cached_size_bytes >= 650);
        assert_eq!(summary.total_bytes_found, entry.cached_size_bytes);
    }

    #[test]
    fn scan_updates_existing_entry_preserving_pin_and_newer_timestamp() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let real_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let now = real_now + 100_000;

        // Target 1: pinned, existing timestamp older than disk mtime -> timestamp advances, pin & grace preserved.
        let proj1 = ws.join("proj1");
        let target1 = proj1.join("target");
        write_cachedir_tag(&target1);
        fs::create_dir_all(&proj1).unwrap();
        fs::write(proj1.join("Cargo.toml"), "[package]\nname = \"p1\"\n").unwrap();
        let newer_mtime = real_now + 10_000;
        write_file_with_mtime(
            &target1.join("debug").join("p1.rlib"),
            &[3u8; 512],
            newer_mtime,
        );
        let key1 = canonical_key(&target1).unwrap();

        // Target 2: unpinned, existing timestamp newer than disk mtime -> timestamp must NOT regress, grace preserved.
        let proj2 = ws.join("proj2");
        let target2 = proj2.join("target");
        write_cachedir_tag(&target2);
        let older_mtime = real_now.saturating_sub(20_000);
        write_file_with_mtime(
            &target2.join("debug").join("p2.rlib"),
            &[4u8; 256],
            older_mtime,
        );
        fs::File::options()
            .write(true)
            .open(target2.join("CACHEDIR.TAG"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(older_mtime))
            .unwrap();
        let key2 = canonical_key(&target2).unwrap();

        let existing_newer_ts = real_now + 50_000;
        let mut registry = Registry::default();
        registry.entries.insert(
            key1.clone(),
            RegistryEntry {
                target_dir: key1.clone(),
                project_root: None,
                last_used_at: real_now.saturating_sub(5_000),
                cached_size_bytes: 10,
                pinned: true,
                scan_grace_until: Some(now + 123),
            },
        );
        registry.entries.insert(
            key2.clone(),
            RegistryEntry {
                target_dir: key2.clone(),
                project_root: None,
                last_used_at: existing_newer_ts,
                cached_size_bytes: 9_999,
                pinned: false,
                scan_grace_until: None,
            },
        );

        let cfg = Config::default();
        let summary = scan_roots(&[ws], 6, &mut registry, &cfg, now);

        assert_eq!(summary.roots_scanned, 1);
        assert_eq!(summary.discovered_new, 0);
        assert_eq!(summary.updated_existing, 2);

        let e1 = registry.entries.get(&key1).unwrap();
        assert!(e1.pinned);
        assert_eq!(e1.scan_grace_until, Some(now + 123));
        assert_eq!(e1.last_used_at, newer_mtime);
        assert!(e1.cached_size_bytes >= 512);
        assert_eq!(e1.project_root, Some(canonical_key(&proj1).unwrap()));

        let e2 = registry.entries.get(&key2).unwrap();
        assert!(!e2.pinned);
        assert_eq!(e2.scan_grace_until, None);
        assert_eq!(e2.last_used_at, existing_newer_ts);
        assert!(e2.cached_size_bytes >= 256);
        assert_eq!(e2.project_root, None);
        assert_eq!(
            summary.total_bytes_found,
            e1.cached_size_bytes + e2.cached_size_bytes
        );
    }

    #[test]
    fn scan_ignores_non_cargo_cachedir_tag_directories_and_hidden_dirs() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();

        // Non-Cargo hidden cache with 43-byte Bryan Ford signature only
        let pytest_cache = ws.join(".pytest_cache");
        fs::create_dir_all(&pytest_cache).unwrap();
        fs::write(
            pytest_cache.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();

        // Non-Cargo visible directory with generic CACHEDIR.TAG
        let custom_cache = ws.join("custom_cache");
        write_cachedir_tag(&custom_cache);

        // Genuine Cargo target #1: real_proj/target/CACHEDIR.TAG
        let real_proj = ws.join("real_proj");
        fs::create_dir_all(&real_proj).unwrap();
        fs::write(real_proj.join("Cargo.toml"), "[package]\nname = \"real\"\n").unwrap();
        let real_target = real_proj.join("target");
        write_cachedir_tag(&real_target);

        // Genuine Cargo target #2: custom target dir with .rustc_info.json
        let real_custom = ws.join("real_custom_dir");
        fs::create_dir_all(&real_custom).unwrap();
        fs::write(real_custom.join(".rustc_info.json"), "{}").unwrap();

        let mut registry = Registry::default();
        let cfg = Config::default();
        let summary = scan_roots(&[ws], 6, &mut registry, &cfg, 100_000);

        assert_eq!(summary.discovered_new, 2);
        assert_eq!(registry.entries.len(), 2);
        assert!(
            registry
                .entries
                .contains_key(&canonical_key(&real_target).unwrap())
        );
        assert!(
            registry
                .entries
                .contains_key(&canonical_key(&real_custom).unwrap())
        );
        assert!(
            !registry
                .entries
                .contains_key(&canonical_key(&pytest_cache).unwrap())
        );
        assert!(
            !registry
                .entries
                .contains_key(&canonical_key(&custom_cache).unwrap())
        );

        // Depth-0 root with generic CACHEDIR.TAG must NOT be registered as a target,
        // while a non-target-named dir whose CACHEDIR.TAG mentions Cargo IS registered.
        let root_with_generic_tag = dir.path().join("generic_root");
        write_cachedir_tag(&root_with_generic_tag);
        let cargo_named_tag_dir = root_with_generic_tag.join("cargo_custom_out");
        fs::create_dir_all(&cargo_named_tag_dir).unwrap();
        fs::write(
            cargo_named_tag_dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by Cargo.\n",
        )
        .unwrap();

        let mut reg2 = Registry::default();
        let sum2 = scan_roots(
            std::slice::from_ref(&root_with_generic_tag),
            6,
            &mut reg2,
            &cfg,
            100_000,
        );
        assert_eq!(sum2.discovered_new, 1);
        assert!(
            reg2.entries
                .contains_key(&canonical_key(&cargo_named_tag_dir).unwrap())
        );
        assert!(
            !reg2
                .entries
                .contains_key(&canonical_key(&root_with_generic_tag).unwrap())
        );
    }

    #[test]
    fn scan_deduplicates_overlapping_roots_in_summary() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("workspace").join("app");
        let target = proj.join("target");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        write_cachedir_tag(&target);
        fs::write(target.join("artifact.bin"), vec![1u8; 512]).unwrap();

        let mut reg = Registry::default();
        let cfg = Config::default();
        let summary = scan_roots(
            &[dir.path().join("workspace"), proj],
            6,
            &mut reg,
            &cfg,
            100,
        );
        assert_eq!(summary.roots_scanned, 2);
        assert_eq!(summary.discovered_new, 1);
        assert_eq!(summary.updated_existing, 0);
        let key = canonical_key(&target).unwrap();
        assert_eq!(
            summary.total_bytes_found,
            reg.entries[&key].cached_size_bytes
        );
    }
}
