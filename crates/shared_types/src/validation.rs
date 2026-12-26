//! Validation utilities for converting garde errors to AppError

use crate::AppError;
use garde::Report;

/// 将 Garde Report 转换为 AppError
///
/// # Example
/// ```ignore
/// request.validate().map_err(garde_err_to_app_error)?;
/// ```
pub fn garde_err_to_app_error(report: Report) -> AppError {
    let errors: Vec<String> = report
        .iter()
        .map(|(path, err)| format!("{}: {}", path, err.message()))
        .collect();
    let message = errors.join("; ");
    AppError::validation_error(&message)
}

/// Userapp `app_id` 长度上限（Fail Fast 校验用）。
///
/// 推导链（K8s 部署形态，dev builder 复合键 `{user_id}-{app_id}` 时代）：
/// StatefulSet controller 自动给每个 pod 打
/// `apps.kubernetes.io/controller-revision-hash` label，其值 = ControllerRevision
/// 名 = `{sts 名}-{10 位 hash}`。K8s label 值上限 63 字节：
///
/// ```text
/// rcoder-app-builder-(19) + {user_id}-{app_id} + -hash(11) ≤ 63
/// → 复合 identifier ≤ 33（USERAPP_BUILDER_INSTANCE_ID_MAX_LEN）
/// → user_id 现网 10 位 → app_id ≤ 22
/// ```
///
/// identifier 白名单（`IDENTIFIER_RE`）允许 64 字符，但超限的复合 id 在
/// K8s 下创建 builder STS 必然 `FailedCreate: invalid metadata.labels`，
/// 表象是含糊的 ensure 500/连接超时（真因只在 kubectl events）——入口
/// Fail Fast 把它变成明确的 400。Docker 模式理论上限更宽，统一取最紧
/// 约束（与 user_id ≤23 的既有限制同类：K8s 资源名约束传导到业务标识）。
/// 生产 Userapp（`rcoder-app-{app_id}`，非复合）预算更宽松（app_id ≤ 41），
/// 22 同样覆盖。
pub const USERAPP_APP_ID_MAX_LEN: usize = 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentifierValidationError {
    Empty,
    TooLong,
    InvalidByte,
}

fn validate_identifier_length(length: usize) -> Result<(), IdentifierValidationError> {
    if length == 0 {
        return Err(IdentifierValidationError::Empty);
    }
    if length > 64 {
        return Err(IdentifierValidationError::TooLong);
    }
    Ok(())
}

/// Pure byte kernel shared by the public string validator and Kani.
fn validate_identifier_bytes(bytes: &[u8]) -> Result<(), IdentifierValidationError> {
    validate_identifier_length(bytes.len())?;
    for &byte in bytes {
        if !(byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') {
            return Err(IdentifierValidationError::InvalidByte);
        }
    }
    Ok(())
}

/// 校验路径标识符（project_id, agent_work_dir 等）
///
/// # 规则
/// - 仅允许 `[a-zA-Z0-9_-]`
/// - 长度 1-64 字符
/// - 不允许 `.`（防止路径穿越）
/// - 不允许 `/`（防止路径注入）
///
/// # 错误
/// 返回描述校验失败原因的字符串
pub fn validate_identifier(value: &str, field_name: &str) -> Result<(), String> {
    match validate_identifier_bytes(value.as_bytes()) {
        Ok(()) => Ok(()),
        Err(IdentifierValidationError::Empty) => Err(format!("{} 不能为空", field_name)),
        Err(IdentifierValidationError::TooLong) => {
            Err(format!("{} 长度超过 64 字符: {}", field_name, value.len()))
        }
        Err(IdentifierValidationError::InvalidByte) => Err(format!(
            "{} 包含非法字符: '{}'，仅允许字母、数字、下划线和连字符",
            field_name, value
        )),
    }
}

/// 标识符白名单正则（garde 内置 pattern 规则用；DTO 字段
/// `#[garde(pattern(shared_types::IDENTIFIER_RE))]` 声明式标记）。
///
/// 语义与 [`validate_identifier`] 一致：字母数字下划线连字符、1-64 字符、
/// 防路径穿越/注入。`\A...\z` 严格锚定（`^...$` 在 Rust regex 默认允许尾部
/// 换行，白名单外的 `\n` 会漏过）。
pub static IDENTIFIER_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"\A[a-zA-Z0-9_-]{1,64}\z").expect("identifier whitelist regex")
});

/// 旧版转发层唤醒 / 迁移编排重建的 Computer agent 合成项目号前缀。
///
/// 仅用于识别历史记录；新代码不再写入这个命名空间（它与普通 chat 的
/// `project_id` 共用白名单字符空间，用户可自行创建同名项目）。
pub const FILE_WAKE_PROJECT_PREFIX: &str = "file-wake-";

/// 旧版用户级合成项目号（历史记录读取/测试用；新登记不再使用）。
///
/// 正常形态是 `file-wake-<user_id>`（不含会话号，避免与数字会话 id 撞号）。
/// 超过标识符长度上限 64 或含非法字符时退回 `file-wake-<sha256 前 16 字节十六进制>`：
/// 仍满足标识符白名单，且跨副本、跨进程稳定（同一用户永远映射到同一个项目号）。
pub fn file_wake_project_id(user_id: &str) -> String {
    let direct = format!("{FILE_WAKE_PROJECT_PREFIX}{user_id}");
    if validate_identifier(&direct, "projectId").is_ok() {
        return direct;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(user_id.as_bytes());
    let suffix: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{FILE_WAKE_PROJECT_PREFIX}{suffix}")
}

/// 内部文件唤醒登记的类型标记前缀（写入持久化的 request_id 槽位）。
///
/// 形如 `__rcoder_internal_file_wake__:<user_id>`，与普通 chat 请求 ID 区分；
/// 只有同时满足“内部键 + 该类型标记 + 归属一致”的记录才被视为内部登记。
pub const INTERNAL_WAKE_RECORD_PREFIX: &str = "__rcoder_internal_file_wake__:";

/// 内部文件唤醒登记的 project 键前缀。
///
/// 使用公共 `validate_identifier` 白名单之外的字符 `:`，chat 等经白名单的公共注册
/// 不可能用用户可写的 project_id 命中它；未经白名单的登记入口由
/// [`is_internal_wake_key`] 显式拒绝。与旧 `file-wake-*` 历史键也不同名，旧记录按
/// 普通项目保留。
pub const INTERNAL_WAKE_PROJECT_PREFIX: &str = "internal-wake:";

/// user_id 对应的内部文件唤醒登记键（不与任何合法公共 project_id 同名）。
pub fn internal_wake_project_id(user_id: &str) -> String {
    format!("{INTERNAL_WAKE_PROJECT_PREFIX}{user_id}")
}

/// project 键是否落在内部登记的保留命名空间。
///
/// 公共 `project_id` 白名单不接受 `:`，正常无法命中；但公共登记入口未必都经过
/// 白名单（如 pod 保活只校验非空），必须显式拒绝——否则一条未带类型标记的记录
/// 占住内部键后，该用户的文件唤醒登记会一直冲突。
pub fn is_internal_wake_key(project_id: &str) -> bool {
    project_id.starts_with(INTERNAL_WAKE_PROJECT_PREFIX)
}

/// 内部文件唤醒登记的类型标记值（持久化在 request_id 槽位）。
pub fn internal_wake_record_marker(user_id: &str) -> String {
    format!("{INTERNAL_WAKE_RECORD_PREFIX}{user_id}")
}

/// 迁移 Job 名里留给 `user_id` 的长度。Job 名是
/// `migrate-{user_id 下划线→连字符}-{full|incremental}`，必须是一个 DNS-1123
/// label（≤63 位）；前后缀最长共占 20 位。
pub const MIGRATION_USER_ID_MAX_LEN: usize = 43;

/// 迁移编排可接受的 `user_id`：[`validate_identifier`] 之上再加 Kubernetes
/// 对象名的限制。
///
/// user_id（下划线→连字符）同时是迁移 Job 名的中段和 Job 的标签值：对象名只能
/// 是小写字母、数字、连字符，标签值还得首尾都是字母数字。放不下的 user_id 此前
/// 要到 cutover **停完 agent** 之后建 Job 才被 apiserver 拒绝，留下停机残留——
/// 所以在编排入口就拒绝。文案默认英文。
pub fn validate_migration_user_id(value: &str) -> Result<(), String> {
    validate_identifier(value, "userId")?;
    let name_part = value.replace('_', "-");
    let edge_alphanumeric = name_part.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name_part.ends_with(|c: char| c.is_ascii_alphanumeric());
    let dns_safe = name_part
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if name_part.len() > MIGRATION_USER_ID_MAX_LEN || !edge_alphanumeric || !dns_safe {
        return Err(format!(
            "userId {value:?} cannot name a Kubernetes migration Job: expected at most {} \
             lowercase letters, digits, '_' or '-', starting and ending with a letter or digit",
            MIGRATION_USER_ID_MAX_LEN
        ));
    }
    Ok(())
}

// ── 补迁（backfill）的范围与模式 ──
//
// 补迁 Job 的脚本参数逐个来自请求（见 `docker_manager` 的 `BackfillJobPlan`）：
// 范围作为字面量拼进 rclone 的放行规则，模式本来就是 rclone 通配。形态不对的值不能等到
// 停完 agent、Job 跑起来才暴露。

/// 一次补迁请求最多给这么多范围 / 模式（Fail Fast）。
pub const WORKSPACE_BACKFILL_MAX_PATHS: usize = 64;
pub const WORKSPACE_BACKFILL_MAX_ONLY_PATTERNS: usize = 16;
const WORKSPACE_BACKFILL_PATH_MAX_LEN: usize = 512;
const WORKSPACE_BACKFILL_ONLY_MAX_LEN: usize = 256;

const BACKFILL_PATHS: &str = "paths";
const BACKFILL_ONLY: &str = "only-patterns";

/// 补迁的范围（相对用户目录）。文案默认英文。
///
/// 两种通配写法原样放行：`.`（整棵树）、`*`（顶层非点开头的目录里源与目标都有的）。
/// 其余必须是干净的相对路径——它作为字面量拼进 rclone 的放行规则：以 `/` 开头或带 `..`
/// 是越出用户目录，空的、`.`、`..` 路径段让规则对不上，`*`、`?`、`[`、反斜杠会被 rclone
/// 当通配或转义解释。
pub fn validate_workspace_backfill_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.len() > WORKSPACE_BACKFILL_PATH_MAX_LEN {
        return Err(format!(
            "{BACKFILL_PATHS} entries must be 1-{WORKSPACE_BACKFILL_PATH_MAX_LEN} characters long, got {path:?}"
        ));
    }
    if path == "." || path == "*" {
        return Ok(());
    }
    if path.starts_with('/') {
        return Err(format!(
            "{BACKFILL_PATHS} entries must be relative to the user's home directory, got {path:?}"
        ));
    }
    if path
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(format!(
            "{BACKFILL_PATHS} entries must not contain empty, \".\" or \"..\" segments, got {path:?}"
        ));
    }
    if let Some(bad) = path
        .chars()
        .find(|c| matches!(c, '*' | '?' | '[' | '\\') || c.is_control())
    {
        return Err(format!(
            "{BACKFILL_PATHS} entries must not contain {bad:?} (only \"*\" alone is a wildcard), got {path:?}"
        ));
    }
    Ok(())
}

/// 补迁的 `--only` 模式：相对范围之下任意层级的 rclone 通配（如 `node_modules/**`）。
pub fn validate_workspace_backfill_only_pattern(pattern: &str) -> Result<(), String> {
    if pattern.is_empty() || pattern.len() > WORKSPACE_BACKFILL_ONLY_MAX_LEN {
        return Err(format!(
            "{BACKFILL_ONLY} entries must be 1-{WORKSPACE_BACKFILL_ONLY_MAX_LEN} characters long, got {pattern:?}"
        ));
    }
    if pattern.starts_with('/') {
        return Err(format!(
            "{BACKFILL_ONLY} entries are matched at any depth below the scope, so they must not start with '/', got {pattern:?}"
        ));
    }
    if pattern
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(format!(
            "{BACKFILL_ONLY} entries must not contain empty, \".\" or \"..\" segments, got {pattern:?}"
        ));
    }
    if let Some(bad) = pattern.chars().find(|c| *c == '\\' || c.is_control()) {
        return Err(format!(
            "{BACKFILL_ONLY} entries must not contain {bad:?}, got {pattern:?}"
        ));
    }
    Ok(())
}
// ── 多平台绝对路径规范化（自 file-server workspace.rs 提取，单一事实源）──────
//
// 首个消费方为 file-server 的项目绑定目录 workspaceDir（TS nuwax-file-server
// 同构契约）与 agent_work_dir 绝对路径形态（/computer/chat 常规项目场景）；
// app-cli / file-server-proxy 等多平台 crate 后续可复用。
//
// ⚠️ TS 待同步锚点：verbatim（\\?\）de-verbatim 处理是 Rust 侧先行修复——
// TS nuwax-file-server src/utils/computer/workspaceContext.js 的 canonicalizeDir
// （~:113）同款盲区（\\?\ 被折叠成 //?/ 产出 Windows 非法路径形态），需按
// strip_verbatim 同规则补齐（\\?\C:\x → C:\x、\\?\UNC\s\a → \\s\a、非法
// verbatim / \\.\ 设备路径显式拒绝），保持两上游灰度切流行为同构。

/// 绑定目录/工作目录绝对路径长度上限（对齐 TS `normalizeWorkspaceDir` 的 512）。
pub const ABSOLUTE_DIR_MAX_LEN: usize = 512;

/// agent_work_dir 绝对路径段数上限（规范化后非空段计数；UNC 前导空段不计）。
///
/// 常规项目场景 `/home/user/{projectType}/{projectId}` = 4 段，留一倍余量。
pub const AGENT_WORK_DIR_MAX_SEGMENTS: usize = 8;

/// 判断字符串是否为绝对路径形态（跨平台字符串规则，非宿主语义）：
/// POSIX `/a/b`、Windows 盘符 `X:/a/b`（含反斜杠 `X:\a\b` 原始形态）、
/// UNC `//server/share`，以及 Windows verbatim 扩展长度路径
/// `\\?\C:\a\b` / `\\?\UNC\server\share`。
///
/// 判定前做与 [`normalize_absolute_dir`] 同款的 trim + verbatim 剥离 +
/// 分隔符归一，保证 `is_absolute_path_like(x)` 与 normalize 的绝对判定一致。
/// 非法 verbatim（`\\?\foo` 无盘符非 UNC）与设备命名空间（`\\.\`）返回
/// false——不是合法绝对路径形态。
pub fn is_absolute_path_like(value: &str) -> bool {
    let trimmed = value.trim();
    let effective = match strip_verbatim(trimmed) {
        Ok(Some(inner)) => inner,
        Ok(None) => std::borrow::Cow::Borrowed(trimmed),
        Err(_) => return false,
    };
    let collapsed = canonicalize_dir(&effective);
    collapsed.starts_with('/') || is_drive_form(&collapsed)
}

/// 校验并归一化绝对路径目录（对齐 TS `normalizeWorkspaceDir` + `canonicalizeDir`，
/// nuwax-file-server f979df7；规则自 file-server workspace.rs 原样提取）：
///
/// - trim 后长度 ≤ 512；无控制字符（`\x00`-`\x1f`、`\x7f`）
/// - Windows verbatim 扩展长度路径 de-verbatim：`\\?\C:\x` → `C:/x`、
///   `\\?\UNC\s\a` → `//s/a`（产出可用路径——verbatim 形态只认反斜杠且按
///   字面处理，归一化输出若保留 `//?/` 前缀在 Windows 上是非法路径）；
///   非法 verbatim（内层无盘符非 UNC）与设备命名空间 `\\.\` 显式拒绝
/// - 分隔符归一：`\`→`/`、连续 `/` 折叠、UNC 前导 `//` 保留、盘符首字母大写
/// - 必须绝对路径（`/` 开头或 `X:/` 盘符形态）
/// - 不得含 `.` / `..` 段（fail-fast 拒绝，不静默归一）
///
/// 绝对路径判断是**跨平台字符串规则**（任意宿主平台上 POSIX 与 Windows 两种
/// 形态都接受，对齐 TS 平台无关校验）。
///
/// # 为什么不用 `std::path::Component`
///
/// `components()` 是宿主平台语义：Linux/mac 上 `C:/x` 被解析为两个普通段
/// （非绝对路径，会误拒）、`//server/share` 的 UNC 前导被折叠丢失；且它把
/// `.` 段**静默规范化掉**（std 文档明示 CurDir 被 normalize away），与"含点段
/// 须拒绝"的 fail-fast 语义冲突。TS/Rust 两侧行为须同构（TS 校验刻意平台
/// 无关），故此处为纯字符串实现。
///
/// 已知非目标：正斜杠 `//?/C:/x` 不识别为 verbatim（非合法 Win32 verbatim
/// 形态、现实调用方不产生），与非 verbatim 输入同路径处理。
///
/// 返回规范化后的路径（调用方以返回值为准，勿继续用原始输入）。
pub fn normalize_absolute_dir(raw: &str, field_name: &str) -> Result<String, String> {
    let dir = raw.trim();
    // JS `.length` 计 UTF-16 单元，此处取 Unicode 标量数——补充字符边缘有差异
    // （emoji JS 计 2、此处计 1），不影响 ASCII 路径。长度按剥 verbatim 前缀前
    // 的原文计（与 TS 入口先查长度一致）。
    if dir.chars().count() > ABSOLUTE_DIR_MAX_LEN {
        return Err(format!("{field_name} length exceeds 512"));
    }
    if dir.chars().any(|c| {
        let code = c as u32;
        code <= 0x1f || code == 0x7f
    }) {
        return Err(format!("{field_name} contains illegal characters"));
    }
    // verbatim 剥离在 canonicalize 之前——先剥 `\\?\` 再归一分隔符，
    // 否则 `\\?\` 被折叠成 `//?/` 产出 Windows 非法形态
    let effective = match strip_verbatim(dir) {
        Ok(Some(inner)) => inner,
        Ok(None) => std::borrow::Cow::Borrowed(dir),
        Err(e) => return Err(format!("{field_name} {e}")),
    };
    let dir = canonicalize_dir(&effective);
    if !(dir.starts_with('/') || is_drive_form(&dir)) {
        return Err(format!(
            "{field_name} must be an absolute path (POSIX /a/b, Windows C:/a/b or UNC //server/share/a/b)"
        ));
    }
    if dir.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!("{field_name} must not contain dot segments"));
    }
    Ok(dir)
}

/// 盘符形态：`X:/`（首字符 ASCII 字母 + `:` + `/`），对齐 TS 正则 `^[A-Za-z]:\/.*`。
fn is_drive_form(dir: &str) -> bool {
    let bytes = dir.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// 分隔符统一为 `/` 并折叠连续分隔符（保留 UNC 的前导 `//`）；Windows 盘符统一
/// 大写（大小写不敏感），不做宿主机语义解析——镜像 TS `canonicalizeDir`。
fn canonicalize_dir(dir: &str) -> String {
    let unc = dir.starts_with("//") || dir.starts_with("\\\\");
    let mut collapsed = String::with_capacity(dir.len());
    let mut in_sep = false;
    for ch in dir.chars() {
        let normalized = if ch == '\\' { '/' } else { ch };
        if normalized == '/' {
            if !in_sep {
                collapsed.push('/');
            }
            in_sep = true;
        } else {
            collapsed.push(normalized);
            in_sep = false;
        }
    }
    if unc {
        collapsed.insert(0, '/');
    }
    // 盘符首字母大写（^[a-z]:/ → ^[A-Z]:/；首字节已验证 ASCII，切片边界安全）
    let bytes = collapsed.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_lowercase() && bytes[1] == b':' && bytes[2] == b'/' {
        collapsed[0..1].make_ascii_uppercase();
    }
    collapsed
}

/// 识别并剥离 Windows verbatim 扩展长度路径前缀（`\\?\`），作用于 **trim 后、
/// canonicalize 前**的字符串——顺序不可换：先归一分隔符会把 `\\?\` 折叠成
/// `//?/`，产出 Windows 上非法的路径形态（verbatim 只认反斜杠且按字面处理）。
///
/// 返回：
/// - `Ok(None)`：非 verbatim 输入，调用方走原路径
/// - `Ok(Some(inner))`：合法 verbatim，inner 为剥前缀后的内层（UNC 形态已补回
///   双反斜杠）——盘符分支借用输入零拷贝，UNC 分支重建字符串
/// - `Err(msg)`：以 `\\?\` 开头但内层无盘符非 UNC（含裸前缀、双重前缀），或
///   设备命名空间 `\\.\`（现状靠点段检查碰巧拒绝，此处显式化）
///
/// 前缀只认反斜杠形态；正斜杠 `//?/` 非合法 Win32 verbatim（现实调用方不
/// 产生），不识别。`\\?\UNC` 匹配含尾分隔符的 9 字符且 `UNC` 大小写不敏感
/// （防 `\\?\UNCserver\share` 误判为 UNC）。
fn strip_verbatim(trimmed: &str) -> Result<Option<std::borrow::Cow<'_, str>>, String> {
    if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        // \\?\UNC\server\share → \\server\share：
        // strip_prefix 已剥 \\?\（4 字符），此处再剥 UNC\（4 字符）、前补 \\，
        // 等价于剥 9 字符 \\?\UNC\——无三反斜杠中间态，后续 canonicalize_dir
        // 对 \\ 前缀走 UNC 保留分支。
        // UNC 匹配用**字节切片**比较：str 切片 rest[..3] 在多字节 UTF-8 序列上
        // 会 panic（char boundary violation，如 \\?\é中），畸形输入不得炸校验层
        let rest_bytes = rest.as_bytes();
        if rest_bytes.len() >= 4
            && rest_bytes[..3].eq_ignore_ascii_case(b"UNC")
            && rest_bytes[3] == b'\\'
        {
            // 前三字节已证为 ASCII（UNC），&rest[4..] 字符边界安全
            let after_unc = &rest[4..];
            return Ok(Some(std::borrow::Cow::Owned(format!(r"\\{after_unc}"))));
        }
        // 盘符内层：X:\... 或 x:/...（字母 + :，大小写不限；有无根由后续
        // 绝对形态判定兜底——如 \\?\C: 剥后 C: 非 X:/ 形态被拒）
        if rest_bytes.len() >= 2 && rest_bytes[0].is_ascii_alphabetic() && rest_bytes[1] == b':' {
            return Ok(Some(std::borrow::Cow::Borrowed(rest)));
        }
        return Err(
            "verbatim prefix \\\\?\\ must be followed by a drive letter or UNC".to_string(),
        );
    }
    if trimmed.starts_with(r"\\.\") {
        return Err("device namespace paths (\\\\.\\) are not supported".to_string());
    }
    Ok(None)
}

/// 校验 `agent_work_dir`（/computer/chat 等对话接口的工作目录入参），两种形态：
///
/// - **单段目录名**（非绝对形态）：走现行 [`validate_identifier`] 语义——
///   替代 project_id 参与工作目录路径拼接的最后一段（历史行为不变）
/// - **绝对路径**：走 [`normalize_absolute_dir`] 多平台校验（POSIX/盘符/UNC、
///   拒 `.`/`..` 段、拒控制字符、限长），并限段数 1..=[`AGENT_WORK_DIR_MAX_SEGMENTS`]
///   （裸根 `/`、`//` 段数为 0，拒绝）。常规项目场景 Java 传子容器内绝对路径
///   `/home/user/{projectType}/{projectId}`
///
/// 绝对形态不逐段限制 identifier 字符集——Windows 盘符 `:`、含空格/中文的
/// 目录段是合法路径成分；防穿越由拒点段 + 分隔符归一覆盖。
pub fn validate_agent_work_dir(value: &str) -> Result<(), String> {
    if !is_absolute_path_like(value) {
        return validate_identifier(value, "agent_work_dir");
    }
    let normalized = normalize_absolute_dir(value, "agent_work_dir")?;
    let segments = normalized.split('/').filter(|seg| !seg.is_empty()).count();
    if segments == 0 || segments > AGENT_WORK_DIR_MAX_SEGMENTS {
        return Err(format!(
            "agent_work_dir 路径段数须在 1-{AGENT_WORK_DIR_MAX_SEGMENTS} 之间: {value}"
        ));
    }
    Ok(())
}

/// 按 service_type 校验 `agent_work_dir`：绝对路径形态仅 Computer 族
/// （ComputerAgentRunner 及共享容器的 ComputerNormalProject）支持——Web 链路
/// work_dir 会流入容器挂载配置、UserappBuilder 定位键恒为 app_id，均不可混入
/// 绝对路径（fail-fast 显式拒绝而非静默忽略）。
pub fn validate_agent_work_dir_for_service(
    service_type: &crate::ServiceType,
    value: &str,
) -> Result<(), String> {
    match service_type {
        // Computer 族（共享 per-user 容器）均支持绝对路径 work_dir
        crate::ServiceType::ComputerAgentRunner | crate::ServiceType::ComputerNormalProject => {
            validate_agent_work_dir(value)
        }
        _ => {
            if is_absolute_path_like(value) {
                Err("absolute agent_work_dir is only supported for ComputerAgentRunner".to_string())
            } else {
                validate_identifier(value, "agent_work_dir")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_regex_matches_validate_identifier_semantics() {
        // 同语义：合法集
        for ok in ["user123", "my-project_01", "A-B_C", "a", "12345"] {
            assert!(IDENTIFIER_RE.is_match(ok), "{ok}");
            assert!(validate_identifier(ok, "f").is_ok());
        }
        // 拒绝集：穿越/注入/超长/尾部换行（$ 锚定漏洞回归锚）
        let too_long = "x".repeat(65);
        for bad in ["../etc", "foo/bar", "", "a b", "abc\n", too_long.as_str()] {
            assert!(!IDENTIFIER_RE.is_match(bad), "{bad:?}");
        }
    }

    #[test]
    fn file_wake_project_id_is_a_valid_stable_identifier() {
        assert_eq!(file_wake_project_id("u_p2test"), "file-wake-u_p2test");
        assert_eq!(file_wake_project_id("6"), "file-wake-6");
        // 直接拼出 > 64 位 / 含非法字符：回退为稳定摘要，仍满足白名单，且不同用户不撞。
        let long = "u".repeat(64);
        let long_id = file_wake_project_id(&long);
        assert!(
            validate_identifier(&long_id, "projectId").is_ok(),
            "{long_id}"
        );
        assert!(long_id.starts_with(FILE_WAKE_PROJECT_PREFIX));
        assert_ne!(long_id, file_wake_project_id(&"u".repeat(63)));
        assert_eq!(long_id, file_wake_project_id(&long), "同输入必须稳定");
        let illegal = file_wake_project_id("a/b");
        assert!(
            validate_identifier(&illegal, "projectId").is_ok(),
            "{illegal}"
        );
        assert_ne!(
            illegal,
            file_wake_project_id("a-b"),
            "非法字符不能与合法字符撞号"
        );
    }

    #[test]
    fn internal_wake_registration_identity_is_outside_public_project_namespace() {
        for user in ["u_p2test", "6", &"u".repeat(64)] {
            let key = internal_wake_project_id(user);
            assert!(key.starts_with(INTERNAL_WAKE_PROJECT_PREFIX));
            // 公共 project_id 白名单不接受 ':'，用户无法注册同名项目
            assert!(
                validate_identifier(&key, "projectId").is_err(),
                "internal key must not be a valid public project id: {key}"
            );
            assert_ne!(key, file_wake_project_id(user));
            assert_eq!(
                internal_wake_record_marker(user),
                format!("{INTERNAL_WAKE_RECORD_PREFIX}{user}")
            );
            assert!(is_internal_wake_key(&key), "{key}");
        }
        // 公共项目与旧 file-wake-* 历史键都不在保留命名空间内
        for public in [
            "proj-1",
            "file-wake-u1",
            "internal-wake",
            "internal-wake-u1",
            "",
        ] {
            assert!(!is_internal_wake_key(public), "{public}");
        }
    }

    #[test]
    fn validate_identifier_public_api_preserves_diagnostics() {
        assert!(validate_identifier("A-B_C", "id").is_ok());
        assert_eq!(validate_identifier("", "id").unwrap_err(), "id 不能为空");
        assert_eq!(
            validate_identifier(&"a".repeat(65), "id").unwrap_err(),
            "id 长度超过 64 字符: 65"
        );
        assert_eq!(
            validate_identifier("a/b", "id").unwrap_err(),
            "id 包含非法字符: 'a/b'，仅允许字母、数字、下划线和连字符"
        );
        assert!(validate_identifier("../etc", "id").is_err());
        assert!(validate_identifier("..\\etc", "id").is_err());
        assert!(validate_identifier("é", "id").is_err());
    }

    /// 反例（部署评审）：`validate_identifier` 放行大写、首尾连字符/下划线和 64 位
    /// 的 id，但这样的 id 拼出来的迁移 Job 名或标签值不合法——此前要到 cutover
    /// 停完 agent、建 Job 时才被 apiserver 拒绝（422）。
    #[test]
    fn migration_user_id_must_be_able_to_name_the_kubernetes_job() {
        for id in ["6", "mig-u1", "user_42", "rbd-v2-u1", &"u".repeat(43)] {
            assert!(validate_migration_user_id(id).is_ok(), "{id} 应通过");
        }
        // 长度上界刚好让最长的 Job 名落在 63 位以内
        assert_eq!(format!("migrate-{}-incremental", "u".repeat(43)).len(), 63);

        let long = "u".repeat(44);
        for id in [
            "",
            "a/b",
            "a.b",
            "用户",
            "ABC123", // 对象名/标签值只认小写
            "-mig",   // 标签值首尾必须是字母数字
            "mig-",
            "_mig",
            "mig_",
            long.as_str(),
        ] {
            let error = validate_migration_user_id(id).unwrap_err();
            if validate_identifier(id, "userId").is_ok() {
                assert!(
                    error.contains("cannot name a Kubernetes migration Job"),
                    "'{id:?}' 应以 Job 命名限制为由拒绝: {error}"
                );
            }
        }
    }

    // ── normalize_absolute_dir / is_absolute_path_like（与 file-server 既有
    // 测试同款矩阵，验证搬家零行为变化）──────────────────────────────────

    #[test]
    fn normalize_absolute_dir_accepts_posix_absolute() {
        assert_eq!(normalize_absolute_dir("/a/b", "f").expect("posix"), "/a/b");
        assert_eq!(
            normalize_absolute_dir("  /a/b  ", "f").expect("trim"),
            "/a/b"
        );
        assert_eq!(
            normalize_absolute_dir("//a//b", "f").expect("unc lead"),
            "//a/b"
        );
        assert_eq!(normalize_absolute_dir("/", "f").expect("bare root"), "/");
        assert_eq!(normalize_absolute_dir("//", "f").expect("bare unc"), "//");
    }

    #[test]
    fn normalize_absolute_dir_normalizes_windows_forms() {
        assert_eq!(
            normalize_absolute_dir("c:/x", "f").expect("drive upper"),
            "C:/x"
        );
        assert_eq!(
            normalize_absolute_dir("C:\\a\\b", "f").expect("backslash"),
            "C:/a/b"
        );
        assert_eq!(
            normalize_absolute_dir("\\\\srv\\share\\a", "f").expect("unc backslash"),
            "//srv/share/a"
        );
        assert_eq!(
            normalize_absolute_dir("//srv/share/a", "f").expect("unc slash"),
            "//srv/share/a"
        );
        assert_eq!(
            normalize_absolute_dir("C:/", "f").expect("minimal drive"),
            "C:/"
        );
    }

    #[test]
    fn normalize_absolute_dir_rejects_invalid() {
        // 相对路径 / 相对盘符 / 点段 / 控制字符 / 超长
        assert!(normalize_absolute_dir("a/b", "f").is_err());
        assert!(normalize_absolute_dir("./a", "f").is_err());
        assert!(normalize_absolute_dir("C:", "f").is_err());
        assert!(normalize_absolute_dir("/a/../b", "f").is_err());
        assert!(normalize_absolute_dir("/a/./b", "f").is_err());
        assert!(normalize_absolute_dir("/a\x01b", "f").is_err());
        let long = format!("/{}", "a".repeat(ABSOLUTE_DIR_MAX_LEN));
        assert!(normalize_absolute_dir(&long, "f").is_err());
    }

    #[test]
    fn is_absolute_path_like_matches_normalize_semantics() {
        for ok in [
            "/home/user/web/p1",
            "/a",
            "/",
            "C:/Users/dev",
            "c:/x",
            "C:\\a\\b",
            "\\\\srv\\share\\a",
            "//srv/share/a",
            "  /a/b  ",
        ] {
            assert!(is_absolute_path_like(ok), "{ok:?}");
        }
        for bad in ["a/b", "abc", "web/p1", "C:", "a\\b", "", "  "] {
            assert!(!is_absolute_path_like(bad), "{bad:?}");
        }
    }

    // ── Windows verbatim（\\?\）de-verbatim ──────────────────────────────

    #[test]
    fn normalize_absolute_dir_de_verbatims_drive_form() {
        assert_eq!(
            normalize_absolute_dir(r"\\?\C:\Users\dev\proj", "f").expect("verbatim drive"),
            "C:/Users/dev/proj"
        );
        assert_eq!(
            normalize_absolute_dir(r"\\?\c:/x", "f").expect("lowercase drive"),
            "C:/x"
        );
        // 盘根 / 尾随分隔（与非 verbatim 输入同款行为）
        assert_eq!(
            normalize_absolute_dir(r"\\?\C:\", "f").expect("drive root"),
            "C:/"
        );
        assert_eq!(
            normalize_absolute_dir(r"\\?\C:\x\", "f").expect("trailing sep"),
            "C:/x/"
        );
    }

    #[test]
    fn normalize_absolute_dir_de_verbatims_unc_form() {
        assert_eq!(
            normalize_absolute_dir(r"\\?\UNC\server\share\p", "f").expect("verbatim unc"),
            "//server/share/p"
        );
        // 混合分隔 + 小写 unc 关键字（大小写不敏感）
        assert_eq!(
            normalize_absolute_dir(r"\\?\unc\server/share\p", "f").expect("mixed sep unc"),
            "//server/share/p"
        );
        // 缺 share 不收紧（与非 verbatim 输入 //server 的既有放行一致，TS 同款）
        assert_eq!(
            normalize_absolute_dir(r"\\?\UNC\server", "f").expect("unc no share"),
            "//server"
        );
    }

    #[test]
    fn normalize_absolute_dir_rejects_invalid_verbatim() {
        // 内层无盘符非 UNC / 双重前缀 / 裸前缀 / 设备命名空间 / 点段
        assert!(normalize_absolute_dir(r"\\?\foo\bar", "f").is_err());
        assert!(normalize_absolute_dir(r"\\?\\?\C:\x", "f").is_err());
        assert!(normalize_absolute_dir(r"\\?\", "f").is_err());
        assert!(normalize_absolute_dir(r"\\?\UNCserver\share", "f").is_err()); // UNC 后无分隔符
        assert!(normalize_absolute_dir(r"\\.\PhysicalDrive0", "f").is_err());
        assert!(normalize_absolute_dir(r"\\?\C:\a\..\b", "f").is_err());
        // \\?\C:（无根）剥后非 X:/ 形态，由绝对判定拒绝
        assert!(normalize_absolute_dir(r"\\?\C:", "f").is_err());
    }

    /// panic 回归锚：`\\?\` 后跟多字节 UTF-8 序列时，UNC 匹配的字节切片比较
    /// 不得触发 char boundary panic（str 切片 rest[..3] 在 é中/🦀 等序列上会炸）
    #[test]
    fn verbatim_with_multibyte_inner_does_not_panic() {
        // é(2字节)+中(3字节)：字节 3 边界落在「中」的中间
        assert!(normalize_absolute_dir(r"\\?\é中", "f").is_err());
        assert!(!is_absolute_path_like(r"\\?\é中"));
        assert!(validate_agent_work_dir(r"\\?\é中").is_err());
        // 🦀(4字节) 开头：字节 3 边界落在 emoji 中间；UNC 假阳性形态同测
        assert!(normalize_absolute_dir(r"\\?\🦀UNC\x", "f").is_err());
        assert!(normalize_absolute_dir(r"\\?\🦀", "f").is_err());
        // 中文目录段（非 ASCII 但合法路径成分）不 panic——首字节非盘符即 Err
        assert!(normalize_absolute_dir(r"\\?\中文\目录", "f").is_err());
    }

    #[test]
    fn normalize_absolute_dir_verbatim_unc_empty_tail() {
        // \\?\UNC\（空剩余）→ Ok("//")：与非 verbatim 输入 // 的既有放行一致
        assert_eq!(
            normalize_absolute_dir(r"\\?\UNC\", "f").expect("verbatim unc empty"),
            "//"
        );
    }

    #[test]
    fn is_absolute_path_like_handles_verbatim() {
        // 合法 verbatim（盘符/UNC）→ true
        assert!(is_absolute_path_like(r"\\?\C:\Users\dev\proj"));
        assert!(is_absolute_path_like(r"\\?\UNC\server\share\p"));
        // 非法 verbatim / 设备命名空间 → false（不是合法绝对路径形态）
        assert!(!is_absolute_path_like(r"\\?\foo\bar"));
        assert!(!is_absolute_path_like(r"\\.\PhysicalDrive0"));
        // 非 verbatim 的 UNC 不受影响
        assert!(is_absolute_path_like(r"\\srv\share\a"));
    }

    #[test]
    fn validate_agent_work_dir_verbatim_segments_count_inner() {
        // 段数按剥前缀后的内层计（? 幽灵段消失）：C:,a..g = 8 段 Ok
        let ok = r"\\?\C:\a\b\c\d\e\f\g";
        assert!(validate_agent_work_dir(ok).is_ok(), "{ok}");
        // 9 段超上限
        let too_deep = r"\\?\C:\a\b\c\d\e\f\g\h";
        assert!(validate_agent_work_dir(too_deep).is_err());
        // 合法 verbatim 整体过校验（调用方以 raw 值透传，Windows 下作 cwd）
        assert!(validate_agent_work_dir(r"\\?\C:\Users\dev\proj").is_ok());
        assert!(validate_agent_work_dir(r"\\?\UNC\server\share\p").is_ok());
        // 非法 verbatim 拒绝
        assert!(validate_agent_work_dir(r"\\?\foo\bar").is_err());
    }

    // ── validate_agent_work_dir：两形态分派 ──────────────────────────────

    #[test]
    fn validate_agent_work_dir_accepts_single_segment() {
        // 单段语义与 validate_identifier 一致（历史行为）
        assert!(validate_agent_work_dir("custom_workspace_123").is_ok());
        assert!(validate_agent_work_dir("p1").is_ok());
        assert!(validate_agent_work_dir("").is_err());
        assert!(validate_agent_work_dir("../etc").is_err());
        assert!(validate_agent_work_dir("a b").is_err());
    }

    #[test]
    fn validate_agent_work_dir_accepts_absolute_forms() {
        // 常规项目主场景：子容器内绝对路径
        assert!(validate_agent_work_dir("/home/user/web/proj_1").is_ok());
        assert!(validate_agent_work_dir("/home/user").is_ok());
        // 不限制前缀（容器即边界）；Windows / UNC 形态
        assert!(validate_agent_work_dir("/srv/data/p1").is_ok());
        assert!(validate_agent_work_dir("C:/Users/dev/proj").is_ok());
        assert!(validate_agent_work_dir("//srv/share/p1").is_ok());
        // 尾随空白容忍（trim）；中文/空格段合法（不逐段 identifier）
        assert!(validate_agent_work_dir("  /home/user/web/p1  ").is_ok());
        assert!(validate_agent_work_dir("/home/user/我的项目").is_ok());
    }

    #[test]
    fn validate_agent_work_dir_rejects_absolute_edge_cases() {
        // 裸根（段数 0）/ 穿越段 / 相对多段 / 控制字符 / 超段数
        assert!(validate_agent_work_dir("/").is_err());
        assert!(validate_agent_work_dir("//").is_err());
        assert!(validate_agent_work_dir("/a/../b").is_err());
        assert!(validate_agent_work_dir("/a/./b").is_err());
        assert!(validate_agent_work_dir("home/user/p1").is_err()); // 相对多段 → 单段分支拒 '/'
        let deep = format!(
            "/{}",
            (0..=AGENT_WORK_DIR_MAX_SEGMENTS)
                .map(|i| format!("s{i}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        assert!(validate_agent_work_dir(&deep).is_err()); // 9 段超上限
    }

    #[test]
    fn validate_agent_work_dir_for_service_dispatches_by_service_type() {
        use crate::ServiceType;
        // Computer：两形态均放行
        assert!(
            validate_agent_work_dir_for_service(
                &ServiceType::ComputerAgentRunner,
                "/home/user/web/p1"
            )
            .is_ok()
        );
        assert!(
            validate_agent_work_dir_for_service(&ServiceType::ComputerAgentRunner, "custom_dir")
                .is_ok()
        );
        // ComputerNormalProject（常规项目）：与 Computer 同臂放行绝对路径
        assert!(
            validate_agent_work_dir_for_service(
                &ServiceType::ComputerNormalProject,
                "/home/user/normalProject/p1"
            )
            .is_ok()
        );
        assert!(
            validate_agent_work_dir_for_service(&ServiceType::ComputerNormalProject, "custom_dir")
                .is_ok()
        );
        // Web/Userapp/UserappBuilder：单段现行语义，绝对路径显式拒绝
        for st in [
            ServiceType::WebAgentRunner,
            ServiceType::Userapp,
            ServiceType::UserappBuilder,
        ] {
            assert!(
                validate_agent_work_dir_for_service(&st, "custom_dir").is_ok(),
                "{st:?}"
            );
            let err = validate_agent_work_dir_for_service(&st, "/home/user/web/p1")
                .expect_err("absolute must be rejected");
            assert!(
                err.contains("only supported for ComputerAgentRunner"),
                "{st:?}: {err}"
            );
        }
    }
    /// 反例：补迁的范围作为字面量拼进 rclone 的放行规则，带 `..` 或以 `/` 开头就是越出用户
    /// 目录；这些值不能等到停完 agent、Job 跑起来才暴露。
    #[test]
    fn backfill_paths_are_clean_relative_paths_or_the_two_wildcards() {
        for ok in [
            ".",
            "*",
            ".local/share/pnpm",
            "proj-a",
            "我的 目录/x",
            &"a".repeat(WORKSPACE_BACKFILL_PATH_MAX_LEN),
        ] {
            assert!(
                validate_workspace_backfill_path(ok).is_ok(),
                "{ok:?} 应通过"
            );
        }
        let long = "a".repeat(WORKSPACE_BACKFILL_PATH_MAX_LEN + 1);
        for bad in [
            "",
            "/etc",
            "../other-user",
            "a/../../b",
            "./proj",
            "proj/",
            "proj//x",
            "proj/*/x",
            "proj?",
            "proj[1]",
            "a\\b",
            "a\nb",
            long.as_str(),
        ] {
            let Err(reason) = validate_workspace_backfill_path(bad) else {
                panic!("{bad:?} 必须被拒")
            };
            assert!(reason.contains("paths"), "{bad:?}: {reason}");
            assert!(
                !reason.contains('\n'),
                "多行输入不能把错误撑成多行: {reason:?}"
            );
        }
    }

    #[test]
    fn backfill_only_patterns_are_relative_rclone_globs() {
        for ok in ["node_modules/**", "dist/**", "core.[0-9]*", "**/vendor"] {
            assert!(
                validate_workspace_backfill_only_pattern(ok).is_ok(),
                "{ok:?} 应通过"
            );
        }
        for bad in [
            "",
            "/node_modules/**",
            "../x/**",
            "./x",
            "x//y",
            "a\\b",
            "a\u{0}b",
        ] {
            let Err(reason) = validate_workspace_backfill_only_pattern(bad) else {
                panic!("{bad:?} 必须被拒")
            };
            assert!(reason.contains("only-patterns"), "{bad:?}: {reason}");
        }
    }

    #[test]
    fn backfill_request_caps_how_many_paths_and_patterns_it_carries() {
        let mut request = crate::WorkspaceBackfill::default();
        assert!(
            request.validate().is_ok(),
            "缺省范围（顶层点目录）是合法请求"
        );

        request.paths = vec!["proj".to_string(); WORKSPACE_BACKFILL_MAX_PATHS];
        request.only = vec!["node_modules/**".to_string(); WORKSPACE_BACKFILL_MAX_ONLY_PATTERNS];
        assert!(request.validate().is_ok(), "恰好到上限要通过");

        request.paths.push("proj".to_string());
        let reason = request.validate().unwrap_err();
        assert_eq!(
            reason,
            format!(
                "backfill accepts at most {} paths, got {}",
                WORKSPACE_BACKFILL_MAX_PATHS,
                WORKSPACE_BACKFILL_MAX_PATHS + 1
            )
        );
        request.paths.pop();
        request.only.push("dist/**".to_string());
        let reason = request.validate().unwrap_err();
        assert_eq!(
            reason,
            format!(
                "backfill accepts at most {} only-patterns, got {}",
                WORKSPACE_BACKFILL_MAX_ONLY_PATTERNS,
                WORKSPACE_BACKFILL_MAX_ONLY_PATTERNS + 1
            )
        );
    }
}

/// Symbolic proof of the exact identifier byte grammar used by the public API.
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn contract_identifier_byte(byte: u8) -> bool {
        matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')
    }

    /// All 64-byte-or-shorter inputs are checked without assumptions on content.
    #[kani::proof]
    #[kani::unwind(65)]
    fn identifier_symbolic_grammar() {
        let bytes: [u8; 64] = kani::any();
        let symbolic_length: u8 = kani::any();
        kani::assume(symbolic_length <= 64);
        let length = symbolic_length as usize;

        let actual = validate_identifier_bytes(&bytes[..length]).is_ok();
        let mut expected = (1..=64).contains(&length);
        let mut index = 0usize;
        while expected && index < length {
            expected = contract_identifier_byte(bytes[index]);
            index += 1;
        }
        assert_eq!(actual, expected);
    }

    /// Cover every machine-sized length, independently of the grammar buffer.
    #[kani::proof]
    fn identifier_symbolic_length() {
        let length: usize = kani::any();
        let actual = validate_identifier_length(length).is_ok();
        let expected = (1..=64).contains(&length);
        assert_eq!(actual, expected);
    }
}
