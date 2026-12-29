//! Public file-entry methods and paths. The same leaf contract is used by
//! embedded and network proxies; a service header selects an implementation,
//! never an additional host API. Keep route/OpenAPI reverse checks in sync.

pub use axum::http::Method;
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Options,
}

impl Verb {
    pub fn method(self) -> Method {
        match self {
            Self::Get => Method::GET,
            Self::Post => Method::POST,
            Self::Put => Method::PUT,
            Self::Patch => Method::PATCH,
            Self::Delete => Method::DELETE,
            Self::Options => Method::OPTIONS,
        }
    }
    fn allows(self, method: &Method) -> bool {
        self.method() == *method || (self == Self::Get && *method == Method::HEAD)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Route {
    pub path: &'static str,
    pub verb: Verb,
}

impl Route {
    const fn new(path: &'static str, verb: Verb) -> Self {
        Self { path, verb }
    }
}

/// 沙箱文件管理路由族的路径前缀（TS nuwax-file-server 的 `/api/sandbox-files/*`，
/// 云电脑管理界面；1.6.7 起）。
pub const SANDBOX_FILES_PATH_PREFIX: &str = "/api/sandbox-files";

/// userApp 前缀判据同款的段边界形式（`/api/sandbox-files-other` 不误命中）。
const SANDBOX_FILES_PATH_PREFIX_SLASH: &str = "/api/sandbox-files/";

/// `/api/sandbox-files` 精确或 `/api/sandbox-files/*`。
///
/// 分流代理（ts_first 下主 pod 把这一族交给 Rust 转发层）与 computer 转发层
/// （定位不到目标用户即拒绝）共用这一个判据。
pub fn is_sandbox_files_path(path: &str) -> bool {
    path == SANDBOX_FILES_PATH_PREFIX || path.starts_with(SANDBOX_FILES_PATH_PREFIX_SLASH)
}

/// 是否是官方路由清单里登记的沙箱文件端点（method + path 匹配，不含未登记路径
/// 或错配方法）。分流代理的受管 agent 角色据此在全局策略之前把这 12 个端点定向到
/// TS；GET 端点按官方路由语义接受 HEAD。
///
/// 路径容忍一个尾斜杠：TS 的 Express 路由默认非 strict（`/list/` 与 `/list` 是同一条
/// 路由），按前缀转发时期这种形态可以到达 TS；精确匹配不应把它降级为“未登记”。
pub fn is_registered_sandbox_files_route(method: &Method, path: &str) -> bool {
    let path = path
        .strip_suffix('/')
        .filter(|trimmed| !trimmed.is_empty())
        .unwrap_or(path);
    ROUTES.iter().any(|route| {
        is_sandbox_files_path(route.path) && route.path == path && route.verb.allows(method)
    })
}

/// Registered file-server/container routes, RCoder UserApp facade routes,
/// documented UserApp proxy roots, and actual Swagger/static methods.
/// Wildcard tails are limited to explicitly registered static/proxy families.
pub const ROUTES: &[Route] = &[
    Route::new("/", Verb::Get),
    Route::new("/api-docs", Verb::Get),
    Route::new("/api-docs/", Verb::Get),
    Route::new("/api-docs/openapi.json", Verb::Get),
    Route::new("/api-docs/{*rest}", Verb::Get),
    Route::new("/api/build/build", Verb::Get),
    Route::new("/api/build/clear-all-log-cache", Verb::Get),
    Route::new("/api/build/get-dev-log", Verb::Get),
    Route::new("/api/build/get-log-cache-stats", Verb::Get),
    Route::new("/api/build/keep-alive", Verb::Get),
    Route::new("/api/build/list-dev", Verb::Get),
    Route::new("/api/build/parse-build-error", Verb::Post),
    Route::new("/api/build/port-pool-status", Verb::Get),
    Route::new("/api/build/restart-dev", Verb::Get),
    Route::new("/api/build/start-dev", Verb::Get),
    Route::new("/api/build/stop-dev", Verb::Get),
    Route::new("/api/computer/build-agent-package", Verb::Post),
    Route::new("/api/computer/cleanup-build-artifacts", Verb::Post),
    Route::new("/api/computer/create-workspace", Verb::Post),
    Route::new("/api/computer/create-workspace-v2", Verb::Post),
    Route::new("/api/computer/delete-workspace", Verb::Post),
    Route::new("/api/computer/download-all-files", Verb::Get),
    // 已下线：禁止在主服务暴露任意 shell 执行入口
    // Route::new("/api/computer/execute-command", Verb::Post),
    Route::new("/api/computer/files-update", Verb::Post),
    Route::new("/api/computer/fs/children", Verb::Get),
    Route::new("/api/computer/fs/mkdir", Verb::Post),
    Route::new("/api/computer/fs/rename", Verb::Post),
    Route::new("/api/computer/fs/roots", Verb::Get),
    Route::new("/api/computer/generate-file", Verb::Post),
    Route::new("/api/computer/get-file-list", Verb::Get),
    Route::new("/api/computer/get-file-meta", Verb::Post),
    Route::new("/api/computer/get-logs", Verb::Get),
    Route::new("/api/computer/import-project", Verb::Post),
    Route::new("/api/computer/init-project-template", Verb::Post),
    Route::new("/api/computer/install-project", Verb::Post),
    Route::new("/api/computer/push-skills-to-workspace", Verb::Post),
    Route::new("/api/computer/push-skills-to-workspace-v2", Verb::Post),
    Route::new("/api/computer/resolve-file", Verb::Get),
    Route::new("/api/computer/search-files", Verb::Get),
    Route::new("/api/computer/static/{user_id}/{c_id}/{*rest}", Verb::Get),
    Route::new(
        "/api/computer/static/{user_id}/{c_id}/{*rest}",
        Verb::Options,
    ),
    Route::new("/api/computer/upload-file", Verb::Post),
    Route::new("/api/computer/upload-files", Verb::Post),
    Route::new("/api/computer/zip-workspace", Verb::Post),
    Route::new("/api/git/add", Verb::Post),
    Route::new("/api/git/branch-create", Verb::Post),
    Route::new("/api/git/branch-delete", Verb::Post),
    Route::new("/api/git/branch-switch", Verb::Post),
    Route::new("/api/git/branches", Verb::Get),
    Route::new("/api/git/checkout", Verb::Post),
    Route::new("/api/git/commit", Verb::Post),
    Route::new("/api/git/diff", Verb::Post),
    Route::new("/api/git/discard", Verb::Post),
    Route::new("/api/git/file-content", Verb::Post),
    Route::new("/api/git/init", Verb::Post),
    Route::new("/api/git/log", Verb::Get),
    Route::new("/api/git/reset", Verb::Post),
    Route::new("/api/git/revert", Verb::Post),
    Route::new("/api/git/status", Verb::Get),
    Route::new("/api/git/tag-create", Verb::Post),
    Route::new("/api/git/tag-delete", Verb::Post),
    Route::new("/api/git/tags", Verb::Get),
    Route::new("/api/git/unstage", Verb::Post),
    Route::new("/api/page/static/{project_id}/{*rest}", Verb::Get),
    Route::new("/api/page/static/{project_id}/{*rest}", Verb::Options),
    Route::new("/api/project/all-files-update", Verb::Post),
    Route::new("/api/project/backup-current-version", Verb::Post),
    Route::new("/api/project/copy-project", Verb::Post),
    Route::new("/api/project/create-project", Verb::Post),
    Route::new("/api/project/delete-project", Verb::Get),
    Route::new("/api/project/export-project", Verb::Post),
    Route::new("/api/project/get-project-content", Verb::Get),
    Route::new("/api/project/get-project-content-by-version", Verb::Get),
    Route::new("/api/project/push-skills-to-workspace", Verb::Post),
    Route::new("/api/project/rollback-version", Verb::Post),
    Route::new("/api/project/specified-files-update", Verb::Post),
    Route::new("/api/project/upload-attachment-file", Verb::Post),
    Route::new("/api/project/upload-batch-files", Verb::Post),
    Route::new("/api/project/upload-project", Verb::Post),
    Route::new("/api/project/upload-single-file", Verb::Post),
    // 沙箱文件管理族（TS nuwax-file-server 1.6.7 起，云电脑管理界面）。Rust
    // file-server 未实现：登记是为了让 rcoder 主 pod 的入口放行——请求经 computer
    // 转发层送到用户容器，由容器里的 TS 服务。
    Route::new("/api/sandbox-files/config", Verb::Get),
    Route::new("/api/sandbox-files/copy", Verb::Post),
    Route::new("/api/sandbox-files/delete", Verb::Post),
    Route::new("/api/sandbox-files/download", Verb::Get),
    Route::new("/api/sandbox-files/download-multi", Verb::Post),
    Route::new("/api/sandbox-files/list", Verb::Get),
    Route::new("/api/sandbox-files/mkdir", Verb::Post),
    Route::new("/api/sandbox-files/move", Verb::Post),
    Route::new("/api/sandbox-files/rename", Verb::Post),
    Route::new("/api/sandbox-files/search", Verb::Get),
    Route::new("/api/sandbox-files/stat", Verb::Get),
    Route::new("/api/sandbox-files/upload", Verb::Post),
    Route::new("/api/v1/userapp/app-files/clear", Verb::Post),
    Route::new("/api/v1/userapp/app-files/clear-target", Verb::Get),
    Route::new("/api/v1/userapp/app-files/delete", Verb::Post),
    Route::new("/api/v1/userapp/app-files/list", Verb::Get),
    Route::new("/api/v1/userapp/app-files/upload", Verb::Post),
    Route::new("/api/v1/userapp/app-files/upload-from-url", Verb::Post),
    Route::new("/api/v1/userapp/build", Verb::Post),
    Route::new("/api/v1/userapp/db/{app_stage}/create-database", Verb::Post),
    Route::new("/api/v1/userapp/db/{app_stage}/reset-password", Verb::Post),
    Route::new(
        "/api/v1/userapp/db/{app_stage}/reset-password/recover",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/db/{app_stage}/schema/apply", Verb::Post),
    Route::new("/api/v1/userapp/db/{app_stage}/schema/export", Verb::Post),
    Route::new("/api/v1/userapp/db/schema/diff", Verb::Post),
    Route::new("/api/v1/userapp/deploy-pg/recover", Verb::Post),
    Route::new("/api/v1/userapp/dev/framework-info", Verb::Get),
    Route::new("/api/v1/userapp/dev/list", Verb::Get),
    Route::new(
        "/api/v1/userapp/dev/operations/{operation_id}/recover",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/dev/restart", Verb::Post),
    Route::new("/api/v1/userapp/dev/start", Verb::Post),
    Route::new("/api/v1/userapp/dev/stop", Verb::Post),
    Route::new("/api/v1/userapp/download-all-files", Verb::Get),
    Route::new("/api/v1/userapp/ensure-workspace", Verb::Post),
    // 已下线：禁止暴露任意 shell 执行入口
    // Route::new("/api/v1/userapp/execute-command", Verb::Post),
    Route::new("/api/v1/userapp/files-update", Verb::Post),
    Route::new("/api/v1/userapp/generate-file", Verb::Post),
    Route::new("/api/v1/userapp/get-file-list", Verb::Get),
    Route::new("/api/v1/userapp/get-file-meta", Verb::Post),
    Route::new("/api/v1/userapp/get-logs", Verb::Get),
    Route::new("/api/v1/userapp/import-project", Verb::Post),
    Route::new("/api/v1/userapp/init-project-template", Verb::Post),
    // rcoder dev 通道专用的类型化 PG 命令（取代已下线的 execute-command）：
    // 容器入口放行，但 rcoder 主服务的透传白名单与路由表都没有它，外部经 rcoder 不可达。
    Route::new("/api/v1/userapp/pg-command", Verb::Post),
    // 写命令前的能力查询与结果未知时的回执查询：rcoder 在任何 PG 写入之前先走这两条，
    // 漏放行时入口回 404，rcoder 会判成“运行镜像不支持”并让部署明确失败。
    Route::new("/api/v1/userapp/pg-command/instance", Verb::Get),
    Route::new("/api/v1/userapp/pg-command/receipt/{command_id}", Verb::Get),
    Route::new(
        "/api/v1/userapp/proxy/app/dev/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/app/dev/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/app/prod/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/app/prod/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/audio/dev/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/audio/dev/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/dbx/dev/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/dbx/dev/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/dbx/prod/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/dbx/prod/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/ime/dev/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/ime/dev/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/ttyd/dev/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/ttyd/dev/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/ttyd/prod/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/ttyd/prod/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/vnc/dev/{user_id}/{app_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/proxy/vnc/dev/{user_id}/{app_id}/{*path}",
        Verb::Get,
    ),
    Route::new("/api/v1/userapp/push-skills-to-workspace", Verb::Post),
    Route::new("/api/v1/userapp/query", Verb::Post),
    Route::new("/api/v1/userapp/resolve-file", Verb::Get),
    Route::new("/api/v1/userapp/runtime", Verb::Get),
    Route::new("/api/v1/userapp/search-files", Verb::Get),
    Route::new("/api/v1/userapp/static/{app_id}", Verb::Get),
    Route::new("/api/v1/userapp/static/{app_id}", Verb::Options),
    Route::new("/api/v1/userapp/static/{app_id}/meta", Verb::Get),
    Route::new("/api/v1/userapp/storage/{app_stage}/query", Verb::Post),
    Route::new("/api/v1/userapp/tasks/{task_id}", Verb::Get),
    Route::new("/api/v1/userapp/tasks/{task_id}/cancel", Verb::Post),
    Route::new("/api/v1/userapp/tasks/{task_id}/logs/stream", Verb::Get),
    Route::new("/api/v1/userapp/upload-file", Verb::Post),
    Route::new("/api/v1/userapp/upload-files", Verb::Post),
    Route::new("/api/v1/userapp/workspace", Verb::Post),
    Route::new("/api/v1/userapp/zip-workspace", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}", Verb::Get),
    Route::new("/api/v1/userapp/{app_id}/builder/adopt", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/delete/app", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/dev/logs/query", Verb::Post),
    Route::new(
        "/api/v1/userapp/{app_id}/dev/logs/sources/query",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/{app_id}/dev/logs/stream", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/lifecycle", Verb::Get),
    Route::new("/api/v1/userapp/{app_id}/operations/by-request", Verb::Get),
    Route::new("/api/v1/userapp/{app_id}/operations/current", Verb::Get),
    Route::new(
        "/api/v1/userapp/{app_id}/operations/{operation_id}",
        Verb::Get,
    ),
    Route::new(
        "/api/v1/userapp/{app_id}/operations/{operation_id}/retry",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/{app_id}/prod/adopt", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/recreate", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/restart", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/start", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/stop", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/update", Verb::Post),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/dbx/readiness",
        Verb::Get,
    ),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/delete", Verb::Post),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/events", Verb::Get),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/files", Verb::Get),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/files/delete",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/health", Verb::Get),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/install-project",
        Verb::Post,
    ),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/logs/query",
        Verb::Post,
    ),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/logs/sources/query",
        Verb::Post,
    ),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/logs/stream",
        Verb::Post,
    ),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/projects/confirm",
        Verb::Post,
    ),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/projects/detect",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/readiness", Verb::Get),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/recycle-policy",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/stats", Verb::Get),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/storage", Verb::Get),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/storage/clear",
        Verb::Post,
    ),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/storage/destroy",
        Verb::Post,
    ),
    Route::new("/api/v1/userapp/{app_id}/{app_stage}/upload", Verb::Post),
    Route::new(
        "/api/v1/userapp/{app_id}/{app_stage}/upload-from-url",
        Verb::Post,
    ),
    Route::new("/api/version", Verb::Get),
    Route::new("/health", Verb::Get),
];

pub fn contains_path(path: &str) -> bool {
    ROUTES
        .iter()
        .any(|route| template_matches(route.path, path))
}

/// Literal segments win over parameters, as in the real router. For example,
/// GET /userapp/{app_id} must not authorize GET /userapp/build (POST only).
pub fn allows(method: &Method, path: &str) -> bool {
    let mut best: Option<&str> = None;
    let mut permitted = false;
    for route in ROUTES {
        if !template_matches(route.path, path) {
            continue;
        }
        match best {
            None => {
                best = Some(route.path);
                permitted = route.verb.allows(method);
            }
            Some(template) => match compare_specificity(route.path, template) {
                Ordering::Greater => {
                    best = Some(route.path);
                    permitted = route.verb.allows(method);
                }
                Ordering::Equal => permitted |= route.verb.allows(method),
                Ordering::Less => {}
            },
        }
    }
    permitted
}

fn compare_specificity(left: &str, right: &str) -> Ordering {
    fn rank(segment: &str) -> u8 {
        if segment.starts_with("{*") && segment.ends_with('}') {
            0
        } else if segment.starts_with('{') && segment.ends_with('}') {
            1
        } else {
            2
        }
    }
    left.split('/')
        .skip(1)
        .map(rank)
        .cmp(right.split('/').skip(1).map(rank))
}

fn template_matches(template: &str, path: &str) -> bool {
    if !path.starts_with('/') || path.contains('?') {
        return false;
    }
    let mut expected = template.split('/').skip(1).peekable();
    let mut actual = path.split('/').skip(1);
    while let Some(segment) = expected.next() {
        if segment.starts_with("{*") && segment.ends_with('}') {
            return expected.peek().is_none() && actual.next().is_some();
        }
        let Some(value) = actual.next() else {
            return false;
        };
        if segment.starts_with('{') && segment.ends_with('}') {
            if value.is_empty() {
                return false;
            }
        } else if segment != value {
            return false;
        }
    }
    actual.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn methods_and_literal_precedence_match_the_registered_contract() {
        assert!(allows(&Method::POST, "/api/v1/userapp/build"));
        assert!(!allows(&Method::GET, "/api/v1/userapp/build"));
        assert!(allows(&Method::GET, "/api/v1/userapp/fixture"));
        assert!(allows(&Method::HEAD, "/api/v1/userapp/fixture"));
        assert!(allows(
            &Method::POST,
            "/api/v1/userapp/fixture/prod/logs/stream"
        ));
        assert!(!allows(
            &Method::GET,
            "/api/v1/userapp/fixture/prod/logs/stream"
        ));
        assert!(allows(
            &Method::GET,
            "/api/v1/userapp/fixture/prod/readiness"
        ));
        assert!(allows(&Method::POST, "/api/build/parse-build-error"));
        assert!(allows(&Method::GET, "/api/build/start-dev"));
    }

    /// rcoder 发出的每一条 pg-command 请求都要先过这份白名单才到得了容器内的 file-server。
    /// 2026-12-24 app 312 的部署失败：写命令前的能力查询和回执查询漏在白名单外，入口回
    /// 404，rcoder 据此判定“运行镜像不支持绝对期限的 PostgreSQL 写入”并让部署失败。
    #[test]
    fn every_pg_command_route_rcoder_calls_passes_the_entry() {
        use crate::pg_command_http::{
            PG_COMMAND_INSTANCE_PATH, PG_COMMAND_PATH, PG_COMMAND_RECEIPT_PATH_PREFIX,
        };
        assert!(allows(&Method::POST, PG_COMMAND_PATH));
        assert!(allows(&Method::GET, PG_COMMAND_INSTANCE_PATH));
        assert!(allows(
            &Method::GET,
            &format!("{PG_COMMAND_RECEIPT_PATH_PREFIX}3fa85f64-5717-4562-b3fc-2c963f66afa6")
        ));
        // 只放行 rcoder 实际使用的方法，不顺带打开别的入口。
        assert!(!allows(&Method::GET, PG_COMMAND_PATH));
        assert!(!allows(&Method::POST, PG_COMMAND_INSTANCE_PATH));
        assert!(!allows(
            &Method::POST,
            &format!("{PG_COMMAND_RECEIPT_PATH_PREFIX}cmd-1")
        ));
    }

    #[test]
    fn wildcards_and_options_are_confined_to_explicit_routes() {
        assert!(allows(
            &Method::GET,
            "/api/computer/static/user/computer/css/main.css"
        ));
        assert!(allows(
            &Method::OPTIONS,
            "/api/computer/static/user/computer/css/main.css"
        ));
        assert!(allows(&Method::OPTIONS, "/api/v1/userapp/static/fixture"));
        // 产物元数据预检（下载前 size 判阈值）：GET 放行；不挂 OPTIONS（容器侧
        // 路由同形态，服务端调用无 preflight——若未来浏览器直调再同步放开）
        assert!(allows(&Method::GET, "/api/v1/userapp/static/fixture/meta"));
        assert!(!allows(
            &Method::OPTIONS,
            "/api/v1/userapp/static/fixture/meta"
        ));
        assert!(!allows(
            &Method::OPTIONS,
            "/api/v1/userapp/fixture/prod/readiness"
        ));
        assert!(!allows(
            &Method::POST,
            "/api/page/static/fixture/index.html"
        ));
        assert!(allows(&Method::GET, "/api-docs/"));
        assert!(allows(&Method::GET, "/api-docs/swagger-ui.css"));
        assert!(!contains_path("/api-docs-other/internal"));
        for path in [
            "/internal/pod/ensure",
            "/api/system/file-server/stop",
            "/api/v1/admin/userapp/error-page",
            "/api/computer/unknown",
            "/api/v1/userapp/fixture/unknown",
        ] {
            assert!(!contains_path(path), "unexpected public route {path}");
        }
    }

    /// 沙箱文件管理族：按 TS 实际保留的 12 条登记（method + path）；族内没有的路径和
    /// 错配的方法不放行。
    #[test]
    fn sandbox_file_routes_are_registered_as_typescript_serves_them() {
        for (method, path) in [
            (Method::GET, "/api/sandbox-files/config"),
            (Method::GET, "/api/sandbox-files/list"),
            (Method::GET, "/api/sandbox-files/stat"),
            (Method::GET, "/api/sandbox-files/search"),
            (Method::GET, "/api/sandbox-files/download"),
            (Method::POST, "/api/sandbox-files/mkdir"),
            (Method::POST, "/api/sandbox-files/rename"),
            (Method::POST, "/api/sandbox-files/move"),
            (Method::POST, "/api/sandbox-files/copy"),
            (Method::POST, "/api/sandbox-files/delete"),
            (Method::POST, "/api/sandbox-files/upload"),
            (Method::POST, "/api/sandbox-files/download-multi"),
        ] {
            assert!(allows(&method, path), "missing {method:?} {path}");
            if method == Method::GET {
                assert!(allows(&Method::HEAD, path), "GET keeps HEAD: {path}");
            }
        }
        // TS 第二个提交去掉的接口；错配的方法
        assert!(!contains_path("/api/sandbox-files/create-file"));
        assert!(!contains_path("/api/sandbox-files/content"));
        assert!(!allows(&Method::POST, "/api/sandbox-files/list"));
        assert!(!allows(&Method::GET, "/api/sandbox-files/upload"));
        assert!(!contains_path("/api/sandbox-files"));
    }

    /// 段边界：前缀判据只认这一族。
    #[test]
    fn sandbox_file_prefix_requires_a_segment_boundary() {
        assert!(is_sandbox_files_path("/api/sandbox-files"));
        assert!(is_sandbox_files_path("/api/sandbox-files/"));
        assert!(is_sandbox_files_path("/api/sandbox-files/download-multi"));
        assert!(!is_sandbox_files_path("/api/sandbox-files-other/list"));
        assert!(!is_sandbox_files_path("/api/computer/get-file-list"));
    }

    /// 受管 agent 的强制 TS 判定只认官方清单里的 12 条 method+path。
    #[test]
    fn registered_sandbox_file_routes_match_method_and_path_exactly() {
        assert!(is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files/list"
        ));
        assert!(is_registered_sandbox_files_route(
            &Method::HEAD,
            "/api/sandbox-files/config"
        ));
        assert!(is_registered_sandbox_files_route(
            &Method::POST,
            "/api/sandbox-files/upload"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::POST,
            "/api/sandbox-files/list"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files/upload"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files/create-file"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files-other/list"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/computer/fs/roots"
        ));
    }

    /// TS 的 Express 路由默认非 strict：尾斜杠形态与无尾斜杠是同一条登记路由
    /// （按前缀转发时期可达 TS）；错配方法与未登记路径不因尾斜杠变成已登记。
    #[test]
    fn registered_sandbox_file_routes_tolerate_one_trailing_slash() {
        assert!(is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files/list/"
        ));
        assert!(is_registered_sandbox_files_route(
            &Method::POST,
            "/api/sandbox-files/upload/"
        ));
        assert!(is_registered_sandbox_files_route(
            &Method::HEAD,
            "/api/sandbox-files/config/"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::POST,
            "/api/sandbox-files/list/"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files/create-file/"
        ));
        // 裸前缀（带不带尾斜杠）与多个尾斜杠都不是登记端点
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files/"
        ));
        assert!(!is_registered_sandbox_files_route(
            &Method::GET,
            "/api/sandbox-files/list//"
        ));
    }
}
