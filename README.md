# cargo-slim

**Set-and-forget disk budget management for Rust `target/` directories.**

`cargo-slim` hooks into Cargo as a near-zero-overhead `rustc-wrapper` (`< 1 ms` fast path), tracks the projects you build across your machine, and automatically enforces a global disk cap and TTL in the background — without ever interrupting or breaking a build.

---

## Why `cargo-slim`?

Working across multiple Rust repositories quickly consumes 50–200 GB of SSD space because Cargo never garbage-collects local `target/` folders:

| Tool | Scope | Automatic? | Preserves active builds? | Reclaims dormant `target/` space? |
|---|---|---|---|---|
| `cargo clean` | Single project | Manual | No (wipes everything) | Yes (manually) |
| `cargo -Z gc` | `~/.cargo` registry | Nightly / manual | Yes | No (`~/.cargo` only) |
| `cargo-sweep` | `target/` folders | Manual / cron | By age | Yes (when invoked) |
| `sccache` | Shared compiler cache | Automatic | Yes | No (still writes full `target/`) |
| **`cargo-slim`** | **All `target/` dirs globally** | **Yes (via `rustc-wrapper`)** | **Yes (grace + locks + tiered LRU)** | **Yes (automatic budget + TTL)** |

> Already using `sccache`? `cargo-slim init` automatically detects your existing `rustc-wrapper`, chains every `rustc` call through it, and restores it cleanly on `uninstall`.

---

## Quickstart

Install and initialize once:

```sh
cargo install cargo-slim
cargo slim init
```

Optional — set a custom disk budget, TTL, and index existing repositories immediately:

```sh
cargo slim init --max-size 15G --ttl 14d --scan ~/projects
```

From that point on, keep using `cargo build`, `cargo run`, `cargo test`, and your IDE (`rust-analyzer`, RustRover) normally. `cargo-slim` enforces your disk budget automatically in the background.

> **Requires Rust 1.89+** when building from source via `cargo install`.

---

## How It Works

```text
cargo build / check / test / rust-analyzer
  │
  ▼
cargo-slim (wrapper mode — bypasses CLI parsing)
  ├──► fast-path debounce (<1 ms, non-blocking lock stamp per target)
  │      └──► spawns detached `cargo-slim janitor` once per build session
  │
  └──► immediately executes `rustc` (or chained `inner_wrapper` like `sccache`)
         (never fails a build on any internal tracking/GC error)

janitor (short-lived background process)
  ├──► records `last_used_at` in `registry.json`
  ├──► waits for `.cargo-lock` (including nested `rust-analyzer/.cargo-lock`) + settle window
  └──► runs Two-Stage GC:
         Stage 1 (active project): prunes crashed `*-working` and superseded `s-*` incremental sessions
         Stage 2 (global budget & TTL across unpinned, unlocked targets outside grace periods):
           1. `incremental/` directories
           2. `doc/` & secondary IDE check caches (`rust-analyzer/`, `rls/`, `flycheck*`)
           3. older build profiles (keeps the most recently modified profile)
           4. whole dormant `target/` directories
```

### Target Status Lifecycle

`cargo slim status` classifies every tracked project into one of five states:

| State | Meaning | Evictable by auto-GC? |
|---|---|---|
| `pinned` | Protected via `cargo slim pin`; excluded from `max_size` budget | Never |
| `active` | Currently locked by Cargo/`rust-analyzer` or touched within `grace_period` (`1h`) | Never |
| `warm` | Built within `incremental_ttl` (`3d`) | Only if `managed_bytes > max_size` (oldest-first) |
| `cooling` | Older than `incremental_ttl` (`3d`); eligible for `incremental/` trimming | Yes (`incremental/` first, deeper passes if over budget) |
| `stale` | Older than `ttl` (`14d`); eligible for full `target/` eviction | Yes |

---

## CLI Reference

| Command | Description |
|---|---|
| `cargo slim init [--max-size <SIZE>] [--ttl <DUR>] [--scan <DIR>...]` | Set global `[build] rustc-wrapper` in Cargo config (preserving existing wrapper), save defaults, and optionally scan workspaces. |
| `cargo slim status [--json]` | Show `Managed` vs `max_size` bar, `Pinned` total, lifetime reclaimed bytes, and per-project table (or machine-readable JSON). |
| `cargo slim gc [--dry-run] [--max-size <SIZE>] [--older-than <DUR>] [--ignore-grace]` | Preview or run garbage collection immediately. Pass `--older-than off` for budget-only eviction without TTL expiration. |
| `cargo slim scan <PATH>... [--max-depth <N>]` | Discover existing Cargo `target/` directories (default depth `6`) with a `24h` onboarding grace window (`scan_grace`). |
| `cargo slim pin [PATH]` / `unpin [PATH]` | Protect/unprotect a project (defaults to the current workspace's `target/`). Pinned projects do not count toward `max_size`. |
| `cargo slim config [show \| set <KEY> <VALUE>]` | View or update configuration keys and immediately sync fast-path wrapper settings. |
| `cargo slim doctor` | Audit Cargo config, `PATH` resolution, `inner_wrapper`, directory permissions, env overrides, and prune missing registry entries. |
| `cargo slim uninstall [--purge-state]` | Restore your previous `[build] rustc-wrapper` (or remove it) and optionally delete `cargo-slim` config and state files. |

Example `cargo slim status` output:

```text
[##############..........] 58.3%
Managed: 8.7 GiB / 15.0 GiB
Pinned: 4.2 GiB
Lifetime reclaimed: 23.4 GiB

STATE           SIZE      AGE  PATH
active       3.1 GiB      12m  /home/dev/work/api/target
pinned       4.2 GiB       2d  /home/dev/work/monorepo/target
warm         2.8 GiB       8h  /home/dev/work/cli-tool/target
cooling      2.8 GiB       5d  /home/dev/experiments/proto/target
```

---

## Configuration

Configuration lives in `config.toml` inside your OS-standard config directory:

- **Linux:** `~/.config/cargo-slim/config.toml`
- **macOS:** `~/Library/Application Support/cargo-slim/config.toml`
- **Windows:** `%APPDATA%\cargo-slim\config\config.toml`

Default settings:

```toml
enabled = true
max_size = "15 GiB"
ttl = "14d"                         # "off" to disable time-based full eviction
incremental_ttl = "3d"              # "off" to disable incremental-only TTL trimming
grace_period = "1h"                 # Protect recently built projects from Stage 2 eviction
scan_grace = "24h"                  # Protect newly scanned targets from auto-GC for 24h
prune_old_incremental_sessions = true
debounce_secs = 5
# inner_wrapper = "sccache"         # Auto-populated if Cargo already had a rustc-wrapper
```

### Environment Variables

| Variable | Purpose |
|---|---|
| `CARGO_SLIM_DISABLE=1` | Bypass tracking and janitor spawning for the current build (`1`, `true`, `yes`, `on`). |
| `CARGO_SLIM_DEBUG=1` | Print best-effort wrapper diagnostic errors to stderr instead of suppressing them. |
| `CARGO_HOME` | Override Cargo home directory (`~/.cargo` by default). |
| `CARGO_SLIM_CONFIG_DIR` | Override `cargo-slim` config directory. |
| `CARGO_SLIM_STATE_DIR` | Override `cargo-slim` state/registry directory. |

---

## Safety Guarantees

1. **Strict Target Validation:** Never deletes any directory without a valid Cargo marker (`CACHEDIR.TAG`, `.rustc_info.json`, or `.cargo-lock`), and refuses symlinks, filesystem roots, home directories, or directories containing `Cargo.toml` or `.git`.
2. **Project Boundary Roll-Up:** Nested targets (`target/rust-analyzer`, `target/llvm-cov-target`) roll up to the outer Cargo `target/` and stop at `Cargo.toml`/`.git` boundaries.
3. **Lock-Safe & Windows-Safe Deletion:** Acquires non-blocking exclusive locks (`std::fs::File::try_lock`) on `.cargo-lock` and nested depth-2 `.cargo-lock` files before deleting; skips any locked target immediately.
4. **Non-Cargo Cache Protection:** `cargo slim scan` skips hidden dot-directories (`.pytest_cache`, `.mypy_cache`, `~/.cache`) and verifies Cargo-specific evidence before registering `CACHEDIR.TAG` folders.
5. **Failure Isolation:** Corrupt `registry.json` files are automatically backed up to `registry.json.corrupt` and recovered cleanly; wrapper mode never returns an error due to `cargo-slim` state or GC failures.

---

## Upgrading

```sh
cargo install cargo-slim
```

> **Windows note:** `cargo-slim` ignores ephemeral `cargo-install*` build directories automatically so upgrades do not lock `cargo-slim.exe`. If you are upgrading from `0.1.0`/`0.1.1` on Windows, or have `CARGO_TARGET_DIR` set globally during upgrade, disable the wrapper for that single command:
> ```powershell
> $env:CARGO_SLIM_DISABLE = "1"; cargo install cargo-slim; Remove-Item Env:CARGO_SLIM_DISABLE
> ```

---

## Uninstall

Restore your Cargo configuration and remove all `cargo-slim` state and config files:

```sh
cargo slim uninstall --purge-state
cargo uninstall cargo-slim
```

---

## License

Dual-licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
