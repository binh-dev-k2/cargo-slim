use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tempfile::TempDir;

const SLIM_BIN: &str = env!("CARGO_BIN_EXE_cargo-slim");
const VALID_CACHEDIR_TAG: &str =
    "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag.\n";

struct GcTestEnv {
    _dir: TempDir,
    root: PathBuf,
    cargo_home: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
}

impl GcTestEnv {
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

    fn run_slim(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(SLIM_BIN);
        cmd.args(args)
            .env("CARGO_HOME", &self.cargo_home)
            .env("CARGO_SLIM_CONFIG_DIR", &self.config_dir)
            .env("CARGO_SLIM_STATE_DIR", &self.state_dir)
            .env_remove("CARGO_SLIM_DISABLE")
            .env_remove("CARGO_SLIM_ACTIVE");
        cmd.output().expect("execute cargo-slim")
    }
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

fn populate_full_target(
    proj_dir: &Path,
    name: &str,
    mtime_secs: u64,
    payload_scale: usize,
) -> PathBuf {
    fs::create_dir_all(proj_dir).unwrap();
    write_file_with_mtime(
        &proj_dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
            .as_bytes(),
        mtime_secs,
    );
    let target = proj_dir.join("target");
    fs::create_dir_all(&target).unwrap();
    write_file_with_mtime(
        &target.join("CACHEDIR.TAG"),
        VALID_CACHEDIR_TAG.as_bytes(),
        mtime_secs - 500,
    );
    write_file_with_mtime(
        &target
            .join("debug")
            .join("incremental")
            .join("c-1")
            .join("s-1000")
            .join("data.bin"),
        &vec![1u8; 2048 * payload_scale],
        mtime_secs - 100,
    );
    write_file_with_mtime(
        &target
            .join("debug")
            .join("incremental")
            .join("c-1")
            .join("s-2000")
            .join("data.bin"),
        &vec![2u8; 2048 * payload_scale],
        mtime_secs,
    );
    write_file_with_mtime(
        &target.join("doc").join("index.html"),
        &vec![3u8; 2048 * payload_scale],
        mtime_secs,
    );
    write_file_with_mtime(
        &target.join("debug").join("deps").join("lib.rlib"),
        &vec![4u8; 2048 * payload_scale],
        mtime_secs - 50,
    );
    write_file_with_mtime(
        &target.join("release").join("app.bin"),
        &vec![5u8; 4096 * payload_scale],
        mtime_secs,
    );
    target
}

#[test]
fn gc_dry_run_tiered_lru_locked_skip_pin_exclusion_and_older_than() {
    let env = GcTestEnv::new();
    let ws = env.root.join("ws");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // 1) Locked target (oldest: 10d ago), with nested rust-analyzer/.cargo-lock held open.
    let proj_locked = ws.join("proj_locked");
    fs::create_dir_all(&proj_locked).unwrap();
    write_file_with_mtime(
        &proj_locked.join("Cargo.toml"),
        b"[package]\nname = \"proj_locked\"\nversion = \"0.1.0\"\n",
        now - 10 * 86_400,
    );
    let target_locked = proj_locked.join("target");
    write_file_with_mtime(
        &target_locked.join("CACHEDIR.TAG"),
        VALID_CACHEDIR_TAG.as_bytes(),
        now - 10 * 86_400,
    );
    write_file_with_mtime(
        &target_locked.join("debug").join("locked.rlib"),
        &vec![9u8; 1024],
        now - 10 * 86_400,
    );
    let ra_lock_path = target_locked.join("rust-analyzer").join(".cargo-lock");
    write_file_with_mtime(&ra_lock_path, b"", now - 10 * 86_400);
    let lock_handle = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&ra_lock_path)
        .unwrap();
    lock_handle.try_lock().unwrap();

    // 2) Pinned target (5d ago).
    let proj_pinned = ws.join("proj_pinned");
    let target_pinned = populate_full_target(&proj_pinned, "proj_pinned", now - 5 * 86_400, 1);

    // 3) Evictable target (2d ago).
    let proj_evict = ws.join("proj_evict");
    let target_evict = populate_full_target(&proj_evict, "proj_evict", now - 2 * 86_400, 1);

    let ws_str = ws.to_string_lossy().to_string();
    let scan_out = env.run_slim(&["scan", &ws_str]);
    assert!(
        scan_out.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&scan_out.stderr)
    );

    let pinned_str = proj_pinned.to_string_lossy().to_string();
    let pin_out = env.run_slim(&["pin", &pinned_str]);
    assert!(
        pin_out.status.success(),
        "pin failed: {}",
        String::from_utf8_lossy(&pin_out.stderr)
    );

    let status_out = env.run_slim(&["status", "--json"]);
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let pinned_bytes = status_json["pinned_bytes"].as_u64().unwrap();
    let managed_bytes = status_json["managed_bytes"].as_u64().unwrap();
    assert!(
        pinned_bytes >= 12 * 1024,
        "unexpected pinned_bytes: {pinned_bytes}"
    );
    assert!(
        (13 * 1024..16 * 1024).contains(&managed_bytes),
        "managed_bytes must exclude pinned_bytes: {managed_bytes}"
    );

    // Dry run must make zero filesystem changes.
    let dry_out = env.run_slim(&["gc", "--dry-run", "--max-size", "1B", "--ignore-grace"]);
    assert!(
        dry_out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    assert!(target_evict.join("debug").join("incremental").exists());
    assert!(target_evict.join("doc").exists());
    assert!(target_evict.join("release").exists());
    assert!(target_locked.exists());
    assert!(target_pinned.exists());

    // Budget pass: --max-size 10K should evict incremental cache (~4 KiB) from proj_evict
    // while keeping doc/ and release/ intact, and leaving locked & pinned untouched.
    let budget_out = env.run_slim(&["gc", "--max-size", "10K", "--ignore-grace"]);
    assert!(
        budget_out.status.success(),
        "gc budget failed: {}",
        String::from_utf8_lossy(&budget_out.stderr)
    );
    assert!(
        !target_evict.join("debug").join("incremental").exists(),
        "expected incremental cache to be evicted under 10K budget"
    );
    assert!(
        target_evict.join("doc").exists(),
        "doc/ should survive when incremental eviction satisfies budget"
    );
    assert!(target_evict.join("release").exists());
    assert!(target_locked.exists());
    assert!(target_pinned.exists());

    // --older-than 7d must keep 2d-old proj_evict alive (and skip locked 10d-old target).
    let older_7d_out = env.run_slim(&["gc", "--older-than", "7d", "--ignore-grace"]);
    assert!(older_7d_out.status.success());
    assert!(
        target_evict.exists(),
        "2d-old target must survive --older-than 7d"
    );
    assert!(
        target_locked.exists(),
        "locked 10d-old target must be skipped"
    );

    // --older-than off must disable configured TTL so under-budget aged target survives.
    assert!(
        env.run_slim(&["config", "set", "ttl", "1d"])
            .status
            .success()
    );
    let older_off_out = env.run_slim(&[
        "gc",
        "--max-size",
        "1G",
        "--older-than",
        "off",
        "--ignore-grace",
    ]);
    assert!(older_off_out.status.success());
    assert!(
        target_evict.exists(),
        "2d-old under-budget target must survive --older-than off even when config ttl=1d"
    );

    // --older-than 1d must remove 2d-old proj_evict whole target, while keeping locked and pinned.
    let older_1d_out = env.run_slim(&["gc", "--older-than", "1d", "--ignore-grace"]);
    assert!(older_1d_out.status.success());
    assert!(
        !target_evict.exists(),
        "2d-old target should be deleted by --older-than 1d"
    );
    assert!(
        target_locked.exists(),
        "locked target must still be skipped"
    );
    assert!(
        target_pinned.exists(),
        "pinned target must never be deleted"
    );

    drop(lock_handle);
}
