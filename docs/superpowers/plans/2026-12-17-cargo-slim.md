# `cargo-slim` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `cargo-slim`, a publishable cross-platform single-binary Rust tool (`cargo slim <cmd>` + `rustc-wrapper = "cargo-slim"`) that automatically enforces a global LRU disk budget and TTL across all Rust `target/` directories on a developer's machine without ever breaking builds.

**Architecture:** A single binary checks raw `args_os()` before initializing `clap` so Cargo's `rustc-wrapper` invocations take a sub-millisecond fast path that debounces per build session, spawns a detached background `janitor`, and delegates immediately to `rustc` (or a preserved `inner_wrapper` like `sccache`). The short-lived `janitor` records project usage in an atomic `registry.json`, waits for `target/.cargo-lock` (and nested IDE locks) to clear, trims obsolete `incremental/` sessions locally, and runs a 4-pass tiered LRU garbage collector over unpinned projects to enforce `max_size` and `ttl`.

**Tech Stack:** Rust (Edition 2024, MSRV 1.89, stdlib `std::fs::File::try_lock()`), `clap` (derive), `serde`, `serde_json`, `toml`, `toml_edit`, `directories`, `walkdir`, `thiserror`, `anyhow`, `tempfile` (dev-dependency).

**Spec:** `docs/superpowers/specs/2026-12-17-cargo-slim-design.md`

---

## Global Constraints

- Rust Edition 2024, MSRV `1.89` (use stdlib `std::fs::File::try_lock()` / `lock()`, zero unsafe locking crates).
- Cross-platform: Windows, macOS, and Linux — no OS-specific daemon/service registration and no root privileges required.
- Single binary `cargo-slim` (plus library crate `cargo_slim` exposing modules for hermetic integration testing).
- Wrapper mode MUST dispatch BEFORE `clap` initialization and MUST NEVER fail a Cargo build on any internal `cargo-slim` error.
- Defaults pinned by spec: `enabled = true`, `max_size = 15 GiB`, `ttl = 14d`, `incremental_ttl = 3d`, `grace_period = 1h`, `scan_grace = 24h`, `prune_old_incremental_sessions = true`, `debounce_secs = 5`, `settle_secs = 3`, `lock_wait_timeout_secs = 120`, `gc_log_max_bytes = 1 MiB`.
- Pinned projects are excluded from `managed_bytes` when comparing against `max_size` and displayed separately in `status`.
- Nested Cargo targets (`target/rust-analyzer`, `target/llvm-cov-target`, `target/flycheck*`) roll up to the outermost Cargo-marked `target/` ancestor; all `.cargo-lock` files up to depth 2 inside `target_dir` must be checked before deletion.
- Zero-mock tests: integration tests run against real temp directories and real `cargo build` invocations using `CARGO_SLIM_CONFIG_DIR`, `CARGO_SLIM_STATE_DIR`, and `CARGO_HOME` overrides.

## Review Focus

1. **Corrupted `registry.json` during builds or GC:** Corrupt/truncated JSON must never fail `rustc` execution in wrapper mode; `Registry::load` must back up the bad file to `registry.json.corrupt` and recover cleanly with an empty registry. *(Pinned in Task 4 & Task 7)*
2. **Legacy `~/.cargo/config` (no `.toml` extension) and existing `rustc-wrapper` paths with spaces (e.g. `sccache` on Windows):** `init` / `uninstall` must edit whichever Cargo config file is active without stripping comments, and preserve/restore `inner_wrapper` paths verbatim including spaces. *(Pinned in Task 2)*
3. **Windows `\\?\` extended canonical paths & case differences:** Canonicalized paths (`\\?\D:\...`) vs CLI/env paths (`d:\...`) must normalize identically in registry lookups, `pin`/`unpin`, and deduplication. *(Pinned in Task 1 & Task 4)*
4. **Symlinked `target/` or misconfigured `CARGO_TARGET_DIR=.` (pointing to a dir containing `Cargo.toml` or `.git`):** Must be rejected by the Target Safety Guard across wrapper, scan, and GC — never registered or deleted. *(Pinned in Task 3 & Task 6)*
5. **Parallel `rustc` stamp race & active nested `target/rust-analyzer/.cargo-lock`:** Concurrent wrapper calls must not error on stamp creation, and GC Pass 2 / Pass 4 must skip any `target/` whose nested `.cargo-lock` (up to depth 2) is held. *(Pinned in Task 3, Task 5 & Task 7)*

---

## File Structure

```text
D:\Codetool\laragon\www\WORK\cargo-slim/
├── Cargo.toml
├── .gitignore
├── LICENSE-MIT
├── LICENSE-APACHE
├── README.md
├── .github/workflows/ci.yml
├── src/
│   ├── lib.rs        # Module exports for binary and integration tests
│   ├── main.rs       # Raw args_os() dual-mode router before clap
│   ├── paths.rs      # AppPaths (config/state/cargo_home) + cross-platform path normalization
│   ├── units.rs      # Human byte-size & optional duration ("14d", "off") parsing/formatting
│   ├── config.rs     # Config schema (config.toml), inner_wrapper fast-path file, ~/.cargo/config.toml toml_edit
│   ├── safety.rs     # Target Safety Guard, outer-target roll-up, depth-2 lock acquisition, Windows-safe deletion
│   ├── registry.rs   # Registry v1 (registry.json), atomic save, corrupt recovery, TargetState, dir measurement
│   ├── gc.rs         # Pure Stage 1 + Stage 2 planner (GcPlan) and lock-safe executor (GcReport)
│   ├── scan.rs       # Workspace scanner (outer target/, mtime inference, 24h scan_grace_until)
│   ├── wrapper.rs    # Fast-path rustc-wrapper, --out-dir parser, stamp debounce, detached janitor spawn, chaining
│   ├── janitor.rs    # Singleton janitor, .cargo-lock poller + settle window, GC runner, rotating gc.log
│   └── cli.rs        # clap commands (init, uninstall, status, gc, scan, pin, unpin, config, doctor, janitor)
└── tests/
    ├── e2e_wrapper.rs
    ├── e2e_gc.rs
    └── e2e_cli.rs
```

---

### Task 1: Project Scaffolding, `paths`, and `units`

**Files:**
- Create: `Cargo.toml`
- Create: `.gitignore`
- Create: `src/lib.rs`
- Create: `src/paths.rs`
- Create: `src/units.rs`

**Interfaces:**
- Consumes: none (foundation task)
- Produces:
  - `paths::AppPaths { pub config_dir: PathBuf, pub state_dir: PathBuf, pub cargo_home: PathBuf }`
  - `paths::AppPaths::resolve() -> anyhow::Result<Self>` (honors `CARGO_SLIM_CONFIG_DIR`, `CARGO_SLIM_STATE_DIR`, `CARGO_HOME`)
  - `paths::AppPaths::config_file(&self) -> PathBuf` (`config.toml`)
  - `paths::AppPaths::registry_file(&self) -> PathBuf` (`registry.json`)
  - `paths::AppPaths::registry_lock_file(&self) -> PathBuf` (`registry.lock`)
  - `paths::AppPaths::janitor_lock_file(&self) -> PathBuf` (`janitor.lock`)
  - `paths::AppPaths::inner_wrapper_file(&self) -> PathBuf` (`inner_wrapper`)
  - `paths::AppPaths::active_dir(&self) -> PathBuf` (`active/`)
  - `paths::AppPaths::gc_log_file(&self) -> PathBuf` (`gc.log`)
  - `paths::AppPaths::cargo_config_file(&self) -> PathBuf` (returns `<cargo_home>/config` if that file exists and `config.toml` does not, else `<cargo_home>/config.toml`)
  - `paths::normalize_path(path: &Path) -> PathBuf` (strips Windows `\\?\` verbatim prefix and normalizes drive letter uppercase on Windows; preserves path on Unix)
  - `paths::canonical_key(path: &Path) -> std::io::Result<PathBuf>` (`canonicalize` + `normalize_path`)
  - `units::parse_byte_size(input: &str) -> Result<u64, UnitParseError>` (supports `B`, `K`/`KB`/`KiB`, `M`/`MB`/`MiB`, `G`/`GB`/`GiB`, `T`/`TB`/`TiB`, case-insensitive, whitespace-tolerant; binary powers for `K`/`KiB`/`M`/`MiB`/`G`/`GiB`/`T`/`TiB`, decimal for `KB`/`MB`/`GB`/`TB`)
  - `units::format_byte_size(bytes: u64) -> String` (e.g., `"15.0 GiB"`, `"512.0 MiB"`, `"0 B"`)
  - `units::parse_optional_duration_secs(input: &str) -> Result<Option<u64>, UnitParseError>` (`"off"`/`"none"`/`"0"` → `Ok(None)`; supports `s`, `m`, `h`, `d`, `w`)
  - `units::format_duration_secs(secs: u64) -> String` (e.g., `"14d"`, `"3h"`, `"45m"`, `"10s"`)

- [ ] **Step 1: Initialize git repo, `.gitignore`, `Cargo.toml`, and minimal `src/lib.rs`**
  - Initialize `git init` in `D:\Codetool\laragon\www\WORK\cargo-slim`.
  - Create `.gitignore` ignoring `/target`, `*.rs.bk`, `.DS_Store`.
  - Create `Cargo.toml` with `name = "cargo-slim"`, `version = "0.1.0"`, `edition = "2024"`, `rust-version = "1.89"`, `license = "MIT OR Apache-2.0"`, `[lib] name = "cargo_slim"`, `[[bin]] name = "cargo-slim" path = "src/main.rs"` (add a temporary empty `fn main() {}` stub in `src/main.rs` until Task 7), dependencies: `anyhow`, `clap` (`features = ["derive"]`), `directories`, `serde` (`features = ["derive"]`), `serde_json`, `thiserror`, `toml`, `toml_edit`, `walkdir`; dev-dependency: `tempfile`.

- [ ] **Step 2: Write failing unit tests in `src/units.rs` and `src/paths.rs`**

```rust
// src/units.rs #[cfg(test)]
#[test]
fn parses_byte_sizes_binary_and_decimal() {
    assert_eq!(parse_byte_size("15G").unwrap(), 15 * 1024 * 1024 * 1024);
    assert_eq!(parse_byte_size("15 GiB").unwrap(), 15 * 1024 * 1024 * 1024);
    assert_eq!(parse_byte_size("1.5G").unwrap(), 1_610_612_736);
    assert_eq!(parse_byte_size("500MB").unwrap(), 500_000_000);
    assert_eq!(parse_byte_size("1024B").unwrap(), 1024);
    assert!(parse_byte_size("").is_err());
    assert!(parse_byte_size("-5G").is_err());
}

#[test]
fn parses_optional_durations() {
    assert_eq!(parse_optional_duration_secs("14d").unwrap(), Some(14 * 86_400));
    assert_eq!(parse_optional_duration_secs("3d").unwrap(), Some(3 * 86_400));
    assert_eq!(parse_optional_duration_secs("1h").unwrap(), Some(3_600));
    assert_eq!(parse_optional_duration_secs("off").unwrap(), None);
    assert_eq!(parse_optional_duration_secs("0").unwrap(), None);
    assert!(parse_optional_duration_secs("abc").is_err());
}

// src/paths.rs #[cfg(test)]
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
    }
    #[cfg(not(windows))]
    {
        assert_eq!(
            normalize_path(Path::new("/tmp/proj/target")),
            PathBuf::from("/tmp/proj/target")
        );
    }
}

#[test]
fn cargo_config_prefers_legacy_file_when_only_legacy_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let legacy = tmp.path().join("config");
    std::fs::write(&legacy, "[build]\n").unwrap();
    let paths = AppPaths {
        config_dir: tmp.path().join("cfg"),
        state_dir: tmp.path().join("state"),
        cargo_home: tmp.path().to_path_buf(),
    };
    assert_eq!(paths.cargo_config_file(), legacy);
}
```

- [ ] **Step 3: Run tests to verify they fail**
  - Run: `cargo test --lib`
  - Expected: FAIL (unimplemented functions).

- [ ] **Step 4: Implement `src/paths.rs` and `src/units.rs`, expose in `src/lib.rs`**
  - Implement `AppPaths`, `normalize_path`, `canonical_key`, `UnitParseError`, byte-size and duration parsers/formatters matching the exact `Interfaces` block above.

- [ ] **Step 5: Run tests and verify pass**
  - Run: `cargo test --lib`
  - Expected: PASS (all unit tests in `units` and `paths`).

- [ ] **Step 6: Commit**
  - Run: `git add Cargo.toml .gitignore src/lib.rs src/main.rs src/paths.rs src/units.rs`
  - Run: `git commit -m "feat: scaffold crate with AppPaths and human size/duration parsers"`

---

### Task 2: Configuration & `~/.cargo/config.toml` Integration (`config.rs`)

**Files:**
- Create: `src/config.rs`
- Modify: `src/lib.rs` (export `pub mod config;`)

**Interfaces:**
- Consumes: `paths::AppPaths`, `units::{parse_byte_size, format_byte_size, parse_optional_duration_secs, format_duration_secs}`
- Produces:
  - `config::Config`:
    - `pub enabled: bool` (default `true`)
    - `pub max_size_bytes: u64` (default `15 * 1024^3`)
    - `pub ttl_secs: Option<u64>` (default `Some(14 * 86_400)`)
    - `pub incremental_ttl_secs: Option<u64>` (default `Some(3 * 86_400)`)
    - `pub grace_period_secs: u64` (default `3_600`)
    - `pub scan_grace_secs: u64` (default `24 * 3_600`)
    - `pub prune_old_incremental_sessions: bool` (default `true`)
    - `pub debounce_secs: u64` (default `5`)
    - `pub inner_wrapper: Option<String>` (default `None`)
  - `config::Config::load_or_default(paths: &AppPaths) -> anyhow::Result<Self>`
  - `config::Config::save(&self, paths: &AppPaths) -> anyhow::Result<()>` (writes human-readable `config.toml` with `"15.0 GiB"`, `"14d"`, etc. AND syncs `<state_dir>/inner_wrapper` plain-text mirror)
  - `config::Config::set_key(&mut self, key: &str, value: &str) -> anyhow::Result<()>` (supports `enabled`, `max_size`, `ttl`, `incremental_ttl`, `grace_period`, `prune_old_incremental_sessions`, `debounce_secs`, `inner_wrapper`)
  - `config::read_inner_wrapper_fast(paths: &AppPaths) -> Option<String>` (single `read_to_string` of `<state_dir>/inner_wrapper`, trimmed, `None` if missing/empty)
  - `config::CargoConfigInitResult { pub cargo_config_path: PathBuf, pub wrapper_value: String, pub preserved_inner_wrapper: Option<String> }`
  - `config::install_cargo_wrapper(paths: &AppPaths, wrapper_value: &str) -> anyhow::Result<CargoConfigInitResult>` (format-preserving `toml_edit` edit; preserves existing non-`cargo-slim` `rustc-wrapper` into `preserved_inner_wrapper`)
  - `config::uninstall_cargo_wrapper(paths: &AppPaths, restore_inner: Option<&str>) -> anyhow::Result<bool>` (returns `true` if modified; restores `restore_inner` or removes `rustc-wrapper` key without touching comments/other settings)
  - `config::is_slim_wrapper_value(val: &str) -> bool` (matches `"cargo-slim"`, `"cargo-slim.exe"`, or any path whose file stem is `"cargo-slim"`)

- [ ] **Step 1: Write failing unit tests in `src/config.rs`**

```rust
#[test]
fn config_roundtrip_and_inner_wrapper_mirror() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = test_paths(tmp.path());
    let mut cfg = Config::default();
    cfg.set_key("max_size", "10G").unwrap();
    cfg.set_key("ttl", "off").unwrap();
    cfg.set_key("inner_wrapper", r"C:\Program Files\sccache\sccache.exe").unwrap();
    cfg.save(&paths).unwrap();

    let loaded = Config::load_or_default(&paths).unwrap();
    assert_eq!(loaded.max_size_bytes, 10 * 1024 * 1024 * 1024);
    assert_eq!(loaded.ttl_secs, None);
    assert_eq!(
        read_inner_wrapper_fast(&paths).as_deref(),
        Some(r"C:\Program Files\sccache\sccache.exe")
    );
}

#[test]
fn init_and_uninstall_preserve_comments_and_existing_sccache_with_spaces() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = test_paths(tmp.path());
    std::fs::create_dir_all(&paths.cargo_home).unwrap();
    let cfg_path = paths.cargo_home.join("config"); // legacy extensionless file (Review Focus #2)
    let original = "# keep my comment\n[build]\nrustc-wrapper = \"C:\\\\Program Files\\\\sccache\\\\sccache.exe\"\njobs = 8\n";
    std::fs::write(&cfg_path, original).unwrap();

    let res = install_cargo_wrapper(&paths, "cargo-slim").unwrap();
    assert_eq!(res.cargo_config_path, cfg_path);
    assert_eq!(
        res.preserved_inner_wrapper.as_deref(),
        Some(r"C:\Program Files\sccache\sccache.exe")
    );
    let after_init = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(after_init.contains("# keep my comment"));
    assert!(after_init.contains("jobs = 8"));
    assert!(after_init.contains("rustc-wrapper = \"cargo-slim\""));

    let changed = uninstall_cargo_wrapper(&paths, res.preserved_inner_wrapper.as_deref()).unwrap();
    assert!(changed);
    let after_uninstall = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(after_uninstall.contains("# keep my comment"));
    assert!(after_uninstall.contains("sccache.exe"));
    assert!(!after_uninstall.contains("cargo-slim"));
}
```

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test --lib config`
  - Expected: FAIL.

- [ ] **Step 3: Implement `src/config.rs` and export in `src/lib.rs`**
  - Store human-friendly strings in `config.toml` via an internal serializable DTO (`ConfigFile`) converting to/from `Config`.
  - Use `toml_edit::DocumentMut` for `install_cargo_wrapper` and `uninstall_cargo_wrapper`. Write `config.toml`, `inner_wrapper`, and Cargo config atomically (write sibling temp file + rename).

- [ ] **Step 4: Run tests and verify pass**
  - Run: `cargo test --lib config`
  - Expected: PASS.

- [ ] **Step 5: Commit**
  - Run: `git add src/config.rs src/lib.rs`
  - Run: `git commit -m "feat: add config schema and format-preserving cargo config integration"`

---

### Task 3: Target Safety Guard & Lock-Safe Deletion (`safety.rs`)

**Files:**
- Create: `src/safety.rs`
- Modify: `src/lib.rs` (export `pub mod safety;`)

**Interfaces:**
- Consumes: `paths::{normalize_path, canonical_key}`
- Produces:
  - `safety::SafetyError` (enum via `thiserror`: `NotFound`, `IsSymlink`, `MissingCargoMarker`, `ContainsProjectFiles`, `ForbiddenRootOrHome`, `TargetLocked`)
  - `safety::has_cargo_target_marker(dir: &Path) -> bool` (checks `CACHEDIR.TAG` starting with `"Signature: 8a477f597d28d172789f06886806bc55"`, OR `.rustc_info.json`, OR `.cargo-lock`)
  - `safety::validate_target_dir(path: &Path) -> Result<PathBuf, SafetyError>` (checks symlink on `path` via `symlink_metadata`, canonicalizes, rejects filesystem root / user home / presence of `Cargo.toml` or `.git`, requires `has_cargo_target_marker`)
  - `safety::find_outer_target_dir(start: &Path) -> Option<PathBuf>` (walks upward up to 6 levels from `start`, recording the **outermost** ancestor that passes `validate_target_dir` — rolling up nested targets like `target/rust-analyzer` and `target/llvm-cov-target`)
  - `safety::TargetLocks` (RAII struct holding open exclusive-locked `File` handles for `<target_dir>/.cargo-lock` and all nested `<target_dir>/*/.cargo-lock` & `<target_dir>/*/*/.cargo-lock` up to depth 2; releases locks on `Drop`)
  - `safety::TargetLocks::try_acquire(target_dir: &Path) -> Result<Self, SafetyError>` (returns `Err(SafetyError::TargetLocked)` if ANY discovered `.cargo-lock` is currently locked)
  - `safety::is_target_locked(target_dir: &Path) -> bool`
  - `safety::safe_remove_subdir(target_dir: &Path, subdir: &Path) -> Result<u64, SafetyError>` (validates `target_dir`, verifies `subdir` is strictly inside `target_dir` and not a symlink, acquires `TargetLocks`, measures and removes `subdir`, returns reclaimed bytes)
  - `safety::safe_remove_whole_target(target_dir: &Path) -> Result<u64, SafetyError>` (validates `target_dir`, acquires `TargetLocks`, deletes all non-lock entries inside `target_dir` while holding locks, drops `TargetLocks`, then removes `.cargo-lock` files and empty `target_dir` — avoiding Windows `ERROR_SHARING_VIOLATION`)

- [ ] **Step 1: Write failing unit tests in `src/safety.rs`**

```rust
#[test]
fn rejects_directory_containing_cargo_toml_or_git() {
    // Review Focus #4: misconfigured CARGO_TARGET_DIR=.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    std::fs::write(tmp.path().join("Cargo.toml"), "[package]\n").unwrap();
    assert!(matches!(validate_target_dir(tmp.path()), Err(SafetyError::ContainsProjectFiles)));
}

#[test]
fn rolls_up_nested_rust_analyzer_target_to_outer_target() {
    let tmp = tempfile::tempdir().unwrap();
    let outer = tmp.path().join("target");
    let nested_deps = outer.join("rust-analyzer").join("debug").join("deps");
    std::fs::create_dir_all(&nested_deps).unwrap();
    std::fs::write(outer.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    std::fs::write(outer.join("rust-analyzer").join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();

    let found = find_outer_target_dir(&nested_deps).unwrap();
    assert_eq!(found, canonical_key(&outer).unwrap());
}

#[test]
fn detects_active_nested_rust_analyzer_lock() {
    // Review Focus #5: nested lock blocks GC deletion
    let tmp = tempfile::tempdir().unwrap();
    let outer = tmp.path().join("target");
    let ra = outer.join("rust-analyzer");
    std::fs::create_dir_all(&ra).unwrap();
    std::fs::write(outer.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    let lock_file = std::fs::OpenOptions::new().create(true).read(true).write(true).open(ra.join(".cargo-lock")).unwrap();
    lock_file.try_lock().unwrap();

    assert!(is_target_locked(&outer));
    assert!(matches!(safe_remove_whole_target(&outer), Err(SafetyError::TargetLocked)));
    drop(lock_file);
    assert!(!is_target_locked(&outer));
    assert!(safe_remove_whole_target(&outer).is_ok());
    assert!(!outer.exists());
}
```
Also add a symlink-rejection test (`#[cfg(unix)]` or cross-platform directory symlink check where permitted, plus a non-marker directory rejection test).

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test --lib safety`
  - Expected: FAIL.

- [ ] **Step 3: Implement `src/safety.rs` and export in `src/lib.rs`**
  - Use `File::try_lock()` (stdlib, Rust 1.89) for exclusive non-blocking locks; open existing `.cargo-lock` files with `read(true).write(true)` (do NOT create new lock files inside subdirs that don't have one; only create/lock `<target_dir>/.cargo-lock` if present or during deletion).
  - For `safe_remove_whole_target`: collect all lock paths (root + depth-2 nested), acquire all locks, delete every entry except lock files & ancestor dirs of lock files, drop `TargetLocks`, then `remove_dir_all(target_dir)`.

- [ ] **Step 4: Run tests and verify pass**
  - Run: `cargo test --lib safety`
  - Expected: PASS.

- [ ] **Step 5: Commit**
  - Run: `git add src/safety.rs src/lib.rs`
  - Run: `git commit -m "feat: implement Target Safety Guard and lock-safe deletion"`

---

### Task 4: Atomic Registry & Directory Measurement (`registry.rs`)

**Files:**
- Create: `src/registry.rs`
- Modify: `src/lib.rs` (export `pub mod registry;`)

**Interfaces:**
- Consumes: `paths::{AppPaths, normalize_path, canonical_key}`, `config::Config`, `safety::is_target_locked`
- Produces:
  - `registry::TargetState` (`Pinned`, `Active`, `Warm`, `Cooling`, `Stale`)
  - `registry::RegistryEntry`:
    - `pub target_dir: PathBuf` (normalized canonical key)
    - `pub project_root: Option<PathBuf>`
    - `pub last_used_at: u64` (Unix epoch secs)
    - `pub cached_size_bytes: u64`
    - `pub pinned: bool`
    - `pub scan_grace_until: Option<u64>`
  - `registry::Registry`:
    - `pub version: u32` (`1`)
    - `pub total_reclaimed_bytes: u64`
    - `pub last_gc_at: Option<u64>`
    - `pub entries: BTreeMap<PathBuf, RegistryEntry>`
  - `registry::Registry::load(paths: &AppPaths) -> anyhow::Result<Self>` (if missing → default; if corrupt JSON → rename to `registry.json.corrupt` and return default without failing!)
  - `registry::Registry::save(&self, paths: &AppPaths) -> anyhow::Result<()>` (atomic write via `.tmp.<pid>` + rename)
  - `registry::with_registry_lock<T, F: FnOnce(&mut Registry) -> anyhow::Result<T>>(paths: &AppPaths, f: F) -> anyhow::Result<T>` (acquires exclusive lock on `registry.lock`, loads, runs `f`, saves)
  - `registry::Registry::touch(&mut self, target_dir: PathBuf, now: u64)` (upserts entry, clears `scan_grace_until`, preserves `pinned`, infers `project_root` if parent has `Cargo.toml`)
  - `registry::Registry::classify_state(entry: &RegistryEntry, cfg: &Config, now: u64, locked: bool) -> TargetState`
  - `registry::TargetMeasurement { pub total_bytes: u64, pub max_mtime_secs: Option<u64> }`
  - `registry::measure_target_dir(target_dir: &Path) -> TargetMeasurement` (uses `walkdir::WalkDir::new(target_dir).follow_links(false)`)

- [ ] **Step 1: Write failing unit tests in `src/registry.rs`**

```rust
#[test]
fn recovers_from_corrupted_registry_json() {
    // Review Focus #1
    let tmp = tempfile::tempdir().unwrap();
    let paths = test_paths(tmp.path());
    std::fs::create_dir_all(&paths.state_dir).unwrap();
    std::fs::write(paths.registry_file(), "{ truncated corrupt json").unwrap();

    let reg = Registry::load(&paths).unwrap();
    assert!(reg.entries.is_empty());
    assert!(paths.state_dir.join("registry.json.corrupt").exists());
}

#[test]
fn touch_preserves_pin_and_clears_scan_grace() {
    let mut reg = Registry::default();
    let dir = PathBuf::from("/tmp/proj/target");
    reg.entries.insert(dir.clone(), RegistryEntry {
        target_dir: dir.clone(),
        project_root: Some(PathBuf::from("/tmp/proj")),
        last_used_at: 100,
        cached_size_bytes: 500,
        pinned: true,
        scan_grace_until: Some(9_999),
    });

    reg.touch(dir.clone(), 200);
    let entry = reg.entries.get(&dir).unwrap();
    assert!(entry.pinned);
    assert_eq!(entry.last_used_at, 200);
    assert_eq!(entry.scan_grace_until, None);
}

#[test]
fn classifies_all_five_target_states() {
    let cfg = Config::default(); // grace=1h, inc_ttl=3d, ttl=14d
    let now = 2_000_000;
    // Verify Pinned, Active (locked or <1h), Warm (1h..3d), Cooling (3d..14d), Stale (>14d)
    assert_eq!(Registry::classify_state(&entry_with(now - 999_999, true), &cfg, now, false), TargetState::Pinned);
    assert_eq!(Registry::classify_state(&entry_with(now - 999_999, false), &cfg, now, true), TargetState::Active);
    assert_eq!(Registry::classify_state(&entry_with(now - 600, false), &cfg, now, false), TargetState::Active);
    assert_eq!(Registry::classify_state(&entry_with(now - 7_200, false), &cfg, now, false), TargetState::Warm);
    assert_eq!(Registry::classify_state(&entry_with(now - 4 * 86_400, false), &cfg, now, false), TargetState::Cooling);
    assert_eq!(Registry::classify_state(&entry_with(now - 15 * 86_400, false), &cfg, now, false), TargetState::Stale);
}
```

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test --lib registry`
  - Expected: FAIL.

- [ ] **Step 3: Implement `src/registry.rs` and export in `src/lib.rs`**
  - Normalize keys through `normalize_path` in `touch` / `pin` / `unpin` (Review Focus #3).
  - Serialize `entries` as a JSON array or string-keyed map (string-keyed `BTreeMap` or `Vec<RegistryEntry>` sorted by path; converting back to `BTreeMap<PathBuf, RegistryEntry>` on load keeps JSON clean on Windows backslashes).

- [ ] **Step 4: Run tests and verify pass**
  - Run: `cargo test --lib registry`
  - Expected: PASS.

- [ ] **Step 5: Commit**
  - Run: `git add src/registry.rs src/lib.rs`
  - Run: `git commit -m "feat: add atomic registry with corrupt recovery and state classification"`

---

### Task 5: Two-Stage GC Planner & Executor (`gc.rs`)

**Files:**
- Create: `src/gc.rs`
- Modify: `src/lib.rs` (export `pub mod gc;`)

**Interfaces:**
- Consumes: `config::Config`, `registry::{Registry, RegistryEntry, measure_target_dir}`, `safety::{is_target_locked, safe_remove_subdir, safe_remove_whole_target, validate_target_dir}`
- Produces:
  - `gc::GcOptions`:
    - `pub max_size_override: Option<u64>`
    - `pub older_than_override: Option<u64>`
    - `pub ignore_grace: bool`
    - `pub ignore_scan_grace: bool` (`true` for manual `cargo slim gc`, `false` for background janitor)
    - `pub active_target: Option<PathBuf>` (target that just built — eligible for Stage 1 old incremental session pruning)
    - `pub dry_run: bool`
  - `gc::GcActionKind` (`PruneIncrementalSession`, `DeleteIncremental`, `DeleteDocOrIde`, `DeleteOldProfile`, `DeleteWholeTarget`)
  - `gc::GcAction { pub target_dir: PathBuf, pub path: PathBuf, pub kind: GcActionKind, pub estimated_bytes: u64, pub reason: String }`
  - `gc::GcPlan { pub actions: Vec<GcAction>, pub missing_targets: Vec<PathBuf>, pub managed_bytes_before: u64, pub managed_bytes_after_est: u64, pub pinned_bytes: u64 }`
  - `gc::GcReport { pub actions_executed: usize, pub actions_skipped_locked: usize, pub bytes_reclaimed: u64, pub plan: GcPlan }`
  - `gc::plan_gc(registry: &Registry, cfg: &Config, opts: &GcOptions, now: u64) -> GcPlan`
  - `gc::execute_gc(registry: &mut Registry, cfg: &Config, opts: &GcOptions, now: u64) -> GcReport`

- [ ] **Step 1: Write failing tests in `src/gc.rs`**

```rust
#[test]
fn stage1_keeps_newest_completed_incremental_session_and_prunes_older_and_working() {
    let tmp = tempfile::tempdir().unwrap();
    let target = create_fake_target(tmp.path(), "app");
    let inc = target.join("debug").join("incremental").join("app-1234abcd");
    create_sized_dir(&inc.join("s-1000-old"), 4096);
    create_sized_dir(&inc.join("s-2000-new"), 4096);
    create_sized_dir(&inc.join("s-3000-crashed-working"), 4096);
    // set mtimes: s-1000-old < s-2000-new
    // Run plan_gc with active_target = Some(target)
    // Assert s-1000-old and s-3000-crashed-working are planned for PruneIncrementalSession,
    // and s-2000-new is NOT in plan.actions!
}

#[test]
fn stage2_excludes_pinned_from_managed_budget_and_applies_four_pass_lru() {
    // 3 temp targets:
    // - pinned_proj: 20 KiB, pinned = true, last_used = very old
    // - old_proj: 10 KiB (incremental 4 KiB + doc 2 KiB + release 2 KiB + debug 2 KiB), last_used = now - 5h
    // - newer_proj: 10 KiB (incremental 4 KiB + debug 6 KiB), last_used = now - 2h
    // max_size = 12 KiB (pinned 20 KiB must NOT count toward 12 KiB!)
    // Pass 1 removes incremental/ of old_proj (4 KiB) then newer_proj (4 KiB) -> managed = 12 KiB <= 12 KiB!
    // Assert pinned_proj untouched, neither whole target deleted, only Pass 1 incremental/ actions planned.
}

#[test]
fn stage2_respects_grace_period_and_scan_grace_until() {
    // Verify background GC (ignore_scan_grace=false, ignore_grace=false) skips entries within grace_period
    // or scan_grace_until, while manual GC (ignore_scan_grace=true) evicts expired scanned entries,
    // and --ignore-grace overrides grace_period.
}

#[test]
fn stage2_skips_targets_with_active_nested_lock() {
    // Review Focus #5: hold lock on target/rust-analyzer/.cargo-lock, run execute_gc over budget,
    // verify zero files deleted from that target.
}
```

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test --lib gc`
  - Expected: FAIL.

- [ ] **Step 3: Implement `src/gc.rs` and export in `src/lib.rs`**
  - Helper `discover_profile_dirs(target_dir)` recognizes `debug`, `release`, custom profiles (subdirs containing `deps/` or `incremental/` or `.fingerprint/`), and target-triple directories (`<triple>/<profile>`).
  - Stage 1: for `active_target` (when `cfg.prune_old_incremental_sessions` is true), inspect each `<profile>/incremental/<crate-hash>/`; keep the newest non-`-working` `s-*` directory (by mtime, tie-broken lexicographically); schedule older `s-*` and `*-working` directories as `PruneIncrementalSession`.
  - Stage 2:
    1. Measure existing targets; record missing ones in `missing_targets`.
    2. Compute `pinned_bytes` and `managed_bytes_before` (unpinned only).
    3. Filter evictable candidates (not `pinned`, not locked via `is_target_locked`, outside `grace_period` unless `ignore_grace`, outside `scan_grace_until` unless `ignore_scan_grace`), sorted ascending by `last_used_at` (oldest first).
    4. Apply TTL (`older_than_override.or(cfg.ttl_secs)`) → `DeleteWholeTarget`; apply `incremental_ttl` → `DeleteIncremental`.
    5. While simulated `managed_bytes > effective_max_size`, run Pass 1 (`incremental/`), Pass 2 (`doc/`, `rust-analyzer/`, `rls/`, `flycheck*`), Pass 3 (older profile dirs keeping newest modified profile), Pass 4 (`DeleteWholeTarget`), stopping as soon as `managed_bytes <= effective_max_size`.
  - `execute_gc`: if `opts.dry_run`, return `GcReport` with `actions_executed = 0` without mutating disk or registry. Otherwise execute each action via `safety::safe_remove_subdir` / `safe_remove_whole_target`, increment `actions_skipped_locked` on `SafetyError::TargetLocked`, prune `missing_targets` and deleted targets from `registry`, re-measure surviving modified targets, update `total_reclaimed_bytes` and `last_gc_at`.

- [ ] **Step 4: Run tests and verify pass**
  - Run: `cargo test --lib gc`
  - Expected: PASS.

- [ ] **Step 5: Commit**
  - Run: `git add src/gc.rs src/lib.rs`
  - Run: `git commit -m "feat: implement two-stage GC planner and tiered LRU executor"`

---

### Task 6: Workspace Scanner (`scan.rs`)

**Files:**
- Create: `src/scan.rs`
- Modify: `src/lib.rs` (export `pub mod scan;`)

**Interfaces:**
- Consumes: `registry::{Registry, RegistryEntry, measure_target_dir}`, `safety::validate_target_dir`, `config::Config`
- Produces:
  - `scan::ScanSummary { pub roots_scanned: usize, pub discovered_new: usize, pub updated_existing: usize, pub total_bytes_found: u64 }`
  - `scan::scan_roots(roots: &[PathBuf], max_depth: usize, registry: &mut Registry, cfg: &Config, now: u64) -> ScanSummary`

- [ ] **Step 1: Write failing unit tests in `src/scan.rs`**

```rust
#[test]
fn scan_discovers_outer_targets_infers_mtime_sets_24h_grace_and_skips_nested_and_git() {
    let tmp = tempfile::tempdir().unwrap();
    // Create proj_a/target (with nested proj_a/target/rust-analyzer having CACHEDIR.TAG)
    // Create proj_b/.git/target (with CACHEDIR.TAG -> must be skipped)
    // Create bad_proj/Cargo.toml + CACHEDIR.TAG in same dir -> must be rejected (Review Focus #4)
    let mut reg = Registry::default();
    let cfg = Config::default();
    let now = 1_750_000_000;

    let summary = scan_roots(&[tmp.path().to_path_buf()], 6, &mut reg, &cfg, now);
    assert_eq!(summary.discovered_new, 1);
    assert_eq!(reg.entries.len(), 1);
    let entry = reg.entries.values().next().unwrap();
    assert_eq!(entry.scan_grace_until, Some(now + 24 * 3_600));
    assert!(entry.last_used_at <= now);
}
```

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test --lib scan`
  - Expected: FAIL.

- [ ] **Step 3: Implement `src/scan.rs` and export in `src/lib.rs`**
  - Use `walkdir::WalkDir::new(root).max_depth(max_depth).follow_links(false)` with `filter_entry` skipping `.git`, `node_modules`, `.venv`, and stopping recursion once a directory passes `validate_target_dir` (so nested `target/rust-analyzer` is never registered separately).
  - For each newly discovered target: measure size and `max_mtime_secs`; set `last_used_at = max_mtime_secs.unwrap_or(now)` and `scan_grace_until = Some(now + cfg.scan_grace_secs)`.
  - For already-registered targets: refresh `cached_size_bytes` without overwriting `pinned` or `last_used_at` (if existing `last_used_at` is newer).

- [ ] **Step 4: Run tests and verify pass**
  - Run: `cargo test --lib scan`
  - Expected: PASS.

- [ ] **Step 5: Commit**
  - Run: `git add src/scan.rs src/lib.rs`
  - Run: `git commit -m "feat: implement workspace scanner with mtime inference and onboarding grace"`

---

### Task 7: Dual-Mode Router, Fast-Path Wrapper & Background Janitor (`wrapper.rs`, `janitor.rs`, `main.rs`)

**Files:**
- Create: `src/wrapper.rs`
- Create: `src/janitor.rs`
- Modify: `src/main.rs`
- Modify: `src/lib.rs` (export `pub mod wrapper; pub mod janitor;`)

**Interfaces:**
- Consumes: `paths::AppPaths`, `config::{Config, read_inner_wrapper_fast}`, `safety::{find_outer_target_dir, is_target_locked}`, `registry::with_registry_lock`, `gc::{execute_gc, GcOptions}`
- Produces:
  - `wrapper::DispatchMode` (`Cli(Vec<OsString>)`, `Wrapper { rustc: OsString, args: Vec<OsString> }`)
  - `wrapper::classify_argv(argv: &[OsString]) -> DispatchMode` (handles `cargo slim <cmd>`, direct `cargo-slim <cmd>`, and `cargo-slim <rustc> <args...>`)
  - `wrapper::extract_out_dir(args: &[OsString]) -> Option<PathBuf>` (handles `--out-dir <path>` and `--out-dir=<path>`)
  - `wrapper::fnv1a_hex(s: &str) -> String` (16-char hex FNV-1a 64-bit hash for stamp filenames)
  - `wrapper::should_spawn_janitor(stamp_path: &Path, debounce_secs: u64) -> bool` (atomic/race-safe stamp check; never fails wrapper)
  - `wrapper::run_wrapper(rustc: OsString, args: Vec<OsString>) -> std::process::ExitCode` (checks `CARGO_SLIM_DISABLE`, `CARGO_SLIM_ACTIVE`, discovers outer target dir, debounces & spawns detached `cargo-slim janitor --target <path>`, chains `inner_wrapper` unless it points to self, executes compiler via Unix `exec` / Windows child spawn, isolates all tracking errors)
  - `janitor::run_janitor(paths: &AppPaths, target_dir: &Path, settle_secs: u64, max_wait_secs: u64) -> anyhow::Result<()>` (touches registry immediately, loads `Config` and returns early without running GC if `!cfg.enabled`, acquires singleton `janitor.lock`, polls `.cargo-lock` until free + settle window, executes GC, appends compact line to rotating `gc.log` capped at 1 MiB)

- [ ] **Step 1: Write failing unit tests in `src/wrapper.rs` and `src/janitor.rs`**

```rust
// src/wrapper.rs #[cfg(test)]
#[test]
fn classifies_cli_cargo_subcommand_and_rustc_wrapper_modes() {
    // cargo slim status -> Cli(["cargo-slim", "status"])
    // cargo-slim init -> Cli(["cargo-slim", "init"])
    // cargo-slim /usr/bin/rustc --crate-name foo -> Wrapper { rustc: "/usr/bin/rustc", ... }
    // cargo-slim C:\Users\x\.rustup\...\rustc.exe -vV -> Wrapper { ... }
}

#[test]
fn extracts_out_dir_from_separate_and_equals_forms() {
    assert_eq!(extract_out_dir(&os(&["--crate-name", "a", "--out-dir", "/p/target/debug/deps"])), Some(PathBuf::from("/p/target/debug/deps")));
    assert_eq!(extract_out_dir(&os(&["--out-dir=/p/target/release/deps"])), Some(PathBuf::from("/p/target/release/deps")));
    assert_eq!(extract_out_dir(&os(&["-vV"])), None);
}

#[test]
fn concurrent_debounce_spawns_at_most_once_per_window() {
    // Review Focus #5: 16 threads call should_spawn_janitor() simultaneously on same stamp path;
    // assert exactly 1 returns true, 0 panic/errors, and subsequent call within 5s returns false.
}

// src/janitor.rs #[cfg(test)]
#[test]
fn janitor_records_touch_prunes_stale_and_writes_gc_log() {
    // Create temp AppPaths + 2 fake targets (active + old over budget),
    // call run_janitor(&paths, &active_target, 0, 5),
    // verify registry has active_target touched, old target reclaimed, and gc.log exists & non-empty.
}
```

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test --lib wrapper janitor`
  - Expected: FAIL.

- [ ] **Step 3: Implement `src/wrapper.rs`, `src/janitor.rs`, and wire `src/main.rs`**
  - In `wrapper::should_spawn_janitor`: acquire a tiny non-blocking lock on `<stamp>.lock` (or use `OpenOptions::create(true).write(true)` + `try_lock()`) before checking mtime and updating `<stamp>`, so 50 parallel `rustc` calls never double-spawn or fail on Windows file-sharing races!
  - On Windows detached spawn: `use std::os::windows::process::CommandExt; const CREATE_NO_WINDOW: u32 = 0x0800_0000; const DETACHED_PROCESS: u32 = 0x0000_0008; cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)`.
  - On Unix detached spawn: redirect stdio to `Stdio::null()` and spawn detached child.
  - In `wrapper::run_wrapper`: pass `CARGO_SLIM_ACTIVE=1` to child process so recursion is structurally impossible; verify `inner_wrapper` canonical path != `std::env::current_exe()` before chaining.
  - In `janitor::append_gc_log`: if `gc.log` exceeds `1_048_576` bytes, rotate to `gc.log.1` (overwriting previous `.1`) before appending.

- [ ] **Step 4: Run tests and verify pass**
  - Run: `cargo test --lib wrapper janitor`
  - Expected: PASS.

- [ ] **Step 5: Commit**
  - Run: `git add src/wrapper.rs src/janitor.rs src/main.rs src/lib.rs`
  - Run: `git commit -m "feat: implement fast-path rustc-wrapper and lock-safe background janitor"`

---

### Task 8: CLI Subcommands, Real E2E Integration Suite & Release Polish (`cli.rs`, `tests/`, docs/CI)

**Files:**
- Create: `src/cli.rs`
- Modify: `src/lib.rs` (export `pub mod cli;`)
- Modify: `src/main.rs` (route `DispatchMode::Cli` to `cli::run_cli`)
- Create: `tests/e2e_wrapper.rs`
- Create: `tests/e2e_gc.rs`
- Create: `tests/e2e_cli.rs`
- Create: `README.md`
- Create: `LICENSE-MIT`
- Create: `LICENSE-APACHE`
- Create: `.github/workflows/ci.yml`

**Interfaces:**
- Consumes: `paths::AppPaths`, `config::*`, `registry::*`, `gc::*`, `scan::*`, `janitor::run_janitor`, `safety::*`, `units::*`
- Produces:
  - `cli::run_cli(args: Vec<OsString>) -> std::process::ExitCode`
  - All CLI subcommands from Spec §4.7:
    - `init [--max-size <SIZE>] [--ttl <DUR>] [--scan <DIR>...]`
    - `uninstall [--purge-state]`
    - `status [--json]`
    - `gc [--dry-run] [--max-size <SIZE>] [--older-than <DUR>] [--ignore-grace]`
    - `scan <PATH>... [--max-depth <N>]`
    - `pin [PATH]` / `unpin [PATH]`
    - `config [show | set <KEY> <VALUE>]`
    - `doctor`
    - `janitor --target <PATH>` (`#[command(hide = true)]`)

- [ ] **Step 1: Implement `src/cli.rs` and connect `src/main.rs`**
  - `init`: parse optional `--max-size`/`--ttl`, determine `wrapper_value` (`"cargo-slim"` if on `PATH`, else current exe path), call `install_cargo_wrapper`, save `Config` (storing `preserved_inner_wrapper`), run optional `--scan` roots, print crisp next-steps summary.
  - `status`: load config + registry, re-measure existing targets (pruning missing ones? No — `status` is read-only; mark missing or skip gracefully, let `doctor`/`gc` prune), render progress bar (`Managed: X / Y GiB`, `Pinned: Z GiB`, `Lifetime reclaimed: W GiB`) and table sorted by `last_used_at` desc; `--json` emits structured JSON with `managed_bytes`, `max_size_bytes`, `pinned_bytes`, `total_reclaimed_bytes`, and `projects[]`.
  - `pin` / `unpin`: default to `./target` (or walk up from cwd to find `Cargo.toml` → `<root>/target`), validate & canonicalize via `canonical_key`, update `pinned` in registry (registering the target if not yet tracked).
  - `doctor`: inspect `CARGO_HOME` config file, verify `rustc-wrapper` points to `cargo-slim`, check `inner_wrapper` resolvability, check `CARGO_SLIM_DISABLE`, check state dir writeability, prune dead entries from registry, report pass/warn checklist.

- [ ] **Step 2: Write real E2E integration tests (`tests/e2e_wrapper.rs`, `tests/e2e_gc.rs`, `tests/e2e_cli.rs`)**
  - `tests/e2e_wrapper.rs`:
    - Create a minimal real Rust binary crate in `tempfile::tempdir()` with isolated `CARGO_SLIM_CONFIG_DIR`, `CARGO_SLIM_STATE_DIR`, `CARGO_HOME`.
    - Run `cargo-slim init` → run real `cargo build` (which invokes `cargo-slim` via `rustc-wrapper`) → verify build succeeds, target is registered in `registry.json` (poll briefly for detached janitor completion), and `CARGO_SLIM_DISABLE=1` bypasses tracking.
    - Corrupt `registry.json` with garbage bytes → run real `cargo build` again → verify build still succeeds with exit code 0 (Review Focus #1).
    - Configure a tiny dummy `inner_wrapper` script/executable → verify `cargo-slim` chains through it cleanly.
  - `tests/e2e_gc.rs`:
    - Create 3 temp Cargo targets with real markers + `incremental/crate-1/s-old` + `s-new` + `doc/` + `debug/` + `release/`.
    - Verify `cargo-slim gc --dry-run` makes zero modifications, then `cargo-slim gc --max-size ...` executes tiered LRU in order, respects `pin`, `grace_period`, `--ignore-grace`, `--older-than`, and skips locked `.cargo-lock` / nested `rust-analyzer/.cargo-lock`.
  - `tests/e2e_cli.rs`:
    - Full lifecycle test: `init --max-size 5G --scan <dir>` → `status --json` (valid JSON, `managed_bytes` + `pinned_bytes`) → `pin` → `unpin` → `config set ttl 7d` → `config show` → `doctor` → `uninstall --purge-state` (verifies `~/.cargo/config.toml` restored cleanly).

- [ ] **Step 3: Run full test suite & strict quality gates**
  - Run: `cargo test`
  - Run: `cargo clippy --all-targets -- -D warnings`
  - Run: `cargo fmt --check`
  - Expected: 0 failures, 0 warnings, clean formatting.

- [ ] **Step 4: Add public release docs & CI workflow**
  - Write concise, clear `README.md` (problem, 2-line quickstart `cargo install cargo-slim && cargo slim init`, how it works, CLI reference, `sccache` chaining, safety guarantees, uninstall).
  - Add standard `LICENSE-MIT` and `LICENSE-APACHE`.
  - Add `.github/workflows/ci.yml` running `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` across `ubuntu-latest`, `macos-latest`, `windows-latest`.

- [ ] **Step 5: Final commit**
  - Run: `git add -A`
  - Run: `git commit -m "feat: add CLI commands, E2E test suite, CI workflow, and release docs"`
