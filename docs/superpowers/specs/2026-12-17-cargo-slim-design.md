# `cargo-slim` Design Specification

- **Date:** 2026-12-17
- **Status:** Draft (Pending Review & User Approval)
- **Target Repository:** `D:\Codetool\laragon\www\WORK\cargo-slim`
- **Distribution:** Public crate on `crates.io` (`cargo install cargo-slim`)

---

## 1. Intent & Why

Rust projects accumulate massive `target/` directories (often 2–20 GB each). Developers working across many Rust repositories on the same machine routinely lose 50–200 GB of SSD space because:
- Cargo never automatically garbage-collects local `target/` directories (Cargo's `-Z gc` only manages `~/.cargo` registry caches).
- Existing community tools (`cargo-sweep`, `cargo-target-gc`, `cargo-clean-all`) require **manual execution** or custom cron jobs.
- `sccache` speeds up compilation across projects, but still writes full artifacts into every project's `target/` and never reclaims disk space from dormant projects.

**`cargo-slim`** fills this gap as a **"set-and-forget" automatic disk budget manager for Rust `target/` directories** — similar to how Node developers expect package managers/tooling to stay automatic without manual sweeps. Users install it once (`cargo install cargo-slim && cargo slim init`), keep using normal `cargo build`, `cargo run`, `cargo test`, and IDEs (`rust-analyzer`, RustRover), and `cargo-slim` automatically enforces a global disk cap across all projects on the machine without ever breaking builds.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals (V1)
1. **Zero-habit-change automation:** After a one-time `cargo slim init`, every Cargo build (CLI or IDE) automatically registers the project and triggers background disk-budget enforcement.
2. **Global disk budget & TTL enforcement (LRU):** Keep total tracked `target/` usage under a user-defined cap (default `15 GiB`) and expire dormant projects (default `14 days`) via tiered, least-recently-used eviction.
3. **Preserve active build speed:** Never evict the currently active project's hot artifacts; reclaim space from the least painful places first (`incremental/` of cold projects → `doc/` → older profiles → whole `target/` of dormant projects).
4. **Zero-risk build compatibility:** Never break, slow down noticeably, or corrupt a Cargo build. Preserve and chain any existing `rustc-wrapper` (such as `sccache`).
5. **Cross-platform, single-binary distribution:** Work identically on Windows, macOS, and Linux via `cargo install cargo-slim`, with no OS service/daemon installation or root privileges required.
6. **Full observability & manual override:** Provide `status`, `gc --dry-run`, `scan`, `pin`/`unpin`, `config`, `doctor`, and clean `uninstall`.

### Non-Goals (Deferred to V2+)
- Content-addressed hardlink/reflink deduplication store ("pnpm-style" artifact sharing across simultaneously active projects) — deferred to V2 once V1's wrapper and GC lifecycle are battle-tested.
- Parsing unstable Cargo internal `.fingerprint/*.json` schemas to delete individual orphaned `.rlib` hashes inside an active profile.
- Interactive full-screen TUI dashboard.
- Remote/networked build caches.

### Anti-Goals (Failure Conditions Even If Technically Working)
- **Breaking a user's `cargo build`:** Any internal error in `cargo-slim` (corrupt registry, full disk, permission issue) causing a compile failure is an unacceptable defect.
- **Race conditions / corrupting active builds:** Deleting files inside a `target/` while Cargo or `rust-analyzer` is using it.
- **Noticeable wrapper overhead:** Slowing down `cargo build` by running heavy CLI parsing (`clap`), disk scans, or synchronous GC on the `rustc` hot path.
- **Accidental deletion outside Cargo `target/` directories:** Deleting user source code, `.git`, or misconfigured directories.
- **Clobbering existing `sccache` configuration** during `init` or leaving `~/.cargo/config.toml` broken after `uninstall`.

---

## 3. Approaches Considered

| Approach | Summary | Trade-offs | Decision |
|---|---|---|---|
| **A. Lightweight `rustc-wrapper` + Lock-Safe Post-Build Janitor** | One-time `init` sets `rustc-wrapper = "cargo-slim"` in `~/.cargo/config.toml` (chaining existing wrappers like `sccache`). Wrapper fast-path (<1ms) debounces per build session and spawns a detached janitor that waits for `target/.cargo-lock` release, then enforces global LRU disk cap & safe incremental pruning. | **Pros:** 100% automatic for CLI + IDEs; cross-platform with no OS service boilerplate; zero compiler cache-key correctness risk; clean upgrade path to V2 dedup. **Cons:** Does not deduplicate active sibling projects' identical `.rlib`s in V1. | **Picked (User approved)** |
| **B. Global Content-Addressed Store + Hardlink/Reflink ("pnpm for Rust")** | Intercept `rustc`, hash all compilation inputs, hardlink/reflink cached `.rlib`/`.rmeta` into each `target/`. | **Pros:** 0x disk duplication across active projects + faster builds. **Cons:** 10x higher complexity and risk (cache key bugs for `proc-macro`, `build.rs`, `include_bytes!`, `.pdb`, mtime loops; cross-drive hardlink limits on Windows). | Deferred to V2 |
| **C. OS Background Daemon (`systemd`/`launchd`/Task Scheduler)** | Periodic filesystem watcher over user-configured workspace roots without touching `rustc-wrapper`. | **Pros:** 0ms wrapper overhead. **Cons:** Complex OS-specific service install/uninstall across 3 OSes; requires manual watch-root configuration; does not auto-discover projects outside watched dirs. | Rejected |

---

## 4. Architecture & Detailed Design

### 4.1 Single Binary, Dual-Mode Dispatch

`cargo-slim` ships as a single executable (`cargo-slim`, or `cargo-slim.exe` on Windows) supporting two modes with **zero-overhead hot-path detection**:

1. **Fast-path dispatch in `main()` BEFORE `clap`:**
   - Read raw `std::env::args_os()`.
   - If `argv[1]` is `"slim"` (invoked as `cargo slim ...`): drop `"slim"` and enter **CLI mode** (`clap`).
   - Else if `argv[1]` is absent or matches a known CLI subcommand/flag (`init`, `uninstall`, `status`, `gc`, `scan`, `pin`, `unpin`, `config`, `doctor`, `janitor`, `-h`, `--help`, `-V`, `--version`): enter **CLI mode**.
   - Otherwise (Cargo invokes `cargo-slim <rustc-path> <rustc-args...>`): enter **Wrapper mode** directly without ever instantiating `clap` or reading config files unless needed!

### 4.2 Wrapper Mode (Hot Path)

When Cargo invokes `cargo-slim <rustc> <args...>`:

1. **Bypass / Recursion Guard:**
   - Check `CARGO_SLIM_DISABLE=1` or `CARGO_SLIM_ACTIVE=1`: if set, skip tracking/janitor and execute `<rustc> <args...>` directly.
   - Set `CARGO_SLIM_ACTIVE=1` in child env before executing `inner_wrapper` / `rustc` to make infinite recursion impossible even if misconfigured.
2. **Target Directory Discovery (No Disk Walking Beyond Ancestors):**
   - Check `CARGO_TARGET_DIR` env var first; otherwise parse `--out-dir <path>` from `<args...>` (supporting both `--out-dir <path>` and `--out-dir=<path>`).
   - **Roll-up rule for nested targets *(Design Call)*:** Walk upward from the candidate path (max 6 levels) to the **outermost** ancestor directory that contains a Cargo target marker (`CACHEDIR.TAG` or `.rustc_info.json` or `.cargo-lock`) without containing `Cargo.toml` or `.git`.
     - *Why:* Tools like `rust-analyzer` (`target/rust-analyzer`) and `cargo-llvm-cov` (`target/llvm-cov-target`) create nested Cargo targets inside `<proj>/target/`. Rolling them up to `<proj>/target/` prevents double-counting against `max_size` and ensures `rust-analyzer` activity refreshes the parent project's `last_used_at`.
   - If no Cargo-marked directory is found (e.g., `rustc -vV` probe invocation by Cargo), skip tracking immediately!
3. **Sub-millisecond Debouncing:**
   - Compute a fast non-cryptographic hash (e.g., FNV-1a / SipHash) of the canonicalized `target_dir` path → stamp file `<state_dir>/active/<hash>.stamp`.
   - Read metadata of `<stamp>` (single `stat` syscall).
   - If `<stamp>` exists and `now - mtime < 5s`: **skip spawning janitor** (this covers 99% of `rustc` invocations in a multi-crate build).
   - Otherwise:
     - Write/touch `<stamp>` (guarded by a brief atomic lock or file-time check so parallel `rustc` invocations spawn at most 1 janitor).
     - Spawn detached background process:
       `cargo-slim janitor --target <target_dir>`
       - Null stdin/stdout/stderr.
       - Windows: `CREATE_NO_WINDOW | DETACHED_PROCESS`.
       - Unix: detached child process (does not block parent exit).
4. **Execute Compiler (`inner_wrapper` chaining):**
   - Read lightweight cached wrapper pointer file `<state_dir>/inner_wrapper` (plain single-line text file written by `init`/`config`, avoiding full TOML parsing on the hot path!).
   - If `inner_wrapper` is present (e.g. `sccache`) and its canonical path differs from `current_exe()`: invoke `<inner_wrapper> <rustc> <args...>`.
   - Otherwise: invoke `<rustc> <args...>`.
   - On Unix: use `CommandExt::exec()` so `cargo-slim` replaces itself directly with `rustc`/`inner_wrapper` (zero extra process, native signal propagation).
   - On Windows: spawn with inherited stdio and exit with exact child exit code.
5. **Failure Isolation Rule:**
   - Every tracking / stamp / janitor-spawn operation is wrapped so any `Err` is silently swallowed (or logged best-effort only when `CARGO_SLIM_DEBUG=1`). The compiler execution ALWAYS proceeds unimpeded.

### 4.3 Background Janitor (`cargo-slim janitor --target <path>`)

The janitor is a short-lived background process (exits as soon as work is done — no idle RAM consumption):

1. **Record Touch Immediately:**
   - Acquire `<state_dir>/registry.lock` (blocking with 5s timeout).
   - Canonicalize `<target_dir>`, validate it passes the **Target Safety Guard** (§4.5).
   - Upsert entry in `<state_dir>/registry.json` (`target_dir`, `project_root`, `last_used_at = now`, preserving `pinned`).
   - Release `registry.lock`.
2. **Singleton Janitor Coordination:**
   - Acquire `<state_dir>/janitor.lock` via `try_lock_exclusive()`.
   - If another janitor is already running: exit cleanly (the touch is already saved in `registry.json`, and the active janitor re-checks `registry.json` before exiting).
3. **Wait for Build Completion (Lock-Safe):**
   - Poll `<target_dir>/.cargo-lock` (if present) using non-blocking `try_lock_exclusive()` every 1 second, up to 120 seconds.
   - Once unlocked, wait a short settle window (default `3 seconds`) and re-check `try_lock_exclusive()` so rapid consecutive commands (`cargo check` followed by `cargo test`) aren't interrupted.
   - If the build runs longer than 120 seconds, exit cleanly — subsequent builds or periodic debounce ticks will catch it once idle.
4. **Execute GC Engine (§4.4):**
   - Run local safe hygiene on `<target_dir>` (holding `<target_dir>/.cargo-lock` exclusively only for the milliseconds needed).
   - Re-measure `<target_dir>` size and update `registry.json`.
   - Check global disk usage across all tracked targets; if `total_size > max_size` or any unpinned target exceeds `ttl`, run cross-project LRU eviction.
   - Write a compact summary line to `<state_dir>/gc.log` (auto-truncated when > 1 MB).
   - Release `janitor.lock` and exit.

### 4.4 Two-Stage Garbage Collection Engine

All decisions are deterministic and inspectable via `cargo slim gc --dry-run`.

#### Stage 1: Safe Intra-Project Incremental Hygiene (Active Project)
- Enabled by default (`prune_old_incremental_sessions = true`).
- Scans `target/<profile>/incremental/<crate-hash>/` (for `debug`, `release`, and custom profile directories).
- Inside each `<crate-hash>/` folder, Cargo stores session folders matching `s-<timestamp>-<random>` (and crashed `*-working` directories).
- **Rule:** Keep the single newest completed `s-*` session directory (and its `.lock` file); delete older `s-*` session directories and orphaned `*-working` directories.
- **Effect:** Never invalidates active incremental compilation, immediately trims multi-session accumulation.

#### Stage 2: Cross-Project Tiered LRU Eviction (Global Budget & TTL)
- **Exclusions (never evicted in Stage 2):**
  1. Projects marked `pinned = true`.
     - **Budget accounting *(Design Call)*:** Pinned projects are **excluded** from the `max_size` managed budget (so pinning one 20 GiB monorepo does not aggressively thrash every other project on the machine). `cargo slim status` displays both `Managed: X / max_size` and `Pinned: Y` separately.
  2. Projects currently locked (either `<target_dir>/.cargo-lock` OR any nested `<target_dir>/<subdir>/.cargo-lock` up to depth 2, such as `target/rust-analyzer/.cargo-lock`, is held by another process).
  3. Projects whose `last_used_at` is within `grace_period` (default `1 hour`) — guarantees the project you are actively working on is never wiped mid-session even if its single `target/` alone exceeds `max_size`.
  4. Newly `scan`-discovered projects whose `scan_grace_until` has not expired (default `24 hours` from `scan` during automatic background GC; bypassed if user explicitly runs `cargo slim gc`).
  5. Entries whose `target_dir` no longer exists on disk (pruned from `registry.json` automatically).

- **TTL Expiration (runs even if under `max_size`):**
  - If `ttl` is enabled (default `14 days`): any non-excluded project with `now - last_used_at > ttl` has its entire `target/` removed.
  - If `incremental_ttl` is enabled (default `3 days`): any non-excluded project with `now - last_used_at > incremental_ttl` has all `incremental/` subdirectories removed (preserving `deps/` so rebuilds stay fast!).

- **Global Size Budget (`max_size`, default `15 GiB`):**
  - `managed_bytes` = sum of `target/` sizes across all **unpinned** tracked projects.
  - While `managed_bytes > max_size`, iterate non-excluded projects from **oldest `last_used_at` to newest**, applying progressively deeper reclamation passes across the candidate pool before escalating to the next tier:
    - **Pass 1 (Least painful):** Delete `incremental/` directories across oldest-first projects.
    - **Pass 2 (Low pain):** Delete `doc/` and secondary IDE check directories (e.g., `rust-analyzer/`, `rls/`, `flycheck*`) across oldest-first projects (only when no nested `.cargo-lock` inside them is held).
    - **Pass 3 (Medium pain):** For projects with multiple profile directories (`debug/`, `release/`, target triples), delete older profile directories (keeping only the most recently modified profile).
    - **Pass 4 (Full reclaim):** Delete the entire `target/` directory of oldest-first dormant projects until `managed_bytes <= max_size` (or no evictable projects remain).

- **Lifetime Metrics:** Update `total_reclaimed_bytes` and `last_gc_at` in `registry.json` so `cargo slim status` can show cumulative space saved.

### 4.5 Target Safety Guard (Mandatory Before Any Deletion)

Before deleting any directory or subdirectory inside `target_dir`, `cargo-slim` enforces ALL of the following invariants:
1. Path must be canonicalized, absolute, and **not** a symlink (and no parent traversal `..`).
2. `target_dir` must NOT be a filesystem root, user home directory, or contain `Cargo.toml` or `.git`.
3. `target_dir` MUST contain at least one Cargo target marker:
   - `CACHEDIR.TAG` starting with `Signature: 8a477f597d28d172789f06886806bc55`, OR
   - `.rustc_info.json`, OR
   - `.cargo-lock`.
4. Exclusive non-blocking lock on `<target_dir>/.cargo-lock` **and** any nested `.cargo-lock` files up to depth 2 inside `target_dir` (e.g. `target/rust-analyzer/.cargo-lock`) must be acquired before deletion — if ANY lock is busy, skip that target completely.
   - *Design Call (Windows safety):* When deleting a whole `target/` directory, delete all other entries inside `target_dir` while holding the lock file(s), then drop the lock handle(s) and remove `.cargo-lock` + the empty `target_dir` to avoid Windows `ERROR_SHARING_VIOLATION` while keeping lock protection throughout the heavy delete.

### 4.6 Configuration, State & `~/.cargo/config.toml` Integration

- **Config directory** (via `directories::ProjectDirs`):
  - Windows: `%APPDATA%\cargo-slim\config.toml`
  - macOS: `~/Library/Application Support/cargo-slim/config.toml`
  - Linux: `~/.config/cargo-slim/config.toml`
- **State directory** (`data_local_dir`):
  - `registry.json` (versioned schema `version = 1`, atomic write via `.tmp` + rename)
  - `inner_wrapper` (plain text mirror of `config.inner_wrapper` for <0.1ms wrapper-mode reads)
  - `janitor.lock`, `registry.lock`
  - `active/<hash>.stamp`
  - `gc.log`

- **Default `config.toml`:**
  ```toml
  enabled = true
  max_size = "15 GiB"
  ttl = "14d"                  # Set to "off" to disable time-based full eviction
  incremental_ttl = "3d"       # Set to "off" to disable
  grace_period = "1h"          # Never evict targets touched within this window
  prune_old_incremental_sessions = true
  debounce_secs = 5
  # inner_wrapper = "sccache"  # Auto-populated if ~/.cargo/config.toml already had one
  ```

- **`~/.cargo/config.toml` Editing (via `toml_edit`):**
  - Respects `CARGO_HOME` env var (defaults to `~/.cargo`).
  - Handles legacy `~/.cargo/config` (no extension) by warning in `doctor` and editing the active Cargo config file if it already exists without `.toml`, else `~/.cargo/config.toml`.
  - Preserves all user comments, formatting, and unrelated tables.
  - Uses exact binary path or `"cargo-slim"`? **Design Call:** Write `"cargo-slim"` if `cargo-slim` is resolvable on `PATH` (cleanest across upgrades), or fall back to absolute executable path if not on `PATH` (and report this in `init` / `doctor`).
  - Before modifying `~/.cargo/config.toml`, if `[build] rustc-wrapper` is already set to something other than `cargo-slim`, save it into `config.toml` (`inner_wrapper`) and `<state_dir>/inner_wrapper`, then set `rustc-wrapper = "cargo-slim"`.
  - On `cargo slim uninstall`: if `[build] rustc-wrapper` is `cargo-slim`, restore `inner_wrapper` if present or remove the `rustc-wrapper` key cleanly.

### 4.7 CLI Command Surface

| Command | Behavior |
|---|---|
| `cargo slim init [--max-size <SIZE>] [--ttl <DUR>] [--scan <DIR>...]` | Configures `~/.cargo/config.toml` (preserving existing wrapper), writes default config, optionally scans directories to register existing `target/` folders. |
| `cargo slim uninstall [--purge-state]` | Restores `~/.cargo/config.toml`; optionally removes `cargo-slim` config & state directories. |
| `cargo slim status [--json]` | Displays managed usage vs `max_size` budget bar, pinned total separately, lifetime reclaimed bytes, and table of tracked projects (path, size, last used, state). **State labels *(Design Call)*:** `pinned`, `active` (locked or within `grace_period`), `warm` (within `incremental_ttl`), `cooling` (between `incremental_ttl` and `ttl`), `stale` (older than `ttl`, eligible for full eviction). |
| `cargo slim gc [--dry-run] [--max-size <SIZE>] [--older-than <DUR>] [--ignore-grace]` | Runs GC immediately in foreground (ignoring `scan_grace_until`, honoring `pinned` and `.cargo-lock`). `--dry-run` prints the exact deletion plan without touching disk. `--max-size` / `--older-than` temporarily override `max_size` / `ttl` for this run. `--ignore-grace` explicitly allows evicting unlocked targets built within `grace_period` *(Design Call)*. |
| `cargo slim scan <PATH>... [--max-depth <N>]` | Recursively finds existing Rust `target/` directories (stopping descent at each outer Cargo-marked `target/`, skipping `.git`, `node_modules`, symlinks). **Timestamp & onboarding safety *(Design Call)*:** Infers real `last_used_at` from the max file mtime inside `target/` (so LRU ordering is immediately accurate), while setting `scan_grace_until = now + 24h` so background GC does not silently delete scanned repos before the user reviews `status` or `pin`s VIP projects (cleared upon next build or manual `cargo slim gc`). |
| `cargo slim pin [PATH]` / `unpin [PATH]` | Protects/unprotects a project (defaults to current working directory's project `target/`). |
| `cargo slim config [show \| set <KEY> <VALUE>]` | Displays or updates `config.toml` values (and keeps `inner_wrapper` fast-path file in sync). |
| `cargo slim doctor` | Checks `CARGO_HOME` config, PATH resolution, `inner_wrapper` existence, lock/state dir permissions, and cleans dead entries. |

---

## 5. Tech Stack & Implementation Boundaries

- **Language & Toolchain:** Rust, Edition 2024, MSRV **1.89** (gives stabilized `std::fs::File::try_lock()` / `lock()` cross-platform without `unsafe` locking crates; verified local toolchain is `1.93.1`).
- **Core Crates (minimal for fast `cargo install` & small binary):**
  - `clap` (derive) — CLI mode only (bypassed in wrapper hot-path).
  - `serde`, `serde_json`, `toml`, `toml_edit` — config, registry, and format-preserving `~/.cargo/config.toml` edits.
  - `directories` — OS-standard config/state paths.
  - `jiff` or `std::time::SystemTime` (Unix timestamps in registry JSON + simple duration parser for `3d`, `14d`, `1h`, `30m`) — *left to builder to prefer zero-dep timestamp/duration parsing to keep binary lean*.
  - `walkdir` — safe directory size calculation & `scan` (with `follow_links(false)`).
  - `thiserror` / `anyhow` — structured error handling.
- **Module Layout (Suggested — Builder May Refine):**
  - `src/main.rs` — zero-overhead dual-mode router.
  - `src/wrapper.rs` — fast-path `rustc-wrapper`, `--out-dir` parser, debounce, detached janitor spawner, `inner_wrapper` chaining.
  - `src/janitor.rs` — singleton lock, `.cargo-lock` waiter, orchestration.
  - `src/gc.rs` — Stage 1 & Stage 2 planner + executor (supports `--dry-run` via pure plan/execute split!).
  - `src/safety.rs` — Target Safety Guard invariants & Windows-safe lock-then-delete routine.
  - `src/registry.rs` — atomic `registry.json` load/save, locking, schema migration.
  - `src/config.rs` — `config.toml` schema, human size/duration parsers (`15G`, `15 GiB`, `14d`, `off`), `~/.cargo/config.toml` `toml_edit` integration.
  - `src/cli.rs` — `clap` definitions and human/JSON formatters.
- **Testing Requirements (Zero-Mock Realism):**
  - Unit tests for size/duration parsing, `--out-dir` target discovery, dual-mode argv dispatch, and pure GC planning logic (LRU ordering, pin/grace/TTL/multi-tier passes).
  - Real filesystem integration tests using temp directories (`tempfile`) and real `cargo` invocations:
    - End-to-end `init` → real `cargo build` on temp Rust crates → verify wrapper registers target, chains `inner_wrapper`, spawns janitor, prunes old incremental sessions, enforces `max_size` LRU eviction across multiple temp projects, respects `pin` and `grace_period`, and never deletes locked `.cargo-lock` targets or non-target folders.
    - Verify `CARGO_SLIM_DISABLE=1` and recursion guard (`CARGO_SLIM_ACTIVE=1`).
    - Verify `uninstall` restores original `~/.cargo/config.toml` byte-for-byte (or restores prior `rustc-wrapper`).

---

## 6. Decisions Made vs. Left to Builder

### Decided Here
- Architecture: Approach A (`rustc-wrapper` + detached lock-safe janitor + tiered LRU global budget).
- Name & crate: `cargo-slim`, single binary dual-mode.
- Default policy: `max_size = 15 GiB`, `ttl = 14d`, `incremental_ttl = 3d`, `grace_period = 1h`, `prune_old_incremental_sessions = true`, `debounce_secs = 5`.
- Existing `rustc-wrapper` (`sccache`, etc.) must be preserved and chained automatically.
- Strict Target Safety Guard and wrapper failure isolation (never fail a build).
- **Designer calls resolved from builder review (user can override):**
  - Nested targets (`target/rust-analyzer`, `target/llvm-cov-target`) roll up into the outermost Cargo-marked `target/` dir, and all nested `.cargo-lock` files up to depth 2 are checked before deletion.
  - `pinned` projects are excluded from the `max_size` managed budget (displayed separately in `status`) so pinning one huge repo does not thrash other projects.
  - `cargo slim scan` infers real `last_used_at` from max artifact mtime (preserving accurate LRU order) plus a 24h `scan_grace_until` buffer for background GC (bypassed by explicit `cargo slim gc`) so onboarding never surprises users with sudden deletions.
  - Manual `cargo slim gc` uses orthogonal flags (`--dry-run`, `--max-size`, `--older-than`, `--ignore-grace`), and `status` uses 5 deterministic states (`pinned`, `active`, `warm`, `cooling`, `stale`).

### Left to Builder
- Exact table/progress-bar formatting in `cargo slim status` and `gc --dry-run`.
- Exact fast non-cryptographic hash for debounce stamp filenames.
- Whether to use `jiff`/`humantime` or small internal parsers for sizes (`10G`, `10GB`, `10GiB`) and durations (`14d`, `12h`, `off`).
- Exact `gc.log` rotation threshold and format.
- GitHub Actions CI matrix & crates.io metadata (`README.md`, `LICENSE-MIT` / `LICENSE-APACHE`).
