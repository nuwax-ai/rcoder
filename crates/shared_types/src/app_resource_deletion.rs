//! Physical resource identities captured before an application deletion begins.
//! These receipts must never be reconstructed from names after a mutation.
use serde::{Deserialize, Serialize};

/// An application-wide runtime lease. Dropping it is cancellation-safe; successful
/// callers explicitly await release before reporting completion.
#[async_trait::async_trait]
pub trait AppOperationLease: Send + Sync {
    fn receipt(&self) -> Option<crate::UserAppOperationLeaseReceipt> {
        None
    }
    /// Verify this live retained guard, not a second temporary flock probe.
    /// Unsupported guards grant no recovery mutation authority.
    async fn validate_retained(&self) -> Result<bool, String> {
        Ok(false)
    }
    async fn release(self: Box<Self>) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppResourceKind {
    Container,
    Deployment,
    StatefulSet,
    Service,
    ConfigMap,
    Secret,
    HttpRoute,
    PersistentVolumeClaim,
    /// Host filesystem location (Docker bind-mount source). The identity is
    /// the resolved source path, not a cluster-scoped object.
    HostPath,
    /// Content-addressed local artifact file (for example a Docker restart
    /// archive). `uid` carries the payload digest.
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppResourceIdentity {
    pub kind: AppResourceKind,
    pub name: String,
    pub uid: String,
    pub resource_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppDeletionSnapshot {
    pub app_id: String,
    pub operation_id: String,
    pub resources: Vec<AppResourceIdentity>,
    /// Docker filesystem targets captured before any destructive effect. None
    /// denotes older receipts; it does not authorize rediscovery by app name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directories: Option<Vec<crate::storage_contents::CapturedStorageDirectory>>,
}

/// Captured resource target bound to one admitted control operation. Persist this
/// receipt before runtime mutation; never rediscover the target by name on retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAppMutationTarget {
    pub context: crate::UserAppExecutionContext,
    pub resource: AppResourceIdentity,
}

/// Checkpoint containing the exact target of the last dispatched wake write.
pub const TRAFFIC_WAKE_WRITE_STEP: &str = "traffic_wake_write";

/// Operation-bound restart archive for application (prod) compute. Restoring
/// always begins at zero replicas; the volume witnesses pin the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRestartTemplate {
    pub source: UserAppMutationTarget,
    pub archive: AppResourceIdentity,
    pub volumes: Vec<AppResourceIdentity>,
}

/// Restart startup witness. Flattening retains the original mutation target
/// shape while adding volume identities and an explicit single-write capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAppComputeStartTarget {
    #[serde(flatten)]
    pub target: UserAppMutationTarget,
    #[serde(default)]
    pub compute_start_single_write: bool,
    #[serde(default)]
    pub volumes: Vec<AppResourceIdentity>,
    /// Platform-default image the restart operation froze at admission. The
    /// compute-start patch rolls the workload onto it; `None` keeps the image
    /// (plain restart / wake — wake never waits on image pulls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_image: Option<String>,
    /// Compute-start container resources (K8s `resources` object) applied in the
    /// same single write as the start patch. Used to give cold-started legacy
    /// deployments the Userapp default limits without a separate update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<serde_json::Value>,
}

impl UserAppComputeStartTarget {
    pub fn verify_same_volumes(&self, other: &Self) -> Result<(), String> {
        if self.compute_start_single_write != other.compute_start_single_write
            || self.volumes.len() != other.volumes.len()
            || self
                .volumes
                .iter()
                .zip(&other.volumes)
                .any(|(a, b)| a.kind != b.kind || a.name != b.name || a.uid != b.uid)
        {
            return Err(
                "Restart volume identity changed or the original witness is missing".into(),
            );
        }
        Ok(())
    }
}

/// Confirmed deletion boundaries. A remote acknowledgement without confirmed
/// disappearance must never advance these stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserAppDeletionStage {
    Captured,
    ComputeRemoved,
    ProductionStorageRemoved,
    DevelopmentRemoved,
}

/// Complete deletion evidence, bound to one durable operation. This is not an
/// execution lease: an uncertain writer still requires reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserAppDeletionCheckpoint {
    pub stage: UserAppDeletionStage,
    pub schema_version: u32,
    pub context: crate::UserAppExecutionContext,
    pub kind: crate::UserAppOperationKind,
    pub production: AppDeletionSnapshot,
    pub development: Option<crate::UserappDevDeletionReceipt>,
    /// Present only on an automatic retry of a lifecycle deletion: the physical
    /// identities its first execution was authorized to delete. This capture
    /// must stay inside that boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<crate::userapp::deletion_resume::UserAppDeletionResume>,
}

impl UserAppDeletionCheckpoint {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err("Unsupported application deletion checkpoint version".into());
        }
        self.context.validate_identity(&self.context.app_id)?;
        let needs_development = match self.kind {
            crate::UserAppOperationKind::DeleteCompute => false,
            crate::UserAppOperationKind::PurgeResources
            | crate::UserAppOperationKind::DeleteApplication => true,
            _ => return Err("Operation kind does not support this deletion checkpoint".into()),
        };
        if self.production.app_id != self.context.app_id
            || self.development.is_some() != needs_development
        {
            return Err("Deletion checkpoint application or resource scope mismatch".into());
        }
        if !needs_development
            && matches!(
                self.stage,
                UserAppDeletionStage::ProductionStorageRemoved
                    | UserAppDeletionStage::DevelopmentRemoved
            )
        {
            return Err("Compute-only deletion cannot complete storage cleanup".into());
        }
        validate_deletion_resources(&self.production.operation_id, &self.production.resources)?;
        if let Some(development) = &self.development {
            if development.runtime.app_id != self.context.app_id {
                return Err(
                    "Development deletion checkpoint belongs to another application".into(),
                );
            }
            validate_deletion_resources(
                &development.runtime.operation_id,
                &development.runtime.resources,
            )?;
            if development
                .registry
                .as_ref()
                .is_some_and(|identity| identity.container_id.is_empty())
            {
                return Err("Development registry identity is incomplete".into());
            }
        }
        if let Some(resume) = &self.resume {
            if self.kind != crate::UserAppOperationKind::DeleteApplication {
                return Err("Only a lifecycle deletion retries inside a recorded scope".into());
            }
            resume.validate()?;
            let development = self.development.as_ref().ok_or_else(|| {
                "A retried lifecycle deletion requires its development capture".to_string()
            })?;
            resume.validate_recapture(&self.production, development)?;
        }
        Ok(())
    }

    /// Verify stored evidence against the authoritative operation, not caller IDs.
    pub fn validate_operation(
        &self,
        operation: &crate::UserAppOperationRecord,
    ) -> Result<(), String> {
        self.validate()?;
        if self.context.app_id != operation.app_id
            || self.context.lifecycle_id != operation.lifecycle_id
            || self.context.operation_id != operation.operation_id
            || operation.executor_id.as_deref() != Some(self.context.executor_id.as_str())
            || self.context.request_fingerprint != operation.request_fingerprint
            || self.kind != operation.kind
        {
            return Err("Deletion checkpoint does not belong to the stored operation".into());
        }
        Ok(())
    }
}

pub(crate) fn validate_deletion_resources(
    operation_id: &str,
    resources: &[AppResourceIdentity],
) -> Result<(), String> {
    crate::validate_identifier(operation_id, "resource_operation_id")?;
    for resource in resources {
        if resource.name.is_empty() || resource.uid.is_empty() {
            return Err("Deletion resource identity is incomplete".into());
        }
        if resource.kind != AppResourceKind::Container
            && resource
                .resource_version
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err("Kubernetes deletion resource version is missing".into());
        }
    }
    Ok(())
}

/// Original storage-destruction scope. Production storage destruction retains
/// its existing contract of also removing development resources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserAppStorageDestruction {
    pub context: crate::UserAppExecutionContext,
    pub production: Option<AppDeletionSnapshot>,
    pub development: crate::UserappDevDeletionReceipt,
}

/// Evidence for clearing contents. This records selected targets, not authority
/// to replay an uncertain operation or to substitute replacement resources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserAppStorageClear {
    pub context: crate::UserAppExecutionContext,
    pub target: UserAppStorageClearTarget,
}

impl UserAppStorageClear {
    /// Written only after the captured contents/volume clear has completed.
    pub const COMPLETE_STEP: &'static str = "storage_contents_cleared";

    pub fn validate(&self) -> Result<(), String> {
        self.context.validate_identity(&self.context.app_id)?;
        match &self.target {
            UserAppStorageClearTarget::Production {
                snapshot,
                directories,
            } => {
                if snapshot.app_id != self.context.app_id
                    || directories
                        .iter()
                        .any(|directory| !directory.path.is_absolute())
                {
                    return Err("Storage clear production target mismatch".into());
                }
                validate_deletion_resources(&snapshot.operation_id, &snapshot.resources)
            }
            UserAppStorageClearTarget::Development {
                base_url,
                instance_id,
                endpoint,
                receipt,
            } => {
                if base_url.is_empty()
                    || instance_id.is_empty()
                    || endpoint.container_id.is_empty()
                    || endpoint.address.is_unspecified()
                    || *base_url != endpoint.base_url()
                    || receipt.runtime.app_id != self.context.app_id
                {
                    return Err("Storage clear development target mismatch".into());
                }
                validate_deletion_resources(
                    &receipt.runtime.operation_id,
                    &receipt.runtime.resources,
                )?;
                if receipt.runtime.docker_bind_cleanup {
                    let [container] = receipt.runtime.resources.as_slice() else {
                        return Err("Storage clear Docker target must name one container".into());
                    };
                    if container.kind != AppResourceKind::Container
                        || container.uid != endpoint.container_id
                    {
                        return Err("Storage clear endpoint differs from captured container".into());
                    }
                } else if !receipt
                    .runtime
                    .resources
                    .iter()
                    .any(|resource| resource.kind == AppResourceKind::StatefulSet)
                {
                    return Err("Storage clear Kubernetes workload receipt is missing".into());
                }
                if receipt
                    .registry
                    .as_ref()
                    .is_some_and(|identity| identity.container_id.is_empty())
                {
                    return Err("Storage clear registry identity is incomplete".into());
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserAppStorageClearTarget {
    Development {
        base_url: String,
        instance_id: String,
        endpoint: crate::UserAppBuilderWorkspaceEndpoint,
        receipt: Box<crate::UserappDevDeletionReceipt>,
    },
    Production {
        snapshot: AppDeletionSnapshot,
        directories: Vec<crate::storage_contents::CapturedStorageDirectory>,
    },
}

impl UserAppStorageDestruction {
    /// Written only after captured production (if present) and dev removal.
    pub const COMPLETE_STEP: &'static str = "development_storage_removed";

    pub fn validate(&self) -> Result<(), String> {
        self.context.validate_identity(&self.context.app_id)?;
        if let Some(production) = &self.production {
            if production.app_id != self.context.app_id {
                return Err("Storage destruction production ownership mismatch".into());
            }
            validate_deletion_resources(&production.operation_id, &production.resources)?;
        }
        if self.development.runtime.app_id != self.context.app_id {
            return Err("Storage destruction development ownership mismatch".into());
        }
        validate_deletion_resources(
            &self.development.runtime.operation_id,
            &self.development.runtime.resources,
        )?;
        if self
            .development
            .registry
            .as_ref()
            .is_some_and(|identity| identity.container_id.is_empty())
        {
            return Err("Storage destruction registry identity is incomplete".into());
        }
        Ok(())
    }
}

/// PVC expansion receipt captured before runtime effects and durable checkpointed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAppStorageResizeTarget {
    pub context: crate::UserAppExecutionContext,
    pub resource: AppResourceIdentity,
    pub current_size: String,
}

/// Durable mutation ownership inside an exclusively locked application lock file.
///
/// Reclamation follows flock liveness proof, never time or process-liveness
/// heuristics: a nonempty marker observed while the caller holds the file's
/// exclusive flock is necessarily a dead (or finished-but-uncleanly released)
/// holder's remnant, because the kernel releases flock when the holder dies.
/// Logical fencing — operation records, recovery states, business execution
/// guards — lives in durable storage and stays independent of this physical
/// remnant.
pub struct AppFileMutationMarker {
    operation_id: String,
}

impl Default for AppFileMutationMarker {
    fn default() -> Self {
        Self::new()
    }
}
impl AppFileMutationMarker {
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }
    /// Bind a marker to an admitted operation. This does not authorize reclaiming
    /// a nonempty file; callers still acquire the file lock and check cleanliness.
    pub fn for_operation(operation_id: &str) -> std::io::Result<Self> {
        crate::validate_identifier(operation_id, "operation_id").map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid application operation ID",
            )
        })?;
        Ok(Self {
            operation_id: operation_id.into(),
        })
    }
    pub fn new() -> Self {
        Self {
            operation_id: uuid::Uuid::new_v4().to_string(),
        }
    }
    /// Reclaim an orphaned mutation marker on an exclusively locked file.
    ///
    /// Precondition: the caller holds the file's exclusive flock. Under that
    /// proof a nonempty marker can only be a former holder's remnant — no live
    /// mutation window can be open, or the flock would not have been
    /// acquirable. The marker is truncated to zero and the orphaned owner
    /// (decoded lossily, for audit logging only) is returned; an already-clean
    /// file returns `None` (idempotent). I/O failures propagate so callers
    /// keep fencing (fail-safe).
    /// `archive_to`：截断锁文件前把孤儿内容归档到旁文件（append 时间戳），
    /// 保留原操作的恢复凭据——抢到 flock 只证明写入进程已停，Docker daemon/
    /// app-cli 已派发的动作可能仍在执行，其 operation_id 是事后对账的唯一
    /// 线索（第九轮复审 P1：清零即丢弃凭据）。归档失败按 I/O 错误传播
    /// （保持围栏，fail-safe）。
    pub fn reclaim_orphaned(
        mut file: &std::fs::File,
        archive_to: Option<&std::path::Path>,
    ) -> std::io::Result<Option<String>> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut owner = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        Read::take(&mut file, 4096).read_to_end(&mut owner)?;
        if owner.is_empty() {
            return Ok(None);
        }
        if let Some(archive) = archive_to {
            let mut entry = chrono_or_system_time();
            entry.push(' ');
            entry.push_str(&String::from_utf8_lossy(&owner));
            entry.push('\n');
            if let Some(parent) = archive.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut archive = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(archive)?;
            archive.write_all(entry.as_bytes())?;
            archive.sync_all()?;
        }
        file.set_len(0)?;
        file.sync_all()?;
        Ok(Some(String::from_utf8_lossy(&owner).into_owned()))
    }
    pub fn begin(&self, mut file: &std::fs::File) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut owner = String::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_string(&mut owner)?;
        if owner == self.operation_id {
            return Ok(());
        }
        if !owner.is_empty() {
            return Err(std::io::Error::other(
                "application mutation ownership changed",
            ));
        }
        file.seek(SeekFrom::Start(0))?;
        file.write_all(self.operation_id.as_bytes())?;
        file.sync_all()
    }
    pub fn complete(&self, mut file: &std::fs::File) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let mut owner = String::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_string(&mut owner)?;
        if !owner.is_empty() && owner != self.operation_id {
            return Err(std::io::Error::other(
                "application mutation ownership changed",
            ));
        }
        file.set_len(0)?;
        file.sync_all()
    }
}

/// Docker production identity label, shared by create, inspect and deletion.
pub const USERAPP_DOCKER_APP_ID_LABEL: &str = "app-id";

/// Preparation completed without changing the running application's container
/// or stored content. Image-cache and empty-directory preparation may have run;
/// there is no outstanding application mutation to retain the operation lease for.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct AppPreparationFailure {
    pub message: String,
}

#[cfg(test)]
mod compute_start_target_tests {
    use super::*;

    fn sample_target() -> UserAppComputeStartTarget {
        UserAppComputeStartTarget {
            target: UserAppMutationTarget {
                context: crate::UserAppExecutionContext {
                    app_id: "app".into(),
                    lifecycle_id: "life".into(),
                    operation_id: "op".into(),
                    executor_id: "worker".into(),
                    request_fingerprint: "f".repeat(64),
                },
                resource: AppResourceIdentity {
                    kind: AppResourceKind::Deployment,
                    name: "rcoder-app-app".into(),
                    uid: "uid".into(),
                    resource_version: Some("7".into()),
                },
            },
            compute_start_single_write: true,
            volumes: Vec::new(),
            restart_image: Some("registry.test/app-runtime:0.2.0".into()),
            resources: None,
        }
    }

    /// restart_image 经 compute checkpoint 序列化往返保留（恢复/续跑确定性），
    /// 且 skip 序列化不破坏旧读端解析。
    #[test]
    fn restart_image_round_trips_and_legacy_payload_stays_compatible() {
        let target = sample_target();
        let encoded = serde_json::to_value(&target).expect("encode");
        assert_eq!(
            encoded["restart_image"], "registry.test/app-runtime:0.2.0",
            "frozen image must persist in the checkpoint payload"
        );
        let decoded: UserAppComputeStartTarget =
            serde_json::from_value(encoded.clone()).expect("decode");
        assert_eq!(decoded.restart_image, target.restart_image);
        let legacy = serde_json::json!({
            "context": encoded["context"],
            "resource": encoded["resource"],
            "compute_start_single_write": true,
            "volumes": [],
        });
        let legacy_decoded: UserAppComputeStartTarget =
            serde_json::from_value(legacy).expect("legacy payload parses");
        assert_eq!(legacy_decoded.restart_image, None);
        assert!(
            target.verify_same_volumes(&legacy_decoded).is_ok(),
            "volume witness comparison ignores the image field"
        );
    }
}

#[cfg(test)]
mod reclaim_orphaned_tests {
    use super::*;

    fn lock_file(contents: &[u8]) -> std::fs::File {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("app.lock");
        std::fs::write(&path, contents).expect("write");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open");
        // Keep the directory alive for the file's lifetime.
        std::mem::forget(directory);
        file
    }

    fn file_len(file: &std::fs::File) -> u64 {
        file.metadata().expect("metadata").len()
    }

    /// 干净锁文件:无可回收残留,幂等返回 None。
    #[test]
    fn clean_file_returns_none() {
        let file = lock_file(b"");
        assert_eq!(
            AppFileMutationMarker::reclaim_orphaned(&file, None).expect("reclaim"),
            None
        );
        assert_eq!(file_len(&file), 0);
    }

    /// 孤儿 marker:返回其 ID 供审计留痕,并清零文件;再次调用幂等。
    #[test]
    fn orphaned_marker_returns_id_and_truncates() {
        let file = lock_file(b"0192f0ac-1111-4222-8333-444455556666");
        assert_eq!(
            AppFileMutationMarker::reclaim_orphaned(&file, None).expect("reclaim"),
            Some("0192f0ac-1111-4222-8333-444455556666".to_owned())
        );
        assert_eq!(file_len(&file), 0);
        assert_eq!(
            AppFileMutationMarker::reclaim_orphaned(&file, None).expect("reclaim again"),
            None,
            "reclaim is idempotent"
        );
    }

    /// 非法 UTF-8 残留(文件损坏):仍受控回收,损失解码仅用于日志标签,
    /// 不把用户挡在永久围栏后面。
    #[test]
    fn invalid_utf8_remnant_is_still_reclaimed_lossily() {
        let file = lock_file(&[
            0xff, 0xfe, b' ', b'd', b'e', b'a', b'd', b' ', b'h', b'o', b'l', b'd', b'e', b'r',
        ]);
        let reclaimed = AppFileMutationMarker::reclaim_orphaned(&file, None)
            .expect("reclaim corrupted remnant");
        assert!(reclaimed.is_some());
        assert_eq!(file_len(&file), 0);
    }
}

fn chrono_or_system_time() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| format!("[{}]", d.as_secs()))
        .unwrap_or_else(|_| "[?]".to_string())
}
