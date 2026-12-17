use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SLIM_BIN: &str = env!("CARGO_BIN_EXE_cargo-slim");
const VALID_CACHEDIR_TAG: &str =
    "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag.\n";

struct CliTestEnv {
    _dir: TempDir,
    root: PathBuf,
    cargo_home: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
}

impl CliTestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create tempdir");
        let root = dir.path().to_path_buf();
        let cargo_home = root.join("cargo_home");
        let config_dir = root.join("slim_config");
        let state_dir = root.join("slim_state");
        fs::create_dir_all(&cargo_home).unwrap();
        Self {
            _dir: dir,
            root,
            cargo_home,
            config_dir,
            state_dir,
        }
    }

    fn run_slim(&self, args: &[&str], cwd: Option<&Path>) -> Output {
        let mut cmd = Command::new(SLIM_BIN);
        cmd.args(args)
            .env("CARGO_HOME", &self.cargo_home)
            .env("CARGO_SLIM_CONFIG_DIR", &self.config_dir)
            .env("CARGO_SLIM_STATE_DIR", &self.state_dir)
            .env_remove("CARGO_SLIM_DISABLE")
            .env_remove("CARGO_SLIM_ACTIVE");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.output().expect("execute cargo-slim")
    }
}

fn create_target_project(ws: &Path, name: &str, payload_bytes: usize) -> (PathBuf, PathBuf) {
    let proj = ws.join(name);
    let target = proj.join("target");
    let deps = target.join("debug").join("deps");
    fs::create_dir_all(&deps).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
    )
    .unwrap();
    fs::write(target.join("CACHEDIR.TAG"), VALID_CACHEDIR_TAG).unwrap();
    fs::write(deps.join("lib.rlib"), vec![7u8; payload_bytes]).unwrap();
    (proj, target)
}

#[test]
fn full_cli_lifecycle_init_status_pin_config_doctor_uninstall() {
    let env = CliTestEnv::new();
    let ws = env.root.join("workspace");
    let (proj_a, target_a) = create_target_project(&ws, "alpha", 4096);
    let (_proj_b, target_b) = create_target_project(&ws, "beta", 2048);

    let ws_str = ws.to_string_lossy().to_string();
    let init_out = env.run_slim(&["init", "--max-size", "5G", "--scan", &ws_str], None);
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    // status --json before pin
    let status_out = env.run_slim(&["status", "--json"], None);
    assert!(status_out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(
        json["max_size_bytes"].as_u64().unwrap(),
        5 * 1024 * 1024 * 1024
    );
    assert_eq!(json["pinned_bytes"].as_u64().unwrap(), 0);
    assert!(json["managed_bytes"].as_u64().unwrap() >= 6144);
    assert_eq!(json["projects"].as_array().unwrap().len(), 2);

    // pin alpha via cwd (default PATH argument)
    let pin_out = env.run_slim(&["pin"], Some(&proj_a));
    assert!(
        pin_out.status.success(),
        "pin failed: {}",
        String::from_utf8_lossy(&pin_out.stderr)
    );

    let status_pinned = env.run_slim(&["status", "--json"], None);
    assert!(status_pinned.status.success());
    let json_pinned: serde_json::Value = serde_json::from_slice(&status_pinned.stdout).unwrap();
    let pinned_bytes = json_pinned["pinned_bytes"].as_u64().unwrap();
    let managed_bytes = json_pinned["managed_bytes"].as_u64().unwrap();
    assert!(pinned_bytes >= 4096);
    assert!(managed_bytes >= 2048 && managed_bytes < pinned_bytes);
    let alpha_entry = json_pinned["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["pinned"].as_bool() == Some(true))
        .expect("expected pinned entry");
    assert_eq!(alpha_entry["state"].as_str(), Some("pinned"));
    assert_eq!(alpha_entry["exists"].as_bool(), Some(true));

    // unpin alpha by explicit target path
    let target_a_str = target_a.to_string_lossy().to_string();
    let unpin_out = env.run_slim(&["unpin", &target_a_str], None);
    assert!(
        unpin_out.status.success(),
        "unpin failed: {}",
        String::from_utf8_lossy(&unpin_out.stderr)
    );
    let status_unpinned = env.run_slim(&["status", "--json"], None);
    let json_unpinned: serde_json::Value = serde_json::from_slice(&status_unpinned.stdout).unwrap();
    assert_eq!(json_unpinned["pinned_bytes"].as_u64().unwrap(), 0);

    // config set ttl 7d + config show
    let set_out = env.run_slim(&["config", "set", "ttl", "7d"], None);
    assert!(set_out.status.success());
    let show_out = env.run_slim(&["config", "show"], None);
    assert!(show_out.status.success());
    let show_txt = String::from_utf8_lossy(&show_out.stdout);
    assert!(show_txt.contains("max_size = 5.0 GiB"), "got: {show_txt}");
    assert!(show_txt.contains("ttl = 7d"), "got: {show_txt}");

    // Delete beta's target dir, run doctor, and verify doctor prunes dead registry entry.
    fs::remove_dir_all(&target_b).unwrap();
    let doctor_out = env.run_slim(&["doctor"], None);
    assert!(
        doctor_out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor_txt = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(doctor_txt.contains("pruned 1"), "got: {doctor_txt}");

    let status_after_doc = env.run_slim(&["status", "--json"], None);
    let json_after_doc: serde_json::Value =
        serde_json::from_slice(&status_after_doc.stdout).unwrap();
    assert_eq!(json_after_doc["projects"].as_array().unwrap().len(), 1);

    // scan with only missing/invalid roots warns to stderr and exits non-zero.
    let missing_scan = env.root.join("nonexistent_scan_root");
    let bad_scan_out = env.run_slim(&["scan", &missing_scan.to_string_lossy()], None);
    assert!(!bad_scan_out.status.success());
    let bad_scan_err = String::from_utf8_lossy(&bad_scan_out.stderr);
    assert!(
        bad_scan_err.contains("warning: skipping scan root"),
        "expected warning on stderr, got: {bad_scan_err}"
    );

    // uninstall --purge-state restores Cargo config and removes config/state dirs
    let uninstall_out = env.run_slim(&["uninstall", "--purge-state"], None);
    assert!(
        uninstall_out.status.success(),
        "uninstall failed: {}",
        String::from_utf8_lossy(&uninstall_out.stderr)
    );
    let cargo_cfg = fs::read_to_string(env.cargo_home.join("config.toml")).unwrap();
    assert!(
        !cargo_cfg.contains("rustc-wrapper"),
        "expected rustc-wrapper removed: {cargo_cfg}"
    );
    assert!(!env.config_dir.exists(), "config_dir should be purged");
    assert!(!env.state_dir.exists(), "state_dir should be purged");
}
