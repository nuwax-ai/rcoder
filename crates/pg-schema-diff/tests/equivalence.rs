//! 归一化等价语料：同一结构的两种写法（手写快照 vs pg_dump 导出）必须解析成同一模型。
//!
//! 每一对断言 `parse_snapshot(a) == canonical(parse_snapshot(b))`。`canonical` 只抹掉
//! 与结构无关的字段（约束名是否由 PG 默认规则生成、被忽略的语句清单、语句计数）。

use pg_schema_diff::parse_snapshot;
use shared_types::pg_schema::model::SchemaModel;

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
    // 二期对象的语句序号随 pg_dump 的噪声语句（SET/SELECT）漂移，不参与等价比较；
    // 排序键改为身份，避免数组顺序差异。
    for view in &mut model.views {
        view.order = 0;
    }
    for function in &mut model.functions {
        function.order = 0;
    }
    for trigger in &mut model.triggers {
        trigger.order = 0;
    }
    for policy in &mut model.policies {
        policy.order = 0;
    }
    for comment in &mut model.comments {
        comment.order = 0;
    }
    model
        .views
        .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    model
        .functions
        .sort_by(|a, b| (&a.schema, &a.name, &a.args).cmp(&(&b.schema, &b.name, &b.args)));
    model
        .triggers
        .sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
    model
        .policies
        .sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
    model
        .comments
        .sort_by(|a, b| (&a.object_type, &a.target).cmp(&(&b.object_type, &b.target)));
    model
}

/// 打印模型 JSON 里第一个不同的路径，避免整模型 dump 淹没关键信息。
fn first_difference(a: &serde_json::Value, b: &serde_json::Value, path: String) -> Option<String> {
    match (a, b) {
        (serde_json::Value::Object(x), serde_json::Value::Object(y)) => {
            for (key, av) in x {
                let bv = y.get(key).unwrap_or(&serde_json::Value::Null);
                if let Some(found) = first_difference(av, bv, format!("{path}.{key}")) {
                    return Some(found);
                }
            }
            None
        }
        (serde_json::Value::Array(x), serde_json::Value::Array(y)) => {
            if x.len() != y.len() {
                return Some(format!("{path}: array length {} != {}", x.len(), y.len()));
            }
            for (i, (av, bv)) in x.iter().zip(y.iter()).enumerate() {
                if let Some(found) = first_difference(av, bv, format!("{path}[{i}]")) {
                    return Some(found);
                }
            }
            None
        }
        _ => (a != b).then(|| format!("{path}: {a} != {b}")),
    }
}

fn assert_equivalent(name: &str, hand_written: &str, pg_dump: &str) {
    let a = canonical(
        parse_snapshot(hand_written).unwrap_or_else(|e| panic!("{name}: hand-written: {e}")),
    );
    let b = canonical(parse_snapshot(pg_dump).unwrap_or_else(|e| panic!("{name}: pg_dump: {e}")));
    if a != b {
        let av = serde_json::to_value(&a).unwrap();
        let bv = serde_json::to_value(&b).unwrap();
        let difference = first_difference(&av, &bv, String::new())
            .unwrap_or_else(|| "(same JSON) name_is_generated / ignored cleared only".to_owned());
        panic!("{name}: models differ: {difference}");
    }
}

#[test]
fn serial_expands_to_sequence_default_and_not_null() {
    assert_equivalent(
        "serial",
        "CREATE TABLE public.orders (id serial PRIMARY KEY, note text);\n",
        r#"
CREATE SEQUENCE public.orders_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    MINVALUE 1
    MAXVALUE 2147483647
    CACHE 1;
CREATE TABLE public.orders (
    id integer NOT NULL DEFAULT nextval('public.orders_id_seq'::regclass),
    note text
);
ALTER SEQUENCE public.orders_id_seq OWNED BY public.orders.id;
ALTER TABLE ONLY public.orders ADD CONSTRAINT orders_pkey PRIMARY KEY (id);
"#,
    );
}

#[test]
fn inline_primary_and_foreign_key_equal_alter_add_constraint() {
    assert_equivalent(
        "inline constraints",
        r#"
CREATE TABLE public.customers (id integer PRIMARY KEY);
CREATE TABLE public.orders (
    id integer PRIMARY KEY,
    customer_id integer REFERENCES public.customers (id) ON DELETE CASCADE
);
"#,
        r#"
CREATE TABLE public.customers (id integer NOT NULL);
ALTER TABLE ONLY public.customers ADD CONSTRAINT customers_pkey PRIMARY KEY (id);
CREATE TABLE public.orders (id integer NOT NULL, customer_id integer);
ALTER TABLE ONLY public.orders ADD CONSTRAINT orders_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.orders ADD CONSTRAINT orders_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id) ON DELETE CASCADE;
"#,
    );
}

#[test]
fn type_aliases_typmods_and_default_casts_normalize() {
    assert_equivalent(
        "types & defaults",
        r#"
CREATE TABLE public.t (
    a int,
    b timestamp with time zone DEFAULT CURRENT_TIMESTAMP,
    c varchar(255),
    d numeric(12,2) DEFAULT 0,
    e text DEFAULT 'x',
    f boolean DEFAULT false,
    g text[] DEFAULT '{}'::text[],
    h timestamp without time zone DEFAULT now()
);
"#,
        r#"
CREATE TABLE public.t (
    a integer,
    b timestamptz DEFAULT now(),
    c character varying(255),
    d numeric(12, 2) DEFAULT 0::numeric,
    e text DEFAULT 'x'::text,
    f bool DEFAULT false,
    g text[] DEFAULT '{}'::text[],
    h timestamp DEFAULT now()
);
"#,
    );
}

#[test]
fn check_constraints_in_ilike_and_between_match_pg_dump_rewrites() {
    assert_equivalent(
        "check rewrites",
        r#"
CREATE TABLE public.t (
    status text NOT NULL CHECK (status IN ('new', 'paid')),
    name text CHECK (name ILIKE 'x%'),
    qty int CHECK (qty BETWEEN 1 AND 5),
    other int CHECK (other NOT BETWEEN 2 AND 3),
    total numeric,
    CONSTRAINT total_nonneg CHECK (total >= 0)
);
"#,
        r#"
CREATE TABLE public.t (
    status text NOT NULL,
    name text,
    qty int,
    other int,
    total numeric
);
ALTER TABLE ONLY public.t ADD CONSTRAINT t_status_check CHECK ((status = ANY (ARRAY['new'::text, 'paid'::text])));
ALTER TABLE ONLY public.t ADD CONSTRAINT t_name_check CHECK ((name ~~* 'x%'::text));
ALTER TABLE ONLY public.t ADD CONSTRAINT t_qty_check CHECK (((qty >= 1) AND (qty <= 5)));
ALTER TABLE ONLY public.t ADD CONSTRAINT t_other_check CHECK (NOT (((other >= 2) AND (other <= 3))));
ALTER TABLE ONLY public.t ADD CONSTRAINT total_nonneg CHECK ((total >= (0)::numeric));
"#,
    );
}

#[test]
fn identifier_case_follows_quoting() {
    assert_equivalent(
        "identifiers",
        r#"
CREATE TABLE Users ("Name" text, id int);
CREATE INDEX users_name_idx ON users ("Name");
CREATE UNIQUE INDEX "UsersIdIdx" ON users (id);
"#,
        r#"
CREATE TABLE public.users ("Name" text, id integer);
CREATE INDEX users_name_idx ON public.users USING btree ("Name");
CREATE UNIQUE INDEX "UsersIdIdx" ON public.users USING btree (id);
"#,
    );
}

#[test]
fn index_defaults_include_with_and_predicate() {
    assert_equivalent(
        "indexes",
        r#"
CREATE TABLE public.t (a int, b text, status text, extra jsonb);
CREATE INDEX t_a_b_idx ON t (a, b DESC);
CREATE UNIQUE INDEX t_a_uniq ON t (a) INCLUDE (b) WITH (fillfactor = 70) WHERE (status <> 'cancelled');
CREATE INDEX t_extra_gin ON t USING gin (extra jsonb_path_ops);
CREATE INDEX t_lower ON t (lower(b));
"#,
        r#"
CREATE TABLE public.t (a integer, b text, status text, extra jsonb);
CREATE INDEX t_a_b_idx ON public.t USING btree (a ASC NULLS LAST, b DESC NULLS FIRST);
CREATE UNIQUE INDEX t_a_uniq ON public.t USING btree (a) INCLUDE (b) WITH (fillfactor = '70') WHERE (status <> 'cancelled'::text);
CREATE INDEX t_extra_gin ON public.t USING gin (extra jsonb_path_ops);
CREATE INDEX t_lower ON public.t USING btree (lower(b));
"#,
    );
}

#[test]
fn pg_dump_noise_is_ignored() {
    let plain = r#"
CREATE TABLE public.t (a int PRIMARY KEY);
CREATE INDEX t_a_idx ON t (a);
CREATE TYPE public.kind AS ENUM ('a', 'b');
CREATE SEQUENCE public.s;
COMMENT ON TABLE public.t IS 'demo';
"#;
    let noisy = r#"
--
-- PostgreSQL database dump
--
\restrict XyZ123
SET statement_timeout = 0;
SET lock_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET default_table_access_method = heap;
CREATE TYPE public.kind AS ENUM (
    'a',
    'b'
);
CREATE SEQUENCE public.s
    START WITH 1
    INCREMENT BY 1
    MINVALUE 1
    MAXVALUE 9223372036854775807
    CACHE 1;
CREATE TABLE public.t (
    a integer NOT NULL
);
ALTER TABLE public.t OWNER TO dev;
ALTER TABLE ONLY public.t ADD CONSTRAINT t_pkey PRIMARY KEY (a);
CREATE INDEX t_a_idx ON public.t USING btree (a);
COMMENT ON TABLE public.t IS 'demo';
ALTER TABLE public.t DISABLE TRIGGER ALL;
ALTER TABLE public.t ENABLE TRIGGER ALL;
GRANT SELECT ON public.t TO dev;
\unrestrict XyZ123
"#;
    assert_equivalent("pg_dump noise", plain, noisy);
}

#[test]
fn enum_add_value_matches_full_list() {
    assert_equivalent(
        "enum add value",
        r#"
CREATE TYPE public.kind AS ENUM ('a', 'b', 'c');
CREATE TYPE public.other AS ENUM ('x', 'y');
"#,
        r#"
CREATE TYPE public.kind AS ENUM ('a', 'b');
ALTER TYPE public.kind ADD VALUE IF NOT EXISTS 'c' AFTER 'b';
CREATE TYPE public.other AS ENUM ('x', 'y');
ALTER TYPE public.other ADD VALUE IF NOT EXISTS 'y';
"#,
    );
}

#[test]
fn sequence_effective_values_match_explicit_form() {
    assert_equivalent(
        "sequence",
        "CREATE SEQUENCE public.s;\nCREATE SEQUENCE public.small AS smallint;\n",
        r#"
CREATE SEQUENCE public.s
    AS bigint
    START WITH 1
    INCREMENT BY 1
    MINVALUE 1
    MAXVALUE 9223372036854775807
    CACHE 1
    NO CYCLE;
CREATE SEQUENCE public.small
    AS smallint
    START WITH 1
    INCREMENT BY 1
    MINVALUE 1
    MAXVALUE 32767
    CACHE 1
    NO CYCLE;
"#,
    );
}

#[test]
fn partitioned_tables_and_bounds() {
    assert_equivalent(
        "partitions",
        r#"
CREATE TABLE public.m (id int, created_at date) PARTITION BY RANGE (created_at);
CREATE TABLE public.m2024 PARTITION OF public.m FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
CREATE TABLE public.mdefault PARTITION OF public.m DEFAULT;
CREATE TABLE public.l (id int) PARTITION BY LIST (id);
CREATE TABLE public.l1 PARTITION OF public.l FOR VALUES IN (1, 2);
"#,
        r#"
CREATE TABLE public.m (id integer, created_at date) PARTITION BY RANGE (created_at);
CREATE TABLE public.m2024 PARTITION OF public.m FOR VALUES FROM ('2024-01-01'::date) TO ('2025-01-01'::date);
CREATE TABLE public.mdefault PARTITION OF public.m DEFAULT;
CREATE TABLE public.l (id integer) PARTITION BY LIST (id);
CREATE TABLE public.l1 PARTITION OF public.l FOR VALUES IN (1, 2);
"#,
    );
}

#[test]
fn unlogged_identity_generated_and_table_options() {
    assert_equivalent(
        "table options",
        r#"
CREATE UNLOGGED TABLE public.ul (
    a int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    b int GENERATED ALWAYS AS (a * 2) STORED,
    c text COLLATE "C"
) WITH (fillfactor = 70);
"#,
        r#"
CREATE UNLOGGED TABLE public.ul (
    a integer GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME public.ul_a_seq START WITH 1 INCREMENT BY 1 MINVALUE 1 MAXVALUE 2147483647 CACHE 1),
    b integer GENERATED ALWAYS AS ((a * 2)) STORED,
    c text COLLATE "C",
    PRIMARY KEY (a)
) WITH (fillfactor = '70');
"#,
    );
}

#[test]
fn add_column_and_alter_column_statements_replay_like_pg_dump() {
    assert_equivalent(
        "alter column",
        r#"
CREATE TABLE public.t (a int NOT NULL, b text DEFAULT 'x', c numeric(10,2));
"#,
        r#"
CREATE TABLE public.t (a integer, b text, c numeric(10,2));
ALTER TABLE ONLY public.t ALTER COLUMN a SET NOT NULL;
ALTER TABLE ONLY public.t ALTER COLUMN b SET DEFAULT 'x'::text;
ALTER TABLE ONLY public.t ALTER COLUMN c TYPE numeric(10,2);
"#,
    );
}

#[test]
fn schema_extension_domain_and_case_sensitive_names() {
    assert_equivalent(
        "misc objects",
        r#"
CREATE SCHEMA IF NOT EXISTS auth;
CREATE SCHEMA IF NOT EXISTS public;
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
CREATE EXTENSION IF NOT EXISTS "uuid-ossp";
CREATE DOMAIN public.zip AS text NOT NULL DEFAULT '000000' CHECK (VALUE ~ '^\d{6}$');
"#,
        r#"
CREATE SCHEMA auth;
CREATE SCHEMA public;
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
CREATE EXTENSION IF NOT EXISTS "uuid-ossp";
CREATE DOMAIN public.zip AS text NOT NULL DEFAULT '000000'::text CONSTRAINT zip_check CHECK ((VALUE ~ '^\d{6}$'::text));
"#,
    );
}

#[test]
fn pg_dump_attach_partition_form_equals_inline_partition_of() {
    assert_equivalent(
        "attach partition",
        r#"
CREATE TABLE public.prt (id int, created_at date) PARTITION BY RANGE (created_at);
CREATE TABLE public.a_prt PARTITION OF public.prt FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
CREATE TABLE public.b_prt PARTITION OF public.prt DEFAULT;
"#,
        r#"
CREATE TABLE public.prt (
    id integer,
    created_at date
) PARTITION BY range (created_at);
CREATE TABLE public.a_prt (
    id integer,
    created_at date
);
CREATE TABLE public.b_prt (
    id integer,
    created_at date
);
ALTER TABLE ONLY public.prt ATTACH PARTITION public.a_prt FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
ALTER TABLE ONLY public.prt ATTACH PARTITION public.b_prt DEFAULT;
"#,
    );
}

#[test]
fn varchar_column_checks_match_pg_dump_text_cast_forms() {
    assert_equivalent(
        "varchar text casts",
        r#"
CREATE TABLE public.v (id int PRIMARY KEY, vc varchar(20), CONSTRAINT vc_check CHECK (vc = 'hello'), CONSTRAINT vc_in CHECK (vc IN ('x', 'y')), CONSTRAINT vc_not_in CHECK (vc NOT IN ('p', 'q')));
CREATE UNIQUE INDEX v_vc_idx ON public.v (vc) WHERE (vc <> 'z');
"#,
        r#"
CREATE TABLE public.v (
    id integer NOT NULL,
    vc character varying(20),
    CONSTRAINT vc_check CHECK (((vc)::text = 'hello'::text)),
    CONSTRAINT vc_in CHECK (((vc)::text = ANY ((ARRAY['x'::character varying, 'y'::character varying])::text[]))),
    CONSTRAINT vc_not_in CHECK (((vc)::text <> ALL ((ARRAY['p'::character varying, 'q'::character varying])::text[])))
);
ALTER TABLE ONLY public.v ADD CONSTRAINT v_pkey PRIMARY KEY (id);
CREATE UNIQUE INDEX v_vc_idx ON public.v USING btree (vc) WHERE ((vc)::text <> 'z'::text);
"#,
    );
}

#[test]
fn multi_column_foreign_key_default_name_and_pg_dump_forms_match() {
    assert_equivalent(
        "multi-column fk",
        "CREATE TABLE public.p (a int, b int, PRIMARY KEY (a, b));\nCREATE TABLE public.c (id int PRIMARY KEY, a int, b int, FOREIGN KEY (a, b) REFERENCES public.p (a, b));\n",
        "CREATE TABLE public.p (a integer NOT NULL, b integer NOT NULL);\nALTER TABLE ONLY public.p ADD CONSTRAINT p_pkey PRIMARY KEY (a, b);\nCREATE TABLE public.c (id integer NOT NULL, a integer, b integer);\nALTER TABLE ONLY public.c ADD CONSTRAINT c_a_b_fkey FOREIGN KEY (a, b) REFERENCES public.p(a, b);\nALTER TABLE ONLY public.c ADD CONSTRAINT c_pkey PRIMARY KEY (id);\n",
    );
}
