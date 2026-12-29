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

/// Workspaces whose conditional renames must behave as if the kernel refused
/// `RENAME_NOREPLACE`, modelling NFS, FUSE-backed or seccomp-restricted storage.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
static RENAME_REFUSALS: LazyLock<Mutex<HashMap<PathBuf, rustix::io::Errno>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
static REFUSED_RENAMES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) struct RenameRefusal {
    root: PathBuf,
}

/// Refuse every conditional rename under `root` while the guard is alive.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) fn refuse_rename_noreplace(root: &Path, refused: rustix::io::Errno) -> RenameRefusal {
    let root = std::fs::canonicalize(root).unwrap();
    RENAME_REFUSALS
        .lock()
        .unwrap()
        .insert(root.clone(), refused);
    RenameRefusal { root }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
impl RenameRefusal {
    /// How many renames under this workspace took the fallback so far.
    pub(super) fn observed(&self) -> usize {
        REFUSED_RENAMES.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
impl Drop for RenameRefusal {
    fn drop(&mut self) {
        RENAME_REFUSALS.lock().unwrap().remove(&self.root);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
pub(super) fn rename_flag_refusal(root: &Path) -> Option<rustix::io::Errno> {
    let root = std::fs::canonicalize(root).ok()?;
    let refused = RENAME_REFUSALS.lock().unwrap().get(&root).copied();
    if refused.is_some() {
        REFUSED_RENAMES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    refused
}
