//! 执行计划：把 diff 变更桶按依赖顺序排成可执行语句，分级风险，分成事务组与
//! concurrent 组，计算 `plan_hash` 与语句行号表。

use sha2::{Digest, Sha256};
use shared_types::pg_schema::model::*;
use shared_types::pg_schema::plan::{
    ChangeKind, DiffSummary, ObjectKind, Risk, SchemaChange, SchemaPlan,
};

use crate::diff::{ColumnChange, DiffOptions};
use crate::emit;

/// 由两份模型生成执行计划。
pub fn build_plan(current: &SchemaModel, target: &SchemaModel, options: DiffOptions) -> SchemaPlan {
    let buckets = crate::diff::diff(current, target, &options);
    let mut transactional = Vec::new();
    let mut concurrent = Vec::new();

    // 1. 扩展 → 2. schema → 3. 枚举追加标签
    for ext in &buckets.extensions_create {
        transactional.push(step(
            ObjectKind::Extension,
            &ext.name,
            ChangeKind::Create,
            "create extension",
            Risk::Safe,
            emit::create_extension(ext),
            true,
        ));
    }
    for schema in &buckets.schemas_create {
        transactional.push(step(
            ObjectKind::Schema,
            schema,
            ChangeKind::Create,
            "create schema",
            Risk::Safe,
            emit::create_schema(schema),
            true,
        ));
    }
    for en in &buckets.enums_create {
        transactional.push(step(
            ObjectKind::Enum,
            &QualifiedName::new(&en.schema, &en.name).display(),
            ChangeKind::Create,
            "create enum",
            Risk::Safe,
            emit::create_enum(en),
            true,
        ));
    }
    for (en, adds) in &buckets.enum_label_adds {
        for add in adds {
            transactional.push(step(
                ObjectKind::Enum,
                &QualifiedName::new(&en.schema, &en.name).display(),
                ChangeKind::Alter,
                &format!("add enum label {}", add.label),
                Risk::Safe,
                emit::add_enum_label(en, &add.label, add.before.as_deref(), add.after.as_deref()),
                true,
            ));
        }
    }

    // 3b. 二期对象的删除（它们依赖表/视图/函数，先于被依赖对象删除）：
    //     注释 → 触发器 → 策略 → 关 RLS → 视图（current 反序）→ 函数（current 反序）
    for comment in &buckets.comments_drop {
        transactional.push(step(
            ObjectKind::Comment,
            &comment.target,
            ChangeKind::Drop,
            "drop comment",
            Risk::Safe,
            emit::drop_comment(comment),
            true,
        ));
    }
    for trigger in buckets.triggers_drop.iter().rev() {
        transactional.push(step(
            ObjectKind::Trigger,
            &emit::trigger_name(trigger),
            ChangeKind::Drop,
            "drop trigger",
            Risk::Risky,
            emit::drop_trigger(trigger),
            true,
        ));
    }
    for policy in buckets.policies_drop.iter().rev() {
        transactional.push(step(
            ObjectKind::Policy,
            &emit::policy_name(policy),
            ChangeKind::Drop,
            "drop policy",
            Risk::Risky,
            emit::drop_policy(policy),
            true,
        ));
    }
    for (table, enabled, forced) in &buckets.rls_changes {
        // 先关后开：关闭放在删除阶段，开启放在创建阶段（策略建好之后）；新建的表没有
        // 当前状态，只有开启
        let (was_enabled, was_forced) = current
            .table(&table.schema, &table.name)
            .map(|existing| (existing.rls_enabled, existing.rls_forced))
            .unwrap_or((false, false));
        {
            if was_forced && !forced {
                transactional.push(step(
                    ObjectKind::RowSecurity,
                    &table.display(),
                    ChangeKind::Alter,
                    "no force row level security",
                    Risk::Safe,
                    emit::force_row_security(table, false),
                    true,
                ));
            }
            if was_enabled && !enabled {
                transactional.push(step(
                    ObjectKind::RowSecurity,
                    &table.display(),
                    ChangeKind::Alter,
                    "disable row level security",
                    Risk::Risky,
                    emit::set_row_security(table, false),
                    true,
                ));
            }
        }
    }
    for view in buckets.views_drop.iter().rev() {
        transactional.push(step(
            ObjectKind::View,
            &emit::view_name(view),
            ChangeKind::Drop,
            "drop view",
            Risk::Destructive,
            emit::drop_view(view),
            true,
        ));
    }
    for (existing, _) in buckets.functions_replace.iter().rev() {
        transactional.push(step(
            ObjectKind::Function,
            &emit::function_signature(existing),
            ChangeKind::Drop,
            "drop function (return type changed)",
            Risk::Destructive,
            emit::drop_function(existing),
            true,
        ));
    }
    for function in buckets.functions_drop.iter().rev() {
        transactional.push(step(
            ObjectKind::Function,
            &emit::function_signature(function),
            ChangeKind::Drop,
            "drop function",
            Risk::Destructive,
            emit::drop_function(function),
            true,
        ));
    }

    // 4. 删 FK → 5. 删索引 → 6. 删其它约束 → 7. 删表 → 8. 删列
    for (table, constraint) in &buckets.fk_drops {
        transactional.push(drop_constraint_step(table, constraint, "drop foreign key"));
    }
    for index in &buckets.index_drops {
        concurrent_or_transactional(
            &mut concurrent,
            &mut transactional,
            options.index_concurrently,
            step(
                ObjectKind::Index,
                &QualifiedName::new(&index.schema, &index.name).display(),
                ChangeKind::Drop,
                "drop index",
                Risk::Destructive,
                emit::drop_index(index, options.index_concurrently),
                !options.index_concurrently,
            ),
        );
    }
    for (table, constraint) in &buckets.constraint_drops {
        transactional.push(drop_constraint_step(
            table,
            constraint,
            &format!("drop {} constraint", kind_word(constraint.kind)),
        ));
    }
    for table in &buckets.tables_drop {
        transactional.push(step(
            ObjectKind::Table,
            &QualifiedName::new(&table.schema, &table.name).display(),
            ChangeKind::Drop,
            "drop table",
            Risk::Destructive,
            emit::drop_table(&QualifiedName::new(&table.schema, &table.name)),
            true,
        ));
    }
    for (table, column) in &buckets.column_drops {
        transactional.push(step(
            ObjectKind::Column,
            &format!("{}.{}", table.display(), column),
            ChangeKind::Drop,
            "drop column",
            Risk::Destructive,
            emit::drop_column(table, column),
            true,
        ));
    }

    // 域必须先于使用它的表/列存在（放在枚举之后、序列与表之前）
    for domain in &buckets.domains_create {
        transactional.push(step(
            ObjectKind::Domain,
            &QualifiedName::new(&domain.schema, &domain.name).display(),
            ChangeKind::Create,
            "create domain",
            Risk::Safe,
            emit::create_domain(domain),
            true,
        ));
    }

    // 9. 建序列（表/列的默认值会引用） → 10. 建表 → 11. 列变更 → 12. 表属性
    for seq in &buckets.sequences_create {
        transactional.push(step(
            ObjectKind::Sequence,
            &QualifiedName::new(&seq.schema, &seq.name).display(),
            ChangeKind::Create,
            "create sequence",
            Risk::Safe,
            emit::create_sequence(seq),
            true,
        ));
    }
    // 10a. 早期函数：快照里排在第一条 CREATE TABLE 之前（表默认值/生成列会引用它们）
    for function in buckets
        .functions_create
        .iter()
        .filter(|f| f.before_first_table)
    {
        transactional.push(step(
            ObjectKind::Function,
            &emit::function_signature(function),
            ChangeKind::Create,
            "create function",
            Risk::Safe,
            emit::create_function(function),
            true,
        ));
    }
    for table in &order_tables_create(&buckets.tables_create, current) {
        transactional.push(step(
            ObjectKind::Table,
            &QualifiedName::new(&table.schema, &table.name).display(),
            ChangeKind::Create,
            "create table",
            Risk::Safe,
            emit::create_table(table),
            true,
        ));
    }
    for (table, changes) in &buckets.column_changes {
        push_column_changes(table, changes, &mut transactional);
    }
    for (table, options_set) in &buckets.table_options_set {
        transactional.push(step(
            ObjectKind::Table,
            &table.display(),
            ChangeKind::Alter,
            "set table options",
            Risk::Safe,
            emit::set_table_options(table, options_set),
            true,
        ));
    }
    for (table, keys) in &buckets.table_options_reset {
        transactional.push(step(
            ObjectKind::Table,
            &table.display(),
            ChangeKind::Alter,
            "reset table options",
            Risk::Safe,
            emit::reset_table_options(table, keys),
            true,
        ));
    }
    for (table, logged) in &buckets.table_logged {
        transactional.push(step(
            ObjectKind::Table,
            &table.display(),
            ChangeKind::Alter,
            if *logged {
                "set logged"
            } else {
                "set unlogged"
            },
            Risk::Risky,
            emit::set_logged(table, *logged),
            true,
        ));
    }

    // 13. 加约束（PK/UNIQUE/CHECK/EXCLUDE） → 14. 建索引 → 15. 加 FK
    for (table, constraint) in &buckets.constraint_adds {
        transactional.push(add_constraint_step(table, constraint));
    }
    for index in &buckets.index_creates {
        concurrent_or_transactional(
            &mut concurrent,
            &mut transactional,
            options.index_concurrently,
            step(
                ObjectKind::Index,
                &QualifiedName::new(&index.schema, &index.name).display(),
                ChangeKind::Create,
                "create index",
                Risk::Safe,
                emit::create_index(index, options.index_concurrently),
                !options.index_concurrently,
            ),
        );
    }
    for (table, constraint) in &buckets.fk_adds {
        transactional.push(add_constraint_step(table, constraint));
    }

    // 15b. 二期对象的创建：视图（target 快照序）→ 函数（非早期，target 序）→ 触发器 →
    //      开 RLS → 策略 → 注释。视图/函数的 target 序即 pg_dump 的依赖序。
    let mut views: Vec<(usize, bool, &PgView)> = buckets
        .views_create
        .iter()
        .map(|v| (v.order, false, v))
        .chain(buckets.views_alter.iter().map(|v| (v.order, true, v)))
        .collect();
    views.sort_by_key(|(order, _, _)| *order);
    for (_, alter, view) in views {
        transactional.push(step(
            ObjectKind::View,
            &emit::view_name(view),
            if alter {
                ChangeKind::Alter
            } else {
                ChangeKind::Create
            },
            if alter { "replace view" } else { "create view" },
            if alter { Risk::Risky } else { Risk::Safe },
            if alter {
                emit::replace_view(view)
            } else {
                emit::create_view(view)
            },
            true,
        ));
    }
    let mut functions: Vec<(usize, &PgFunction, bool)> = buckets
        .functions_create
        .iter()
        .filter(|f| !f.before_first_table)
        .map(|f| (f.order, f, false))
        .chain(buckets.functions_alter.iter().map(|f| (f.order, f, true)))
        .chain(
            buckets
                .functions_replace
                .iter()
                .map(|(_, target)| (target.order, target, false)),
        )
        .collect();
    functions.sort_by_key(|(order, _, _)| *order);
    for (_, function, alter) in functions {
        transactional.push(step(
            ObjectKind::Function,
            &emit::function_signature(function),
            if alter {
                ChangeKind::Alter
            } else {
                ChangeKind::Create
            },
            if alter {
                "replace function"
            } else {
                "create function"
            },
            if alter { Risk::Risky } else { Risk::Safe },
            if alter {
                emit::replace_function(function)
            } else {
                emit::create_function(function)
            },
            true,
        ));
    }
    let mut triggers: Vec<(usize, bool, &PgTrigger)> = buckets
        .triggers_create
        .iter()
        .map(|t| (t.order, false, t))
        .chain(buckets.triggers_enable.iter().map(|t| (t.order, true, t)))
        .collect();
    triggers.sort_by_key(|(order, _, _)| *order);
    for (_, enable_only, trigger) in triggers {
        if !enable_only {
            transactional.push(step(
                ObjectKind::Trigger,
                &emit::trigger_name(trigger),
                ChangeKind::Create,
                "create trigger",
                Risk::Safe,
                emit::create_trigger(trigger),
                true,
            ));
        }
        // Origin 是缺省：刚建好的触发器不需要再 ENABLE；仅启用状态变化的（含重新启用）必须发
        if (enable_only || trigger.enabled != TriggerEnabled::Origin)
            && let Some(sql) = emit::set_trigger_enabled(trigger)
        {
            transactional.push(step(
                ObjectKind::Trigger,
                &emit::trigger_name(trigger),
                ChangeKind::Alter,
                &format!("set trigger enabled = {:?}", trigger.enabled),
                Risk::Risky,
                sql,
                true,
            ));
        }
    }
    for (table, enabled, forced) in &buckets.rls_changes {
        let (was_enabled, was_forced) = current
            .table(&table.schema, &table.name)
            .map(|existing| (existing.rls_enabled, existing.rls_forced))
            .unwrap_or((false, false));
        {
            if !was_enabled && *enabled {
                transactional.push(step(
                    ObjectKind::RowSecurity,
                    &table.display(),
                    ChangeKind::Alter,
                    "enable row level security",
                    Risk::Risky,
                    emit::set_row_security(table, true),
                    true,
                ));
            }
            if !was_forced && *forced {
                transactional.push(step(
                    ObjectKind::RowSecurity,
                    &table.display(),
                    ChangeKind::Alter,
                    "force row level security",
                    Risk::Risky,
                    emit::force_row_security(table, true),
                    true,
                ));
            }
        }
    }
    for policy in &buckets.policies_create {
        transactional.push(step(
            ObjectKind::Policy,
            &emit::policy_name(policy),
            ChangeKind::Create,
            "create policy",
            Risk::Safe,
            emit::create_policy(policy),
            true,
        ));
    }
    // 索引可能走 CONCURRENTLY（事务外、晚于事务组执行）：这类索引的注释要排到它建好之后，
    // 否则事务组里 `COMMENT ON INDEX` 会因索引尚不存在而整组回滚。
    // 比较对象名的最后一段（手写快照可能不限定 schema，pg_dump 总是限定）
    // target 形如 `INDEX public.t_a_idx`：去掉对象关键字后取最后一段
    let index_name_of = |text: &str| -> String {
        text.split_once(' ')
            .map(|(_, rest)| rest)
            .unwrap_or(text)
            .replace('"', "")
            .to_lowercase()
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let concurrent_index_names: Vec<String> = if options.index_concurrently {
        buckets
            .index_creates
            .iter()
            .map(|index| index.name.to_lowercase())
            .collect()
    } else {
        Vec::new()
    };
    for comment in &buckets.comments_create {
        let after_concurrent_index = comment.object_type == "INDEX"
            && concurrent_index_names.contains(&index_name_of(&comment.target));
        let change = step(
            ObjectKind::Comment,
            &comment.target,
            ChangeKind::Alter,
            "set comment",
            Risk::Safe,
            emit::comment(comment),
            !after_concurrent_index,
        );
        if after_concurrent_index {
            concurrent.push(change);
        } else {
            transactional.push(change);
        }
    }

    // 16. 序列归属与选项 → 18. 删序列（域已在建表前创建）
    // 新建的归属序列：CREATE SEQUENCE 没有 OWNED BY 子句，表存在后再归属
    for seq in buckets
        .sequences_create
        .iter()
        .filter(|seq| seq.owned_by.is_some())
    {
        transactional.push(step(
            ObjectKind::Sequence,
            &QualifiedName::new(&seq.schema, &seq.name).display(),
            ChangeKind::Alter,
            "set sequence owner",
            Risk::Safe,
            emit::reown_sequence(seq),
            true,
        ));
    }
    for seq in &buckets.sequences_reown {
        transactional.push(step(
            ObjectKind::Sequence,
            &QualifiedName::new(&seq.schema, &seq.name).display(),
            ChangeKind::Alter,
            "set sequence owner",
            Risk::Safe,
            emit::reown_sequence(seq),
            true,
        ));
    }
    for seq in &buckets.sequences_alter {
        transactional.push(step(
            ObjectKind::Sequence,
            &QualifiedName::new(&seq.schema, &seq.name).display(),
            ChangeKind::Alter,
            "alter sequence",
            Risk::Safe,
            emit::alter_sequence(seq),
            true,
        ));
    }
    for seq in &buckets.sequences_drop {
        transactional.push(step(
            ObjectKind::Sequence,
            &QualifiedName::new(&seq.schema, &seq.name).display(),
            ChangeKind::Drop,
            "drop sequence",
            Risk::Destructive,
            emit::drop_sequence(seq),
            true,
        ));
    }

    // 19. 删域/枚举/扩展 → 20. 删 schema（无 CASCADE：残留对象会让事务失败并如实报错）
    for domain in &buckets.domains_drop {
        transactional.push(step(
            ObjectKind::Domain,
            &QualifiedName::new(&domain.schema, &domain.name).display(),
            ChangeKind::Drop,
            "drop domain",
            Risk::Destructive,
            emit::drop_domain(domain),
            true,
        ));
    }
    for en in &buckets.enums_drop {
        transactional.push(step(
            ObjectKind::Enum,
            &QualifiedName::new(&en.schema, &en.name).display(),
            ChangeKind::Drop,
            "drop enum",
            Risk::Destructive,
            emit::drop_enum(en),
            true,
        ));
    }
    for ext in &buckets.extensions_drop {
        transactional.push(step(
            ObjectKind::Extension,
            &ext.name,
            ChangeKind::Drop,
            "drop extension",
            Risk::Destructive,
            emit::drop_extension(ext),
            true,
        ));
    }
    for schema in &buckets.schemas_drop {
        transactional.push(step(
            ObjectKind::Schema,
            schema,
            ChangeKind::Drop,
            "drop schema",
            Risk::Destructive,
            emit::drop_schema(schema),
            true,
        ));
    }
    for manual in &buckets.manual {
        transactional.push(SchemaChange::manual(
            manual.object_kind,
            manual.qualified_name.clone(),
            ChangeKind::Alter,
            manual.detail.clone(),
            manual.reason.clone(),
        ));
    }

    assemble(transactional, concurrent)
}

/// 新表按依赖排序：分区父表 / 被继承表必须先于子表创建。输入已按名字排序；
/// 每轮选出所有父依赖都已存在（在 current 里或已选出）的表，保持名字顺序；
/// 剩余无法满足依赖的表按原顺序追加，交给 PG 报错回滚。
fn order_tables_create(tables: &[PgTable], current: &SchemaModel) -> Vec<PgTable> {
    fn exists(name: &QualifiedName, current: &SchemaModel, ordered: &[PgTable]) -> bool {
        current.table(&name.schema, &name.name).is_some()
            || ordered
                .iter()
                .any(|t| t.schema == name.schema && t.name == name.name)
    }
    let mut ordered: Vec<PgTable> = Vec::with_capacity(tables.len());
    let mut pending: Vec<PgTable> = tables.to_vec();
    while !pending.is_empty() {
        let mut progressed = false;
        let mut remaining = Vec::new();
        for table in pending {
            // 分区父表 / 被继承表必须先存在（已在本计划内创建或本来就有）；
            // 带边界却没有父记录的异常快照交给 PG 报错
            let parents_ready = table
                .partition_parent
                .iter()
                .chain(table.inherits.iter())
                .all(|parent| exists(parent, current, &ordered));
            if parents_ready {
                ordered.push(table);
                progressed = true;
            } else {
                remaining.push(table);
            }
        }
        if !progressed {
            ordered.extend(remaining);
            break;
        }
        pending = remaining;
    }
    ordered
}

fn concurrent_or_transactional(
    concurrent: &mut Vec<SchemaChange>,
    transactional: &mut Vec<SchemaChange>,
    concurrently: bool,
    change: SchemaChange,
) {
    if concurrently {
        concurrent.push(change);
    } else {
        transactional.push(change);
    }
}

fn step(
    object_kind: ObjectKind,
    qualified_name: &str,
    change: ChangeKind,
    detail: &str,
    risk: Risk,
    sql: String,
    transactional: bool,
) -> SchemaChange {
    SchemaChange {
        object_kind,
        qualified_name: qualified_name.to_owned(),
        change,
        detail: detail.to_owned(),
        risk,
        destructive: risk == Risk::Destructive,
        transactional,
        sql: Some(sql),
        manual_reason: None,
    }
}

fn kind_word(kind: ConstraintKind) -> &'static str {
    match kind {
        ConstraintKind::PrimaryKey => "primary key",
        ConstraintKind::Unique => "unique",
        ConstraintKind::Check => "check",
        ConstraintKind::ForeignKey => "foreign key",
        ConstraintKind::Exclusion => "exclusion",
    }
}

fn add_constraint_step(table: &QualifiedName, constraint: &PgConstraint) -> SchemaChange {
    step(
        ObjectKind::Constraint,
        &format!(
            "{}.{}",
            table.display(),
            constraint.name.as_deref().unwrap_or("")
        ),
        ChangeKind::Create,
        &format!("add {} constraint", kind_word(constraint.kind)),
        Risk::Safe,
        emit::add_constraint(table, constraint),
        true,
    )
}

fn drop_constraint_step(
    table: &QualifiedName,
    constraint: &PgConstraint,
    detail: &str,
) -> SchemaChange {
    step(
        ObjectKind::Constraint,
        &format!(
            "{}.{}",
            table.display(),
            constraint.name.as_deref().unwrap_or("")
        ),
        ChangeKind::Drop,
        detail,
        Risk::Destructive,
        emit::drop_constraint(table, constraint.name.as_deref().unwrap_or("")),
        true,
    )
}

fn push_column_changes(
    table: &QualifiedName,
    changes: &[ColumnChange],
    out: &mut Vec<SchemaChange>,
) {
    for change in changes {
        match change {
            ColumnChange::Add(column) => out.push(step(
                ObjectKind::Column,
                &format!("{}.{}", table.display(), column.name),
                ChangeKind::Create,
                &format!("add column {}", column.name),
                Risk::Safe,
                emit::add_column(table, column),
                true,
            )),
            ColumnChange::Type {
                column,
                data_type,
                collation,
            } => out.push(step(
                ObjectKind::Column,
                &format!("{}.{}", table.display(), column),
                ChangeKind::Alter,
                &format!("alter column {column} type {}", data_type.display()),
                Risk::Risky,
                emit::set_column_type(table, column, data_type, collation.as_deref()),
                true,
            )),
            ColumnChange::Default { column, default } => {
                let (detail, sql) = match default {
                    Some(expr) => (
                        format!("set default on column {column}"),
                        emit::set_default(table, column, expr),
                    ),
                    None => (
                        format!("drop default on column {column}"),
                        emit::drop_default(table, column),
                    ),
                };
                out.push(step(
                    ObjectKind::Column,
                    &format!("{}.{}", table.display(), column),
                    ChangeKind::Alter,
                    &detail,
                    Risk::Risky,
                    sql,
                    true,
                ));
            }
            ColumnChange::NotNull { column, not_null } => out.push(step(
                ObjectKind::Column,
                &format!("{}.{}", table.display(), column),
                ChangeKind::Alter,
                &format!(
                    "{} not null on column {column}",
                    if *not_null { "set" } else { "drop" }
                ),
                Risk::Risky,
                emit::set_not_null(table, column, *not_null),
                true,
            )),
            ColumnChange::Identity {
                column,
                data_type,
                identity,
                identity_sequence,
                had_identity,
            } => {
                let (detail, sql) = match identity {
                    Some(kind) if *had_identity => (
                        format!("set identity on column {column}"),
                        emit::set_identity(table, column, *kind),
                    ),
                    Some(kind) => (
                        format!("add identity on column {column}"),
                        emit::add_identity(
                            table,
                            column,
                            data_type,
                            *kind,
                            identity_sequence.as_ref(),
                        ),
                    ),
                    None => (
                        format!("drop identity on column {column}"),
                        emit::drop_identity(table, column),
                    ),
                };
                out.push(step(
                    ObjectKind::Column,
                    &format!("{}.{}", table.display(), column),
                    ChangeKind::Alter,
                    &detail,
                    Risk::Risky,
                    sql,
                    true,
                ));
            }
            ColumnChange::IdentitySequence { column, from, to } => {
                for (detail, sql) in emit::identity_sequence_statements(table, column, from, to) {
                    out.push(step(
                        ObjectKind::Column,
                        &format!("{}.{}", table.display(), column),
                        ChangeKind::Alter,
                        &detail,
                        Risk::Risky,
                        sql,
                        true,
                    ));
                }
            }
            ColumnChange::Generated { column, generated } => {
                let (detail, sql) = match generated {
                    Some(expr) => (
                        format!("set expression on column {column}"),
                        emit::set_expression(table, column, expr),
                    ),
                    None => (
                        format!("drop expression on column {column}"),
                        emit::drop_expression(table, column),
                    ),
                };
                out.push(step(
                    ObjectKind::Column,
                    &format!("{}.{}", table.display(), column),
                    ChangeKind::Alter,
                    &detail,
                    Risk::Risky,
                    sql,
                    true,
                ));
            }
        }
    }
}

/// 拼装 SQL 文本、行号表、摘要与哈希。
fn assemble(transactional: Vec<SchemaChange>, concurrent: Vec<SchemaChange>) -> SchemaPlan {
    let mut changes = Vec::with_capacity(transactional.len() + concurrent.len());
    changes.extend(transactional.iter().cloned());
    changes.extend(concurrent.iter().cloned());

    let mut summary = DiffSummary::default();
    for change in &changes {
        let bucket = match change.change {
            ChangeKind::Create => &mut summary.create,
            ChangeKind::Alter => &mut summary.alter,
            ChangeKind::Drop => &mut summary.drop,
        };
        let key = format!("{:?}", change.object_kind);
        *bucket.entry(key).or_insert(0) += 1;
        if change.destructive {
            summary.destructive += 1;
        }
        if change.manual_reason.is_some() {
            summary.manual += 1;
        }
    }

    let (transactional_sql, transactional_lines) = render(&transactional);
    let (concurrent_sql, _) = render(&concurrent);
    let mut hasher = Sha256::new();
    hasher.update(transactional_sql.as_bytes());
    hasher.update(b"\n-- concurrent\n");
    hasher.update(concurrent_sql.as_bytes());
    let plan_hash: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    SchemaPlan {
        plan_hash,
        summary,
        changes,
        transactional_sql,
        concurrent_sql,
        transactional_lines,
    }
}

/// 每条语句前加 `-- [n] <object> <name>` 标记行；返回文本与每条语句的 1-based 起始行。
fn render(changes: &[SchemaChange]) -> (String, Vec<usize>) {
    let mut text = String::new();
    let mut lines = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        if !text.is_empty() {
            text.push('\n');
        }
        if let Some(reason) = &change.manual_reason {
            text.push_str(&format!(
                "-- [{index}] MANUAL {}: {} ({reason})\n",
                change.qualified_name, change.detail
            ));
            continue;
        }
        let Some(sql) = &change.sql else {
            continue;
        };
        text.push_str(&format!(
            "-- [{index}] {:?} {}: {}\n",
            change.object_kind, change.qualified_name, change.detail
        ));
        lines.push(text.lines().count() + 1);
        text.push_str(sql);
        text.push(';');
        text.push('\n');
    }
    (text, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_snapshot;

    fn plan(current: &str, target: &str) -> SchemaPlan {
        build_plan(
            &parse_snapshot(current).unwrap(),
            &parse_snapshot(target).unwrap(),
            DiffOptions::default(),
        )
    }

    fn sql_of(plan: &SchemaPlan) -> Vec<String> {
        plan.changes.iter().filter_map(|c| c.sql.clone()).collect()
    }

    #[test]
    fn identical_snapshots_produce_empty_plan() {
        let p = plan(
            "CREATE TABLE public.t (a int PRIMARY KEY);",
            "CREATE TABLE public.t (a integer NOT NULL); ALTER TABLE ONLY public.t ADD CONSTRAINT t_pkey PRIMARY KEY (a);",
        );
        assert!(p.is_empty());
        assert_eq!(p.plan_hash.len(), 64);
    }

    #[test]
    fn plan_orders_drops_before_creates_and_fks_last() {
        let current = r#"
CREATE TABLE public.old (id int PRIMARY KEY);
CREATE TABLE public.orders (id int PRIMARY KEY, customer_id int, note text);
CREATE INDEX orders_note_idx ON public.orders (note);
ALTER TABLE public.orders ADD CONSTRAINT fk FOREIGN KEY (customer_id) REFERENCES public.old (id);
"#;
        let target = r#"
CREATE TABLE public.orders (id int PRIMARY KEY, customer_id int NOT NULL, total numeric(10,2));
CREATE TABLE public.customers (id int PRIMARY KEY);
ALTER TABLE public.orders ADD CONSTRAINT fk FOREIGN KEY (customer_id) REFERENCES public.customers (id) ON DELETE CASCADE;
CREATE INDEX orders_total_idx ON public.orders (total) WHERE (total > 0);
"#;
        let p = plan(current, target);
        let sql = sql_of(&p);
        let position = |needle: &str| {
            sql.iter()
                .position(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing: {sql:#?}"))
        };
        // 删 FK 先于删表；删索引先于删列；建表先于加 FK；索引在约束之后
        assert!(position("DROP CONSTRAINT \"fk\"") < position("DROP TABLE \"public\".\"old\""));
        assert!(position("DROP INDEX") < position("DROP COLUMN \"note\""));
        assert!(
            position("CREATE TABLE \"public\".\"customers\"") < position("ADD CONSTRAINT \"fk\"")
        );
        assert!(position("CREATE INDEX \"orders_total_idx\"") < position("ADD CONSTRAINT \"fk\""));
        assert!(sql.iter().any(|s| {
            s.contains("ALTER TABLE \"public\".\"orders\" ADD COLUMN \"total\" numeric(10, 2)")
        }));
        assert!(
            sql.iter()
                .any(|s| s.contains("ALTER COLUMN \"customer_id\" SET NOT NULL"))
        );
        assert_eq!(p.summary.drop.get("Table"), Some(&1));
        assert_eq!(p.summary.destructive, 4); // drop constraint, drop table, drop index, drop column
    }

    #[test]
    fn domain_constraint_names_are_not_identity() {
        let p = plan(
            "CREATE DOMAIN public.zip AS text CHECK (VALUE ~ '^\\d{6}$');",
            "CREATE DOMAIN public.zip AS text CONSTRAINT zip_check CHECK ((VALUE ~ '^\\d{6}$'::text));",
        );
        assert!(p.is_empty(), "{p:#?}");
    }

    #[test]
    fn enum_label_removal_is_manual_and_blocks_convergence() {
        let p = plan(
            "CREATE TYPE public.k AS ENUM ('a', 'b', 'c');",
            "CREATE TYPE public.k AS ENUM ('a', 'b');",
        );
        assert_eq!(p.summary.manual, 1);
        assert!(p.changes.iter().all(|c| c.sql.is_none()));
        assert!(p.transactional_sql.contains("MANUAL"));
    }

    #[test]
    fn concurrent_indexes_go_to_concurrent_group() {
        let current = "CREATE TABLE public.t (a int);";
        let target = "CREATE TABLE public.t (a int); CREATE INDEX t_a_idx ON public.t (a);";
        let p = build_plan(
            &parse_snapshot(current).unwrap(),
            &parse_snapshot(target).unwrap(),
            DiffOptions {
                index_concurrently: true,
            },
        );
        assert!(p.transactional_sql.is_empty());
        assert!(p.concurrent_sql.contains("CREATE INDEX CONCURRENTLY"));
        assert!(!p.changes[0].transactional);
        assert_eq!(p.changes[0].risk, Risk::Safe);
    }

    #[test]
    fn serial_column_add_creates_sequence_and_reowns_after_table() {
        let current = "CREATE TABLE public.t (a int);";
        let target = "CREATE TABLE public.t (a int, b serial);";
        let p = plan(current, target);
        let sql = sql_of(&p);
        let seq = sql
            .iter()
            .position(|s| s.starts_with("CREATE SEQUENCE \"public\".\"t_b_seq\""))
            .unwrap();
        let column = sql
            .iter()
            .position(|s| s.contains("ADD COLUMN \"b\" int4 DEFAULT nextval"))
            .unwrap_or_else(|| panic!("{sql:#?}"));
        let reown = sql
            .iter()
            .position(|s| s.contains("ALTER SEQUENCE") && s.contains("OWNED BY"))
            .unwrap();
        assert!(seq < column && column < reown, "{sql:#?}");
    }

    #[test]
    fn plan_hash_is_deterministic_and_lines_point_at_statements() {
        let current = "CREATE TABLE public.t (a int);";
        let target = "CREATE TABLE public.t (a int, b text); CREATE INDEX t_b_idx ON public.t (b);";
        let p1 = plan(current, target);
        let p2 = plan(current, target);
        assert_eq!(p1.plan_hash, p2.plan_hash);
        let lines: Vec<&str> = p1.transactional_sql.lines().collect();
        for (i, &line) in p1.transactional_lines.iter().enumerate() {
            assert!(
                !lines[line - 1].starts_with("--"),
                "line {line}: {}",
                lines[line - 1]
            );
            assert!(lines[line - 1].contains(["ADD COLUMN", "CREATE INDEX"][i]));
        }
        let rendered = p1
            .changes
            .iter()
            .filter_map(|c| c.sql.clone())
            .collect::<Vec<_>>();
        // 每条生成的语句都能被 pg_query 解析
        for sql in rendered {
            pg_query::parse(&format!("{sql};"), 0).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    #[test]
    fn new_domain_is_created_before_tables_that_use_it() {
        let p = plan(
            "CREATE TABLE public.t (a int);",
            "CREATE TABLE public.t (a int);\nCREATE DOMAIN public.zip AS text CHECK (VALUE ~ '^\\d{6}$');\nCREATE TABLE public.u (z public.zip);",
        );
        let sql = sql_of(&p);
        let domain = sql
            .iter()
            .position(|s| s.starts_with("CREATE DOMAIN"))
            .unwrap_or_else(|| panic!("{sql:#?}"));
        let table = sql
            .iter()
            .position(|s| s.contains("CREATE TABLE \"public\".\"u\""))
            .unwrap_or_else(|| panic!("{sql:#?}"));
        assert!(
            domain < table,
            "domain must exist before the table using it: {sql:#?}"
        );
    }

    #[test]
    fn partition_parents_and_inherited_parents_are_created_before_children() {
        // 子表名字排在父表前面（a_events < events），不能按字母序建表
        let p = plan(
            "CREATE TABLE public.t (a int);",
            "CREATE TABLE public.events (id int, created_at date) PARTITION BY RANGE (created_at);\nCREATE TABLE public.a_events PARTITION OF public.events FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');\nCREATE TABLE public.zz_child () INHERITS (public.events);",
        );
        let sql = sql_of(&p);
        let position = |needle: &str| {
            sql.iter()
                .position(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing: {sql:#?}"))
        };
        let parent = position("CREATE TABLE \"public\".\"events\"");
        assert!(
            parent < position("CREATE TABLE \"public\".\"a_events\""),
            "{sql:#?}"
        );
        assert!(
            parent < position("CREATE TABLE \"public\".\"zz_child\""),
            "{sql:#?}"
        );
        for statement in &sql {
            pg_query::parse(&format!("{statement};"), 0)
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
    }

    #[test]
    fn exclusion_constraints_on_new_tables_are_not_lost() {
        let p = plan(
            "CREATE TABLE public.t (a int);",
            "CREATE TABLE public.t (a int);\nCREATE TABLE public.b (id int, r int4range, EXCLUDE USING gist (r WITH &&));",
        );
        let sql = sql_of(&p);
        assert!(
            sql.iter()
                .any(|s| s.contains("EXCLUDE USING gist (\"r\" WITH &&)")),
            "exclusion constraint must be emitted: {sql:#?}"
        );
        // 与 drop 配合时也要按约束处理
        let back = plan(
            "CREATE TABLE public.t (a int); CREATE TABLE public.b (id int, r int4range, EXCLUDE USING gist (r WITH &&));",
            "CREATE TABLE public.t (a int);",
        );
        assert!(back.summary.drop.get("Table") == Some(&1));
    }

    #[test]
    fn dropping_serial_column_does_not_drop_its_sequence_explicitly() {
        let p = plan(
            "CREATE TABLE public.t (a serial, b int);",
            "CREATE TABLE public.t (b int);",
        );
        assert!(sql_of(&p).iter().all(|s| !s.contains("DROP SEQUENCE")));
        assert!(sql_of(&p).iter().any(|s| s.contains("DROP COLUMN \"a\"")));
    }
}
