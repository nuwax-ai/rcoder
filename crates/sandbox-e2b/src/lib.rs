//! E2B 兼容沙箱门面：协议适配层。
//!
//! 只做解码、校验和映射，经 `shared_types::sandbox` 的窄 trait 接触核心（实现在
//! rcoder-engine，由组合根注入）。本 crate 不依赖引擎，也不认识具体的管理器类型。
//!
//! - 控制面 [`routes`]：独立鉴权链——控制面用 e2b API key（`X-API-Key`），不与 rcoder
//!   服务级 key 混用（对应路径已在 ApiKeyValidator 前缀豁免）。
//! - 数据面 [`data_plane_guard`]：由宿主挂在最外层。请求带 `E2b-Sandbox-Id` 头，或走
//!   `/sandboxes/{id}/{port}/...` 时短路进流式代理，不进入宿主的路由树——/health、/files
//!   的同名冲突由此消解。
//!
//! 路由自身不做 feature 门控；挂不挂由宿主决定（http-server 只在 `kubernetes` feature 下挂载）。
//! [`document`] 是这些路由的 OpenAPI 文档，由宿主合进主文档。

mod guard;
mod handlers;
mod openapi;
mod routes;

pub use guard::data_plane_guard;
pub use openapi::document;
pub use routes::{SandboxCore, SandboxDeps, routes};
