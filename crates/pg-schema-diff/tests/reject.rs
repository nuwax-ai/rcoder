//! 拒绝路径：完整快照里不允许的语句、语法错误、无法解析的名字，都要明确报错并定位到语句。

use pg_schema_diff::parse_snapshot;

#[test]
fn drop_statements_are_rejected_with_statement_position() {
    let error =
        parse_snapshot("CREATE TABLE public.t (a int);\nDROP TABLE public.t;\n").unwrap_err();
    let text = error.to_string();
    assert!(text.contains("statement #2"), "{text}");
    assert!(text.contains("DROP TABLE public.t"), "{text}");
    assert!(
        text.contains("not allowed in a complete snapshot"),
        "{text}"
    );
}

#[test]
fn rename_and_drop_column_in_alter_are_rejected() {
    let error = parse_snapshot(
        "CREATE TABLE public.t (a int, b int);\nALTER TABLE public.t RENAME TO u;\n",
    )
    .unwrap_err();
    assert!(error.to_string().contains("RenameStmt"), "{}", error);
    let error = parse_snapshot(
        "CREATE TABLE public.t (a int, b int);\nALTER TABLE public.t DROP COLUMN b;\n",
    )
    .unwrap_err();
    assert!(error.to_string().contains("AtDropColumn"), "{}", error);
}

#[test]
fn syntax_error_points_to_the_statement() {
    let error = parse_snapshot("CREATE TABLE public.t (a int);\nCREATE TABLE public.u (a int,);\n")
        .unwrap_err();
    let text = error.to_string();
    assert!(text.contains("statement #2"), "{text}");
    assert!(text.contains("syntax error"), "{text}");
}

#[test]
fn unqualified_names_with_empty_search_path_fail() {
    let sql = "SELECT pg_catalog.set_config('search_path', '', false);\nCREATE TABLE t (a int);\n";
    let error = parse_snapshot(sql).unwrap_err();
    assert!(
        error.to_string().contains("search_path is empty"),
        "{error}"
    );
    // 全部限定名时，pg_dump 的空 search_path 不影响解析
    let ok =
        "SELECT pg_catalog.set_config('search_path', '', false);\nCREATE TABLE public.t (a int);\n";
    assert!(parse_snapshot(ok).is_ok());
}

#[test]
fn statements_referring_to_unknown_objects_fail() {
    let error = parse_snapshot("ALTER TABLE ONLY public.nope ADD CONSTRAINT c PRIMARY KEY (id);\n")
        .unwrap_err();
    assert!(error.to_string().contains("unknown table"), "{error}");
    let error = parse_snapshot("CREATE INDEX i ON public.nope (a);\n").unwrap_err();
    assert!(error.to_string().contains("unknown table"), "{error}");
}

#[test]
fn unknown_statement_types_are_rejected_not_ignored() {
    // 完整快照里无法用累加语义表达的 ALTER 子类型必须明确拒绝，不能静默吞掉。
    // （`ADD GENERATED ... AS IDENTITY` 是 pg_dump 的正常输出形态，已支持解析，见 kitchen_sink。）
    let error = parse_snapshot(
        "CREATE TABLE public.t (a int);\nALTER TABLE public.t ALTER COLUMN a DROP EXPRESSION;\n",
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("is not allowed in a complete snapshot"),
        "{error}"
    );
}

#[test]
fn views_functions_comments_are_modeled_and_matviews_grants_stay_ignored() {
    let model = parse_snapshot(
        "CREATE TABLE public.t (a int);\nCREATE VIEW public.v AS SELECT a FROM public.t;\nCREATE FUNCTION public.f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;\nCOMMENT ON TABLE public.t IS 'x';\nCREATE MATERIALIZED VIEW public.mv AS SELECT a FROM public.t WITH NO DATA;\nGRANT SELECT ON public.t TO PUBLIC;\n",
    )
    .unwrap();
    let kinds: Vec<&str> = model.ignored.iter().map(|i| i.kind.as_str()).collect();
    assert_eq!(kinds, vec!["CreateTableAsStmt", "GrantStmt"]);
    assert_eq!(model.views[0].name, "v");
    assert_eq!(model.functions[0].name, "f");
    assert_eq!(model.comments[0].target, "TABLE public.t");
    assert_eq!(model.comments[0].text, "x");
    assert_eq!(model.statement_count, 6);
    assert_eq!(model.tables.len(), 1);
}

#[test]
fn psql_meta_commands_are_stripped_before_parsing() {
    let model =
        parse_snapshot("\\restrict AbC\nCREATE TABLE public.t (a int);\n\\unrestrict AbC\n")
            .unwrap();
    assert_eq!(model.tables.len(), 1);
}

#[test]
fn duplicate_definitions_in_a_snapshot_are_rejected() {
    let error = parse_snapshot("CREATE TABLE public.t (a int, a text);").unwrap_err();
    assert!(error.to_string().contains("column"), "{}", error);
    let error = parse_snapshot(
        "CREATE TABLE public.t (a int, CONSTRAINT c CHECK (a > 0), CONSTRAINT c CHECK (a < 9));",
    )
    .unwrap_err();
    assert!(error.to_string().contains("c"), "{}", error);
    let error = parse_snapshot("CREATE TABLE public.t (a int); CREATE INDEX i ON public.t (a); CREATE INDEX i ON public.t (a);").unwrap_err();
    assert!(error.to_string().contains("index"), "{}", error);
    let error = parse_snapshot("CREATE TYPE public.k AS ENUM ('a', 'a');").unwrap_err();
    assert!(error.to_string().contains("label"), "{}", error);
    let error =
        parse_snapshot("CREATE TABLE public.t (a int); ALTER TABLE public.t ADD COLUMN a text;")
            .unwrap_err();
    assert!(error.to_string().contains("column"), "{}", error);
}
