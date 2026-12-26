//! 结构化 diff：两个 [`SchemaModel`] 按对象类型比较，产出待排序的变更桶。
//!
//! 身份规则：表/索引/序列/枚举/域/扩展按限定名；约束按结构键（类型、列、表达式
//! 指纹、外键目标、索引属性），显式名字不同时按 drop+add 处理；列按名字。

use std::collections::BTreeMap;

use shared_types::pg_schema::model::*;
use shared_types::pg_schema::plan::ObjectKind;

/// diff 选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffOptions {
    /// `CREATE/DROP INDEX` 加 `CONCURRENTLY`，不进事务。
    pub index_concurrently: bool,
}

/// 列级变更。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ColumnChange {
    Add(PgColumn),
    Type {
        column: String,
        data_type: PgType,
        collation: Option<String>,
    },
    Default {
        column: String,
        default: Option<PgExpr>,
    },
    NotNull {
        column: String,
        not_null: bool,
    },
    Identity {
        column: String,
        data_type: PgType,
        identity: Option<IdentityKind>,
        /// 目标 identity 序列选项（ADD GENERATED 时随语句一起给出）。
        identity_sequence: Option<IdentitySequence>,
        /// 当前快照里该列是否已有 identity（决定 ADD 还是 SET）。
        had_identity: bool,
    },
    IdentitySequence {
        column: String,
        from: IdentitySequence,
        to: IdentitySequence,
    },
    Generated {
        column: String,
        generated: Option<PgExpr>,
    },
}

/// 人工处理项（无法自动生成可执行 SQL）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ManualItem {
    pub object_kind: ObjectKind,
    pub qualified_name: String,
    pub detail: String,
    pub reason: String,
}

/// 枚举标签的新增位置。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EnumLabelAdd {
    pub label: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// 待排序的变更集合（plan.rs 负责排序与 DDL）。
#[derive(Debug, Default, PartialEq)]
pub(crate) struct DiffBuckets {
    pub extensions_create: Vec<PgExtension>,
    pub extensions_drop: Vec<PgExtension>,
    pub schemas_create: Vec<String>,
    pub schemas_drop: Vec<String>,
    pub enums_create: Vec<PgEnum>,
    pub enum_label_adds: Vec<(PgEnum, Vec<EnumLabelAdd>)>,
    pub enums_drop: Vec<PgEnum>,
    pub domains_create: Vec<PgDomain>,
    pub domains_drop: Vec<PgDomain>,
    pub sequences_create: Vec<PgSequence>,
    pub sequences_alter: Vec<PgSequence>,
    pub sequences_reown: Vec<PgSequence>,
    pub sequences_drop: Vec<PgSequence>,
    pub tables_create: Vec<PgTable>,
    pub tables_drop: Vec<PgTable>,
    pub table_options_set: Vec<(QualifiedName, BTreeMap<String, String>)>,
    pub table_options_reset: Vec<(QualifiedName, Vec<String>)>,
    pub table_logged: Vec<(QualifiedName, bool)>,
    pub fk_drops: Vec<(QualifiedName, PgConstraint)>,
    pub fk_adds: Vec<(QualifiedName, PgConstraint)>,
    pub constraint_drops: Vec<(QualifiedName, PgConstraint)>,
    pub constraint_adds: Vec<(QualifiedName, PgConstraint)>,
    pub index_drops: Vec<PgIndex>,
    pub index_creates: Vec<PgIndex>,
    pub column_drops: Vec<(QualifiedName, String)>,
    pub column_changes: Vec<(QualifiedName, Vec<ColumnChange>)>,
    pub manual: Vec<ManualItem>,
    // ---- 二期对象 ----
    pub views_create: Vec<PgView>,
    pub views_alter: Vec<PgView>,
    pub views_drop: Vec<PgView>,
    pub functions_create: Vec<PgFunction>,
    /// 同签名、仅体/属性变化：`CREATE OR REPLACE`。
    pub functions_alter: Vec<PgFunction>,
    /// 同签名但返回类型变化：必须 DROP + CREATE（按 current, target）。
    pub functions_replace: Vec<(PgFunction, PgFunction)>,
    pub functions_drop: Vec<PgFunction>,
    /// 触发器定义变化 = DROP + CREATE；仅启用状态变化走 `triggers_enable`。
    pub triggers_drop: Vec<PgTrigger>,
    pub triggers_create: Vec<PgTrigger>,
    pub triggers_enable: Vec<PgTrigger>,
    pub policies_drop: Vec<PgPolicy>,
    pub policies_create: Vec<PgPolicy>,
    /// (table, 目标 enabled, 目标 forced)——两库都存在且 RLS 开关不同的表。
    pub rls_changes: Vec<(QualifiedName, bool, bool)>,
    pub comments_drop: Vec<PgComment>,
    pub comments_create: Vec<PgComment>,
}

fn table_qualified(table: &PgTable) -> QualifiedName {
    QualifiedName::new(table.schema.clone(), table.name.clone())
}

/// 比较两份模型。
pub(crate) fn diff(
    current: &SchemaModel,
    target: &SchemaModel,
    options: &DiffOptions,
) -> DiffBuckets {
    let _ = options;
    let mut out = DiffBuckets::default();
    diff_schemas(current, target, &mut out);
    diff_extensions(current, target, &mut out);
    diff_enums(current, target, &mut out);
    diff_domains(current, target, &mut out);
    diff_sequences(current, target, &mut out);
    diff_tables(current, target, &mut out);
    diff_views(current, target, &mut out);
    diff_functions(current, target, &mut out);
    diff_triggers(current, target, &mut out);
    diff_rls(current, target, &mut out);
    diff_policies(current, target, &mut out);
    diff_comments(current, target, &mut out);
    out
}

// ---------------------------------------------------------------------------
// 二期对象：视图 / 函数 / 触发器 / 行级安全 / 策略 / 注释
// ---------------------------------------------------------------------------

fn diff_views(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for view in &target.views {
        match current.view(&view.schema, &view.name) {
            None => out.views_create.push(view.clone()),
            Some(existing)
                if existing.query_fingerprint != view.query_fingerprint
                    || existing.columns != view.columns
                    || existing.check_option != view.check_option
                    || existing.security_barrier != view.security_barrier =>
            {
                out.views_alter.push(view.clone())
            }
            Some(_) => {}
        }
    }
    for view in &current.views {
        if target.view(&view.schema, &view.name).is_none() {
            out.views_drop.push(view.clone());
        }
    }
}

/// 函数身份：schema + name + 参数（模式, 类型）序列；参数名不属于身份（`CREATE OR REPLACE`
/// 可改参数名），返回类型也不属于身份但改它必须 DROP + CREATE。
type FunctionIdentity = (String, String, Vec<(String, PgType)>);

fn function_identity(function: &PgFunction) -> FunctionIdentity {
    (
        function.schema.clone(),
        function.name.clone(),
        function
            .args
            .iter()
            .map(|a| (a.mode.clone(), a.data_type.clone()))
            .collect(),
    )
}

/// 同身份的两个函数是否定义一致。SQL 标准体比较解析树指纹；字符串体比较原文与属性。
/// `COST`/`ROWS` 不参与比较（pg_dump 总是显式输出，手写常省略，且不影响语义）。
fn same_function(current: &PgFunction, target: &PgFunction) -> bool {
    if current.is_procedure != target.is_procedure
        || current.sql_body_fingerprint != target.sql_body_fingerprint
        || current.return_type != target.return_type
        || current.language != target.language
        || current.volatility != target.volatility
        || current.strict != target.strict
        || current.security_definer != target.security_definer
        || current.parallel != target.parallel
        || current.leakproof != target.leakproof
        || current.window != target.window
        || current.config != target.config
        || strip_cost(&current.extra_options) != strip_cost(&target.extra_options)
        || current.args.len() != target.args.len()
    {
        return false;
    }
    current.body == target.body
        && current
            .args
            .iter()
            .zip(&target.args)
            .all(|(a, b)| a.name == b.name && a.default == b.default)
}

fn strip_cost(options: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    options
        .iter()
        .filter(|(key, _)| key.as_str() != "cost" && key.as_str() != "rows")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn diff_functions(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for function in &target.functions {
        let existing = current
            .functions
            .iter()
            .find(|f| function_identity(f) == function_identity(function));
        match existing {
            None => out.functions_create.push(function.clone()),
            Some(existing) if same_function(existing, function) => {}
            Some(existing) if existing.return_type != function.return_type => {
                // 返回类型不能 CREATE OR REPLACE：DROP 后按目标重建
                out.functions_replace
                    .push((existing.clone(), function.clone()));
            }
            Some(_) => out.functions_alter.push(function.clone()),
        }
    }
    for function in &current.functions {
        let still_exists = target
            .functions
            .iter()
            .any(|f| function_identity(f) == function_identity(function));
        if !still_exists {
            out.functions_drop.push(function.clone());
        }
    }
}

fn same_trigger(current: &PgTrigger, target: &PgTrigger) -> bool {
    current.kind_bits == target.kind_bits
        && current.columns == target.columns
        && current.function == target.function
        && current.args == target.args
        && current.when_clause == target.when_clause
        && current.is_constraint == target.is_constraint
        && current.deferrable == target.deferrable
        && current.initially_deferred == target.initially_deferred
}

fn diff_triggers(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for trigger in &target.triggers {
        let existing = current
            .triggers
            .iter()
            .find(|t| t.table == trigger.table && t.name.eq_ignore_ascii_case(&trigger.name));
        match existing {
            None => out.triggers_create.push(trigger.clone()),
            Some(existing) if same_trigger(existing, trigger) => {
                if existing.enabled != trigger.enabled {
                    out.triggers_enable.push(trigger.clone());
                }
            }
            Some(existing) => {
                out.triggers_drop.push(existing.clone());
                out.triggers_create.push(trigger.clone());
            }
        }
    }
    for trigger in &current.triggers {
        let still_exists = target
            .triggers
            .iter()
            .any(|t| t.table == trigger.table && t.name.eq_ignore_ascii_case(&trigger.name));
        if !still_exists {
            out.triggers_drop.push(trigger.clone());
        }
    }
}

fn diff_rls(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for table in &target.tables {
        // 新建的表没有"当前状态"：开关按目标补发（CREATE TABLE 不带 RLS 子句）
        let (was_enabled, was_forced) = current
            .table(&table.schema, &table.name)
            .map(|existing| (existing.rls_enabled, existing.rls_forced))
            .unwrap_or((false, false));
        if was_enabled != table.rls_enabled || was_forced != table.rls_forced {
            out.rls_changes.push((
                QualifiedName::new(&table.schema, &table.name),
                table.rls_enabled,
                table.rls_forced,
            ));
        }
    }
}

fn same_policy(current: &PgPolicy, target: &PgPolicy) -> bool {
    current.permissive == target.permissive
        && current.command == target.command
        && current.roles == target.roles
        && current.using == target.using
        && current.check == target.check
}

fn diff_policies(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for policy in &target.policies {
        let existing = current
            .policies
            .iter()
            .find(|p| p.table == policy.table && p.name.eq_ignore_ascii_case(&policy.name));
        match existing {
            None => out.policies_create.push(policy.clone()),
            Some(existing) if same_policy(existing, policy) => {}
            Some(existing) => {
                out.policies_drop.push(existing.clone());
                out.policies_create.push(policy.clone());
            }
        }
    }
    for policy in &current.policies {
        let still_exists = target
            .policies
            .iter()
            .any(|p| p.table == policy.table && p.name.eq_ignore_ascii_case(&policy.name));
        if !still_exists {
            out.policies_drop.push(policy.clone());
        }
    }
}

fn diff_comments(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    let key = |c: &PgComment| (c.object_type.clone(), c.target.clone());
    for comment in &target.comments {
        match current.comments.iter().find(|c| key(c) == key(comment)) {
            None => out.comments_create.push(comment.clone()),
            Some(existing) if existing.text != comment.text => {
                out.comments_create.push(comment.clone())
            }
            Some(_) => {}
        }
    }
    for comment in &current.comments {
        if !target.comments.iter().any(|c| key(c) == key(comment)) {
            out.comments_drop.push(comment.clone());
        }
    }
}

fn diff_schemas(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for schema in &target.schemas {
        if !current.schemas.contains(schema) {
            out.schemas_create.push(schema.clone());
        }
    }
    for schema in &current.schemas {
        if !target.schemas.contains(schema) {
            out.schemas_drop.push(schema.clone());
        }
    }
}

fn diff_extensions(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for ext in &target.extensions {
        match current.extensions.iter().find(|c| c.name == ext.name) {
            None => out.extensions_create.push(ext.clone()),
            Some(existing) if existing != ext => {
                // 版本/schema 差异：按 drop+create 处理（扩展对象不在一期范围）
                out.extensions_drop.push(existing.clone());
                out.extensions_create.push(ext.clone());
            }
            Some(_) => {}
        }
    }
    for ext in &current.extensions {
        if !target.extensions.iter().any(|t| t.name == ext.name) {
            out.extensions_drop.push(ext.clone());
        }
    }
}

fn diff_enums(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for en in &target.enums {
        let Some(existing) = current
            .enums
            .iter()
            .find(|c| c.schema == en.schema && c.name == en.name)
        else {
            out.enums_create.push(en.clone());
            continue;
        };
        if existing.labels == en.labels {
            continue;
        }
        match enum_label_additions(&existing.labels, &en.labels) {
            Some(adds) => out.enum_label_adds.push((en.clone(), adds)),
            None => out.manual.push(ManualItem {
                object_kind: ObjectKind::Enum,
                qualified_name: QualifiedName::new(&en.schema, &en.name).display(),
                detail: format!(
                    "enum labels {} -> {}",
                    existing.labels.join(", "),
                    en.labels.join(", ")
                ),
                reason: "PostgreSQL cannot remove or reorder enum labels in place; rebuild the type manually".to_owned(),
            }),
        }
    }
    for en in &current.enums {
        if !target
            .enums
            .iter()
            .any(|t| t.schema == en.schema && t.name == en.name)
        {
            out.enums_drop.push(en.clone());
        }
    }
}

/// target 是 current 的顺序保留扩展时，给出每个新标签的位置；否则 None。
fn enum_label_additions(current: &[String], target: &[String]) -> Option<Vec<EnumLabelAdd>> {
    let mut adds = Vec::new();
    let mut working: Vec<String> = current.to_vec();
    let mut cursor = 0usize;
    for label in target {
        if let Some(pos) = working[cursor..]
            .iter()
            .position(|l| l == label)
            .map(|p| p + cursor)
        {
            cursor = pos + 1;
            continue;
        }
        if working.iter().any(|l| l == label) {
            return None;
        }
        let after = (cursor > 0).then(|| working[cursor - 1].clone());
        let before = working.get(cursor).cloned();
        adds.push(EnumLabelAdd {
            label: label.clone(),
            before,
            after,
        });
        working.insert(cursor.min(working.len()), label.clone());
        cursor = (cursor + 1).min(working.len());
    }
    (working == target).then_some(adds)
}

/// 域的结构比较：约束名不作为身份（pg_dump 会给未命名 CHECK 补 `zip_check`），
/// 约束按结构配对，数量与每个约束的定义都要一致。
fn same_domain(current: &PgDomain, target: &PgDomain) -> bool {
    if current.base_type != target.base_type
        || current.not_null != target.not_null
        || current.default != target.default
        || current.checks.len() != target.checks.len()
    {
        return false;
    }
    let unmatched = |c: &PgConstraint| !target.checks.iter().any(|t| same_constraint(c, t));
    current.checks.iter().all(|c| !unmatched(c))
}

fn diff_domains(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for domain in &target.domains {
        match current
            .domains
            .iter()
            .find(|c| c.schema == domain.schema && c.name == domain.name)
        {
            None => out.domains_create.push(domain.clone()),
            Some(existing) if !same_domain(existing, domain) => {
                out.domains_drop.push(existing.clone());
                out.domains_create.push(domain.clone());
            }
            Some(_) => {}
        }
    }
    for domain in &current.domains {
        if !target
            .domains
            .iter()
            .any(|t| t.schema == domain.schema && t.name == domain.name)
        {
            out.domains_drop.push(domain.clone());
        }
    }
}

fn diff_sequences(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for seq in &target.sequences {
        let Some(existing) = current
            .sequences
            .iter()
            .find(|c| c.schema == seq.schema && c.name == seq.name)
        else {
            out.sequences_create.push(seq.clone());
            continue;
        };
        let options_changed = existing.data_type != seq.data_type
            || existing.increment != seq.increment
            || existing.min_value != seq.min_value
            || existing.max_value != seq.max_value
            || existing.start != seq.start
            || existing.cache != seq.cache
            || existing.cycle != seq.cycle;
        if options_changed {
            out.sequences_alter.push(seq.clone());
        }
        if existing.owned_by != seq.owned_by {
            // 目标为 None 时渲染成 OWNED BY NONE
            out.sequences_reown.push(seq.clone());
        }
    }
    for seq in &current.sequences {
        if target
            .sequences
            .iter()
            .any(|t| t.schema == seq.schema && t.name == seq.name)
        {
            continue;
        }
        // 归属列/表随列或表一起消失时，PG 会自动删除归属序列，不再单独 DROP
        let owned_by_removed = seq.owned_by.as_ref().is_some_and(|owner| {
            !target
                .tables
                .iter()
                .any(|t| t.schema == owner.table.schema && t.name == owner.table.name)
                || !target
                    .table(&owner.table.schema, &owner.table.name)
                    .is_some_and(|t| t.columns.iter().any(|c| c.name == owner.column))
        });
        if !owned_by_removed {
            out.sequences_drop.push(seq.clone());
        }
    }
}

fn same_constraint(a: &PgConstraint, b: &PgConstraint) -> bool {
    a.kind == b.kind
        && a.columns == b.columns
        && a.expression == b.expression
        && a.foreign_key == b.foreign_key
        && a.deferrable == b.deferrable
        && a.initially_deferred == b.initially_deferred
        && a.nulls_not_distinct == b.nulls_not_distinct
        && a.index == b.index
}

fn diff_tables(current: &SchemaModel, target: &SchemaModel, out: &mut DiffBuckets) {
    for table in &target.tables {
        let Some(existing) = current.table(&table.schema, &table.name) else {
            out.tables_create.push(table.clone());
            // 新表的外键延后添加（被引用表可能尚不存在）
            for constraint in &table.constraints {
                if constraint.kind == ConstraintKind::ForeignKey {
                    push_constraint_add(&table_qualified(table), constraint, out);
                }
            }
            continue;
        };
        diff_table(existing, table, out);
    }
    for table in &current.tables {
        if target.table(&table.schema, &table.name).is_none() {
            out.tables_drop.push(table.clone());
        }
    }
    for index in &target.indexes {
        match current
            .indexes
            .iter()
            .find(|c| c.schema == index.schema && c.name == index.name)
        {
            None => out.index_creates.push(index.clone()),
            Some(existing) if existing != index => {
                out.index_drops.push(existing.clone());
                out.index_creates.push(index.clone());
            }
            Some(_) => {}
        }
    }
    for index in &current.indexes {
        if !target
            .indexes
            .iter()
            .any(|t| t.schema == index.schema && t.name == index.name)
        {
            out.index_drops.push(index.clone());
        }
    }
}

fn diff_table(current: &PgTable, target: &PgTable, out: &mut DiffBuckets) {
    let qualified = table_qualified(target);
    if (current.kind == TableKind::Unlogged) != (target.kind == TableKind::Unlogged) {
        out.table_logged
            .push((qualified.clone(), target.kind != TableKind::Unlogged));
    }
    if current.partition_key != target.partition_key
        || current.partition_parent != target.partition_parent
        || current.partition_bound != target.partition_bound
        || current.inherits != target.inherits
    {
        out.manual.push(ManualItem {
            object_kind: ObjectKind::Table,
            qualified_name: qualified.display(),
            detail: "partitioning or inheritance changed".to_owned(),
            reason:
                "changing partition key, parent, bound or inheritance requires rebuilding the table"
                    .to_owned(),
        });
    }
    diff_table_options(current, target, &qualified, out);

    // 约束：FK 单独成桶以便排序（先删后加）
    for constraint in &target.constraints {
        let matched = current
            .constraints
            .iter()
            .find(|c| same_constraint(c, constraint));
        match matched {
            Some(existing) => {
                let renamed = !existing.name_is_generated
                    && !constraint.name_is_generated
                    && existing.name != constraint.name;
                if renamed {
                    push_constraint_drop(&qualified, existing, out);
                    push_constraint_add(&qualified, constraint, out);
                }
            }
            None => push_constraint_add(&qualified, constraint, out),
        }
    }
    for constraint in &current.constraints {
        if !target
            .constraints
            .iter()
            .any(|t| same_constraint(t, constraint))
        {
            push_constraint_drop(&qualified, constraint, out);
        }
    }

    // 列
    let mut changes = Vec::new();
    for column in &target.columns {
        let Some(existing) = current.columns.iter().find(|c| c.name == column.name) else {
            changes.push(ColumnChange::Add(column.clone()));
            continue;
        };
        if existing.data_type != column.data_type || existing.collation != column.collation {
            changes.push(ColumnChange::Type {
                column: column.name.clone(),
                data_type: column.data_type.clone(),
                collation: column.collation.clone(),
            });
        }
        if existing.default != column.default {
            changes.push(ColumnChange::Default {
                column: column.name.clone(),
                default: column.default.clone(),
            });
        }
        if existing.not_null != column.not_null {
            changes.push(ColumnChange::NotNull {
                column: column.name.clone(),
                not_null: column.not_null,
            });
        }
        if existing.identity != column.identity {
            changes.push(ColumnChange::Identity {
                column: column.name.clone(),
                data_type: column.data_type.clone(),
                identity: column.identity,
                identity_sequence: column.identity_sequence,
                had_identity: existing.identity.is_some(),
            });
        } else if let (Some(from), Some(to)) =
            (existing.identity_sequence, column.identity_sequence)
            && from != to
        {
            changes.push(ColumnChange::IdentitySequence {
                column: column.name.clone(),
                from,
                to,
            });
        }
        if existing.generated != column.generated {
            if existing.generated.is_some() && column.generated.is_some() {
                changes.push(ColumnChange::Generated {
                    column: column.name.clone(),
                    generated: column.generated.clone(),
                });
            } else if existing.generated.is_some() {
                changes.push(ColumnChange::Generated {
                    column: column.name.clone(),
                    generated: None,
                });
            } else {
                out.manual.push(ManualItem {
                    object_kind: ObjectKind::Column,
                    qualified_name: format!("{}.{}", qualified.display(), column.name),
                    detail: "add GENERATED expression to an existing column".to_owned(),
                    reason: "PostgreSQL cannot turn an existing column into a generated column; rebuild the column".to_owned(),
                });
            }
        }
    }
    for column in &current.columns {
        if !target.columns.iter().any(|t| t.name == column.name) {
            out.column_drops
                .push((qualified.clone(), column.name.clone()));
        }
    }
    if !changes.is_empty() {
        out.column_changes.push((qualified, changes));
    }
}

fn diff_table_options(
    current: &PgTable,
    target: &PgTable,
    qualified: &QualifiedName,
    out: &mut DiffBuckets,
) {
    let mut set = BTreeMap::new();
    for (key, value) in &target.options {
        if current.options.get(key) != Some(value) {
            set.insert(key.clone(), value.clone());
        }
    }
    if !set.is_empty() {
        out.table_options_set.push((qualified.clone(), set));
    }
    let reset: Vec<String> = current
        .options
        .keys()
        .filter(|k| !target.options.contains_key(*k))
        .cloned()
        .collect();
    if !reset.is_empty() {
        out.table_options_reset.push((qualified.clone(), reset));
    }
}

fn push_constraint_drop(table: &QualifiedName, constraint: &PgConstraint, out: &mut DiffBuckets) {
    if constraint.kind == ConstraintKind::ForeignKey {
        out.fk_drops.push((table.clone(), constraint.clone()));
    } else {
        out.constraint_drops
            .push((table.clone(), constraint.clone()));
    }
}

fn push_constraint_add(table: &QualifiedName, constraint: &PgConstraint, out: &mut DiffBuckets) {
    if constraint.kind == ConstraintKind::ForeignKey {
        out.fk_adds.push((table.clone(), constraint.clone()));
    } else {
        out.constraint_adds
            .push((table.clone(), constraint.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_label_additions_detect_appends_inserts_and_reject_removal() {
        let labels = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            enum_label_additions(&labels(&["a", "b"]), &labels(&["a", "b", "c"])),
            Some(vec![EnumLabelAdd {
                label: "c".into(),
                before: None,
                after: Some("b".into())
            }])
        );
        assert_eq!(
            enum_label_additions(&labels(&["a", "c"]), &labels(&["a", "b", "c"])),
            Some(vec![EnumLabelAdd {
                label: "b".into(),
                before: Some("c".into()),
                after: Some("a".into())
            }])
        );
        assert_eq!(
            enum_label_additions(&labels(&["a", "b"]), &labels(&["b", "a"])),
            None
        );
        assert_eq!(
            enum_label_additions(&labels(&["a", "b"]), &labels(&["a"])),
            None
        );
        assert_eq!(
            enum_label_additions(&labels(&[]), &labels(&["a"])),
            Some(vec![EnumLabelAdd {
                label: "a".into(),
                before: None,
                after: None
            }])
        );
    }
}
