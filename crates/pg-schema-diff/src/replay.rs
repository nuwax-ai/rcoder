//! 快照重放：按"完整快照"语义把每条语句应用到内存 [`SchemaModel`]。
//!
//! 接受描述终态的语句（pg_dump 快照会出现的全部形态，以及手写快照里只做"累加"的
//! `ALTER TABLE ADD COLUMN/ADD CONSTRAINT/SET DEFAULT/SET NOT NULL/ALTER COLUMN TYPE`）；
//! `DROP`/`RENAME` 这类增量语义直接拒绝。二期对象与非结构语句记入 `ignored[]`。

use std::collections::{BTreeMap, BTreeSet};

use pg_query::protobuf::node::Node as NodeEnum;
use pg_query::protobuf::{
    AlterTableStmt, CommentStmt, Constraint, CreateStmt, CreateTableAsStmt, IndexStmt, ObjectType,
    RangeVar, VariableSetKind,
};
use shared_types::pg_schema::model::*;

use crate::error::{Result, SnapshotInvalid, SnapshotResult};
use crate::expr::{self, ExprContext};
use crate::names::{self, NameContext};
use crate::objects::{self, SequenceOptions};
use crate::phase2;
use crate::preprocess;

/// 解析一份完整快照 SQL。
pub fn parse_snapshot(sql: &str) -> Result<SchemaModel> {
    let text = preprocess::strip_psql_meta_commands(sql);
    let statements = preprocess::split_statements(&text)?;
    let mut builder = SchemaBuilder::default();
    for statement in &statements {
        builder
            .apply(statement)
            .map_err(|error| error.at(statement.index, &statement.sql))?;
    }
    let mut model = builder.finish();
    model.statement_count = statements.len();
    Ok(model)
}

#[derive(Default)]
struct SchemaBuilder {
    model: SchemaModel,
    /// 当前 `search_path` 的默认 schema；空串表示显式置空（未限定名不可解析）。
    default_schema: String,
    /// 是否已经出现过 `SET search_path`。
    search_path_seen: bool,
    /// 每张表已登记的约束名（含 PG 默认名），用于默认名的冲突编号。
    constraint_names: BTreeMap<QualifiedName, Vec<String>>,
    /// 快照里第一条 `CREATE TABLE` 的语句序号（其之前的函数须先于建表创建）。
    first_table_order: Option<usize>,
    /// 不纳入 diff 的关系（物化视图、`CREATE TABLE AS`）：建语句记入 `ignored[]`，
    /// 挂在它们上面的索引和注释随关系一起忽略。它们不会在目标端创建，但也不是"未知的表"。
    ignored_relations: BTreeSet<QualifiedName>,
    /// 建在不纳入 diff 的关系上的索引（schema + 索引名），用于忽略它们的注释。
    ignored_indexes: BTreeSet<QualifiedName>,
}

impl SchemaBuilder {
    fn new_table(&mut self, table: PgTable) -> SnapshotResult<()> {
        let key = QualifiedName::new(table.schema.clone(), table.name.clone());
        if self.model.table(&table.schema, &table.name).is_some() {
            return Err(SnapshotInvalid::new(format!(
                "table {} is defined twice in the snapshot",
                key.display()
            )));
        }
        let mut seen_columns = BTreeSet::new();
        if let Some(duplicate) = table
            .columns
            .iter()
            .map(|c| c.name.to_lowercase())
            .find(|name| !seen_columns.insert(name.clone()))
        {
            return Err(SnapshotInvalid::new(format!(
                "column {duplicate} is declared twice on table {}",
                key.display()
            )));
        }
        for constraint in &table.constraints {
            self.register_constraint_name(&key, constraint)?;
        }
        self.model.tables.push(table);
        Ok(())
    }

    fn register_constraint_name(
        &mut self,
        table: &QualifiedName,
        constraint: &PgConstraint,
    ) -> SnapshotResult<()> {
        let Some(name) = &constraint.name else {
            return Ok(());
        };
        let names = self.constraint_names.entry(table.clone()).or_default();
        if names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Err(SnapshotInvalid::new(format!(
                "constraint name {name} is declared twice on table {}",
                table.display()
            )));
        }
        names.push(name.clone());
        Ok(())
    }

    fn next_default_name(&self, table: &QualifiedName, base: &str) -> String {
        let used = self.constraint_names.get(table);
        let mut pass = 0usize;
        loop {
            let candidate = names::numbered_constraint_name(base, pass);
            let taken = used.is_some_and(|names| names.contains(&candidate));
            if !taken {
                return candidate;
            }
            pass += 1;
        }
    }

    fn table_mut(&mut self, qualified: &QualifiedName) -> SnapshotResult<&mut PgTable> {
        let table = self
            .model
            .tables
            .iter_mut()
            .find(|t| t.schema == qualified.schema && t.name == qualified.name);
        table.ok_or_else(|| {
            SnapshotInvalid::new(format!(
                "statement refers to unknown table {}",
                qualified.display()
            ))
        })
    }

    /// 表列上下文（表达式里的隐式 cast 剥离用）；视图上的触发器没有列上下文。
    fn expr_context_for(&self, table: &QualifiedName) -> ExprContext {
        let columns = self
            .model
            .table(&table.schema, &table.name)
            .map(|t| t.columns.clone())
            .unwrap_or_default();
        objects::cast_context(&columns, &self.model.domains)
    }

    fn create_view(
        &mut self,
        v: &pg_query::protobuf::ViewStmt,
        ddl: &str,
        index: usize,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let view = phase2::view(v, ddl, index, ctx)?;
        if self.model.view(&view.schema, &view.name).is_some() {
            return Err(SnapshotInvalid::new(format!(
                "view {} is declared twice in the snapshot",
                QualifiedName::new(&view.schema, &view.name).display()
            )));
        }
        self.model.views.push(view);
        Ok(())
    }

    fn create_function(
        &mut self,
        f: &pg_query::protobuf::CreateFunctionStmt,
        ddl: &str,
        index: usize,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let function = phase2::function(f, ddl, index, ctx)?;
        let identity = |f: &PgFunction| {
            (
                f.schema.clone(),
                f.name.clone(),
                f.args
                    .iter()
                    .map(|a| (a.mode.clone(), a.data_type.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        let key = identity(&function);
        if self.model.functions.iter().any(|f| identity(f) == key) {
            return Err(SnapshotInvalid::new(format!(
                "function {}({}) is declared twice in the snapshot",
                QualifiedName::new(&function.schema, &function.name).display(),
                function
                    .args
                    .iter()
                    .map(|a| a.data_type.display())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        self.model.functions.push(function);
        Ok(())
    }

    fn create_trigger(
        &mut self,
        t: &pg_query::protobuf::CreateTrigStmt,
        ddl: &str,
        index: usize,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let rv = t
            .relation
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("CREATE TRIGGER without target table"))?;
        let table = names::qualified_name(rv, ctx)?;
        let on_table = self.model.table(&table.schema, &table.name).is_some();
        let on_view = self.model.view(&table.schema, &table.name).is_some();
        if !on_table && !on_view {
            return Err(SnapshotInvalid::new(format!(
                "CREATE TRIGGER on unknown relation {}",
                table.display()
            )));
        }
        let expr_ctx = if on_table {
            self.expr_context_for(&table)
        } else {
            ExprContext::new(Vec::new())
        };
        let trigger = phase2::trigger(t, ddl, index, table, &expr_ctx, ctx)?;
        if self
            .model
            .triggers
            .iter()
            .any(|x| x.table == trigger.table && x.name.eq_ignore_ascii_case(&trigger.name))
        {
            return Err(SnapshotInvalid::new(format!(
                "trigger {} on {} is declared twice in the snapshot",
                trigger.name,
                trigger.table.display()
            )));
        }
        self.model.triggers.push(trigger);
        Ok(())
    }

    fn create_policy(
        &mut self,
        p: &pg_query::protobuf::CreatePolicyStmt,
        ddl: &str,
        index: usize,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let rv = p
            .table
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("CREATE POLICY without target table"))?;
        let table = names::qualified_name(rv, ctx)?;
        if self.model.table(&table.schema, &table.name).is_none() {
            return Err(SnapshotInvalid::new(format!(
                "CREATE POLICY on unknown table {}",
                table.display()
            )));
        }
        let expr_ctx = self.expr_context_for(&table);
        let policy = phase2::policy(p, ddl, index, table, &expr_ctx)?;
        if self
            .model
            .policies
            .iter()
            .any(|x| x.table == policy.table && x.name.eq_ignore_ascii_case(&policy.name))
        {
            return Err(SnapshotInvalid::new(format!(
                "policy {} on {} is declared twice in the snapshot",
                policy.name,
                policy.table.display()
            )));
        }
        self.model.policies.push(policy);
        Ok(())
    }

    fn add_comment(&mut self, c: &CommentStmt, ddl: &str, index: usize) -> SnapshotResult<()> {
        // `IS NULL` 表示没有注释：与不出现等价
        if c.comment.is_empty() {
            return Ok(());
        }
        let comment = phase2::comment(ddl, &c.comment, index)?;
        if self
            .model
            .comments
            .iter()
            .any(|x| x.object_type == comment.object_type && x.target == comment.target)
        {
            return Err(SnapshotInvalid::new(format!(
                "comment on {} is declared twice in the snapshot",
                comment.target
            )));
        }
        self.model.comments.push(comment);
        Ok(())
    }

    /// 物化视图 / `CREATE TABLE AS` 不纳入 diff（理由见 [`Self::apply`]）。登记目标关系，
    /// 之后挂在它上面的索引、注释跟着忽略，而不是按"未知的表"让整份快照作废。
    fn ignore_relation(
        &mut self,
        c: &CreateTableAsStmt,
        index: usize,
        src: &str,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let name = match c.into.as_deref().and_then(|into| into.rel.as_ref()) {
            Some(rv) => {
                let qualified = names::qualified_name(rv, ctx)?;
                self.ignored_relations.insert(qualified.clone());
                Some(qualified.display())
            }
            None => None,
        };
        self.ignore(index, src, "CreateTableAsStmt", name)
    }

    /// 注释的对象是不纳入 diff 的关系（物化视图本身、它的列）或建在它上面的索引：
    /// 这些对象不会在目标端创建，注释随之忽略。
    fn comment_targets_ignored(&self, c: &CommentStmt, ctx: &NameContext<'_>) -> bool {
        let names: Vec<&str> = c
            .object
            .as_deref()
            .and_then(|node| node.node.as_ref())
            .map(|object| match object {
                NodeEnum::List(list) => list
                    .items
                    .iter()
                    .filter_map(|item| match item.node.as_ref() {
                        Some(NodeEnum::String(s)) => Some(s.sval.as_str()),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .unwrap_or_default();
        // 限定名 `[schema, 对象, …]`；未限定名回落到当前默认 schema。
        let qualified = |head: &[&str]| match head {
            [name] => Some(QualifiedName::new(ctx.default_schema, *name)),
            [schema, name, ..] => Some(QualifiedName::new(*schema, *name)),
            _ => None,
        };
        let target = match c.objtype() {
            ObjectType::ObjectMatview => return true,
            // `[schema, 关系, 列]`：关系是最后一个名字之前的全部
            ObjectType::ObjectColumn => names
                .split_last()
                .and_then(|(_, relation)| qualified(relation)),
            ObjectType::ObjectIndex => qualified(&names),
            _ => None,
        };
        target.is_some_and(|target| {
            self.ignored_relations.contains(&target) || self.ignored_indexes.contains(&target)
        })
    }

    fn ignore(
        &mut self,
        index: usize,
        src: &str,
        kind: &str,
        name: Option<String>,
    ) -> SnapshotResult<()> {
        self.model.ignored.push(IgnoredStatement {
            index,
            kind: kind.to_owned(),
            name,
            head: crate::error::head_line(src),
        });
        Ok(())
    }

    fn apply(&mut self, statement: &preprocess::Statement) -> SnapshotResult<()> {
        let parsed = pg_query::parse(&statement.sql, 0)
            .map_err(|error| SnapshotInvalid::new(format!("syntax error: {error}")))?;
        let raws = &parsed.protobuf.stmts;
        if raws.len() != 1 {
            return Err(SnapshotInvalid::new("expected exactly one statement"));
        }
        let raw = &raws[0];
        let node = raw
            .stmt
            .as_deref()
            .ok_or_else(|| SnapshotInvalid::new("empty statement"))?;
        let node_enum = node
            .node
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("empty statement"))?;
        if matches!(node_enum, NodeEnum::CreateStmt(_)) {
            self.first_table_order = Some(
                self.first_table_order
                    .map_or(statement.index, |m| m.min(statement.index)),
            );
        }
        // 二期对象保留语句原文（去掉前导注释），生成的 DDL 以它为依据
        let ddl = phase2::statement_text(&statement.sql, raw.stmt_location, raw.stmt_len);
        let default_schema = if !self.search_path_seen && self.default_schema.is_empty() {
            "public".to_owned()
        } else {
            self.default_schema.clone()
        };
        let ctx = NameContext {
            src: &statement.sql,
            default_schema: &default_schema,
        };
        let index = statement.index;
        let src = statement.sql.as_str();
        match node_enum {
            NodeEnum::CreateSchemaStmt(s) => self.create_schema(s, &ctx),
            NodeEnum::CreateExtensionStmt(e) => {
                let ext = objects::extension(e, &ctx);
                if self.model.extensions.iter().any(|x| x.name == ext.name) {
                    if e.if_not_exists {
                        return Ok(());
                    }
                    return Err(SnapshotInvalid::new(format!(
                        "extension {} is declared twice",
                        ext.name
                    )));
                }
                self.model.extensions.push(ext);
                Ok(())
            }
            NodeEnum::CreateSeqStmt(s) => self.create_sequence(s, &ctx),
            NodeEnum::AlterSeqStmt(s) => self.alter_sequence(s, &ctx),
            NodeEnum::CreateEnumStmt(e) => {
                let en = objects::enumeration(e, &ctx)?;
                if self
                    .model
                    .enums
                    .iter()
                    .any(|x| x.schema == en.schema && x.name == en.name)
                {
                    return Err(SnapshotInvalid::new(format!(
                        "type {}.{} is declared twice",
                        en.schema, en.name
                    )));
                }
                self.model.enums.push(en);
                Ok(())
            }
            NodeEnum::AlterEnumStmt(e) => self.alter_enum(e, &ctx),
            NodeEnum::CreateDomainStmt(d) => {
                let domain = objects::domain(d, &ctx)?;
                self.model.domains.push(domain);
                Ok(())
            }
            NodeEnum::AlterDomainStmt(d) => self.alter_domain(d, &ctx),
            NodeEnum::CreateStmt(c) => self.create_table(c, &ctx),
            NodeEnum::AlterTableStmt(a) => self.alter_table(a, index, &ctx),
            NodeEnum::IndexStmt(i) => self.create_index(i, index, &ctx),
            NodeEnum::VariableSetStmt(v) => self.variable_set(v, &ctx),
            NodeEnum::SelectStmt(s) => self.select_statement(s, index, &ctx),

            // 二期对象（已纳入 diff）：视图 / 函数 / 触发器 / 行级安全策略 / 注释
            NodeEnum::ViewStmt(v) => self.create_view(v, &ddl, index, &ctx),
            NodeEnum::CreateFunctionStmt(f) => self.create_function(f, &ddl, index, &ctx),
            NodeEnum::CreateTrigStmt(t) => self.create_trigger(t, &ddl, index, &ctx),
            NodeEnum::CreatePolicyStmt(p) => self.create_policy(p, &ddl, index, &ctx),
            NodeEnum::CommentStmt(c) => {
                if self.comment_targets_ignored(c, &ctx) {
                    return self.ignore(index, src, "CommentStmt", None);
                }
                self.add_comment(c, &ddl, index)
            }

            // 物化视图等：schema-only 导出为 WITH NO DATA，重建会清空数据，仍不纳入 diff；
            // 目标关系登记为"不纳入 diff"，其上的索引、注释随之忽略（见 ignore_relation）
            NodeEnum::CreateTableAsStmt(c) => self.ignore_relation(c, index, src, &ctx),
            NodeEnum::RefreshMatViewStmt(_) => self.ignore(index, src, "RefreshMatViewStmt", None),
            NodeEnum::AlterFunctionStmt(_) => self.ignore(index, src, "AlterFunctionStmt", None),
            NodeEnum::CreateEventTrigStmt(_) | NodeEnum::AlterEventTrigStmt(_) => {
                self.ignore(index, src, "EventTriggerStmt", None)
            }
            NodeEnum::AlterPolicyStmt(_) => self.ignore(index, src, "AlterPolicyStmt", None),
            NodeEnum::DefineStmt(_)
            | NodeEnum::CompositeTypeStmt(_)
            | NodeEnum::CreateRangeStmt(_)
            | NodeEnum::AlterTypeStmt(_)
            | NodeEnum::RuleStmt(_)
            | NodeEnum::CreateOpClassStmt(_)
            | NodeEnum::CreateOpFamilyStmt(_)
            | NodeEnum::AlterOpFamilyStmt(_)
            | NodeEnum::CreateStatsStmt(_)
            | NodeEnum::AlterStatsStmt(_)
            | NodeEnum::CreateConversionStmt(_)
            | NodeEnum::CreateCastStmt(_)
            | NodeEnum::CreateTransformStmt(_)
            | NodeEnum::AlterCollationStmt(_)
            | NodeEnum::AlterExtensionStmt(_)
            | NodeEnum::AlterExtensionContentsStmt(_)
            | NodeEnum::CreateFdwStmt(_)
            | NodeEnum::AlterFdwStmt(_)
            | NodeEnum::CreateForeignServerStmt(_)
            | NodeEnum::AlterForeignServerStmt(_)
            | NodeEnum::CreateForeignTableStmt(_)
            | NodeEnum::CreateUserMappingStmt(_)
            | NodeEnum::AlterUserMappingStmt(_)
            | NodeEnum::DropUserMappingStmt(_)
            | NodeEnum::ImportForeignSchemaStmt(_)
            | NodeEnum::AlterTsdictionaryStmt(_)
            | NodeEnum::AlterTsconfigurationStmt(_)
            | NodeEnum::CreatePublicationStmt(_)
            | NodeEnum::AlterPublicationStmt(_)
            | NodeEnum::CreateSubscriptionStmt(_)
            | NodeEnum::AlterSubscriptionStmt(_)
            | NodeEnum::DropSubscriptionStmt(_) => {
                self.ignore(index, src, kind_of(node_enum).as_str(), None)
            }

            // 权限/属主/安全标签：不参与结构比较（角色是集群级对象，dev/prod 不同）
            NodeEnum::AlterOwnerStmt(_)
            | NodeEnum::GrantStmt(_)
            | NodeEnum::GrantRoleStmt(_)
            | NodeEnum::AlterDefaultPrivilegesStmt(_)
            | NodeEnum::DropOwnedStmt(_)
            | NodeEnum::ReassignOwnedStmt(_)
            | NodeEnum::SecLabelStmt(_) => {
                self.ignore(index, src, kind_of(node_enum).as_str(), None)
            }

            // 会话/数据/维护语句：与结构无关，静默跳过
            NodeEnum::DoStmt(_)
            | NodeEnum::CallStmt(_)
            | NodeEnum::TransactionStmt(_)
            | NodeEnum::ConstraintsSetStmt(_)
            | NodeEnum::VariableShowStmt(_)
            | NodeEnum::InsertStmt(_)
            | NodeEnum::UpdateStmt(_)
            | NodeEnum::DeleteStmt(_)
            | NodeEnum::MergeStmt(_)
            | NodeEnum::TruncateStmt(_)
            | NodeEnum::CopyStmt(_)
            | NodeEnum::NotifyStmt(_)
            | NodeEnum::ListenStmt(_)
            | NodeEnum::UnlistenStmt(_)
            | NodeEnum::DeclareCursorStmt(_)
            | NodeEnum::ClosePortalStmt(_)
            | NodeEnum::FetchStmt(_)
            | NodeEnum::ExplainStmt(_)
            | NodeEnum::PrepareStmt(_)
            | NodeEnum::ExecuteStmt(_)
            | NodeEnum::DeallocateStmt(_)
            | NodeEnum::LoadStmt(_)
            | NodeEnum::CheckPointStmt(_)
            | NodeEnum::DiscardStmt(_)
            | NodeEnum::LockStmt(_)
            | NodeEnum::ClusterStmt(_)
            | NodeEnum::ReindexStmt(_)
            | NodeEnum::VacuumStmt(_)
            | NodeEnum::AlterDatabaseRefreshCollStmt(_)
            | NodeEnum::CreateAmStmt(_)
            | NodeEnum::CreatePlangStmt(_)
            | NodeEnum::SetOperationStmt(_) => Ok(()),

            // 集群级对象：不属于单个库的结构，记入 ignored 提醒
            NodeEnum::CreatedbStmt(_)
            | NodeEnum::DropdbStmt(_)
            | NodeEnum::AlterDatabaseStmt(_)
            | NodeEnum::AlterDatabaseSetStmt(_)
            | NodeEnum::AlterSystemStmt(_)
            | NodeEnum::CreateRoleStmt(_)
            | NodeEnum::AlterRoleStmt(_)
            | NodeEnum::AlterRoleSetStmt(_)
            | NodeEnum::DropRoleStmt(_)
            | NodeEnum::CreateTableSpaceStmt(_)
            | NodeEnum::DropTableSpaceStmt(_)
            | NodeEnum::AlterTableSpaceOptionsStmt(_)
            | NodeEnum::AlterTableMoveAllStmt(_) => {
                self.ignore(index, src, kind_of(node_enum).as_str(), None)
            }

            // 增量语义：完整快照里不允许
            NodeEnum::DropStmt(_)
            | NodeEnum::RenameStmt(_)
            | NodeEnum::AlterObjectDependsStmt(_)
            | NodeEnum::AlterObjectSchemaStmt(_)
            | NodeEnum::AlterOperatorStmt(_) => Err(SnapshotInvalid::new(format!(
                "{} is not allowed in a complete snapshot (only statements describing the end state are accepted)",
                kind_of(node_enum)
            ))),

            // 不会出现在顶层；其余未知类型显式拒绝，不静默吞
            other => Err(SnapshotInvalid::new(format!(
                "unsupported statement type {}",
                kind_of(other)
            ))),
        }
    }

    fn create_schema(
        &mut self,
        s: &pg_query::protobuf::CreateSchemaStmt,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        if !s.schema_elts.is_empty() {
            return Err(SnapshotInvalid::new(
                "CREATE SCHEMA with nested objects is not supported",
            ));
        }
        let name = names::ident_after_keyword(ctx.src, "SCHEMA", &["if", "not", "exists"])
            .unwrap_or_else(|| s.schemaname.to_lowercase());
        if name == "public" {
            return Ok(());
        }
        if self.model.schemas.contains(&name) {
            if s.if_not_exists {
                return Ok(());
            }
            return Err(SnapshotInvalid::new(format!(
                "schema {name} is declared twice"
            )));
        }
        self.model.schemas.push(name);
        Ok(())
    }

    fn sequence_qualified(
        &self,
        rv: &RangeVar,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<QualifiedName> {
        names::qualified_name(rv, ctx)
    }

    fn create_sequence(
        &mut self,
        s: &pg_query::protobuf::CreateSeqStmt,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let rv = s
            .sequence
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("sequence without name"))?;
        let qualified = self.sequence_qualified(rv, ctx)?;
        let options = objects::sequence_options(&s.options, ctx)?;
        let sequence = objects::effective_sequence(qualified.clone(), &options);
        if let Some(existing) = self.model.sequence(&qualified.schema, &qualified.name) {
            if s.if_not_exists {
                let _ = existing;
                return Ok(());
            }
            return Err(SnapshotInvalid::new(format!(
                "sequence {} is declared twice",
                qualified.display()
            )));
        }
        self.model.sequences.push(sequence);
        Ok(())
    }

    fn alter_sequence(
        &mut self,
        s: &pg_query::protobuf::AlterSeqStmt,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let rv = s
            .sequence
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("sequence without name"))?;
        let qualified = self.sequence_qualified(rv, ctx)?;
        let options = objects::sequence_options(&s.options, ctx)?;
        let Some(sequence) = self
            .model
            .sequences
            .iter_mut()
            .find(|x| x.schema == qualified.schema && x.name == qualified.name)
        else {
            if s.missing_ok {
                return Ok(());
            }
            return Err(SnapshotInvalid::new(format!(
                "ALTER SEQUENCE on unknown sequence {}",
                qualified.display()
            )));
        };
        objects::apply_sequence_options(sequence, &options);
        Ok(())
    }

    fn alter_enum(
        &mut self,
        e: &pg_query::protobuf::AlterEnumStmt,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        if !e.old_val.is_empty() {
            return Err(SnapshotInvalid::new(
                "renaming enum labels is not allowed in a complete snapshot",
            ));
        }
        let qualified = objects::qualified_from_strings(&e.type_name, ctx)?;
        let en = self
            .model
            .enums
            .iter_mut()
            .find(|x| x.schema == qualified.schema && x.name == qualified.name)
            .ok_or_else(|| {
                SnapshotInvalid::new(format!(
                    "ALTER TYPE on unknown enum {}",
                    qualified.display()
                ))
            })?;
        if en.labels.contains(&e.new_val) {
            if e.skip_if_new_val_exists {
                return Ok(());
            }
            return Err(SnapshotInvalid::new(format!(
                "enum label {} already exists",
                e.new_val
            )));
        }
        if e.new_val_neighbor.is_empty() {
            en.labels.push(e.new_val.clone());
            return Ok(());
        }
        let Some(position) = en.labels.iter().position(|l| *l == e.new_val_neighbor) else {
            return Err(SnapshotInvalid::new(format!(
                "enum label {} not found for BEFORE/AFTER",
                e.new_val_neighbor
            )));
        };
        let insert_at = if e.new_val_is_after {
            position + 1
        } else {
            position
        };
        en.labels.insert(insert_at, e.new_val.clone());
        Ok(())
    }

    fn alter_domain(
        &mut self,
        d: &pg_query::protobuf::AlterDomainStmt,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        let qualified = objects::qualified_from_strings(&d.type_name, ctx)?;
        let domain = self
            .model
            .domains
            .iter_mut()
            .find(|x| x.schema == qualified.schema && x.name == qualified.name)
            .ok_or_else(|| {
                SnapshotInvalid::new(format!(
                    "ALTER DOMAIN on unknown domain {}",
                    qualified.display()
                ))
            })?;
        let cast = objects::domain_cast_context(&domain.base_type);
        match d.subtype.as_str() {
            "T" => {
                domain.default = d.def.as_deref().map(|n| expr::expr(n, &cast)).transpose()?;
            }
            "N" => domain.not_null = d.def.is_some(),
            "C" => {
                let constraint = d
                    .def
                    .as_deref()
                    .and_then(objects::constraint_of)
                    .ok_or_else(|| SnapshotInvalid::new("unsupported domain constraint"))?;
                if constraint.contype() != pg_query::protobuf::ConstrType::ConstrCheck {
                    return Err(SnapshotInvalid::new("unsupported domain constraint type"));
                }
                domain.checks.push(PgConstraint {
                    kind: ConstraintKind::Check,
                    name: (!constraint.conname.is_empty()).then(|| constraint.conname.clone()),
                    name_is_generated: constraint.conname.is_empty(),
                    columns: vec![],
                    expression: constraint
                        .raw_expr
                        .as_deref()
                        .map(|n| expr::expr(n, &cast))
                        .transpose()?,
                    foreign_key: None,
                    deferrable: constraint.deferrable,
                    initially_deferred: constraint.initdeferred,
                    nulls_not_distinct: false,
                    no_inherit: constraint.is_no_inherit,
                    not_valid: constraint.skip_validation,
                    index: None,
                });
            }
            other => {
                return Err(SnapshotInvalid::new(format!(
                    "ALTER DOMAIN subtype {other:?} is not allowed in a complete snapshot"
                )));
            }
        }
        Ok(())
    }

    fn variable_set(
        &mut self,
        v: &pg_query::protobuf::VariableSetStmt,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        if v.name != "search_path" {
            return Ok(());
        }
        let _ = ctx;
        match v.kind() {
            VariableSetKind::VarSetValue => {
                let entries: Vec<String> = v
                    .args
                    .iter()
                    .filter_map(|n| match n.node.as_ref() {
                        Some(NodeEnum::AConst(c)) => match c.val.as_ref() {
                            Some(pg_query::protobuf::a_const::Val::Sval(s)) => Some(s.sval.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                self.default_schema = default_schema_of(&entries);
                self.search_path_seen = true;
            }
            VariableSetKind::VarSetDefault
            | VariableSetKind::VarReset
            | VariableSetKind::VarResetAll => {
                self.default_schema = String::new();
                self.search_path_seen = true;
            }
            VariableSetKind::VarSetCurrent
            | VariableSetKind::VarSetMulti
            | VariableSetKind::Undefined => {}
        }
        Ok(())
    }

    fn select_statement(
        &mut self,
        s: &pg_query::protobuf::SelectStmt,
        index: usize,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        // SELECT pg_catalog.set_config('search_path', '', false);
        if s.target_list.len() == 1
            && let Some(val) = s.target_list[0].node.as_ref()
            && let NodeEnum::ResTarget(target) = val
            && let Some(call) = target.val.as_deref().and_then(|n| n.node.as_ref())
            && let NodeEnum::FuncCall(func) = call
        {
            let function: Vec<&str> = func.funcname.iter().filter_map(names::string_of).collect();
            if function.last() == Some(&"set_config") && func.args.len() >= 2 {
                let first = match func.args[0].node.as_ref() {
                    Some(NodeEnum::AConst(c)) => match c.val.as_ref() {
                        Some(pg_query::protobuf::a_const::Val::Sval(s)) => Some(s.sval.as_str()),
                        _ => None,
                    },
                    _ => None,
                };
                if first == Some("search_path") {
                    let second = match func.args[1].node.as_ref() {
                        Some(NodeEnum::AConst(c)) => match c.val.as_ref() {
                            Some(pg_query::protobuf::a_const::Val::Sval(s)) => Some(s.sval.clone()),
                            _ => None,
                        },
                        _ => None,
                    };
                    let entries: Vec<String> = second
                        .unwrap_or_default()
                        .split(',')
                        .map(|e| e.trim().to_owned())
                        .filter(|e| !e.is_empty())
                        .collect();
                    self.default_schema = default_schema_of(&entries);
                    self.search_path_seen = true;
                    return Ok(());
                }
            }
        }
        self.ignore(index, ctx.src, "SelectStmt", None)
    }

    fn finish(mut self) -> SchemaModel {
        // serial 列与归属序列互相关联（手写 serial 与 pg_dump 展开形态在此收敛）
        let owned: Vec<(QualifiedName, String, QualifiedName)> = self
            .model
            .sequences
            .iter()
            .filter_map(|s| {
                s.owned_by.as_ref().map(|o| {
                    (
                        o.table.clone(),
                        o.column.clone(),
                        QualifiedName::new(s.schema.clone(), s.name.clone()),
                    )
                })
            })
            .collect();
        // 父表在快照里晚于子表出现时，在收尾阶段再做一次继承列合并
        let parent_columns: BTreeMap<QualifiedName, Vec<PgColumn>> = self
            .model
            .tables
            .iter()
            .map(|t| {
                (
                    QualifiedName::new(t.schema.clone(), t.name.clone()),
                    t.columns.clone(),
                )
            })
            .collect();
        for table in &mut self.model.tables {
            inherit_parent_columns(table, |name| parent_columns.get(name).cloned());
        }
        for table in &mut self.model.tables {
            for column in &mut table.columns {
                if let Some((_, _, seq)) = owned.iter().find(|(t, c, _)| {
                    *t == QualifiedName::new(&table.schema, &table.name) && c == &column.name
                }) {
                    column.serial_sequence = Some(seq.clone());
                }
            }
            table.constraints.sort();
        }
        self.model.schemas.sort();
        self.model.extensions.sort_by(|a, b| a.name.cmp(&b.name));
        self.model
            .enums
            .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        self.model
            .domains
            .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        self.model
            .sequences
            .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        self.model
            .tables
            .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        self.model
            .indexes
            .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        // 二期对象保持快照语句序（pg_dump 已按依赖排序；"早期函数"判定也依赖它）
        self.model.views.sort_by_key(|v| v.order);
        self.model.functions.sort_by_key(|f| f.order);
        self.model.triggers.sort_by_key(|t| t.order);
        self.model.policies.sort_by_key(|p| p.order);
        self.model.comments.sort_by_key(|c| c.order);
        // 排在第一条 CREATE TABLE 之前的函数：pg_dump 只把被表引用的函数放在建表前
        for function in &mut self.model.functions {
            function.before_first_table = self
                .first_table_order
                .is_some_and(|first| function.order < first);
        }
        self.model
    }

    fn create_table(&mut self, c: &CreateStmt, ctx: &NameContext<'_>) -> SnapshotResult<()> {
        let rv = c
            .relation
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("table without name"))?;
        if rv.relpersistence == "t" {
            return Err(SnapshotInvalid::new(
                "temporary tables are not supported in a snapshot",
            ));
        }
        if c.of_typename.is_some() {
            return Err(SnapshotInvalid::new(
                "CREATE TABLE OF type is not supported",
            ));
        }
        let qualified = names::qualified_name(rv, ctx)?;
        if self
            .model
            .table(&qualified.schema, &qualified.name)
            .is_some()
        {
            if c.if_not_exists {
                return Ok(());
            }
            return Err(SnapshotInvalid::new(format!(
                "table {} is declared twice in the snapshot",
                qualified.display()
            )));
        }
        let kind = if c.partbound.is_some() {
            TableKind::PartitionOf
        } else if c.partspec.is_some() {
            TableKind::Partitioned
        } else if !c.inh_relations.is_empty() {
            TableKind::Inherits
        } else if rv.relpersistence == "u" {
            TableKind::Unlogged
        } else {
            TableKind::Ordinary
        };
        let mut table = PgTable {
            schema: qualified.schema.clone(),
            name: qualified.name.clone(),
            kind,
            options: objects::options_map(&c.options),
            columns: Vec::new(),
            constraints: Vec::new(),
            ignored_attributes: Vec::new(),
            partition_key: None,
            partition_parent: None,
            partition_bound: None,
            inherits: Vec::new(),
            rls_enabled: false,
            rls_forced: false,
        };
        let mut pending_sequences = Vec::new();
        let mut pending_constraints = Vec::new();
        for node in &c.table_elts {
            match node.node.as_ref() {
                Some(NodeEnum::ColumnDef(cd)) => {
                    let (column, sequence) =
                        self.column_from_def(cd, &table, ctx, &mut pending_constraints)?;
                    if let Some(sequence) = sequence {
                        pending_sequences.push(sequence);
                    }
                    table.columns.push(column);
                }
                Some(NodeEnum::Constraint(constraint)) => {
                    let built = self.constraint_from_node(constraint, &table, None, ctx)?;
                    pending_constraints.push(built);
                }
                _ => {
                    return Err(SnapshotInvalid::new(
                        "unsupported table element (LIKE / other) in CREATE TABLE",
                    ));
                }
            }
        }
        if let Some(parts) = &c.partspec {
            table.partition_key = Some(objects::partition_spec(
                parts,
                &table.columns,
                &self.model.domains,
                ctx,
            )?);
        }
        if let Some(bound) = &c.partbound {
            table.partition_bound = Some(objects::partition_bound(bound)?);
        }
        for parent in &c.inh_relations {
            if let Some(NodeEnum::RangeVar(p)) = parent.node.as_ref() {
                table.inherits.push(names::qualified_name(p, ctx)?);
            }
        }
        if table.kind == TableKind::PartitionOf
            && let Some(parent) = table.inherits.first().cloned()
        {
            table.partition_parent = Some(parent);
            table.inherits.clear();
        }
        // PK 列隐含 NOT NULL（pg_dump 会显式写出 NOT NULL）
        let pk_columns: Vec<String> = table
            .constraints
            .iter()
            .chain(pending_constraints.iter())
            .filter(|k| k.kind == ConstraintKind::PrimaryKey)
            .flat_map(|k| {
                k.columns
                    .iter()
                    .filter_map(names::column_name)
                    .map(str::to_owned)
            })
            .collect();
        for column in &mut table.columns {
            if pk_columns.contains(&column.name) {
                column.not_null = true;
            }
        }
        table.constraints.extend(pending_constraints);
        inherit_parent_columns(&mut table, |name| {
            self.model
                .table(&name.schema, &name.name)
                .map(|t| t.columns.clone())
        });
        self.new_table(table)?;
        for sequence in pending_sequences {
            if self
                .model
                .sequence(&sequence.schema, &sequence.name)
                .is_some()
            {
                return Err(SnapshotInvalid::new(format!(
                    "sequence {} is declared twice in the snapshot",
                    QualifiedName::new(&sequence.schema, &sequence.name).display()
                )));
            }
            self.model.sequences.push(sequence);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn column_from_def(
        &self,
        cd: &pg_query::protobuf::ColumnDef,
        table: &PgTable,
        ctx: &NameContext<'_>,
        constraints: &mut Vec<PgConstraint>,
    ) -> SnapshotResult<(PgColumn, Option<PgSequence>)> {
        let name = names::ident_at(&cd.colname, cd.location, ctx.src);
        let ty = cd
            .type_name
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("column without type"))
            .and_then(names::pg_type)?;
        let (data_type, sequence) = match names::serial_base_type(&ty) {
            Some(base) => {
                let seq_name = format!("{}_{}_seq", table.name, name);
                let qualified = QualifiedName::new(table.schema.clone(), seq_name);
                let options = SequenceOptions {
                    data_type: Some(base.to_owned()),
                    ..Default::default()
                };
                let mut seq = objects::effective_sequence(qualified, &options);
                seq.owned_by = Some(ColumnRef {
                    table: QualifiedName::new(table.schema.clone(), table.name.clone()),
                    column: name.clone(),
                });
                (
                    PgType {
                        names: vec![base.to_owned()],
                        typmods: vec![],
                        array_depth: 0,
                    },
                    Some(seq),
                )
            }
            None => (ty, None),
        };
        let cast = objects::cast_context(&table.columns, &self.model.domains);
        let mut not_null = sequence.is_some();
        let mut default = None;
        let mut identity = None;
        let mut identity_sequence: Option<IdentitySequence> = None;
        let mut generated = None;
        let mut collation = None;
        for node in &cd.constraints {
            let Some(constraint) = objects::constraint_of(node) else {
                return Err(SnapshotInvalid::new("unsupported column constraint"));
            };
            match constraint.contype() {
                pg_query::protobuf::ConstrType::ConstrNotnull => not_null = true,
                pg_query::protobuf::ConstrType::ConstrDefault => {
                    default = constraint
                        .raw_expr
                        .as_deref()
                        .map(|n| expr::expr(n, &cast))
                        .transpose()?;
                }
                pg_query::protobuf::ConstrType::ConstrIdentity => {
                    // 语法：GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY [ ( sequence_options ) ]
                    let always = if constraint.generated_when.is_empty() {
                        cd.identity == "a"
                    } else {
                        constraint.generated_when == "a"
                    };
                    identity = Some(if always {
                        IdentityKind::Always
                    } else {
                        IdentityKind::ByDefault
                    });
                    let options = objects::sequence_options(&constraint.options, ctx)?;
                    identity_sequence =
                        Some(objects::effective_identity_sequence(&data_type, &options));
                }
                pg_query::protobuf::ConstrType::ConstrGenerated => {
                    generated = constraint
                        .raw_expr
                        .as_deref()
                        .map(|n| expr::expr(n, &cast))
                        .transpose()?;
                }
                pg_query::protobuf::ConstrType::ConstrPrimary
                | pg_query::protobuf::ConstrType::ConstrUnique
                | pg_query::protobuf::ConstrType::ConstrForeign
                | pg_query::protobuf::ConstrType::ConstrCheck
                | pg_query::protobuf::ConstrType::ConstrExclusion => {
                    let built = self.constraint_from_node(constraint, table, Some(&name), ctx)?;
                    constraints.push(built);
                }
                other => {
                    return Err(SnapshotInvalid::new(format!(
                        "unsupported column constraint type {other:?}"
                    )));
                }
            }
        }
        if let Some(raw) = &cd.raw_default {
            default = Some(expr::expr(raw, &cast)?);
        }
        if !cd.identity.is_empty() {
            identity = Some(if cd.identity == "a" {
                IdentityKind::Always
            } else {
                IdentityKind::ByDefault
            });
        }
        if identity.is_some() && identity_sequence.is_none() {
            identity_sequence = Some(objects::effective_identity_sequence(
                &data_type,
                &SequenceOptions::default(),
            ));
        }
        if let Some(collate) = &cd.coll_clause {
            // 排序规则名按原文引号归一：`"C"` 保留大小写（PG 的 C/POSIX 大写），未加引号折叠小写。
            // CollClause.location 指向 `COLLATE` 关键字，跳过关键字后读限定名 token。
            let parts = names::string_list(&collate.collname);
            let mut cursor = collate.location.max(0) as usize;
            if let Some(keyword) = names::read_token(ctx.src, cursor) {
                cursor = keyword.next;
            }
            let last_quoted = names::read_qualified_tokens(ctx.src, cursor)
                .last()
                .is_some_and(|t| t.quoted);
            collation = parts.last().map(|p| {
                if last_quoted {
                    p.clone()
                } else {
                    p.to_lowercase()
                }
            });
        }
        let mut serial_sequence = None;
        if let Some(seq) = &sequence {
            serial_sequence = Some(QualifiedName::new(seq.schema.clone(), seq.name.clone()));
            // serial 的默认值 nextval('<seq>'::regclass)：用与 pg_dump 相同的引号规则构造
            let literal = format!(
                "{}.{}",
                names::auto_quote_ident(&seq.schema),
                names::auto_quote_ident(&seq.name)
            );
            let parsed = pg_query::parse(&format!("SELECT nextval('{literal}'::regclass)"), 0)
                .map_err(|e| SnapshotInvalid::new(format!("cannot build serial default: {e}")))?;
            let expr_node = match parsed.protobuf.stmts[0]
                .stmt
                .as_deref()
                .and_then(|n| n.node.as_ref())
            {
                Some(NodeEnum::SelectStmt(s)) => match s.target_list[0].node.as_ref() {
                    Some(NodeEnum::ResTarget(t)) => t.val.as_deref(),
                    _ => None,
                },
                _ => None,
            }
            .ok_or_else(|| SnapshotInvalid::new("cannot build serial default"))?;
            default = Some(expr::expr(expr_node, &cast)?);
        }
        Ok((
            PgColumn {
                name,
                data_type,
                not_null,
                default,
                identity,
                identity_sequence,
                generated,
                collation,
                serial_sequence,
            },
            sequence,
        ))
    }

    fn constraint_from_node(
        &self,
        constraint: &Constraint,
        table: &PgTable,
        implied_column: Option<&str>,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<PgConstraint> {
        let kind = match constraint.contype() {
            pg_query::protobuf::ConstrType::ConstrPrimary => ConstraintKind::PrimaryKey,
            pg_query::protobuf::ConstrType::ConstrUnique => ConstraintKind::Unique,
            pg_query::protobuf::ConstrType::ConstrCheck => ConstraintKind::Check,
            pg_query::protobuf::ConstrType::ConstrForeign => ConstraintKind::ForeignKey,
            pg_query::protobuf::ConstrType::ConstrExclusion => ConstraintKind::Exclusion,
            other => {
                return Err(SnapshotInvalid::new(format!(
                    "unsupported constraint type {other:?}"
                )));
            }
        };
        // 表级 PK/UNIQUE 的列在解析树里是 String 列表；EXCLUDE 等形态才会是 IndexElem
        let mut columns = Vec::new();
        for key in &constraint.keys {
            match key.node.as_ref() {
                Some(NodeEnum::String(name)) => columns.push(IndexColumn {
                    target: IndexTarget::Column {
                        name: names::resolve_column_name(&table.columns, &name.sval),
                    },
                    opclass: None,
                    ordering: SortOrder::Default,
                    nulls: NullsOrdering::Default,
                }),
                Some(NodeEnum::IndexElem(elem)) => {
                    columns.push(objects::index_column(
                        elem,
                        &table.columns,
                        &self.model.domains,
                        ctx,
                    )?);
                }
                _ => return Err(SnapshotInvalid::new("unsupported constraint key element")),
            }
        }
        // 列级 CHECK 只借用列名生成默认名，不进入列集合（与 pg_dump 的表级形态一致）
        if let Some(column) = implied_column.filter(|_| kind != ConstraintKind::Check) {
            columns.push(IndexColumn {
                target: IndexTarget::Column {
                    name: column.to_owned(),
                },
                opclass: None,
                ordering: SortOrder::Default,
                nulls: NullsOrdering::Default,
            });
        }
        for attr in &constraint.fk_attrs {
            if let Some(name) = names::string_of(attr) {
                // fk_attrs 是 String 节点（无位置信息）：按表里已有列名（大小写不敏感）解析，
                // 保留 `"客户 ID"` 这类带大写/空格的引用列原名，未加引号的已知名会被 PG 折叠小写
                columns.push(IndexColumn {
                    target: IndexTarget::Column {
                        name: names::resolve_column_name(&table.columns, name),
                    },
                    opclass: None,
                    ordering: SortOrder::Default,
                    nulls: NullsOrdering::Default,
                });
            }
        }
        for group in &constraint.exclusions {
            let Some(NodeEnum::List(list)) = group.node.as_ref() else {
                return Err(SnapshotInvalid::new("unsupported exclusion constraint"));
            };
            let Some(elem) =
                list.items
                    .first()
                    .and_then(|n| n.node.as_ref())
                    .and_then(|n| match n {
                        NodeEnum::IndexElem(e) => Some(e),
                        _ => None,
                    })
            else {
                return Err(SnapshotInvalid::new("unsupported exclusion constraint"));
            };
            let mut column = objects::index_column(elem, &table.columns, &self.model.domains, ctx)?;
            // EXCLUDE 的操作符放在 opclass 位置以便比较（gist (a WITH &&)）
            let operator = list
                .items
                .get(1)
                .and_then(|n| n.node.as_ref())
                .and_then(|n| match n {
                    NodeEnum::List(ops) => ops.items.first().and_then(|o| names::string_of(o)),
                    _ => None,
                });
            if let Some(operator) = operator {
                column.opclass = Some(format!("with {}", operator));
            }
            columns.push(column);
        }
        let foreign_key = if kind == ConstraintKind::ForeignKey {
            let pktable = constraint
                .pktable
                .as_ref()
                .ok_or_else(|| SnapshotInvalid::new("foreign key without referenced table"))?;
            let referenced = names::qualified_name(pktable, ctx)?;
            let referenced_columns = self
                .model
                .table(&referenced.schema, &referenced.name)
                .map(|t| t.columns.clone());
            Some(ForeignKeyRef {
                columns: names::string_list(&constraint.pk_attrs)
                    .iter()
                    .map(|s| match &referenced_columns {
                        Some(cols) => names::resolve_column_name(cols, s),
                        None => s.clone(),
                    })
                    .collect(),
                table: referenced,
                on_update: fk_action(constraint.fk_upd_action.as_str()),
                on_delete: fk_action(constraint.fk_del_action.as_str()),
                match_type: match constraint.fk_matchtype.as_str() {
                    "f" => ForeignKeyMatch::Full,
                    "p" => ForeignKeyMatch::Partial,
                    _ => ForeignKeyMatch::Simple,
                },
            })
        } else {
            None
        };
        let cast = objects::cast_context(&table.columns, &self.model.domains);
        let predicate = constraint
            .where_clause
            .as_deref()
            .map(|n| expr::expr(n, &cast))
            .transpose()?;
        let index = matches!(
            kind,
            ConstraintKind::PrimaryKey | ConstraintKind::Unique | ConstraintKind::Exclusion
        )
        .then(|| IndexDef {
            method: if constraint.access_method.is_empty() {
                "btree".to_owned()
            } else {
                constraint.access_method.clone()
            },
            columns: columns.clone(),
            include: names::string_list(&constraint.including),
            predicate,
            with: objects::options_map(&constraint.options),
            unique: matches!(kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique),
            nulls_not_distinct: constraint.nulls_not_distinct,
        });
        let (name, name_is_generated) = if !constraint.conname.is_empty() {
            (
                Some(
                    names::constraint_name_at(ctx.src, constraint.location)
                        .unwrap_or_else(|| constraint.conname.to_lowercase()),
                ),
                false,
            )
        } else {
            let table_qualified = QualifiedName::new(table.schema.clone(), table.name.clone());
            let base = match (kind, implied_column) {
                (ConstraintKind::Check, Some(column)) => {
                    names::default_column_check_name(&table.name, column)
                }
                _ => names::default_constraint_name(kind, &table.name, &columns),
            };
            (Some(self.next_default_name(&table_qualified, &base)), true)
        };
        Ok(PgConstraint {
            kind,
            name,
            name_is_generated,
            columns,
            expression: constraint
                .raw_expr
                .as_deref()
                .map(|n| expr::expr(n, &cast))
                .transpose()?,
            foreign_key,
            deferrable: constraint.deferrable,
            initially_deferred: constraint.initdeferred,
            nulls_not_distinct: constraint.nulls_not_distinct,
            no_inherit: constraint.is_no_inherit,
            not_valid: constraint.skip_validation,
            index,
        })
    }

    fn alter_table(
        &mut self,
        a: &AlterTableStmt,
        index: usize,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        match a.objtype() {
            ObjectType::ObjectTable => {}
            ObjectType::ObjectIndex
            | ObjectType::ObjectSequence
            | ObjectType::ObjectView
            | ObjectType::ObjectMatview => {
                return self.ignore(index, ctx.src, "AlterTableStmt", None);
            }
            other => {
                return Err(SnapshotInvalid::new(format!(
                    "ALTER TABLE on unsupported object type {other:?}"
                )));
            }
        }
        let rv = a
            .relation
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("ALTER TABLE without target"))?;
        let qualified = names::qualified_name(rv, ctx)?;
        if self
            .model
            .table(&qualified.schema, &qualified.name)
            .is_none()
        {
            if a.missing_ok {
                return Ok(());
            }
            return Err(SnapshotInvalid::new(format!(
                "ALTER TABLE on unknown table {}",
                qualified.display()
            )));
        }
        for cmd in &a.cmds {
            let Some(NodeEnum::AlterTableCmd(cmd)) = cmd.node.as_ref() else {
                return Err(SnapshotInvalid::new("unsupported ALTER TABLE command"));
            };
            self.alter_table_cmd(&qualified, cmd, ctx)?;
        }
        Ok(())
    }

    fn alter_table_cmd(
        &mut self,
        table_qualified: &QualifiedName,
        cmd: &pg_query::protobuf::AlterTableCmd,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        use pg_query::protobuf::AlterTableType as At;
        match cmd.subtype() {
            At::AtAddColumn => {
                let def = cmd
                    .def
                    .as_deref()
                    .and_then(objects::column_def_of)
                    .ok_or_else(|| SnapshotInvalid::new("ADD COLUMN without column definition"))?;
                let (table_snapshot, mut pending_constraints) = {
                    let table = self.table_mut(table_qualified)?;
                    (table.clone(), Vec::new())
                };
                let (column, sequence) =
                    self.column_from_def(def, &table_snapshot, ctx, &mut pending_constraints)?;
                for constraint in &pending_constraints {
                    self.register_constraint_name(table_qualified, constraint)?;
                }
                let table = self.table_mut(table_qualified)?;
                if table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&column.name))
                {
                    return Err(SnapshotInvalid::new(format!(
                        "column {} is declared twice on table {}",
                        column.name,
                        table_qualified.display()
                    )));
                }
                table.columns.push(column);
                table.constraints.extend(pending_constraints);
                if let Some(sequence) = sequence {
                    self.model.sequences.push(sequence);
                }
                Ok(())
            }
            At::AtAddConstraint => {
                let constraint = cmd
                    .def
                    .as_deref()
                    .and_then(objects::constraint_of)
                    .ok_or_else(|| SnapshotInvalid::new("ADD CONSTRAINT without definition"))?;
                let table_snapshot = self.table_mut(table_qualified)?.clone();
                let mut built =
                    self.constraint_from_node(constraint, &table_snapshot, None, ctx)?;
                if built.name.is_none() {
                    let base = names::default_constraint_name(
                        built.kind,
                        &table_snapshot.name,
                        &built.columns,
                    );
                    built.name = Some(self.next_default_name(table_qualified, &base));
                    built.name_is_generated = true;
                }
                self.register_constraint_name(table_qualified, &built)?;
                self.table_mut(table_qualified)?.constraints.push(built);
                Ok(())
            }
            At::AtColumnDefault => {
                let column = cmd.name.to_lowercase();
                let columns = {
                    let table = self.table_mut(table_qualified)?;
                    table.columns.clone()
                };
                let cast = objects::cast_context(&columns, &self.model.domains);
                let value = cmd
                    .def
                    .as_deref()
                    .map(|n| expr::expr(n, &cast))
                    .transpose()?;
                let table = self.table_mut(table_qualified)?;
                let target = table
                    .columns
                    .iter_mut()
                    .find(|c| c.name == column)
                    .ok_or_else(|| SnapshotInvalid::new(format!("unknown column {column}")))?;
                target.default = value;
                Ok(())
            }
            At::AtSetNotNull | At::AtDropNotNull => {
                let column = cmd.name.to_lowercase();
                let table = self.table_mut(table_qualified)?;
                let target = table
                    .columns
                    .iter_mut()
                    .find(|c| c.name == column)
                    .ok_or_else(|| SnapshotInvalid::new(format!("unknown column {column}")))?;
                target.not_null = cmd.subtype() == At::AtSetNotNull;
                Ok(())
            }
            At::AtAlterColumnType => {
                let column = cmd.name.to_lowercase();
                // 解析树里 ALTER COLUMN TYPE 的 def 是一个无名 ColumnDef，类型在其 type_name
                let def = cmd
                    .def
                    .as_deref()
                    .ok_or_else(|| SnapshotInvalid::new("ALTER COLUMN TYPE without type"))?;
                let ty = match def.node.as_ref() {
                    Some(NodeEnum::ColumnDef(cd)) => {
                        names::pg_type(cd.type_name.as_ref().ok_or_else(|| {
                            SnapshotInvalid::new("ALTER COLUMN TYPE without type")
                        })?)?
                    }
                    Some(NodeEnum::TypeName(tn)) => names::pg_type(tn)?,
                    _ => return Err(SnapshotInvalid::new("ALTER COLUMN TYPE without type")),
                };
                let table = self.table_mut(table_qualified)?;
                let target = table
                    .columns
                    .iter_mut()
                    .find(|c| c.name == column)
                    .ok_or_else(|| SnapshotInvalid::new(format!("unknown column {column}")))?;
                target.data_type = ty;
                Ok(())
            }
            At::AtAddIndex => {
                let def = cmd
                    .def
                    .as_deref()
                    .ok_or_else(|| SnapshotInvalid::new("ADD INDEX without definition"))?;
                let Some(NodeEnum::IndexStmt(stmt)) = def.node.as_ref() else {
                    return Err(SnapshotInvalid::new("ADD INDEX without definition"));
                };
                self.add_index(stmt, ctx)
            }
            At::AtSetRelOptions | At::AtReplaceRelOptions => {
                let options = options_from_def_list(cmd.def.as_deref());
                let table = self.table_mut(table_qualified)?;
                if cmd.subtype() == At::AtSetRelOptions {
                    for (k, v) in options {
                        table.options.insert(k, v);
                    }
                } else {
                    table.options = options;
                }
                Ok(())
            }
            At::AtResetRelOptions => {
                let keys = match cmd.def.as_deref().and_then(|n| n.node.as_ref()) {
                    Some(NodeEnum::List(list)) => names::string_list(&list.items),
                    _ => vec![cmd.name.to_lowercase()],
                };
                let table = self.table_mut(table_qualified)?;
                for key in keys {
                    table.options.remove(&key.to_lowercase());
                }
                Ok(())
            }
            At::AtAttachPartition => {
                // pg_dump（16.10+）把分区子表导出为 `CREATE TABLE child (...)` +
                // `ALTER TABLE parent ATTACH PARTITION child FOR VALUES .../DEFAULT`，
                // 与 `CREATE TABLE child PARTITION OF parent ...` 是同一终态
                let Some(NodeEnum::PartitionCmd(attach)) =
                    cmd.def.as_deref().and_then(|n| n.node.as_ref())
                else {
                    return Err(SnapshotInvalid::new(
                        "ATTACH PARTITION without partition command",
                    ));
                };
                let child_rv = attach
                    .name
                    .as_ref()
                    .ok_or_else(|| SnapshotInvalid::new("ATTACH PARTITION without child table"))?;
                let child = names::qualified_name(child_rv, ctx)?;
                let bound = attach
                    .bound
                    .as_ref()
                    .map(objects::partition_bound)
                    .transpose()?
                    .unwrap_or(PartitionBound {
                        is_default: true,
                        lower: Vec::new(),
                        upper: Vec::new(),
                        lower_inclusive: false,
                        upper_inclusive: false,
                        list_values: Vec::new(),
                        modulus: None,
                        remainder: None,
                    });
                let table = self.table_mut(&child)?;
                table.partition_parent = Some(table_qualified.clone());
                table.partition_bound = Some(bound);
                table.kind = TableKind::PartitionOf;
                Ok(())
            }
            At::AtAddIdentity => {
                // pg_dump：ALTER TABLE ... ALTER COLUMN c ADD GENERATED { ALWAYS | BY DEFAULT }
                // AS IDENTITY (SEQUENCE NAME ... START WITH ... INCREMENT BY ...)
                let Some(NodeEnum::Constraint(constraint)) =
                    cmd.def.as_deref().and_then(|n| n.node.as_ref())
                else {
                    return Err(SnapshotInvalid::new(
                        "ADD GENERATED ... AS IDENTITY without constraint",
                    ));
                };
                let column_name = names::ident_at(&cmd.name, -1, "");
                let column = column_by_name(self.table_mut(table_qualified)?, &column_name)?;
                let always = if constraint.generated_when.is_empty() {
                    true
                } else {
                    constraint.generated_when == "a"
                };
                let options = objects::sequence_options(&constraint.options, ctx)?;
                column.identity = Some(if always {
                    IdentityKind::Always
                } else {
                    IdentityKind::ByDefault
                });
                column.identity_sequence = Some(objects::effective_identity_sequence(
                    &column.data_type,
                    &options,
                ));
                Ok(())
            }
            At::AtSetIdentity => {
                // ALTER COLUMN c SET GENERATED {ALWAYS|BY DEFAULT} / SET <sequence_option> / RESTART
                let Some(NodeEnum::List(list)) = cmd.def.as_deref().and_then(|n| n.node.as_ref())
                else {
                    return Err(SnapshotInvalid::new(
                        "SET GENERATED / SET sequence option without payload",
                    ));
                };
                let column_name = names::ident_at(&cmd.name, -1, "");
                let column = column_by_name(self.table_mut(table_qualified)?, &column_name)?;
                if column.identity.is_none() {
                    return Err(SnapshotInvalid::new(format!(
                        "column {column_name} is not an identity column"
                    )));
                }
                let mut kinds = Vec::new();
                let mut option_nodes = Vec::new();
                for item in &list.items {
                    if let Some((d, _)) = objects::defelem_of(item) {
                        match d.defname.as_str() {
                            "generated" => {
                                let always = match d.arg.as_deref().and_then(|n| n.node.as_ref()) {
                                    Some(NodeEnum::Integer(i)) => i.ival == i32::from(b'a'),
                                    Some(NodeEnum::String(s)) => s.sval == "a",
                                    _ => false,
                                };
                                kinds.push(if always {
                                    IdentityKind::Always
                                } else {
                                    IdentityKind::ByDefault
                                });
                            }
                            "restart" => {}
                            _ => option_nodes.push(item.clone()),
                        }
                    }
                }
                if let Some(kind) = kinds.last() {
                    column.identity = Some(*kind);
                }
                let options = objects::sequence_options(&option_nodes, ctx)?;
                let column_type = column.data_type.clone();
                let mut seq = column.identity_sequence.unwrap_or_else(|| {
                    objects::effective_identity_sequence(&column_type, &SequenceOptions::default())
                });
                objects::apply_identity_options(&mut seq, &options, &column_type);
                column.identity_sequence = Some(seq);
                Ok(())
            }
            At::AtDropIdentity => {
                let column_name = names::ident_at(&cmd.name, -1, "");
                let column = column_by_name(self.table_mut(table_qualified)?, &column_name)?;
                column.identity = None;
                column.identity_sequence = None;
                Ok(())
            }
            At::AtEnableRowSecurity | At::AtDisableRowSecurity => {
                let table = self.table_mut(table_qualified)?;
                table.rls_enabled = cmd.subtype() == At::AtEnableRowSecurity;
                Ok(())
            }
            At::AtForceRowSecurity | At::AtNoForceRowSecurity => {
                let table = self.table_mut(table_qualified)?;
                table.rls_forced = cmd.subtype() == At::AtForceRowSecurity;
                Ok(())
            }
            At::AtEnableTrig
            | At::AtEnableAlwaysTrig
            | At::AtEnableReplicaTrig
            | At::AtDisableTrig => {
                let enabled = if cmd.subtype() == At::AtEnableAlwaysTrig {
                    TriggerEnabled::Always
                } else if cmd.subtype() == At::AtEnableReplicaTrig {
                    TriggerEnabled::Replica
                } else if cmd.subtype() == At::AtDisableTrig {
                    TriggerEnabled::Disabled
                } else {
                    TriggerEnabled::Origin
                };
                let name = cmd.name.clone();
                let trigger = self
                    .model
                    .triggers
                    .iter_mut()
                    .find(|t| t.table == *table_qualified && t.name.eq_ignore_ascii_case(&name))
                    .ok_or_else(|| {
                        SnapshotInvalid::new(format!(
                            "ALTER TABLE on unknown trigger {name} on {}",
                            table_qualified.display()
                        ))
                    })?;
                trigger.enabled = enabled;
                Ok(())
            }
            At::AtEnableTrigAll
            | At::AtEnableTrigUser
            | At::AtDisableTrigAll
            | At::AtDisableTrigUser => {
                let enabled =
                    if matches!(cmd.subtype(), At::AtDisableTrigAll | At::AtDisableTrigUser) {
                        TriggerEnabled::Disabled
                    } else {
                        TriggerEnabled::Origin
                    };
                for trigger in self
                    .model
                    .triggers
                    .iter_mut()
                    .filter(|t| t.table == *table_qualified)
                {
                    trigger.enabled = enabled;
                }
                Ok(())
            }
            At::AtChangeOwner
            | At::AtEnableRule
            | At::AtEnableAlwaysRule
            | At::AtEnableReplicaRule
            | At::AtDisableRule
            | At::AtClusterOn
            | At::AtDropCluster
            | At::AtReplicaIdentity => Ok(()),
            At::AtSetStatistics
            | At::AtSetStorage
            | At::AtSetOptions
            | At::AtResetOptions
            | At::AtSetCompression
            | At::AtSetAccessMethod
            | At::AtSetTableSpace
            | At::AtSetLogged
            | At::AtSetUnLogged => {
                let table = self.table_mut(table_qualified)?;
                table
                    .ignored_attributes
                    .push(format!("{:?}", cmd.subtype()));
                Ok(())
            }
            other => Err(SnapshotInvalid::new(format!(
                "ALTER TABLE {:?} is not allowed in a complete snapshot",
                other
            ))),
        }
    }

    fn create_index(
        &mut self,
        i: &IndexStmt,
        index: usize,
        ctx: &NameContext<'_>,
    ) -> SnapshotResult<()> {
        // 物化视图上的索引（REFRESH … CONCURRENTLY 需要的唯一索引等）：关系本身不纳入 diff，
        // 索引随它忽略；记下索引名，它的注释同样忽略。
        if let Some(rv) = i.relation.as_ref() {
            let table = names::qualified_name(rv, ctx)?;
            if self.ignored_relations.contains(&table) {
                let index_name = names::ident_after_keyword(
                    ctx.src,
                    "INDEX",
                    &["concurrently", "if", "not", "exists"],
                )
                .unwrap_or_else(|| i.idxname.to_lowercase());
                let index_name = (!index_name.is_empty()).then_some(index_name);
                if let Some(name) = &index_name {
                    self.ignored_indexes
                        .insert(QualifiedName::new(table.schema.clone(), name.clone()));
                }
                return self.ignore(index, ctx.src, "IndexStmt", index_name);
            }
        }
        self.add_index(i, ctx)
    }

    fn add_index(&mut self, i: &IndexStmt, ctx: &NameContext<'_>) -> SnapshotResult<()> {
        if i.primary || i.isconstraint {
            return Err(SnapshotInvalid::new(
                "constraint-backed indexes (PRIMARY KEY USING INDEX) are not supported",
            ));
        }
        let rv = i
            .relation
            .as_ref()
            .ok_or_else(|| SnapshotInvalid::new("index without table"))?;
        let table_qualified = names::qualified_name(rv, ctx)?;
        let table = self
            .model
            .table(&table_qualified.schema, &table_qualified.name)
            .ok_or_else(|| {
                SnapshotInvalid::new(format!(
                    "index on unknown table {}",
                    table_qualified.display()
                ))
            })?
            .clone();
        let name =
            names::ident_after_keyword(ctx.src, "INDEX", &["concurrently", "if", "not", "exists"])
                .unwrap_or_else(|| i.idxname.to_lowercase());
        if name.is_empty() {
            return Err(SnapshotInvalid::new("index without name"));
        }
        if self.model.tables.iter().any(|t| {
            t.name == table_qualified.name
                && t.schema == table_qualified.schema
                && t.constraints
                    .iter()
                    .any(|c| c.name.as_deref() == Some(name.as_str()) && c.index.is_some())
        }) {
            return Err(SnapshotInvalid::new(format!(
                "index name {name} conflicts with a constraint index"
            )));
        }
        let index_cast = objects::cast_context(&table.columns, &self.model.domains);
        let mut columns = Vec::new();
        for param in &i.index_params {
            if let Some(elem) = param.node.as_ref().and_then(|n| match n {
                NodeEnum::IndexElem(e) => Some(e),
                _ => None,
            }) {
                columns.push(objects::index_column(
                    elem,
                    &table.columns,
                    &self.model.domains,
                    ctx,
                )?);
            }
        }
        let include = i
            .index_including_params
            .iter()
            .filter_map(|n| n.node.as_ref())
            .filter_map(|n| match n {
                NodeEnum::IndexElem(e) => Some(e.name.clone()),
                _ => None,
            })
            .collect();
        let def = IndexDef {
            method: if i.access_method.is_empty() {
                "btree".to_owned()
            } else {
                i.access_method.clone()
            },
            columns,
            include,
            predicate: i
                .where_clause
                .as_deref()
                .map(|n| expr::expr(n, &index_cast))
                .transpose()?,
            with: objects::options_map(&i.options),
            unique: i.unique,
            nulls_not_distinct: i.nulls_not_distinct,
        };
        let index = PgIndex {
            schema: table_qualified.schema.clone(),
            name,
            table: table_qualified,
            def,
            only: !rv.inh,
        };
        if self
            .model
            .indexes
            .iter()
            .any(|x| x.schema == index.schema && x.name.eq_ignore_ascii_case(&index.name))
        {
            return Err(SnapshotInvalid::new(format!(
                "index {} is declared twice",
                QualifiedName::new(&index.schema, &index.name).display()
            )));
        }
        self.model.indexes.push(index);
        Ok(())
    }
}

/// 继承列并入子表模型，让手写与 pg_dump 两种写法收敛到同一结构：
/// - `PARTITION OF`：列清单为空时沿用父表列（子表不能定义父表没有的列）；
/// - `INHERITS`：父表列在前，本地列按名字合并（同名覆盖本地定义）。
///
/// pg_dump 对 `INHERITS` 子表只导出本地列，再对继承列单独 `ALTER ... SET DEFAULT`；
/// 并入后 `SET DEFAULT` 落在已存在的列上。
fn inherit_parent_columns(
    table: &mut PgTable,
    parent_columns: impl Fn(&QualifiedName) -> Option<Vec<PgColumn>>,
) {
    match table.kind {
        TableKind::PartitionOf => {
            if !table.columns.is_empty() {
                return;
            }
            let Some(parent) = table.partition_parent.clone() else {
                return;
            };
            if let Some(columns) = parent_columns(&parent) {
                table.columns = columns;
            }
        }
        TableKind::Inherits => {
            let mut merged: Vec<PgColumn> = Vec::new();
            for parent in &table.inherits {
                let Some(columns) = parent_columns(parent) else {
                    continue;
                };
                for column in columns {
                    if !merged.iter().any(|c| c.name == column.name) {
                        merged.push(column);
                    }
                }
            }
            for column in std::mem::take(&mut table.columns) {
                if let Some(slot) = merged.iter_mut().find(|c| c.name == column.name) {
                    *slot = column;
                } else {
                    merged.push(column);
                }
            }
            table.columns = merged;
        }
        _ => {}
    }
}

fn column_by_name<'a>(table: &'a mut PgTable, name: &str) -> SnapshotResult<&'a mut PgColumn> {
    table
        .columns
        .iter_mut()
        .find(|c| c.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            SnapshotInvalid::new(format!(
                "column {name} does not exist on table {}",
                table.name
            ))
        })
}

fn options_from_def_list(def: Option<&pg_query::protobuf::Node>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(list) = def.and_then(|n| n.node.as_ref()) else {
        return out;
    };
    let NodeEnum::List(list) = list else {
        return out;
    };
    for node in &list.items {
        if let Some((d, _)) = objects::defelem_of(node) {
            out.insert(
                d.defname.to_lowercase(),
                d.arg
                    .as_deref()
                    .and_then(objects::defelem_value)
                    .unwrap_or_default(),
            );
        }
    }
    out
}

fn fk_action(code: &str) -> ForeignKeyAction {
    match code {
        "r" => ForeignKeyAction::Restrict,
        "c" => ForeignKeyAction::Cascade,
        "n" => ForeignKeyAction::SetNull,
        "d" => ForeignKeyAction::SetDefault,
        _ => ForeignKeyAction::NoAction,
    }
}

/// `search_path` 对未限定名生效的 schema：首个有效项（`$user` 除外）；显式置空时
/// 返回空串，让未限定名在解析时报错（与 PG "no schema has been selected" 一致）。
fn default_schema_of(entries: &[String]) -> String {
    entries
        .iter()
        .map(|e| e.trim())
        .find(|e| !e.is_empty() && *e != "$user")
        .map(|e| e.to_lowercase())
        .unwrap_or_default()
}

fn kind_of(node_enum: &NodeEnum) -> String {
    serde_json::to_value(node_enum)
        .ok()
        .and_then(|v| v.as_object().and_then(|o| o.keys().next().cloned()))
        .unwrap_or_else(|| "Unknown".to_owned())
}
