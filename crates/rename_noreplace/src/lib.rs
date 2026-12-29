//! Renames that never replace an existing target.
//!
//! `renameat2(RENAME_NOREPLACE)` is the atomic implementation, but several
//! filesystems (NFS, FUSE-backed shares, exFAT/NTFS) and seccomp profiles refuse
//! the syscall or the flag with `EINVAL`, `ENOSYS`, `EOPNOTSUPP` or `EPERM`. The
//! usual fallback for files is a hard link (see `tempfile::persist_noclobber`
//! and Rust's own `std` internals); hard links cannot claim a directory name, so
//! the fallback here re-checks the target immediately before a plain `renameat`
//! and refuses with `EEXIST` when it is present.
//!
//! Callers hold their own locks and move into operation-owned directories,
//! which bounds that check-then-rename window; their identity checks after the
//! move remain authoritative. Every fallback is reported once per process at
//! warn level, then at debug level, so an unsupported filesystem stays visible.
//!
//! The implementation is available where rustix exposes `renameat_with`
//! (Linux, macOS and iOS). On other Unix platforms [`rename`] and [`renameat`]
//! return `ErrorKind::Unsupported`; the crate is empty on non-Unix targets.

#![cfg(unix)]

use std::io;
use std::os::fd::AsFd;
use std::path::Path;

use rustix::io::Errno;
use rustix::path::Arg;

/// How a conditional rename was performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameOutcome {
    /// `renameat2(RENAME_NOREPLACE)` succeeded natively.
    Native,
    /// The kernel or filesystem refused the syscall or flag; a checked plain
    /// rename completed the move. The refusal is kept for diagnostics.
    Checked(Errno),
}

/// Whether `path` does not exist under `dir`, resolved without following a
/// final symbolic link. This is the usual probe for [`renameat`].
pub fn absent_at<Fd: AsFd, P: Arg>(dir: Fd, path: P) -> io::Result<bool> {
    match rustix::fs::statat(dir, path, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Rename `old` to `new`, resolved like [`std::fs::rename`] would, without
/// replacing an existing `new`.
///
/// Refuses with `EEXIST` when `new` is present, whether the kernel answers the
/// native flag or the fallback runs.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn rename(old: &Path, new: &Path) -> io::Result<()> {
    renameat(rustix::fs::CWD, old, rustix::fs::CWD, new, || {
        absent_at(rustix::fs::CWD, new)
    })
}

/// Rename `old` (relative to `old_dir`) to `new` (relative to `new_dir`)
/// without replacing an existing `new`.
///
/// `target_absent` is consulted only on the fallback path, immediately before
/// the plain rename; it must return `false` when `new` exists. [`absent_at`]
/// is the usual choice.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn renameat<Fd1: AsFd + Copy, Fd2: AsFd + Copy, P: Arg + Copy, Q: Arg + Copy>(
    old_dir: Fd1,
    old: P,
    new_dir: Fd2,
    new: Q,
    target_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<()> {
    renameat_with(old_dir, old, new_dir, new, target_absent, move || {
        rustix::fs::renameat_with(
            old_dir,
            old,
            new_dir,
            new,
            rustix::fs::RenameFlags::NOREPLACE,
        )
    })
    .map(drop)
}

/// [`renameat`] with a caller-supplied atomic attempt.
///
/// The fallback, its probe and the diagnostics stay real, which lets tests
/// simulate a filesystem that refuses the flag without needing one.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub fn renameat_with<Fd1: AsFd, Fd2: AsFd, P: Arg + Copy, Q: Arg + Copy>(
    old_dir: Fd1,
    old: P,
    new_dir: Fd2,
    new: Q,
    target_absent: impl FnOnce() -> io::Result<bool>,
    native: impl FnOnce() -> Result<(), Errno>,
) -> io::Result<RenameOutcome> {
    conditional_rename_with(
        native,
        || rustix::fs::renameat(&old_dir, old, &new_dir, new).map_err(Into::into),
        target_absent,
    )
    .inspect(|outcome| {
        if let RenameOutcome::Checked(refused) = outcome {
            note_checked_rename(old_dir.as_fd(), *refused);
        }
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub fn rename(_old: &Path, _new: &Path) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub fn renameat<Fd1: AsFd + Copy, Fd2: AsFd + Copy, P: Arg + Copy, Q: Arg + Copy>(
    _old_dir: Fd1,
    _old: P,
    _new_dir: Fd2,
    _new: Q,
    _target_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<()> {
    Err(unsupported())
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
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn refuses_flag(error: Errno) -> bool {
    matches!(
        error,
        Errno::INVAL // The filesystem rejects RENAME_NOREPLACE.
        | Errno::NOSYS // No renameat2 on this kernel, or seccomp denies it.
        | Errno::OPNOTSUPP // Some network and FUSE filesystems.
        | Errno::PERM // seccomp; a real permission error fails the plain rename too.
    )
}

/// Orchestrate one conditional rename. `native`, `plain` and `target_absent`
/// are injected so every branch is testable without a kernel that refuses flags.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn conditional_rename_with(
    native: impl FnOnce() -> Result<(), Errno>,
    plain: impl FnOnce() -> io::Result<()>,
    target_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<RenameOutcome> {
    let refused = match native() {
        Ok(()) => return Ok(RenameOutcome::Native),
        Err(error) if refuses_flag(error) => error,
        Err(error) => return Err(error.into()),
    };
    if !target_absent()? {
        return Err(Errno::EXIST.into());
    }
    plain().map(|_| RenameOutcome::Checked(refused))
}

/// The fallback is reported once per process at warn level; later uses are
/// debug entries, so an unsupported filesystem stays visible without noise.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
static CHECKED_RENAME_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn note_checked_rename(directory: std::os::fd::BorrowedFd<'_>, refused: Errno) {
    use std::sync::atomic::Ordering;

    const REPORT: &str = "filesystem refused renameat2(RENAME_NOREPLACE); conditional \
                          renames use a checked plain rename on it. Network or FUSE \
                          backed storage is supported but not recommended";
    match rustix::fs::fstat(directory) {
        Ok(stat) if CHECKED_RENAME_WARNED.swap(true, Ordering::Relaxed) => {
            tracing::debug!(
                refused = %refused,
                device = stat.st_dev,
                "conditional rename used a checked plain rename"
            );
        }
        Ok(stat) => {
            tracing::warn!(refused = %refused, device = stat.st_dev, REPORT);
        }
        Err(error) => {
            tracing::warn!(refused = %refused, %error, REPORT);
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "ios")))]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::OsStr;

    fn must_not_run() -> io::Result<()> {
        panic!("this step must not run");
    }

    fn must_not_probe() -> io::Result<bool> {
        panic!("this step must not run");
    }

    #[test]
    fn native_success_skips_probe_and_plain_rename() {
        let outcome = conditional_rename_with(|| Ok(()), must_not_run, must_not_probe).unwrap();
        assert_eq!(outcome, RenameOutcome::Native);
    }

    #[test]
    fn refused_flags_use_a_checked_plain_rename() {
        for refused in [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP, Errno::PERM] {
            let order = RefCell::new(Vec::new());
            let outcome = conditional_rename_with(
                || {
                    order.borrow_mut().push("native");
                    Err(refused)
                },
                || {
                    order.borrow_mut().push("plain");
                    Ok(())
                },
                || {
                    order.borrow_mut().push("probe");
                    Ok(true)
                },
            )
            .unwrap();
            assert_eq!(outcome, RenameOutcome::Checked(refused));
            assert_eq!(*order.borrow(), ["native", "probe", "plain"]);
        }
    }

    #[test]
    fn refused_flag_with_present_target_never_moves() {
        let error =
            conditional_rename_with(|| Err(Errno::INVAL), must_not_run, || Ok(false)).unwrap_err();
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
            let error =
                conditional_rename_with(|| Err(refused), must_not_run, must_not_probe).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(refused.raw_os_error()));
        }
    }

    #[test]
    fn probe_and_plain_failures_surface_after_refusal() {
        let probe = conditional_rename_with(
            || Err(Errno::INVAL),
            must_not_run,
            || Err(io::Error::from(Errno::IO)),
        )
        .unwrap_err();
        assert_eq!(probe.raw_os_error(), Some(Errno::IO.raw_os_error()));
        let plain = conditional_rename_with(
            || Err(Errno::INVAL),
            || Err(io::Error::from(Errno::XDEV)),
            || Ok(true),
        )
        .unwrap_err();
        assert_eq!(plain.raw_os_error(), Some(Errno::XDEV.raw_os_error()));
    }

    #[test]
    fn forced_refusal_moves_a_real_directory_and_never_replaces_a_target() {
        use std::os::unix::fs::MetadataExt;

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

        let outcome = renameat_with(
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
        let error = renameat_with(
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
    fn path_entry_refuses_an_occupied_destination_and_moves_natively() {
        let fixture = tempfile::tempdir().unwrap();
        let previous = fixture.path().join(".previous");
        let workspace = fixture.path().join("code");
        std::fs::create_dir(&previous).unwrap();
        std::fs::write(previous.join("release.lock.toml"), b"lock").unwrap();

        rename(&previous, &workspace).expect("native renameat2 moves the directory");
        assert!(!previous.exists());
        assert_eq!(
            std::fs::read(workspace.join("release.lock.toml")).unwrap(),
            b"lock"
        );

        std::fs::create_dir(&previous).unwrap();
        let error = rename(&previous, &workspace).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
        assert!(previous.is_dir(), "the source must stay in place");
    }
}
