//! Conditional renames that never replace an existing target.
//!
//! `renameat2(RENAME_NOREPLACE)` is the atomic implementation, but several
//! filesystems (NFS, FUSE-backed shares, exFAT/NTFS) and seccomp profiles refuse
//! the syscall or the flag. The usual fallback for files is a hard link (see
//! `tempfile::persist_noclobber` and Rust's own `std` internals); hard links
//! cannot claim a directory name, so the fallback here re-checks the target
//! immediately before a plain `renameat`. Callers hold their workspace locks
//! and move into operation-owned directories, which bounds that window.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{self, RenameFlags};
use rustix::io::Errno;

/// How a conditional rename was performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenamePath {
    /// `renameat2(RENAME_NOREPLACE)` succeeded natively.
    Native,
    /// The kernel or filesystem refused the syscall or flag; a checked plain
    /// rename completed the move. The refusal is kept for diagnostics.
    Checked(Errno),
}

/// Errnos stating that this kernel or filesystem cannot honour the flag. Any
/// other errno describes the operands themselves and is returned unchanged.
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
pub(crate) fn conditional_rename_with(
    native: impl FnOnce() -> Result<(), Errno>,
    plain: impl FnOnce() -> io::Result<()>,
    target_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<RenamePath> {
    let refused = match native() {
        Ok(()) => return Ok(RenamePath::Native),
        Err(error) if refuses_flag(error) => error,
        Err(error) => return Err(error.into()),
    };
    if !target_absent()? {
        return Err(Errno::EXIST.into());
    }
    plain().map(|_| RenamePath::Checked(refused))
}

/// Rename `old` (relative to `old_dir`) to `new` (relative to `new_dir`)
/// without replacing an existing `new`.
///
/// `target_absent` is consulted only on the fallback path, immediately before
/// the plain rename; it must return `false` when `new` exists.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(crate) fn renameat_noreplace(
    old_dir: &File,
    old: &OsStr,
    new_dir: &File,
    new: &OsStr,
    target_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<()> {
    renameat_noreplace_with(old_dir, old, new_dir, new, target_absent, || {
        fs::renameat_with(old_dir, old, new_dir, new, RenameFlags::NOREPLACE)
    })
    .map(drop)
}

/// Test-only variant behaving as if the kernel refused the native call, while
/// the probe, the plain rename and the diagnostics stay real.
#[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "ios")))]
pub(crate) fn renameat_noreplace_forcing(
    old_dir: &File,
    old: &OsStr,
    new_dir: &File,
    new: &OsStr,
    target_absent: impl FnOnce() -> io::Result<bool>,
    refused: Errno,
) -> io::Result<RenamePath> {
    renameat_noreplace_with(old_dir, old, new_dir, new, target_absent, || Err(refused))
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
fn renameat_noreplace_with(
    old_dir: &File,
    old: &OsStr,
    new_dir: &File,
    new: &OsStr,
    target_absent: impl FnOnce() -> io::Result<bool>,
    native: impl FnOnce() -> Result<(), Errno>,
) -> io::Result<RenamePath> {
    conditional_rename_with(
        native,
        || fs::renameat(old_dir, old, new_dir, new).map_err(Into::into),
        target_absent,
    )
    .inspect(|path| {
        if let RenamePath::Checked(refused) = path {
            note_checked_rename(old_dir, *refused);
        }
    })
}

/// The fallback is reported once per process at warn level; later uses are
/// debug entries, so an unsupported filesystem stays visible without noise.
static CHECKED_RENAME_WARNED: AtomicBool = AtomicBool::new(false);

fn note_checked_rename(directory: &File, refused: Errno) {
    use std::os::unix::fs::MetadataExt;
    match directory.metadata() {
        Ok(metadata) if CHECKED_RENAME_WARNED.swap(true, Ordering::Relaxed) => {
            tracing::debug!(
                refused = %refused,
                device = metadata.dev(),
                "conditional rename used a checked plain rename"
            );
        }
        Ok(metadata) => {
            tracing::warn!(
                refused = %refused,
                device = metadata.dev(),
                "workspace filesystem refused renameat2(RENAME_NOREPLACE); \
                 conditional renames use a checked plain rename on it. \
                 Network or FUSE backed storage is supported but not recommended"
            );
        }
        Err(error) => {
            tracing::warn!(
                refused = %refused,
                %error,
                "workspace filesystem refused renameat2(RENAME_NOREPLACE); \
                 conditional renames use a checked plain rename on it. \
                 Network or FUSE backed storage is supported but not recommended"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn must_not_run() -> io::Result<()> {
        panic!("this step must not run");
    }

    fn must_not_probe() -> io::Result<bool> {
        panic!("this step must not run");
    }

    #[test]
    fn native_success_skips_probe_and_plain_rename() {
        let path = conditional_rename_with(|| Ok(()), must_not_run, must_not_probe).unwrap();
        assert_eq!(path, RenamePath::Native);
    }

    #[test]
    fn refused_flags_use_a_checked_plain_rename() {
        for refused in [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP, Errno::PERM] {
            let order = RefCell::new(Vec::new());
            let path = conditional_rename_with(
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
            assert_eq!(path, RenamePath::Checked(refused));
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

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    #[test]
    fn forced_refusal_moves_a_real_directory_and_never_replaces_a_target() {
        use std::os::unix::fs::MetadataExt;

        let fixture = tempfile::tempdir().unwrap();
        let root = File::open(fixture.path()).unwrap();
        let source = fixture.path().join("source");
        let target = fixture.path().join("target");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"payload").unwrap();
        let identity = {
            let metadata = std::fs::metadata(&source).unwrap();
            (metadata.dev(), metadata.ino())
        };

        let absent = || Ok(!target.exists());
        let path = renameat_noreplace_forcing(
            &root,
            OsStr::new("source"),
            &root,
            OsStr::new("target"),
            absent,
            Errno::INVAL,
        )
        .unwrap();
        assert_eq!(path, RenamePath::Checked(Errno::INVAL));
        assert!(!source.exists());
        let moved = std::fs::metadata(&target).unwrap();
        assert_eq!((moved.dev(), moved.ino()), identity);
        assert_eq!(std::fs::read(target.join("marker")).unwrap(), b"payload");

        // A present target is refused exactly like the native flag would.
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"second").unwrap();
        let error = renameat_noreplace_forcing(
            &root,
            OsStr::new("source"),
            &root,
            OsStr::new("target"),
            absent,
            Errno::INVAL,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
        assert_eq!(std::fs::read(source.join("marker")).unwrap(), b"second");
        assert_eq!(std::fs::read(target.join("marker")).unwrap(), b"payload");

        // The production entry still moves on a filesystem that answers natively.
        renameat_noreplace(
            &root,
            OsStr::new("source"),
            &root,
            OsStr::new("moved"),
            || Ok(true),
        )
        .unwrap();
        assert!(!source.exists());
        assert_eq!(
            std::fs::read(fixture.path().join("moved/marker")).unwrap(),
            b"second"
        );
    }
}
