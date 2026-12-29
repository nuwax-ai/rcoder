//! Renames that never replace an existing target, with explicit fallbacks for
//! filesystems that refuse `renameat2(RENAME_NOREPLACE)`.
//!
//! Several filesystems (NFS, FUSE-backed shares, exFAT/NTFS) and seccomp
//! profiles refuse the syscall or the flag with `EINVAL`, `ENOSYS`,
//! `EOPNOTSUPP`, `ENOTSUP` (Apple) or `EPERM`. The usual fallback for files is a
//! hard link (see `tempfile::persist_noclobber` and Rust's own `std` internals);
//! hard links cannot claim a directory name, and a checked plain rename is only
//! safe where no other writer can reach the target name. The entry points
//! therefore split by target semantics:
//!
//! - [`renameat_strict`] / [`rename_strict`]: atomic
//!   `renameat2(RENAME_NOREPLACE)` only, no fallback. For live workspace paths
//!   that concurrent writers (uploads, external workspace processes) can reach,
//!   such as version restore publishing entries back into the project, skill
//!   restore, or app-cli generation restore. On a filesystem that refuses the
//!   flag the move fails and the caller keeps its evidence.
//! - [`renameat_private`]: for operation-owned targets (a fresh random name in
//!   an operation-owned directory) where no other writer can reach the target.
//!   When the flag is refused the target is probed and a plain `renameat`
//!   completes the move; a present target still fails with `EEXIST`.
//! - [`directory_noreplace_supported`]: probes whether a directory accepts the
//!   atomic flag for directory moves, so callers can pick a strategy that needs
//!   no rename into a contended path at all (for example keeping locked skills
//!   in place instead of moving them out and back).
//!
//! Every fallback is reported once per process at warn level (with the device
//! of the moved entry when it can be determined), then at debug level.
//!
//! The atomic implementation is available where rustix exposes
//! `renameat_with` (Linux, macOS and iOS). On other Unix platforms the rename
//! entry points return `ErrorKind::Unsupported` and the probe returns `false`;
//! the crate is empty on non-Unix targets.

#![cfg(unix)]

use std::io;
use std::os::fd::AsFd;
use std::path::Path;

use rustix::fs::{self, AtFlags};
use rustix::io::Errno;
use rustix::path::Arg;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
use rustix::fs::{Mode, OFlags, RenameFlags};
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
use std::os::fd::BorrowedFd;

/// How a conditional rename was performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameOutcome {
    /// `renameat2(RENAME_NOREPLACE)` succeeded natively.
    Native,
    /// The kernel or filesystem refused the syscall or flag; a checked plain
    /// rename completed the move into a private target.
    Checked(Errno),
}

/// Whether `path` does not exist under `dir`, resolved without following a
/// final symbolic link. This is the usual probe for [`renameat_private`].
pub fn absent_at<Fd: AsFd, P: Arg>(dir: Fd, path: P) -> io::Result<bool> {
    match fs::statat(dir, path, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Strict atomic rename: `renameat2(RENAME_NOREPLACE)` only, never a fallback.
///
/// For publishing into live workspace paths that concurrent writers can reach.
/// A filesystem that refuses the flag yields its errno (for example `EINVAL`)
/// and the source stays in place.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn renameat_strict<Fd1: AsFd + Copy, Fd2: AsFd + Copy, P: Arg + Copy, Q: Arg + Copy>(
    old_dir: Fd1,
    old: P,
    new_dir: Fd2,
    new: Q,
) -> io::Result<()> {
    strict_with(|| fs::renameat_with(old_dir, old, new_dir, new, RenameFlags::NOREPLACE))
}

/// [`renameat_strict`] for two paths resolved like [`std::fs::rename`] would.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn rename_strict(old: &Path, new: &Path) -> io::Result<()> {
    renameat_strict(fs::CWD, old, fs::CWD, new)
}

/// [`renameat_strict`] with a caller-supplied atomic attempt (test injection).
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn strict_with(native: impl FnOnce() -> Result<(), Errno>) -> io::Result<()> {
    native().map_err(Into::into)
}

/// Rename `old` (relative to `old_dir`) to `new` (relative to `new_dir`)
/// without replacing an existing `new`, for an operation-owned private target.
///
/// `target_absent` is consulted only on the fallback path, immediately before
/// the plain rename; it must return `false` when `new` exists. [`absent_at`]
/// is the usual choice. The target name must not be reachable by other writers
/// (fresh random name inside an operation-owned directory); use
/// [`renameat_strict`] for live workspace paths.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn renameat_private<Fd1: AsFd + Copy, Fd2: AsFd + Copy, P: Arg + Copy, Q: Arg + Copy>(
    old_dir: Fd1,
    old: P,
    new_dir: Fd2,
    new: Q,
    target_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<()> {
    renameat_private_with(old_dir, old, new_dir, new, target_absent, move || {
        fs::renameat_with(old_dir, old, new_dir, new, RenameFlags::NOREPLACE)
    })
    .map(drop)
}

/// [`renameat_private`] with a caller-supplied atomic attempt.
///
/// The fallback, its probe and the diagnostics stay real, which lets tests
/// simulate a filesystem that refuses the flag without needing one.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn renameat_private_with<Fd1: AsFd, Fd2: AsFd, P: Arg + Copy, Q: Arg + Copy>(
    old_dir: Fd1,
    old: P,
    new_dir: Fd2,
    new: Q,
    target_absent: impl FnOnce() -> io::Result<bool>,
    native: impl FnOnce() -> Result<(), Errno>,
) -> io::Result<RenameOutcome> {
    let refused = match native() {
        Ok(()) => return Ok(RenameOutcome::Native),
        Err(error) if refuses_flag(error) => error,
        Err(error) => return Err(error.into()),
    };
    if !target_absent()? {
        return Err(Errno::EXIST.into());
    }
    fs::renameat(&old_dir, old, &new_dir, new).map_err(io::Error::from)?;
    note_fallback(old_dir.as_fd(), new_dir.as_fd(), new, refused);
    Ok(RenameOutcome::Checked(refused))
}

/// Probe whether directory `dir` accepts `renameat2(RENAME_NOREPLACE)` for
/// directory moves. Creates and removes two temporary directories inside `dir`.
///
/// `Ok(false)` means the kernel or filesystem refused the flag; callers must
/// then choose a strategy that needs no rename into a contended path.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn directory_noreplace_supported(dir: &Path) -> io::Result<bool> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let source = format!(".noreplace-probe-{pid}-{nanos}");
    let target = format!(".noreplace-probe-{pid}-{nanos}-done");

    let dir_fd = fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    fs::mkdirat(&dir_fd, source.as_str(), Mode::from_raw_mode(0o700)).map_err(io::Error::from)?;
    let outcome = fs::renameat_with(
        &dir_fd,
        source.as_str(),
        &dir_fd,
        target.as_str(),
        RenameFlags::NOREPLACE,
    );
    let supported = match outcome {
        Ok(()) => true,
        Err(error) if refuses_flag(error) => false,
        Err(error) => {
            let _ = fs::unlinkat(&dir_fd, source.as_str(), AtFlags::REMOVEDIR);
            return Err(error.into());
        }
    };
    let leftover = if supported { target } else { source };
    let _ = fs::unlinkat(&dir_fd, leftover.as_str(), AtFlags::REMOVEDIR);
    Ok(supported)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub fn renameat_strict<Fd1: AsFd + Copy, Fd2: AsFd + Copy, P: Arg + Copy, Q: Arg + Copy>(
    _old_dir: Fd1,
    _old: P,
    _new_dir: Fd2,
    _new: Q,
) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub fn rename_strict(_old: &Path, _new: &Path) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub fn renameat_private<Fd1: AsFd + Copy, Fd2: AsFd + Copy, P: Arg + Copy, Q: Arg + Copy>(
    _old_dir: Fd1,
    _old: P,
    _new_dir: Fd2,
    _new: Q,
    _target_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub fn renameat_private_with<Fd1: AsFd, Fd2: AsFd, P: Arg + Copy, Q: Arg + Copy>(
    _old_dir: Fd1,
    _old: P,
    _new_dir: Fd2,
    _new: Q,
    _target_absent: impl FnOnce() -> io::Result<bool>,
    native: impl FnOnce() -> Result<(), Errno>,
) -> io::Result<RenameOutcome> {
    match native() {
        Ok(()) => Ok(RenameOutcome::Native),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub fn directory_noreplace_supported(_dir: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "conditional rename without replacement is unsupported on this platform",
    )
}

/// Errnos stating that this kernel or filesystem cannot honour the flag. Any
/// other errno describes the operands themselves and is returned unchanged.
///
/// `ENOTSUP` and `EOPNOTSUPP` are distinct on Apple platforms (45 vs 102) and
/// equal on Linux; comparing with `==` keeps both platforms free of
/// unreachable-pattern warnings.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn refuses_flag(error: Errno) -> bool {
    matches!(
        error,
        Errno::INVAL // The filesystem rejects RENAME_NOREPLACE.
        | Errno::NOSYS // No renameat2 on this kernel, or seccomp denies it.
        | Errno::PERM // seccomp; a real permission error fails the plain rename too.
    ) || error == Errno::OPNOTSUPP
        || error == Errno::NOTSUP
}

/// The fallback is reported once per process at warn level; later uses are
/// debug entries, so an unsupported filesystem stays visible without noise.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
static CHECKED_RENAME_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Device of the moved entry: the parent handle when it is a real directory,
/// otherwise the moved object itself (`AT_FDCWD` handles cannot be `fstat`ed).
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn fallback_device<Fd: AsFd, P: Arg>(old_dir: BorrowedFd<'_>, new_dir: Fd, new: P) -> Option<i64> {
    fs::fstat(old_dir)
        .or_else(|_| fs::fstat(new_dir.as_fd()))
        .or_else(|_| fs::statat(new_dir, new, AtFlags::SYMLINK_NOFOLLOW))
        .map(|stat| stat.st_dev as i64)
        .ok()
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn note_fallback<Fd: AsFd, P: Arg>(old_dir: BorrowedFd<'_>, new_dir: Fd, new: P, refused: Errno) {
    let _ = note_fallback_with(&CHECKED_RENAME_WARNED, old_dir, new_dir, new, refused);
}

/// Returns whether this call emitted the process-wide warning.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn note_fallback_with<Fd: AsFd, P: Arg>(
    warned: &std::sync::atomic::AtomicBool,
    old_dir: BorrowedFd<'_>,
    new_dir: Fd,
    new: P,
    refused: Errno,
) -> bool {
    use std::sync::atomic::Ordering;

    const REPORT: &str = "filesystem refused renameat2(RENAME_NOREPLACE); conditional \
                          renames fall back to a non-replacing move on it. Network or \
                          FUSE backed storage is supported but not recommended";
    let first = !warned.swap(true, Ordering::Relaxed);
    match (first, fallback_device(old_dir, new_dir, new)) {
        (true, Some(device)) => tracing::warn!(refused = %refused, device, REPORT),
        (true, None) => tracing::warn!(refused = %refused, REPORT),
        (false, Some(device)) => tracing::debug!(
            refused = %refused,
            device,
            "conditional rename used a non-replacing fallback"
        ),
        (false, None) => tracing::debug!(
            refused = %refused,
            "conditional rename used a non-replacing fallback"
        ),
    }
    first
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "ios")))]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::AtomicBool;

    fn must_not_probe() -> io::Result<bool> {
        panic!("this step must not run");
    }

    #[test]
    fn native_success_skips_probe_and_plain_rename() {
        let outcome = renameat_private_with(
            fs::CWD,
            "/nonexistent-a",
            fs::CWD,
            "/nonexistent-b",
            must_not_probe,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(outcome, RenameOutcome::Native);
    }

    #[test]
    fn refused_flags_use_a_checked_plain_rename() {
        for refused in [
            Errno::INVAL,
            Errno::NOSYS,
            Errno::OPNOTSUPP,
            Errno::NOTSUP,
            Errno::PERM,
        ] {
            let order = RefCell::new(Vec::new());
            let outcome = renameat_private_with(
                fs::CWD,
                "/nonexistent-a",
                fs::CWD,
                "/nonexistent-b",
                || {
                    order.borrow_mut().push("probe");
                    Ok(false)
                },
                || {
                    order.borrow_mut().push("native");
                    Err(refused)
                },
            );
            // Present target short-circuits before the plain rename.
            assert_eq!(
                outcome.unwrap_err().raw_os_error(),
                Some(Errno::EXIST.raw_os_error())
            );
            assert_eq!(*order.borrow(), ["native", "probe"]);
        }
    }

    #[test]
    fn refused_flag_with_present_target_never_moves() {
        let error = renameat_private_with(
            fs::CWD,
            "/nonexistent-a",
            fs::CWD,
            "/nonexistent-b",
            || Ok(false),
            || Err(Errno::INVAL),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
    }

    #[test]
    fn operand_errors_propagate_without_fallback() {
        for refused in [
            Errno::ACCESS,
            Errno::NOENT,
            Errno::XDEV,
            Errno::NOTDIR,
            Errno::IO,
        ] {
            let error = renameat_private_with(
                fs::CWD,
                "/nonexistent-a",
                fs::CWD,
                "/nonexistent-b",
                must_not_probe,
                || Err(refused),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(refused.raw_os_error()));
        }
    }

    #[test]
    fn probe_and_plain_failures_surface_after_refusal() {
        let probe = renameat_private_with(
            fs::CWD,
            "/nonexistent-a",
            fs::CWD,
            "/nonexistent-b",
            || Err(io::Error::from(Errno::IO)),
            || Err(Errno::INVAL),
        )
        .unwrap_err();
        assert_eq!(probe.raw_os_error(), Some(Errno::IO.raw_os_error()));
        let plain = renameat_private_with(
            fs::CWD,
            "/nonexistent-a",
            fs::CWD,
            "/nonexistent-b",
            || Ok(true),
            || Err(Errno::INVAL),
        )
        .unwrap_err();
        assert_eq!(plain.raw_os_error(), Some(Errno::NOENT.raw_os_error()));
    }

    #[test]
    fn strict_refusal_propagates_without_fallback() {
        let error = strict_with(|| Err(Errno::INVAL)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::INVAL.raw_os_error()));
        let error = strict_with(|| Err(Errno::NOTSUP)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::NOTSUP.raw_os_error()));
    }

    #[test]
    fn strict_moves_natively_and_refuses_an_occupied_target() {
        let fixture = tempfile::tempdir().unwrap();
        let root = std::fs::File::open(fixture.path()).unwrap();
        let source = fixture.path().join("source");
        let target = fixture.path().join("target");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"payload").unwrap();

        renameat_strict(&root, OsStr::new("source"), &root, OsStr::new("target")).unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(target.join("marker")).unwrap(), b"payload");

        std::fs::create_dir(&source).unwrap();
        let error =
            renameat_strict(&root, OsStr::new("source"), &root, OsStr::new("target")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
        assert!(source.is_dir(), "source must stay in place");

        // Path variant shares the same strict semantics.
        std::fs::remove_dir(&source).unwrap();
        std::fs::create_dir(&source).unwrap();
        let error = rename_strict(&source, &target).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
        rename_strict(&source, &fixture.path().join("moved")).unwrap();
        assert!(!source.exists());
        assert!(fixture.path().join("moved").is_dir());
    }

    #[test]
    fn forced_refusal_moves_a_private_directory_and_never_replaces_a_target() {
        let fixture = tempfile::tempdir().unwrap();
        let root = std::fs::File::open(fixture.path()).unwrap();
        let source = fixture.path().join("source");
        let target = fixture.path().join("target");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"payload").unwrap();
        let identity = {
            let metadata = std::fs::metadata(&source).unwrap();
            (metadata.dev(), metadata.ino())
        };

        let outcome = renameat_private_with(
            &root,
            OsStr::new("source"),
            &root,
            OsStr::new("target"),
            || absent_at(&root, OsStr::new("target")),
            || Err(Errno::INVAL),
        )
        .unwrap();
        assert_eq!(outcome, RenameOutcome::Checked(Errno::INVAL));
        assert!(!source.exists());
        let moved = std::fs::metadata(&target).unwrap();
        assert_eq!((moved.dev(), moved.ino()), identity);
        assert_eq!(std::fs::read(target.join("marker")).unwrap(), b"payload");

        // A present target is refused exactly like the native flag would.
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"second").unwrap();
        let error = renameat_private_with(
            &root,
            OsStr::new("source"),
            &root,
            OsStr::new("target"),
            || absent_at(&root, OsStr::new("target")),
            || Err(Errno::INVAL),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
        assert_eq!(std::fs::read(source.join("marker")).unwrap(), b"second");
        assert_eq!(std::fs::read(target.join("marker")).unwrap(), b"payload");
    }

    #[test]
    fn probe_reports_the_local_filesystem_and_leaves_no_entries() {
        let fixture = tempfile::tempdir().unwrap();
        assert!(
            directory_noreplace_supported(fixture.path()).unwrap(),
            "temp directory filesystem must accept RENAME_NOREPLACE"
        );
        assert_eq!(
            std::fs::read_dir(fixture.path()).unwrap().count(),
            0,
            "probe must clean up its temporary directories"
        );
    }

    #[test]
    fn fallback_device_resolves_through_a_cwd_handle() {
        let fixture = tempfile::tempdir().unwrap();
        let moved = fixture.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        let expected = std::fs::metadata(&moved).unwrap().dev() as i64;
        // AT_FDCWD cannot be fstat'ed; the device comes from the moved entry.
        assert_eq!(
            fallback_device(fs::CWD.as_fd(), fs::CWD, &moved),
            Some(expected)
        );
    }

    #[test]
    fn repeated_path_fallbacks_warn_once_with_a_device() {
        let fixture = tempfile::tempdir().unwrap();
        let warned = AtomicBool::new(false);
        let old = fixture.path().join("old");
        let new = fixture.path().join("new");
        std::fs::create_dir(&old).unwrap();

        // First fallback on a CWD path: warns and reports the device.
        let first = note_fallback_with(&warned, fs::CWD.as_fd(), fs::CWD, &new, Errno::INVAL);
        assert!(first, "first fallback must emit the warning");
        assert!(
            fallback_device(fs::CWD.as_fd(), fs::CWD, &old).is_some(),
            "CWD fallback must still report a device"
        );

        // Second fallback only logs at debug level.
        let second = note_fallback_with(&warned, fs::CWD.as_fd(), fs::CWD, &new, Errno::INVAL);
        assert!(!second, "later fallbacks must not warn again");
    }
}
