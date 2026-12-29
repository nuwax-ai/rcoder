//! 真实 PostgreSQL 回环：fixture A 建到临时 schema → 计算 A→B 计划 → 用 psql 执行 →
//! `pg_dump -n <schema>` 导出 → 与 B 的模型比对必须零差异（覆盖含 DROP 的计划）。
//!
//! 门控：`#[ignore]`，需要 `RCODER_PG_TEST_DSN`（隔离的测试库，会在其中创建并删除一个
//! 随机 schema）以及 `psql`/`pg_dump` 客户端（版本不低于服务端）。没有客户端二进制时可用
//! `RCODER_PG_TEST_PSQL` / `RCODER_PG_TEST_PGDUMP` 指向包装脚本。
//!
//! ```bash
//! cargo nextest run -p pg-schema-diff --run-ignored ignored-only -E 'test(pg_roundtrip)'
//! ```

use std::io::Write;
use std::process::{Command, Stdio};

use pg_schema_diff::{DiffOptions, build_plan, parse_snapshot};
use shared_types::pg_schema::model::SchemaModel;

struct Clients {
    psql: String,
    pg_dump: String,
    dsn: String,
}

impl Clients {
    fn from_env() -> Option<Self> {
        let dsn = std::env::var("RCODER_PG_TEST_DSN").ok()?;
        Some(Self {
            psql: std::env::var("RCODER_PG_TEST_PSQL").unwrap_or_else(|_| "psql".to_owned()),
            pg_dump: std::env::var("RCODER_PG_TEST_PGDUMP")
                .unwrap_or_else(|_| "pg_dump".to_owned()),
            dsn,
        })
    }

    fn psql(&self, args: &[&str], stdin: &str) -> Result<String, String> {
        let mut child = Command::new(&self.psql)
            .arg(&self.dsn)
            .arg("-X")
            .arg("-q")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", self.psql))?;
        child
            .stdin
            .take()
            .unwrap_or_else(|| unreachable!("stdin is piped"))
            .write_all(stdin.as_bytes())
            .map_err(|e| format!("write stdin: {e}"))?;
        let output = child.wait_with_output().map_err(|e| format!("wait: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            return Err(format!(
                "psql {} exited with {}: {stderr}",
                args.join(" "),
                output.status.code().unwrap_or(-1)
            ));
        }
        Ok(stdout)
    }

    fn pg_dump_schema(&self, schema: &str) -> Result<String, String> {
        let output = Command::new(&self.pg_dump)
            .arg(&self.dsn)
            .args(shared_types::pg_utils::PG_SCHEMA_DUMP_FLAGS.split(' '))
            .arg("-n")
            .arg(schema)
            .output()
            .map_err(|e| format!("spawn {}: {e}", self.pg_dump))?;
        if !output.status.success() {
            return Err(format!(
                "pg_dump exited with {}: {}",
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

impl Clients {
    /// 一次导出多个 schema（`-n` 可重复）；用于含特殊字符 schema 名的全家桶场景。
    fn pg_dump_schemas(&self, schemas: &[&str]) -> Result<String, String> {
        let mut command = Command::new(&self.pg_dump);
        command
            .arg(&self.dsn)
            .args(shared_types::pg_utils::PG_SCHEMA_DUMP_FLAGS.split(' '));
        for schema in schemas {
            // pg_dump 的 -n 是 psql 风格模式：括号等正则元字符需要把 schema 名用双引号包起来
            // 才按字面匹配（`-n '"报告 (v2)"'`）。
            let pattern = format!("\"{}\"", schema.replace('"', "\"\""));
            command.arg("-n").arg(pattern);
        }
        let output = command
            .output()
            .map_err(|e| format!("spawn {}: {e}", self.pg_dump))?;
        if !output.status.success() {
            return Err(format!(
                "pg_dump exited with {}: {}",
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

/// 多个 schema 的守卫：按加引号的 schema 名逐个 `DROP SCHEMA IF EXISTS ... CASCADE`。
struct SchemasGuard<'a> {
    clients: &'a Clients,
    schemas: Vec<String>,
}

impl Drop for SchemasGuard<'_> {
    fn drop(&mut self) {
        for schema in &self.schemas {
            let quoted = format!("\"{}\"", schema.replace('"', "\"\""));
            let _unused = self.clients.psql(
                &[
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    &format!("DROP SCHEMA IF EXISTS {quoted} CASCADE"),
                ],
                "",
            );
        }
    }
}

/// 临时 schema 守卫：测试失败也删除。
struct SchemaGuard<'a> {
    clients: &'a Clients,
    schema: String,
}

impl Drop for SchemaGuard<'_> {
    fn drop(&mut self) {
        let _unused = self.clients.psql(
            &[
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                &format!("DROP SCHEMA {} CASCADE", self.schema),
            ],
            "",
        );
    }
}

const CURRENT: &str = r#"
CREATE TABLE public.customers (
    id serial PRIMARY KEY,
    email text NOT NULL,
    created_at timestamptz DEFAULT now()
);
CREATE TABLE public.orders (
    id bigserial PRIMARY KEY,
    customer_id int REFERENCES public.customers (id) ON DELETE CASCADE,
    status text NOT NULL DEFAULT 'new',
    total numeric(12,2),
    note text,
    CONSTRAINT total_check CHECK (total >= 0)
);
CREATE INDEX orders_status_idx ON public.orders (status);
CREATE INDEX orders_old_idx ON public.orders (note);
CREATE TABLE public.audit_old (id int);
CREATE TYPE public.kind AS ENUM ('a', 'b');
CREATE SEQUENCE public.seq_a;
CREATE TABLE public.fk_parent (a int, b int, PRIMARY KEY (a, b));
CREATE TABLE public.fk_child (
    id int PRIMARY KEY,
    a int,
    b int,
    FOREIGN KEY (a, b) REFERENCES public.fk_parent (a, b)
);
CREATE TABLE public.varch (
    id int PRIMARY KEY,
    vc varchar(20),
    CONSTRAINT varch_vc_check CHECK (vc = 'hello'),
    CONSTRAINT varch_vc_in_check CHECK (vc IN ('x', 'y')),
    CONSTRAINT varch_vc_not_in_check CHECK (vc NOT IN ('p', 'q'))
);
CREATE UNIQUE INDEX varch_vc_idx ON public.varch (vc) WHERE (vc <> 'z');
CREATE TABLE public.prt (id int, created_at date) PARTITION BY RANGE (created_at);
CREATE TABLE public.a_prt PARTITION OF public.prt FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
CREATE TABLE public.b_prt PARTITION OF public.prt DEFAULT;
"#;

const TARGET: &str = r#"
CREATE TABLE public.customers (
    id serial PRIMARY KEY,
    email text NOT NULL,
    created_at timestamptz DEFAULT now(),
    name text
);
CREATE TABLE public.orders (
    id bigserial PRIMARY KEY,
    customer_id int NOT NULL REFERENCES public.customers (id) ON DELETE CASCADE,
    status text NOT NULL DEFAULT 'new',
    total numeric(12,2) NOT NULL DEFAULT 0,
    kind public.kind,
    CONSTRAINT total_check CHECK (total >= 0),
    CONSTRAINT status_check CHECK (status IN ('new', 'paid'))
);
CREATE UNIQUE INDEX orders_customer_status_idx ON public.orders (customer_id, status) WHERE (status <> 'cancelled');
CREATE TYPE public.kind AS ENUM ('a', 'b', 'c');
CREATE SEQUENCE public.seq_a START WITH 100;
CREATE TABLE public.notes (id int PRIMARY KEY, order_id int REFERENCES public.orders (id));
CREATE TABLE public.fk_parent (a int, b int, PRIMARY KEY (a, b));
CREATE TABLE public.fk_child (id int PRIMARY KEY, a int, b int);
CREATE TABLE public.varch (
    id int PRIMARY KEY,
    vc varchar(20),
    CONSTRAINT varch_vc_check CHECK (vc = 'hello'),
    CONSTRAINT varch_vc_in_check CHECK (vc IN ('x', 'y')),
    CONSTRAINT varch_vc_not_in_check CHECK (vc NOT IN ('p', 'q'))
);
CREATE UNIQUE INDEX varch_vc_idx ON public.varch (vc) WHERE (vc <> 'z');
CREATE DOMAIN public.zip AS text CHECK (VALUE ~ '^\d{6}$');
CREATE TABLE public.excl (
    id int PRIMARY KEY,
    z public.zip,
    r int4range,
    CONSTRAINT excl_no_overlap EXCLUDE USING gist (r WITH &&)
);
CREATE TABLE public.prt (id int, created_at date) PARTITION BY RANGE (created_at);
CREATE TABLE public.a_prt PARTITION OF public.prt FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
CREATE TABLE public.b_prt PARTITION OF public.prt DEFAULT;
CREATE TABLE public.events (id int, created_at date) PARTITION BY RANGE (created_at);
CREATE TABLE public.a_events PARTITION OF public.events FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
CREATE TABLE public.b_events PARTITION OF public.events DEFAULT;
"#;

fn random_schema() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    // nextest 每个用例独立进程：macOS 的系统时钟只有微秒精度，并行用例可能拿到同一纳秒值，
    // 带上进程号与用例内序号保证唯一
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("schema_diff_{nanos:x}_{}_{}", std::process::id(), sequence)
}

#[test]
#[ignore = "requires isolated RCODER_PG_TEST_DSN plus psql/pg_dump clients"]
fn plan_applied_to_real_postgres_converges_to_target_including_drops() {
    let Some(clients) = Clients::from_env() else {
        eprintln!("RCODER_PG_TEST_DSN not set; skipping");
        return;
    };
    let schema = random_schema();
    let guard = SchemaGuard {
        clients: &clients,
        schema: schema.clone(),
    };
    // 快照本身带 CREATE SCHEMA（pg_dump -n 也会导出它），不再单独建 schema
    let rewrite = |sql: &str| {
        format!(
            "CREATE SCHEMA {schema};\n{}",
            sql.replace("public.", &format!("{schema}."))
        )
    };
    let current_sql = rewrite(CURRENT);
    let target_sql = rewrite(TARGET);

    clients
        .psql(&["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"], &current_sql)
        .unwrap();

    let target_model: SchemaModel = parse_snapshot(&target_sql).unwrap();
    let current_model = parse_snapshot(&current_sql).unwrap();
    let plan = build_plan(&current_model, &target_model, DiffOptions::default());
    assert!(
        plan.changes.iter().all(|c| c.manual_reason.is_none()),
        "unexpected manual items: {:#?}",
        plan.changes
    );
    assert!(plan.summary.destructive >= 4, "{:#?}", plan.summary);
    // 未命名多列外键：按 PG 默认名规则 fk_child_a_b_fkey 删除
    assert!(
        plan.transactional_sql
            .contains("DROP CONSTRAINT \"fk_child_a_b_fkey\""),
        "{}",
        plan.transactional_sql
    );
    // varchar 列上的 CHECK / 部分索引谓词必须被识别为"相同"，不能产生 drop/add
    assert!(
        !plan.transactional_sql.contains("\"varch\""),
        "varchar table must not be touched: {}",
        plan.transactional_sql
    );
    eprintln!("plan:\n{}", plan.transactional_sql);

    clients
        .psql(
            &["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"],
            &plan.transactional_sql,
        )
        .unwrap();
    for statement in plan.changes.iter().filter(|c| !c.transactional) {
        clients
            .psql(
                &[
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    statement.sql.as_deref().unwrap_or(""),
                ],
                "",
            )
            .unwrap();
    }

    let dumped = clients.pg_dump_schema(&schema).unwrap();
    eprintln!("dumped:\n{dumped}");
    let dumped_model = parse_snapshot(&dumped).unwrap();
    let remaining = build_plan(&dumped_model, &target_model, DiffOptions::default());
    assert!(
        remaining.is_empty(),
        "database did not converge to target: {:#?}\n--- remaining sql ---\n{}",
        remaining.changes,
        remaining.transactional_sql
    );
    drop(guard);
}

const KITCHEN_SINK: &str = include_str!("fixtures/kitchen_sink.sql");
const KITCHEN_SINK_ADDITIONS: &str = include_str!("fixtures/kitchen_sink_additions.sql");

/// 把 fixture 的 `public.` 换成随机 schema，`"报告 (v2)"` 换成带随机后缀的特殊字符 schema，
/// 并把 `OWNER TO postgres` 改成 `OWNER TO CURRENT_USER`（任意测试账号均可执行）。
fn rewrite_kitchen_sink(schema: &str, weird_schema: &str, extra: &str) -> String {
    let all = format!("{KITCHEN_SINK}\n{extra}");
    let body = all
        .replace("public.", &format!("{schema}."))
        .replace("\"报告 (v2)\"", &format!("\"{weird_schema}\""))
        .replace("OWNER TO postgres", "OWNER TO CURRENT_USER");
    format!("CREATE SCHEMA {schema};\n{body}")
}

#[test]
#[ignore = "requires isolated RCODER_PG_TEST_DSN plus psql/pg_dump clients"]
fn kitchen_sink_pg_dump_parses_and_converges_to_target() {
    let Some(clients) = Clients::from_env() else {
        eprintln!("RCODER_PG_TEST_DSN not set; skipping");
        return;
    };
    let base = random_schema();
    let suffix = base.rsplit('_').next().unwrap_or("x").to_owned();
    let schema_a = format!("{base}_a");
    let weird_a = format!("报告 (v2) a{suffix}");
    let schema_b = format!("{base}_b");
    let weird_b = format!("报告 (v2) b{suffix}");
    let guard = SchemasGuard {
        clients: &clients,
        schemas: vec![
            schema_a.clone(),
            weird_a.clone(),
            schema_b.clone(),
            weird_b.clone(),
        ],
    };

    // 1) 手写 fixture 建到真实 PG；pg_dump 导出必须能被解析，且与手写快照语义一致
    let sql_a = rewrite_kitchen_sink(&schema_a, &weird_a, "");
    clients
        .psql(&["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"], &sql_a)
        .unwrap();
    let dump_a = clients.pg_dump_schemas(&[&schema_a, &weird_a]).unwrap();
    let dump_model = parse_snapshot(&dump_a)
        .unwrap_or_else(|e| panic!("real pg_dump output cannot be parsed: {e}\n{dump_a}"));
    let target_a = parse_snapshot(&sql_a).unwrap();
    let remaining = build_plan(&dump_model, &target_a, DiffOptions::default());
    assert!(
        remaining.is_empty(),
        "real pg_dump differs from hand-written fixture: {:#?}\n--- remaining sql ---\n{}",
        remaining.changes,
        remaining.transactional_sql
    );

    // 2) 含特殊字符的累加变更：对真实 PG 执行计划，再导出核对收敛
    let sql_a2 = rewrite_kitchen_sink(&schema_a, &weird_a, KITCHEN_SINK_ADDITIONS);
    let target_a2 = parse_snapshot(&sql_a2).unwrap();
    let plan = build_plan(&dump_model, &target_a2, DiffOptions::default());
    assert!(
        plan.changes.iter().all(|c| c.manual_reason.is_none()),
        "unexpected manual items: {:#?}",
        plan.changes
    );
    eprintln!("differential plan:\n{}", plan.transactional_sql);
    clients
        .psql(
            &["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"],
            &plan.transactional_sql,
        )
        .unwrap();
    for statement in plan.changes.iter().filter(|c| !c.transactional) {
        clients
            .psql(
                &[
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    statement.sql.as_deref().unwrap_or(""),
                ],
                "",
            )
            .unwrap();
    }
    let dump_a2 = clients.pg_dump_schemas(&[&schema_a, &weird_a]).unwrap();
    let dump_model2 = parse_snapshot(&dump_a2)
        .unwrap_or_else(|e| panic!("dump after differential apply cannot be parsed: {e}"));
    let remaining2 = build_plan(&dump_model2, &target_a2, DiffOptions::default());
    assert!(
        remaining2.is_empty(),
        "differential apply did not converge: {:#?}\n--- remaining sql ---\n{}",
        remaining2.changes,
        remaining2.transactional_sql
    );

    // 3) 从空 schema 全量新建（CREATE 路径：域/枚举/序列/表/分区/EXCLUDE/identity/索引）
    let sql_b = rewrite_kitchen_sink(&schema_b, &weird_b, "");
    let target_b = parse_snapshot(&sql_b).unwrap();
    // 完全空的当前库：计划包含两个 CREATE SCHEMA 以及全部对象
    let current_b = parse_snapshot("").unwrap();
    let plan_b = build_plan(&current_b, &target_b, DiffOptions::default());
    assert!(
        plan_b.changes.iter().all(|c| c.manual_reason.is_none()),
        "unexpected manual items: {:#?}",
        plan_b.changes
    );
    eprintln!("create plan:\n{}", plan_b.transactional_sql);
    clients
        .psql(
            &["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"],
            &plan_b.transactional_sql,
        )
        .unwrap();
    for statement in plan_b.changes.iter().filter(|c| !c.transactional) {
        clients
            .psql(
                &[
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    statement.sql.as_deref().unwrap_or(""),
                ],
                "",
            )
            .unwrap();
    }
    let dump_b = clients.pg_dump_schemas(&[&schema_b, &weird_b]).unwrap();
    let dump_model_b = parse_snapshot(&dump_b)
        .unwrap_or_else(|e| panic!("dump after full create cannot be parsed: {e}"));
    let remaining_b = build_plan(&dump_model_b, &target_b, DiffOptions::default());
    assert!(
        remaining_b.is_empty(),
        "full create did not converge: {:#?}\n--- remaining sql ---\n{}",
        remaining_b.changes,
        remaining_b.transactional_sql
    );
    drop(guard);
}

/// 二期对象的 current：只有表（函数/视图/触发器/RLS/策略/注释都还没有）。
const PHASE2_CURRENT: &str = r#"
CREATE FUNCTION public.default_price() RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT 100 $$;
CREATE TABLE public.orders (
    id integer PRIMARY KEY,
    price integer DEFAULT public.default_price(),
    note text,
    user_id integer
);
CREATE FUNCTION public.fn_touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
"#;

/// 二期对象的 target：在 current 之上增加函数重载、视图链、触发器（含禁用）、RLS、策略、注释。
const PHASE2_TARGET: &str = r#"
CREATE FUNCTION public.default_price() RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT 100 $$;
CREATE TABLE public.orders (
    id integer PRIMARY KEY,
    price integer DEFAULT public.default_price(),
    note text,
    user_id integer
);
CREATE FUNCTION public.fn_touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE FUNCTION public.total(order_id integer) RETURNS integer LANGUAGE plpgsql STABLE AS $$ BEGIN RETURN 0; END $$;
CREATE FUNCTION public.total(order_id integer, tax numeric) RETURNS numeric LANGUAGE sql AS $$ SELECT 0::numeric $$;
CREATE VIEW public.v_prices AS SELECT id, price FROM public.orders;
CREATE VIEW public.v_summary AS SELECT count(*) AS n FROM public.v_prices;
CREATE TRIGGER tr_orders_audit AFTER INSERT ON public.orders FOR EACH ROW WHEN (NEW.price > 0) EXECUTE FUNCTION public.fn_touch();
CREATE TRIGGER tr_orders_disabled BEFORE UPDATE ON public.orders FOR EACH ROW EXECUTE FUNCTION public.fn_touch();
ALTER TABLE public.orders DISABLE TRIGGER tr_orders_disabled;
ALTER TABLE public.orders ENABLE ROW LEVEL SECURITY;
CREATE POLICY p_orders_select ON public.orders FOR SELECT USING (user_id > 0);
COMMENT ON TABLE public.orders IS '订单 (orders) -- note';
COMMENT ON COLUMN public.orders.price IS 'price ''quoted''';
COMMENT ON VIEW public.v_prices IS 'prices';
COMMENT ON FUNCTION public.total(integer) IS 'total';
COMMENT ON INDEX public.orders_pkey IS 'pk (index)';
"#;

/// 二期对象在真实 PG 上收敛：target 取"按 target 真实建出来的另一个 schema 的 pg_dump"
/// （两侧都是 pg_dump 形态，与线上 dev/prod 快照一致），应用计划后重新导出必须零差异；
/// 再反向对齐回初始结构（含 DROP），同样收敛。
#[test]
#[ignore = "requires isolated RCODER_PG_TEST_DSN plus psql/pg_dump clients"]
fn phase2_objects_converge_against_pg_dumped_target_and_reverse() {
    use shared_types::pg_schema::plan::ObjectKind;
    let Some(clients) = Clients::from_env() else {
        eprintln!("RCODER_PG_TEST_DSN not set; skipping");
        return;
    };
    let schema_a = random_schema();
    let schema_b = random_schema();
    let guard = SchemasGuard {
        clients: &clients,
        schemas: vec![schema_a.clone(), schema_b.clone()],
    };
    let rewrite = |sql: &str, schema: &str| {
        format!(
            "CREATE SCHEMA {schema};\n{}",
            sql.replace("public.", &format!("{schema}."))
        )
    };
    clients
        .psql(
            &["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"],
            &rewrite(PHASE2_CURRENT, &schema_a),
        )
        .unwrap();
    clients
        .psql(
            &["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"],
            &rewrite(PHASE2_TARGET, &schema_b),
        )
        .unwrap();
    // 把 schema B 的导出改写到 schema A 的名字空间：计划的 DDL 文本要落在 A 上
    let dump_a = clients.pg_dump_schema(&schema_a).unwrap();
    let dump_b = clients
        .pg_dump_schema(&schema_b)
        .unwrap()
        .replace(
            &format!("CREATE SCHEMA {schema_b};"),
            &format!("CREATE SCHEMA {schema_a};"),
        )
        .replace(&format!("{schema_b}."), &format!("{schema_a}."));
    let current_model = parse_snapshot(&dump_a).unwrap();
    let target_model = parse_snapshot(&dump_b).unwrap();
    let plan = build_plan(&current_model, &target_model, DiffOptions::default());
    assert!(
        plan.changes.iter().all(|c| c.manual_reason.is_none()),
        "unexpected manual items: {:#?}",
        plan.changes
    );
    for kind in [
        ObjectKind::View,
        ObjectKind::Function,
        ObjectKind::Trigger,
        ObjectKind::Policy,
        ObjectKind::RowSecurity,
        ObjectKind::Comment,
    ] {
        assert!(
            plan.changes.iter().any(|c| c.object_kind == kind),
            "missing {kind:?}: {:#?}",
            plan.changes
        );
    }
    assert!(
        !plan.changes.iter().any(|c| c.destructive),
        "additive plan must not be destructive: {:#?}",
        plan.changes
    );
    eprintln!("forward plan:\n{}", plan.transactional_sql);
    apply_plan(&clients, &plan);

    let after_sql = clients.pg_dump_schema(&schema_a).unwrap();
    eprintln!("after:\n{after_sql}");
    let after_model = parse_snapshot(&after_sql).unwrap();
    let remaining = build_plan(&after_model, &target_model, DiffOptions::default());
    assert!(
        remaining.is_empty(),
        "database did not converge to target: {:#?}\n--- remaining sql ---\n{}",
        remaining.changes,
        remaining.transactional_sql
    );

    // 反向：回到初始结构（删视图链/函数/触发器/策略/RLS/注释）
    let reverse = build_plan(&after_model, &current_model, DiffOptions::default());
    assert!(
        reverse.changes.iter().all(|c| c.manual_reason.is_none()),
        "unexpected manual items: {:#?}",
        reverse.changes
    );
    // 两条视图链 + 两个 total 函数是破坏性删除；触发器/策略重建为 risky，注释删除为 safe
    assert_eq!(
        (
            reverse.summary.destructive,
            reverse.summary.drop.get("View"),
            reverse.summary.drop.get("Function"),
            reverse.summary.drop.get("Trigger"),
            reverse.summary.drop.get("Policy"),
            reverse.summary.drop.get("Comment"),
        ),
        (4, Some(&2), Some(&2), Some(&2), Some(&1), Some(&5)),
        "{:#?}",
        reverse.summary
    );
    eprintln!("reverse plan:\n{}", reverse.transactional_sql);
    apply_plan(&clients, &reverse);
    let restored_sql = clients.pg_dump_schema(&schema_a).unwrap();
    let restored = parse_snapshot(&restored_sql).unwrap();
    let remaining = build_plan(&restored, &current_model, DiffOptions::default());
    assert!(
        remaining.is_empty(),
        "database did not converge back: {:#?}\n--- remaining sql ---\n{}",
        remaining.changes,
        remaining.transactional_sql
    );
    drop(guard);
}

fn apply_plan(clients: &Clients, plan: &shared_types::pg_schema::plan::SchemaPlan) {
    clients
        .psql(
            &["-v", "ON_ERROR_STOP=1", "-1", "-f", "-"],
            &plan.transactional_sql,
        )
        .unwrap();
    for statement in plan.changes.iter().filter(|c| !c.transactional) {
        clients
            .psql(
                &[
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    statement.sql.as_deref().unwrap_or(""),
                ],
                "",
            )
            .unwrap();
    }
}
