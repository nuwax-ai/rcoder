//! UserApp PG 库表结构模型：快照重放后的统一表示，以及 diff 计划。
//!
//! 纯数据契约（serde + utoipa），不依赖任何 SQL 解析器：由 `pg-schema-diff` 产出，
//! rcoder-engine 透传给 HTTP 调用方。所有名称都已归一化（未加引号的标识符折叠小写、
//! `pg_catalog.` 前缀去掉、未限定名补 schema），比较即结构比较。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// schema + 对象名。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct QualifiedName {
    pub schema: String,
    pub name: String,
}

impl QualifiedName {
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
        }
    }

    /// 恒加双引号的展示形式 `"schema"."name"`（可安全嵌入 DDL）。
    pub fn display(&self) -> String {
        format!(
            "{}.{}",
            crate::pg_utils::pg_quote_ident(&self.schema),
            crate::pg_utils::pg_quote_ident(&self.name)
        )
    }
}

/// 表达式：规范化文本 + 结构指纹。
///
/// 相等、排序与哈希都只看 `fingerprint`：`sql` 是渲染结果，同一结构可能有两种
/// 写法（`NOT BETWEEN` 与 `NOT (x >= a AND x <= b)`），指纹才是身份。
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PgExpr {
    /// 规范化 SQL 文本（解析树 deparse），可直接嵌入 DDL。
    pub sql: String,
    /// 解析树去掉位置信息、归一化后的 sha256，用于结构比较。
    pub fingerprint: String,
}

impl PartialEq for PgExpr {
    fn eq(&self, other: &Self) -> bool {
        self.fingerprint == other.fingerprint
    }
}

impl Eq for PgExpr {}

impl std::hash::Hash for PgExpr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.fingerprint.hash(state);
    }
}

impl PartialOrd for PgExpr {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PgExpr {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.fingerprint.cmp(&other.fingerprint)
    }
}

/// 数据类型：名称链（已去 `pg_catalog.`）、typmod、数组维度。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgType {
    /// 例如 `["int4"]`、`["public", "order_kind"]`。
    pub names: Vec<String>,
    /// `numeric(12,2)` 的 `12,2`。
    pub typmods: Vec<PgExpr>,
    /// `text[]` 为 1，`int4[][]` 为 2。
    pub array_depth: u8,
}

impl PgType {
    /// 可嵌入 DDL 的类型文本，如 `numeric(12, 2)[]`。
    pub fn display(&self) -> String {
        let mut out = self
            .names
            .iter()
            .map(|part| crate::pg_utils::pg_quote_ident_auto(part))
            .collect::<Vec<_>>()
            .join(".");
        if !self.typmods.is_empty() {
            let mods = self
                .typmods
                .iter()
                .map(|m| m.sql.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("({mods})"));
        }
        for _ in 0..self.array_depth {
            out.push_str("[]");
        }
        out
    }
}

/// identity 列的生成方式。
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum IdentityKind {
    Always,
    ByDefault,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    Default,
    Asc,
    Desc,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NullsOrdering {
    Default,
    First,
    Last,
}

/// 索引 / 约束 / 分区键中的一个元素：列名或表达式。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum IndexTarget {
    Column { name: String },
    Expression { expr: PgExpr },
}

/// 索引列：目标 + 操作符类 + 排序 + NULL 位置。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct IndexColumn {
    /// 元素类型：`column`（列名）或 `expression`（表达式）。
    pub target: IndexTarget,
    /// 操作符类（已去 schema 限定；缺省为 None）。
    pub opclass: Option<String>,
    /// 排序：`default` / `asc` / `desc`。
    pub ordering: SortOrder,
    /// NULL 位置：`default` / `first` / `last`。
    pub nulls: NullsOrdering,
}

/// 索引定义（独立索引与 PK/UNIQUE/EXCLUDE 约束共用）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct IndexDef {
    /// 访问方法，缺省 `btree`。
    pub method: String,
    pub columns: Vec<IndexColumn>,
    pub include: Vec<String>,
    pub predicate: Option<PgExpr>,
    /// `WITH (...)` 选项（值已去引号）。
    pub with: BTreeMap<String, String>,
    pub unique: bool,
    pub nulls_not_distinct: bool,
}

/// 独立索引（`CREATE INDEX`）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgIndex {
    pub schema: String,
    pub name: String,
    pub table: QualifiedName,
    #[serde(flatten)]
    pub def: IndexDef,
    /// `CREATE INDEX ... ON ONLY`：不递归到分区子表。
    pub only: bool,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintKind {
    PrimaryKey,
    Unique,
    Check,
    ForeignKey,
    Exclusion,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ForeignKeyAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ForeignKeyMatch {
    Simple,
    Full,
    Partial,
}

/// 外键引用目标。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct ForeignKeyRef {
    pub table: QualifiedName,
    pub columns: Vec<String>,
    /// 更新动作：`no_action` / `restrict` / `cascade` / `set_null` / `set_default`。
    pub on_update: ForeignKeyAction,
    /// 删除动作：`no_action` / `restrict` / `cascade` / `set_null` / `set_default`。
    pub on_delete: ForeignKeyAction,
    /// 匹配方式：`simple` / `full` / `partial`。
    pub match_type: ForeignKeyMatch,
}

/// 表约束（列级 PK/UNIQUE/REFERENCES/CHECK 已合并为单列表约束）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgConstraint {
    /// 约束类型：`primary_key` / `unique` / `check` / `foreign_key` / `exclusion`。
    pub kind: ConstraintKind,
    /// 显式命名时为 Some；None 表示未命名（按 PG 默认规则取名）。
    pub name: Option<String>,
    /// true = 名字由 PG 默认规则生成（`t_pkey` 等），比较时不作为身份。
    #[serde(default)]
    pub name_is_generated: bool,
    /// PK/UNIQUE/FK/EXCLUDE 的列；CHECK 为空。
    pub columns: Vec<IndexColumn>,
    /// CHECK 表达式。
    pub expression: Option<PgExpr>,
    pub foreign_key: Option<ForeignKeyRef>,
    pub deferrable: bool,
    pub initially_deferred: bool,
    pub nulls_not_distinct: bool,
    /// CHECK 约束的 `NO INHERIT`（不向子表传播）。
    #[serde(default)]
    pub no_inherit: bool,
    /// `NOT VALID`（CHECK/FK 约束未校验存量数据）。
    #[serde(default)]
    pub not_valid: bool,
    /// PK/UNIQUE/EXCLUDE 的索引属性（方法、INCLUDE、WITH、谓词），不含列。
    pub index: Option<IndexDef>,
}

/// identity 列的隐式序列选项（未写的按列类型默认值补齐，与 pg_dump 的显式输出等价）。
/// 序列名不参与比较：PG 默认命名 `<表>_<列>_seq`，显式改名不追踪。
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
pub struct IdentitySequence {
    pub start: i64,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub cache: i64,
    pub cycle: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgColumn {
    pub name: String,
    pub data_type: PgType,
    pub not_null: bool,
    pub default: Option<PgExpr>,
    /// identity 生成方式：`always` / `by_default`。
    pub identity: Option<IdentityKind>,
    /// identity 隐式序列的有效选项（有 identity 时恒为 Some）。
    pub identity_sequence: Option<IdentitySequence>,
    /// `GENERATED ALWAYS AS (...) STORED`。
    pub generated: Option<PgExpr>,
    pub collation: Option<String>,
    /// `serial` 展开出的归属序列（非 serial 为 None）。
    pub serial_sequence: Option<QualifiedName>,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TableKind {
    Ordinary,
    Unlogged,
    Partitioned,
    PartitionOf,
    Inherits,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PartitionStrategy {
    Range,
    List,
    Hash,
}

/// 分区键（`PARTITION BY ...` 的列/表达式列表）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PartitionSpec {
    /// 分区策略：`range` / `list` / `hash`。
    pub strategy: PartitionStrategy,
    pub key: Vec<IndexColumn>,
}

/// 分区边界（`FOR VALUES ...` / `DEFAULT`）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PartitionBound {
    pub is_default: bool,
    pub lower: Vec<PgExpr>,
    pub upper: Vec<PgExpr>,
    pub lower_inclusive: bool,
    pub upper_inclusive: bool,
    pub list_values: Vec<PgExpr>,
    pub modulus: Option<i64>,
    pub remainder: Option<i64>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgTable {
    pub schema: String,
    pub name: String,
    /// 表形态：`ordinary` / `unlogged` / `partitioned` / `partition_of` / `inherits`。
    pub kind: TableKind,
    /// `WITH (...)` 存储参数（值已去引号）。
    pub options: BTreeMap<String, String>,
    /// 按定义顺序。
    pub columns: Vec<PgColumn>,
    /// 按结构键排序，便于比较。
    pub constraints: Vec<PgConstraint>,
    /// 解析时忽略的表级属性（统计/存储/表空间等，二期），仅用于提醒。
    #[serde(default)]
    pub ignored_attributes: Vec<String>,
    pub partition_key: Option<PartitionSpec>,
    pub partition_parent: Option<QualifiedName>,
    pub partition_bound: Option<PartitionBound>,
    pub inherits: Vec<QualifiedName>,
    /// `ALTER TABLE … ENABLE ROW LEVEL SECURITY` 已执行。
    #[serde(default)]
    pub rls_enabled: bool,
    /// `ALTER TABLE … FORCE ROW LEVEL SECURITY` 已执行。
    #[serde(default)]
    pub rls_forced: bool,
}

/// 序列（含 serial 展开出的归属序列）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgSequence {
    pub schema: String,
    pub name: String,
    /// `int2`/`int4`/`int8`，缺省 `int8`。
    pub data_type: String,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub start: i64,
    pub cache: i64,
    pub cycle: bool,
    /// `OWNED BY table.column`；独立序列为 None。
    pub owned_by: Option<ColumnRef>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct ColumnRef {
    pub table: QualifiedName,
    pub column: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgEnum {
    pub schema: String,
    pub name: String,
    pub labels: Vec<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgDomain {
    pub schema: String,
    pub name: String,
    pub base_type: PgType,
    pub not_null: bool,
    pub default: Option<PgExpr>,
    pub checks: Vec<PgConstraint>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgExtension {
    pub name: String,
    pub version: Option<String>,
    pub schema: Option<String>,
}

/// 触发器启用状态（pg_dump 以 `ALTER TABLE … ENABLE/DISABLE TRIGGER` 表达）。
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TriggerEnabled {
    /// 正常启用（缺省，不需要额外语句）
    Origin,
    /// `ALTER TABLE … DISABLE TRIGGER`
    Disabled,
    /// `ALTER TABLE … ENABLE ALWAYS TRIGGER`
    Always,
    /// `ALTER TABLE … ENABLE REPLICA TRIGGER`
    Replica,
}

/// 视图。`ddl` 是快照里该语句的原文（去掉前导注释），是生成的依据；比较只看规范化后的
/// `definition`（去掉 `OR REPLACE`、空白折叠）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgView {
    pub schema: String,
    pub name: String,
    /// 视图体的结构指纹（`AS` 后查询的解析树归一化后的 sha256）：与 pg_dump 的文本
    /// 形态、空白、写法无关，只有查询结构相同才相等。
    pub query_fingerprint: String,
    /// 显式列名列表（`CREATE VIEW v (a, b) AS …`）。
    pub columns: Vec<String>,
    /// `WITH (check_option = …)`。
    pub check_option: Option<String>,
    /// `WITH (security_barrier = …)`。
    pub security_barrier: Option<bool>,
    /// 快照里的语句序号（pg_dump 已按依赖排序，用于创建/删除顺序）。
    pub order: usize,
    /// 语句原文（不含前导注释与结尾分号）。
    pub ddl: String,
}

/// 函数/存储过程的一个参数。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgFunctionArg {
    pub name: String,
    pub data_type: PgType,
    /// `in` / `out` / `inout` / `variadic` / `table`。
    pub mode: String,
    pub default: Option<PgExpr>,
}

/// 函数或存储过程。身份 = (schema, name, 参数模式与类型列表)，支持重载。
///
/// 函数体是原文（`prosrc`）：体本身不解析；`sql_body`（SQL 标准体 `BEGIN ATOMIC`）时
/// 比较整体语句原文 `ddl`。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgFunction {
    pub schema: String,
    pub name: String,
    pub args: Vec<PgFunctionArg>,
    /// 存储过程为 None。
    pub return_type: Option<PgType>,
    pub language: Option<String>,
    /// 字符串体（`AS $$…$$`，PG 原样保存的 `prosrc`）；SQL 标准体时为空。
    pub body: String,
    /// SQL 标准体（`BEGIN ATOMIC … END`）的解析树结构指纹；字符串体为 None。
    pub sql_body_fingerprint: Option<String>,
    pub is_procedure: bool,
    /// `immutable` / `stable` / `volatile`（缺省）。
    pub volatility: String,
    /// `STRICT` / `RETURNS NULL ON NULL INPUT`。
    pub strict: bool,
    pub security_definer: bool,
    /// `safe` / `unsafe` / `restricted`。
    pub parallel: String,
    pub leakproof: bool,
    pub window: bool,
    /// `SET key = value`（规范化为文本）。
    pub config: BTreeMap<String, String>,
    /// 未单独建模的选项原文（`COST`/`ROWS`/`SUPPORT`/`TRANSFORM`…），键为选项名。
    pub extra_options: BTreeMap<String, String>,
    /// 快照里的语句序号。
    pub order: usize,
    /// 快照里排在第一条 `CREATE TABLE` 之前：pg_dump 只把被表（默认值/生成列/约束）引用的
    /// 函数放在建表之前，这类函数创建时必须先于建表发出。
    #[serde(default)]
    pub before_first_table: bool,
    /// 语句原文（不含前导注释与结尾分号）。
    pub ddl: String,
}

/// 触发器。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgTrigger {
    pub table: QualifiedName,
    pub name: String,
    /// PG `TRIGGER_TYPE_*` 位标志：row=1 / before=2 / insert=4 / delete=8 / update=16 /
    /// truncate=32 / instead=64。
    pub kind_bits: i32,
    /// `UPDATE OF col…` 的列名。
    pub columns: Vec<String>,
    pub function: QualifiedName,
    /// 触发器函数的字符串参数。
    pub args: Vec<String>,
    pub when_clause: Option<PgExpr>,
    pub enabled: TriggerEnabled,
    pub is_constraint: bool,
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// 快照里的语句序号。
    pub order: usize,
    /// 语句原文（不含前导注释与结尾分号）。
    pub ddl: String,
}

/// 行级安全策略。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgPolicy {
    pub table: QualifiedName,
    pub name: String,
    /// true = `PERMISSIVE`，false = `RESTRICTIVE`。
    pub permissive: bool,
    /// `all` / `select` / `insert` / `update` / `delete`（小写）。
    pub command: String,
    /// `TO` 的角色（`public` 原样）。
    pub roles: Vec<String>,
    pub using: Option<PgExpr>,
    pub check: Option<PgExpr>,
    /// 快照里的语句序号。
    pub order: usize,
    /// 语句原文（不含前导注释与结尾分号）。
    pub ddl: String,
}

/// 注释（`COMMENT ON …`）。`object_type` 是 `COMMENT ON` 后的对象关键字（大写，如
/// `TABLE`/`COLUMN`/`VIEW`/`FUNCTION`），`target` 是规范化后的对象路径文本（pg_dump 已限定
/// schema），二者合起来是身份。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct PgComment {
    pub object_type: String,
    pub target: String,
    pub text: String,
    /// 快照里的语句序号。
    pub order: usize,
    /// `IS` 之前的部分（`COMMENT ON … `，生成 `IS NULL` 时复用）。
    pub prefix: String,
}

/// 快照中被识别但未纳入 diff 的语句（二期对象、非结构语句）。
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
pub struct IgnoredStatement {
    /// 0-based 语句序号。
    pub index: usize,
    /// 解析树顶层节点类型，如 `CreateFunctionStmt`。
    pub kind: String,
    /// 对象名（能取到时）。
    pub name: Option<String>,
    /// 语句首行（≤120 字符）。
    pub head: String,
}

/// 一份快照解析后的完整结构。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SchemaModel {
    /// 显式创建的 schema（不含隐式的 `public`），已排序。
    pub schemas: Vec<String>,
    pub extensions: Vec<PgExtension>,
    pub enums: Vec<PgEnum>,
    pub domains: Vec<PgDomain>,
    pub sequences: Vec<PgSequence>,
    pub tables: Vec<PgTable>,
    /// 独立索引（`CREATE INDEX`），按 (schema, name) 排序。
    pub indexes: Vec<PgIndex>,
    /// 视图，按快照语句序。
    #[serde(default)]
    pub views: Vec<PgView>,
    /// 函数/存储过程，按快照语句序。
    #[serde(default)]
    pub functions: Vec<PgFunction>,
    /// 触发器，按快照语句序。
    #[serde(default)]
    pub triggers: Vec<PgTrigger>,
    /// 行级安全策略，按快照语句序。
    #[serde(default)]
    pub policies: Vec<PgPolicy>,
    /// 注释，按快照语句序。
    #[serde(default)]
    pub comments: Vec<PgComment>,
    pub ignored: Vec<IgnoredStatement>,
    pub warnings: Vec<String>,
    pub statement_count: usize,
}

impl SchemaModel {
    pub fn table(&self, schema: &str, name: &str) -> Option<&PgTable> {
        self.tables
            .iter()
            .find(|t| t.schema == schema && t.name == name)
    }

    pub fn sequence(&self, schema: &str, name: &str) -> Option<&PgSequence> {
        self.sequences
            .iter()
            .find(|s| s.schema == schema && s.name == name)
    }

    pub fn view(&self, schema: &str, name: &str) -> Option<&PgView> {
        self.views
            .iter()
            .find(|v| v.schema == schema && v.name == name)
    }
}
