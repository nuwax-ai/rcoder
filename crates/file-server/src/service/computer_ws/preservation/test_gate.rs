use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, LazyLock, Mutex, Weak},
    time::Duration,
};

use crate::error::{AppError, AppResult};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Point {
    Preserve,
    RenameCapture,
    ReceiptCheck,
    AfterClear,
    AfterSync,
}

type GateRegistry = HashMap<(PathBuf, Point), Weak<Gate>>;

static GATES: LazyLock<Mutex<GateRegistry>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct Gate {
    entered: tokio::sync::Notify,
    released: Mutex<bool>,
    wake: Condvar,
}

pub(super) struct Probe(Arc<Gate>);

impl Probe {
    pub(super) async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(20), self.0.entered.notified())
            .await
            .expect("workspace worker entered preservation gate");
    }

    pub(super) fn release(&self) {
        *self.0.released.lock().unwrap() = true;
        self.0.wake.notify_all();
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.release();
    }
}

pub(super) fn register(root: &Path) -> Probe {
    register_at(root, Point::Preserve)
}

pub(super) fn register_rename_capture(root: &Path) -> Probe {
    register_at(root, Point::RenameCapture)
}

pub(super) fn register_receipt_check(root: &Path) -> Probe {
    register_at(root, Point::ReceiptCheck)
}

/// Gate right after `sync_agents`, before the in-place rebuild re-verifies the
/// visible skills path and reports success.
#[cfg(target_os = "linux")]
pub(super) fn register_after_sync(root: &Path) -> Probe {
    register_at(root, Point::AfterSync)
}

/// Gate right after the in-place clear, before install and sync run against the
/// pinned skills directory.
#[cfg(target_os = "linux")]
pub(super) fn register_after_clear(root: &Path) -> Probe {
    register_at(root, Point::AfterClear)
}

fn register_at(root: &Path, point: Point) -> Probe {
    let root = std::fs::canonicalize(root).unwrap();
    let gate = Arc::new(Gate {
        entered: tokio::sync::Notify::new(),
        released: Mutex::new(false),
        wake: Condvar::new(),
    });
    GATES
        .lock()
        .unwrap()
        .insert((root, point), Arc::downgrade(&gate));
    Probe(gate)
}

pub(in crate::service::computer_ws) fn after_preserve(root: &Path) -> AppResult<()> {
    wait_at(root, Point::Preserve)
}

pub(super) fn after_rename_capture(root: &Path) -> AppResult<()> {
    wait_at(root, Point::RenameCapture)
}

pub(super) fn after_receipt_check(root: &Path) -> AppResult<()> {
    wait_at(root, Point::ReceiptCheck)
}

pub(in crate::service::computer_ws) fn after_sync(root: &Path) -> AppResult<()> {
    wait_at(root, Point::AfterSync)
}

pub(in crate::service::computer_ws) fn after_clear(root: &Path) -> AppResult<()> {
    wait_at(root, Point::AfterClear)
}

fn wait_at(root: &Path, point: Point) -> AppResult<()> {
    let root = std::fs::canonicalize(root)?;
    let gate = GATES
        .lock()
        .unwrap()
        .remove(&(root, point))
        .and_then(|gate| gate.upgrade());
    if let Some(gate) = gate {
        gate.entered.notify_one();
        let released = gate.released.lock().unwrap();
        let (released, timeout) = gate
            .wake
            .wait_timeout_while(released, Duration::from_secs(20), |released| !*released)
            .unwrap();
        if timeout.timed_out() && !*released {
            return Err(AppError::system(
                "test preservation gate timed out; receipt retained",
            ));
        }
    }
    Ok(())
}

/// Workspaces whose directory rename probe must report that the filesystem
/// refuses `RENAME_NOREPLACE` (models NFS, FUSE-backed or seccomp-restricted
/// storage).
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
static NOREPLACE_UNSUPPORTED: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) struct NoreplaceUnsupported {
    root: PathBuf,
}

/// Report `renameat2(RENAME_NOREPLACE)` as unsupported under `root` while the
/// guard is alive, so `create_workspace` takes the in-place preservation path.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) fn unsupported_noreplace(root: &Path) -> NoreplaceUnsupported {
    let root = std::fs::canonicalize(root).unwrap();
    NOREPLACE_UNSUPPORTED.lock().unwrap().insert(root.clone());
    NoreplaceUnsupported { root }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
impl Drop for NoreplaceUnsupported {
    fn drop(&mut self) {
        NOREPLACE_UNSUPPORTED.lock().unwrap().remove(&self.root);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) fn noreplace_unsupported(root: &Path) -> bool {
    std::fs::canonicalize(root)
        .ok()
        .is_some_and(|root| NOREPLACE_UNSUPPORTED.lock().unwrap().contains(&root))
}

/// Workspaces where the strict atomic rename must behave as if the filesystem
/// refused `RENAME_NOREPLACE` (simulates resuming an old receipt on storage
/// that still rejects the flag).
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
static STRICT_RENAME_REFUSED: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) struct StrictRenameRefused {
    root: PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) fn refuse_strict_rename(root: &Path) -> StrictRenameRefused {
    let root = std::fs::canonicalize(root).unwrap();
    STRICT_RENAME_REFUSED.lock().unwrap().insert(root.clone());
    StrictRenameRefused { root }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
impl Drop for StrictRenameRefused {
    fn drop(&mut self) {
        STRICT_RENAME_REFUSED.lock().unwrap().remove(&self.root);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) fn strict_rename_refused(root: &Path) -> bool {
    std::fs::canonicalize(root)
        .ok()
        .is_some_and(|root| STRICT_RENAME_REFUSED.lock().unwrap().contains(&root))
}
