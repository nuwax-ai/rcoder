//! UserApp PG 库表结构对比的数据契约：结构模型（[`model`]）、执行计划（[`plan`]）、
//! HTTP 请求/响应（[`http`]）。
//!
//! 纯数据类型（serde + utoipa），不依赖 SQL 解析器；解析、diff 与 DDL 生成在
//! `pg-schema-diff` crate，HTTP 编排在 `rcoder-engine::userapp_forward::db_schema`。

pub mod http;
pub mod model;
pub mod plan;

pub use model::{IgnoredStatement, QualifiedName, SchemaModel};
pub use plan::{ChangeKind, DiffSummary, ObjectKind, Risk, SchemaChange, SchemaPlan};
