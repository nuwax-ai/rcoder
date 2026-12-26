//! userApp 转发分流契约常量（rcoder 转发层与容器内 file-server 共用——
//! 按"跨 crate 契约定义在 shared_types"约定收口，消除两侧各自定义的漂移面）。

/// userApp 场景标记 header（反向代理/Java 注入）：值 [`SERVICE_TYPE_USERAPP`] 时
/// rcoder 拦截层短路转发到该 app 的开发容器，容器内 computer handler 据此切换
/// workspace 到开发卷。HTTP header 名小写（HTTP/1.1 大小写不敏感）。
pub const SERVICE_TYPE_HEADER: &str = "x-service-type";

/// 工作空间定位类型 header（对齐 TS 88a1827：`x-workspace-type`，值 userApp/
/// pageApp/normalProject/taskAgent，大小写不敏感归一）。与
/// [`SERVICE_TYPE_HEADER`]（容器运行时类型，路由分流用）语义分离：workspace
/// 定位一律读本 header；滚动升级窗口内 [`SERVICE_TYPE_HEADER`] 作为回退
/// 兼容通道（显式有意的镜像偏离，TS 侧无回退）。
pub const WORKSPACE_TYPE_HEADER: &str = "x-workspace-type";

/// userApp 场景标记值（与 /api/v1/userapp 前缀对齐；chat body 的 `service_type`
/// 字段同词表）。匹配不区分大小写（[`is_userapp_service_type_value`] 归一后比较），
/// 但推荐 wire 上一律传全小写 `userapp`。
pub const SERVICE_TYPE_USERAPP: &str = "userapp";

/// pageApp 场景标记值（对齐 TS 1.4.5 `SERVICE_TYPE.PAGEAPP`，驼峰值）。
pub const SERVICE_TYPE_PAGE_APP: &str = "pageApp";

/// normalProject（常规项目，主容器共享工作区）标记值（对齐 TS 1.4.5
/// `SERVICE_TYPE.NORMAL_PROJECT`；工作区 `{CWS}/{userId}/NormalProject/{projectId}`，
/// projectId 复用 `x-app-id`/`appId` 通道传递）。
pub const SERVICE_TYPE_NORMAL_PROJECT: &str = "normalProject";

/// taskAgent（通用智能体/缺省类型）标记值（对齐 TS 1.4.5
/// `SERVICE_TYPE.TASK_AGENT`；TS 终态无 `general` 兼容，未匹配值回落本档）。
pub const SERVICE_TYPE_TASK_AGENT: &str = "taskAgent";

/// `x-service-type` 值归一化后的服务场景类型（对齐 TS `resolveServiceContext`
/// 的 `normalizedType`：大小写不敏感匹配四值词表，未匹配 → None，调用方按
/// 缺省 [`ComputerServiceKind::TaskAgent`] 处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputerServiceKind {
    /// userApp（子容器，工作区切开发卷 `{UWS}/{appId}`）。
    Userapp,
    /// pageApp（主容器，工作区沿用 `{CWS}/{userId}/{cId}`）。
    PageApp,
    /// normalProject（主容器共享工作区 `{CWS}/{userId}/NormalProject/{projectId}`）。
    NormalProject,
    /// taskAgent（通用智能体，`{CWS}/{userId}/{cId}`；缺省档）。
    TaskAgent,
}

/// 把 `x-service-type` 原始值归一化为 [`ComputerServiceKind`]。
///
/// trim + ASCII 小写后与四值词表匹配（`PageApp`/`NormalProject` 等驼峰变体
/// 与全小写变体均命中，对齐 TS `Object.values(SERVICE_TYPE).find(...)` 大小写
/// 不敏感归一）。未匹配（含空值）返回 `None`——由调用方决定缺省语义（TS 缺省
/// taskAgent，无 general 兼容）。
pub fn normalize_computer_service_type(value: &str) -> Option<ComputerServiceKind> {
    let key = value.trim();
    [
        (SERVICE_TYPE_USERAPP, ComputerServiceKind::Userapp),
        (SERVICE_TYPE_PAGE_APP, ComputerServiceKind::PageApp),
        (
            SERVICE_TYPE_NORMAL_PROJECT,
            ComputerServiceKind::NormalProject,
        ),
        (SERVICE_TYPE_TASK_AGENT, ComputerServiceKind::TaskAgent),
    ]
    .into_iter()
    .find(|(wire, _)| key.eq_ignore_ascii_case(wire))
    .map(|(_, kind)| kind)
}

/// 判断 `x-service-type` header 值是否标记 userApp 场景。
///
/// 值经 trim + ASCII 小写归一后与 [`SERVICE_TYPE_USERAPP`] 比较——`userapp` /
/// `Userapp` / `USERAPP` 等大小写变体均命中（Java 侧约定不区分大小写）。
/// 三个消费点（rcoder computer_intercept、file-server-proxy 60000 分流、
/// 容器内 file-server scope 注入）统一走本函数，禁止各自重写比较逻辑。
pub fn is_userapp_service_type_value(value: &str) -> bool {
    normalize_computer_service_type(value) == Some(ComputerServiceKind::Userapp)
}

/// 判断 `x-service-type` 值是否标记 computer 域（taskAgent / normalProject）。
///
/// 60000 分流代理（`file_server_proxy` 的 `ts_first` 策略）据此把 computer 域流量
/// 导向 Rust 上游：per-agent RBD 下用户工作区只在 agent 容器里，TS 侧读不到——
/// 这些请求必须进 rcoder 的转发层（RBD 用户转发进容器，shared 用户本地读共享卷）。
/// userApp 由 [`is_userapp_service_type_value`] 单独判定；pageApp（web 域）不在本集合，
/// 继续走 TS。
///
/// 两套词表都认：Java 下发的容器运行时类型（`computer-agent-runner` /
/// `computer-normal-project`，[`crate::ServiceType`] 的 wire 值）与工作空间类型
/// （`taskAgent` / `normalProject`）——同一物理容器的两种叫法。
pub fn is_computer_domain_service_type_value(value: &str) -> bool {
    matches!(
        normalize_computer_service_type(value),
        Some(ComputerServiceKind::TaskAgent | ComputerServiceKind::NormalProject)
    ) || value
        .trim()
        .parse::<crate::ServiceType>()
        .is_ok_and(crate::ServiceType::is_computer_family)
}

/// 开发容器定位 header：Java 调 rcoder 主服务的所有 userApp 请求统一携带，
/// rcoder 零 body 解析定位 per-app 开发容器（multipart/SSE 全覆盖）。
pub const APP_ID_HEADER: &str = "x-app-id";

/// 用户维度定位 header（per-agent RBD 转发层）：computer 会话的文件/构建请求
/// 由 Java（`WorkspaceServiceSupport.applyContainerRouteHeaders`，集成阶段补一行）
/// 或测试脚本注入，rcoder 据此定位目标 agent 容器，零 body 解析（multipart/SSE
/// 全覆盖）。三级 fallback 之一：header > GET query `userId` > static 路径段
/// （`/api/computer/static/{user_id}/...`，分享链路浏览器直出场景天然无 header）。
/// 值为平台 user_id（与共享卷子目录、per-agent PVC 名同键），白名单校验
/// （`validate_identifier`）在转发层做——header 原样进容器标识，含 `/` 即越界。
pub const USER_ID_HEADER: &str = "x-user-id";

/// dev/prod 阶段分派 header（文件操作转发目标）：`dev`（缺省，开发容器 builder）
/// / `prod`（生产运行容器，唤醒后转发其 :60000）。与 pod 接口族 `app_stage`
/// 字段同词表——同一 app_id 可同时存在 builder 与生产 Deployment，必须显式区分。
pub const APP_STAGE_HEADER: &str = "x-app-stage";

/// 用户维度工作目录 header（对齐 TS nuwax-file-server 1.4.5 `resolveServiceContext`，
/// 原名 `x-workspace-dir` 随 f979df7→00134aa 改名）：Java/前端注入，值为一跨平台
/// 绝对路径（POSIX `/a/b`、Windows 盘符 `C:/a/b`、UNC `//server/share/a/b`）。
/// computer 域工作区定位收口（file-server `computer_root_for_request`）据此把
/// 工作区切到该目录——优先认传入（高于 `X-Service-Type` 分流与默认规则）；
/// 合法性（绝对/无点段/长度/控制字符）由收口处 `normalize_workspace_path`
/// （file-server 侧）fail-fast 校验，header 本身不做归一。与 body/query 的
/// `workspacePath` 字段同语义（header 优先）。
pub const WORKSPACE_PATH_HEADER: &str = "x-workspace-path";

/// [`APP_STAGE_HEADER`] 的值：开发阶段（UserappBuilder 开发容器）。
pub const APP_STAGE_DEV: &str = "dev";

/// [`APP_STAGE_HEADER`] 的值：生产阶段（Userapp 运行容器）。
pub const APP_STAGE_PROD: &str = "prod";

/// 文件服务请求携带的容器规格 header：内存上限（字节，十进制数字，可带小数）。
/// computer 域转发层在容器不存在时用它与 `/computer/pod/ensure` 请求体同一套合并语义
/// 唤醒容器；不带或空串等同没带，回落 `kubernetes_config` 配置默认。
pub const RESOURCE_MEMORY_HEADER: &str = "x-resource-memory";

/// 文件服务请求携带的容器规格 header：CPU 核心数（可小数）。
pub const RESOURCE_CPU_HEADER: &str = "x-resource-cpu";

/// 文件服务请求携带的容器规格 header：磁盘空间（per-agent RBD 卷 / PVC 容量，
/// `<数字><单位>` 格式；取值与 `/computer/pod/ensure` 请求体 `storage_size` 一致）。
pub const RESOURCE_STORAGE_HEADER: &str = "x-resource-storage";

/// 文件服务请求携带的容器规格 header：交换空间上限（字节，格式同 memory）。
pub const RESOURCE_SWAP_HEADER: &str = "x-resource-swap";

/// 从请求头解析文件服务携带的容器规格。
///
/// 返回 `Ok(None)` 表示四个规格头全部缺失或值为空白（走配置默认）；只做格式解析，
/// 范围校验由调用方用与 `/pod/ensure` 同一套 `validate_resource_limits` 完成。
/// 头名大小写不敏感（`HeaderMap` 查找本身归一）；数字字段要求有限且非负；
/// `storage_size` 保留 trim 后的原始 quantity 字符串，交给范围校验判断格式。
pub fn parse_resource_limit_headers(
    headers: &axum::http::HeaderMap,
) -> Result<Option<crate::ServiceResourceLimits>, String> {
    fn header_text<'a>(
        headers: &'a axum::http::HeaderMap,
        name: &str,
    ) -> Result<Option<&'a str>, String> {
        let Some(value) = headers.get(name) else {
            return Ok(None);
        };
        let text = value
            .to_str()
            .map_err(|_| format!("header {name} must be visible ASCII"))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(trimmed))
    }

    fn header_number(headers: &axum::http::HeaderMap, name: &str) -> Result<Option<f64>, String> {
        let Some(text) = header_text(headers, name)? else {
            return Ok(None);
        };
        let number = text
            .parse::<f64>()
            .map_err(|_| format!("header {name} must be a finite non-negative number"))?;
        if !number.is_finite() || number < 0.0 {
            return Err(format!(
                "header {name} must be a finite non-negative number"
            ));
        }
        Ok(Some(number))
    }

    let memory = header_number(headers, RESOURCE_MEMORY_HEADER)?;
    let cpu = header_number(headers, RESOURCE_CPU_HEADER)?;
    let swap = header_number(headers, RESOURCE_SWAP_HEADER)?;
    let storage_size = header_text(headers, RESOURCE_STORAGE_HEADER)?.map(str::to_string);

    if memory.is_none() && cpu.is_none() && swap.is_none() && storage_size.is_none() {
        return Ok(None);
    }
    Ok(Some(crate::ServiceResourceLimits {
        memory,
        cpu,
        swap,
        storage_size,
        ephemeral_storage_limit: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// chat body 的 service_type 词表必须覆盖 X-Service-Type header 规范词
    /// （chat 分支与转发分流共用 `userapp` 标记）——header 契约词必须能解析为
    /// `ServiceType::Userapp`（chat body 字段复用容器族 ServiceType，单一词表），
    /// 一处改名另一处漂移即在此报红。
    #[test]
    fn chat_scope_wire_matches_header_value() {
        assert_eq!(
            SERVICE_TYPE_USERAPP
                .parse::<crate::ServiceType>()
                .expect("header 词须在词表内"),
            crate::ServiceType::Userapp,
            "SERVICE_TYPE_USERAPP 与 ServiceType::Userapp 词表归属漂移"
        );
    }

    /// pod 接口族 app_stage 值域与转发层 x-app-stage 值域同词表（dev/prod）。
    #[test]
    fn app_stage_values_match_pod_field_vocabulary() {
        assert_eq!(APP_STAGE_DEV, "dev");
        assert_eq!(APP_STAGE_PROD, "prod");
    }

    /// x-service-type 值匹配：大小写不敏感 + 前后空白容忍；非 userapp 值不命中。
    #[test]
    fn service_type_value_matching_is_case_insensitive() {
        assert!(is_userapp_service_type_value("userapp"));
        assert!(is_userapp_service_type_value("Userapp"));
        assert!(is_userapp_service_type_value("USERAPP"));
        assert!(is_userapp_service_type_value("  userapp  "));
        assert!(!is_userapp_service_type_value("user-app"));
        assert!(!is_userapp_service_type_value("computer-agent-runner"));
        assert!(!is_userapp_service_type_value(""));
    }

    /// computer 域判定：Java 的容器运行时类型与工作空间类型两套词都命中；
    /// userApp/pageApp/web 容器与空值不命中（60000 分流据此决定是否进转发层）。
    #[test]
    fn computer_domain_service_type_value_matches_both_vocabularies() {
        for value in [
            "computer-agent-runner",
            "computer-normal-project",
            "taskAgent",
            "normalProject",
            "  TASKAGENT  ",
        ] {
            assert!(is_computer_domain_service_type_value(value), "{value}");
        }
        for value in [
            "userapp",
            "pageApp",
            "web-agent-runner",
            "normalProjectX",
            "general",
            "",
        ] {
            assert!(!is_computer_domain_service_type_value(value), "{value}");
        }
    }

    /// 四值词表归一化：驼峰与全小写变体均命中，未匹配（含 general 旧值）→ None
    /// （对齐 TS 1.4.5 `normalizedType`——general 兼容已在 TS 6321f7e 删除）。
    #[test]
    fn normalize_computer_service_type_matches_full_vocabulary() {
        use ComputerServiceKind as K;
        for (raw, expected) in [
            ("userapp", K::Userapp),
            ("Userapp", K::Userapp),
            (" pageApp ", K::PageApp),
            ("pageapp", K::PageApp),
            ("PageApp", K::PageApp),
            ("normalProject", K::NormalProject),
            ("NormalProject", K::NormalProject),
            ("normalproject", K::NormalProject),
            ("taskAgent", K::TaskAgent),
            ("TASKAGENT", K::TaskAgent),
        ] {
            assert_eq!(
                normalize_computer_service_type(raw),
                Some(expected),
                "raw value {raw:?} must normalize to {expected:?}"
            );
        }
        // 未匹配（含 general 旧值、编排层枚举值、空串）→ None（缺省由调用方定）
        for raw in ["general", "generalAgent", "user-app", "", "  "] {
            assert_eq!(
                normalize_computer_service_type(raw),
                None,
                "raw value {raw:?} must not match the vocabulary"
            );
        }
    }

    /// userApp 分派 header 名族统一小写 `x-` 前缀（HTTP/1.1 大小写不敏感，
    /// HeaderMap 归一小写比较——一处改名另一处漂移即在此报红）。
    #[test]
    fn userapp_dispatch_headers_share_x_prefix() {
        assert_eq!(SERVICE_TYPE_HEADER, "x-service-type");
        assert_eq!(APP_ID_HEADER, "x-app-id");
        assert_eq!(APP_STAGE_HEADER, "x-app-stage");
    }

    /// 用户维度工作目录 header 名与 TS `resolveServiceContext` 读取的 header 名
    /// 逐字一致（对齐 nuwax-file-server 1.4.5，00134aa 自 `x-workspace-dir`
    /// 改名）——一侧改名另一侧漂移即在此报红。
    #[test]
    fn workspace_path_header_matches_ts_contract() {
        assert_eq!(WORKSPACE_PATH_HEADER, "x-workspace-path");
    }

    fn resource_headers(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn parses_all_resource_limit_headers_and_trims_values() {
        let headers = resource_headers(&[
            ("X-Resource-Memory", " 6442450944 "),
            ("x-resource-cpu", "4.5"),
            ("x-resource-swap", "12884901888"),
            ("x-resource-storage", " 100Gi "),
        ]);
        let limits = parse_resource_limit_headers(&headers)
            .expect("valid headers")
            .expect("some limits");
        assert_eq!(limits.memory, Some(6442450944.0));
        assert_eq!(limits.cpu, Some(4.5));
        assert_eq!(limits.swap, Some(12884901888.0));
        assert_eq!(limits.storage_size.as_deref(), Some("100Gi"));
        assert_eq!(limits.ephemeral_storage_limit, None);
    }

    #[test]
    fn parses_partial_and_empty_resource_limit_headers() {
        let partial = resource_headers(&[("x-resource-memory", "6442450944")]);
        let limits = parse_resource_limit_headers(&partial)
            .expect("partial headers")
            .expect("some limits");
        assert_eq!(limits.memory, Some(6442450944.0));
        assert_eq!(limits.cpu, None);
        assert_eq!(limits.swap, None);
        assert_eq!(limits.storage_size, None);

        for pairs in [
            vec![],
            vec![("x-resource-memory", "   ")],
            vec![
                ("x-resource-memory", ""),
                ("x-resource-cpu", " "),
                ("x-resource-swap", ""),
                ("x-resource-storage", "\t"),
            ],
        ] {
            assert!(
                parse_resource_limit_headers(&resource_headers(&pairs))
                    .expect("empty headers are valid")
                    .is_none(),
                "{pairs:?}"
            );
        }
    }

    #[test]
    fn rejects_malformed_resource_limit_numbers() {
        for (header, value) in [
            (RESOURCE_MEMORY_HEADER, "abc"),
            (RESOURCE_CPU_HEADER, "-1"),
            (RESOURCE_SWAP_HEADER, "NaN"),
            (RESOURCE_MEMORY_HEADER, "inf"),
        ] {
            let headers = resource_headers(&[(header, value)]);
            let error = parse_resource_limit_headers(&headers)
                .expect_err("malformed number must be rejected");
            assert!(error.contains(header), "{error}");
        }
    }

    #[test]
    fn rejects_non_ascii_resource_limit_header_value() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            RESOURCE_CPU_HEADER,
            axum::http::HeaderValue::from_bytes(b"\xff").unwrap(),
        );
        assert!(parse_resource_limit_headers(&headers).is_err());
    }

    #[test]
    fn storage_quantity_format_is_left_to_range_validation() {
        let headers = resource_headers(&[(RESOURCE_STORAGE_HEADER, "bad")]);
        let limits = parse_resource_limit_headers(&headers)
            .expect("parser only checks header syntax")
            .expect("some limits");
        assert_eq!(limits.storage_size.as_deref(), Some("bad"));
    }
}
