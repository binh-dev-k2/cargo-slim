use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use directories::{BaseDirs, ProjectDirs};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn project_dirs() -> anyhow::Result<ProjectDirs> {
    ProjectDirs::from("", "", "cargo-slim")
        .context("could not determine cargo-slim config/state directories")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cargo_home: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> anyhow::Result<Self> {
        Self::resolve_with(|key| std::env::var_os(key))
    }

    fn resolve_with<F>(get_env: F) -> anyhow::Result<Self>
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let env_path = |key: &str| {
            get_env(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };

        let config_dir = match env_path("CARGO_SLIM_CONFIG_DIR") {
            Some(dir) => dir,
            None => project_dirs()?.config_dir().to_path_buf(),
        };
        let state_dir = match env_path("CARGO_SLIM_STATE_DIR") {
            Some(dir) => dir,
            None => {
                let dirs = project_dirs()?;
                dirs.state_dir()
                    .unwrap_or_else(|| dirs.data_local_dir())
                    .to_path_buf()
            }
        };
        let cargo_home = match env_path("CARGO_HOME") {
            Some(dir) => dir,
            None => BaseDirs::new()
                .context("could not determine home directory for CARGO_HOME fallback")?
                .home_dir()
                .join(".cargo"),
        };

        Ok(Self {
            config_dir,
            state_dir,
            cargo_home,
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn registry_file(&self) -> PathBuf {
        self.state_dir.join("registry.json")
    }

    pub fn registry_lock_file(&self) -> PathBuf {
        self.state_dir.join("registry.lock")
    }

    pub fn janitor_lock_file(&self) -> PathBuf {
        self.state_dir.join("janitor.lock")
    }

    pub fn inner_wrapper_file(&self) -> PathBuf {
        self.state_dir.join("inner_wrapper")
    }

    pub fn debounce_secs_file(&self) -> PathBuf {
        self.state_dir.join("debounce_secs")
    }

    pub fn active_dir(&self) -> PathBuf {
        self.state_dir.join("active")
    }

    pub fn gc_log_file(&self) -> PathBuf {
        self.state_dir.join("gc.log")
    }

    pub fn cargo_config_file(&self) -> PathBuf {
        let legacy_path = self.cargo_home.join("config");
        if legacy_path.is_file() {
            legacy_path
        } else {
            self.cargo_home.join("config.toml")
        }
    }
}

pub fn normalize_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        normalize_windows_path(path)
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(windows)]
fn normalize_windows_path(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    let mut bytes = stripped.into_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        bytes[0] = bytes[0].to_ascii_uppercase();
    }
    PathBuf::from(String::from_utf8(bytes).expect("ASCII case normalization preserves UTF-8"))
}

pub fn canonical_key(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)?;
    Ok(normalize_path(&canonical))
}

pub fn is_truthy_env_value(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let (mut file, tmp_path) = create_sibling_temp(parent, path)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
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
    let base_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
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
    use tempfile::tempdir;

    #[test]
    fn normalize_strips_windows_verbatim_prefix_and_normalizes_drive_case() {
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_path(Path::new(r"\\?\d:\Work\Proj\target")),
                PathBuf::from(r"D:\Work\Proj\target")
            );
            assert_eq!(
                normalize_path(Path::new(r"d:\Work\Proj\target")),
                PathBuf::from(r"D:\Work\Proj\target")
            );
            assert_eq!(
                normalize_path(Path::new(r"\\?\UNC\server\share\dir")),
                PathBuf::from(r"\\server\share\dir")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                normalize_path(Path::new("/tmp/work/proj/target")),
                PathBuf::from("/tmp/work/proj/target")
            );
        }
    }

    #[test]
    fn cargo_config_matches_cargo_precedence_for_legacy_file() {
        let dir = tempdir().unwrap();
        let cargo_home = dir.path().join("cargo");
        fs::create_dir_all(&cargo_home).unwrap();

        let paths = AppPaths {
            config_dir: dir.path().join("config"),
            state_dir: dir.path().join("state"),
            cargo_home: cargo_home.clone(),
        };

        // Neither exists -> defaults to config.toml.
        assert_eq!(paths.cargo_config_file(), cargo_home.join("config.toml"));

        // Legacy extensionless `config` exists -> Cargo prefers `config` even if `config.toml` also exists.
        fs::write(cargo_home.join("config"), "").unwrap();
        assert_eq!(paths.cargo_config_file(), cargo_home.join("config"));

        fs::write(cargo_home.join("config.toml"), "").unwrap();
        assert_eq!(paths.cargo_config_file(), cargo_home.join("config"));

        // Once legacy `config` is removed, `config.toml` is used.
        fs::remove_file(cargo_home.join("config")).unwrap();
        assert_eq!(paths.cargo_config_file(), cargo_home.join("config.toml"));
    }

    #[test]
    fn app_paths_derive_expected_subpaths() {
        let paths = AppPaths {
            config_dir: PathBuf::from("/cfg"),
            state_dir: PathBuf::from("/state"),
            cargo_home: PathBuf::from("/cargo"),
        };

        assert_eq!(paths.config_file(), PathBuf::from("/cfg/config.toml"));
        assert_eq!(paths.registry_file(), PathBuf::from("/state/registry.json"));
        assert_eq!(
            paths.registry_lock_file(),
            PathBuf::from("/state/registry.lock")
        );
        assert_eq!(
            paths.janitor_lock_file(),
            PathBuf::from("/state/janitor.lock")
        );
        assert_eq!(
            paths.inner_wrapper_file(),
            PathBuf::from("/state/inner_wrapper")
        );
        assert_eq!(
            paths.debounce_secs_file(),
            PathBuf::from("/state/debounce_secs")
        );
        assert_eq!(paths.active_dir(), PathBuf::from("/state/active"));
        assert_eq!(paths.gc_log_file(), PathBuf::from("/state/gc.log"));
    }

    #[test]
    fn canonical_key_returns_normalized_canonical_path() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir_all(&sub).unwrap();

        let key = canonical_key(&sub).unwrap();
        assert_eq!(key, normalize_path(&fs::canonicalize(&sub).unwrap()));
        #[cfg(windows)]
        assert!(!key.to_string_lossy().starts_with(r"\\?\"));
    }

    #[test]
    fn resolve_honors_env_overrides_and_falls_back_cleanly() {
        let resolved = AppPaths::resolve_with(|key| match key {
            "CARGO_SLIM_CONFIG_DIR" => Some(OsString::from("/custom/config")),
            "CARGO_SLIM_STATE_DIR" => Some(OsString::from("/custom/state")),
            "CARGO_HOME" => Some(OsString::from("/custom/cargo")),
            _ => None,
        })
        .unwrap();

        assert_eq!(resolved.config_dir, PathBuf::from("/custom/config"));
        assert_eq!(resolved.state_dir, PathBuf::from("/custom/state"));
        assert_eq!(resolved.cargo_home, PathBuf::from("/custom/cargo"));

        let default_resolved = AppPaths::resolve().unwrap();
        assert!(!default_resolved.config_dir.as_os_str().is_empty());
        assert!(!default_resolved.state_dir.as_os_str().is_empty());
        assert!(!default_resolved.cargo_home.as_os_str().is_empty());
    }

    #[test]
    fn truthy_env_value_parses_expected_literals() {
        assert!(is_truthy_env_value("1"));
        assert!(is_truthy_env_value("true"));
        assert!(is_truthy_env_value(" yes "));
        assert!(is_truthy_env_value("ON"));
        assert!(!is_truthy_env_value("0"));
        assert!(!is_truthy_env_value(""));
        assert!(!is_truthy_env_value("false"));
    }
}
