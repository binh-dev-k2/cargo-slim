use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::process::ExitStatus;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime};

use crate::config::{is_slim_wrapper_value, read_debounce_secs_fast, read_inner_wrapper_fast};
use crate::paths::{AppPaths, canonical_key, is_truthy_env_value, normalize_path};
use crate::safety::find_outer_target_dir;

const DEFAULT_DEBOUNCE_SECS: u64 = 5;
const CLI_COMMANDS: &[&str] = &[
    "init",
    "uninstall",
    "status",
    "gc",
    "scan",
    "pin",
    "unpin",
    "config",
    "doctor",
    "janitor",
    "-h",
    "--help",
    "-V",
    "--version",
    "help",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchMode {
    Cli(Vec<OsString>),
    Wrapper {
        rustc: OsString,
        args: Vec<OsString>,
    },
}

pub fn classify_argv(argv: &[OsString]) -> DispatchMode {
    let Some(first) = argv.get(1) else {
        return DispatchMode::Cli(argv.to_vec());
    };
    if first == "slim" {
        let mut cli_args = Vec::with_capacity(argv.len().saturating_sub(1));
        if let Some(bin) = argv.first() {
            cli_args.push(bin.clone());
        }
        cli_args.extend(argv.get(2..).unwrap_or_default().iter().cloned());
        return DispatchMode::Cli(cli_args);
    }
    if first
        .to_str()
        .is_some_and(|s| s.starts_with('-') || CLI_COMMANDS.contains(&s))
    {
        return DispatchMode::Cli(argv.to_vec());
    }
    DispatchMode::Wrapper {
        rustc: first.clone(),
        args: argv.get(2..).unwrap_or_default().to_vec(),
    }
}

pub fn extract_out_dir(args: &[OsString]) -> Option<PathBuf> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--out-dir" {
            if let Some(val) = args.get(i + 1).filter(|v| !v.is_empty()) {
                return Some(PathBuf::from(val));
            }
            i += 2;
            continue;
        }
        if let Some(val) = strip_out_dir_equals(&args[i])
            && !val.is_empty()
        {
            return Some(PathBuf::from(val));
        }
        i += 1;
    }
    None
}

pub fn fnv1a_hex(s: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let hash = s.as_bytes().iter().fold(OFFSET_BASIS, |acc, &byte| {
        (acc ^ u64::from(byte)).wrapping_mul(PRIME)
    });
    format!("{hash:016x}")
}

pub fn should_spawn_janitor(stamp_path: &Path, debounce_secs: u64) -> bool {
    if let Some(parent) = stamp_path.parent().filter(|p| !p.as_os_str().is_empty())
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }

    let lock_path = stamp_lock_path(stamp_path);
    let Ok(lock_file) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    else {
        return false;
    };
    if lock_file.try_lock().is_err() {
        return false;
    }

    let should_spawn =
        stamp_needs_refresh(stamp_path, debounce_secs) && touch_stamp_file(stamp_path);
    let _ = lock_file.unlock();
    should_spawn
}

pub fn run_wrapper(rustc: OsString, args: Vec<OsString>) -> ExitCode {
    let disabled = is_truthy_env("CARGO_SLIM_DISABLE") || env_is_one("CARGO_SLIM_ACTIVE");
    if !disabled
        && let Err(err) = track_and_spawn_janitor(&args)
        && env_is_one("CARGO_SLIM_DEBUG")
    {
        eprintln!("cargo-slim: wrapper tracking warning: {err:#}");
    }

    let (program, exec_args) = resolve_exec_command(&rustc, &args);
    let mut cmd = Command::new(&program);
    cmd.args(&exec_args);
    cmd.env("CARGO_SLIM_ACTIVE", "1");
    exec_wrapped_command(cmd, &program)
}

fn strip_out_dir_equals(arg: &OsStr) -> Option<OsString> {
    if let Some(s) = arg.to_str() {
        return s.strip_prefix("--out-dir=").map(OsString::from);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        arg.as_bytes()
            .strip_prefix(b"--out-dir=")
            .map(|rest| OsStr::from_bytes(rest).to_os_string())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn stamp_lock_path(stamp_path: &Path) -> PathBuf {
    let mut lock_os = stamp_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

fn stamp_needs_refresh(stamp_path: &Path, debounce_secs: u64) -> bool {
    let Ok(meta) = fs::metadata(stamp_path) else {
        return true;
    };
    let Ok(mtime) = meta.modified() else {
        return true;
    };
    let elapsed = SystemTime::now()
        .duration_since(mtime)
        .unwrap_or(Duration::ZERO);
    elapsed >= Duration::from_secs(debounce_secs)
}

fn touch_stamp_file(stamp_path: &Path) -> bool {
    let Ok(mut file) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(stamp_path)
    else {
        return false;
    };
    if file.write_all(b"1").is_err() {
        return false;
    }
    let _ = file.set_modified(SystemTime::now());
    true
}

fn track_and_spawn_janitor(args: &[OsString]) -> anyhow::Result<()> {
    let env_target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let Some(candidate) = resolve_target_candidate(args, env_target_dir.as_deref()) else {
        return Ok(());
    };
    let Some(target_dir) = find_outer_target_dir(&candidate) else {
        return Ok(());
    };
    if is_ephemeral_cargo_install_dir(&target_dir) {
        return Ok(());
    }

    let paths = AppPaths::resolve()?;
    let stamp_name = format!("{}.stamp", fnv1a_hex(&target_dir.to_string_lossy()));
    let stamp_path = paths.active_dir().join(stamp_name);
    let debounce_secs = read_debounce_secs_fast(&paths).unwrap_or(DEFAULT_DEBOUNCE_SECS);
    if should_spawn_janitor(&stamp_path, debounce_secs) {
        spawn_detached_janitor(&target_dir)?;
    }
    Ok(())
}

fn resolve_target_candidate(args: &[OsString], env_target_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(out_dir) = extract_out_dir(args) {
        return Some(out_dir);
    }
    if has_crate_name_arg(args) {
        return env_target_dir.map(Path::to_path_buf);
    }
    None
}

fn has_crate_name_arg(args: &[OsString]) -> bool {
    args.iter().any(|arg| {
        arg == "--crate-name" || arg.to_str().is_some_and(|s| s.starts_with("--crate-name="))
    })
}

fn is_ephemeral_cargo_install_dir(target_dir: &Path) -> bool {
    let is_cargo_install_name = target_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("cargo-install"));
    let has_cargo_parent = target_dir
        .parent()
        .is_some_and(|parent| parent.join("Cargo.toml").is_file());
    is_cargo_install_name && !has_cargo_parent
}

#[cfg(windows)]
mod win_no_inherit {
    const STD_INPUT_HANDLE: u32 = (-10_i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11_i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12_i32) as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetHandleInformation(h_object: isize, lpdw_flags: *mut u32) -> i32;
        fn SetHandleInformation(h_object: isize, dw_mask: u32, dw_flags: u32) -> i32;
    }

    pub(super) struct StdHandleNoInheritGuard {
        saved: [(isize, u32); 3],
    }

    impl StdHandleNoInheritGuard {
        pub(super) fn new() -> Self {
            let mut saved = [(0_isize, 0_u32); 3];
            for (slot, std_id) in
                saved
                    .iter_mut()
                    .zip([STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE])
            {
                // SAFETY: Valid Win32 standard handle IDs and stack-local out-parameter.
                unsafe {
                    let h = GetStdHandle(std_id);
                    if h != 0 && h != -1 {
                        let mut flags = 0_u32;
                        if GetHandleInformation(h, &mut flags) != 0
                            && (flags & HANDLE_FLAG_INHERIT) != 0
                        {
                            let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                            *slot = (h, flags);
                        }
                    }
                }
            }
            Self { saved }
        }
    }

    impl Drop for StdHandleNoInheritGuard {
        fn drop(&mut self) {
            for &(h, flags) in &self.saved {
                if h != 0 && h != -1 {
                    // SAFETY: Restores original HANDLE_FLAG_INHERIT bit on saved standard handles.
                    unsafe {
                        let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, flags);
                    }
                }
            }
        }
    }
}

fn spawn_detached_janitor(target_dir: &Path) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("janitor").arg("--target").arg(target_dir);
    cmd.env("CARGO_SLIM_ACTIVE", "1");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    let _no_inherit_guard = {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        win_no_inherit::StdHandleNoInheritGuard::new()
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let _child = cmd.spawn()?;
    Ok(())
}

fn resolve_exec_command(rustc: &OsString, args: &[OsString]) -> (OsString, Vec<OsString>) {
    let current_exe = std::env::current_exe().ok();
    let inner = AppPaths::resolve()
        .ok()
        .and_then(|p| read_inner_wrapper_fast(&p));
    if let Some(wrapper) = inner
        && !is_self_wrapper(&wrapper, current_exe.as_deref())
    {
        let mut full_args = Vec::with_capacity(args.len() + 1);
        full_args.push(rustc.clone());
        full_args.extend(args.iter().cloned());
        return (OsString::from(wrapper), full_args);
    }
    (rustc.clone(), args.to_vec())
}

fn is_self_wrapper(wrapper: &str, current_exe: Option<&Path>) -> bool {
    if is_slim_wrapper_value(wrapper) {
        return true;
    }
    let Some(exe) = current_exe else {
        return false;
    };
    let wrapper_path = Path::new(wrapper);
    if normalize_path(wrapper_path) == normalize_path(exe) {
        return true;
    }
    if let (Ok(w_canon), Ok(e_canon)) = (canonical_key(wrapper_path), canonical_key(exe))
        && w_canon == e_canon
    {
        return true;
    }
    if !wrapper.contains(['/', '\\'])
        && let (Some(w_stem), Some(e_stem)) = (
            wrapper_path.file_stem().and_then(|s| s.to_str()),
            exe.file_stem().and_then(|s| s.to_str()),
        )
    {
        return w_stem.eq_ignore_ascii_case(e_stem);
    }
    false
}

fn exec_wrapped_command(mut cmd: Command, program: &OsStr) -> ExitCode {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!(
            "cargo-slim: failed to execute {}: {err}",
            program.to_string_lossy()
        );
        ExitCode::FAILURE
    }
    #[cfg(not(unix))]
    {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        match cmd.status() {
            Ok(status) => exit_code_from_status(status),
            Err(err) => {
                eprintln!(
                    "cargo-slim: failed to execute {}: {err}",
                    program.to_string_lossy()
                );
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(not(unix))]
fn exit_code_from_status(status: ExitStatus) -> ExitCode {
    match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(code) => {
            let byte = (code & 0xff) as u8;
            if byte == 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::from(byte)
            }
        }
        None => ExitCode::FAILURE,
    }
}

fn env_is_one(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

fn is_truthy_env(name: &str) -> bool {
    std::env::var(name).is_ok_and(|val| is_truthy_env_value(&val))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use tempfile::tempdir;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn classifies_cli_cargo_subcommand_and_rustc_wrapper_modes() {
        assert_eq!(
            classify_argv(&os(&["cargo-slim", "slim", "status"])),
            DispatchMode::Cli(os(&["cargo-slim", "status"]))
        );
        assert_eq!(
            classify_argv(&os(&["cargo-slim", "init"])),
            DispatchMode::Cli(os(&["cargo-slim", "init"]))
        );
        assert_eq!(
            classify_argv(&os(&["cargo-slim"])),
            DispatchMode::Cli(os(&["cargo-slim"]))
        );
        for flag in CLI_COMMANDS {
            assert_eq!(
                classify_argv(&os(&["cargo-slim", flag])),
                DispatchMode::Cli(os(&["cargo-slim", flag]))
            );
        }
        assert_eq!(
            classify_argv(&os(&["cargo-slim", "--unknown-flag"])),
            DispatchMode::Cli(os(&["cargo-slim", "--unknown-flag"]))
        );
        assert_eq!(
            classify_argv(&os(&[
                "cargo-slim",
                "/usr/bin/rustc",
                "--crate-name",
                "foo"
            ])),
            DispatchMode::Wrapper {
                rustc: OsString::from("/usr/bin/rustc"),
                args: os(&["--crate-name", "foo"]),
            }
        );
        assert_eq!(
            classify_argv(&os(&[
                "cargo-slim",
                r"C:\Users\dev\.rustup\bin\rustc.exe",
                "-vV"
            ])),
            DispatchMode::Wrapper {
                rustc: OsString::from(r"C:\Users\dev\.rustup\bin\rustc.exe"),
                args: os(&["-vV"]),
            }
        );
    }

    #[test]
    fn extracts_out_dir_from_separate_and_equals_forms() {
        assert_eq!(
            extract_out_dir(&os(&[
                "--crate-name",
                "foo",
                "--out-dir",
                "/tmp/target/debug/deps"
            ])),
            Some(PathBuf::from("/tmp/target/debug/deps"))
        );
        assert_eq!(
            extract_out_dir(&os(&["--emit=dep-info", "--out-dir=/tmp/target/release"])),
            Some(PathBuf::from("/tmp/target/release"))
        );
        assert_eq!(extract_out_dir(&os(&["--out-dir"])), None);
        assert_eq!(extract_out_dir(&os(&["--out-dir="])), None);
        assert_eq!(extract_out_dir(&os(&["-vV"])), None);
    }

    #[test]
    fn fnv1a_hex_produces_16_char_lowercase_hex() {
        assert_eq!(fnv1a_hex(""), "cbf29ce484222325");
        assert_eq!(fnv1a_hex("foobar"), "85944171f73967e8");
        let hashed = fnv1a_hex(r"D:\Work\proj\target");
        assert_eq!(hashed.len(), 16);
        assert!(
            hashed
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn concurrent_debounce_spawns_at_most_once_per_window() {
        let dir = tempdir().unwrap();
        let stamp = dir.path().join("active").join("demo.stamp");
        let barrier = Arc::new(Barrier::new(16));

        let mut handles = Vec::with_capacity(16);
        for _ in 0..16 {
            let b = Arc::clone(&barrier);
            let s = stamp.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                should_spawn_janitor(&s, 5)
            }));
        }

        let results: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let spawn_count = results.iter().filter(|&&won| won).count();
        assert_eq!(spawn_count, 1, "expected exactly 1 winner among 16 threads");
        assert!(!should_spawn_janitor(&stamp, 5));

        let past = SystemTime::now() - Duration::from_secs(10);
        fs::File::options()
            .write(true)
            .open(&stamp)
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert!(should_spawn_janitor(&stamp, 5));
    }

    #[test]
    fn anti_recursion_rejects_self_as_inner_wrapper() {
        let exe = Path::new("/usr/local/bin/custom-slim");
        assert!(is_self_wrapper("cargo-slim", Some(exe)));
        assert!(is_self_wrapper("/usr/local/bin/custom-slim", Some(exe)));
        assert!(is_self_wrapper("custom-slim", Some(exe)));
        assert!(!is_self_wrapper("sccache", Some(exe)));
    }

    #[test]
    fn configured_zero_debounce_spawns_without_waiting() {
        let dir = tempdir().unwrap();
        let paths = AppPaths {
            config_dir: dir.path().join("config"),
            state_dir: dir.path().join("state"),
            cargo_home: dir.path().join("cargo"),
        };
        let mut cfg = crate::config::Config::default();
        cfg.set_key("debounce_secs", "0").unwrap();
        cfg.save(&paths).unwrap();

        let debounce = read_debounce_secs_fast(&paths).unwrap();
        assert_eq!(debounce, 0);

        let stamp = paths.active_dir().join("demo.stamp");
        assert!(should_spawn_janitor(&stamp, debounce));
        assert!(should_spawn_janitor(&stamp, debounce));
    }

    #[test]
    fn target_candidate_prefers_out_dir_and_skips_rustc_probes() {
        let env_dir = Path::new("/env/shared-target");
        // --out-dir wins over CARGO_TARGET_DIR (e.g. `cargo build --target-dir /other`).
        assert_eq!(
            resolve_target_candidate(
                &os(&[
                    "--crate-name",
                    "app",
                    "--out-dir",
                    "/other/target/debug/deps"
                ]),
                Some(env_dir)
            ),
            Some(PathBuf::from("/other/target/debug/deps"))
        );
        // Probe invocations like `rustc -vV` or `--print=cfg` must NOT trigger tracking even when CARGO_TARGET_DIR is set.
        assert_eq!(resolve_target_candidate(&os(&["-vV"]), Some(env_dir)), None);
        assert_eq!(
            resolve_target_candidate(&os(&["--print=cfg"]), Some(env_dir)),
            None
        );
        // Fallback to CARGO_TARGET_DIR works for real crate compilations without --out-dir.
        assert_eq!(
            resolve_target_candidate(&os(&["--crate-name", "app"]), Some(env_dir)),
            Some(env_dir.to_path_buf())
        );
    }

    #[test]
    fn skips_ephemeral_cargo_install_target_directories() {
        let dir = tempdir().unwrap();

        // Standard `cargo install` temp build directory (no Cargo.toml in parent).
        let ephemeral = dir.path().join("cargo-installOMG21p");
        fs::create_dir_all(&ephemeral).unwrap();
        assert!(is_ephemeral_cargo_install_dir(&ephemeral));

        // A real crate whose directory name happens to start with `cargo-install` (has Cargo.toml in parent).
        let real_pkg = dir.path().join("cargo-install-helper");
        let real_target = real_pkg.join("target");
        fs::create_dir_all(&real_target).unwrap();
        fs::write(
            real_pkg.join("Cargo.toml"),
            "[package]\nname = \"helper\"\n",
        )
        .unwrap();
        assert!(!is_ephemeral_cargo_install_dir(&real_target));

        // Even a dir literally named `cargo-installfoo` under a Cargo project is not ephemeral.
        let nested_under_proj = real_pkg.join("cargo-installfoo");
        fs::create_dir_all(&nested_under_proj).unwrap();
        assert!(!is_ephemeral_cargo_install_dir(&nested_under_proj));
    }
}
