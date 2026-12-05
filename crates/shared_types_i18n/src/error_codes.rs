//! 错误码定义模块
//!
//! 🔴 重要原则：保持所有现有错误码不变，与前端约定保持一致

use crate::i18n::t;

// ========== 成功状态码 ==========
/// 操作成功
pub const SUCCESS: &str = "0000";

// ========== 现有业务错误码（保持不变，与前端约定一致）==========

/// Agent 正在执行任务，禁止并发请求（与前端约定的错误码）
pub const ERR_AGENT_BUSY: &str = "9010";

/// 取消操作失败（保持现有格式）
pub const ERR_CANCEL_FAILED: &str = "CANCEL001";

/// 停止操作失败（保持现有格式）
pub const ERR_STOP_FAILED: &str = "STOP001";

// ========== 现有错误码（字符串格式，保持不变）==========

/// 参数验证失败
pub const ERR_VALIDATION: &str = "ERR_VALIDATION";

/// 参数缺失或无效
pub const ERR_INVALID_PARAMS: &str = "INVALID_PARAMS";

/// 资源限制配置无效
pub const ERR_INVALID_RESOURCE_LIMITS: &str = "INVALID_RESOURCE_LIMITS";

/// 容器操作失败
pub const ERR_CONTAINER_ERROR: &str = "ERR_CONTAINER_ERROR";

/// Platform runtime configuration is invalid, independent of user input validation.
pub const ERR_RUNTIME_CONFIGURATION: &str = "ERR_RUNTIME_CONFIGURATION";
pub const ERR_RUNTIME_UNAVAILABLE: &str = "ERR_RUNTIME_UNAVAILABLE";
pub const ERR_RUNTIME_TIMEOUT: &str = "ERR_RUNTIME_TIMEOUT";
pub const ERR_CONTAINER_CREATE_FAILED: &str = "ERR_CONTAINER_CREATE_FAILED";
pub const ERR_CONTAINER_START_FAILED: &str = "ERR_CONTAINER_START_FAILED";
pub const ERR_CONTAINER_STOP_FAILED: &str = "ERR_CONTAINER_STOP_FAILED";
pub const ERR_CONTAINER_EXEC_FAILED: &str = "ERR_CONTAINER_EXEC_FAILED";
pub const ERR_CONTAINER_ADDRESS_NOT_READY: &str = "ERR_CONTAINER_ADDRESS_NOT_READY";
pub const ERR_DATABASE_NOT_READY: &str = "ERR_DATABASE_NOT_READY";
pub const ERR_DATABASE_COMMAND_FAILED: &str = "ERR_DATABASE_COMMAND_FAILED";
pub const ERR_USERAPP_WAKE_FAILED: &str = "ERR_USERAPP_WAKE_FAILED";
/// Dispatched mutation completion was not proven; never blindly retry.
pub const ERR_OPERATION_OUTCOME_UNKNOWN: &str = "ERR_OPERATION_OUTCOME_UNKNOWN";

// ========== E2B 沙箱数据面错误码（默认英文，三语系；2026-11-20 i18n 整改）===========
/// e2b sandbox 能力未启用（SandboxManager 缺失）
pub const ERR_E2B_NOT_ENABLED: &str = "ERR_E2B_NOT_ENABLED";
/// 请求端口不在白名单
pub const ERR_E2B_PORT_NOT_ALLOWED: &str = "ERR_E2B_PORT_NOT_ALLOWED";
/// 沙箱不存在、已到期或 token 无效
pub const ERR_E2B_SANDBOX_UNAVAILABLE: &str = "ERR_E2B_SANDBOX_UNAVAILABLE";
/// 沙箱 Pod 不可达
pub const ERR_E2B_POD_UNREACHABLE: &str = "ERR_E2B_POD_UNREACHABLE";
/// 沙箱数据面不可达
pub const ERR_E2B_DATA_PLANE_UNREACHABLE: &str = "ERR_E2B_DATA_PLANE_UNREACHABLE";
/// 沙箱 WS 上游不可达/超时/握手异常/响应畸形
pub const ERR_E2B_WS_UPSTREAM_UNREACHABLE: &str = "ERR_E2B_WS_UPSTREAM_UNREACHABLE";
pub const ERR_E2B_WS_UPSTREAM_TIMEOUT: &str = "ERR_E2B_WS_UPSTREAM_TIMEOUT";
pub const ERR_E2B_WS_UPSTREAM_HANDSHAKE: &str = "ERR_E2B_WS_UPSTREAM_HANDSHAKE";
/// 代理响应构造/读取失败
pub const ERR_PROXY_RESPONSE_FAILED: &str = "ERR_PROXY_RESPONSE_FAILED";
/// sandbox 参数类错误（template 必填/非 Ready/续期状态/volume/mountPath/timeout）
pub const ERR_E2B_TEMPLATE_REQUIRED: &str = "ERR_E2B_TEMPLATE_REQUIRED";
pub const ERR_E2B_NOT_READY: &str = "ERR_E2B_NOT_READY";
pub const ERR_E2B_RENEW_REQUIRES_READY: &str = "ERR_E2B_RENEW_REQUIRES_READY";
pub const ERR_E2B_VOLUME_NAME_INVALID: &str = "ERR_E2B_VOLUME_NAME_INVALID";
pub const ERR_E2B_MOUNT_PATH_INVALID: &str = "ERR_E2B_MOUNT_PATH_INVALID";
/// volumeMounts 整体形态不对（非数组/对象、条目缺字段、字段类型错）
pub const ERR_E2B_VOLUME_MOUNTS_INVALID: &str = "ERR_E2B_VOLUME_MOUNTS_INVALID";
/// Idempotency-Key 请求头存在但不合规（空，或超过 255 个字符）
pub const ERR_E2B_IDEMPOTENCY_KEY_INVALID: &str = "ERR_E2B_IDEMPOTENCY_KEY_INVALID";
/// 续期后的到期时间越过了沙箱创建时定下的硬性截止时间
pub const ERR_E2B_RENEW_EXCEEDS_HARD_DEADLINE: &str = "ERR_E2B_RENEW_EXCEEDS_HARD_DEADLINE";
/// 续期与并发的回收/终止操作反复冲突（CAS 重试耗尽）
pub const ERR_E2B_RENEW_CONFLICT: &str = "ERR_E2B_RENEW_CONFLICT";
pub const ERR_E2B_TIMEOUT_INVALID: &str = "ERR_E2B_TIMEOUT_INVALID";
pub const ERR_E2B_TIMEOUT_EXCEEDS_CAP: &str = "ERR_E2B_TIMEOUT_EXCEEDS_CAP";
pub const ERR_E2B_TEMPLATE_UNAVAILABLE: &str = "ERR_E2B_TEMPLATE_UNAVAILABLE";
pub const ERR_E2B_IDEMPOTENCY_IN_PROGRESS: &str = "ERR_E2B_IDEMPOTENCY_IN_PROGRESS";
pub const ERR_E2B_CAPABILITY_NOT_SUPPORTED: &str = "ERR_E2B_CAPABILITY_NOT_SUPPORTED";
/// E2B 控制面鉴权
pub const ERR_E2B_API_KEY_MISSING: &str = "ERR_E2B_API_KEY_MISSING";
pub const ERR_E2B_API_KEY_INVALID: &str = "ERR_E2B_API_KEY_INVALID";
/// mountPath / volume 附加参数码（codex follow-up：SandboxApiError 带码化）
pub const ERR_E2B_MOUNT_PATH_ABSOLUTE: &str = "ERR_E2B_MOUNT_PATH_ABSOLUTE";
pub const ERR_E2B_MOUNT_PATH_SYSTEM: &str = "ERR_E2B_MOUNT_PATH_SYSTEM";
pub const ERR_E2B_VOLUME_NOT_FOUND: &str = "ERR_E2B_VOLUME_NOT_FOUND";
pub const ERR_E2B_VOLUME_SIZE_INVALID: &str = "ERR_E2B_VOLUME_SIZE_INVALID";
/// UserApp ensure 成功态消息（计算容器状态说明）
pub const ERR_USERAPP_BUILDER_RUNNING: &str = "ERR_USERAPP_BUILDER_RUNNING";
pub const ERR_USERAPP_BUILDER_REBUILT: &str = "ERR_USERAPP_BUILDER_REBUILT";
pub const ERR_USERAPP_BUILDER_READY: &str = "ERR_USERAPP_BUILDER_READY";
pub const ERR_USERAPP_PROD_REQUESTED: &str = "ERR_USERAPP_PROD_REQUESTED";
pub const ERR_USERAPP_PROD_PRECREATED: &str = "ERR_USERAPP_PROD_PRECREATED";
/// Computer DB 成功态消息
pub const ERR_DB_PASSWORD_RESET: &str = "ERR_DB_PASSWORD_RESET";
pub const ERR_DB_CREATED: &str = "ERR_DB_CREATED";

/// 工作目录错误
pub const ERR_WORKSPACE_ERROR: &str = "WORKSPACE_ERROR";

/// gRPC 地址解析失败
pub const ERR_GRPC_ADDR_ERROR: &str = "GRPC_ADDR_ERROR";

/// gRPC 调用失败
pub const ERR_GRPC_ERROR: &str = "GRPC_ERROR";

/// 服务暂时不可用(如 Agent Worker 重启中)
pub const ERR_SERVICE_UNAVAILABLE: &str = "SERVICE_UNAVAILABLE";

/// Agent 内部错误(来自 agent_runner)
pub const ERR_AGENT_ERROR: &str = "AGENT_ERROR";

/// 代理服务未启用
pub const ERR_PROXY_DISABLED: &str = "PROXY_DISABLED";

/// 代理服务不可用
pub const ERR_PROXY_SERVICE_UNAVAILABLE: &str = "PROXY_SERVICE_UNAVAILABLE";

/// 未知错误
pub const ERR_UNKNOWN: &str = "UNKNOWN_ERROR";

// ========== 新增错误码（仅用于未来新功能）==========

/// 会话不存在或已完成
pub const ERR_SESSION_NOT_FOUND: &str = "ERR_SESSION_NOT_FOUND";

/// Agent 不存在或已停止
pub const ERR_AGENT_NOT_FOUND: &str = "AGENT_NOT_FOUND";

/// 容器不存在
pub const ERR_CONTAINER_NOT_FOUND: &str = "CONTAINER_NOT_FOUND";

/// HTTP 回退失败
pub const ERR_HTTP_FALLBACK_FAILED: &str = "HTTP_FALLBACK_FAILED";

/// 内部服务器错误
pub const ERR_INTERNAL_SERVER_ERROR: &str = "INTERNAL_SERVER_ERROR";

/// Resume 会话失败，已自动降级重试
pub const ERR_RESUME_FAILED: &str = "8001";

/// 降级重试次数耗尽
pub const ERR_RETRY_EXHAUSTED: &str = "8002";

/// 请求过多（DoS 防护触发）
pub const ERR_TOO_MANY_REQUESTS: &str = "TOO_MANY_REQUESTS";

/// API Key 鉴权失败，独立于前端登录失效错误码 4010
pub const ERR_API_KEY_AUTH_FAILED: &str = "API_KEY_AUTH_FAILED";

/// Permission request not found or already resolved
pub const ERR_PERMISSION_NOT_FOUND: &str = "ERR_PERMISSION_NOT_FOUND";

/// Permission resolve operation failed
pub const ERR_PERMISSION_RESOLVE_FAILED: &str = "ERR_PERMISSION_RESOLVE_FAILED";

/// Permission request expired before user approval
pub const ERR_PERMISSION_EXPIRED: &str = "ERR_PERMISSION_EXPIRED";

// ========== Agent Management API 错误码 (P0-1) ==========

/// Agent 未找到
pub const ERR_AGENT_MGMT_NOT_FOUND: &str = "ERR_AGENT_MGMT_NOT_FOUND";

/// Agent 已安装（无法重复安装）
pub const ERR_AGENT_MGMT_ALREADY_INSTALLED: &str = "ERR_AGENT_MGMT_ALREADY_INSTALLED";

/// Agent manifest 格式无效
pub const ERR_AGENT_MGMT_INVALID_MANIFEST: &str = "ERR_AGENT_MGMT_INVALID_MANIFEST";

/// 下载文件 checksum 与指定值不一致
pub const ERR_AGENT_MGMT_CHECKSUM_MISMATCH: &str = "ERR_AGENT_MGMT_CHECKSUM_MISMATCH";

/// 压缩包解压后大小超限(zip bomb 防护)
pub const ERR_AGENT_MGMT_ARCHIVE_BOMB: &str = "ERR_AGENT_MGMT_ARCHIVE_BOMB";

/// 压缩包包含路径遍历条目(安全防护)
pub const ERR_AGENT_MGMT_PATH_TRAVERSAL: &str = "ERR_AGENT_MGMT_PATH_TRAVERSAL";

/// 执行命令超时
pub const ERR_AGENT_MGMT_COMMAND_TIMEOUT: &str = "ERR_AGENT_MGMT_COMMAND_TIMEOUT";

/// 安装过程失败
pub const ERR_AGENT_MGMT_INSTALL_FAILED: &str = "ERR_AGENT_MGMT_INSTALL_FAILED";

/// 卸载过程失败
pub const ERR_AGENT_MGMT_UNINSTALL_FAILED: &str = "ERR_AGENT_MGMT_UNINSTALL_FAILED";

/// 健康检查失败
pub const ERR_AGENT_MGMT_CHECK_FAILED: &str = "ERR_AGENT_MGMT_CHECK_FAILED";

/// 二进制文件超过大小上限
pub const ERR_AGENT_MGMT_BINARY_TOO_LARGE: &str = "ERR_AGENT_MGMT_BINARY_TOO_LARGE";

/// 不支持的安装类型
pub const ERR_AGENT_MGMT_UNSUPPORTED_TYPE: &str = "ERR_AGENT_MGMT_UNSUPPORTED_TYPE";

/// 内置 agent 受保护,不可卸载
pub const ERR_AGENT_MGMT_BUILTIN_PROTECTED: &str = "ERR_AGENT_MGMT_BUILTIN_PROTECTED";

/// 流式上传在传输中途断开
pub const ERR_AGENT_MGMT_STREAM_TRUNCATED: &str = "ERR_AGENT_MGMT_STREAM_TRUNCATED";

/// 磁盘空间不足
pub const ERR_AGENT_MGMT_DISK_FULL: &str = "ERR_AGENT_MGMT_DISK_FULL";

/// 权限不足(无法写入安装目录)
pub const ERR_AGENT_MGMT_PERMISSION_DENIED: &str = "ERR_AGENT_MGMT_PERMISSION_DENIED";

/// 未知 agent_id
pub const ERR_AGENT_MGMT_UNKNOWN_AGENT: &str = "ERR_AGENT_MGMT_UNKNOWN_AGENT";

/// 上传 chunk 格式无效
pub const ERR_AGENT_MGMT_INVALID_CHUNK: &str = "ERR_AGENT_MGMT_INVALID_CHUNK";

/// platforms 中无匹配当前系统的 URL
pub const ERR_AGENT_MGMT_PLATFORM_NOT_FOUND: &str = "ERR_AGENT_MGMT_PLATFORM_NOT_FOUND";

/// version 格式不合法(非语义化版本号)
pub const ERR_AGENT_MGMT_INVALID_VERSION: &str = "ERR_AGENT_MGMT_INVALID_VERSION";

/// 安装被取消(force=true 时取消正在进行的安装)
pub const ERR_AGENT_MGMT_INSTALL_CANCELLED: &str = "ERR_AGENT_MGMT_INSTALL_CANCELLED";

/// 项目不存在(P0-4: rcoder 转发层用于找不到 project_id 时)
pub const ERR_PROJECT_NOT_FOUND: &str = "ERR_PROJECT_NOT_FOUND";

/// Agent Runner 容器不可用(P0-4: gRPC 调用失败 / 容器离线)
pub const ERR_AGENT_RUNNER_UNAVAILABLE: &str = "ERR_AGENT_RUNNER_UNAVAILABLE";

/// Agent 计算环境不可用(诊断出真实根因:OOM 重启 / CrashLoopBackOff / 容器缺失等)。
/// 可重试 —— 通常容器会自动恢复(STS restartPolicy)或可重新发起会话。
pub const ERR_AGENT_CONTAINER_UNAVAILABLE: &str = "ERR_AGENT_CONTAINER_UNAVAILABLE";

/// 模型服务不可用(预检探活发现:模型端点返回 5xx 或连接拒绝/DNS/TLS 失败)。
/// 可重试 —— 模型恢复后用户重试即可。
pub const ERR_MODEL_UNAVAILABLE: &str = "ERR_MODEL_UNAVAILABLE";

// ========== 应用管理服务错误码 ==========

/// 资源不存在
pub const ERR_NOT_FOUND: &str = "ERR_NOT_FOUND";

/// 资源冲突（已存在）
pub const ERR_CONFLICT: &str = "ERR_CONFLICT";
/// Ordinary Computer ownership conflict, rejected before task dispatch.
pub const ERR_COMPUTER_OWNER_CONFLICT: &str = "ERR_COMPUTER_OWNER_CONFLICT";
/// 重启 agent 时的归属冲突文案。与聊天接口共用 [`ERR_COMPUTER_OWNER_CONFLICT`]
/// 这个码（调用方按码分支），但码表里那条文案说的是"消息未发送"——重启场景
/// 没有消息，另取这条。
pub const COMPUTER_RESTART_OWNER_CONFLICT_MESSAGE_KEY: &str =
    "error.computer_restart_owner_conflict";
/// Diagnostic reasons; these do not expose the registered or requested values.
pub const COMPUTER_OWNER_USER_MISMATCH: &str = "COMPUTER_OWNER_USER_MISMATCH";
pub const COMPUTER_OWNER_POD_MISMATCH: &str = "COMPUTER_OWNER_POD_MISMATCH";
pub const COMPUTER_OWNER_SERVICE_FAMILY_MISMATCH: &str = "COMPUTER_OWNER_SERVICE_FAMILY_MISMATCH";
/// The durable binding still names another live workload under the same
/// container name; recovery requires an explicit project stop, not a retry.
pub const CONTAINER_WORKLOAD_REPLACED: &str = "CONTAINER_WORKLOAD_REPLACED";
/// Another application operation owns the admission slot or physical lease.
/// Retry safety is carried in OperationInProgressData, not implied by this code.
pub const ERR_OPERATION_IN_PROGRESS: &str = "ERR_OPERATION_IN_PROGRESS";
/// Waiting expired; the accepted operation may still be running.
pub const ERR_USERAPP_WAIT_TIMEOUT: &str = "ERR_USERAPP_WAIT_TIMEOUT";

// ========== 应用管理服务（app_manager v2）错误码 ==========
//
// retryable 语义见 `is_retryable_code`：可重试=Java 可指数退避重发；
// 终态=重发无用，需修改请求。HTTP 状态见 shared_types::AppError::status_from_code。

/// 应用不存在（Deployment/容器在集群中找不到）。终态 → 404
pub const ERR_APP_NOT_FOUND: &str = "ERR_APP_NOT_FOUND";

/// 应用已存在（创建时 Deployment 已存在）。终态 → 409
pub const ERR_APP_ALREADY_EXISTS: &str = "ERR_APP_ALREADY_EXISTS";

/// 状态不允许操作（如 Deleting 中又 start；对运行中应用执行 storage/clear 或 storage/destroy）。终态 → 409
pub const ERR_INVALID_STATE: &str = "ERR_INVALID_STATE";

/// 操作不被支持（如 K8s 后端尝试改不可变字段 name）。终态 → 400
pub const ERR_OPERATION_NOT_SUPPORTED: &str = "ERR_OPERATION_NOT_SUPPORTED";

/// 文件不存在（文件管理目标找不到）。终态 → 404
pub const ERR_FILE_NOT_FOUND: &str = "ERR_FILE_NOT_FOUND";

/// 后端 API 调用失败（K8s/Docker API 透传，瞬时故障）。可重试 → 500
pub const ERR_BACKEND_ERROR: &str = "ERR_BACKEND_ERROR";

/// 滚动目标运行时已不存在（孤儿 image-roll restart 的恢复收敛：前代已被删除、
/// 无目标可滚，操作按失败终态收口）。终态；重试该操作无意义，正确恢复动作是
/// 重新提交 start 创建运行时。
pub const ERR_RUNTIME_ABSENT: &str = "ERR_RUNTIME_ABSENT";

/// 镜像拉取失败（ImagePullBackOff/ErrImagePull，常为临时 registry 故障）。可重试 → 502
pub const ERR_IMAGE_PULL_FAILED: &str = "ERR_IMAGE_PULL_FAILED";

/// 集群资源不足（调度失败）。可重试 → 503
pub const ERR_RESOURCE_EXHAUSTED: &str = "ERR_RESOURCE_EXHAUSTED";

// ========== UserApp workspace 就绪性错误码 ==========
//
// dev/start、dev/restart、build 受理期前置校验专用：失败即刻同步拒绝（HTTP 400），
// 不再走"受理成功 → 任务异步 failed"的旧链路。终态（放好项目前重试无用）。

/// UserApp workspace 为空（目录不存在或没有任何文件）——尚未创建/导入项目。终态 → 400
pub const ERR_WORKSPACE_EMPTY: &str = "ERR_WORKSPACE_EMPTY";

/// UserApp workspace 无可用服务（manifest 缺失/损坏，或所有项目 disabled）。终态 → 400
pub const ERR_WORKSPACE_NO_SERVICES: &str = "ERR_WORKSPACE_NO_SERVICES";

/// UserApp dev 会话未运行——dev 日志仅在开发服务运行期间可用（app-cli 管理
/// API :3010 随 dev 会话拉起/退出）。日志受理期快速失败 → 400；启动 dev 后即可查询。
pub const ERR_HOT_DEPLOY_ENV_CHANGE: &str = "ERR_HOT_DEPLOY_ENV_CHANGE";

pub const ERR_DEV_NOT_RUNNING: &str = "ERR_DEV_NOT_RUNNING";

/// 判断错误码是否可重试（Java 据此决定是否指数退避重发）。
///
/// 历史错误码保留既有建议。结构化运行时错误及 ERR_OPERATION_IN_PROGRESS
/// 必须以响应中的执行证据判断；错误码本身不授权重放未知写入。
/// 详见 docs/application-management-service-v2-design.md §12.3。
pub fn is_retryable_code(code: &str) -> bool {
    matches!(
        code,
        ERR_BACKEND_ERROR
            | ERR_IMAGE_PULL_FAILED
            | ERR_RESOURCE_EXHAUSTED
            | ERR_AGENT_CONTAINER_UNAVAILABLE
            | ERR_MODEL_UNAVAILABLE
    )
}

/// 获取错误码对应的翻译 key
fn get_error_i18n_key(code: &str) -> &'static str {
    match code {
        SUCCESS => "success",
        ERR_AGENT_BUSY => "error.agent_busy",
        ERR_CANCEL_FAILED => "error.cancel_failed",
        ERR_STOP_FAILED => "error.stop_failed",
        ERR_VALIDATION => "error.validation",
        ERR_INVALID_PARAMS => "error.invalid_params",
        ERR_INVALID_RESOURCE_LIMITS => "error.invalid_resource_limits",
        ERR_CONTAINER_ERROR => "error.container_error",
        ERR_RUNTIME_CONFIGURATION => "error.runtime_configuration",
        ERR_RUNTIME_UNAVAILABLE => "error.runtime_unavailable",
        ERR_RUNTIME_TIMEOUT => "error.runtime_timeout",
        ERR_CONTAINER_CREATE_FAILED => "error.container_create_failed",
        ERR_CONTAINER_START_FAILED => "error.container_start_failed",
        ERR_CONTAINER_STOP_FAILED => "error.container_stop_failed",
        ERR_CONTAINER_EXEC_FAILED => "error.container_exec_failed",
        ERR_CONTAINER_ADDRESS_NOT_READY => "error.container_address_not_ready",
        ERR_DATABASE_NOT_READY => "error.database_not_ready",
        ERR_DATABASE_COMMAND_FAILED => "error.database_command_failed",
        ERR_USERAPP_WAKE_FAILED => "error.userapp_wake_failed",
        ERR_OPERATION_OUTCOME_UNKNOWN => "error.operation_outcome_unknown",
        ERR_WORKSPACE_ERROR => "error.workspace_error",
        ERR_GRPC_ADDR_ERROR => "error.grpc_addr_error",
        ERR_GRPC_ERROR => "error.grpc_error",
        ERR_SERVICE_UNAVAILABLE => "error.service_unavailable",
        ERR_AGENT_ERROR => "error.agent_error",
        ERR_PROXY_DISABLED => "error.proxy_disabled",
        ERR_PROXY_SERVICE_UNAVAILABLE => "error.proxy_service_unavailable",
        ERR_E2B_NOT_ENABLED => "error.e2b_not_enabled",
        ERR_E2B_PORT_NOT_ALLOWED => "error.e2b_port_not_allowed",
        ERR_E2B_SANDBOX_UNAVAILABLE => "error.e2b_sandbox_unavailable",
        ERR_E2B_POD_UNREACHABLE => "error.e2b_pod_unreachable",
        ERR_E2B_DATA_PLANE_UNREACHABLE => "error.e2b_data_plane_unreachable",
        ERR_E2B_WS_UPSTREAM_UNREACHABLE => "error.e2b_ws_upstream_unreachable",
        ERR_E2B_WS_UPSTREAM_TIMEOUT => "error.e2b_ws_upstream_timeout",
        ERR_E2B_WS_UPSTREAM_HANDSHAKE => "error.e2b_ws_upstream_handshake",
        ERR_PROXY_RESPONSE_FAILED => "error.proxy_response_failed",
        ERR_E2B_TEMPLATE_REQUIRED => "error.e2b_template_required",
        ERR_E2B_NOT_READY => "error.e2b_not_ready",
        ERR_E2B_RENEW_REQUIRES_READY => "error.e2b_renew_requires_ready",
        ERR_E2B_VOLUME_NAME_INVALID => "error.e2b_volume_name_invalid",
        ERR_E2B_MOUNT_PATH_INVALID => "error.e2b_mount_path_invalid",
        ERR_E2B_VOLUME_MOUNTS_INVALID => "error.e2b_volume_mounts_invalid",
        ERR_E2B_IDEMPOTENCY_KEY_INVALID => "error.e2b_idempotency_key_invalid",
        ERR_E2B_RENEW_EXCEEDS_HARD_DEADLINE => "error.e2b_renew_exceeds_hard_deadline",
        ERR_E2B_RENEW_CONFLICT => "error.e2b_renew_conflict",
        ERR_E2B_TIMEOUT_INVALID => "error.e2b_timeout_invalid",
        ERR_E2B_TIMEOUT_EXCEEDS_CAP => "error.e2b_timeout_exceeds_cap",
        ERR_E2B_TEMPLATE_UNAVAILABLE => "error.e2b_template_unavailable",
        ERR_E2B_IDEMPOTENCY_IN_PROGRESS => "error.e2b_idempotency_in_progress",
        ERR_E2B_CAPABILITY_NOT_SUPPORTED => "error.e2b_capability_not_supported",
        ERR_E2B_API_KEY_MISSING => "error.e2b_api_key_missing",
        ERR_E2B_API_KEY_INVALID => "error.e2b_api_key_invalid",
        ERR_E2B_MOUNT_PATH_ABSOLUTE => "error.e2b_mount_path_absolute",
        ERR_E2B_MOUNT_PATH_SYSTEM => "error.e2b_mount_path_system",
        ERR_E2B_VOLUME_NOT_FOUND => "error.e2b_volume_not_found",
        ERR_E2B_VOLUME_SIZE_INVALID => "error.e2b_volume_size_invalid",
        ERR_USERAPP_BUILDER_RUNNING => "error.userapp_builder_running",
        ERR_USERAPP_BUILDER_REBUILT => "error.userapp_builder_rebuilt",
        ERR_USERAPP_BUILDER_READY => "error.userapp_builder_ready",
        ERR_USERAPP_PROD_REQUESTED => "error.userapp_prod_requested",
        ERR_USERAPP_PROD_PRECREATED => "error.userapp_prod_precreated",
        ERR_DB_PASSWORD_RESET => "error.db_password_reset",
        ERR_DB_CREATED => "error.db_created",
        ERR_SESSION_NOT_FOUND => "error.session_not_found",
        ERR_AGENT_NOT_FOUND => "error.agent_not_found",
        ERR_CONTAINER_NOT_FOUND => "error.container_not_found",
        ERR_HTTP_FALLBACK_FAILED => "error.http_fallback_failed",
        ERR_INTERNAL_SERVER_ERROR => "error.internal_server_error",
        ERR_RESUME_FAILED => "error.resume_failed",
        ERR_RETRY_EXHAUSTED => "error.retry_exhausted",
        ERR_TOO_MANY_REQUESTS => "error.too_many_requests",
        ERR_API_KEY_AUTH_FAILED => "error.api_key_auth_failed",
        ERR_PERMISSION_NOT_FOUND => "error.permission_not_found",
        ERR_PERMISSION_RESOLVE_FAILED => "error.permission_resolve_failed",
        ERR_PERMISSION_EXPIRED => "error.permission_expired",
        ERR_AGENT_MGMT_NOT_FOUND => "error.agent_mgmt_not_found",
        ERR_AGENT_MGMT_ALREADY_INSTALLED => "error.agent_mgmt_already_installed",
        ERR_AGENT_MGMT_INVALID_MANIFEST => "error.agent_mgmt_invalid_manifest",
        ERR_AGENT_MGMT_CHECKSUM_MISMATCH => "error.agent_mgmt_checksum_mismatch",
        ERR_AGENT_MGMT_ARCHIVE_BOMB => "error.agent_mgmt_archive_bomb",
        ERR_AGENT_MGMT_PATH_TRAVERSAL => "error.agent_mgmt_path_traversal",
        ERR_AGENT_MGMT_COMMAND_TIMEOUT => "error.agent_mgmt_command_timeout",
        ERR_AGENT_MGMT_INSTALL_FAILED => "error.agent_mgmt_install_failed",
        ERR_AGENT_MGMT_UNINSTALL_FAILED => "error.agent_mgmt_uninstall_failed",
        ERR_AGENT_MGMT_CHECK_FAILED => "error.agent_mgmt_check_failed",
        ERR_AGENT_MGMT_BINARY_TOO_LARGE => "error.agent_mgmt_binary_too_large",
        ERR_AGENT_MGMT_UNSUPPORTED_TYPE => "error.agent_mgmt_unsupported_type",
        ERR_AGENT_MGMT_BUILTIN_PROTECTED => "error.agent_mgmt_builtin_protected",
        ERR_AGENT_MGMT_STREAM_TRUNCATED => "error.agent_mgmt_stream_truncated",
        ERR_AGENT_MGMT_DISK_FULL => "error.agent_mgmt_disk_full",
        ERR_AGENT_MGMT_PERMISSION_DENIED => "error.agent_mgmt_permission_denied",
        ERR_AGENT_MGMT_UNKNOWN_AGENT => "error.agent_mgmt_unknown_agent",
        ERR_AGENT_MGMT_INVALID_CHUNK => "error.agent_mgmt_invalid_chunk",
        ERR_AGENT_MGMT_PLATFORM_NOT_FOUND => "error.agent_mgmt_platform_not_found",
        ERR_AGENT_MGMT_INVALID_VERSION => "error.agent_mgmt_invalid_version",
        ERR_PROJECT_NOT_FOUND => "error.project_not_found",
        ERR_AGENT_RUNNER_UNAVAILABLE => "error.agent_runner_unavailable",
        ERR_AGENT_CONTAINER_UNAVAILABLE => "error.agent_container_unavailable",
        ERR_MODEL_UNAVAILABLE => "error.model_unavailable",
        ERR_NOT_FOUND => "error.not_found",
        ERR_CONFLICT => "error.conflict",
        ERR_COMPUTER_OWNER_CONFLICT => "error.computer_owner_conflict",
        ERR_OPERATION_IN_PROGRESS => "error.operation_in_progress",
        ERR_USERAPP_WAIT_TIMEOUT => "error.userapp_wait_timeout",
        ERR_APP_NOT_FOUND => "error.app_not_found",
        ERR_APP_ALREADY_EXISTS => "error.app_already_exists",
        ERR_INVALID_STATE => "error.invalid_state",
        ERR_OPERATION_NOT_SUPPORTED => "error.operation_not_supported",
        ERR_FILE_NOT_FOUND => "error.file_not_found",
        ERR_RUNTIME_ABSENT => "error.runtime_absent",
        ERR_BACKEND_ERROR => "error.backend_error",
        ERR_IMAGE_PULL_FAILED => "error.image_pull_failed",
        ERR_RESOURCE_EXHAUSTED => "error.resource_exhausted",
        ERR_WORKSPACE_EMPTY => "error.workspace_empty",
        ERR_WORKSPACE_NO_SERVICES => "error.workspace_no_services",
        ERR_HOT_DEPLOY_ENV_CHANGE => "error.hot_deploy_env_change",
        ERR_DEV_NOT_RUNNING => "error.dev_not_running",
        ERR_UNKNOWN => "error.unknown",
        _ => "error.undefined",
    }
}

/// 获取错误码的多语言描述
///
/// # Arguments
/// * `code` - 错误码
/// * `locale` - 语言代码，如 "zh-CN", "en-US"
///
/// # Returns
/// 多语言错误描述
pub fn get_error_message(code: &str, locale: &str) -> String {
    let key = get_error_i18n_key(code);
    t(key, locale)
}

/// Catalog guidance is advisory; retry permission comes from execution evidence.
pub fn get_error_hint(reason_code: &str, locale: &str) -> String {
    let key = match reason_code {
        ERR_RUNTIME_CONFIGURATION => "hint.runtime_configuration",
        ERR_RUNTIME_UNAVAILABLE => "hint.runtime_unavailable",
        ERR_RUNTIME_TIMEOUT => "hint.runtime_timeout",
        ERR_CONTAINER_ADDRESS_NOT_READY | ERR_DATABASE_NOT_READY => "hint.readiness",
        ERR_OPERATION_OUTCOME_UNKNOWN => "hint.operation_outcome_unknown",
        ERR_OPERATION_IN_PROGRESS => "hint.operation_in_progress",
        ERR_COMPUTER_OWNER_CONFLICT => "hint.computer_owner_conflict",
        COMPUTER_OWNER_USER_MISMATCH => "hint.computer_owner_user_mismatch",
        COMPUTER_OWNER_POD_MISMATCH => "hint.computer_owner_pod_mismatch",
        COMPUTER_OWNER_SERVICE_FAMILY_MISMATCH => "hint.computer_owner_service_family_mismatch",
        CONTAINER_WORKLOAD_REPLACED => "hint.container_workload_replaced",
        _ => "hint.runtime_failure",
    };
    t(key, locale)
}

/// 通过 i18n key 直接获取多语言消息
///
/// # Arguments
/// * `key` - i18n key，如 "error.user_id_required"
/// * `locale` - 语言代码
///
/// # Returns
/// 多语言消息
pub fn get_i18n_message(key: &str, locale: &str) -> String {
    t(key, locale)
}

/// Per-request conflict text; the structured fields, rather than this text,
/// determine whether a rejected admission can safely be retried.
pub fn get_operation_in_progress_message(
    holder_kind: Option<&str>,
    retryable: bool,
    retry_after_seconds: u64,
    locale: &str,
) -> String {
    let kind = holder_kind
        .map(str::to_owned)
        .unwrap_or_else(|| t("error.operation_holder_unknown", locale));
    let key = if retryable {
        "error.operation_in_progress_retryable"
    } else {
        "error.operation_in_progress_review"
    };
    t(key, locale)
        .replace("%{kind}", &kind)
        .replace("%{seconds}", &retry_after_seconds.to_string())
}

/// Agent 启动预检单项的结论，用于初始化超时报错里附带的诊断。
///
/// `Failed` 带的是技术原因码（HTTP 状态、errno 名或失败类别）；排查建议只写在服务端
/// 日志里，不进用户可见文案。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrecheckVerdict {
    Ok,
    Failed(String),
    /// 超时报错产生时这一项还没有结论
    Pending,
    /// 这一项不适用（非 Linux 平台没有 inotify、agent 环境里没有模型接口等）
    Skipped,
}

/// 初始化超时报错里附带的启动预检结论：模型接口与 inotify 各一句状态。
pub fn get_agent_init_timeout_precheck_message(
    model: &PrecheckVerdict,
    inotify: &PrecheckVerdict,
    locale: &str,
) -> String {
    t("error.agent_init_timeout_precheck", locale)
        .replace("%{model}", &precheck_verdict_text(model, locale))
        .replace("%{inotify}", &precheck_verdict_text(inotify, locale))
}

fn precheck_verdict_text(verdict: &PrecheckVerdict, locale: &str) -> String {
    match verdict {
        PrecheckVerdict::Ok => t("precheck.ok", locale),
        PrecheckVerdict::Failed(reason) => {
            t("precheck.failed", locale).replace("%{reason}", reason)
        }
        PrecheckVerdict::Pending => t("precheck.pending", locale),
        PrecheckVerdict::Skipped => t("precheck.skipped", locale),
    }
}

/// 通过 i18n key 获取默认语言消息
///
/// # Arguments
/// * `key` - i18n key，如 "error.user_id_required"
///
/// # Returns
/// 默认语言的消息
pub fn get_i18n_message_default(key: &str) -> String {
    t(key, crate::i18n::DEFAULT_LOCALE)
}

/// 获取错误码的默认描述（向后兼容，使用默认语言）
///
/// 🔴 注意：此函数保留用于向后兼容，新代码请使用 `get_error_message`
pub fn get_error_description(code: &str) -> &'static str {
    match code {
        SUCCESS => "Operation successful",
        ERR_AGENT_BUSY => "Agent is executing a task",
        ERR_CANCEL_FAILED => "Cancel operation failed",
        ERR_STOP_FAILED => "Stop operation failed",
        ERR_VALIDATION => "Parameter validation failed",
        ERR_INVALID_PARAMS => "Parameter missing or invalid",
        ERR_INVALID_RESOURCE_LIMITS => "Invalid resource limit configuration",
        ERR_CONTAINER_ERROR => "Container operation failed",
        ERR_RUNTIME_CONFIGURATION => "Platform runtime configuration is invalid",
        ERR_RUNTIME_UNAVAILABLE => "Container runtime is unavailable",
        ERR_RUNTIME_TIMEOUT => "Runtime operation timed out",
        ERR_CONTAINER_CREATE_FAILED => "Container creation failed",
        ERR_CONTAINER_START_FAILED => "Container start failed",
        ERR_CONTAINER_STOP_FAILED => "Container stop failed",
        ERR_CONTAINER_EXEC_FAILED => "Container command execution failed",
        ERR_CONTAINER_ADDRESS_NOT_READY => "Container management address is not ready",
        ERR_DATABASE_NOT_READY => "Database is not ready",
        ERR_DATABASE_COMMAND_FAILED => "Database command failed",
        ERR_USERAPP_WAKE_FAILED => "Application wake failed",
        ERR_OPERATION_OUTCOME_UNKNOWN => "Operation completion was not confirmed",
        ERR_OPERATION_IN_PROGRESS => "Another application operation is in progress",
        ERR_COMPUTER_OWNER_CONFLICT => {
            "Computer project ownership does not match the request; no task was dispatched"
        }
        ERR_WORKSPACE_ERROR => "Workspace error",
        ERR_GRPC_ADDR_ERROR => "gRPC address resolution failed",
        ERR_GRPC_ERROR => "gRPC call failed",
        ERR_SERVICE_UNAVAILABLE => "Service temporarily unavailable",
        ERR_AGENT_ERROR => "Agent internal error",
        ERR_PROXY_DISABLED => "Proxy service not enabled",
        ERR_PROXY_SERVICE_UNAVAILABLE => "Proxy service unavailable",
        ERR_SESSION_NOT_FOUND => "Session does not exist or has completed",
        ERR_AGENT_NOT_FOUND => "Agent does not exist or has stopped",
        ERR_CONTAINER_NOT_FOUND => "Container not found",
        ERR_HTTP_FALLBACK_FAILED => "HTTP fallback failed",
        ERR_INTERNAL_SERVER_ERROR => "Internal server error",
        ERR_RESUME_FAILED => "Resume session failed",
        ERR_RETRY_EXHAUSTED => "Degraded retry count exhausted",
        ERR_TOO_MANY_REQUESTS => "Too many requests",
        ERR_API_KEY_AUTH_FAILED => "API Key authentication failed",
        ERR_PERMISSION_NOT_FOUND => "Permission request not found or already resolved",
        ERR_PERMISSION_RESOLVE_FAILED => "Permission resolve operation failed",
        ERR_PERMISSION_EXPIRED => "Permission request expired",
        ERR_AGENT_MGMT_NOT_FOUND => "Agent not found",
        ERR_AGENT_MGMT_ALREADY_INSTALLED => "Agent already installed",
        ERR_AGENT_MGMT_INVALID_MANIFEST => "Invalid agent manifest",
        ERR_AGENT_MGMT_CHECKSUM_MISMATCH => "Checksum mismatch",
        ERR_AGENT_MGMT_ARCHIVE_BOMB => "Archive too large (possible zip bomb)",
        ERR_AGENT_MGMT_PATH_TRAVERSAL => "Archive contains path traversal entries",
        ERR_AGENT_MGMT_COMMAND_TIMEOUT => "Command execution timeout",
        ERR_AGENT_MGMT_INSTALL_FAILED => "Agent installation failed",
        ERR_AGENT_MGMT_UNINSTALL_FAILED => "Agent uninstallation failed",
        ERR_AGENT_MGMT_CHECK_FAILED => "Agent health check failed",
        ERR_AGENT_MGMT_BINARY_TOO_LARGE => "Binary file exceeds size limit",
        ERR_AGENT_MGMT_UNSUPPORTED_TYPE => "Unsupported install type",
        ERR_AGENT_MGMT_BUILTIN_PROTECTED => "Builtin agent is protected from uninstallation",
        ERR_AGENT_MGMT_STREAM_TRUNCATED => "Upload stream truncated",
        ERR_AGENT_MGMT_DISK_FULL => "Insufficient disk space",
        ERR_AGENT_MGMT_PERMISSION_DENIED => "Permission denied",
        ERR_AGENT_MGMT_UNKNOWN_AGENT => "Unknown agent_id",
        ERR_AGENT_MGMT_INVALID_CHUNK => "Invalid upload chunk",
        ERR_PROJECT_NOT_FOUND => "Project not found or stopped",
        ERR_AGENT_RUNNER_UNAVAILABLE => "Agent Runner container is unavailable",
        ERR_AGENT_CONTAINER_UNAVAILABLE => "Agent compute environment is unavailable",
        ERR_MODEL_UNAVAILABLE => "Model service is unavailable",
        ERR_APP_NOT_FOUND => "Application not found",
        ERR_APP_ALREADY_EXISTS => "Application already exists",
        ERR_INVALID_STATE => "Operation not allowed in current state",
        ERR_OPERATION_NOT_SUPPORTED => "Operation not supported",
        ERR_FILE_NOT_FOUND => "File not found",
        ERR_BACKEND_ERROR => "Backend API call failed",
        ERR_USERAPP_WAIT_TIMEOUT => {
            "The application container is taking longer to start. Please try again shortly."
        }
        ERR_IMAGE_PULL_FAILED => "Image pull failed",
        ERR_RESOURCE_EXHAUSTED => "Cluster resources exhausted",
        ERR_WORKSPACE_EMPTY => "UserApp workspace is empty (no project created or imported yet)",
        ERR_WORKSPACE_NO_SERVICES => {
            "UserApp workspace has no enabled services (invalid or missing manifest)"
        }
        ERR_HOT_DEPLOY_ENV_CHANGE => "Hot deployment cannot change business env; use pod mode",
        ERR_DEV_NOT_RUNNING => {
            "UserApp dev server is not running (dev logs are only available while it runs)"
        }
        ERR_UNKNOWN => "Unknown error",
        _ => "Undefined error code",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computer_owner_conflict_catalog_preserves_nonretryable_safe_guidance() {
        assert_eq!(ERR_COMPUTER_OWNER_CONFLICT, "ERR_COMPUTER_OWNER_CONFLICT");
        assert!(!is_retryable_code(ERR_COMPUTER_OWNER_CONFLICT));
        for locale in crate::SUPPORTED_LOCALES {
            let message = get_error_message(ERR_COMPUTER_OWNER_CONFLICT, locale);
            assert!(!message.is_empty() && !message.starts_with("error."));
            for reason in [
                COMPUTER_OWNER_USER_MISMATCH,
                COMPUTER_OWNER_POD_MISMATCH,
                COMPUTER_OWNER_SERVICE_FAMILY_MISMATCH,
            ] {
                let hint = get_error_hint(reason, locale);
                assert_ne!(hint, get_error_hint(ERR_COMPUTER_OWNER_CONFLICT, locale));
                assert!(!hint.is_empty() && !hint.starts_with("hint."));
                assert!(!is_retryable_code(reason));
            }
        }
        assert!(get_error_message(ERR_COMPUTER_OWNER_CONFLICT, "zh-CN").contains("消息未发送"));
    }

    /// 2026-11-20 i18n 整改新增码：三语系目录必须齐全（缺条目 = 前端看到裸 key）。
    #[test]
    fn e2b_and_userapp_message_codes_have_all_supported_catalogs() {
        for code in [
            ERR_E2B_NOT_ENABLED,
            ERR_E2B_PORT_NOT_ALLOWED,
            ERR_E2B_SANDBOX_UNAVAILABLE,
            ERR_E2B_POD_UNREACHABLE,
            ERR_E2B_DATA_PLANE_UNREACHABLE,
            ERR_E2B_WS_UPSTREAM_UNREACHABLE,
            ERR_E2B_WS_UPSTREAM_TIMEOUT,
            ERR_E2B_WS_UPSTREAM_HANDSHAKE,
            ERR_PROXY_RESPONSE_FAILED,
            ERR_E2B_TEMPLATE_REQUIRED,
            ERR_E2B_NOT_READY,
            ERR_E2B_RENEW_REQUIRES_READY,
            ERR_E2B_VOLUME_NAME_INVALID,
            ERR_E2B_MOUNT_PATH_INVALID,
            ERR_E2B_VOLUME_MOUNTS_INVALID,
            ERR_E2B_IDEMPOTENCY_KEY_INVALID,
            ERR_E2B_RENEW_EXCEEDS_HARD_DEADLINE,
            ERR_E2B_RENEW_CONFLICT,
            ERR_E2B_TIMEOUT_INVALID,
            ERR_E2B_TIMEOUT_EXCEEDS_CAP,
            ERR_E2B_TEMPLATE_UNAVAILABLE,
            ERR_E2B_IDEMPOTENCY_IN_PROGRESS,
            ERR_E2B_CAPABILITY_NOT_SUPPORTED,
            ERR_E2B_API_KEY_MISSING,
            ERR_E2B_API_KEY_INVALID,
            ERR_E2B_MOUNT_PATH_ABSOLUTE,
            ERR_E2B_MOUNT_PATH_SYSTEM,
            ERR_E2B_VOLUME_NOT_FOUND,
            ERR_E2B_VOLUME_SIZE_INVALID,
            ERR_USERAPP_BUILDER_RUNNING,
            ERR_USERAPP_BUILDER_REBUILT,
            ERR_USERAPP_BUILDER_READY,
            ERR_USERAPP_PROD_REQUESTED,
            ERR_USERAPP_PROD_PRECREATED,
            ERR_DB_PASSWORD_RESET,
            ERR_DB_CREATED,
        ] {
            for locale in crate::SUPPORTED_LOCALES {
                let message = get_error_message(code, locale);
                assert!(
                    !message.is_empty() && !message.starts_with("error."),
                    "{code}: {locale}"
                );
            }
        }
        // 默认 locale 必须是英文（用户要求默认英文）
        assert!(get_error_message(ERR_E2B_SANDBOX_UNAVAILABLE, "en-US").contains("Sandbox"));
    }

    #[test]
    fn runtime_error_codes_and_guidance_have_all_supported_catalogs() {
        for code in [
            ERR_RUNTIME_CONFIGURATION,
            ERR_RUNTIME_UNAVAILABLE,
            ERR_RUNTIME_TIMEOUT,
            ERR_CONTAINER_CREATE_FAILED,
            ERR_CONTAINER_START_FAILED,
            ERR_CONTAINER_STOP_FAILED,
            ERR_CONTAINER_EXEC_FAILED,
            ERR_CONTAINER_ADDRESS_NOT_READY,
            ERR_DATABASE_NOT_READY,
            ERR_DATABASE_COMMAND_FAILED,
            ERR_USERAPP_WAKE_FAILED,
            ERR_OPERATION_OUTCOME_UNKNOWN,
            ERR_OPERATION_IN_PROGRESS,
        ] {
            for locale in crate::SUPPORTED_LOCALES {
                let message = get_error_message(code, locale);
                let hint = get_error_hint(code, locale);
                assert!(
                    !message.is_empty() && !message.starts_with("error."),
                    "{code}: {locale}"
                );
                assert!(
                    !hint.is_empty() && !hint.starts_with("hint."),
                    "{code}: {locale}"
                );
            }
            assert!(
                !is_retryable_code(code),
                "new code alone must not authorize retry: {code}"
            );
        }
        assert_eq!(ERR_APP_NOT_FOUND, "ERR_APP_NOT_FOUND");
    }

    /// 反例：重启接口的归属冲突曾直接取码表里聊天场景的文案（"消息未发送"），
    /// 对重启请求是错的。重启场景的那条必须在每种语言里都有，且不提消息。
    #[test]
    fn computer_restart_owner_conflict_has_its_own_message_in_every_catalog() {
        for locale in crate::SUPPORTED_LOCALES {
            let message = get_i18n_message(COMPUTER_RESTART_OWNER_CONFLICT_MESSAGE_KEY, locale);
            assert!(
                !message.is_empty() && !message.starts_with("error."),
                "{locale}: {message}"
            );
            let chat = get_error_message(ERR_COMPUTER_OWNER_CONFLICT, locale);
            assert_ne!(message, chat, "{locale}: 不能与聊天场景共用文案");
        }
        assert!(
            get_i18n_message(COMPUTER_RESTART_OWNER_CONFLICT_MESSAGE_KEY, "zh-CN")
                .contains("未重启 agent")
        );
        assert!(
            !get_i18n_message(COMPUTER_RESTART_OWNER_CONFLICT_MESSAGE_KEY, "zh-CN")
                .contains("消息未发送")
        );
    }

    /// `ERR_CONFLICT` 在映射表里一直有，语言文件里却没有条目——走
    /// `get_error_message` 会把裸键名 `error.conflict` 漏给客户端。
    #[test]
    fn generic_conflict_message_exists_in_every_catalog() {
        for locale in crate::SUPPORTED_LOCALES {
            let message = get_error_message(ERR_CONFLICT, locale);
            assert!(
                !message.is_empty() && !message.starts_with("error."),
                "{ERR_CONFLICT}: {locale} -> {message}"
            );
        }
    }

    #[test]
    fn operation_in_progress_text_uses_requested_locale_and_keeps_retry_evidence_separate() {
        for locale in crate::SUPPORTED_LOCALES {
            let message = get_operation_in_progress_message(Some("start"), true, 20, locale);
            assert!(
                message.contains("start") && message.contains("20"),
                "{locale}: {message}"
            );
            assert!(!message.contains("%{") && !message.starts_with("error."));
            let review = get_operation_in_progress_message(None, false, 0, locale);
            assert!(!review.starts_with("error.") && !review.contains("%{"));
            assert_ne!(message, review);
        }
        assert!(!is_retryable_code(ERR_OPERATION_IN_PROGRESS));
        assert_eq!(ERR_CONFLICT, "ERR_CONFLICT");
    }

    /// 初始化超时报错里附带的预检结论：三语目录齐全、占位符全部替换、原因码原样保留。
    #[test]
    fn agent_init_timeout_precheck_message_has_all_catalogs() {
        for locale in crate::SUPPORTED_LOCALES {
            let failed = PrecheckVerdict::Failed("EMFILE".to_owned());
            let message =
                get_agent_init_timeout_precheck_message(&PrecheckVerdict::Ok, &failed, locale);
            assert!(
                message.contains("EMFILE") && !message.contains("%{"),
                "{locale}: {message}"
            );
            for verdict in [
                PrecheckVerdict::Ok,
                failed.clone(),
                PrecheckVerdict::Pending,
                PrecheckVerdict::Skipped,
            ] {
                let text = precheck_verdict_text(&verdict, locale);
                assert!(
                    !text.is_empty() && !text.starts_with("precheck.") && !text.contains("%{"),
                    "{locale}: {text}"
                );
            }
            // 四种结论的用词互不相同，读的人不会把“未完成”当成“正常”
            let texts: Vec<String> = [
                PrecheckVerdict::Ok,
                failed.clone(),
                PrecheckVerdict::Pending,
                PrecheckVerdict::Skipped,
            ]
            .into_iter()
            .map(|verdict| precheck_verdict_text(&verdict, locale))
            .collect();
            for (index, text) in texts.iter().enumerate() {
                assert!(
                    !texts[..index].contains(text),
                    "{locale}: {text:?} repeats an earlier verdict"
                );
            }
        }
        let message = get_agent_init_timeout_precheck_message(
            &PrecheckVerdict::Failed("HTTP 401".to_owned()),
            &PrecheckVerdict::Ok,
            "en-US",
        );
        assert_eq!(
            message,
            "Startup precheck: model endpoint failed (HTTP 401), inotify ok."
        );
        assert!(message.starts_with("Startup precheck"));
    }

    #[test]
    fn userapp_wait_timeout_prompt_gives_a_simple_retry_action() {
        for (locale, expected) in [
            ("zh-CN", "应用容器启动较慢，请稍后重试。"),
            ("zh-TW", "應用容器啟動較慢，請稍後重試。"),
            (
                "en-US",
                "The application container is taking longer to start. Please try again shortly.",
            ),
        ] {
            assert_eq!(
                get_error_message(ERR_USERAPP_WAIT_TIMEOUT, locale),
                expected
            );
        }
    }

    #[test]
    fn test_all_error_codes_have_messages() {
        let codes = [
            SUCCESS,
            ERR_AGENT_BUSY,
            ERR_CANCEL_FAILED,
            ERR_STOP_FAILED,
            ERR_VALIDATION,
            ERR_INVALID_PARAMS,
            ERR_INVALID_RESOURCE_LIMITS,
            ERR_CONTAINER_ERROR,
            ERR_WORKSPACE_ERROR,
            ERR_GRPC_ADDR_ERROR,
            ERR_GRPC_ERROR,
            ERR_SERVICE_UNAVAILABLE,
            ERR_AGENT_ERROR,
            ERR_PROXY_DISABLED,
            ERR_PROXY_SERVICE_UNAVAILABLE,
            ERR_UNKNOWN,
            ERR_SESSION_NOT_FOUND,
            ERR_AGENT_NOT_FOUND,
            ERR_CONTAINER_NOT_FOUND,
            ERR_HTTP_FALLBACK_FAILED,
            ERR_INTERNAL_SERVER_ERROR,
            ERR_RESUME_FAILED,
            ERR_RETRY_EXHAUSTED,
            ERR_TOO_MANY_REQUESTS,
            ERR_API_KEY_AUTH_FAILED,
            ERR_PERMISSION_NOT_FOUND,
            ERR_PERMISSION_RESOLVE_FAILED,
            ERR_PERMISSION_EXPIRED,
            ERR_AGENT_MGMT_NOT_FOUND,
            ERR_AGENT_MGMT_ALREADY_INSTALLED,
            ERR_AGENT_MGMT_INVALID_MANIFEST,
            ERR_AGENT_MGMT_CHECKSUM_MISMATCH,
            ERR_AGENT_MGMT_ARCHIVE_BOMB,
            ERR_AGENT_MGMT_PATH_TRAVERSAL,
            ERR_AGENT_MGMT_COMMAND_TIMEOUT,
            ERR_AGENT_MGMT_INSTALL_FAILED,
            ERR_AGENT_MGMT_UNINSTALL_FAILED,
            ERR_AGENT_MGMT_CHECK_FAILED,
            ERR_AGENT_MGMT_BINARY_TOO_LARGE,
            ERR_AGENT_MGMT_UNSUPPORTED_TYPE,
            ERR_AGENT_MGMT_BUILTIN_PROTECTED,
            ERR_AGENT_MGMT_STREAM_TRUNCATED,
            ERR_AGENT_MGMT_DISK_FULL,
            ERR_AGENT_MGMT_PERMISSION_DENIED,
            ERR_AGENT_MGMT_UNKNOWN_AGENT,
            ERR_AGENT_MGMT_INVALID_CHUNK,
            ERR_PROJECT_NOT_FOUND,
            ERR_AGENT_RUNNER_UNAVAILABLE,
            ERR_AGENT_CONTAINER_UNAVAILABLE,
            ERR_MODEL_UNAVAILABLE,
            ERR_WORKSPACE_EMPTY,
            ERR_WORKSPACE_NO_SERVICES,
            ERR_HOT_DEPLOY_ENV_CHANGE,
            ERR_DEV_NOT_RUNNING,
        ];

        for code in codes {
            assert!(
                !get_error_message(code, "en-US").is_empty(),
                "missing en-US: {code}"
            );
            assert!(
                !get_error_message(code, "zh-CN").is_empty(),
                "missing zh-CN: {code}"
            );
            assert!(
                !get_error_message(code, "zh-TW").is_empty(),
                "missing zh-TW: {code}"
            );
        }
    }

    /// 新增 workspace 就绪性码的三语 yml 真命中：t() 未命中时返回 key 本身，
    /// 仅断言非空拦不住 yml 加载失败/键名写错。
    #[test]
    fn workspace_readiness_codes_translate_in_all_locales() {
        for (code, key, zh) in [
            (ERR_WORKSPACE_EMPTY, "error.workspace_empty", "工作区为空"),
            (
                ERR_WORKSPACE_NO_SERVICES,
                "error.workspace_no_services",
                "无可用服务",
            ),
        ] {
            assert_eq!(get_error_i18n_key(code), key);
            for locale in ["zh-CN", "zh-TW", "en-US"] {
                let msg = get_error_message(code, locale);
                assert_ne!(msg, key, "locale={locale} fell back to raw key");
                assert!(!msg.is_empty());
            }
            // zh-CN 译文内容抽检（防键值错位配到别的条目）
            let zh_msg = get_error_message(code, "zh-CN");
            assert!(zh_msg.contains(zh), "zh-CN={zh_msg}");
        }
    }
}
