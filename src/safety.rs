use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use thiserror::Error;
use walkdir::WalkDir;

use crate::paths::{canonical_key, normalize_path};

const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
const MAX_TARGET_ROLLUP_DEPTH: usize = 6;
const LOCK_DISCOVERY_MAX_DEPTH: usize = 2;

#[derive(Debug, Error)]
pub enum SafetyError {
    #[error("target directory does not exist")]
    NotFound,
    #[error("target path is a symlink")]
    IsSymlink,
    #[error(
        "directory is missing Cargo target markers (CACHEDIR.TAG, .rustc_info.json, or .cargo-lock)"
    )]
    MissingCargoMarker,
    #[error("directory contains project files (Cargo.toml or .git)")]
    ContainsProjectFiles,
    #[error("refusing to operate on filesystem root or user home directory")]
    ForbiddenRootOrHome,
    #[error("target directory is currently locked by an active Cargo process")]
    TargetLocked,
    #[error("path is outside the validated target directory")]
    OutsideTargetDir,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug)]
pub struct TargetLocks {
    locks: Vec<(PathBuf, File)>,
}

impl Drop for TargetLocks {
    fn drop(&mut self) {
        for (_, file) in self.locks.drain(..) {
            let _ = file.unlock();
        }
    }
}

impl TargetLocks {
    pub fn try_acquire(target_dir: &Path) -> Result<Self, SafetyError> {
        let mut discovered = Vec::new();
        discover_cargo_locks(target_dir, 0, &mut discovered)?;

        let root_lock = target_dir.join(".cargo-lock");
        if let Ok(meta) = fs::symlink_metadata(&root_lock)
            && meta.file_type().is_symlink()
        {
            return Err(SafetyError::IsSymlink);
        }

        let mut locks = Vec::with_capacity(discovered.len() + 1);
        let mut has_root_lock = false;
        for path in discovered {
            if path == root_lock {
                has_root_lock = true;
            }
            locks.push((path.clone(), try_lock_file(&path, false)?));
        }
        if !has_root_lock {
            locks.push((root_lock.clone(), try_lock_file(&root_lock, true)?));
        }
        Ok(Self { locks })
    }
}

pub fn has_cargo_target_marker(dir: &Path) -> bool {
    has_valid_cachedir_tag(&dir.join("CACHEDIR.TAG"))
        || is_regular_file(&dir.join(".rustc_info.json"))
        || is_regular_file(&dir.join(".cargo-lock"))
}

pub fn validate_target_dir(path: &Path) -> Result<PathBuf, SafetyError> {
    let meta = check_not_symlink(path)?;
    if !meta.is_dir() {
        return Err(SafetyError::Io(std::io::Error::new(
            ErrorKind::NotADirectory,
            "target path is not a directory",
        )));
    }
    let canon = canonical_key(path)?;
    if is_root_or_home(&canon) {
        return Err(SafetyError::ForbiddenRootOrHome);
    }
    if has_project_files(&canon) {
        return Err(SafetyError::ContainsProjectFiles);
    }
    if !has_cargo_target_marker(&canon) {
        return Err(SafetyError::MissingCargoMarker);
    }
    Ok(canon)
}

pub fn is_probable_cargo_target_for_scan(dir: &Path) -> bool {
    validate_cargo_target_for_scan(dir).is_some()
}

pub(crate) fn validate_cargo_target_for_scan(dir: &Path) -> Option<PathBuf> {
    let canon = validate_target_dir(dir).ok()?;
    has_cargo_scan_evidence(&canon).then_some(canon)
}

pub fn find_outer_target_dir(start: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(start).unwrap_or_else(|_| start.to_path_buf());
    let mut outermost = None;
    for ancestor in abs.ancestors().take(MAX_TARGET_ROLLUP_DEPTH + 1) {
        if is_rollup_boundary(ancestor) {
            break;
        }
        if let Ok(valid) = validate_target_dir(ancestor) {
            outermost = Some(valid);
        }
    }
    outermost
}

pub fn is_target_locked(target_dir: &Path) -> bool {
    let mut lock_paths = Vec::new();
    if discover_cargo_locks(target_dir, 0, &mut lock_paths).is_err() {
        return true;
    }
    for path in lock_paths {
        match OpenOptions::new().read(true).write(true).open(&path) {
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => return true,
            Ok(file) => match file.try_lock() {
                Ok(()) => {
                    let _ = file.unlock();
                }
                Err(TryLockError::WouldBlock) | Err(TryLockError::Error(_)) => return true,
            },
        }
    }
    false
}

pub fn safe_remove_subdir(target_dir: &Path, subdir: &Path) -> Result<u64, SafetyError> {
    let canon_target = validate_target_dir(target_dir)?;
    let sub_meta = check_not_symlink(subdir)?;
    let canon_sub = canonical_key(subdir)?;
    if canon_sub == canon_target || !canon_sub.starts_with(&canon_target) {
        return Err(SafetyError::OutsideTargetDir);
    }

    let locks = TargetLocks::try_acquire(&canon_target)?;
    let bytes = measure_dir_bytes(&canon_sub);
    let (locked_files, protected_dirs) = build_lock_sets(&canon_sub, &locks);
    if sub_meta.is_dir() {
        if locked_files.is_empty() {
            fs::remove_dir_all(&canon_sub)?;
        } else {
            remove_children_preserving_locks(&canon_sub, &locked_files, &protected_dirs)?;
            drop(locks);
            fs::remove_dir_all(&canon_sub)?;
        }
    } else {
        if locked_files.contains(&canon_sub) {
            drop(locks);
        }
        fs::remove_file(&canon_sub)?;
    }
    Ok(bytes)
}

pub fn safe_remove_whole_target(target_dir: &Path) -> Result<u64, SafetyError> {
    let canon_target = validate_target_dir(target_dir)?;
    let locks = TargetLocks::try_acquire(&canon_target)?;
    let bytes = measure_dir_bytes(&canon_target);
    let (locked_files, protected_dirs) = build_lock_sets(&canon_target, &locks);
    remove_children_preserving_locks(&canon_target, &locked_files, &protected_dirs)?;
    drop(locks);
    fs::remove_dir_all(&canon_target)?;
    Ok(bytes)
}

fn check_not_symlink(path: &Path) -> Result<Metadata, SafetyError> {
    let check_path: PathBuf = if path.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        path.components().collect()
    };
    let meta = fs::symlink_metadata(&check_path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            SafetyError::NotFound
        } else {
            SafetyError::Io(err)
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(SafetyError::IsSymlink);
    }
    Ok(meta)
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

fn has_valid_cachedir_tag(path: &Path) -> bool {
    if !is_regular_file(path) {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 43];
    file.read_exact(&mut buf).is_ok() && buf == *CACHEDIR_SIGNATURE
}

fn is_root_or_home(canon: &Path) -> bool {
    if canon.parent().is_none() {
        return true;
    }
    if let Some(base) = BaseDirs::new() {
        let home = base.home_dir();
        let home_key = canonical_key(home).unwrap_or_else(|_| normalize_path(home));
        if canon == home_key {
            return true;
        }
    }
    false
}

fn has_project_files(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join("Cargo.toml")).is_ok()
        || fs::symlink_metadata(dir.join(".git")).is_ok()
}

fn is_rollup_boundary(ancestor: &Path) -> bool {
    if has_project_files(ancestor) {
        return true;
    }
    let check = canonical_key(ancestor).unwrap_or_else(|_| normalize_path(ancestor));
    is_root_or_home(&check)
}

fn has_cargo_scan_evidence(dir: &Path) -> bool {
    is_regular_file(&dir.join(".rustc_info.json"))
        || is_regular_file(&dir.join(".cargo-lock"))
        || dir.file_name() == Some(OsStr::new("target"))
        || dir.parent().is_some_and(|p| p.join("Cargo.toml").is_file())
        || cachedir_tag_mentions_cargo(&dir.join("CACHEDIR.TAG"))
}

fn cachedir_tag_mentions_cargo(path: &Path) -> bool {
    if !has_valid_cachedir_tag(path) {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut buf = Vec::new();
    if file.take(4096).read_to_end(&mut buf).is_err() {
        return false;
    }
    String::from_utf8_lossy(&buf)
        .to_ascii_lowercase()
        .contains("cargo")
}

fn discover_cargo_locks(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), SafetyError> {
    let lock_path = dir.join(".cargo-lock");
    if is_regular_file(&lock_path) {
        out.push(lock_path);
    }
    if depth >= LOCK_DISCOVERY_MAX_DEPTH {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(SafetyError::Io(err)),
    };
    for entry in entries {
        let entry = entry?;
        let ft = entry.file_type()?;
        if !ft.is_symlink() && ft.is_dir() {
            discover_cargo_locks(&entry.path(), depth + 1, out)?;
        }
    }
    Ok(())
}

fn try_lock_file(path: &Path, create: bool) -> Result<File, SafetyError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(SafetyError::TargetLocked),
        Err(TryLockError::Error(err)) => Err(SafetyError::Io(err)),
    }
}

fn measure_dir_bytes(path: &Path) -> u64 {
    WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|meta| meta.len())
        .sum()
}

fn build_lock_sets(base: &Path, locks: &TargetLocks) -> (HashSet<PathBuf>, HashSet<PathBuf>) {
    let mut locked_files = HashSet::new();
    let mut protected_dirs = HashSet::new();
    for (lock_path, _) in &locks.locks {
        if !lock_path.starts_with(base) {
            continue;
        }
        locked_files.insert(lock_path.clone());
        let mut cur = lock_path.parent();
        while let Some(dir) = cur {
            if dir == base || !dir.starts_with(base) {
                break;
            }
            protected_dirs.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }
    (locked_files, protected_dirs)
}

fn remove_children_preserving_locks(
    dir: &Path,
    locked_files: &HashSet<PathBuf>,
    protected_dirs: &HashSet<PathBuf>,
) -> Result<(), SafetyError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if locked_files.contains(&path) {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            remove_symlink(&path)?;
        } else if ft.is_dir() {
            if protected_dirs.contains(&path) {
                remove_children_preserving_locks(&path, locked_files, protected_dirs)?;
            } else {
                fs::remove_dir_all(&path)?;
            }
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn remove_symlink(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
            return fs::remove_dir(path);
        }
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use tempfile::tempdir;

    const VALID_CACHEDIR_TAG: &str =
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag.\n";

    fn write_cachedir_tag(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("CACHEDIR.TAG"), VALID_CACHEDIR_TAG).unwrap();
    }

    #[cfg(unix)]
    fn try_create_dir_symlink(link: &Path, target: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn try_create_dir_symlink(link: &Path, target: &Path) -> bool {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => true,
            Err(err)
                if err.kind() == ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(1314) =>
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                    .is_ok_and(|out| out.status.success())
            }
            Err(err) => panic!("unexpected symlink error: {err}"),
        }
    }

    #[test]
    fn rejects_directory_containing_cargo_toml_or_git() {
        let dir = tempdir().unwrap();

        let with_cargo_toml = dir.path().join("proj_root");
        write_cachedir_tag(&with_cargo_toml);
        fs::write(
            with_cargo_toml.join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();
        assert!(matches!(
            validate_target_dir(&with_cargo_toml),
            Err(SafetyError::ContainsProjectFiles)
        ));

        let with_git = dir.path().join("git_root");
        write_cachedir_tag(&with_git);
        fs::create_dir_all(with_git.join(".git")).unwrap();
        assert!(matches!(
            validate_target_dir(&with_git),
            Err(SafetyError::ContainsProjectFiles)
        ));
    }

    #[test]
    fn rejects_missing_marker_and_outside_subdir_and_symlinks() {
        let dir = tempdir().unwrap();

        let no_marker = dir.path().join("plain");
        fs::create_dir_all(&no_marker).unwrap();
        assert!(matches!(
            validate_target_dir(&no_marker),
            Err(SafetyError::MissingCargoMarker)
        ));

        let target = dir.path().join("target");
        write_cachedir_tag(&target);
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();

        assert!(matches!(
            safe_remove_subdir(&target, &outside),
            Err(SafetyError::OutsideTargetDir)
        ));
        assert!(matches!(
            safe_remove_subdir(&target, &target),
            Err(SafetyError::OutsideTargetDir)
        ));

        let link = dir.path().join("target_link");
        if try_create_dir_symlink(&link, &target) {
            assert!(matches!(
                validate_target_dir(&link),
                Err(SafetyError::IsSymlink)
            ));
            let sub_link = target.join("sub_link");
            if try_create_dir_symlink(&sub_link, &outside) {
                assert!(matches!(
                    safe_remove_subdir(&target, &sub_link),
                    Err(SafetyError::IsSymlink)
                ));
            }
        }
    }

    #[test]
    fn rolls_up_nested_rust_analyzer_target_to_outer_target() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();

        let target = proj.join("target");
        write_cachedir_tag(&target);

        let ra_target = target.join("rust-analyzer");
        write_cachedir_tag(&ra_target);

        let deps = ra_target.join("debug").join("deps");
        fs::create_dir_all(&deps).unwrap();

        let expected = canonical_key(&target).unwrap();
        assert_eq!(find_outer_target_dir(&deps), Some(expected.clone()));
        assert_eq!(
            find_outer_target_dir(&ra_target.join("debug").join("nonexistent")),
            Some(expected)
        );
    }

    #[test]
    fn detects_active_nested_lock_and_deletes_safely_when_unlocked() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        write_cachedir_tag(&target);

        let ra_dir = target.join("rust-analyzer");
        fs::create_dir_all(&ra_dir).unwrap();
        let nested_lock = ra_dir.join(".cargo-lock");
        fs::write(&nested_lock, b"").unwrap();

        let artifact_dir = target.join("debug");
        fs::create_dir_all(&artifact_dir).unwrap();
        fs::write(artifact_dir.join("artifact.rlib"), vec![b'a'; 2048]).unwrap();

        let lock_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&nested_lock)
            .unwrap();
        lock_handle.try_lock().unwrap();

        assert!(is_target_locked(&target));
        assert!(matches!(
            safe_remove_whole_target(&target),
            Err(SafetyError::TargetLocked)
        ));
        assert!(target.exists());

        drop(lock_handle);
        assert!(!is_target_locked(&target));

        let reclaimed = safe_remove_whole_target(&target).unwrap();
        assert!(reclaimed >= 2048);
        assert!(!target.exists());
    }

    #[test]
    fn safe_remove_subdir_preserves_target_and_reclaims_bytes() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        write_cachedir_tag(&target);

        let debug_deps = target.join("debug").join("deps");
        fs::create_dir_all(&debug_deps).unwrap();
        fs::write(debug_deps.join("lib.rlib"), vec![1u8; 1024]).unwrap();

        let release_dir = target.join("release");
        fs::create_dir_all(&release_dir).unwrap();
        fs::write(release_dir.join("app.bin"), vec![2u8; 512]).unwrap();

        let reclaimed = safe_remove_subdir(&target, &target.join("debug")).unwrap();
        assert_eq!(reclaimed, 1024);
        assert!(!target.join("debug").exists());
        assert!(target.exists());
        assert!(release_dir.join("app.bin").exists());
    }

    #[test]
    fn rejects_root_and_home_directory() {
        #[cfg(windows)]
        let root = Path::new(r"C:\");
        #[cfg(not(windows))]
        let root = Path::new("/");
        assert!(matches!(
            validate_target_dir(root),
            Err(SafetyError::ForbiddenRootOrHome)
        ));

        if let Some(base) = BaseDirs::new() {
            let home = base.home_dir();
            if home.exists()
                && fs::symlink_metadata(home).is_ok_and(|m| !m.file_type().is_symlink())
            {
                assert!(matches!(
                    validate_target_dir(home),
                    Err(SafetyError::ForbiddenRootOrHome)
                ));
            }
        }
    }

    #[test]
    fn checks_markers_and_depth2_lock_and_locked_subdir_removal() {
        let dir = tempdir().unwrap();

        let bad_tag = dir.path().join("bad_tag");
        fs::create_dir_all(&bad_tag).unwrap();
        fs::write(bad_tag.join("CACHEDIR.TAG"), "Signature: wrong\n").unwrap();
        assert!(!has_cargo_target_marker(&bad_tag));

        let rustc_info = dir.path().join("rustc_info");
        fs::create_dir_all(&rustc_info).unwrap();
        fs::write(rustc_info.join(".rustc_info.json"), "{}").unwrap();
        assert!(has_cargo_target_marker(&rustc_info));

        let lock_only = dir.path().join("lock_only");
        fs::create_dir_all(&lock_only).unwrap();
        fs::write(lock_only.join(".cargo-lock"), b"").unwrap();
        assert!(has_cargo_target_marker(&lock_only));

        let target = dir.path().join("target");
        write_cachedir_tag(&target);
        let depth2_dir = target.join("a").join("b");
        fs::create_dir_all(&depth2_dir).unwrap();
        let depth2_lock = depth2_dir.join(".cargo-lock");
        fs::write(&depth2_lock, b"").unwrap();
        fs::write(depth2_dir.join("data.bin"), vec![7u8; 256]).unwrap();

        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&depth2_lock)
            .unwrap();
        handle.try_lock().unwrap();
        assert!(is_target_locked(&target));
        drop(handle);
        assert!(!is_target_locked(&target));

        let reclaimed = safe_remove_subdir(&target, &target.join("a")).unwrap();
        assert_eq!(reclaimed, 256);
        assert!(!target.join("a").exists());
        assert!(target.exists());
    }

    #[test]
    fn find_outer_target_dir_stops_at_project_boundary() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        write_cachedir_tag(&workspace);

        let proj = workspace.join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\nname = \"proj\"\n").unwrap();

        let target = proj.join("target");
        write_cachedir_tag(&target);
        let deps = target.join("debug").join("deps");
        fs::create_dir_all(&deps).unwrap();

        let expected = canonical_key(&target).unwrap();
        assert_eq!(find_outer_target_dir(&deps), Some(expected));

        let sub = proj.join("sub");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(find_outer_target_dir(&sub), None);
    }

    #[test]
    fn rejects_symlink_with_trailing_separator() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        write_cachedir_tag(&target);

        let link = dir.path().join("target_link");
        if try_create_dir_symlink(&link, &target) {
            let with_slash = PathBuf::from(format!("{}/", link.display()));
            assert!(matches!(
                validate_target_dir(&with_slash),
                Err(SafetyError::IsSymlink)
            ));
            let with_dot = link.join(".");
            assert!(matches!(
                validate_target_dir(&with_dot),
                Err(SafetyError::IsSymlink)
            ));
        }
    }

    #[test]
    fn try_acquire_locks_nested_before_creating_root_lock() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        write_cachedir_tag(&target);

        let ra_dir = target.join("rust-analyzer");
        fs::create_dir_all(&ra_dir).unwrap();
        let nested_lock = ra_dir.join(".cargo-lock");
        fs::write(&nested_lock, b"").unwrap();

        let lock_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&nested_lock)
            .unwrap();
        lock_handle.try_lock().unwrap();

        let root_lock = target.join(".cargo-lock");
        assert!(!root_lock.exists());
        assert!(matches!(
            TargetLocks::try_acquire(&target),
            Err(SafetyError::TargetLocked)
        ));
        assert!(
            !root_lock.exists(),
            "root .cargo-lock must not be created when nested lock is held"
        );
    }
}
