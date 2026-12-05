//! OpenSandbox 兼容沙箱门面：协议适配层。
//!
//! 只做解码、校验和映射，经 `shared_types::sandbox` 的窄 trait（`OpensandboxControl`、
//! `OpensandboxDataPlane`）接触核心；实现在 rcoder-engine，由组合根注入。本 crate 不依赖引擎，
//! 也不认识具体的管理器类型。
//!
//! - 控制面 [`routes`]：`/v1/sandboxes…`（含 metadata 合并与诊断），鉴权用 `OPEN-SANDBOX-API-KEY` 头。
//! - 数据面 [`data_plane_guard`]：`/sandboxes/{id}/port/{port}/…`，凭据在
//!   `OpenSandbox-Secure-Access` 头里；方法 + 精确路径白名单，白名单之外一律不拨号。
//!
//! 契约对照的是钉版 release-1.2.1（服务端 `db708c21`）。与上游有意不同的地方都写在对应的
//! handler 或 [`guard`] 的文档里；数据面怎么送在 sandbox-transport（协议无关），这里只有
//! OpenSandbox 的解析、授权和错误文案。
//!
//! 路由自身不做 feature 门控；挂不挂由宿主决定。[`document`] 是这些路由的 OpenAPI 文档。

mod diagnostics;
mod error;
mod guard;
mod handlers;
mod labels;
mod openapi;
mod quantity;
mod routes;
mod validation;
mod wire;

pub use guard::data_plane_guard;
pub use openapi::document;
pub use routes::{OpensandboxCore, OpensandboxDeps, routes};
