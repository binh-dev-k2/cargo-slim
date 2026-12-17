use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use crate::config::{Config, is_slim_wrapper_value, read_inner_wrapper_fast};
use crate::paths::AppPaths;
use crate::registry::with_registry_lock;
use crate::safety::validate_target_dir;

pub(super) fn run_doctor(paths: &AppPaths) -> anyhow::Result<()> {
    let cfg = Config::load_or_default(paths)?;
    let (cargo_ok, cargo_msg) = check_cargo_wrapper(paths);
    let path_hit = find_on_path("cargo-slim");
    let (inner_ok, inner_msg) = check_inner_wrapper(paths, &cfg);
    let disable_set = is_disable_env_set();
    let (cfg_dir_ok, cfg_dir_msg) = check_dir_writable(&paths.config_dir, "config_dir");
    let (state_dir_ok, state_dir_msg) = check_dir_writable(&paths.state_dir, "state_dir");
    let (pruned, remaining) = prune_dead_registry_entries(paths)?;

    print_check(cargo_ok, "cargo-config", &cargo_msg);
    match path_hit {
        Some(p) => print_check(true, "PATH", &format!("found at {}", p.display())),
        None => print_check(false, "PATH", "cargo-slim not found on PATH"),
    }
    print_check(inner_ok, "inner_wrapper", &inner_msg);
    print_check(
        !disable_set,
        "CARGO_SLIM_DISABLE",
        if disable_set {
            "set (wrapper tracking/GC disabled)"
        } else {
            "not set"
        },
    );
    print_check(cfg_dir_ok, "config_dir", &cfg_dir_msg);
    print_check(state_dir_ok, "state_dir", &state_dir_msg);
    print_check(
        true,
        "registry",
        &format!("pruned {pruned} dead/missing entries, {remaining} valid entries remain"),
    );
    Ok(())
}

pub(super) fn find_on_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        #[cfg(windows)]
        let candidates = [dir.join(format!("{bin_name}.exe")), dir.join(bin_name)];
        #[cfg(not(windows))]
        let candidates = [dir.join(bin_name)];

        for candidate in candidates {
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn print_check(ok: bool, name: &str, detail: &str) {
    let tag = if ok { "PASS" } else { "WARN" };
    println!("[{tag}] {name}: {detail}");
}

fn check_cargo_wrapper(paths: &AppPaths) -> (bool, String) {
    let cfg_path = paths.cargo_config_file();
    let Ok(contents) = fs::read_to_string(&cfg_path) else {
        return (false, format!("missing {}", cfg_path.display()));
    };
    let Ok(parsed) = contents.parse::<toml::Value>() else {
        return (false, format!("invalid TOML in {}", cfg_path.display()));
    };
    let wrapper = parsed
        .get("build")
        .and_then(|b| b.get("rustc-wrapper"))
        .and_then(|v| v.as_str());
    match wrapper {
        Some(val) if is_slim_wrapper_value(val) => (
            true,
            format!("rustc-wrapper = \"{val}\" in {}", cfg_path.display()),
        ),
        Some(val) => (
            false,
            format!("rustc-wrapper is \"{val}\" (not cargo-slim)"),
        ),
        None => (
            false,
            format!("rustc-wrapper not set in {}", cfg_path.display()),
        ),
    }
}

fn check_inner_wrapper(paths: &AppPaths, cfg: &Config) -> (bool, String) {
    let Some(inner) = cfg.inner_wrapper.as_deref() else {
        return (true, "none configured".to_owned());
    };
    let resolves = if inner.contains(['/', '\\']) {
        Path::new(inner).is_file()
    } else {
        find_on_path(inner).is_some()
    };
    let mirror_ok = read_inner_wrapper_fast(paths).as_deref() == Some(inner);
    if resolves && mirror_ok {
        (true, format!("\"{inner}\" resolves and mirror is synced"))
    } else if !resolves {
        (
            false,
            format!("\"{inner}\" could not be resolved on disk or PATH"),
        )
    } else {
        (
            false,
            format!("\"{inner}\" resolves, but state mirror is out of sync"),
        )
    }
}

fn check_dir_writable(dir: &Path, label: &str) -> (bool, String) {
    if let Err(err) = fs::create_dir_all(dir) {
        return (
            false,
            format!("{label} ({}) not creatable: {err}", dir.display()),
        );
    }
    let probe = dir.join(format!(".doctor-probe-{}", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            (true, format!("{} is writable", dir.display()))
        }
        Err(err) => (false, format!("{} not writable: {err}", dir.display())),
    }
}

fn prune_dead_registry_entries(paths: &AppPaths) -> anyhow::Result<(usize, usize)> {
    with_registry_lock(paths, |reg| {
        let before = reg.entries.len();
        reg.entries
            .retain(|path, _| path.exists() && validate_target_dir(path).is_ok());
        let after = reg.entries.len();
        Ok((before.saturating_sub(after), after))
    })
}

fn is_disable_env_set() -> bool {
    std::env::var("CARGO_SLIM_DISABLE").is_ok_and(|val| {
        matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}
