# cargo-slim

Automatic global Cargo `target/` cache manager and `rustc-wrapper`.

## The Problem

Rust builds leave gigabytes of `target/` directories across every project, workspace, and `rust-analyzer` cache. Manual cleanup (`cargo clean` or third-party sweeps) either requires remembering to run it or risks deleting active build artifacts.

`cargo-slim` hooks into Cargo as a lightweight `rustc-wrapper`, tracks which projects are actively built, and automatically trims or evicts stale `target/` caches in the background according to a global disk budget and TTL rules.

## Quickstart

```sh
cargo install cargo-slim
cargo slim init
```

Optional: set an initial size budget, TTL, and scan an existing workspace folder for `target/` directories:

```sh
cargo slim init --max-size 15G --ttl 14d --scan ~/projects
```

## How It Works

1. **Fast-path wrapper (`rustc-wrapper`)**: On every `rustc` invocation, `cargo-slim` extracts the outer Cargo `target/` directory (`CARGO_TARGET_DIR` or `--out-dir` rolled up past nested `rust-analyzer/` directories), debounces per target (default 5s), spawns a detached background `janitor` process if needed, and immediately executes `rustc` (or your chained `inner_wrapper`).
2. **Never breaks builds**: Wrapper mode dispatches before CLI argument parsing, skips tracking when `CARGO_SLIM_DISABLE=1`, and never fails a Cargo build on any `cargo-slim` internal error.
3. **Background two-stage GC**:
   - **Stage 1 (active target)**: Prunes abandoned `*-working` and superseded `s-*` incremental compiler sessions while keeping the newest completed session.
   - **Stage 2 (global LRU + TTL)**: Enforces `incremental_ttl` (default `3d`), `ttl` (default `14d`), and `max_size` (default `15 GiB`) across non-pinned, unlocked targets in four tiers:
     1. `incremental/` caches
     2. `doc/` and `rust-analyzer/` caches
     3. Older build profile directories
     4. Entire `target/` directory

## CLI Reference

- `cargo slim init [--max-size <SIZE>] [--ttl <DUR>] [--scan <DIR>...]` — Configure Cargo's global `rustc-wrapper`, save defaults, and optionally scan directories.
- `cargo slim status [--json]` — Show managed/pinned/reclaimed byte totals and per-project cache states (`pinned`, `active`, `warm`, `cooling`, `stale`).
- `cargo slim gc [--dry-run] [--max-size <SIZE>] [--older-than <DUR>] [--ignore-grace]` — Run or preview garbage collection manually.
- `cargo slim scan <PATH>... [--max-depth <N>]` — Discover existing `target/` directories (with a 24h scan grace window).
- `cargo slim pin [PATH]` / `cargo slim unpin [PATH]` — Exempt a project's `target/` from `max_size` accounting and GC eviction.
- `cargo slim config [show | set <KEY> <VALUE>]` — View or update settings (`enabled`, `max_size`, `ttl`, `incremental_ttl`, `grace_period`, `scan_grace`, `prune_old_incremental_sessions`, `debounce_secs`, `inner_wrapper`).
- `cargo slim doctor` — Verify Cargo config, `PATH`, `inner_wrapper`, directory writability, and prune dead registry entries.
- `cargo slim uninstall [--purge-state]` — Restore Cargo config and optionally delete `cargo-slim` config/state directories.

## `sccache` Compatibility

If you already have `[build].rustc-wrapper` set (for example to `sccache`) when running `cargo slim init`, `cargo-slim` preserves it as `inner_wrapper` and chains every `rustc` call through it. Running `cargo slim uninstall` restores your original `rustc-wrapper` value.

## Safety Guarantees

- Validates every `target/` directory before touching it (`CACHEDIR.TAG`, `.rustc_info.json`, or `.cargo-lock`).
- Refuses symlinks, filesystem roots, home directories, or directories containing `Cargo.toml` or `.git`.
- Acquires non-blocking advisory file locks on `.cargo-lock` (including nested `rust-analyzer/.cargo-lock`) via Rust stdlib file locking and skips locked targets.
- Enforces build grace periods (`grace_period = 1h`, `scan_grace = 24h`) during automatic GC.

## Uninstall

```sh
cargo slim uninstall --purge-state
```
