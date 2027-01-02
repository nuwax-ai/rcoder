//! Durable userApp control-plane contracts. Runtime identities remain authoritative
//! for physical resources; these records describe application intent and progress.
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Canonical request bytes for control-operation digests. Object key order is
/// irrelevant; array order, nulls, and value types remain significant.
pub fn encode_userapp_intent<T: Serialize>(intent: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut value = serde_json::to_value(intent)?;
    value.sort_all_objects();
    serde_json::to_vec(&value)
}

/// Stable reuse identity, distinct from the operation/executor that created it.
pub const USERAPP_RESOURCE_IDENTITY_KEYS: [&str; 3] = [
    "rcoder.io/application-id",
    "rcoder.io/lifecycle-id",
    "rcoder.io/request-fingerprint",
];

/// Identity of an already admitted and claimed control operation. This is an
/// execution credential, not a new request or a lease takeover authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAppExecutionContext {
    pub app_id: String,
    pub lifecycle_id: String,
    pub operation_id: String,
    pub executor_id: String,
    pub request_fingerprint: String,
}

impl UserAppExecutionContext {
    /// Runtime-neutral identity metadata (K8s annotations or Docker labels).
    pub fn resource_metadata(&self) -> std::collections::BTreeMap<String, String> {
        [
            ("rcoder.io/application-id", &self.app_id),
            ("rcoder.io/lifecycle-id", &self.lifecycle_id),
            ("rcoder.io/operation-id", &self.operation_id),
            ("rcoder.io/executor-id", &self.executor_id),
            ("rcoder.io/request-fingerprint", &self.request_fingerprint),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.clone()))
        .collect()
    }

    /// Reuse permits a different creation operation in the same lifecycle, but
    /// never another owner, lifecycle, or desired configuration. Missing identity
    /// needs explicit adoption; health alone cannot establish ownership.
    pub fn validate_resource_metadata(
        &self,
        metadata: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), String> {
        self.validate_application_metadata(metadata)?;
        if metadata.get("rcoder.io/request-fingerprint") != Some(&self.request_fingerprint) {
            return Err("Application resource configuration fingerprint mismatch".into());
        }
        Ok(())
    }

    /// Control operations have their own request digest. They require the same
    /// application, owner and lifecycle, but need not repeat the creation digest.
    /// Physical UID/resourceVersion or container-ID fencing is still required.
    pub fn validate_application_metadata(
        &self,
        metadata: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), String> {
        self.validate_identity(&self.app_id)?;
        for (key, expected) in [
            ("rcoder.io/application-id", &self.app_id),
            ("rcoder.io/lifecycle-id", &self.lifecycle_id),
        ] {
            if metadata.get(key) != Some(expected) {
                return Err(format!("Application resource identity mismatch: {key}"));
            }
        }
        Ok(())
    }

    /// Creation-commitment proof: every identity key the creator stamps must
    /// be present and equal. A same-lifecycle resource written by another
    /// operation must not match — re-creation is a new commitment.
    pub fn validate_operation_metadata(
        &self,
        metadata: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), String> {
        self.validate_application_metadata(metadata)?;
        for (key, expected) in [
            ("rcoder.io/operation-id", &self.operation_id),
            ("rcoder.io/executor-id", &self.executor_id),
            ("rcoder.io/request-fingerprint", &self.request_fingerprint),
        ] {
            if metadata.get(key) != Some(expected) {
                return Err(format!("Operation resource identity mismatch: {key}"));
            }
        }
        Ok(())
    }

    pub fn validate_identity(&self, app_id: &str) -> Result<(), String> {
        if self.app_id != app_id {
            return Err("Application execution identity mismatch".into());
        }
        for (name, value) in [
            ("app_id", &self.app_id),
            ("lifecycle_id", &self.lifecycle_id),
            ("operation_id", &self.operation_id),
            ("executor_id", &self.executor_id),
        ] {
            crate::validate_identifier(value, name)
                .map_err(|_| format!("Invalid application execution {name}"))?;
        }
        if self.request_fingerprint.len() != 64
            || !self
                .request_fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("Invalid application execution fingerprint".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod execution_context_tests {
    use super::UserAppExecutionContext;

    #[test]
    fn control_identity_does_not_reuse_creation_configuration_digest() {
        let creator = UserAppExecutionContext {
            app_id: "app-one".into(),
            lifecycle_id: "life-one".into(),
            operation_id: "create-one".into(),
            executor_id: "executor-one".into(),
            request_fingerprint: "a".repeat(64),
        };
        let mut controller = creator.clone();
        controller.operation_id = "stop-one".into();
        controller.executor_id = "executor-two".into();
        controller.request_fingerprint = "b".repeat(64);
        let metadata = creator.resource_metadata();
        controller
            .validate_application_metadata(&metadata)
            .expect("same application lifecycle");
        assert!(
            controller.validate_resource_metadata(&metadata).is_err(),
            "creation reuse still requires matching configuration"
        );
        for key in ["rcoder.io/application-id", "rcoder.io/lifecycle-id"] {
            let mut changed = metadata.clone();
            changed.insert(key.into(), "replacement".into());
            assert!(controller.validate_application_metadata(&changed).is_err());
            changed.remove(key);
            assert!(controller.validate_application_metadata(&changed).is_err());
        }
    }

    #[test]
    fn intent_encoding_sorts_nested_maps_but_preserves_command_order() {
        let a: serde_json::Value =
            serde_json::from_str(r#"{"env":{"Z":"z","A":"a"},"command":["run","serve"]}"#).unwrap();
        let b: serde_json::Value =
            serde_json::from_str(r#"{"command":["run","serve"],"env":{"A":"a","Z":"z"}}"#).unwrap();
        assert_eq!(
            super::encode_userapp_intent(&a).unwrap(),
            super::encode_userapp_intent(&b).unwrap()
        );
        let changed = serde_json::json!({"env":{"A":"a","Z":"z"},"command":["serve","run"]});
        assert_ne!(
            super::encode_userapp_intent(&a).unwrap(),
            super::encode_userapp_intent(&changed).unwrap()
        );
    }

    #[test]
    fn execution_context_requires_exact_ownership_and_nonempty_credentials() {
        let context = UserAppExecutionContext {
            app_id: "app-one".into(),
            lifecycle_id: "life-one".into(),
            operation_id: "op-one".into(),
            executor_id: "executor-one".into(),
            request_fingerprint: "ab".repeat(32),
        };
        assert!(context.validate_identity("app-one").is_ok());
        assert!(context.validate_identity("app-two").is_err());
        let mut invalid = context.clone();
        invalid.operation_id.clear();
        assert!(invalid.validate_identity("app-one").is_err());
        invalid = context;
        invalid.request_fingerprint = "z".repeat(64);
        assert!(invalid.validate_identity("app-one").is_err());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum UserAppLifecycleState {
    Active,
    Deleting,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UserAppLifecycleRecord {
    /// Last successfully applied dynamic policy. Omitted values use runtime
    /// creation defaults; they are not inferred from a failed policy operation.
    #[serde(default)]
    pub runtime_policy: UserAppRuntimePolicy,
    pub app_id: String,

    pub lifecycle_id: String,
    pub lifecycle_epoch: i64,
    pub metadata_revision: i64,
    /// Lifecycle state: Active accepts controls, Deleting fences new work while
    /// full deletion runs, and Deleted retains the completed lifecycle tombstone.
    pub state: UserAppLifecycleState,
    pub name: Option<String>,
    pub tenant_id: Option<String>,
    pub space_id: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Per-scope in-flight operation slots. A slot is written by admission of
    /// its scope and cleared only by that operation's terminal commit, so
    /// dev/prod operations never overwrite each other's identity.
    pub active_operations: UserAppActiveOperations,
}

/// Operation-id slots keyed by resource scope. Fixed three-field shape on
/// purpose: extensible string maps would silently accept unknown scopes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UserAppActiveOperations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prod: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<String>,
}

impl UserAppActiveOperations {
    pub fn slot(&self, scope: UserAppOperationScope) -> Option<&String> {
        match scope {
            UserAppOperationScope::Dev => self.dev.as_ref(),
            UserAppOperationScope::Prod => self.prod.as_ref(),
            UserAppOperationScope::Application => self.application.as_ref(),
        }
    }
    pub fn slot_mut(&mut self, scope: UserAppOperationScope) -> &mut Option<String> {
        match scope {
            UserAppOperationScope::Dev => &mut self.dev,
            UserAppOperationScope::Prod => &mut self.prod,
            UserAppOperationScope::Application => &mut self.application,
        }
    }
    pub fn set(&mut self, scope: UserAppOperationScope, value: Option<String>) {
        *self.slot_mut(scope) = value;
    }
    pub fn is_empty(&self) -> bool {
        self.dev.is_none() && self.prod.is_none() && self.application.is_none()
    }
    /// Occupied scopes, application first: it fences both environments, so
    /// callers checking blockers observe it before any own-scope slot.
    pub fn occupied_scopes(&self) -> impl Iterator<Item = UserAppOperationScope> + '_ {
        [
            UserAppOperationScope::Application,
            UserAppOperationScope::Dev,
            UserAppOperationScope::Prod,
        ]
        .into_iter()
        .filter(move |scope| self.slot(*scope).is_some())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum UserAppOperationState {
    Pending,
    Running,
    WaitingRetry,
    RecoveryRequired,
    Succeeded,
    Failed,
}
impl UserAppOperationState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

/// Decision returned while an operation progress update claims or retains its
/// exclusive executor identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserAppProgressClaim {
    /// Pending/retry work is being claimed by the executor in this progress.
    AcquireExecutor,
    /// A running operation continues under its already-recorded executor.
    RetainExecutor,
}

/// Authorize the state/executor portion of an operation progress claim.
///
/// Lifecycle identity, operation-slot ownership, revision, and executor syntax
/// are checked by the storage transaction before this shared state rule runs.
/// The return value tells the caller whether to record a new executor identity.
pub const fn authorize_userapp_progress_claim(
    current_state: UserAppOperationState,
    progress_state: UserAppOperationState,
    executor_matches: bool,
) -> Option<UserAppProgressClaim> {
    match current_state {
        UserAppOperationState::Pending | UserAppOperationState::WaitingRetry
            if matches!(progress_state, UserAppOperationState::Running) =>
        {
            Some(UserAppProgressClaim::AcquireExecutor)
        }
        UserAppOperationState::Running if executor_matches => {
            Some(UserAppProgressClaim::RetainExecutor)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum UserAppOperationScope {
    Dev,
    Prod,
    Application,
}

impl UserAppOperationScope {
    pub const ALL: [Self; 3] = [Self::Dev, Self::Prod, Self::Application];

    /// Slot key of the persisted active_operations projection. Fixed vocabulary;
    /// unknown string keys must never deserialize into a scope.
    pub const fn slot_key(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Prod => "prod",
            Self::Application => "application",
        }
    }
}

/// Whether an in-flight operation in `blocker_scope` prevents admission in
/// `requested_scope`. Application-wide work conflicts with every scope;
/// dev and prod work can proceed independently of each other.
pub const fn userapp_scope_blocks_request(
    requested_scope: UserAppOperationScope,
    blocker_scope: UserAppOperationScope,
) -> bool {
    match requested_scope {
        UserAppOperationScope::Application => true,
        UserAppOperationScope::Dev => matches!(
            blocker_scope,
            UserAppOperationScope::Dev | UserAppOperationScope::Application
        ),
        UserAppOperationScope::Prod => matches!(
            blocker_scope,
            UserAppOperationScope::Prod | UserAppOperationScope::Application
        ),
    }
}

impl std::fmt::Display for UserAppOperationScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dev => "Dev",
            Self::Prod => "Prod",
            Self::Application => "Application",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum UserAppOperationKind {
    EnsureBuilder,
    AdoptBuilder,
    AdoptApplication,
    StopBuilder,
    RestartBuilder,
    Create,
    StartDeployment,
    RestartDeployment,
    Update,
    Start,
    Restart,
    Stop,
    SetRecyclePolicy,
    HotDeploy,
    DeleteCompute,
    PurgeResources,
    DestroyDevStorage,
    DestroyProdStorage,
    ClearDevStorage,
    ClearProdStorage,
    ResetDevDatabasePassword,
    ResetProdDatabasePassword,
    PrepareProdDatabase,
    DeleteApplication,
}
impl UserAppOperationKind {
    pub fn supports_hot_deployment(self) -> bool {
        match self {
            Self::HotDeploy | Self::StartDeployment | Self::RestartDeployment => true,
            Self::Create
            | Self::Update
            | Self::Start
            | Self::Restart
            | Self::Stop
            | Self::SetRecyclePolicy
            | Self::EnsureBuilder
            | Self::StopBuilder
            | Self::RestartBuilder
            | Self::AdoptBuilder
            | Self::AdoptApplication
            | Self::DeleteCompute
            | Self::PurgeResources
            | Self::DeleteApplication
            | Self::DestroyDevStorage
            | Self::DestroyProdStorage
            | Self::ClearDevStorage
            | Self::ClearProdStorage
            | Self::PrepareProdDatabase
            | Self::ResetDevDatabasePassword
            | Self::ResetProdDatabasePassword => false,
        }
    }
    pub fn ends_lifecycle(self) -> bool {
        matches!(self, Self::DeleteApplication)
    }

    /// Server-derived resource scope the operation occupies while in flight.
    /// This classification is authoritative: it follows the kind's actual
    /// resource write set and must never be overridden by client input.
    pub fn scope(self) -> UserAppOperationScope {
        match self {
            Self::EnsureBuilder
            | Self::AdoptBuilder
            | Self::StopBuilder
            | Self::RestartBuilder
            | Self::DestroyDevStorage
            | Self::ClearDevStorage
            | Self::ResetDevDatabasePassword => UserAppOperationScope::Dev,
            Self::Create
            | Self::Update
            | Self::StartDeployment
            | Self::RestartDeployment
            | Self::Start
            | Self::Restart
            | Self::Stop
            | Self::SetRecyclePolicy
            | Self::HotDeploy
            | Self::DeleteCompute
            | Self::DestroyProdStorage
            | Self::ClearProdStorage
            | Self::ResetProdDatabasePassword
            | Self::PrepareProdDatabase
            | Self::AdoptApplication => UserAppOperationScope::Prod,
            Self::PurgeResources | Self::DeleteApplication => UserAppOperationScope::Application,
        }
    }

    /// Whether the operation mutates or fences the shared dev builder itself.
    /// Unrelated in-flight operations (e.g. a production deployment) must not
    /// invalidate a verified builder registration for dev forwarding.
    pub fn affects_builder(self) -> bool {
        self.scope() == UserAppOperationScope::Dev
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct UserAppOperationRecord {
    /// Non-secret configuration projection, published atomically with success.
    /// This is not a replayable resource command or proof of remote completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_policy_on_success: Option<UserAppRuntimePolicy>,
    /// Original non-secret control intent. Missing legacy input is never inferred
    /// from the runtime's current state when deciding whether to replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Optional tagged command; type is deploy, stop_builder, restart_builder,
    /// create, update, start, restart, stop, set_recycle_policy, delete_resources,
    /// delete_application, destroy_storage, or clear_storage. Private inputs are
    /// referenced by digest and are never embedded in this command.
    pub command: Option<UserAppControlCommand>,
    /// Metadata intent committed atomically with admission; retained for exact retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_metadata: Option<UserAppMetadataPatch>,
    pub operation_id: String,
    pub app_id: String,
    pub lifecycle_id: String,
    pub request_id: Option<String>,
    pub request_fingerprint: String,
    /// Operation kind: EnsureBuilder, AdoptBuilder, AdoptApplication,
    /// StopBuilder, RestartBuilder, Create, StartDeployment, RestartDeployment,
    /// Update, Start, Restart, Stop, SetRecyclePolicy, HotDeploy, DeleteCompute,
    /// PurgeResources, DestroyDevStorage, DestroyProdStorage, ClearDevStorage,
    /// ClearProdStorage, ResetDevDatabasePassword, ResetProdDatabasePassword,
    /// PrepareProdDatabase, or DeleteApplication.
    pub kind: UserAppOperationKind,
    /// Resource scope this operation occupies. Server-derived from the kind at
    /// admission; never client-supplied, and never defaulted when decoding
    /// persisted records (legacy rows must be migrated, not guessed).
    pub scope: UserAppOperationScope,
    /// Operation state: Pending is unclaimed; Running has an executor;
    /// WaitingRetry awaits a safe retry; RecoveryRequired needs outcome verification;
    /// Succeeded confirms completion; Failed is a terminal failure.
    pub state: UserAppOperationState,
    pub revision: i64,
    /// Execution claim, distinct from the public operation ID.
    #[serde(default)]
    pub executor_id: Option<String>,
    pub step: String,
    /// Non-secret runtime identities and recovery references, never credentials.
    pub checkpoint: serde_json::Value,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Evidence recorded after verifying that a historical builder preflight
/// rejection left no active builder or operation lease.
pub const LEGACY_BUILDER_PREFLIGHT_ABSENCE_EVIDENCE: &str =
    "legacy_creation_preflight_rejected_compute_absent";

impl UserAppOperationRecord {
    pub fn is_traffic_wake(&self) -> bool {
        self.kind == UserAppOperationKind::Start
            && matches!(
                self.command,
                Some(UserAppControlCommand::Start { traffic: true })
            )
    }

    /// The claimed record is known never to have dispatched a side effect: the
    /// durable `claimed` step with an empty checkpoint precedes every write
    /// boundary of every kind. Execution failure handling, orphan settlement
    /// and its storage gate share this one predicate.
    pub fn never_dispatched(&self) -> bool {
        self.step == "claimed" && self.checkpoint.is_null()
    }

    pub fn captured_wake_write(&self) -> Option<crate::UserAppMutationTarget> {
        if !self.is_traffic_wake() || self.step != crate::TRAFFIC_WAKE_WRITE_STEP {
            return None;
        }
        let target: crate::UserAppMutationTarget =
            serde_json::from_value(self.checkpoint.get("target")?.clone()).ok()?;
        let context = &target.context;
        (context.app_id == self.app_id
            && context.lifecycle_id == self.lifecycle_id
            && context.operation_id == self.operation_id
            && Some(context.executor_id.as_str()) == self.executor_id.as_deref()
            && context.request_fingerprint == self.request_fingerprint)
            .then_some(target)
    }

    /// Recognize the historical read-side identity rejection before creation.
    /// A generic `claimed` checkpoint does not prove that no write was sent.
    pub fn is_legacy_builder_preflight_rejection(&self) -> bool {
        self.kind == UserAppOperationKind::EnsureBuilder
            && self.step == "creation_result"
            && self.checkpoint.is_null()
            && self.error_message.as_deref().is_some_and(|message| {
                message.starts_with("ensure UserappBuilder failed: Concurrent resource update: Application resource identity mismatch:")
            })
    }

    /// Structured conflict detail naming this operation as the blocker of an
    /// admission or replay attempt.
    pub fn blocker(&self) -> UserAppOperationBlocker {
        UserAppOperationBlocker {
            scope: self.scope,
            operation_id: self.operation_id.clone(),
            kind: self.kind,
            state: self.state,
            step: self.step.clone(),
        }
    }
}

/// Identity and its linked in-flight operations read from one database
/// snapshot. Useful for reconstruction; it is observational evidence, not a
/// mutation lease.
#[derive(Debug, Clone, PartialEq)]
pub struct UserAppControlSnapshot {
    pub application: UserAppLifecycleRecord,
    pub operations: UserAppActiveOperationRecords,
}

/// Startup observation only; this grants no admission or runtime authority.
/// Historical operation payloads are irrelevant to restoring a wake fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAppWakeFenceSnapshot {
    pub app_id: String,
    pub state: UserAppWakeFenceState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserAppWakeFenceState {
    Clear,
    Blocked,
    Unconfirmed,
}

impl UserAppWakeFenceSnapshot {
    pub fn from_confirmed_headers(
        app_id: String,
        lifecycle_state: UserAppLifecycleState,
        active_kinds: impl IntoIterator<Item = UserAppOperationKind>,
    ) -> Self {
        let blocked = lifecycle_state != UserAppLifecycleState::Active
            || active_kinds.into_iter().any(|kind| {
                matches!(
                    kind,
                    UserAppOperationKind::DeleteCompute
                        | UserAppOperationKind::PurgeResources
                        | UserAppOperationKind::DeleteApplication
                )
            });
        Self {
            app_id,
            state: if blocked {
                UserAppWakeFenceState::Blocked
            } else {
                UserAppWakeFenceState::Clear
            },
        }
    }
}

/// Per-scope in-flight operation records aligned with the application's
/// active_operations slots. Slots are never populated with terminal records.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserAppActiveOperationRecords {
    pub dev: Option<UserAppOperationRecord>,
    pub prod: Option<UserAppOperationRecord>,
    pub application: Option<UserAppOperationRecord>,
}

impl UserAppActiveOperationRecords {
    pub fn slot(&self, scope: UserAppOperationScope) -> Option<&UserAppOperationRecord> {
        match scope {
            UserAppOperationScope::Dev => self.dev.as_ref(),
            UserAppOperationScope::Prod => self.prod.as_ref(),
            UserAppOperationScope::Application => self.application.as_ref(),
        }
    }
    pub fn set(&mut self, scope: UserAppOperationScope, record: Option<UserAppOperationRecord>) {
        match scope {
            UserAppOperationScope::Dev => self.dev = record,
            UserAppOperationScope::Prod => self.prod = record,
            UserAppOperationScope::Application => self.application = record,
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = &UserAppOperationRecord> {
        [
            self.dev.as_ref(),
            self.prod.as_ref(),
            self.application.as_ref(),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Debug, Clone)]
pub struct UserAppAdmission {
    /// Configuration operations retain their target policy before runtime effects.
    pub runtime_policy_on_success: Option<UserAppRuntimePolicy>,
    /// Optional tagged command; type is deploy, stop_builder, restart_builder,
    /// create, update, start, restart, stop, set_recycle_policy, delete_resources,
    /// delete_application, destroy_storage, or clear_storage. Private inputs are
    /// referenced by digest and are never embedded in this command.
    pub command: Option<UserAppControlCommand>,
    pub metadata: Option<UserAppMetadataPatch>,
    pub app_id: String,
    pub lifecycle_id: Option<String>,
    pub operation_id: String,
    pub request_id: Option<String>,
    pub request_fingerprint: String,
    /// Operation kind: EnsureBuilder, AdoptBuilder, AdoptApplication,
    /// StopBuilder, RestartBuilder, Create, StartDeployment, RestartDeployment,
    /// Update, Start, Restart, Stop, SetRecyclePolicy, HotDeploy, DeleteCompute,
    /// PurgeResources, DestroyDevStorage, DestroyProdStorage, ClearDevStorage,
    /// ClearProdStorage, ResetDevDatabasePassword, ResetProdDatabasePassword,
    /// PrepareProdDatabase, or DeleteApplication.
    pub kind: UserAppOperationKind,
}

/// Minimal replayable control inputs, committed before remote mutations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserAppControlCommand {
    Deploy {
        restart: bool,
        input_digest: String,
        /// Internal serving recovery; omitted on historical and explicit deployments.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        serving_recovery: bool,
    },
    StopBuilder,
    RestartBuilder,
    Create {
        input_digest: String,
    },
    Update {
        input_digest: String,
    },
    Start {
        traffic: bool,
    },
    Restart,
    /// Start only the captured database management container; not business Ready.
    PrepareProdDatabase,
    Stop {
        wake_on_traffic: bool,
    },
    SetRecyclePolicy {
        policy: UserAppRuntimePolicy,
    },
    DeleteResources {
        purge: bool,
        expected_resource_version: Option<String>,
    },
    DeleteApplication,
    DestroyStorage {
        production: bool,
    },
    /// Explicit database administration. Passwords are never part of the public
    /// command. The executor must retain the original private request and may
    /// not automatically replay an uncertain remote write.
    ResetDatabasePassword {
        production: bool,
        username: String,
    },
    /// Clear only the selected storage scope; replay is permitted before claim.
    ClearStorage {
        production: bool,
    },
}

impl UserAppControlCommand {
    pub fn is_traffic_wake(&self) -> bool {
        match self {
            Self::Start { traffic } => *traffic,
            Self::Deploy {
                restart: false,
                serving_recovery,
                ..
            } => *serving_recovery,
            Self::Deploy { restart: true, .. }
            | Self::StopBuilder
            | Self::RestartBuilder
            | Self::Create { .. }
            | Self::Update { .. }
            | Self::Restart
            | Self::PrepareProdDatabase
            | Self::Stop { .. }
            | Self::SetRecyclePolicy { .. }
            | Self::DeleteResources { .. }
            | Self::DeleteApplication
            | Self::DestroyStorage { .. }
            | Self::ResetDatabasePassword { .. }
            | Self::ClearStorage { .. } => false,
        }
    }

    pub fn kind(&self) -> UserAppOperationKind {
        match self {
            Self::StopBuilder => UserAppOperationKind::StopBuilder,
            Self::RestartBuilder => UserAppOperationKind::RestartBuilder,
            Self::Create { .. } => UserAppOperationKind::Create,
            Self::Deploy { restart: false, .. } => UserAppOperationKind::StartDeployment,
            Self::Deploy { restart: true, .. } => UserAppOperationKind::RestartDeployment,
            Self::Update { .. } => UserAppOperationKind::Update,
            Self::Start { .. } => UserAppOperationKind::Start,
            Self::Restart => UserAppOperationKind::Restart,
            Self::PrepareProdDatabase => UserAppOperationKind::PrepareProdDatabase,
            Self::Stop { .. } => UserAppOperationKind::Stop,
            Self::SetRecyclePolicy { .. } => UserAppOperationKind::SetRecyclePolicy,
            Self::DeleteResources { purge: false, .. } => UserAppOperationKind::DeleteCompute,
            Self::DeleteResources { purge: true, .. } => UserAppOperationKind::PurgeResources,
            Self::DeleteApplication => UserAppOperationKind::DeleteApplication,
            Self::DestroyStorage { production: false } => UserAppOperationKind::DestroyDevStorage,
            Self::DestroyStorage { production: true } => UserAppOperationKind::DestroyProdStorage,
            Self::ResetDatabasePassword {
                production: false, ..
            } => UserAppOperationKind::ResetDevDatabasePassword,
            Self::ResetDatabasePassword {
                production: true, ..
            } => UserAppOperationKind::ResetProdDatabasePassword,
            Self::ClearStorage { production: false } => UserAppOperationKind::ClearDevStorage,
            Self::ClearStorage { production: true } => UserAppOperationKind::ClearProdStorage,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UserAppRuntimePolicy {
    pub recycle_enabled: Option<bool>,
    pub idle_timeout_seconds: Option<u64>,
    pub wake_on_traffic: Option<bool>,
}

impl UserAppRuntimePolicy {
    pub fn merge(&self, patch: &Self) -> Self {
        Self {
            recycle_enabled: patch.recycle_enabled.or(self.recycle_enabled),
            idle_timeout_seconds: patch.idle_timeout_seconds.or(self.idle_timeout_seconds),
            wake_on_traffic: patch.wake_on_traffic.or(self.wake_on_traffic),
        }
    }
}

/// Caller identity for controls without a configuration body (for example stop).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserAppControlRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_id: Option<String>,
    /// Idempotency key. For physical Stop/Restart, the `auto-repair-` prefix is
    /// reserved for platform-issued repairs; public requests reject it before admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum UserAppAdmissionOutcome {
    Accepted(UserAppOperationRecord),
    Existing(UserAppOperationRecord),
}

#[derive(Debug, Clone)]
pub struct UserAppOperationProgress {
    pub app_id: String,
    pub operation_id: String,
    pub lifecycle_id: String,
    pub expected_revision: i64,
    pub executor_id: String,
    /// Operation state: Pending is unclaimed; Running has an executor;
    /// WaitingRetry awaits a safe retry; RecoveryRequired needs outcome verification;
    /// Succeeded confirms completion; Failed is a terminal failure.
    pub state: UserAppOperationState,
    pub step: String,
    pub checkpoint: serde_json::Value,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

/// None preserves a field; Some(None) explicitly clears it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UserAppMetadataPatch {
    pub app_id: String,
    pub lifecycle_id: String,
    pub expected_revision: i64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_metadata_field"
    )]
    pub name: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_metadata_field"
    )]
    pub tenant_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_metadata_field"
    )]
    pub space_id: Option<Option<String>>,
}

fn deserialize_metadata_field<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// A caller's waiting deadline says nothing about the remote operation outcome.
#[derive(Debug, thiserror::Error)]
#[error(
    "{}",
    crate::get_error_message(crate::error_codes::ERR_USERAPP_WAIT_TIMEOUT, "en-US")
)]
pub struct UserAppWaitTimeout {
    pub operation_id: Option<String>,
}

impl From<&UserAppWaitTimeout> for crate::AppError {
    fn from(timeout: &UserAppWaitTimeout) -> Self {
        // HTTP rendering resolves the canonical error code in the caller's
        // locale. The wait ending does not change the accepted operation state.
        let response = Self::from_code(crate::error_codes::ERR_USERAPP_WAIT_TIMEOUT);
        match &timeout.operation_id {
            Some(id) => response.with_operation_id(id.clone()),
            None => response,
        }
    }
}

#[cfg(test)]
mod wait_timeout_tests {
    use super::UserAppWaitTimeout;

    #[test]
    fn typed_timeout_conversion_keeps_identity_and_uses_the_error_catalog() {
        for operation_id in [None, Some("accepted-builder".to_owned())] {
            let timeout = UserAppWaitTimeout {
                operation_id: operation_id.clone(),
            };
            let crate::AppError::Structured(detail) = crate::AppError::from(&timeout) else {
                panic!("timeout must retain its structured business code");
            };
            assert_eq!(detail.code, crate::error_codes::ERR_USERAPP_WAIT_TIMEOUT);
            assert_eq!(detail.operation_id, operation_id);
            assert_eq!(detail.internal_message, None);
            assert_eq!(
                timeout.to_string(),
                crate::get_error_message(crate::error_codes::ERR_USERAPP_WAIT_TIMEOUT, "en-US")
            );
        }
    }
}

/// Structured conflict detail about the in-flight operation occupying a scope.
/// Rendered through Display into the existing English conflict message prefix,
/// and carried verbatim on error envelopes so callers can branch on the
/// blocking scope without parsing message text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UserAppOperationBlocker {
    /// Blocking scope: Dev, Prod, or Application.
    pub scope: UserAppOperationScope,
    /// Durable identity of the existing operation that blocks this request.
    pub operation_id: String,
    /// Blocking operation kind: EnsureBuilder, AdoptBuilder, AdoptApplication,
    /// StopBuilder, RestartBuilder, Create, StartDeployment, RestartDeployment,
    /// Update, Start, Restart, Stop, SetRecyclePolicy, HotDeploy, DeleteCompute,
    /// PurgeResources, DestroyDevStorage, DestroyProdStorage, ClearDevStorage,
    /// ClearProdStorage, ResetDevDatabasePassword, ResetProdDatabasePassword,
    /// PrepareProdDatabase, or DeleteApplication.
    pub kind: UserAppOperationKind,
    /// Blocking operation state: Pending, Running, WaitingRetry,
    /// RecoveryRequired, Succeeded, or Failed.
    pub state: UserAppOperationState,
    /// Current recorded execution step of the blocking operation.
    pub step: String,
}

impl UserAppOperationBlocker {
    fn wire_name<T: Serialize>(value: &T) -> String {
        serde_json::to_string(value)
            .unwrap_or_default()
            .trim_matches('"')
            .to_owned()
    }
}

impl std::fmt::Display for UserAppOperationBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "operation {} ({scope} scope, kind={kind}, state={state}, step={step})",
            self.operation_id,
            scope = self.scope,
            kind = Self::wire_name(&self.kind),
            state = Self::wire_name(&self.state),
            step = self.step,
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UserAppStoreError {
    #[error("Application ownership conflict")]
    OwnershipConflict,
    #[error("Application lifecycle conflict")]
    LifecycleConflict,
    #[error("Application operation in progress: {0}")]
    OperationInProgress(UserAppOperationBlocker),
    #[error("Application state version conflict")]
    VersionConflict,
    /// A valid request identity already belongs to a different compute intent.
    #[error("Application request replay conflict: {0}")]
    RequestReplayConflict(String),
    #[error("Application not found")]
    NotFound,
    #[error("Invalid application operation: {0}")]
    InvalidOperation(String),
    #[error("Application storage failed: {0}")]
    Storage(#[source] anyhow::Error),
}

/// Transactional UserApp lifecycle storage contract.
///
/// - Every mutating method's success response happens strictly after its
///   transaction commits; a failure response does not claim the transaction
///   never committed (commit-unknown is retried by the original operation
///   identity, never by allocating a new one).
/// - A storage error is never equivalent to absence: parse failures, database
///   unavailability and corrupted record relationships must be `Err`.
/// - Database transactions must not run Docker/K8s/HTTP work. External resource
///   release follows the recoverable "persist evidence/receipt → conditional
///   release → exact receipt forget" flow instead of one atomic transaction.
/// - Implementations must not call runtimes. Complete backends implement every
///   method — there are no optional capabilities on this trait.
#[async_trait::async_trait]
pub trait UserAppLifecycleStore: Send + Sync {
    /// Immutable storage identities captured when missing registration was restored.
    async fn get_recovery_witness(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> Result<Option<crate::UserAppDiscoveredIdentity>, UserAppStoreError>;
    /// Read-only verification projection. A completed original deletion may
    /// retire its exact captured PVCs; the immutable witness remains readable
    /// through `get_recovery_witness`. Missing history never invents retirement.
    async fn get_recovery_storage_witness(
        &self,
        app_id: &str,
        lifecycle_id: &str,
    ) -> Result<Option<crate::UserAppDiscoveredIdentity>, UserAppStoreError> {
        self.get_recovery_witness(app_id, lifecycle_id).await
    }
    /// Restore only a missing root. An existing different lifecycle or tombstone
    /// is never overwritten; resource discovery is revalidated by the caller.
    /// Restore an absent root from retained managed storage, without inventing
    /// compute identity or replaying historical operations.
    async fn restore_storage_identity(
        &self,
        _storage: &crate::UserAppRetainedStorage,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Retained storage identity recovery is unsupported".into(),
        ))
    }

    async fn restore_discovered_identity(
        &self,
        discovered: &crate::UserAppDiscoveredIdentity,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError>;

    /// Persists priority intent and the originating request without releasing the old
    /// business slot. The runtime coordinator must separately drain old writes.
    async fn admit_compute_control(
        &self,
        request: &crate::ComputeControlRequest,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError>;
    /// Low-priority automatic repair: accept only while both business and
    /// control slots are idle. It never supersedes or cancels user work.
    async fn admit_idle_compute_repair(
        &self,
        _request: &crate::ComputeControlRequest,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Automatic compute repair is unsupported".into(),
        ))
    }
    async fn get_compute_control(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<crate::ComputeControlRecord>, UserAppStoreError>;

    /// Actual persisted progress time for this exact compute revision. None
    /// means unsupported, absent, or replaced evidence; never use created_at.
    async fn get_compute_control_updated_at(
        &self,
        _app_id: &str,
        _operation_id: &str,
        _expected_revision: i64,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, UserAppStoreError> {
        Ok(None)
    }

    /// Read the current lifecycle/scope intent and its associated operation,
    /// including terminal results, in one short read-only transaction.
    async fn read_compute_status(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        scope: UserAppOperationScope,
    ) -> Result<crate::UserAppComputeStatus, UserAppStoreError>;

    /// Non-terminal compute controls (restart/stop) of one app. They occupy
    /// their scope's physical lease without entering the userapp operation
    /// slots; callers merge them into operation views so in-flight compute
    /// controls are observable instead of surfacing only as 409 blockers.
    async fn active_compute_controls(
        &self,
        _app_id: &str,
    ) -> Result<Vec<crate::ComputeControlRecord>, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Active compute control listing is unsupported".into(),
        ))
    }

    /// Read-only access cannot wake a manually stopped scope. Explicit user
    /// startup may clear a completed stop intent, under the same root CAS.
    async fn check_compute_access(
        &self,
        app_id: &str,
        scope: UserAppOperationScope,
        explicit_start: bool,
    ) -> Result<(), UserAppStoreError>;

    /// A stopped Docker builder has no container to inspect. Read the durable
    /// compute intent so an explicit ensure can restart it under the existing
    /// lifecycle instead of entering the ordinary business ensure path.
    async fn compute_desired_stopped(
        &self,
        app_id: &str,
        lifecycle_id: &str,
        scope: UserAppOperationScope,
    ) -> Result<bool, UserAppStoreError>;

    /// Close an interrupted business operation only from its exact, durable final
    /// effects receipt. Unknown or incomplete effects must remain recoverable.
    async fn finalize_compute_interrupted_operation(
        &self,
        identity: &crate::ComputeExecutorIdentity,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError>;

    /// Fail an expired deployment only at its returned configuration-update
    /// boundary, when original input proves the next write must first replace
    /// this exact checkpoint. Never replays deployment or database writes.
    async fn expire_deployment_update(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError>;

    /// Revoke an early executor by exact snapshot CAS, preserving its receipt.
    async fn reserve_compute_drain_recovery(
        &self,
        _snapshot: &crate::ComputeControlRecord,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Early compute recovery is unsupported".into(),
        ))
    }

    /// Attach an exactly identified, previously unbound attempt receipt.
    async fn capture_compute_drain_lease(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _receipt: &crate::UserAppOperationLeaseReceipt,
        _attempt: &UserAppExecutionContext,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Compute recovery capture is unsupported".into(),
        ))
    }

    /// Runtime inspection/release has completed. This CAS must match the original
    /// snapshot and receipt, and all interrupted operations must be drained.
    async fn resume_released_compute_drain(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _released: Option<&crate::UserAppOperationLeaseReceipt>,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Compute recovery completion is unsupported".into(),
        ))
    }

    async fn record_compute_drain_problem(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _code: &str,
        _message: &str,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Compute recovery diagnostics are unsupported".into(),
        ))
    }

    /// Recoverer-settled terminal failure for a recovery_required compute
    /// control that cannot be resumed (for example an image roll whose target
    /// runtime no longer exists). Keeps the original checkpoint evidence and
    /// records terminal_at.
    async fn fail_unrecoverable_compute_control(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _code: &str,
        _message: &str,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Unrecoverable compute settlement is unsupported".into(),
        ))
    }

    /// Bind (idempotently) the total-operation deadline of a claimed compute
    /// control, keyed by its operation id in the compute deadline table. An
    /// existing row is returned unchanged so retried claims and the recovery
    /// scan can never extend an operation's budget.
    async fn bind_compute_control_deadline(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _deadline_epoch_ms: i64,
    ) -> Result<i64, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Compute control deadline binding is unsupported".into(),
        ))
    }

    /// Read the bound total deadline of a compute control, if any. Like the
    /// binding it is keyed by the control's operation id in the compute
    /// deadline table (never the ordinary operation deadline table).
    async fn compute_control_deadline(
        &self,
        _app_id: &str,
        _operation_id: &str,
    ) -> Result<Option<i64>, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Compute control deadline read is unsupported".into(),
        ))
    }

    /// Settle a claimed compute control whose bound total deadline expired
    /// while it was still non-terminal. The expiry AND the quiet-window anchor
    /// are re-verified against the settler's expected anchor inside the same
    /// transaction, so a concurrent clear or re-anchor revokes the settler.
    /// This terminal CAS keeps the last durable stage, checkpoint and lease so
    /// the failure stays diagnosable and the lease cleanup scan still owns the
    /// physical receipt.
    async fn fail_expired_compute_control(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _code: &str,
        _message: &str,
        _expected_unheld_observed_ms: i64,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Expired compute settlement is unsupported".into(),
        ))
    }

    /// Anchor (idempotently) the settlement quiet window at the first durable
    /// observation that the control's physical lease stopped being renewed.
    /// Returns the anchored timestamp; an existing anchor never slides.
    async fn mark_compute_control_unheld(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _observed_ms: i64,
    ) -> Result<i64, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Compute control unheld observation is unsupported".into(),
        ))
    }

    /// Drop the quiet-window anchor because the lease is held (renewed) again;
    /// a later unheld transition must re-anchor from its own first
    /// observation. Idempotent.
    async fn clear_compute_control_unheld(
        &self,
        _snapshot: &crate::ComputeControlRecord,
    ) -> Result<(), UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Compute control unheld anchor clearing is unsupported".into(),
        ))
    }

    /// Finalize a compute control whose durable stage proves that all physical
    /// writes have returned. The caller verifies any outstanding readiness read;
    /// this method never authorizes replay of the runtime mutation.
    async fn finalize_confirmed_compute(
        &self,
        snapshot: &crate::ComputeControlRecord,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError>;

    /// Caller has verified the original stop's atomic runtime receipt and absence
    /// of old compute. Commit only the exact snapshot; never authorize another write.
    async fn finalize_observed_compute_stop(
        &self,
        _snapshot: &crate::ComputeControlRecord,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Observed stop recovery is unsupported".into(),
        ))
    }

    /// Same snapshot contract, after verifying the original start receipt and readiness.
    async fn finalize_observed_compute_restart(
        &self,
        _snapshot: &crate::ComputeControlRecord,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Observed restart recovery is unsupported".into(),
        ))
    }

    /// Complete an original missing-builder creation after the runtime verified
    /// its complete acknowledgement, current resources and retained PVCs. The
    /// original snapshot remains the CAS anchor; this grants no runtime writes.
    async fn finalize_observed_builder_creation(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _observed: &crate::BuilderControlTarget,
        _volumes: &[crate::AppResourceIdentity],
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Observed builder creation recovery is unsupported".into(),
        ))
    }

    /// Claim the remaining startup or a proven single-write retry of a restart.
    /// The caller verifies the retained lease, original volumes and conditional
    /// target before this exact CAS; committed startups are observation-only.
    async fn resume_compute_restart_start(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _target: &crate::UserAppMutationTarget,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Restart continuation is unsupported".into(),
        ))
    }

    /// Record only the original Docker Restart's confirmed stop boundary.
    /// The runtime must observe the exact captured Container while retaining
    /// its original FD lease; this CAS never restores/creates/starts compute.
    async fn confirm_builder_restart_stopped(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _observation: &crate::BuilderRestartStopObservation,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Builder restart stop observation is unsupported".into(),
        ))
    }

    /// Record only the original Kubernetes Restart's confirmed stop boundary.
    /// Evidence is the runtime's read-only stop reconciliation for the exact
    /// captured StatefulSet; this CAS never restores/creates/starts compute.
    async fn confirm_kubernetes_restart_stopped(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _evidence: crate::KubernetesRestartStopEvidence,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Kubernetes restart stop confirmation is unsupported".into(),
        ))
    }

    /// Settle an original Docker Restart whose exact old CID is absent and
    /// whose saved archive reference is missing/unreadable, or whose exact
    /// referenced private recipe was positively observed unavailable. This never
    /// grants reconstruction or settles Starting/unknown creation.
    async fn fail_unrebuildable_builder_restart(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _observation: &crate::BuilderRestartStopObservation,
        _unavailable: Option<&crate::BuilderRestartArchiveUnavailable>,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Unrebuildable builder restart settlement is unsupported".into(),
        ))
    }

    async fn resume_builder_restart_start(
        &self,
        snapshot: &crate::ComputeControlRecord,
        target: &crate::BuilderControlTarget,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError>;

    /// Same CAS as [`Self::resume_builder_restart_start`], but the builder's mount
    /// witness becomes `volumes` (the `builder_volumes` JSON) instead of the
    /// snapshot's. Used when the restart deliberately replaced bind sources the
    /// caller has already verified; the witness must describe the mounts the
    /// replacement actually has. The default ignores `volumes` and keeps the
    /// snapshot's witness.
    async fn resume_builder_restart_start_with_volumes(
        &self,
        snapshot: &crate::ComputeControlRecord,
        target: &crate::BuilderControlTarget,
        volumes: &serde_json::Value,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        let _ = volumes;
        self.resume_builder_restart_start(snapshot, target).await
    }

    /// Retain a new private archive only after the same retained builder's
    /// stopped execution, original lease and volumes were observed. This CAS
    /// preserves the original operation/stage and historical reference.
    async fn capture_stopped_builder_restart_template(
        &self,
        _snapshot: &crate::ComputeControlRecord,
        _source: &crate::BuilderControlTarget,
        _template: &crate::BuilderRestartTemplate,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Stopped builder restart template capture is unsupported".into(),
        ))
    }

    /// Claims a pending control using its exact revision and current intent.
    /// A different executor cannot take over Running merely because time passed.
    async fn claim_compute_control(
        &self,
        identity: &crate::ComputeExecutorIdentity,
        expected_revision: i64,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError>;
    async fn check_compute_executor(
        &self,
        identity: &crate::ComputeExecutorIdentity,
    ) -> Result<(), UserAppStoreError>;

    /// Persist the exact compute lease in the independent control ledger.
    async fn bind_compute_lease(
        &self,
        identity: &crate::ComputeExecutorIdentity,
        receipt: &crate::UserAppOperationLeaseReceipt,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError>;
    async fn advance_compute_control(
        &self,
        progress: &crate::ComputeControlProgress,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError>;
    /// Only a terminal record's identical receipt can be forgotten, after release.
    /// Superseded is not evidence that runtime writes ended.
    async fn forget_compute_lease(
        &self,
        identity: &crate::ComputeExecutorIdentity,
        receipt: &crate::UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError>;

    /// The superseded executor may acknowledge its own confirmed quiescence.
    /// This never authorizes further writes or promotes its outcome to success.
    async fn acknowledge_compute_drain(
        &self,
        acknowledgement: &crate::ComputeControlDrainAcknowledgement,
    ) -> Result<crate::ComputeControlRecord, UserAppStoreError>;
    /// Cursor scan includes pending/uncertain controls and terminal receipts.
    /// Mark a successful restart archive removed after runtime UID-conditional
    /// deletion. Exact record CAS; does not change lifecycle or compute intent.
    async fn mark_restart_archive_cleaned(
        &self,
        _snapshot: &crate::ComputeControlRecord,
    ) -> Result<(), UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Archive cleanup recording is unsupported".into(),
        ))
    }
    async fn scan_compute_controls(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<crate::ComputeControlRecord>, UserAppStoreError>;

    /// Checks the ordinary executor against the latest durable compute intent.
    /// Call before starting runtime mutations. This is not evidence that an
    /// already-submitted remote write has finished or may release its lease.
    async fn check_business_execution(
        &self,
        context: &UserAppExecutionContext,
    ) -> Result<(), UserAppStoreError>;

    /// Physical ownership fence lookup. A binding is immutable once committed;
    /// callers must not treat absence as free-for-adoption without CAS via
    /// [`Self::commit_resource_binding`].
    async fn get_resource_binding(
        &self,
        service_type: &crate::ServiceType,
        physical_uid: &str,
    ) -> Result<Option<crate::UserAppResourceBinding>, UserAppStoreError>;
    /// Commits the physical binding and the successful adoption outcome in one
    /// transaction — never a standalone binding write followed by an advance.
    async fn commit_resource_binding(
        &self,
        binding: &crate::UserAppResourceBinding,
        progress: &UserAppOperationProgress,
    ) -> Result<UserAppOperationRecord, UserAppStoreError>;

    /// Each page's application record and its per-scope operations must come
    /// from one statement snapshot (or one consistent transaction); pages may
    /// observe concurrent commits between them, so recovery must re-CAS instead
    /// of treating the whole scan as one global snapshot.
    async fn list_control_snapshots(
        &self,
        after_app_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppControlSnapshot>, UserAppStoreError>;

    /// Every app, including clear ones, participates in the app-ID cursor.
    /// A consistent current root/slot/operation header is sufficient; this
    /// reader never authorizes writes or manufactures full operation records.
    async fn list_wake_fence_snapshots(
        &self,
        after_app_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppWakeFenceSnapshot>, UserAppStoreError> {
        Ok(self
            .list_control_snapshots(after_app_id, limit)
            .await?
            .into_iter()
            .map(|snapshot| {
                UserAppWakeFenceSnapshot::from_confirmed_headers(
                    snapshot.application.app_id,
                    snapshot.application.state,
                    snapshot.operations.iter().map(|operation| operation.kind),
                )
            })
            .collect())
    }

    /// Creates or reads identity in one transaction; repeated calls never
    /// overwrite an existing identity or tombstone.
    async fn ensure_identity(
        &self,
        app_id: &str,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError>;
    /// Returns `Ok(None)` only when no matching row exists; parse failures and
    /// storage failures are `Err`.
    async fn get_application(
        &self,
        app_id: &str,
    ) -> Result<Option<UserAppLifecycleRecord>, UserAppStoreError>;
    /// Exclusive app_id cursor. Includes tombstones for migration/reconciliation;
    /// presentation callers must explicitly filter lifecycle state.
    async fn list_applications(
        &self,
        after_app_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppLifecycleRecord>, UserAppStoreError>;
    /// Validates lifecycle identity and metadata revision, then applies the
    /// patch atomically without clobbering concurrent changes.
    async fn patch_metadata(
        &self,
        patch: &UserAppMetadataPatch,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError>;
    /// Equivalent to `admit_with_input(request, None)`.
    async fn admit(
        &self,
        request: &UserAppAdmission,
    ) -> Result<UserAppAdmissionOutcome, UserAppStoreError>;
    /// Commits identity, request idempotency, scope conflict checks, the
    /// operation, request mapping, active slot and the private execution input
    /// in one transaction; every failure rolls back fully.
    async fn admit_with_input(
        &self,
        request: &UserAppAdmission,
        input: Option<&UserAppExecutionInput>,
    ) -> Result<UserAppAdmissionOutcome, UserAppStoreError>;
    /// Deployment credentials join the same admission transaction. First use
    /// seeds a versioned configuration; an existing configuration must match.
    /// The caller's private input and request fingerprint must cover these credentials.
    async fn admit_with_configuration(
        &self,
        request: &UserAppAdmission,
        input: &UserAppExecutionInput,
        pg: Option<&crate::StartPgCredential>,
    ) -> Result<UserAppAdmissionOutcome, UserAppStoreError> {
        if pg.is_some() {
            return Err(UserAppStoreError::InvalidOperation(
                "Atomic deployment configuration admission is unsupported".into(),
            ));
        }
        self.admit_with_input(request, Some(input)).await
    }
    /// Private configuration salvage for this exact lifecycle. Returned bytes
    /// are completed inputs, never permission to replay their old side effects.
    async fn read_retained_runtime_input(
        &self,
        _app_id: &str,
        _lifecycle_id: &str,
    ) -> Result<Option<UserAppExecutionInput>, UserAppStoreError> {
        Ok(None)
    }

    /// Available only to the executor that owns the current lifecycle operation;
    /// never exposed through public HTTP surfaces.
    async fn read_execution_input(
        &self,
        context: &UserAppExecutionContext,
    ) -> Result<UserAppExecutionInput, UserAppStoreError>;
    /// Read an interrupted executor's original private input for observation
    /// only. The full fenced snapshot and its lifecycle slot must still match.
    /// This does not reopen execution authority or authorize replaying writes.
    async fn read_recovery_execution_input(
        &self,
        _snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppExecutionInput, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Private recovery input observation is unsupported".into(),
        ))
    }
    /// 绑定操作执行 deadline（epoch ms，旁记录——不动 DeployInput；bind-once：
    /// 已存在时返回持久化值不覆盖，不同副本配置不同也不得各绑各的候选值）。
    /// 与受理原子写入（或至少在任何运行时副作用之前完成；失败 fail-closed）。
    async fn bind_operation_deadline(
        &self,
        app_id: &str,
        operation_id: &str,
        lifecycle_id: &str,
        deadline_epoch_ms: i64,
    ) -> Result<i64, UserAppStoreError>;
    /// 读取操作绑定的 deadline（None = 无记录：旧版本受理的操作，由调用方
    /// 按 created_at + absolute_budget 推导并 bind-once 落盘）。
    async fn operation_deadline(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<i64>, UserAppStoreError>;
    /// Validates executor identity and receipt ownership; must not overwrite a
    /// different owner's live credential.
    async fn bind_operation_lease(
        &self,
        context: &UserAppExecutionContext,
        receipt: &crate::UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError>;
    async fn get_operation_lease(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<crate::UserAppOperationLeaseBinding>, UserAppStoreError>;
    /// Bounded page of terminal operations whose exact mutex receipt still
    /// needs cleanup; stable cursor, bounded page size, existing filters only.
    async fn terminal_operation_leases(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<crate::UserAppOperationLeaseBinding>, UserAppStoreError>;
    /// Internal bounded recovery scan. SQL stores advance from raw identities
    /// even when an individual historical receipt cannot be decoded safely.
    async fn scan_terminal_operation_leases(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<
        crate::UserAppRecoveryScanPage<crate::UserAppOperationLeaseBinding>,
        UserAppStoreError,
    > {
        let records = self.terminal_operation_leases(after, limit).await?;
        let next_after = records
            .last()
            .map(|binding| binding.context.operation_id.clone());
        let exhausted = u64::try_from(records.len()).unwrap_or(u64::MAX) < u64::from(limit);
        Ok(crate::UserAppRecoveryScanPage {
            records,
            next_after,
            exhausted,
        })
    }
    /// Forgets a receipt only after conditional runtime release and a terminal
    /// SQL result; exact-receipt match only, never bulk cleanup by app_id.
    async fn forget_operation_lease(
        &self,
        binding: &crate::UserAppOperationLeaseBinding,
    ) -> Result<(), UserAppStoreError>;
    /// Reserves only a confirmed final checkpoint. This authorizes mutex cleanup,
    /// never replay of application writes or adoption of an unfinished executor;
    /// not a generic forced-takeover or lock-clearing entry point.
    async fn reserve_completed_operation(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError>;
    /// Revoke only the exact interrupted deletion executor. Captured targets and
    /// its physical lease remain unchanged; this grants no resource mutation.
    async fn reserve_interrupted_deletion(
        &self,
        _snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Interrupted deletion recovery is unsupported".into(),
        ))
    }
    /// Revoke a stopped-renewing hot coordinator before read-only recovery.
    /// The caller must observe the exact retained Lease as expired; the store
    /// compares the full original snapshot and binding in one transaction.
    /// This grants no runtime write or proof that an already issued write ended.
    async fn reserve_interrupted_hot(
        &self,
        _snapshot: &UserAppOperationRecord,
        _binding: &crate::UserAppOperationLeaseBinding,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Interrupted hot deployment recovery is unsupported".into(),
        ))
    }
    /// Record a bounded inspection failure without reopening execution authority.
    async fn record_deletion_recovery_problem(
        &self,
        _snapshot: &UserAppOperationRecord,
        _message: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Deletion recovery diagnostics are unsupported".into(),
        ))
    }
    /// Release the original non-lifecycle deletion slot after all captured write
    /// scopes have been retired. Never succeeds an incomplete purge or revives a
    /// DeleteApplication tombstone; exact snapshot and evidence are mandatory.
    async fn finalize_interrupted_deletion(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Interrupted deletion finalization is unsupported".into(),
        ))
    }
    /// Requeue a lifecycle deletion (`DeleteApplication`) whose captured write
    /// scopes were verified retired: reset the operation to its admitted shape
    /// (Pending / "admitted" / no executor or error) so a fresh executor can
    /// re-run the purge in the Deleting lifecycle it still owns. The checkpoint
    /// becomes the retry boundary: the identities the first execution was
    /// authorized to delete and the number of resumes performed. Never settles
    /// the operation or revives the tombstone; exact snapshot, binding and
    /// evidence are mandatory.
    async fn requeue_interrupted_deletion(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Interrupted deletion requeue is unsupported".into(),
        ))
    }
    /// Revoke a resumed lifecycle deletion whose executor was interrupted
    /// before it re-captured (`Running`, `step == "claimed"`, retry boundary as
    /// checkpoint): move it to RecoveryRequired unchanged otherwise, so its
    /// lease receipt can be released before it is requeued. Exact snapshot
    /// mandatory; grants no resource mutation.
    async fn reserve_interrupted_deletion_resume(
        &self,
        _snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Interrupted deletion resume reservation is unsupported".into(),
        ))
    }
    /// Requeue a resumed lifecycle deletion whose executor was interrupted
    /// before it re-captured (`step == "claimed"`, retry boundary as
    /// checkpoint). That execution dispatched no write; an earlier one may
    /// have, so the claim is never settled as Failed. The boundary is kept and
    /// one more resume is counted; exact snapshot, binding and evidence are
    /// mandatory.
    async fn requeue_uncaptured_resume_deletion(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Uncaptured deletion resume requeue is unsupported".into(),
        ))
    }
    /// Close a lifecycle deletion whose automatic resumes are exhausted or
    /// blocked, after every writer was verified quiescent: Failed with `reason`,
    /// tombstone withdrawn to Active and the slot freed, so the owner can issue
    /// a new deletion. Refuses an operation that may still be requeued; exact
    /// snapshot and evidence are mandatory.
    async fn abandon_interrupted_deletion(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
        _reason: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Interrupted deletion abandonment is unsupported".into(),
        ))
    }
    /// Settle a claimed deletion that ended before recording its capture
    /// checkpoint (`step == "claimed"`, null checkpoint): no runtime write was
    /// authorized, so once the original holder is confirmed dead the claim is
    /// closed as Failed and its slot freed. The lease observation the caller
    /// probed (`lease_binding`: the exact binding, or null) must still hold
    /// inside the transaction. Never succeeds a deletion; exact snapshot and
    /// holding context are mandatory.
    async fn settle_unstarted_deletion(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Unstarted deletion settlement is unsupported".into(),
        ))
    }
    /// Finalize an uncertain password operation after identity-bound remote
    /// receipt verification (and TCP verification for Verified). Exact snapshot
    /// CAS, original lease and physical target are mandatory. Does not release
    /// the physical lease; terminal receipt cleanup remains separately fenced.
    async fn finalize_password_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &crate::DatabasePasswordEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let _ = (snapshot, evidence);
        Err(UserAppStoreError::InvalidOperation(
            "Password recovery is unsupported by this store".into(),
        ))
    }
    /// Finalize an uncertain explicit deployment password write after
    /// identity-bound remote receipt verification. The deployment operation
    /// itself did not record completion, so both outcomes are terminal Failed
    /// with the receipt result kept in its checkpoint; exact snapshot CAS, the
    /// original lease and physical target are mandatory.
    async fn finalize_deploy_pg_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &crate::ExplicitDeploymentPasswordEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let _ = (snapshot, evidence);
        Err(UserAppStoreError::InvalidOperation(
            "Deployment password recovery is unsupported by this store".into(),
        ))
    }
    /// Persist positive, identity-bound management readiness after an uncertain
    /// preparation. Exact snapshot CAS and the original lease are required;
    /// this does not release its slot or authorize another physical startup.
    async fn confirm_database_preparation_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &crate::DatabasePreparationEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let _ = (snapshot, evidence);
        Err(UserAppStoreError::InvalidOperation(
            "Database preparation recovery is unsupported by this store".into(),
        ))
    }
    /// Close a timed-out creation after the original runtime call returned an
    /// explicit rejection and released its lease. Never inferred from age or
    /// error text. Requires the original executor and complete snapshot CAS.
    async fn finalize_builder_creation_rejection(
        &self,
        snapshot: &UserAppOperationRecord,
        rejection: &crate::RuntimeRequestRejection,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let _ = (snapshot, rejection);
        Err(UserAppStoreError::InvalidOperation(
            "Builder rejection recovery is unsupported by this store".into(),
        ))
    }
    /// The original runtime has acknowledged cancellation at a write-free
    /// boundary and released its lease. Keep cancellation history, close only
    /// the original timed-out creation and its own slot via full snapshot CAS.
    /// Close only an acknowledged wake's read-only recovery phase using a full
    /// record CAS. Never authorizes another runtime write or releases a lease.
    /// Settle a fenced (RecoveryRequired) operation as Failed with the
    /// scanner's observation evidence. Pure bookkeeping: frees the admission
    /// slot, never grants runtime work. Full-snapshot CAS; identity, revision
    /// and state validated inside. `release_note` 归类收束依据（如
    /// "holder expired, outcome unverifiable"），拼入 error_message 留痕。
    async fn settle_fenced_operation(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &serde_json::Value,
        release_note: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError>;

    /// Settle a stale `Running` EnsureBuilder as Failed with the scanner's
    /// runtime-authority observation evidence (dead executor, no persisted
    /// receipt/binding, confirmation window elapsed). Narrow gate: kind
    /// EnsureBuilder + state Running + recorded executor + full snapshot CAS.
    /// Pure bookkeeping: frees the admission slot, never grants runtime work
    /// and never fabricates Succeeded. Same honesty rules as
    /// [`Self::settle_fenced_operation`].
    async fn settle_stale_running_builder(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
        _release_note: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Stale Running builder settlement is unsupported by this store".into(),
        ))
    }

    /// Settle a `Running` operation whose executor is provably gone as Failed.
    ///
    /// 调用方必须已取得持有者死亡的证明并放入 `evidence`（K8s/Docker 原生租约
    /// 已过期/释放/被接管，或已认领却没有任何租约回执且超过收束宽限）。
    /// 网关：任意 kind、状态 `Running`、有记录的 executor、全快照 CAS；
    /// `domain::advance` 的转移校验仍然兜底——不允许终态失败的进度会被拒绝。
    /// 纯记账：原子释放受理槽位，不授予任何运行时写权限，绝不伪造 Succeeded。
    async fn settle_orphaned_running_operation(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
        _release_note: &str,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Orphaned running operation settlement is unsupported by this store".into(),
        ))
    }

    /// Persist the exact original operation lease observed by the stale builder
    /// settler without granting business authority. A successor compute control
    /// may already have revoked the executor's write authority (its
    /// `interrupted_operations` lists this operation), so the ordinary binding
    /// path refuses; this recovery-only binding keeps the native receipt
    /// discoverable for the terminal lease scanner's exact cleanup.
    async fn bind_recovery_operation_lease(
        &self,
        _snapshot: &UserAppOperationRecord,
        _receipt: &crate::UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Recovery operation lease binding is unsupported by this store".into(),
        ))
    }

    /// Persist the exact native lease receipt the fence settler observed for a
    /// fenced (RecoveryRequired) creation-stage EnsureBuilder, before that
    /// record is settled. The ordinary binding path only serves `Running`
    /// records, and without a row the terminal lease scanner cannot retry the
    /// release after a crash between settlement and cleanup. Bookkeeping only:
    /// it grants no write authority and never replaces a different binding.
    async fn bind_fenced_operation_lease(
        &self,
        _snapshot: &UserAppOperationRecord,
        _receipt: &crate::UserAppOperationLeaseReceipt,
    ) -> Result<(), UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Fenced operation lease binding is unsupported by this store".into(),
        ))
    }

    async fn finalize_observed_wake(
        &self,
        _snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Wake observation recovery is unsupported".into(),
        ))
    }

    /// Close a legacy wake's recovery phase. For records predating the
    /// `start_write_acknowledged` checkpoint: the caller must have verified
    /// the operation-bound runtime start receipt first and passes the audit
    /// evidence here; it is persisted with the same honest Failed finalization.
    async fn finalize_legacy_observed_wake(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Legacy wake observation recovery is unsupported".into(),
        ))
    }

    /// Close an observed terminal hot failure by full snapshot CAS. The caller
    /// must still conditionally release the original physical lease receipt.
    async fn finalize_observed_hot_failure(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &crate::HotDeploymentFailureEvidence,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Hot failure recovery is unsupported".into(),
        ))
    }

    /// Close an observed hot-deployment SUCCESS: the original owner reported a
    /// terminal Running outcome for exactly this operation, or the converged
    /// environment matches the persisted target. Caller-side evidence checks
    /// precede this CAS; it never grants another runtime write.
    async fn finalize_observed_hot_success(
        &self,
        _snapshot: &UserAppOperationRecord,
        _evidence: &serde_json::Value,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Hot success recovery is unsupported".into(),
        ))
    }

    async fn finalize_builder_creation_cancellation(
        &self,
        snapshot: &UserAppOperationRecord,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let _ = snapshot;
        Err(UserAppStoreError::InvalidOperation(
            "Builder cancellation recovery is unsupported".into(),
        ))
    }
    /// Save a late builder response, or promote its existing witness after
    /// management readiness is observed. Exact snapshot CAS; neither phase
    /// publishes success nor releases the operation slot.
    async fn confirm_builder_creation_recovery(
        &self,
        snapshot: &UserAppOperationRecord,
        evidence: &crate::BuilderCreationEvidence,
        management_ready: bool,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        let _ = (snapshot, evidence, management_ready);
        Err(UserAppStoreError::InvalidOperation(
            "Builder creation recovery is unsupported by this store".into(),
        ))
    }
    /// Validates app/lifecycle/operation/executor/revision and the correct scope
    /// slot, then advances record and slot atomically; only ever releases the
    /// current operation's own slot.
    async fn advance(
        &self,
        progress: &UserAppOperationProgress,
    ) -> Result<UserAppOperationRecord, UserAppStoreError>;
    /// Claim an operation and bind the caller's physical lease receipt in the
    /// same transaction, so a claimed operation is never observable without the
    /// receipt that later proves its holder dead. Only a claim to `Running` by
    /// `progress.executor_id` is accepted; any failure rolls back both writes.
    async fn claim_with_lease(
        &self,
        _progress: &UserAppOperationProgress,
        _receipt: &crate::UserAppOperationLeaseReceipt,
    ) -> Result<UserAppOperationRecord, UserAppStoreError> {
        Err(UserAppStoreError::InvalidOperation(
            "Lease-bound claim is unsupported".into(),
        ))
    }
    /// Resolve an admitted caller token, including tokens joined to an operation.
    async fn get_operation_by_request(
        &self,
        app_id: &str,
        request_id: &str,
    ) -> Result<Option<UserAppOperationRecord>, UserAppStoreError>;
    async fn get_operation(
        &self,
        app_id: &str,
        operation_id: &str,
    ) -> Result<Option<UserAppOperationRecord>, UserAppStoreError>;
    /// Actual persisted progress time for this exact ordinary revision.
    /// Unknown freshness never authorizes a retry of an application write.
    async fn get_operation_updated_at(
        &self,
        _app_id: &str,
        _operation_id: &str,
        _expected_revision: i64,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, UserAppStoreError> {
        Ok(None)
    }
    /// Stable cursor, bounded page size, existing filters only — must not
    /// degenerate into an unbounded full-table load.
    async fn unfinished_operations(
        &self,
        after_operation_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<UserAppOperationRecord>, UserAppStoreError>;
    /// Decode failures stay scoped to their original row; callers must use
    /// next_after/exhausted rather than treating an empty valid page as EOF.
    async fn scan_unfinished_operations(
        &self,
        after_operation_id: Option<&str>,
        limit: u32,
    ) -> Result<crate::UserAppRecoveryScanPage<UserAppOperationRecord>, UserAppStoreError> {
        let records = self
            .unfinished_operations(after_operation_id, limit)
            .await?;
        let next_after = records.last().map(|record| record.operation_id.clone());
        let exhausted = u64::try_from(records.len()).unwrap_or(u64::MAX) < u64::from(limit);
        Ok(crate::UserAppRecoveryScanPage {
            records,
            next_after,
            exhausted,
        })
    }
    /// Creates a new lifecycle generation atomically against the expected old
    /// lifecycle and request id; repeated requests keep the existing idempotency.
    async fn recreate(
        &self,
        app_id: &str,
        expected_lifecycle_id: &str,
        request_id: &str,
    ) -> Result<UserAppLifecycleRecord, UserAppStoreError>;
}

/// A runtime operation lease is occupied. This is distinct from a resource CAS
/// conflict. A missing operation_id denotes a legacy/unidentified lease and is
/// never sufficient evidence to join, release, or replay the operation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, thiserror::Error)]
#[error(
    "Application operation in progress: {resource_name} (app={app_id}, operation={operation_id:?})"
)]
pub struct UserAppOperationInProgress {
    pub app_id: String,
    /// Resource family. Wire values are web-agent-runner (WebAgentRunner),
    /// computer-agent-runner (ComputerAgentRunner), user-app (Userapp), and
    /// user-app-builder (UserappBuilder); application leases use the last two only.
    pub service_type: crate::ServiceType,
    pub resource_name: String,
    pub operation_id: Option<String>,
}

/// Public operation projection. Executor identities and internal recovery
/// checkpoints are intentionally excluded from the HTTP contract.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserAppOperationView {
    pub operation_id: String,
    pub app_id: String,
    pub lifecycle_id: String,
    pub request_id: Option<String>,
    /// Operation kind: EnsureBuilder, AdoptBuilder, AdoptApplication,
    /// StopBuilder, RestartBuilder, Create, StartDeployment, RestartDeployment,
    /// Update, Start, Restart, Stop, SetRecyclePolicy, HotDeploy, DeleteCompute,
    /// PurgeResources, DestroyDevStorage, DestroyProdStorage, ClearDevStorage,
    /// ClearProdStorage, ResetDevDatabasePassword, ResetProdDatabasePassword,
    /// PrepareProdDatabase, or DeleteApplication.
    pub kind: UserAppOperationKind,
    /// Resource scope this operation occupies: Dev (builder), Prod (production
    /// runtime) or Application (both environments plus shared authority).
    pub scope: UserAppOperationScope,
    /// Operation state: Pending is unclaimed; Running has an executor;
    /// WaitingRetry awaits a safe retry; RecoveryRequired needs outcome verification;
    /// Succeeded confirms completion; Failed is a terminal failure.
    pub state: UserAppOperationState,
    pub revision: i64,
    pub step: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}
impl From<UserAppOperationRecord> for UserAppOperationView {
    fn from(record: UserAppOperationRecord) -> Self {
        Self {
            operation_id: record.operation_id,
            app_id: record.app_id,
            lifecycle_id: record.lifecycle_id,
            request_id: record.request_id,
            kind: record.kind,
            scope: record.scope,
            state: record.state,
            revision: record.revision,
            step: record.step,
            error_code: record.error_code,
            error_message: record.error_message,
            created_at: record.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, garde::Validate)]
pub struct UserAppRetryRequest {
    #[garde(length(min = 1, max = 128))]
    pub lifecycle_id: String,
    #[garde(range(min = 1))]
    pub expected_revision: i64,
    /// 调用方已人工核对数据库写入的结果未知记录，确认可以释放围栏。
    /// 包内 SQL 必须显式确认；库表对齐在自动观察不可用时使用。
    /// 无论真假，重试都不会重放写入。
    #[serde(default)]
    #[garde(skip)]
    pub accept_unknown_database_write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, garde::Validate)]
pub struct UserAppRecreateRequest {
    #[garde(length(min = 1, max = 128))]
    pub expected_lifecycle_id: String,
    #[garde(length(min = 1, max = 128))]
    pub request_id: String,
}

/// Opaque internal input. Intentionally has no Serialize/ToSchema implementation;
/// neither operation queries nor diagnostics may expose credentials it contains.
#[derive(Clone)]
pub struct UserAppExecutionInput(String);
impl std::fmt::Debug for UserAppExecutionInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UserAppExecutionInput([REDACTED])")
    }
}
impl UserAppExecutionInput {
    pub fn new(encoded: String) -> Self {
        Self(encoded)
    }
    pub fn encoded(&self) -> &str {
        &self.0
    }
    pub fn digest(&self) -> String {
        use sha2::Digest as _;
        sha2::Sha256::digest(self.0.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

#[cfg(test)]
mod operation_scope_tests {
    use super::{
        UserAppOperationBlocker, UserAppOperationKind as Kind, UserAppOperationScope as Scope,
        UserAppOperationState as State,
    };

    const DEV: [Kind; 6] = [
        Kind::EnsureBuilder,
        Kind::AdoptBuilder,
        Kind::StopBuilder,
        Kind::RestartBuilder,
        Kind::DestroyDevStorage,
        Kind::ClearDevStorage,
    ];
    const PROD: [Kind; 12] = [
        Kind::Create,
        Kind::Update,
        Kind::StartDeployment,
        Kind::RestartDeployment,
        Kind::Start,
        Kind::Restart,
        Kind::Stop,
        Kind::SetRecyclePolicy,
        Kind::HotDeploy,
        Kind::DeleteCompute,
        Kind::DestroyProdStorage,
        Kind::ClearProdStorage,
    ];
    const APPLICATION: [Kind; 2] = [Kind::PurgeResources, Kind::DeleteApplication];

    #[test]
    fn every_kind_maps_to_the_audited_resource_scope() {
        for kind in DEV {
            assert_eq!(kind.scope(), Scope::Dev, "{kind:?}");
        }
        for kind in PROD {
            assert_eq!(kind.scope(), Scope::Prod, "{kind:?}");
        }
        for kind in APPLICATION {
            assert_eq!(kind.scope(), Scope::Application, "{kind:?}");
        }
        let total = DEV.len() + PROD.len() + APPLICATION.len();
        assert_eq!(total, 20, "scope matrix must stay exhaustive");
    }

    #[test]
    fn affects_builder_delegates_to_dev_scope() {
        for kind in DEV {
            assert!(kind.affects_builder(), "{kind:?}");
        }
        for kind in PROD.iter().chain(APPLICATION.iter()) {
            assert!(!kind.affects_builder(), "{kind:?}");
        }
    }

    #[test]
    fn scope_slot_keys_use_fixed_vocabulary() {
        assert_eq!(Scope::Dev.slot_key(), "dev");
        assert_eq!(Scope::Prod.slot_key(), "prod");
        assert_eq!(Scope::Application.slot_key(), "application");
    }

    #[test]
    fn blocker_display_keeps_operation_id_and_english_detail() {
        let blocker = UserAppOperationBlocker {
            scope: Scope::Prod,
            operation_id: "op-42".into(),
            kind: Kind::Start,
            state: State::RecoveryRequired,
            step: "claimed".into(),
        };
        let text = blocker.to_string();
        assert!(text.contains("op-42"), "{text}");
        assert!(text.contains("Prod"), "{text}");
        assert!(text.contains("kind=Start"), "{text}");
        assert!(text.contains("state=RecoveryRequired"), "{text}");
        assert!(text.contains("step=claimed"), "{text}");
    }
}

/// Kani proof for the complete finite operation-state/executor claim matrix.
#[cfg(kani)]
mod kani_progress_claim_proofs {
    use super::{
        UserAppOperationState as State, UserAppProgressClaim, authorize_userapp_progress_claim,
    };

    #[kani::proof]
    fn progress_claim_matches_state_contract() {
        let current: State = kani::any();
        let progress: State = kani::any();
        let executor_matches: bool = kani::any();

        let can_acquire =
            matches!(current, State::Pending | State::WaitingRetry) && progress == State::Running;
        let can_retain = current == State::Running && executor_matches;

        match authorize_userapp_progress_claim(current, progress, executor_matches) {
            Some(UserAppProgressClaim::AcquireExecutor) => {
                assert!(can_acquire);
            }
            Some(UserAppProgressClaim::RetainExecutor) => {
                assert!(can_retain);
            }
            None => {
                assert!(!can_acquire && !can_retain);
            }
        }
    }
}

/// Kani proof for every pair in the finite dev/prod/application conflict matrix.
#[cfg(kani)]
mod kani_scope_conflict_proofs {
    use super::{UserAppOperationScope as Scope, userapp_scope_blocks_request};

    #[kani::proof]
    fn scope_conflicts_match_contract_and_are_symmetric() {
        let requested: Scope = kani::any();
        let blocker: Scope = kani::any();

        let expected = requested == Scope::Application
            || blocker == Scope::Application
            || requested == blocker;
        assert_eq!(userapp_scope_blocks_request(requested, blocker), expected);
        assert_eq!(
            userapp_scope_blocks_request(requested, blocker),
            userapp_scope_blocks_request(blocker, requested)
        );
    }
}
