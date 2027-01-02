mod agent;
mod computer_registration_error;
pub use computer_registration_error::{
    ComputerOwnerMismatch, ContainerWorkloadReplaced, computer_registration_app_error,
};
mod agent_registration;
pub use agent_registration::{
    AgentRegistrationChange, AgentWorkspaceIdentity, VerifiedAgentReplacement,
};
pub mod app_cli_evt;
pub mod archive_links;
pub mod file_entry_policy;
pub mod mcp_env;
pub use app_cli_evt::{
    APP_CLI_EVT_PREFIX, AppCliEvtDecodeError, AppCliFailedService, AppCliOrchestrationEvent,
};
mod container;
mod model;
mod runtime_config;
mod userapp;
pub use model::{ApiBody, OperationInProgressData, OperationOutcomeUnknown};
mod session_hint;
pub use session_hint::SessionHint;

// 容器域类型（高内聚收拢于 container/ 模块）—— 条目/查找/清理/统计 + 服务与隔离枚举
pub use container::{
    AppRuntimeIpResolver, ContainerEntry, ContainerLookup, ContainerUserRefresh, IdleContainerInfo,
    IsolationType, IsolationTypeError, MissingIdentifier, ProjectScope, ServiceType,
    ServiceTypeError, StorageStats, container_identity_from_name, get_enabled_service_types,
    get_supported_service_types,
};

// project/session/container 映射存储契约（内存与 PG 双后端统一接口）
pub mod project_store;
pub use project_store::{AgentStatusObservation, ProjectStore};
pub mod userapp_agent;
pub use userapp_agent::{UserAppAgentBinding, UserAppAgentSession};

// Userapp 域（高内聚收拢于 userapp/ 模块）—— 活动追踪/唤醒 + 业务元数据 + build 进度事件 + 开发资源回收契约
pub use pg_command::{
    PG_COMMAND_MAX_TIMEOUT_SECS, PgCommand, create_database_sql, database_exists_sql,
};
pub use pg_command_http::{
    PgHttpChannel, pg_command_diagnostic, unsupported_pg_channel, wait_entry_ready,
};
pub use userapp::activity::{
    ActivityPersistence, ActivityRow, AppAccessTracker, AppWakeControl, RemoteWakeState,
    WakeFailure, WakeOutcome, WakeSetback, running_workload_present,
};
pub use userapp::app_files::{
    UserappAppFilesEntry, UserappAppFilesListResult, UserappAppFilesUploadResult,
};
pub use userapp::app_stage::{UserappStage, invalid_app_stage_error};
pub use userapp::build_event::BuildProgressEvent;
pub use userapp::business_readiness::{
    BUSINESS_READINESS_CAPABILITY, PINGAP_ETYPE_ORIGIN_CONTRACT, PINGAP_STANDBY_ETYPE,
    UserAppBusinessReadiness, UserAppContainerOperation, UserAppContainerReadiness,
    UserAppContainerStatus, UserAppNoComputeState, UserAppProxyReadiness, UserAppReadinessChannel,
    UserAppReadinessObservation, UserAppReadinessPhysical, UserAppReadinessReader,
    UserAppReadinessReason, UserAppReadinessResponse, UserAppReadinessStatus,
    UserAppServiceFailure, UserAppServiceReadiness, X_PINGAP_ETYPE_HEADER,
};
pub use userapp::db_admin::{
    DbAdminError, DbUserUpsertOutcome, StartPgCredential, UserappDbCreateDatabaseRequest,
    UserappDbPasswordRecoveryRequest, UserappDbPasswordRecoveryResponse,
    UserappDbResetPasswordRequest, UserappDeployPgRecoveryRequest, UserappDeployPgRecoveryResponse,
    create_pg_database, upsert_pg_user,
};
pub use userapp::db_align::{
    AlignCredentialsOutcome, AlignCredentialsRequest, AlignError, CommandOutcome,
    CredentialMutationEvidence, PgCommandDiagnostic, PgCommandError, PgCommandEvidence,
    PgCommandMode, PgCommandRunner, align_pg_credentials, align_pg_credentials_with_admin,
};
pub use userapp::db_password::*;
pub use userapp::dbx_readiness::{
    DbxComputeFact, DbxReadinessObservation, DbxReadinessProber, DbxReadinessReason,
    DbxReadinessResponse, DbxReadinessStatus,
};
pub use userapp::deletion_resume::{
    ERR_DELETION_RESUME_EXHAUSTED, USERAPP_DELETION_RESUME_LIMIT, UserAppDeletionResume,
};
pub use userapp::dev_cleanup::{
    BuilderCollaboratorDeletionReceipt, BuilderDeletionSnapshot, BuilderRegistryIdentity,
    DeletionInspection, UserappDevCleanup, UserappDevDeletion, UserappDevDeletionReceipt,
    captured_builder_deletion_for_execution,
};
pub use userapp::dev_locator::{
    DevBuilderInstance, DevEnsureError, UserappDevEnsure, UserappDevLocator,
};
pub use userapp::forward_contract::{
    APP_ID_HEADER, APP_STAGE_DEV, APP_STAGE_HEADER, APP_STAGE_PROD, ComputerServiceKind,
    RESOURCE_CPU_HEADER, RESOURCE_MEMORY_HEADER, RESOURCE_STORAGE_HEADER, RESOURCE_SWAP_HEADER,
    SERVICE_TYPE_HEADER, SERVICE_TYPE_NORMAL_PROJECT, SERVICE_TYPE_PAGE_APP,
    SERVICE_TYPE_TASK_AGENT, SERVICE_TYPE_USERAPP, USER_ID_HEADER, WORKSPACE_PATH_HEADER,
    WORKSPACE_TYPE_HEADER, is_computer_domain_service_type_value, is_userapp_service_type_value,
    normalize_computer_service_type, parse_resource_limit_headers,
};
pub use userapp::http_credentials::{FileServerCredentialsProvider, FileServerRequestCredentials};
pub use userapp::metadata::AppMetadataRecord;
pub use userapp::proxy_control::{
    OFFICIAL_PROXY_RESTART_CAPABILITY, ProxyConfirmation, ProxyConfirmationContract, ProxyPhase,
    ProxyReloadOperation, ProxyReloadState,
};
pub use userapp::run_credentials::{SourceRunCredentialError, resolve_source_run_pg};
pub use userapp::runtime_configuration::*;
pub use userapp::runtime_control::{
    ArtifactInput, DesiredState, ERR_INTERRUPTED_OWNER_EXIT, ERR_OPERATION_ID_CONFLICT,
    ERR_PROTOCOL_UNSUPPORTED, ERR_RECOVERY_REQUIRED, ERR_REVISION_MISMATCH,
    ERR_RUNTIME_INSTANCE_MISMATCH, ERR_STOP_PENDING, ERR_WORKSPACE_MISMATCH, ObservedHealth,
    OperationRunConfig, RUNTIME_CONTROL_PROTOCOL_VERSION, RunProfileInput, RuntimeEventRecord,
    RuntimeFailureDetail, RuntimeIdentityView, RuntimeMigrationRecoveryState,
    RuntimeOperationAccepted, RuntimeOperationKind, RuntimeOperationRequest, RuntimeOperationState,
    RuntimeOperationView, RuntimeRecoveryView, RuntimeStatusView, runtime_request_digest,
    validate_runtime_operation_request,
};

// 灵活的字符串反序列化器（支持 JSON 字符串和数字）
pub mod flexible_string;
pub mod log_brief;
pub mod version_util;

// i18n 国际化模块 — 重导出自 shared_types_i18n（过渡期兼容）
pub use shared_types_i18n::{
    DEFAULT_LOCALE, SUPPORTED_LOCALES, get_locale, i18n, parse_accept_language, set_locale, t,
    t_default,
};

pub mod request_locale;
pub use request_locale::{current_request_locale, from_headers, scope_request_locale};

// Custom Page（WebAgentRunner 开发阶段 Vite 预览）协调契约——身份/状态机/存储与协调
// trait/HTTP 兼容信封；kube-free、storage-free，后端由 rcoder-storage(PG) 与
// preview-coordinator(进程内) 提供。
pub mod preview;
pub use preview::{
    AcceptStartInput, AcceptStartOutcome, ActivityFlushEntry, ExecutorLogChunk, ExecutorLogLine,
    ExecutorStartTicket, ExecutorStopOutcome, ExecutorVerifyReport, PREVIEW_PORT_MAX,
    PREVIEW_PORT_MIN, PREVIEW_PORT_RESERVED_MAX, PREVIEW_PORT_RESERVED_MIN, PreviewCoordination,
    PreviewCoordinationError, PreviewExecutor, PreviewExecutorError, PreviewForwardCheck,
    PreviewHostIdentity, PreviewInstanceRecord, PreviewInstanceState, PreviewKeepAliveEnvelope,
    PreviewKeepAliveRequest, PreviewKeyInput, PreviewLifecycleStore, PreviewListEntry,
    PreviewOperationKind, PreviewOperationRecord, PreviewOperationState, PreviewProjectIdentity,
    PreviewRecoveryEvidence, PreviewRestartEnvelope, PreviewRestartRequest, PreviewRouteResolution,
    PreviewStartEnvelope, PreviewStartPortRetry, PreviewStartRequest, PreviewStopEnvelope,
    PreviewStopRequest, PreviewStoreError, is_preview_port, preview_key,
};
pub use preview::{PreviewPortAllocation, PreviewPortPoolStatus};

// HTTP 请求提取器模块（支持 JSON body 和 Query string 两种参数方式）
pub mod i18n_extractors;
pub use i18n_extractors::I18nJsonOrQuery;

// API Key 验证器模块
pub mod api_key_validator;
pub use api_key_validator::{ApiKeyAuthConfig, ApiKeyAuthError, ApiKeyValidator};

pub mod permission_types;
pub mod pg_command;
pub mod pg_command_http;
pub mod pg_schema;
pub mod pg_utils;
pub mod shell;
pub use permission_types::{
    PermissionResolveRequest, ResolvePermissionHttpRequest, ResolvePermissionRequestDto,
    ResolvePermissionResponseDto,
};
pub use pg_schema::http::{
    DEFAULT_SCHEMA_SNAPSHOT_MAX_BYTES, ExecutedStatement, SchemaDiffOptions, SchemaVerification,
    SnapshotExportSource, SnapshotSource, StatementFailure, UserappDbSchemaApplyRequest,
    UserappDbSchemaApplyResponse, UserappDbSchemaDiffRequest, UserappDbSchemaDiffResponse,
    UserappDbSchemaExportRequest, UserappDbSchemaExportResponse,
};
pub use pg_schema::model::{IgnoredStatement, QualifiedName, SchemaModel};
pub use pg_schema::plan::{ChangeKind, DiffSummary, ObjectKind, Risk, SchemaChange, SchemaPlan};
pub use pg_schema::sql_filter::{DroppedStatement, SqlFilterPlan, UnknownStatement};
pub use pg_schema::sync::{
    SchemaSyncOptions, SchemaSyncReport, SchemaSyncSkipped, SchemaSyncStage,
};

// 常量定义模块
pub mod constants;
// 工作区路径常量 (单一事实源, 所有 crate 共用: rcoder/docker_manager/agent_runner)
pub mod paths;

/// deploy-host Reach 寻址模式解析（env > config > auto 检测；
/// ReachSetting 不门控——config 面无 feature 也要可反序列化）
pub mod deploy_host_reach;
/// deploy-host published-port 注册表（宿主机形态寻址单一事实源；feature 门控）
#[cfg(feature = "deploy-host")]
pub mod published;
pub mod storage_contents;
pub use app_resource_deletion::{UserAppStorageClear, UserAppStorageClearTarget};
pub use constants::*;

// 错误码定义模块 — 重导出自 shared_types_i18n（过渡期兼容）
pub use shared_types_i18n::{
    ERR_AGENT_BUSY, ERR_AGENT_CONTAINER_UNAVAILABLE, ERR_AGENT_ERROR,
    ERR_AGENT_MGMT_ALREADY_INSTALLED, ERR_AGENT_MGMT_ARCHIVE_BOMB, ERR_AGENT_MGMT_BINARY_TOO_LARGE,
    ERR_AGENT_MGMT_BUILTIN_PROTECTED, ERR_AGENT_MGMT_CHECK_FAILED,
    ERR_AGENT_MGMT_CHECKSUM_MISMATCH, ERR_AGENT_MGMT_COMMAND_TIMEOUT, ERR_AGENT_MGMT_DISK_FULL,
    ERR_AGENT_MGMT_INSTALL_CANCELLED, ERR_AGENT_MGMT_INSTALL_FAILED, ERR_AGENT_MGMT_INVALID_CHUNK,
    ERR_AGENT_MGMT_INVALID_MANIFEST, ERR_AGENT_MGMT_INVALID_VERSION, ERR_AGENT_MGMT_NOT_FOUND,
    ERR_AGENT_MGMT_PATH_TRAVERSAL, ERR_AGENT_MGMT_PERMISSION_DENIED,
    ERR_AGENT_MGMT_PLATFORM_NOT_FOUND, ERR_AGENT_MGMT_STREAM_TRUNCATED,
    ERR_AGENT_MGMT_UNINSTALL_FAILED, ERR_AGENT_MGMT_UNKNOWN_AGENT, ERR_AGENT_MGMT_UNSUPPORTED_TYPE,
    ERR_AGENT_NOT_FOUND, ERR_AGENT_RUNNER_UNAVAILABLE, ERR_API_KEY_AUTH_FAILED,
    ERR_APP_ALREADY_EXISTS, ERR_APP_NOT_FOUND, ERR_BACKEND_ERROR, ERR_CANCEL_FAILED,
    ERR_COMPUTER_OWNER_CONFLICT, ERR_CONFLICT, ERR_CONTAINER_ADDRESS_NOT_READY,
    ERR_CONTAINER_CREATE_FAILED, ERR_CONTAINER_ERROR, ERR_CONTAINER_EXEC_FAILED,
    ERR_CONTAINER_NOT_FOUND, ERR_CONTAINER_START_FAILED, ERR_CONTAINER_STOP_FAILED,
    ERR_DATABASE_COMMAND_FAILED, ERR_DATABASE_NOT_READY, ERR_DEV_NOT_RUNNING, ERR_FILE_NOT_FOUND,
    ERR_GRPC_ADDR_ERROR, ERR_GRPC_ERROR, ERR_HTTP_FALLBACK_FAILED, ERR_IMAGE_PULL_FAILED,
    ERR_INTERNAL_SERVER_ERROR, ERR_INVALID_PARAMS, ERR_INVALID_RESOURCE_LIMITS, ERR_INVALID_STATE,
    ERR_MODEL_UNAVAILABLE, ERR_NOT_FOUND, ERR_OPERATION_IN_PROGRESS, ERR_OPERATION_NOT_SUPPORTED,
    ERR_OPERATION_OUTCOME_UNKNOWN, ERR_PERMISSION_EXPIRED, ERR_PERMISSION_NOT_FOUND,
    ERR_PERMISSION_RESOLVE_FAILED, ERR_PG_SCHEMA_APPLY_FAILED, ERR_PG_SCHEMA_DOWNLOAD_FAILED,
    ERR_PG_SCHEMA_SNAPSHOT_INVALID, ERR_PROJECT_NOT_FOUND, ERR_PROXY_DISABLED,
    ERR_PROXY_SERVICE_UNAVAILABLE, ERR_RESOURCE_EXHAUSTED, ERR_RESUME_FAILED, ERR_RETRY_EXHAUSTED,
    ERR_RUNTIME_ABSENT, ERR_RUNTIME_CONFIGURATION, ERR_RUNTIME_TIMEOUT, ERR_RUNTIME_UNAVAILABLE,
    ERR_SERVICE_UNAVAILABLE, ERR_SESSION_NOT_FOUND, ERR_STOP_FAILED, ERR_TOO_MANY_REQUESTS,
    ERR_UNKNOWN, ERR_USERAPP_WAIT_TIMEOUT, ERR_USERAPP_WAKE_FAILED, ERR_VALIDATION,
    ERR_WORKSPACE_ERROR, SUCCESS, error_codes, get_error_description, get_error_hint,
    get_error_message, get_i18n_message, get_i18n_message_default,
    get_operation_in_progress_message,
};

// Validation 模块
pub mod data_plane_decision;
pub mod legacy_workspace;
pub mod migration_gate;
pub mod reconcile;
pub use reconcile::*;
pub mod sandbox;
pub mod validation;
pub use validation::{
    ABSOLUTE_DIR_MAX_LEN, AGENT_WORK_DIR_MAX_SEGMENTS, FILE_WAKE_PROJECT_PREFIX, IDENTIFIER_RE,
    INTERNAL_WAKE_PROJECT_PREFIX, INTERNAL_WAKE_RECORD_PREFIX, MIGRATION_USER_ID_MAX_LEN,
    USERAPP_APP_ID_MAX_LEN, file_wake_project_id, garde_err_to_app_error, internal_wake_project_id,
    internal_wake_record_marker, is_absolute_path_like, is_internal_wake_key,
    normalize_absolute_dir, validate_agent_work_dir, validate_agent_work_dir_for_service,
    validate_identifier, validate_migration_user_id,
};

pub use userapp::builder_instance::legacy_composite_app_segment;
pub use userapp::builder_instance::validate_builder_app_id;

// Userapp 日志域契约（rcoder ↔ app-cli 单一事实源；OpenAPI schema 同源派生）
pub mod app_cli_logs;
pub use app_cli_logs::{
    APP_CLI_ADMIN_PORT, LogQueryRequest, LogQueryResponse, LogRecord, LogSelector, LogSourceInfo,
    MAX_CURSOR_BYTES, MAX_KEYWORD_BYTES, MAX_SERVICES, MAX_SOURCES, MAX_TAIL_PER_SOURCE,
    SourceError,
};

// app-cli 部署相位契约（rcoder ↔ app-cli 单一事实源；deploy/status wire 枚举）
pub mod app_cli_deploy;
pub mod app_resource_deletion;
pub mod runtime_request_failure;
pub use app_resource_deletion::{
    AppDeletionSnapshot, AppFileMutationMarker, AppOperationLease, AppPreparationFailure,
    AppResourceIdentity, AppResourceKind, AppRestartTemplate, TRAFFIC_WAKE_WRITE_STEP,
    USERAPP_DOCKER_APP_ID_LABEL, UserAppDeletionCheckpoint, UserAppDeletionStage,
    UserAppMutationTarget, UserAppStorageDestruction, UserAppStorageResizeTarget,
};
pub use runtime_request_failure::RuntimeRequestRejection;

pub use app_cli_deploy::{
    APP_CLI_UNIFIED_DEPLOY_PROTOCOL, APP_DEPLOY_GENERATION_ID, APP_DEPLOY_OPERATION_ID,
    AppCliDeployPhase, AppDeploymentOperation, AppDeploymentProgress, AppDeploymentRecovery,
    AppDeploymentStage, AppEnvSnapshot, AppMutationPrecondition, HotDeploymentEnvPrecondition,
    HotDeploymentFailureEvidence,
};

// gRPC 模块 — 重导出自 shared_types_grpc（过渡期兼容）
pub use shared_types_grpc::grpc;

// 导出 URL 脱敏工具函数（re-export from shared_types_grpc）
pub use shared_types_grpc::mask_url;

// 导出 gRPC 脱敏包装器（重导出自 shared_types_grpc）
pub use shared_types_grpc::MaskedModelConfig;

pub use model::{
    AcpRequestPermission,
    AgentBinarySnapshot,
    AgentExecutionStatus,
    AgentLifecycle,
    AgentLifecycleGuard,
    AgentSessionUpdate,
    // Agent model exports
    AgentStatus,
    AgentStatusResponse,
    AgentStopHandle,
    // Error and HTTP exports
    AppError,
    // Session and message exports
    Attachment,
    AttachmentError,
    AttachmentSource,
    AudioAttachment,
    // 取消相关类型
    CancelNotificationRequestWrapper,
    CancelNotificationResponse,
    CancelResult,
    ChatPrompt,
    ChatPromptResponse,
    ChatResponse,
    ContainerBasicInfo,
    DocumentAttachment,
    ErrorDetail,
    HealthCheckResponse,
    HealthResponse,
    HttpResult,
    ImageAttachment,
    ImageDimensions,
    MAX_ERROR_DETAIL_CHARS,
    ModelApiProtocol,
    ModelProviderConfig,
    ModelProviderSafeInfo,
    PodCountByServiceType,
    PodCountResponse,
    ProjectAndAgentInfo,
    ProjectAndContainerInfo,
    ProjectExtendedFields,
    // Session trait
    SessionEntry,
    SessionMessageType,
    SessionNotify,
    SessionPromptEnd,
    SessionPromptError,
    SessionPromptStart,
    StructuredErrorDetail,
    TextAttachment,
    UnifiedSessionMessage,
    VersionResponse,
    VncStatusResponse,
    current_otel_trace_id,
    error_status_from_code,
    is_prompt_terminal_sub_type,
    redact_error_text,
    sanitize_error_text,
};

// 部署配置域（高内聚收拢于 runtime_config/ 模块）—— Docker/K8s 双运行时配置族 + Quantity 解析
pub use runtime_config::k8s::{
    K8sGlobalDefaults, K8sServiceConfig, K8sSidecarSpec, K8sVolumeMountSpec, K8sVolumeSpec,
    K8sVolumeType, KubernetesConfig,
};
pub use runtime_config::multi_image::{
    GlobalImageDefaults, IMAGE_CACHE_DEFAULT_MAX_ENTRIES, IMAGE_CACHE_DEFAULT_TTL_SECS,
    ImageCacheConfig, ImageSelectionStrategy, MultiImageConfig, ProjectImageOverrides,
    create_default_multi_image_config, create_legacy_multi_image_config,
};
pub use runtime_config::quantity::{
    parse_cpu_quantity, parse_memory_quantity, validate_k8s_storage_size,
};
pub use runtime_config::service::{
    DEFAULT_AGENT_CPU_LIMIT_CORES, DEFAULT_AGENT_MEMORY_LIMIT_BYTES, DEFAULT_USERAPP_CPU_LIMIT,
    DEFAULT_USERAPP_EPHEMERAL_STORAGE_LIMIT, DEFAULT_USERAPP_MEMORY_LIMIT, ServiceImageConfig,
    ServiceMountConfig, ServiceResourceLimits, ServiceSecurityConfig,
    default_agent_runner_service_config, default_rcoder_service_config, validate_resource_limits,
};

// 导出ChatPrompt的Builder
pub use model::chat_prompt::ChatPromptBuilder;

// Agent HTTP 契约域（高内聚收拢于 agent/ 模块）—— API 类型/服务 trait/通用 handler/安装管理/Chat 配置
pub use agent::chat_config::{
    AgentMode, AutoReloadConfig, ChatAgentConfig, ChatAgentServerConfig, ChatContextServerConfig,
    ModelEnvBinding, ModelEnvBindingSource, ToolApprovalAction, ToolApprovalRule, VALID_TOOL_KINDS,
};
pub use agent::computer_types::*;
// 模块 re-export：保住 agent_runner 的 `use shared_types::http_handlers;` 路径
pub use agent::http_handlers;
pub use agent::http_service::AgentHttpService;
pub use agent::rcoder_types::*;
pub use agent::types::*;
pub use agent::workspace_disk::{
    ComputerWorkspaceDisk, WorkspaceDiskSource, WorkspaceFilesystemUsage, used_percent,
};

// Userapp workspace manifest 类型（极轻量独立 crate，file-server build + app-cli runtime 共用）
pub use agent::mgmt_types::{
    AGENT_CACHE_DIR, AgentDetailInfo, AgentIdentity, AgentInfo, AgentInstallStatus,
    CheckAgentRequest, CheckAgentResponse, DEFAULT_ACP_AGENT_INSTALL_DIR, GetAgentRequest,
    InstallAction, InstallAgentResponse, InstallBinaryRequest, InstallFromPackageManagerRequest,
    InstallFromUrlRequest, InstallType, ListAgentsRequest, ListAgentsResponse, MAX_BINARY_SIZE,
    MAX_EXTRACTED_SIZE, PlatformEntry, RoutingParams, StaticCheckResult, SystemInfo,
    UPLOAD_CHUNK_SIZE, URL_DOWNLOAD_TIMEOUT_SECS, UninstallAgentRequest, UninstallAgentResponse,
};
pub use workspace_manifest::{
    BuildSection, DevbuildSection, DevrunSection, DiagnosticKind, DiscoverError, DiscoveredProject,
    DiscoveryReport, HealthSection, LockedPingap, LockedService, LogFormat, LogSource, LogsSection,
    MINIMUM_APP_CLI_VERSION, ManifestDiagnostic, ManifestError, PingapMode, PingapSection,
    ProjectKind, ProjectManifest, ProjectMeta, ProjectType, ProxySection, ReleaseLock,
    ReleaseMetadata, RunSection, STARTUP_PROBE_CAPABILITY, StartupProbe, WorkspaceManifest,
    WorkspaceMeta, build_release_lock, collect_workspace_issues, collect_workspace_startup_issues,
    discover_projects, discover_projects_report, load_release_lock, parse_project, parse_workspace,
    parse_workspace_for_inspection, require_startup_probe_capability, validate_project,
    validate_service_id, validate_topology, validate_workspace, validate_workspace_startup,
};

pub mod userapp_http;

pub mod persistence;
pub use persistence::FlushOutcome;

pub use userapp::lifecycle::*;
pub use userapp::workspace_clear::*;

pub use userapp::builder_control::*;

pub use userapp::image_drift::*;

pub use userapp::resource_binding::{
    AdoptApplicationRequest, AdoptBuilderRequest, AppAdoptionTarget, UserAppResourceBinding,
    builder_identity_is_bound,
};

pub use userapp::operation_lease::*;

pub use userapp::builder_recovery::UserAppBuilderRecovery;

mod operation_flight;
pub use operation_flight::{FlightAdmissionClosed, FlightGuard, OperationFlightGate};

pub use userapp::compute_control::*;
pub use userapp::compute_recovery::*;
pub use userapp::recovery_scan::UserAppRecoveryScanPage;

pub use userapp::discovery::{UserAppDiscoveredIdentity, UserAppRetainedStorage};

pub use app_resource_deletion::UserAppComputeStartTarget;

pub use userapp::diagnostic::*;
