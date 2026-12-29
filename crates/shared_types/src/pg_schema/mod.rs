//! UserApp PG 库表结构对比的数据契约：结构模型（[`model`]）、执行计划（[`plan`]）、
//! HTTP 请求/响应（[`http`]）、部署链自动对齐的选项与报告（[`sync`]）。
//!
//! 纯数据类型（serde + utoipa），不依赖 SQL 解析器；解析、diff 与 DDL 生成在
//! `pg-schema-diff` crate，执行 pipeline 在 `pg-schema-diff::sync`，HTTP 编排在
//! `rcoder-engine::userapp_forward::db_schema`。

pub mod http;
pub mod model;
pub mod plan;
pub mod sql_filter;
pub mod sync;

pub use model::{IgnoredStatement, QualifiedName, SchemaModel};
pub use plan::{ChangeKind, DiffSummary, ObjectKind, Risk, SchemaChange, SchemaPlan};
pub use sql_filter::{DroppedStatement, SqlFilterPlan, UnknownStatement};
pub use sync::{SchemaSyncOptions, SchemaSyncReport, SchemaSyncSkipped, SchemaSyncStage};
