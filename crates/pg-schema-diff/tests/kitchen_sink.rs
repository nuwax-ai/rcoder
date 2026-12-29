//! PG 全家桶集成测试：一份覆盖各种 PG 对象、特殊字符标识符与特殊字符注释（括号、
//! 引号、分号、`--`、`/* */`、`$$`、反斜杠、换行、中文）的快照。
//!
//! 验证点：
//! 1. 解析完整（所有一期对象 + 注释/视图/函数/触发器等二期对象进入 ignored，不报错）；
//! 2. 自己对比自己为空计划；
//! 3. 只改注释或二期对象不产生计划变更；
//! 4. 含特殊字符的变更（新增列/索引/表、identity 选项、默认值）生成的 DDL 可以
//!    重新解析并回放到目标模型。
//!
//! 与真实 `pg_dump` 输出的等价/收敛在 `pg_roundtrip.rs`（需真实 PG）。

use pg_schema_diff::{DiffOptions, build_plan, parse_snapshot};
use shared_types::pg_schema::model::{ConstraintKind, SchemaModel, TableKind};

const KITCHEN_SINK: &str = include_str!("fixtures/kitchen_sink.sql");

/// 追加在 fixture 上的"累加型"变更（与真实 PG 回环测试共用同一份）。
const ADDITIONS: &str = include_str!("fixtures/kitchen_sink_additions.sql");

fn column<'a>(
    table: &'a shared_types::pg_schema::model::PgTable,
    name: &str,
) -> &'a shared_types::pg_schema::model::PgColumn {
    table
        .columns
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("column {name} missing in table {}", table.name))
}

fn canonical(mut model: SchemaModel) -> SchemaModel {
    for table in &mut model.tables {
        for constraint in &mut table.constraints {
            constraint.name_is_generated = false;
        }
    }
    for domain in &mut model.domains {
        for constraint in &mut domain.checks {
            constraint.name_is_generated = false;
        }
    }
    model.ignored.clear();
    model.warnings.clear();
    model.statement_count = 0;
    model
}

fn first_difference(a: &serde_json::Value, b: &serde_json::Value, path: String) -> Option<String> {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for (key, av) in x {
                if let Some(found) = first_difference(
                    av,
                    y.get(key).unwrap_or(&Value::Null),
                    format!("{path}.{key}"),
                ) {
                    return Some(found);
                }
            }
            y.keys()
                .find(|k| !x.contains_key(*k))
                .map(|k| format!("{path}.{k}: missing on left"))
        }
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Some(format!("{path}: array length {} != {}", x.len(), y.len()));
            }
            x.iter()
                .zip(y.iter())
                .enumerate()
                .find_map(|(i, (av, bv))| first_difference(av, bv, format!("{path}[{i}]")))
        }
        _ => (a != b).then(|| format!("{path}: {a} != {b}")),
    }
}

/// `PgExpr` 按 fingerprint 相等；JSON 比较前把 `{sql, fingerprint}` 折叠成 fingerprint。
fn semantic(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            if map.len() == 2 && map.contains_key("sql") && map.contains_key("fingerprint") {
                return map.get("fingerprint").cloned().unwrap_or(Value::Null);
            }
            Value::Object(map.iter().map(|(k, v)| (k.clone(), semantic(v))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(semantic).collect()),
        other => other.clone(),
    }
}

#[test]
fn kitchen_sink_snapshot_parses_every_phase1_object() {
    let model = parse_snapshot(KITCHEN_SINK).unwrap_or_else(|e| panic!("{e}"));
    assert!(model.warnings.is_empty(), "{:?}", model.warnings);
    assert_eq!(
        model.statement_count, 63,
        "语句数（含注释/二期对象；psql 元行已剔除）"
    );
    assert_eq!(model.tables.len(), 20);
    assert_eq!(model.indexes.len(), 5);
    assert_eq!(model.sequences.len(), 3);
    assert_eq!(model.enums.len(), 2);
    assert_eq!(model.domains.len(), 2);
    assert_eq!(model.schemas, vec!["报告 (v2)".to_owned()]);

    // ---- 特殊字符标识符：schema / table / column / constraint / index / enum / domain ----
    let weird = model
        .table("报告 (v2)", "表 (t)")
        .unwrap_or_else(|| panic!("特殊字符 schema 下的表没解析到"));
    assert_eq!(
        weird
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "列 (c)",
            "引号\"列",
            "semi;colon",
            "dash--col",
            "dollar$col"
        ]
    );
    assert_eq!(weird.constraints[0].name.as_deref(), Some("表 (t)_pkey"));
    // 索引名带特殊字符
    assert!(model.indexes.iter().any(|i| i.name == "订单 备注索引"));
    // 枚举标签含括号 / 引号 / 分号 / `--` / `$$` / 中文
    let status = model
        .enums
        .iter()
        .find(|e| e.name == "状态 (enum)")
        .expect("状态 (enum)");
    assert_eq!(
        status.labels,
        vec![
            "新建 (draft)",
            "补充",
            "it's paid",
            "a;b",
            "-- dash",
            "$$dollar$$",
            "中文"
        ]
    );
    // 域：带特殊字符名字、默认值、NOT NULL、命名/未命名 CHECK
    let amount_domain = model
        .domains
        .iter()
        .find(|d| d.name == "金额 (元)")
        .expect("金额 (元)");
    assert!(amount_domain.not_null);
    assert_eq!(
        amount_domain.default.as_ref().map(|e| e.sql.as_str()),
        Some("0")
    );
    assert_eq!(
        amount_domain.checks[0].name.as_deref(),
        Some("金额 (元)_check")
    );
    let email_domain = model
        .domains
        .iter()
        .find(|d| d.name == "email")
        .expect("email");
    assert_eq!(
        email_domain.checks[0].name.as_deref(),
        Some("email (check)")
    );

    // ---- 订单 (orders)：identity / 生成列 / 排序规则 / 各类约束 ----
    let orders = model.table("public", "订单 (orders)").expect("orders");
    let names: Vec<&str> = orders.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "id",
            "客户 ID",
            "状态",
            "金额",
            "备注 (note)",
            "tags",
            "payload",
            "MixedCase",
            "生成列 (lower)",
            "序列列"
        ]
    );
    let id_col = column(orders, "id");
    assert_eq!(
        id_col.identity,
        Some(shared_types::pg_schema::model::IdentityKind::ByDefault)
    );
    let seq = id_col.identity_sequence.expect("identity sequence");
    assert_eq!(
        (
            seq.start,
            seq.increment,
            seq.min_value,
            seq.max_value,
            seq.cache,
            seq.cycle
        ),
        (1, 1, 1, 9_223_372_036_854_775_807, 1, false)
    );
    // 生成列表达式（含括号/空格列名的引用）
    let generated = column(orders, "生成列 (lower)")
        .generated
        .as_ref()
        .expect("generated");
    assert_eq!(generated.sql, "lower(\"备注 (note)\")");
    // 列排序规则保留大小写
    assert_eq!(column(orders, "MixedCase").collation.as_deref(), Some("C"));
    // 外键动作 / 可延迟
    let fk = orders
        .constraints
        .iter()
        .find(|c| c.name.as_deref() == Some("订单 外键"))
        .expect("fk");
    assert_eq!(fk.kind, ConstraintKind::ForeignKey);
    let target = fk.foreign_key.as_ref().expect("fk target");
    assert_eq!(target.table.name, "客户 (customers)");
    assert_eq!(
        target.on_delete,
        shared_types::pg_schema::model::ForeignKeyAction::SetNull
    );
    assert_eq!(
        target.on_update,
        shared_types::pg_schema::model::ForeignKeyAction::Cascade
    );
    assert!(fk.deferrable && fk.initially_deferred);
    // NULLS NOT DISTINCT / NOT VALID / NO INHERIT / 延迟唯一
    let unique = orders
        .constraints
        .iter()
        .find(|c| c.name.as_deref() == Some("唯一 (客户+状态)"))
        .expect("unique");
    assert!(unique.nulls_not_distinct);
    let not_valid = orders
        .constraints
        .iter()
        .find(|c| c.name.as_deref() == Some("未校验检查 (not valid)"))
        .expect("not valid");
    assert!(not_valid.not_valid && !not_valid.no_inherit);
    let no_inherit = orders
        .constraints
        .iter()
        .find(|c| c.name.as_deref() == Some("不继承检查 (no inherit)"))
        .expect("no inherit");
    assert!(no_inherit.no_inherit && !no_inherit.not_valid);
    let deferred_unique = orders
        .constraints
        .iter()
        .find(|c| c.name.as_deref() == Some("唯一 延迟"))
        .expect("deferred unique");
    assert!(deferred_unique.deferrable && deferred_unique.initially_deferred);
    // 带特殊字符的约束名
    assert!(
        orders
            .constraints
            .iter()
            .any(|c| c.name.as_deref() == Some("金额检查 (>=0)"))
    );

    // ---- identity 列带非默认序列选项 ----
    let counter = model.table("public", "计数 (counter)").expect("counter");
    let number = column(counter, "编号");
    assert_eq!(
        number.identity,
        Some(shared_types::pg_schema::model::IdentityKind::ByDefault)
    );
    let seq = number.identity_sequence.expect("identity sequence");
    assert_eq!(
        (
            seq.start,
            seq.increment,
            seq.min_value,
            seq.max_value,
            seq.cache,
            seq.cycle
        ),
        (1000, 5, 100, 100_000, 10, true)
    );

    // ---- 类型全家桶 ----
    let types = model.table("public", "类型 (types)").expect("types");
    let display = |name: &str| column(types, name).data_type.display();
    assert_eq!(
        types.columns.len(),
        35,
        "类型表列数: {:?}",
        types
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
    );
    for (column, expected) in [
        ("列 id", "int4"),
        ("小整数", "int2"),
        ("大整数", "int8"),
        ("数值", "numeric(18, 4)"),
        ("金额", "money"),
        ("浮点", "float8"),
        ("实数", "float4"),
        ("布尔", "bool"),
        ("字符", "bpchar(5)"),
        ("变长", "varchar(64)"),
        ("文本", "text"),
        ("字节", "bytea"),
        ("日期", "date"),
        ("时间", "time"),
        ("带时区时间", "timetz"),
        ("时间戳", "timestamp"),
        ("带时区时间戳", "timestamptz"),
        ("间隔", "interval"),
        ("唯一标识", "uuid"),
        ("JSON", "json"),
        ("JSONB", "jsonb"),
        ("XML", "xml"),
        ("网络", "inet"),
        ("网段", "cidr"),
        ("MAC", "macaddr"),
        ("点", "point"),
        ("区间", "int4range"),
        ("时间区间", "tstzrange"),
        ("全文", "tsvector"),
        ("位", "bit(8)"),
        ("变位", "varbit(4)"),
        ("文本数组", "text[]"),
        ("整数数组", "int4[]"),
        ("枚举", "public.mood"),
        ("域", "public.email"),
    ] {
        assert_eq!(display(column), expected, "column {column}");
    }
    // serial 展开为归属序列 + nextval 默认值
    let serial_col = column(types, "列 id");
    assert_eq!(
        serial_col
            .serial_sequence
            .as_ref()
            .map(|s| (s.schema.as_str(), s.name.as_str())),
        Some(("public", "类型 (types)_列 id_seq"))
    );
    assert!(
        serial_col
            .default
            .as_ref()
            .is_some_and(|d| d.sql.starts_with("nextval(")),
        "{:?}",
        serial_col.default
    );

    // ---- 表形态：UNLOGGED / INHERITS / 分区（range + 子分区 / list / hash / default） ----
    assert_eq!(
        model.table("public", "cache_entries").unwrap().kind,
        TableKind::Unlogged
    );
    let child = model.table("public", "child_entity").expect("child_entity");
    assert_eq!(child.kind, TableKind::Inherits);
    assert_eq!(
        child.inherits,
        vec![shared_types::pg_schema::model::QualifiedName::new(
            "public",
            "base_entity"
        )]
    );
    // INHERITS 子表并入父表列（父表列在前，本地列在后）
    assert_eq!(
        child
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["id", "created_at", "extra"]
    );
    let events = model.table("public", "events").expect("events");
    assert_eq!(events.kind, TableKind::Partitioned);
    assert_eq!(
        events.partition_key.as_ref().map(|k| k.strategy),
        Some(shared_types::pg_schema::model::PartitionStrategy::Range)
    );
    let p2023 = model.table("public", "events_2023").expect("events_2023");
    assert_eq!(p2023.kind, TableKind::PartitionOf);
    let bound = p2023.partition_bound.as_ref().expect("bound");
    assert_eq!(bound.lower[0].sql, "minvalue");
    assert_eq!(bound.upper[0].sql, "'2024-01-01'");
    assert!(bound.lower_inclusive && !bound.upper_inclusive);
    let nested = model.table("public", "events_2024_h1").expect("nested");
    assert_eq!(
        nested.partition_parent.as_ref().map(|p| p.name.as_str()),
        Some("events_2024")
    );
    let default_part = model.table("public", "events_def").expect("default part");
    assert!(default_part.partition_bound.as_ref().unwrap().is_default);
    let hash0 = model.table("public", "hash_part_0").expect("hash_part_0");
    let hash_bound = hash0.partition_bound.as_ref().unwrap();
    assert_eq!(
        (hash_bound.modulus, hash_bound.remainder),
        (Some(2), Some(0))
    );
    let eu = model.table("public", "regions_eu").expect("regions_eu");
    assert_eq!(
        eu.partition_bound
            .as_ref()
            .unwrap()
            .list_values
            .iter()
            .map(|v| v.sql.as_str())
            .collect::<Vec<_>>(),
        vec!["'de'", "'fr'"]
    );

    // ---- EXCLUDE 约束（gist 区间 + btree 等值） ----
    let booking = model.table("public", "booking").expect("booking");
    let exclusions: Vec<_> = booking
        .constraints
        .iter()
        .filter(|c| c.kind == ConstraintKind::Exclusion)
        .collect();
    assert_eq!(exclusions.len(), 2, "{:#?}", booking.constraints);
    let overlap = exclusions
        .iter()
        .find(|c| c.name.as_deref() == Some("booking_no_overlap"))
        .expect("booking_no_overlap");
    assert_eq!(
        overlap.index.as_ref().map(|i| i.method.as_str()),
        Some("gist")
    );
    assert_eq!(
        overlap.columns[0].opclass.as_deref(),
        Some("with &&"),
        "{:?}",
        overlap.columns
    );

    // ---- 索引：唯一+INCLUDE+谓词 / 表达式+DESC NULLS LAST / opclass / gin / 特殊字符名 ----
    let find_index = |name: &str| {
        model
            .indexes
            .iter()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("index {name}"))
    };
    let active = find_index("orders_active_idx");
    assert!(active.def.unique);
    assert_eq!(active.def.include, vec!["状态".to_owned()]);
    assert!(active.def.predicate.is_some());
    let expr_index = find_index("orders_expr_idx");
    assert_eq!(
        expr_index.def.columns[0].ordering,
        shared_types::pg_schema::model::SortOrder::Desc
    );
    assert_eq!(
        expr_index.def.columns[0].nulls,
        shared_types::pg_schema::model::NullsOrdering::Last
    );
    assert!(matches!(
        &expr_index.def.columns[0].target,
        shared_types::pg_schema::model::IndexTarget::Expression { expr } if expr.sql == "lower(\"备注 (note)\")"
    ));
    let mixed = find_index("orders_mixed_idx");
    assert_eq!(
        mixed.def.columns[0].opclass.as_deref(),
        Some("varchar_pattern_ops")
    );
    let tags = find_index("orders_tags_idx");
    assert_eq!(tags.def.method, "gin");
    let note_index = find_index("订单 备注索引");
    assert!(matches!(
        &note_index.def.columns[0].target,
        shared_types::pg_schema::model::IndexTarget::Column { name } if name == "备注 (note)"
    ));

    // ---- 序列：选项与归属 ----
    let custom = model
        .sequences
        .iter()
        .find(|s| s.name == "custom_seq")
        .expect("custom_seq");
    assert_eq!(
        (
            custom.data_type.as_str(),
            custom.increment,
            custom.min_value,
            custom.max_value,
            custom.start,
            custom.cache,
            custom.cycle
        ),
        ("int8", 5, 10, 999_999, 100, 3, true)
    );
    let owned = custom.owned_by.as_ref().expect("owned_by");
    assert_eq!(owned.table.name, "订单 (orders)");
    assert_eq!(owned.column, "序列列");
    let weird_seq = model
        .sequences
        .iter()
        .find(|s| s.name == "序号 (seq)")
        .expect("序号 (seq)");
    assert_eq!(
        (
            weird_seq.data_type.as_str(),
            weird_seq.increment,
            weird_seq.min_value,
            weird_seq.max_value,
            weird_seq.start,
            weird_seq.cache,
            weird_seq.cycle
        ),
        ("int4", 1, 1, 2_147_483_647, 1, 1, false)
    );
    assert!(weird_seq.owned_by.is_none());

    // ---- 二期对象（已纳入 diff）：注释 / 视图 / 函数 / 触发器 / RLS / 策略 ----
    assert_eq!(model.comments.len(), 9, "{:#?}", model.comments);
    let comment_texts: Vec<&str> = model.comments.iter().map(|c| c.text.as_str()).collect();
    for needle in [
        "(with parens)",
        // 解析树里的注释文本已按 SQL 字面量规则反转义（'' → '）
        "'quoted'",
        "(with parens) 'quoted' ; -- not a comment /* block */ $$dollar$$",
        "订单表 (orders)",
        "备注：可空 (nullable) — 'quoted' ; -- dash",
        "金额 >= 0 (元)",
        "partial (active) index",
        "自定义序列 (seq)",
        "状态枚举 (status enum)",
        "邮箱域 (email)",
    ] {
        assert!(
            comment_texts.iter().any(|t| t.contains(needle)),
            "missing comment containing {needle:?}: {comment_texts:#?}"
        );
    }
    // 多行注释里以 \ 开头的行不能被当成 psql 元命令删掉
    let multi = model
        .comments
        .iter()
        .find(|c| c.target.contains("public.cache_entries"))
        .expect("multi-line table comment");
    assert!(
        multi.text.contains("line one (1)")
            && multi.text.contains("\\restrict not-a-meta-command")
            && multi.text.contains("line three;"),
        "{multi:#?}"
    );
    // 注释身份 = 对象关键字 + 规范化对象路径（特殊字符名原样保留）
    assert_eq!(model.comments[0].object_type, "SCHEMA");
    let constraint_comment = model
        .comments
        .iter()
        .find(|c| c.object_type == "CONSTRAINT")
        .expect("constraint comment");
    assert_eq!(
        constraint_comment.target,
        "CONSTRAINT \"金额检查 (>=0)\" ON public.\"订单 (orders)\""
    );
    assert!(
        constraint_comment
            .prefix
            .ends_with("ON public.\"订单 (orders)\"")
    );
    assert!(constraint_comment.prefix.starts_with("COMMENT ON"));

    // 视图：语句原文保留，比较用解析树指纹
    assert_eq!(model.views.len(), 1);
    assert_eq!(model.views[0].name, "v_orders");
    assert!(
        model.views[0]
            .ddl
            .starts_with("CREATE VIEW public.v_orders AS SELECT id")
    );
    assert_eq!(model.views[0].query_fingerprint.len(), 64);

    // 函数：字符串体原样、返回类型 trigger；排在建表之后
    assert_eq!(model.functions.len(), 1);
    let function = &model.functions[0];
    assert_eq!(
        (function.schema.as_str(), function.name.as_str()),
        ("public", "fn_touch")
    );
    assert!(function.args.is_empty());
    assert_eq!(function.language.as_deref(), Some("plpgsql"));
    assert_eq!(function.body.trim(), "BEGIN RETURN NEW; END;");
    assert!(function.sql_body_fingerprint.is_none() && !function.is_procedure);
    assert_eq!(function.volatility, "volatile");
    assert_eq!(
        function.return_type.as_ref().map(|t| t.display()),
        Some("trigger".to_owned())
    );
    assert!(!function.before_first_table);

    // 触发器：所属表、函数引用、位标志（BEFORE INSERT FOR EACH ROW）
    assert_eq!(model.triggers.len(), 1);
    let trigger = &model.triggers[0];
    assert_eq!(trigger.name, "t_orders");
    assert_eq!(trigger.table.display(), "\"public\".\"订单 (orders)\"");
    assert_eq!(trigger.function.display(), "\"public\".\"fn_touch\"");
    assert_eq!(
        trigger.kind_bits,
        pg_query::TriggerType::Before as i32
            | pg_query::TriggerType::Insert as i32
            | pg_query::TriggerType::Row as i32
    );
    assert!(trigger.when_clause.is_none());
    assert_eq!(
        trigger.enabled,
        shared_types::pg_schema::model::TriggerEnabled::Origin
    );

    // 行级安全：表开关 + 策略
    let orders = model.table("public", "订单 (orders)").expect("orders");
    assert!(orders.rls_enabled && !orders.rls_forced);
    assert_eq!(model.policies.len(), 1);
    assert_eq!(model.policies[0].name, "p_orders");
    assert_eq!(model.policies[0].command, "all");
    assert!(model.policies[0].permissive);
    // 省略 TO 时 PG 的解析树带 PUBLIC
    assert_eq!(model.policies[0].roles, vec!["public"]);
    assert!(model.policies[0].using.is_some() && model.policies[0].check.is_none());

    // 仍未纳入 diff 的对象：物化视图（重建会清空数据）、权限（角色是集群级）
    let kinds: Vec<&str> = model.ignored.iter().map(|i| i.kind.as_str()).collect();
    assert_eq!(kinds, vec!["CreateTableAsStmt", "GrantStmt"]);
}

#[test]
fn kitchen_sink_self_diff_is_empty() {
    let model = parse_snapshot(KITCHEN_SINK).unwrap();
    let plan = build_plan(&model, &model, DiffOptions::default());
    assert!(
        plan.is_empty(),
        "self diff must be empty: {:#?}\n{}",
        plan.changes,
        plan.transactional_sql
    );
    assert_eq!(plan.plan_hash.len(), 64);
}

#[test]
fn phase2_edits_produce_matching_plan_changes() {
    use shared_types::pg_schema::plan::{ChangeKind, ObjectKind, Risk};
    let current = parse_snapshot(KITCHEN_SINK).unwrap();
    // 只改：注释文本（含特殊字符）、视图定义、函数体、权限（权限仍不纳入 diff）
    let edited = KITCHEN_SINK
        .replace(
            "订单表 (orders)",
            "改过的表注释 (new) ; -- x /* y */ $$z$$",
        )
        .replace(
            "'schema comment (with parens) ''quoted'' ; -- not a comment /* block */ $$dollar$$ 100% \\ backslash 中文'",
            "'short'",
        )
        .replace(
            "CREATE VIEW public.v_orders AS SELECT id, \"状态\" FROM public.\"订单 (orders)\";",
            "CREATE VIEW public.v_orders AS SELECT id FROM public.\"订单 (orders)\";",
        )
        .replace("BEGIN RETURN NEW; END;", "BEGIN RETURN NULL; END;")
        .replace(
            "GRANT SELECT ON public.\"订单 (orders)\" TO PUBLIC;",
            "GRANT ALL ON public.\"订单 (orders)\" TO PUBLIC;",
        );
    assert_ne!(edited, KITCHEN_SINK, "edits must apply");
    let target = parse_snapshot(&edited).unwrap();
    let plan = build_plan(&current, &target, DiffOptions::default());
    assert!(
        plan.changes.iter().all(|c| c.sql.is_some()),
        "unexpected manual items: {:#?}",
        plan.changes
    );
    assert!(
        !plan.changes.iter().any(|c| c.destructive),
        "definition-only edits must not be destructive: {:#?}",
        plan.changes
    );
    let find = |kind: ObjectKind, needle: &str| -> Option<String> {
        plan.changes
            .iter()
            .find(|c| {
                c.object_kind == kind && c.sql.as_deref().is_some_and(|sql| sql.contains(needle))
            })
            .and_then(|c| c.sql.clone())
    };
    // 注释：改文本 = `COMMENT ON … IS '新文本'`（特殊字符按字面量转义）
    let comment = find(ObjectKind::Comment, "改过的表注释").expect("comment change");
    assert!(
        comment.starts_with(
            "COMMENT ON TABLE public.\"订单 (orders)\" IS '改过的表注释 (new) ; -- x /* y */ $$z$$'"
        ),
        "{comment}"
    );
    let comment = find(ObjectKind::Comment, "IS 'short'").expect("schema comment change");
    assert!(
        comment.starts_with("COMMENT ON SCHEMA \"报告 (v2)\" IS 'short'"),
        "{comment}"
    );
    // 视图：`CREATE OR REPLACE VIEW`（risky，非破坏性）
    let view = find(ObjectKind::View, "CREATE OR REPLACE VIEW").expect("view change");
    assert_eq!(
        view,
        "CREATE OR REPLACE VIEW public.v_orders AS SELECT id FROM public.\"订单 (orders)\""
    );
    assert_eq!(
        plan.changes
            .iter()
            .find(|c| c.object_kind == ObjectKind::View)
            .map(|c| (c.change, c.risk)),
        Some((ChangeKind::Alter, Risk::Risky))
    );
    // 函数：`CREATE OR REPLACE FUNCTION`，函数体是改后的原文
    let function =
        find(ObjectKind::Function, "CREATE OR REPLACE FUNCTION").expect("function change");
    assert!(function.contains("BEGIN RETURN NULL; END;"), "{function}");
    assert!(!function.contains("RETURN NEW;"), "{function}");
    // 权限不在 diff 范围；触发器/策略/RLS 未改
    for kind in [
        ObjectKind::Trigger,
        ObjectKind::Policy,
        ObjectKind::RowSecurity,
    ] {
        assert!(
            !plan.changes.iter().any(|c| c.object_kind == kind),
            "unexpected {kind:?} change: {:#?}",
            plan.changes
        );
    }
    assert_eq!(plan.changes.len(), 4, "{:#?}", plan.changes);
}

#[test]
fn special_character_additive_plan_replays_to_target() {
    let current_sql = KITCHEN_SINK.to_owned();
    let target_sql = format!("{KITCHEN_SINK}\n{ADDITIONS}");
    let current = parse_snapshot(&current_sql).unwrap();
    let target = parse_snapshot(&target_sql).unwrap();
    let plan = build_plan(&current, &target, DiffOptions::default());
    assert!(
        plan.changes.iter().all(|c| c.sql.is_some()),
        "unexpected manual items: {:#?}",
        plan.changes
    );
    assert!(
        !plan.changes.iter().any(|c| c.destructive),
        "additive plan must not be destructive: {:#?}",
        plan.changes
    );
    // 变更覆盖：列、索引、表、约束
    let kinds: Vec<_> = plan.changes.iter().map(|c| c.object_kind).collect();
    for expected in [
        shared_types::pg_schema::plan::ObjectKind::Column,
        shared_types::pg_schema::plan::ObjectKind::Index,
        shared_types::pg_schema::plan::ObjectKind::Table,
        shared_types::pg_schema::plan::ObjectKind::Constraint,
    ] {
        assert!(kinds.contains(&expected), "missing {expected:?}: {kinds:?}");
    }
    // 特殊字符名字在 DDL 里正确加引号
    let sql = &plan.transactional_sql;
    for needle in [
        "ADD COLUMN \"新列 (new)\" numeric(10, 2) DEFAULT 1.5",
        "CREATE INDEX \"索引 (idx)\" ON \"报告 (v2)\".\"表 (t)\"",
        "CREATE TABLE \"报告 (v2)\".\"新表 (new)\"",
        "CHECK ((\"外键 (fk)\" > 0))",
        "FOREIGN KEY (\"外键 (fk)\") REFERENCES \"报告 (v2)\".\"表 (t)\"(\"列 (c)\") ON DELETE CASCADE",
        "ALTER COLUMN \"客户 ID\" SET START WITH 100",
        "ALTER COLUMN \"编号\" SET MAXVALUE 200000",
        "ALTER COLUMN \"编号\" SET INCREMENT BY 2",
        "SET DEFAULT 'new (default); -- x'",
    ] {
        assert!(sql.contains(needle), "missing {needle:?} in:\n{sql}");
    }

    // 回放计划 SQL 后必须等于目标模型（同一份解析器重新解析）
    let replayed_sql = format!(
        "{current_sql}\n{}\n{}",
        plan.transactional_sql, plan.concurrent_sql
    );
    let replayed_model =
        parse_snapshot(&replayed_sql).unwrap_or_else(|e| panic!("{e}\n{replayed_sql}"));
    if canonical(replayed_model.clone()) != canonical(target.clone()) {
        let a = semantic(&serde_json::to_value(canonical(replayed_model.clone())).unwrap());
        let b = semantic(&serde_json::to_value(canonical(target.clone())).unwrap());
        panic!(
            "replayed plan differs: {}",
            first_difference(&a, &b, String::new()).unwrap_or_default()
        );
    }
    // 收敛后再 diff 必须为空
    let again = build_plan(&replayed_model, &target, DiffOptions::default());
    assert!(again.is_empty(), "{:#?}", again.changes);
}

/// 特殊字符标识符与其它关键字挤在同一行时，名字查找不能被 `--`/引号带偏。
#[test]
fn special_characters_in_names_do_not_confuse_name_lookup() {
    // 列名含 `--`，同行还有命名约束
    let model = parse_snapshot(
        "CREATE TABLE public.t (\"a--b\" int, CONSTRAINT \"my check\" CHECK (\"a--b\" > 0));",
    )
    .unwrap();
    assert_eq!(
        model.tables[0].constraints[0].name.as_deref(),
        Some("my check")
    );
    assert!(!model.tables[0].constraints[0].name_is_generated);
    // 表名/列名/约束名含单引号，同行
    let model = parse_snapshot(
        "CREATE TABLE public.\"it's\" (\"x'y\" int, CONSTRAINT \"c'1\" CHECK (\"x'y\" > 0));",
    )
    .unwrap();
    assert_eq!(model.tables[0].name, "it's");
    assert_eq!(model.tables[0].constraints[0].name.as_deref(), Some("c'1"));
    // 索引名含 `--` / 单引号+括号 / 表名含 `--`
    let model = parse_snapshot(
        "CREATE TABLE public.\"t--x\" (a int);\nCREATE INDEX \"i--x\" ON public.\"t--x\" (a);\nCREATE INDEX \"i' (x)\" ON public.\"t--x\" (a);",
    )
    .unwrap();
    let mut names: Vec<&str> = model.indexes.iter().map(|i| i.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["i' (x)", "i--x"]);
    // 谓词/检查里的字符串 `'--x'` 不被当成注释
    let model = parse_snapshot(
        "CREATE TABLE public.t (a text, CONSTRAINT c1 CHECK (a <> '--x'));\nCREATE INDEX idx ON public.t (a) WHERE (a <> '--x');",
    )
    .unwrap();
    assert!(model.tables[0].constraints[0].expression.is_some());
    assert_eq!(
        model.indexes[0]
            .def
            .predicate
            .as_ref()
            .map(|p| p.sql.as_str()),
        Some("a <> '--x'")
    );
}
