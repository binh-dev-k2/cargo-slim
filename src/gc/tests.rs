use super::*;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tempfile::tempdir;

use crate::paths::canonical_key;
use crate::registry::RegistryEntry;

const VALID_CACHEDIR_TAG: &str =
    "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag.\n";

fn create_target_dir(root: &Path, name: &str) -> PathBuf {
    let target = root.join(name).join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("CACHEDIR.TAG"), VALID_CACHEDIR_TAG).unwrap();
    canonical_key(&target).unwrap()
}

fn write_file_with_mtime(path: &Path, size: usize, mtime: SystemTime) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, vec![b'x'; size]).unwrap();
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

fn make_session(crate_hash_dir: &Path, name: &str, bytes: usize, mtime: SystemTime) -> PathBuf {
    let session = crate_hash_dir.join(name);
    fs::create_dir_all(&session).unwrap();
    let payload = session.join("dep-graph.bin");
    write_file_with_mtime(&payload, bytes, mtime);
    #[cfg(unix)]
    if let Ok(dir_file) = File::open(&session) {
        let _ = dir_file.set_modified(mtime);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        if let Ok(dir_file) = OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&session)
        {
            let _ = dir_file.set_modified(mtime);
        }
    }
    session
}

fn make_entry(target_dir: PathBuf, last_used_at: u64) -> RegistryEntry {
    RegistryEntry {
        target_dir,
        project_root: None,
        last_used_at,
        cached_size_bytes: 0,
        pinned: false,
        scan_grace_until: None,
    }
}

#[test]
fn stage1_keeps_newest_completed_incremental_session_and_prunes_older_and_working() {
    let dir = tempdir().unwrap();
    let target = create_target_dir(dir.path(), "active_proj");
    let now = SystemTime::now();
    let t_old = now - Duration::from_secs(3_600);
    let t_mid = now - Duration::from_secs(1_800);
    let t_new = now - Duration::from_secs(60);

    // Standard debug profile
    let debug_crate = target.join("debug").join("incremental").join("app-abc123");
    let old_sess = make_session(&debug_crate, "s-100-aaa", 400, t_old);
    let new_sess = make_session(&debug_crate, "s-200-bbb", 500, t_new);
    let working_sess = make_session(&debug_crate, "s-300-ccc-working", 300, t_new);
    let lock_file = debug_crate.join("s-100-aaa.lock");
    fs::write(&lock_file, b"").unwrap();

    // Target-triple custom profile (with .fingerprint marker)
    let triple_profile = target.join("x86_64-unknown-linux-gnu").join("custom");
    fs::create_dir_all(triple_profile.join(".fingerprint")).unwrap();
    let triple_crate = triple_profile.join("incremental").join("lib-xyz789");
    let tie_a = make_session(&triple_crate, "s-500-aaa", 250, t_mid);
    let tie_b = make_session(&triple_crate, "s-500-bbb", 250, t_mid);

    let mut reg = Registry::default();
    reg.touch(target.clone(), 10_000);
    let cfg = Config::default();
    let opts = GcOptions {
        active_target: Some(target.clone()),
        ..GcOptions::default()
    };

    let plan = plan_gc(&reg, &cfg, &opts, 10_010);
    let pruned_paths: Vec<&Path> = plan
        .actions
        .iter()
        .filter(|a| a.kind == GcActionKind::PruneIncrementalSession)
        .map(|a| a.path.as_path())
        .collect();

    assert_eq!(pruned_paths.len(), 3);
    assert!(pruned_paths.contains(&old_sess.as_path()));
    assert!(pruned_paths.contains(&working_sess.as_path()));
    assert!(pruned_paths.contains(&tie_a.as_path()));
    assert!(!pruned_paths.contains(&new_sess.as_path()));
    assert!(!pruned_paths.contains(&tie_b.as_path()));
    assert!(!pruned_paths.contains(&lock_file.as_path()));

    let report = execute_gc(&mut reg, &cfg, &opts, 10_010);
    assert_eq!(report.actions_executed, 3);
    assert_eq!(report.bytes_reclaimed, 400 + 300 + 250);
    assert!(!old_sess.exists());
    assert!(!working_sess.exists());
    assert!(!tie_a.exists());
    assert!(new_sess.exists());
    assert!(tie_b.exists());
    assert!(lock_file.exists());

    // Disabled config skips Stage 1
    let mut disabled_cfg = cfg;
    disabled_cfg.prune_old_incremental_sessions = false;
    let plan_disabled = plan_gc(&reg, &disabled_cfg, &opts, 10_020);
    assert!(plan_disabled.actions.is_empty());
}

#[test]
fn stage2_excludes_pinned_from_managed_budget_and_applies_four_pass_lru() {
    let dir = tempdir().unwrap();
    let now_ts = 100_000;
    let mtime_old = SystemTime::now() - Duration::from_secs(7_200);
    let mtime_new = SystemTime::now() - Duration::from_secs(600);

    // Pinned project: 5000 bytes (must be excluded from managed budget and never evicted)
    let pinned_target = create_target_dir(dir.path(), "pinned_proj");
    write_file_with_mtime(
        &pinned_target.join("debug").join("deps").join("p.rlib"),
        5000,
        mtime_old,
    );

    // Missing project: should be collected into missing_targets and removed on execute_gc
    let missing_target = dir.path().join("ghost").join("target");

    // Oldest unpinned target: t1 (last_used_at = 1000)
    // Has:
    // - debug/incremental: 300 bytes (Pass 1)
    // - doc/: 200 bytes, rust-analyzer/: 200 bytes, flycheck0/: 100 bytes (Pass 2)
    // - debug/ (older mtime) deps: 400 bytes, release/ (newer mtime) deps: 400 bytes (Pass 3 deletes debug/)
    // Total t1 bytes = 300 + 200 + 200 + 100 + 400 + 400 = 1600 (+ CACHEDIR.TAG len)
    let t1 = create_target_dir(dir.path(), "t1_oldest");
    write_file_with_mtime(
        &t1.join("debug")
            .join("incremental")
            .join("c1")
            .join("s-1")
            .join("a.bin"),
        300,
        mtime_old,
    );
    write_file_with_mtime(
        &t1.join("debug").join("deps").join("lib.rlib"),
        400,
        mtime_old,
    );
    write_file_with_mtime(
        &t1.join("release").join("deps").join("lib.rlib"),
        400,
        mtime_new,
    );
    write_file_with_mtime(&t1.join("doc").join("index.html"), 200, mtime_old);
    write_file_with_mtime(&t1.join("rust-analyzer").join("ra.bin"), 200, mtime_old);
    write_file_with_mtime(&t1.join("flycheck0").join("fc.bin"), 100, mtime_old);

    // Newer unpinned target: t2 (last_used_at = 5000)
    // Has debug/incremental: 300 bytes, debug/deps: 500 bytes
    let t2 = create_target_dir(dir.path(), "t2_newer");
    write_file_with_mtime(
        &t2.join("debug")
            .join("incremental")
            .join("c2")
            .join("s-1")
            .join("b.bin"),
        300,
        mtime_old,
    );
    write_file_with_mtime(
        &t2.join("debug").join("deps").join("lib2.rlib"),
        500,
        mtime_new,
    );

    let mut reg = Registry::default();
    let mut e_pin = make_entry(pinned_target.clone(), 500);
    e_pin.pinned = true;
    reg.entries.insert(pinned_target.clone(), e_pin);
    reg.entries.insert(
        missing_target.clone(),
        make_entry(missing_target.clone(), 100),
    );
    reg.entries
        .insert(t1.clone(), make_entry(t1.clone(), 1_000));
    reg.entries
        .insert(t2.clone(), make_entry(t2.clone(), 5_000));

    let tag_len = VALID_CACHEDIR_TAG.len() as u64;
    // t1 total = 1600 + tag_len, t2 total = 800 + tag_len.
    // Set budget = 700 + tag_len so Pass 1 (300+300=600), Pass 2 (200+200+100=500),
    // Pass 3 (deletes t1/debug -> net 400 after incremental already gone),
    // and Pass 4 (deletes whole t1 -> remaining release 400 + tag_len) are needed,
    // leaving t2's release/deps (500 + tag_len <= 700 + tag_len) intact!
    let cfg = Config {
        max_size_bytes: 700 + tag_len,
        ttl_secs: None,
        incremental_ttl_secs: None,
        grace_period_secs: 60,
        ..Config::default()
    };
    let opts = GcOptions::default();

    let plan = plan_gc(&reg, &cfg, &opts, now_ts);
    assert_eq!(plan.missing_targets, vec![missing_target.clone()]);
    assert!(plan.pinned_bytes >= 5000);
    assert_eq!(plan.managed_bytes_before, 1600 + tag_len + 800 + tag_len);
    assert!(plan.managed_bytes_after_est <= cfg.max_size_bytes);

    // t1 should be consolidated to DeleteWholeTarget (no redundant subdir actions for t1)
    let t1_actions: Vec<_> = plan.actions.iter().filter(|a| a.target_dir == t1).collect();
    assert_eq!(t1_actions.len(), 1);
    assert_eq!(t1_actions[0].kind, GcActionKind::DeleteWholeTarget);

    // t2 should have Pass 1 DeleteIncremental only (Pass 4 stopped after t1 brought managed <= budget)
    let t2_actions: Vec<_> = plan.actions.iter().filter(|a| a.target_dir == t2).collect();
    assert_eq!(t2_actions.len(), 1);
    assert_eq!(t2_actions[0].kind, GcActionKind::DeleteIncremental);

    // Pinned project must have zero actions
    assert!(!plan.actions.iter().any(|a| a.target_dir == pinned_target));

    let report = execute_gc(&mut reg, &cfg, &opts, now_ts);
    assert!(!t1.exists());
    assert!(t2.exists());
    assert!(!t2.join("debug").join("incremental").exists());
    assert!(t2.join("debug").join("deps").join("lib2.rlib").exists());
    assert!(pinned_target.exists());
    assert!(!reg.entries.contains_key(&missing_target));
    assert!(!reg.entries.contains_key(&t1));
    assert_eq!(
        reg.entries.get(&t2).unwrap().cached_size_bytes,
        500 + tag_len
    );
    assert_eq!(reg.last_gc_at, Some(now_ts));
    assert_eq!(reg.total_reclaimed_bytes, report.bytes_reclaimed);
    assert!(report.bytes_reclaimed >= 1600 + 300);
}

#[test]
fn stage2_respects_grace_period_and_scan_grace_until() {
    let dir = tempdir().unwrap();
    let now_ts = 50_000;
    let mtime = SystemTime::now() - Duration::from_secs(600);

    let within_grace = create_target_dir(dir.path(), "within_grace");
    write_file_with_mtime(
        &within_grace.join("debug").join("deps").join("a.rlib"),
        1000,
        mtime,
    );

    let scan_graced = create_target_dir(dir.path(), "scan_graced");
    write_file_with_mtime(
        &scan_graced.join("debug").join("deps").join("b.rlib"),
        1000,
        mtime,
    );

    let scan_expired = create_target_dir(dir.path(), "scan_expired");
    write_file_with_mtime(
        &scan_expired.join("debug").join("deps").join("c.rlib"),
        1000,
        mtime,
    );

    let mut reg = Registry::default();
    reg.entries.insert(
        within_grace.clone(),
        make_entry(within_grace.clone(), now_ts - 3_600),
    );
    let mut e_scan = make_entry(scan_graced.clone(), now_ts - 10_000);
    e_scan.scan_grace_until = Some(now_ts + 500);
    reg.entries.insert(scan_graced.clone(), e_scan);
    let mut e_exp = make_entry(scan_expired.clone(), now_ts - 10_000);
    e_exp.scan_grace_until = Some(now_ts);
    reg.entries.insert(scan_expired.clone(), e_exp);

    let cfg = Config {
        max_size_bytes: 0,
        ttl_secs: None,
        incremental_ttl_secs: None,
        grace_period_secs: 3_600,
        ..Config::default()
    };

    // Background janitor (ignore_grace=false, ignore_scan_grace=false): only scan_expired is evicted
    let bg_plan = plan_gc(&reg, &cfg, &GcOptions::default(), now_ts);
    assert!(!bg_plan.actions.iter().any(|a| a.target_dir == within_grace));
    assert!(!bg_plan.actions.iter().any(|a| a.target_dir == scan_graced));
    assert!(bg_plan.actions.iter().any(|a| a.target_dir == scan_expired));

    // Manual GC (ignore_scan_grace=true, ignore_grace=false): scan_graced IS evicted, within_grace still protected
    let manual_opts = GcOptions {
        ignore_scan_grace: true,
        ..GcOptions::default()
    };
    let manual_plan = plan_gc(&reg, &cfg, &manual_opts, now_ts);
    assert!(
        !manual_plan
            .actions
            .iter()
            .any(|a| a.target_dir == within_grace)
    );
    assert!(
        manual_plan
            .actions
            .iter()
            .any(|a| a.target_dir == scan_graced)
    );
    assert!(
        manual_plan
            .actions
            .iter()
            .any(|a| a.target_dir == scan_expired)
    );

    // Force ignore_grace=true: within_grace IS also evicted
    let force_opts = GcOptions {
        ignore_grace: true,
        ignore_scan_grace: true,
        ..GcOptions::default()
    };
    let force_plan = plan_gc(&reg, &cfg, &force_opts, now_ts);
    assert!(
        force_plan
            .actions
            .iter()
            .any(|a| a.target_dir == within_grace)
    );
}

#[test]
fn stage2_skips_targets_with_active_nested_lock() {
    let dir = tempdir().unwrap();
    let now_ts = 100_000;
    let mtime = SystemTime::now() - Duration::from_secs(600);

    let locked_target = create_target_dir(dir.path(), "locked_proj");
    let nested_dir = locked_target.join("rust-analyzer");
    fs::create_dir_all(&nested_dir).unwrap();
    let nested_lock = nested_dir.join(".cargo-lock");
    fs::write(&nested_lock, b"").unwrap();
    write_file_with_mtime(
        &locked_target.join("debug").join("deps").join("a.rlib"),
        2000,
        mtime,
    );

    let lock_handle = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&nested_lock)
        .unwrap();
    lock_handle.try_lock().unwrap();

    let mut reg = Registry::default();
    reg.entries
        .insert(locked_target.clone(), make_entry(locked_target.clone(), 0));

    let cfg = Config {
        max_size_bytes: 0,
        ttl_secs: Some(60),
        ..Config::default()
    };

    // Locked during planning -> zero actions
    let plan = plan_gc(&reg, &cfg, &GcOptions::default(), now_ts);
    assert!(plan.actions.is_empty());

    drop(lock_handle);

    // Unlocked -> planned for deletion
    let unlocked_plan = plan_gc(&reg, &cfg, &GcOptions::default(), now_ts);
    assert_eq!(unlocked_plan.actions.len(), 1);
    assert_eq!(
        unlocked_plan.actions[0].kind,
        GcActionKind::DeleteWholeTarget
    );
}

#[test]
fn stage2_ttl_and_incremental_ttl_and_dry_run_leaves_disk_untouched() {
    let dir = tempdir().unwrap();
    let now_ts = 200_000;
    let mtime = SystemTime::now() - Duration::from_secs(600);

    // Stale target (> ttl_secs)
    let stale_target = create_target_dir(dir.path(), "stale_proj");
    write_file_with_mtime(
        &stale_target.join("debug").join("deps").join("a.rlib"),
        500,
        mtime,
    );

    // Cooling target (> incremental_ttl_secs, <= ttl_secs)
    let cooling_target = create_target_dir(dir.path(), "cooling_proj");
    write_file_with_mtime(
        &cooling_target
            .join("debug")
            .join("incremental")
            .join("c")
            .join("s-1")
            .join("x.bin"),
        400,
        mtime,
    );
    write_file_with_mtime(
        &cooling_target.join("debug").join("deps").join("b.rlib"),
        500,
        mtime,
    );

    let mut reg = Registry::default();
    reg.entries.insert(
        stale_target.clone(),
        make_entry(stale_target.clone(), now_ts - 20_000),
    );
    reg.entries.insert(
        cooling_target.clone(),
        make_entry(cooling_target.clone(), now_ts - 5_000),
    );

    // Huge max_size_bytes so size budget does NOT trigger; only TTL & incremental_ttl drive eviction.
    let cfg = Config {
        max_size_bytes: 100 * 1024 * 1024,
        ttl_secs: Some(14_400),
        incremental_ttl_secs: Some(3_600),
        grace_period_secs: 60,
        ..Config::default()
    };

    let dry_opts = GcOptions {
        dry_run: true,
        ..GcOptions::default()
    };
    let dry_report = execute_gc(&mut reg, &cfg, &dry_opts, now_ts);
    assert_eq!(dry_report.actions_executed, 0);
    assert_eq!(dry_report.bytes_reclaimed, 0);
    assert_eq!(dry_report.plan.actions.len(), 2);
    assert!(
        dry_report
            .plan
            .actions
            .iter()
            .any(|a| a.target_dir == stale_target && a.kind == GcActionKind::DeleteWholeTarget)
    );
    assert!(
        dry_report
            .plan
            .actions
            .iter()
            .any(|a| a.target_dir == cooling_target && a.kind == GcActionKind::DeleteIncremental)
    );
    assert!(stale_target.exists());
    assert!(cooling_target.join("debug").join("incremental").exists());
    assert_eq!(reg.last_gc_at, None);
    assert_eq!(reg.total_reclaimed_bytes, 0);
    assert_eq!(reg.entries.len(), 2);

    // Override older_than_override = Some(Some(4_000)) causes cooling_target (age 5_000) to DeleteWholeTarget too
    let override_opts = GcOptions {
        older_than_override: Some(Some(4_000)),
        dry_run: false,
        ..GcOptions::default()
    };
    let live_report = execute_gc(&mut reg, &cfg, &override_opts, now_ts);
    assert_eq!(live_report.actions_executed, 2);
    assert!(!stale_target.exists());
    assert!(!cooling_target.exists());
    assert!(reg.entries.is_empty());
    assert_eq!(reg.last_gc_at, Some(now_ts));
}

#[test]
fn stage1_and_stage2_do_not_double_count_and_honor_max_size_override() {
    let dir = tempdir().unwrap();
    let now_ts = 100_000;
    let t_old = SystemTime::now() - Duration::from_secs(3_600);
    let t_new = SystemTime::now() - Duration::from_secs(60);

    let target = create_target_dir(dir.path(), "combined_proj");
    let crate_inc = target.join("debug").join("incremental").join("c1");
    make_session(&crate_inc, "s-100-old", 300, t_old);
    make_session(&crate_inc, "s-200-new", 400, t_new);
    write_file_with_mtime(
        &target.join("debug").join("deps").join("a.rlib"),
        500,
        t_new,
    );

    let mut reg = Registry::default();
    reg.entries
        .insert(target.clone(), make_entry(target.clone(), now_ts - 5_000));

    let tag_len = VALID_CACHEDIR_TAG.len() as u64;
    let total = 300 + 400 + 500 + tag_len;
    let cfg = Config {
        max_size_bytes: total + 1000,
        ttl_secs: None,
        incremental_ttl_secs: None,
        grace_period_secs: 60,
        ..Config::default()
    };

    // max_size_override leaves Stage 1 sufficient (total - 300 == 900 + tag_len)
    let stage1_only_opts = GcOptions {
        active_target: Some(target.clone()),
        max_size_override: Some(900 + tag_len),
        ..GcOptions::default()
    };
    let p1 = plan_gc(&reg, &cfg, &stage1_only_opts, now_ts);
    assert_eq!(p1.managed_bytes_before, total);
    assert_eq!(p1.managed_bytes_after_est, 900 + tag_len);
    assert_eq!(p1.actions.len(), 1);
    assert_eq!(p1.actions[0].kind, GcActionKind::PruneIncrementalSession);

    // Tighter max_size_override triggers Pass 1 DeleteIncremental, superseding Stage 1 without double-counting
    let pass1_opts = GcOptions {
        active_target: Some(target.clone()),
        max_size_override: Some(500 + tag_len),
        ..GcOptions::default()
    };
    let p2 = plan_gc(&reg, &cfg, &pass1_opts, now_ts);
    assert_eq!(p2.managed_bytes_before, total);
    assert_eq!(p2.managed_bytes_after_est, 500 + tag_len);
    assert_eq!(p2.actions.len(), 1);
    assert_eq!(p2.actions[0].kind, GcActionKind::DeleteIncremental);
    assert_eq!(p2.actions[0].estimated_bytes, 700);
}

#[test]
fn older_than_override_some_none_disables_configured_ttl() {
    let dir = tempdir().unwrap();
    let now_ts = 10_000_000;
    let mtime = SystemTime::now() - Duration::from_secs(600);

    let old_target = create_target_dir(dir.path(), "old_under_budget");
    write_file_with_mtime(
        &old_target.join("debug").join("deps").join("lib.rlib"),
        1024,
        mtime,
    );

    let mut reg = Registry::default();
    reg.entries.insert(
        old_target.clone(),
        make_entry(old_target.clone(), now_ts - 30 * 86_400),
    );

    let cfg = Config {
        max_size_bytes: 100 * 1024 * 1024,
        ttl_secs: Some(14 * 86_400),
        incremental_ttl_secs: None,
        grace_period_secs: 60,
        ..Config::default()
    };

    // Without override, 30d-old target exceeds 14d TTL and is planned for deletion.
    let default_plan = plan_gc(&reg, &cfg, &GcOptions::default(), now_ts);
    assert_eq!(default_plan.actions.len(), 1);

    // With older_than_override = Some(None) ("off" / "0"), TTL is disabled and target survives.
    let off_opts = GcOptions {
        older_than_override: Some(None),
        ..GcOptions::default()
    };
    let off_plan = plan_gc(&reg, &cfg, &off_opts, now_ts);
    assert!(
        off_plan.actions.is_empty(),
        "expected Some(None) to disable cfg.ttl_secs, got: {:?}",
        off_plan.actions
    );
}

#[test]
fn execute_plan_actions_handles_non_lock_errors_by_refreshing_or_pruning() {
    let dir = tempdir().unwrap();
    let existing = create_target_dir(dir.path(), "existing_proj");
    write_file_with_mtime(
        &existing.join("debug").join("deps").join("a.rlib"),
        1024,
        SystemTime::now() - Duration::from_secs(600),
    );
    let vanished = dir.path().join("vanished_proj").join("target");

    let mut reg = Registry::default();
    let mut e_existing = make_entry(existing.clone(), 100);
    e_existing.cached_size_bytes = 999_999;
    reg.entries.insert(existing.clone(), e_existing);
    reg.entries
        .insert(vanished.clone(), make_entry(vanished.clone(), 100));

    let actions = vec![
        GcAction {
            target_dir: existing.clone(),
            path: existing.join("nonexistent_subdir"),
            kind: GcActionKind::DeleteDocOrIde,
            estimated_bytes: 100,
            reason: "test missing subdir error".to_owned(),
        },
        GcAction {
            target_dir: vanished.clone(),
            path: vanished.clone(),
            kind: GcActionKind::DeleteWholeTarget,
            estimated_bytes: 100,
            reason: "test vanished target error".to_owned(),
        },
    ];

    let stats = execute_plan_actions(&mut reg, &actions);
    let measured = std::collections::HashMap::new();
    refresh_surviving_entries(
        &mut reg,
        &measured,
        &stats.modified_targets,
        &stats.deleted_targets,
    );

    let tag_len = VALID_CACHEDIR_TAG.len() as u64;
    assert_eq!(
        reg.entries.get(&existing).unwrap().cached_size_bytes,
        1024 + tag_len
    );
    assert!(!reg.entries.contains_key(&vanished));
}
