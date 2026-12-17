use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;

use crate::config::Config;
use crate::gc::{GcOptions, GcReport, execute_gc};
use crate::paths::AppPaths;
use crate::registry::with_registry_lock;
use crate::safety::{find_outer_target_dir, is_target_locked, validate_target_dir};

const GC_LOG_MAX_BYTES: u64 = 1_048_576;

struct JanitorLockGuard(File);

impl Drop for JanitorLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn run_janitor(
    paths: &AppPaths,
    target_dir: &Path,
    settle_secs: u64,
    max_wait_secs: u64,
) -> anyhow::Result<()> {
    let canon_target = resolve_valid_target(target_dir)?;
    let start_now = unix_now_secs();
    with_registry_lock(paths, |reg| {
        reg.touch(canon_target.clone(), start_now);
        Ok(())
    })?;

    let cfg = Config::load_or_default(paths)?;
    if !cfg.enabled {
        return Ok(());
    }

    let Some(_guard) = try_acquire_janitor_lock(paths)? else {
        return Ok(());
    };
    if !wait_for_target_unlock(&canon_target, settle_secs, max_wait_secs) {
        return Ok(());
    }

    let gc_now = unix_now_secs();
    let opts = janitor_gc_options(canon_target.clone());
    let report = with_registry_lock(paths, |reg| Ok(execute_gc(reg, &cfg, &opts, gc_now)))?;
    append_gc_log(paths, gc_now, &canon_target, &report)?;
    Ok(())
}

fn resolve_valid_target(target_dir: &Path) -> anyhow::Result<PathBuf> {
    if let Some(outer) = find_outer_target_dir(target_dir) {
        return Ok(outer);
    }
    Ok(validate_target_dir(target_dir)?)
}

fn try_acquire_janitor_lock(paths: &AppPaths) -> anyhow::Result<Option<JanitorLockGuard>> {
    fs::create_dir_all(&paths.state_dir)
        .with_context(|| format!("failed to create state dir {}", paths.state_dir.display()))?;
    let lock_path = paths.janitor_lock_file();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(JanitorLockGuard(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("failed to lock {}", lock_path.display()))
        }
    }
}

fn wait_for_target_unlock(target_dir: &Path, settle_secs: u64, max_wait_secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(max_wait_secs);
    while is_target_locked(target_dir) {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let step = Duration::from_secs(1).min(deadline - now);
        std::thread::sleep(step);
    }
    if settle_secs > 0 {
        std::thread::sleep(Duration::from_secs(settle_secs));
    }
    !is_target_locked(target_dir)
}

fn janitor_gc_options(active_target: PathBuf) -> GcOptions {
    GcOptions {
        active_target: Some(active_target),
        ignore_scan_grace: false,
        ignore_grace: false,
        dry_run: false,
        max_size_override: None,
        older_than_override: None,
    }
}

fn append_gc_log(
    paths: &AppPaths,
    now: u64,
    target_dir: &Path,
    report: &GcReport,
) -> anyhow::Result<()> {
    fs::create_dir_all(&paths.state_dir)
        .with_context(|| format!("failed to create state dir {}", paths.state_dir.display()))?;
    let log_path = paths.gc_log_file();
    let safe_target = target_dir.to_string_lossy().replace(['\n', '\r'], " ");
    let line = format!(
        "ts={now} target={safe_target} actions={} skipped_locked={} reclaimed={}\n",
        report.actions_executed, report.actions_skipped_locked, report.bytes_reclaimed
    );
    rotate_log_if_needed(&log_path, line.len() as u64)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open {}", log_path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("failed to write {}", log_path.display()))?;
    Ok(())
}

fn rotate_log_if_needed(log_path: &Path, incoming_len: u64) -> anyhow::Result<()> {
    let Ok(meta) = fs::metadata(log_path) else {
        return Ok(());
    };
    if meta.len() > 0 && meta.len().saturating_add(incoming_len) > GC_LOG_MAX_BYTES {
        let rotated = log_path.with_file_name("gc.log.1");
        if rotated.exists() {
            let _ = fs::remove_file(&rotated);
        }
        fs::rename(log_path, &rotated).with_context(|| {
            format!(
                "failed to rotate {} to {}",
                log_path.display(),
                rotated.display()
            )
        })?;
    }
    Ok(())
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::path::PathBuf;
    use tempfile::tempdir;

    use crate::config::Config;
    use crate::paths::canonical_key;
    use crate::registry::with_registry_lock;

    const VALID_CACHEDIR_TAG: &str =
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag.\n";

    fn test_paths(root: &Path) -> AppPaths {
        AppPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cargo_home: root.join("cargo"),
        }
    }

    fn make_target(root: &Path, name: &str, payload_bytes: usize) -> PathBuf {
        let proj = root.join(name);
        let target = proj.join("target");
        let deps = target.join("debug").join("deps");
        fs::create_dir_all(&deps).unwrap();
        fs::write(
            proj.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\n"),
        )
        .unwrap();
        fs::write(target.join("CACHEDIR.TAG"), VALID_CACHEDIR_TAG).unwrap();
        if payload_bytes > 0 {
            fs::write(deps.join("artifact.rlib"), vec![b'x'; payload_bytes]).unwrap();
        }
        canonical_key(&target).unwrap()
    }

    #[test]
    fn janitor_records_touch_prunes_stale_and_writes_gc_log() {
        let dir = tempdir().unwrap();
        let paths = test_paths(dir.path());
        let active = make_target(dir.path(), "active_app", 256);
        let stale = make_target(dir.path(), "stale_app", 4096);

        let mut cfg = Config {
            ttl_secs: Some(60),
            ..Config::default()
        };
        cfg.save(&paths).unwrap();

        with_registry_lock(&paths, |reg| {
            reg.touch(stale.clone(), 1);
            Ok(())
        })
        .unwrap();

        run_janitor(&paths, &active, 0, 5).unwrap();

        let reg = crate::registry::Registry::load(&paths).unwrap();
        let active_entry = reg
            .entries
            .get(&active)
            .expect("active target must be recorded");
        assert!(active_entry.last_used_at > 1);
        assert!(
            active_entry.cached_size_bytes >= 256,
            "janitor should sync measured cached_size_bytes for surviving targets"
        );
        assert!(
            !reg.entries.contains_key(&stale),
            "stale target should be pruned from registry"
        );
        assert!(!stale.exists(), "stale target should be removed from disk");

        let gc_log = fs::read_to_string(paths.gc_log_file()).unwrap();
        assert_eq!(gc_log.lines().count(), 1);

        // When enabled = false, touch is still recorded but GC is skipped.
        let untouched_stale = make_target(dir.path(), "disabled_stale", 2048);
        with_registry_lock(&paths, |reg| {
            reg.touch(untouched_stale.clone(), 1);
            Ok(())
        })
        .unwrap();
        cfg.enabled = false;
        cfg.save(&paths).unwrap();

        let prev_touch = active_entry.last_used_at;
        std::thread::sleep(std::time::Duration::from_secs(1));
        run_janitor(&paths, &active, 0, 5).unwrap();

        let reg_after = crate::registry::Registry::load(&paths).unwrap();
        assert!(
            reg_after.entries.get(&active).unwrap().last_used_at >= prev_touch,
            "disabled janitor must still touch active target"
        );
        assert!(untouched_stale.exists(), "disabled janitor must skip GC");
    }

    #[test]
    fn janitor_exits_cleanly_when_singleton_locked_and_rotates_large_log() {
        let dir = tempdir().unwrap();
        let paths = test_paths(dir.path());
        fs::create_dir_all(&paths.state_dir).unwrap();
        let active = make_target(dir.path(), "app", 128);

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths.janitor_lock_file())
            .unwrap();
        lock_file.try_lock().unwrap();
        run_janitor(&paths, &active, 0, 1).unwrap();
        assert!(
            !paths.gc_log_file().exists(),
            "singleton lock held should skip GC"
        );
        drop(lock_file);

        // If target itself is locked and wait times out, janitor exits cleanly without GC.
        let target_lock_path = active.join(".cargo-lock");
        let target_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&target_lock_path)
            .unwrap();
        target_lock.try_lock().unwrap();
        run_janitor(&paths, &active, 0, 0).unwrap();
        assert!(
            !paths.gc_log_file().exists(),
            "locked target timeout should skip GC"
        );
        drop(target_lock);

        fs::write(paths.gc_log_file(), vec![b'a'; 1_048_600]).unwrap();
        run_janitor(&paths, &active, 0, 1).unwrap();
        let rotated = paths.state_dir.join("gc.log.1");
        assert!(
            rotated.exists(),
            "oversized gc.log should rotate to gc.log.1"
        );
        assert!(fs::metadata(paths.gc_log_file()).unwrap().len() < 1024);
    }
}
