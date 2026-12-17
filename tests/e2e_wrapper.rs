use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const SLIM_BIN: &str = env!("CARGO_BIN_EXE_cargo-slim");

struct TestEnv {
    _dir: TempDir,
    root: PathBuf,
    cargo_home: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
}

impl TestEnv {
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

    fn apply_env(&self, cmd: &mut Command) {
        cmd.env("CARGO_HOME", &self.cargo_home)
            .env("CARGO_SLIM_CONFIG_DIR", &self.config_dir)
            .env("CARGO_SLIM_STATE_DIR", &self.state_dir)
            .env_remove("CARGO_SLIM_DISABLE")
            .env_remove("CARGO_SLIM_ACTIVE")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .env_remove("CARGO_TARGET_DIR");
    }

    fn run_slim(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(SLIM_BIN);
        cmd.args(args);
        self.apply_env(&mut cmd);
        cmd.output().expect("execute cargo-slim")
    }

    fn run_cargo(&self, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(cwd).args(args);
        self.apply_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute cargo")
    }

    fn registry_file(&self) -> PathBuf {
        self.state_dir.join("registry.json")
    }

    fn gc_log_file(&self) -> PathBuf {
        self.state_dir.join("gc.log")
    }
}

fn create_minimal_crate(parent: &Path, name: &str, msg: &str) -> PathBuf {
    let crate_dir = parent.join(name);
    let src_dir = crate_dir.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
    )
    .unwrap();
    fs::write(
        src_dir.join("main.rs"),
        format!("fn main() {{ println!(\"{msg}\"); }}\n"),
    )
    .unwrap();
    crate_dir
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    pred()
}

fn toml_escaped_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "\\\\")
}

#[test]
fn wrapper_registers_real_cargo_build_and_respects_disable_and_corrupt_registry() {
    let env = TestEnv::new();
    let crate_dir = create_minimal_crate(&env.root, "hello_app", "hi");

    let init_out = env.run_slim(&["init"]);
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let cargo_cfg = fs::read_to_string(env.cargo_home.join("config.toml")).unwrap();
    assert!(
        cargo_cfg.contains("rustc-wrapper"),
        "expected rustc-wrapper in cargo config: {cargo_cfg}"
    );

    let build_out = env.run_cargo(&crate_dir, &["build"], &[]);
    assert!(
        build_out.status.success(),
        "cargo build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    let bin_name = format!("hello_app{}", std::env::consts::EXE_SUFFIX);
    let built_bin = crate_dir.join("target").join("debug").join(bin_name);
    let bin_out = Command::new(&built_bin).output().unwrap();
    assert!(bin_out.status.success());
    assert_eq!(String::from_utf8_lossy(&bin_out.stdout).trim(), "hi");

    let canonical_target = cargo_slim::paths::canonical_key(&crate_dir.join("target")).unwrap();
    let registered = wait_until(Duration::from_secs(10), || {
        let Ok(text) = fs::read_to_string(env.registry_file()) else {
            return false;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            return false;
        };
        val["entries"]
            .as_object()
            .is_some_and(|m| m.contains_key(&canonical_target.to_string_lossy().to_string()))
    });
    assert!(registered, "expected target dir to appear in registry.json");

    // Wait for the initial janitor run to finish its gc.log write before mutating registry.json.
    assert!(
        wait_until(Duration::from_secs(10), || env.gc_log_file().exists()),
        "expected initial janitor run to write gc.log"
    );

    // CARGO_SLIM_DISABLE=1 should bypass registration completely.
    fs::remove_file(env.registry_file()).unwrap();
    let active_dir = env.state_dir.join("active");
    if active_dir.exists() {
        fs::remove_dir_all(&active_dir).unwrap();
    }
    fs::write(
        crate_dir.join("src").join("main.rs"),
        "fn main() { println!(\"hi-disabled\"); }\n",
    )
    .unwrap();
    let disabled_build = env.run_cargo(&crate_dir, &["build"], &[("CARGO_SLIM_DISABLE", "1")]);
    assert!(
        disabled_build.status.success(),
        "disabled cargo build failed: {}",
        String::from_utf8_lossy(&disabled_build.stderr)
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !env.registry_file().exists(),
        "registry.json must not be created when CARGO_SLIM_DISABLE=1"
    );

    // Corrupt registry.json must never fail a real cargo build.
    fs::create_dir_all(&env.state_dir).unwrap();
    fs::write(env.registry_file(), "{broken").unwrap();
    if active_dir.exists() {
        fs::remove_dir_all(&active_dir).unwrap();
    }
    fs::write(
        crate_dir.join("src").join("main.rs"),
        "fn main() { println!(\"hi-corrupt\"); }\n",
    )
    .unwrap();
    let corrupt_build = env.run_cargo(&crate_dir, &["build", "--offline"], &[]);
    assert!(
        corrupt_build.status.success(),
        "cargo build failed with corrupt registry.json: {}",
        String::from_utf8_lossy(&corrupt_build.stderr)
    );
    let recovered = wait_until(Duration::from_secs(10), || {
        env.state_dir.join("registry.json.corrupt").exists()
    });
    assert!(
        recovered,
        "expected janitor to recover from corrupt registry.json and back it up"
    );
}

#[test]
fn wrapper_chains_existing_inner_wrapper() {
    let env = TestEnv::new();
    let dummy_src = env.root.join("dummy_wrapper.rs");
    let dummy_bin = env
        .root
        .join(format!("dummy-wrapper{}", std::env::consts::EXE_SUFFIX));
    fs::write(
        &dummy_src,
        r#"
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::{Command, exit};

fn main() {
    let mut args = env::args_os().skip(1);
    let rustc = args.next().expect("missing rustc");
    if let Ok(marker) = env::var("DUMMY_WRAPPER_MARKER") {
        let mut f = OpenOptions::new().create(true).append(true).open(marker).unwrap();
        writeln!(f, "invoked").unwrap();
    }
    let status = Command::new(rustc).args(args).status().unwrap();
    exit(status.code().unwrap_or(1));
}
"#,
    )
    .unwrap();

    let rustc_out = Command::new("rustc")
        .arg(&dummy_src)
        .arg("-o")
        .arg(&dummy_bin)
        .output()
        .expect("compile dummy-wrapper");
    assert!(
        rustc_out.status.success(),
        "failed to compile dummy-wrapper: {}",
        String::from_utf8_lossy(&rustc_out.stderr)
    );

    let dummy_str = dummy_bin.to_string_lossy().to_string();
    fs::write(
        env.cargo_home.join("config.toml"),
        format!(
            "[build]\nrustc-wrapper = \"{}\"\n",
            toml_escaped_path(&dummy_bin)
        ),
    )
    .unwrap();

    let init_out = env.run_slim(&["init"]);
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let slim_cfg = fs::read_to_string(env.config_dir.join("config.toml")).unwrap();
    let parsed_slim: toml::Value = slim_cfg.parse().unwrap();
    assert_eq!(
        parsed_slim["inner_wrapper"].as_str(),
        Some(dummy_str.as_str())
    );

    let crate_dir = create_minimal_crate(&env.root, "chained_app", "chained");
    let marker = env.root.join("dummy_marker.txt");
    let marker_str = marker.to_string_lossy().to_string();

    let build_out = env.run_cargo(
        &crate_dir,
        &["build"],
        &[("DUMMY_WRAPPER_MARKER", &marker_str)],
    );
    assert!(
        build_out.status.success(),
        "chained cargo build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(
        marker.exists() && fs::read_to_string(&marker).unwrap().contains("invoked"),
        "expected dummy-wrapper marker to be written"
    );

    let canonical_target = cargo_slim::paths::canonical_key(&crate_dir.join("target")).unwrap();
    let registered = wait_until(Duration::from_secs(10), || {
        let Ok(text) = fs::read_to_string(env.registry_file()) else {
            return false;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            return false;
        };
        val["entries"]
            .as_object()
            .is_some_and(|m| m.contains_key(&canonical_target.to_string_lossy().to_string()))
    });
    assert!(registered, "expected chained target to be registered");

    // Wait for background janitor to finish before uninstalling/dropping tempdir.
    let _ = wait_until(Duration::from_secs(10), || env.gc_log_file().exists());

    let uninstall_out = env.run_slim(&["uninstall"]);
    assert!(uninstall_out.status.success());

    let restored_cfg = fs::read_to_string(env.cargo_home.join("config.toml")).unwrap();
    let parsed_cargo: toml::Value = restored_cfg.parse().unwrap();
    assert_eq!(
        parsed_cargo["build"]["rustc-wrapper"].as_str(),
        Some(dummy_str.as_str())
    );
}

fn set_file_mtime(path: &Path, secs_ago: u64) {
    let ts = std::time::SystemTime::now() - Duration::from_secs(secs_ago);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(ts)
        .unwrap();
}

#[test]
fn zero_debounce_triggers_background_janitor_to_enforce_max_size() {
    let env = TestEnv::new();
    assert!(env.run_slim(&["init"]).status.success());

    let active_app = create_minimal_crate(&env.root, "active_app", "v1");
    let first_build = env.run_cargo(&active_app, &["build"], &[]);
    assert!(
        first_build.status.success(),
        "initial cargo build failed: {}",
        String::from_utf8_lossy(&first_build.stderr)
    );
    assert!(
        wait_until(Duration::from_secs(10), || env.gc_log_file().exists()),
        "expected initial janitor run to write gc.log"
    );
    let initial_log_lines = fs::read_to_string(env.gc_log_file())
        .unwrap()
        .lines()
        .count();

    // Immediately configure debounce_secs=0 and tight max_size (stamp is <5s old).
    for (k, v) in [
        ("debounce_secs", "0"),
        ("max_size", "1K"),
        ("grace_period", "60s"),
        ("scan_grace", "0s"),
    ] {
        let out = env.run_slim(&["config", "set", k, v]);
        assert!(
            out.status.success(),
            "config set {k}={v} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Create an aged second target (2h old, 8 KiB) and register it via scan.
    let old_proj = env.root.join("aged_app");
    let old_target = old_proj.join("target");
    let old_deps = old_target.join("debug").join("deps");
    fs::create_dir_all(&old_deps).unwrap();
    fs::write(
        old_proj.join("Cargo.toml"),
        "[package]\nname = \"aged_app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let tag_path = old_target.join("CACHEDIR.TAG");
    fs::write(
        &tag_path,
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by Cargo.\n",
    )
    .unwrap();
    let rlib_path = old_deps.join("aged.rlib");
    fs::write(&rlib_path, vec![0xabu8; 8192]).unwrap();
    set_file_mtime(&tag_path, 7_200);
    set_file_mtime(&rlib_path, 7_200);

    let old_proj_str = old_proj.to_string_lossy().to_string();
    let scan_out = env.run_slim(&["scan", &old_proj_str]);
    assert!(
        scan_out.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&scan_out.stderr)
    );
    assert!(old_target.exists());

    // Trigger a second real cargo build immediately; debounce_secs=0 must spawn janitor.
    fs::write(
        active_app.join("src").join("main.rs"),
        "fn main() { println!(\"v2\"); }\n",
    )
    .unwrap();
    let second_build = env.run_cargo(&active_app, &["build", "--offline"], &[]);
    assert!(
        second_build.status.success(),
        "second cargo build failed: {}",
        String::from_utf8_lossy(&second_build.stderr)
    );

    let evicted = wait_until(Duration::from_secs(15), || {
        let log_lines = fs::read_to_string(env.gc_log_file())
            .map(|s| s.lines().count())
            .unwrap_or(0);
        !old_target.exists() && log_lines > initial_log_lines
    });
    assert!(
        evicted,
        "expected background janitor with debounce_secs=0 to evict aged_app/target and append gc.log"
    );
    assert!(
        active_app.join("target").exists(),
        "active_app target within grace_period should remain intact"
    );
}
