//! Conditional directory rename for the deployment pipeline.
//!
//! Mirrors `file-server`'s `path_safety::conditional_rename`: prefer
//! `renameat2(RENAME_NOREPLACE)`; when the kernel or filesystem refuses the
//! syscall or the flag (NFS, FUSE-backed shares, seccomp), re-check the target
//! and perform a plain `renameat`. Hard links cannot claim a directory name, so
//! the file-oriented fallback used by `tempfile::persist_noclobber` does not
//! apply here. The caller holds the preparation lease and has already confirmed
//! the destination is absent, which bounds the check-then-rename window.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{self, AtFlags, RenameFlags};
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
fn conditional_rename_with(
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

/// Move `from` onto `to` without replacing an existing `to`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn directory_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    directory_noreplace_with(from, to, || {
        fs::renameat_with(fs::CWD, from, fs::CWD, to, RenameFlags::NOREPLACE)
    })
    .map(drop)
}

/// Test-only variant behaving as if the kernel refused the native call, while
/// the probe, the plain rename and the diagnostics stay real.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn directory_noreplace_forcing(
    from: &Path,
    to: &Path,
    refused: Errno,
) -> io::Result<RenamePath> {
    directory_noreplace_with(from, to, || Err(refused))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn directory_noreplace_with(
    from: &Path,
    to: &Path,
    native: impl FnOnce() -> Result<(), Errno>,
) -> io::Result<RenamePath> {
    conditional_rename_with(
        native,
        || fs::renameat(fs::CWD, from, fs::CWD, to).map_err(Into::into),
        || match fs::statat(fs::CWD, to, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(true),
            Ok(_) => Ok(false),
            Err(error) => Err(error.into()),
        },
    )
    .inspect(|path| {
        if let RenamePath::Checked(refused) = path {
            note_checked_rename(*refused);
        }
    })
}

/// The fallback is reported once per process at warn level; later uses are
/// debug entries, so an unsupported filesystem stays visible without noise.
static CHECKED_RENAME_WARNED: AtomicBool = AtomicBool::new(false);

fn note_checked_rename(refused: Errno) {
    if CHECKED_RENAME_WARNED.swap(true, Ordering::Relaxed) {
        tracing::debug!(
            refused = %refused,
            "generation restore used a checked plain rename"
        );
        return;
    }
    tracing::warn!(
        refused = %refused,
        "volume filesystem refused renameat2(RENAME_NOREPLACE); generation \
         restores use a checked plain rename on it. Network or FUSE backed \
         storage is supported but not recommended"
    );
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn forced_refusal_restores_a_real_generation_directory_and_refuses_an_occupied_target() {
        let root = tempfile::tempdir().unwrap();
        let previous = root.path().join(".previous");
        let workspace = root.path().join("code");
        std::fs::create_dir(&previous).unwrap();
        std::fs::write(previous.join("release.lock.toml"), b"lock").unwrap();

        let path = directory_noreplace_forcing(&previous, &workspace, Errno::INVAL).unwrap();
        assert_eq!(path, RenamePath::Checked(Errno::INVAL));
        assert!(!previous.exists());
        assert_eq!(
            std::fs::read(workspace.join("release.lock.toml")).unwrap(),
            b"lock"
        );

        std::fs::create_dir(&previous).unwrap();
        let error = directory_noreplace_forcing(&previous, &workspace, Errno::INVAL).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EXIST.raw_os_error()));
        assert!(previous.is_dir(), "the source must stay in place");

        directory_noreplace(&previous, &root.path().join("code-2"))
            .expect("the production entry still moves natively");
        assert!(!previous.exists());
    }
}
