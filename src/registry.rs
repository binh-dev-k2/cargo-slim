use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::config::Config;
use crate::paths::{AppPaths, canonical_key, normalize_path};

const REGISTRY_VERSION: u32 = 1;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetState {
    Pinned,
    Active,
    Warm,
    Cooling,
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub target_dir: PathBuf,
    pub project_root: Option<PathBuf>,
    pub last_used_at: u64,
    pub cached_size_bytes: u64,
    pub pinned: bool,
    pub scan_grace_until: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub version: u32,
    pub total_reclaimed_bytes: u64,
    pub last_gc_at: Option<u64>,
    pub entries: BTreeMap<PathBuf, RegistryEntry>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            version: REGISTRY_VERSION,
            total_reclaimed_bytes: 0,
            last_gc_at: None,
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TargetMeasurement {
    pub total_bytes: u64,
    pub max_mtime_secs: Option<u64>,
}

struct RegistryLockGuard(File);

impl Drop for RegistryLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Registry {
    pub fn load(paths: &AppPaths) -> anyhow::Result<Self> {
        let reg_path = paths.registry_file();
        let bytes = match fs::read(&reg_path) {
            Ok(data) => data,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", reg_path.display()));
            }
        };

        match parse_and_normalize_registry(&bytes) {
            Ok(reg) => Ok(reg),
            Err(_) => {
                backup_corrupt_registry(&reg_path);
                Ok(Self::default())
            }
        }
    }

    pub fn save(&self, paths: &AppPaths) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(self).context("failed to serialize registry")?;
        atomic_write(&paths.registry_file(), &json)
    }

    pub fn touch(&mut self, target_dir: PathBuf, now: u64) {
        let key = resolve_target_key(&target_dir);
        let inferred_root = infer_project_root(&key);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.target_dir = key;
            entry.last_used_at = now;
            entry.scan_grace_until = None;
            if inferred_root.is_some() {
                entry.project_root = inferred_root;
            }
            return;
        }

        self.entries.insert(
            key.clone(),
            RegistryEntry {
                target_dir: key,
                project_root: inferred_root,
                last_used_at: now,
                cached_size_bytes: 0,
                pinned: false,
                scan_grace_until: None,
            },
        );
    }

    pub fn set_pinned(&mut self, target_dir: &Path, pinned: bool, now: u64) -> bool {
        let key = resolve_target_key(target_dir);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.pinned = pinned;
            return true;
        }
        if pinned && key.is_dir() {
            self.entries.insert(
                key.clone(),
                RegistryEntry {
                    target_dir: key.clone(),
                    project_root: infer_project_root(&key),
                    last_used_at: now,
                    cached_size_bytes: 0,
                    pinned: true,
                    scan_grace_until: None,
                },
            );
            return true;
        }
        false
    }

    pub fn classify_state(
        entry: &RegistryEntry,
        cfg: &Config,
        now: u64,
        locked: bool,
    ) -> TargetState {
        if entry.pinned {
            return TargetState::Pinned;
        }
        let age = now.saturating_sub(entry.last_used_at);
        if locked || age <= cfg.grace_period_secs {
            TargetState::Active
        } else if cfg.ttl_secs.is_some_and(|ttl| age > ttl) {
            TargetState::Stale
        } else if cfg.incremental_ttl_secs.is_some_and(|inc| age > inc) {
            TargetState::Cooling
        } else {
            TargetState::Warm
        }
    }
}

pub fn with_registry_lock<T, F>(paths: &AppPaths, f: F) -> anyhow::Result<T>
where
    F: FnOnce(&mut Registry) -> anyhow::Result<T>,
{
    fs::create_dir_all(&paths.state_dir)
        .with_context(|| format!("failed to create state dir {}", paths.state_dir.display()))?;
    let lock_path = paths.registry_lock_file();
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("failed to lock {}", lock_path.display()))?;
    let _guard = RegistryLockGuard(lock_file);

    let mut reg = Registry::load(paths)?;
    let out = f(&mut reg)?;
    reg.save(paths)?;
    Ok(out)
}

pub fn measure_target_dir(target_dir: &Path) -> TargetMeasurement {
    let mut measurement = TargetMeasurement::default();
    for entry in WalkDir::new(target_dir)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            measurement.total_bytes = measurement.total_bytes.saturating_add(meta.len());
            if let Ok(mtime) = meta.modified()
                && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
            {
                let secs = dur.as_secs();
                measurement.max_mtime_secs =
                    Some(measurement.max_mtime_secs.map_or(secs, |cur| cur.max(secs)));
            }
        }
    }
    if measurement.max_mtime_secs.is_none()
        && let Ok(meta) = fs::symlink_metadata(target_dir)
        && let Ok(mtime) = meta.modified()
        && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
    {
        measurement.max_mtime_secs = Some(dur.as_secs());
    }
    measurement
}

fn parse_and_normalize_registry(bytes: &[u8]) -> anyhow::Result<Registry> {
    let mut reg: Registry = serde_json::from_slice(bytes)?;
    if reg.version != REGISTRY_VERSION {
        bail!("unsupported registry version: {}", reg.version);
    }
    let old_entries = std::mem::take(&mut reg.entries);
    for (raw_key, mut entry) in old_entries {
        let key = normalize_path(&raw_key);
        entry.target_dir = key.clone();
        entry.project_root = entry.project_root.map(|root| normalize_path(&root));
        match reg.entries.get_mut(&key) {
            Some(existing) => {
                let keep_new = entry.last_used_at >= existing.last_used_at;
                let pinned = existing.pinned || entry.pinned;
                if keep_new {
                    *existing = entry;
                }
                existing.pinned = pinned;
            }
            None => {
                reg.entries.insert(key, entry);
            }
        }
    }
    Ok(reg)
}

fn backup_corrupt_registry(reg_path: &Path) {
    let corrupt_path = reg_path.with_file_name("registry.json.corrupt");
    if fs::rename(reg_path, &corrupt_path).is_err() {
        let _ = fs::remove_file(&corrupt_path);
        let _ = fs::rename(reg_path, &corrupt_path);
    }
}

fn resolve_target_key(path: &Path) -> PathBuf {
    canonical_key(path).unwrap_or_else(|_| normalize_path(path))
}

fn infer_project_root(target_dir: &Path) -> Option<PathBuf> {
    let parent = target_dir.parent()?;
    if parent.join("Cargo.toml").is_file() {
        Some(resolve_target_key(parent))
    } else {
        None
    }
}

fn atomic_write(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let (mut file, tmp_path) = create_sibling_temp(parent, path)?;
    if let Err(err) = file.write_all(contents).and_then(|()| file.flush()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("failed to write temp file for {}", path.display()));
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("failed to rename temp file to {}", path.display()));
    }
    Ok(())
}

fn create_sibling_temp(parent: &Path, target: &Path) -> anyhow::Result<(File, PathBuf)> {
    let base_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("registry");
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((file, tmp_path)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to create temp file {}", tmp_path.display()));
            }
        }
    }
    bail!(
        "exhausted attempts creating temp file for {}",
        target.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tempfile::tempdir;

    fn test_paths(root: &Path) -> AppPaths {
        AppPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cargo_home: root.join("cargo"),
        }
    }

    #[test]
    fn recovers_from_corrupted_registry_json() {
        let dir = tempdir().unwrap();
        let paths = test_paths(dir.path());
        fs::create_dir_all(&paths.state_dir).unwrap();

        let reg_path = paths.registry_file();
        let corrupt_path = paths.state_dir.join("registry.json.corrupt");
        fs::write(&corrupt_path, b"old-corrupt").unwrap();
        fs::write(&reg_path, b"{\"version\": 1, \"entries\": {").unwrap();

        let loaded = Registry::load(&paths).unwrap();
        assert_eq!(loaded, Registry::default());
        assert!(!reg_path.exists());
        assert_eq!(
            fs::read(&corrupt_path).unwrap(),
            b"{\"version\": 1, \"entries\": {"
        );

        // Wrong schema version also triggers corrupt recovery.
        fs::write(
            &reg_path,
            br#"{"version":99,"total_reclaimed_bytes":10,"last_gc_at":null,"entries":{}}"#,
        )
        .unwrap();
        let reloaded = Registry::load(&paths).unwrap();
        assert_eq!(reloaded, Registry::default());
        assert!(!reg_path.exists());
        assert!(corrupt_path.exists());
    }

    #[test]
    fn touch_preserves_pin_and_clears_scan_grace() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("my_crate");
        let target = proj.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\nname = \"my_crate\"\n").unwrap();

        let mut reg = Registry::default();
        reg.touch(target.clone(), 100);
        assert_eq!(reg.entries.len(), 1);
        let key = crate::paths::canonical_key(&target).unwrap();
        let expected_root = crate::paths::canonical_key(&proj).unwrap();

        {
            let entry = reg.entries.get_mut(&key).unwrap();
            assert_eq!(entry.last_used_at, 100);
            assert_eq!(entry.project_root.as_ref(), Some(&expected_root));
            assert!(!entry.pinned);
            assert_eq!(entry.scan_grace_until, None);
            entry.pinned = true;
            entry.scan_grace_until = Some(500);
            entry.cached_size_bytes = 4096;
        }

        reg.touch(target, 250);
        let entry = reg.entries.get(&key).unwrap();
        assert_eq!(entry.last_used_at, 250);
        assert!(entry.pinned);
        assert_eq!(entry.scan_grace_until, None);
        assert_eq!(entry.cached_size_bytes, 4096);
    }

    #[test]
    fn touch_normalizes_windows_verbatim_keys_without_duplication() {
        let mut reg = Registry::default();

        #[cfg(windows)]
        {
            reg.touch(PathBuf::from(r"\\?\d:\Work\Demo\target"), 100);
            reg.touch(PathBuf::from(r"d:\Work\Demo\target"), 200);
            reg.touch(PathBuf::from(r"D:\Work\Demo\target"), 300);

            assert_eq!(reg.entries.len(), 1);
            let expected = PathBuf::from(r"D:\Work\Demo\target");
            let entry = reg.entries.get(&expected).unwrap();
            assert_eq!(entry.target_dir, expected);
            assert_eq!(entry.last_used_at, 300);
        }

        let dir = tempdir().unwrap();
        let target = dir.path().join("proj").join("target");
        fs::create_dir_all(&target).unwrap();
        let canonical = crate::paths::canonical_key(&target).unwrap();
        let dot_path = dir.path().join("proj").join(".").join("target");

        let mut fs_reg = Registry::default();
        fs_reg.touch(dot_path, 10);
        #[cfg(windows)]
        {
            let verbatim = PathBuf::from(format!(r"\\?\{}", canonical.display()));
            fs_reg.touch(verbatim, 20);
        }
        #[cfg(not(windows))]
        {
            fs_reg.touch(target, 20);
        }
        assert_eq!(fs_reg.entries.len(), 1);
        assert_eq!(fs_reg.entries.get(&canonical).unwrap().last_used_at, 20);
    }

    #[test]
    fn classifies_all_five_target_states() {
        let cfg = Config {
            grace_period_secs: 60,
            incremental_ttl_secs: Some(600),
            ttl_secs: Some(3_600),
            ..Config::default()
        };

        let now = 10_000;
        let base = RegistryEntry {
            target_dir: PathBuf::from("target"),
            project_root: None,
            last_used_at: now,
            cached_size_bytes: 0,
            pinned: false,
            scan_grace_until: None,
        };

        let mut pinned = base.clone();
        pinned.pinned = true;
        pinned.last_used_at = 0;
        assert_eq!(
            Registry::classify_state(&pinned, &cfg, now, false),
            TargetState::Pinned
        );

        let mut locked_old = base.clone();
        locked_old.last_used_at = 0;
        assert_eq!(
            Registry::classify_state(&locked_old, &cfg, now, true),
            TargetState::Active
        );

        let mut within_grace = base.clone();
        within_grace.last_used_at = now - 60;
        assert_eq!(
            Registry::classify_state(&within_grace, &cfg, now, false),
            TargetState::Active
        );

        let mut warm = base.clone();
        warm.last_used_at = now - 61;
        assert_eq!(
            Registry::classify_state(&warm, &cfg, now, false),
            TargetState::Warm
        );

        let mut cooling_boundary = base.clone();
        cooling_boundary.last_used_at = now - 600;
        assert_eq!(
            Registry::classify_state(&cooling_boundary, &cfg, now, false),
            TargetState::Warm
        );

        let mut cooling = base.clone();
        cooling.last_used_at = now - 601;
        assert_eq!(
            Registry::classify_state(&cooling, &cfg, now, false),
            TargetState::Cooling
        );

        let mut stale_boundary = base.clone();
        stale_boundary.last_used_at = now - 3_600;
        assert_eq!(
            Registry::classify_state(&stale_boundary, &cfg, now, false),
            TargetState::Cooling
        );

        let mut stale = base.clone();
        stale.last_used_at = now - 3_601;
        assert_eq!(
            Registry::classify_state(&stale, &cfg, now, false),
            TargetState::Stale
        );

        // ttl = None ("off") never becomes Stale via TTL.
        let mut no_ttl_cfg = cfg.clone();
        no_ttl_cfg.ttl_secs = None;
        assert_eq!(
            Registry::classify_state(&stale, &no_ttl_cfg, now, false),
            TargetState::Cooling
        );

        // incremental_ttl = None skips Cooling and stays Warm unless TTL triggers Stale.
        let mut no_inc_cfg = cfg;
        no_inc_cfg.incremental_ttl_secs = None;
        assert_eq!(
            Registry::classify_state(&cooling, &no_inc_cfg, now, false),
            TargetState::Warm
        );
        assert_eq!(
            Registry::classify_state(&stale, &no_inc_cfg, now, false),
            TargetState::Stale
        );
    }

    #[test]
    fn measure_target_dir_sums_files_and_tracks_max_mtime() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        let sub = target.join("debug").join("deps");
        fs::create_dir_all(&sub).unwrap();

        let file_a = target.join("a.bin");
        let file_b = sub.join("b.rlib");
        fs::write(&file_a, vec![1u8; 300]).unwrap();
        fs::write(&file_b, vec![2u8; 700]).unwrap();

        let t1 = SystemTime::now() - Duration::from_secs(120);
        let t2 = SystemTime::now() - Duration::from_secs(10);
        fs::File::options()
            .write(true)
            .open(&file_a)
            .unwrap()
            .set_modified(t1)
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&file_b)
            .unwrap()
            .set_modified(t2)
            .unwrap();

        let measured = measure_target_dir(&target);
        assert_eq!(measured.total_bytes, 1000);
        let expected_min = t2.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert!(measured.max_mtime_secs.is_some_and(|m| m >= expected_min));

        let missing = measure_target_dir(&dir.path().join("missing"));
        assert_eq!(
            missing,
            TargetMeasurement {
                total_bytes: 0,
                max_mtime_secs: None
            }
        );
    }

    #[test]
    fn with_registry_lock_persists_roundtrip() {
        let dir = tempdir().unwrap();
        let paths = test_paths(dir.path());
        let target = dir.path().join("app").join("target");
        fs::create_dir_all(&target).unwrap();

        let key = with_registry_lock(&paths, |reg| {
            reg.touch(target.clone(), 1_234);
            assert!(reg.set_pinned(&target, true, 1_234));
            reg.total_reclaimed_bytes = 2_048;
            reg.last_gc_at = Some(1_200);
            Ok(crate::paths::canonical_key(&target)?)
        })
        .unwrap();

        assert!(paths.registry_lock_file().exists());
        let loaded = Registry::load(&paths).unwrap();
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.total_reclaimed_bytes, 2_048);
        assert_eq!(loaded.last_gc_at, Some(1_200));
        let entry = loaded.entries.get(&key).unwrap();
        assert!(entry.pinned);
        assert_eq!(entry.last_used_at, 1_234);

        // Unpin existing and verify nonexistent target cannot be pinned.
        with_registry_lock(&paths, |reg| {
            assert!(reg.set_pinned(&target, false, 1_300));
            assert!(!reg.set_pinned(&dir.path().join("missing_target"), true, 1_300));
            Ok(())
        })
        .unwrap();

        let after_unpin = Registry::load(&paths).unwrap();
        assert!(!after_unpin.entries.get(&key).unwrap().pinned);
    }
}
