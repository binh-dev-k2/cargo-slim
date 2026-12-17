use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::paths::AppPaths;
use crate::units::{
    format_byte_size, format_duration_secs, parse_byte_size, parse_optional_duration_secs,
};

const DEFAULT_MAX_SIZE_BYTES: u64 = 15 * 1024 * 1024 * 1024;
const DEFAULT_TTL_SECS: u64 = 14 * 86_400;
const DEFAULT_INCREMENTAL_TTL_SECS: u64 = 3 * 86_400;
const DEFAULT_GRACE_PERIOD_SECS: u64 = 3_600;
const DEFAULT_SCAN_GRACE_SECS: u64 = 24 * 3_600;
const DEFAULT_DEBOUNCE_SECS: u64 = 5;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub max_size_bytes: u64,
    pub ttl_secs: Option<u64>,
    pub incremental_ttl_secs: Option<u64>,
    pub grace_period_secs: u64,
    pub scan_grace_secs: u64,
    pub prune_old_incremental_sessions: bool,
    pub debounce_secs: u64,
    pub inner_wrapper: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            max_size_bytes: DEFAULT_MAX_SIZE_BYTES,
            ttl_secs: Some(DEFAULT_TTL_SECS),
            incremental_ttl_secs: Some(DEFAULT_INCREMENTAL_TTL_SECS),
            grace_period_secs: DEFAULT_GRACE_PERIOD_SECS,
            scan_grace_secs: DEFAULT_SCAN_GRACE_SECS,
            prune_old_incremental_sessions: true,
            debounce_secs: DEFAULT_DEBOUNCE_SECS,
            inner_wrapper: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawByteSize {
    Str(String),
    Int(u64),
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    enabled: Option<bool>,
    max_size: Option<RawByteSize>,
    ttl: Option<String>,
    incremental_ttl: Option<String>,
    grace_period: Option<String>,
    scan_grace: Option<String>,
    prune_old_incremental_sessions: Option<bool>,
    debounce_secs: Option<u64>,
    inner_wrapper: Option<String>,
}

#[derive(Debug, Serialize)]
struct SerializedConfig {
    enabled: bool,
    max_size: String,
    ttl: String,
    incremental_ttl: String,
    grace_period: String,
    scan_grace: String,
    prune_old_incremental_sessions: bool,
    debounce_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    inner_wrapper: Option<String>,
}

impl Config {
    pub fn load_or_default(paths: &AppPaths) -> anyhow::Result<Self> {
        let path = paths.config_file();
        let contents = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        let raw: RawConfig = toml::from_str(&contents)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        Self::from_raw(raw)
    }

    fn from_raw(raw: RawConfig) -> anyhow::Result<Self> {
        let mut cfg = Self::default();
        if let Some(enabled) = raw.enabled {
            cfg.enabled = enabled;
        }
        if let Some(size) = raw.max_size {
            cfg.max_size_bytes = match size {
                RawByteSize::Str(s) => parse_byte_size(&s)?,
                RawByteSize::Int(n) => n,
            };
        }
        if let Some(ttl) = raw.ttl {
            cfg.ttl_secs = parse_optional_duration_secs(&ttl)?;
        }
        if let Some(inc_ttl) = raw.incremental_ttl {
            cfg.incremental_ttl_secs = parse_optional_duration_secs(&inc_ttl)?;
        }
        if let Some(grace) = raw.grace_period {
            cfg.grace_period_secs = parse_duration_u64(&grace)?;
        }
        if let Some(scan_grace) = raw.scan_grace {
            cfg.scan_grace_secs = parse_duration_u64(&scan_grace)?;
        }
        if let Some(prune) = raw.prune_old_incremental_sessions {
            cfg.prune_old_incremental_sessions = prune;
        }
        if let Some(debounce) = raw.debounce_secs {
            cfg.debounce_secs = debounce;
        }
        cfg.inner_wrapper = raw
            .inner_wrapper
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Ok(cfg)
    }

    pub fn save(&self, paths: &AppPaths) -> anyhow::Result<()> {
        let serialized = SerializedConfig {
            enabled: self.enabled,
            max_size: format_byte_size(self.max_size_bytes),
            ttl: format_optional_duration(self.ttl_secs),
            incremental_ttl: format_optional_duration(self.incremental_ttl_secs),
            grace_period: format_duration_secs(self.grace_period_secs),
            scan_grace: format_duration_secs(self.scan_grace_secs),
            prune_old_incremental_sessions: self.prune_old_incremental_sessions,
            debounce_secs: self.debounce_secs,
            inner_wrapper: normalize_optional_wrapper(self.inner_wrapper.as_deref()),
        };
        let toml_text =
            toml::to_string_pretty(&serialized).context("failed to serialize config.toml")?;
        atomic_write(&paths.config_file(), &toml_text)?;
        sync_inner_wrapper_mirror(paths, serialized.inner_wrapper.as_deref())
    }

    pub fn set_key(&mut self, key: &str, value: &str) -> anyhow::Result<()> {
        match key.trim() {
            "enabled" => self.enabled = parse_bool(value)?,
            "max_size" => self.max_size_bytes = parse_byte_size(value)?,
            "ttl" => self.ttl_secs = parse_optional_duration_secs(value)?,
            "incremental_ttl" => self.incremental_ttl_secs = parse_optional_duration_secs(value)?,
            "grace_period" => self.grace_period_secs = parse_duration_u64(value)?,
            "scan_grace" => self.scan_grace_secs = parse_duration_u64(value)?,
            "prune_old_incremental_sessions" => {
                self.prune_old_incremental_sessions = parse_bool(value)?;
            }
            "debounce_secs" => {
                self.debounce_secs = value
                    .trim()
                    .parse::<u64>()
                    .with_context(|| format!("invalid debounce_secs value: {value:?}"))?;
            }
            "inner_wrapper" => self.inner_wrapper = normalize_optional_wrapper(Some(value)),
            other => bail!("unknown config key: {other}"),
        }
        Ok(())
    }
}

pub fn read_inner_wrapper_fast(paths: &AppPaths) -> Option<String> {
    let raw = fs::read_to_string(paths.inner_wrapper_file()).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoConfigInitResult {
    pub cargo_config_path: PathBuf,
    pub wrapper_value: String,
    pub preserved_inner_wrapper: Option<String>,
}

pub fn install_cargo_wrapper(
    paths: &AppPaths,
    wrapper_value: &str,
) -> anyhow::Result<CargoConfigInitResult> {
    let cargo_config_path = paths.cargo_config_file();
    let mut doc = read_cargo_config_doc(&cargo_config_path)?;
    if !doc.contains_key("build") {
        doc.insert("build", Item::Table(Table::new()));
    }
    let build = doc["build"]
        .as_table_like_mut()
        .context("[build] in Cargo config must be a table")?;

    let existing = build
        .get("rustc-wrapper")
        .and_then(|item| item.as_str())
        .map(str::to_owned);
    let preserved_inner_wrapper = existing
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_slim_wrapper_value(s))
        .map(str::to_owned);

    set_preserving_decor(build, "rustc-wrapper", wrapper_value);
    atomic_write(&cargo_config_path, &doc.to_string())?;

    Ok(CargoConfigInitResult {
        cargo_config_path,
        wrapper_value: wrapper_value.to_owned(),
        preserved_inner_wrapper,
    })
}

pub fn uninstall_cargo_wrapper(
    paths: &AppPaths,
    restore_inner: Option<&str>,
) -> anyhow::Result<bool> {
    let cargo_config_path = paths.cargo_config_file();
    if !cargo_config_path.exists() {
        return Ok(false);
    }

    let mut doc = read_cargo_config_doc(&cargo_config_path)?;
    let Some(build) = doc.get_mut("build").and_then(Item::as_table_like_mut) else {
        return Ok(false);
    };
    let Some(current) = build.get("rustc-wrapper").and_then(|item| item.as_str()) else {
        return Ok(false);
    };
    if !is_slim_wrapper_value(current) {
        return Ok(false);
    }

    if let Some(inner) = normalize_optional_wrapper(restore_inner) {
        set_preserving_decor(build, "rustc-wrapper", &inner);
    } else {
        build.remove("rustc-wrapper");
    }
    atomic_write(&cargo_config_path, &doc.to_string())?;
    Ok(true)
}

pub fn is_slim_wrapper_value(val: &str) -> bool {
    let trimmed = val.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return false;
    }
    let file_name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    Path::new(file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo-slim"))
}

fn parse_bool(value: &str) -> anyhow::Result<bool> {
    value
        .trim()
        .to_ascii_lowercase()
        .parse::<bool>()
        .with_context(|| format!("invalid boolean value: {value:?}"))
}

fn parse_duration_u64(value: &str) -> anyhow::Result<u64> {
    Ok(parse_optional_duration_secs(value)?.unwrap_or(0))
}

fn format_optional_duration(secs: Option<u64>) -> String {
    match secs {
        Some(s) => format_duration_secs(s),
        None => "off".to_owned(),
    }
}

fn normalize_optional_wrapper(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn sync_inner_wrapper_mirror(paths: &AppPaths, wrapper: Option<&str>) -> anyhow::Result<()> {
    let mirror = paths.inner_wrapper_file();
    match wrapper {
        Some(val) => atomic_write(&mirror, val),
        None => match fs::remove_file(&mirror) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("failed to remove {}", mirror.display())),
        },
    }
}

fn read_cargo_config_doc(path: &Path) -> anyhow::Result<DocumentMut> {
    match fs::read_to_string(path) {
        Ok(contents) => contents
            .parse::<DocumentMut>()
            .with_context(|| format!("failed to parse Cargo config at {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn set_preserving_decor(table: &mut dyn toml_edit::TableLike, key: &str, value: &str) {
    if let Some(Item::Value(existing)) = table.get_mut(key) {
        let decor = existing.decor().clone();
        let mut replacement = Value::from(value);
        *replacement.decor_mut() = decor;
        *existing = replacement;
    } else {
        table.insert(key, Item::Value(Value::from(value)));
    }
}

fn atomic_write(path: &Path, contents: &str) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let (mut file, tmp_path) = create_sibling_temp(parent, path)?;
    if let Err(err) = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.flush())
    {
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

fn create_sibling_temp(parent: &Path, target: &Path) -> anyhow::Result<(fs::File, PathBuf)> {
    let base_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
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
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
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
    use tempfile::tempdir;

    fn test_paths(root: &Path) -> AppPaths {
        AppPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cargo_home: root.join("cargo"),
        }
    }

    #[test]
    fn config_roundtrip_and_inner_wrapper_mirror() {
        let dir = tempdir().unwrap();
        let paths = test_paths(dir.path());

        let mut cfg = Config::load_or_default(&paths).unwrap();
        assert_eq!(cfg, Config::default());
        assert!(cfg.enabled);
        assert_eq!(cfg.max_size_bytes, 15 * 1024 * 1024 * 1024);
        assert_eq!(cfg.ttl_secs, Some(14 * 86_400));
        assert_eq!(cfg.incremental_ttl_secs, Some(3 * 86_400));
        assert_eq!(cfg.grace_period_secs, 3_600);
        assert_eq!(cfg.scan_grace_secs, 24 * 3_600);
        assert!(cfg.prune_old_incremental_sessions);
        assert_eq!(cfg.debounce_secs, 5);
        assert_eq!(cfg.inner_wrapper, None);

        cfg.set_key("max_size", "10G").unwrap();
        cfg.set_key("ttl", "off").unwrap();
        cfg.set_key("inner_wrapper", r"C:\Program Files\sccache\sccache.exe")
            .unwrap();
        cfg.save(&paths).unwrap();

        let reloaded = Config::load_or_default(&paths).unwrap();
        assert_eq!(reloaded, cfg);
        assert_eq!(reloaded.max_size_bytes, 10 * 1024 * 1024 * 1024);
        assert_eq!(reloaded.ttl_secs, None);
        assert_eq!(
            reloaded.inner_wrapper.as_deref(),
            Some(r"C:\Program Files\sccache\sccache.exe")
        );
        assert_eq!(
            read_inner_wrapper_fast(&paths).as_deref(),
            Some(r"C:\Program Files\sccache\sccache.exe")
        );

        let raw_toml = fs::read_to_string(paths.config_file()).unwrap();
        assert!(raw_toml.contains("10.0 GiB"));
        assert!(raw_toml.contains("off"));

        cfg.set_key("inner_wrapper", "").unwrap();
        cfg.save(&paths).unwrap();
        assert_eq!(read_inner_wrapper_fast(&paths), None);
        assert_eq!(Config::load_or_default(&paths).unwrap().inner_wrapper, None);

        fs::write(paths.config_file(), "max_size = \"4G\"\n").unwrap();
        let partial = Config::load_or_default(&paths).unwrap();
        assert_eq!(partial.max_size_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(partial.ttl_secs, Config::default().ttl_secs);
        assert_eq!(partial.debounce_secs, Config::default().debounce_secs);
    }

    #[test]
    fn set_key_supports_all_fields_and_rejects_invalid_inputs() {
        let mut cfg = Config::default();

        cfg.set_key("enabled", "false").unwrap();
        assert!(!cfg.enabled);
        cfg.set_key("incremental_ttl", "12h").unwrap();
        assert_eq!(cfg.incremental_ttl_secs, Some(12 * 3_600));
        cfg.set_key("grace_period", "30m").unwrap();
        assert_eq!(cfg.grace_period_secs, 30 * 60);
        cfg.set_key("scan_grace", "2d").unwrap();
        assert_eq!(cfg.scan_grace_secs, 2 * 86_400);
        cfg.set_key("prune_old_incremental_sessions", "false")
            .unwrap();
        assert!(!cfg.prune_old_incremental_sessions);
        cfg.set_key("debounce_secs", "12").unwrap();
        assert_eq!(cfg.debounce_secs, 12);

        assert!(cfg.set_key("unknown_key", "1").is_err());
        assert!(cfg.set_key("enabled", "maybe").is_err());
        assert!(cfg.set_key("debounce_secs", "not_a_number").is_err());
        assert!(cfg.set_key("max_size", "invalid").is_err());
    }

    #[test]
    fn init_and_uninstall_preserve_comments_and_existing_sccache_with_spaces() {
        let dir = tempdir().unwrap();
        let paths = test_paths(dir.path());
        fs::create_dir_all(&paths.cargo_home).unwrap();

        let legacy_config = paths.cargo_home.join("config");
        let initial_content = concat!(
            "# keep my comment\n",
            "[build]\n",
            "jobs = 8\n",
            "rustc-wrapper = \"C:\\\\Program Files\\\\sccache\\\\sccache.exe\"\n",
        );
        fs::write(&legacy_config, initial_content).unwrap();

        let init = install_cargo_wrapper(&paths, "cargo-slim").unwrap();
        assert_eq!(init.cargo_config_path, legacy_config);
        assert_eq!(init.wrapper_value, "cargo-slim");
        assert_eq!(
            init.preserved_inner_wrapper.as_deref(),
            Some(r"C:\Program Files\sccache\sccache.exe")
        );

        let after_init = fs::read_to_string(&legacy_config).unwrap();
        assert!(after_init.contains("# keep my comment"));
        assert!(after_init.contains("jobs = 8"));
        assert!(after_init.contains("rustc-wrapper = \"cargo-slim\""));

        let restored =
            uninstall_cargo_wrapper(&paths, init.preserved_inner_wrapper.as_deref()).unwrap();
        assert!(restored);

        let after_uninstall = fs::read_to_string(&legacy_config).unwrap();
        assert!(after_uninstall.contains("# keep my comment"));
        assert!(after_uninstall.contains("jobs = 8"));
        let reparsed: DocumentMut = after_uninstall.parse().unwrap();
        assert_eq!(
            reparsed["build"]["rustc-wrapper"].as_str(),
            Some(r"C:\Program Files\sccache\sccache.exe")
        );
    }

    #[test]
    fn install_and_uninstall_when_cargo_config_missing_or_unrelated_wrapper() {
        let dir = tempdir().unwrap();
        let paths = test_paths(dir.path());

        assert!(!uninstall_cargo_wrapper(&paths, None).unwrap());

        let init = install_cargo_wrapper(&paths, "cargo-slim").unwrap();
        assert_eq!(init.cargo_config_path, paths.cargo_home.join("config.toml"));
        assert_eq!(init.preserved_inner_wrapper, None);

        let created = fs::read_to_string(&init.cargo_config_path).unwrap();
        assert!(created.contains("[build]"));
        assert!(created.contains("rustc-wrapper = \"cargo-slim\""));

        assert!(uninstall_cargo_wrapper(&paths, None).unwrap());
        let after_remove = fs::read_to_string(&init.cargo_config_path).unwrap();
        assert!(!after_remove.contains("rustc-wrapper"));

        fs::write(
            &init.cargo_config_path,
            "[build]\nrustc-wrapper = \"sccache\"\n",
        )
        .unwrap();
        assert!(!uninstall_cargo_wrapper(&paths, None).unwrap());
        let untouched = fs::read_to_string(&init.cargo_config_path).unwrap();
        assert!(untouched.contains("rustc-wrapper = \"sccache\""));
    }

    #[test]
    fn is_slim_wrapper_value_recognizes_names_and_paths() {
        assert!(is_slim_wrapper_value("cargo-slim"));
        assert!(is_slim_wrapper_value("cargo-slim.exe"));
        assert!(is_slim_wrapper_value("/usr/local/bin/cargo-slim"));
        assert!(is_slim_wrapper_value(
            r"C:\Users\dev\.cargo\bin\CARGO-SLIM.EXE"
        ));
        assert!(!is_slim_wrapper_value("sccache"));
        assert!(!is_slim_wrapper_value(""));
    }
}
