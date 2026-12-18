use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use container_runtime_api::ManagedWorkload;
use shared_types::ServiceType;

use super::plan::{self, Options, Selection};
use super::types::RestartAllPodsRequest;

fn created_at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn workload(
    name: &str,
    service_type: ServiceType,
    identifier: &str,
    image: &str,
    desired: &str,
) -> ManagedWorkload {
    ManagedWorkload {
        name: name.into(),
        uid: format!("uid-{name}"),
        service_type,
        identifier: identifier.into(),
        replicas: 1,
        ready_replicas: 1,
        image: image.into(),
        desired_image: desired.into(),
        limits: BTreeMap::new(),
        requests: BTreeMap::new(),
        identity_env: [
            ("USER_ID".to_string(), "7".to_string()),
            ("PROJECT_ID".to_string(), "proj-1".to_string()),
        ]
        .into_iter()
        .collect(),
        created_at: None,
    }
}

fn computer(name: &str, image: &str, desired: &str) -> ManagedWorkload {
    workload(name, ServiceType::ComputerAgentRunner, "7", image, desired)
}

fn parse_options(request: &RestartAllPodsRequest) -> Options {
    Options::from_request(request).unwrap()
}

fn names(selected: &[(ManagedWorkload, Selection)]) -> Vec<(&str, Selection)> {
    selected
        .iter()
        .map(|(workload, selection)| (workload.name.as_str(), *selection))
        .collect()
}

#[test]
fn options_default_to_drifted_computer_and_builder_workloads_without_a_limit() {
    let options = parse_options(&RestartAllPodsRequest::default());

    assert!(options.only_drifted);
    assert_eq!(
        options.families,
        [
            ServiceType::ComputerAgentRunner,
            ServiceType::UserappBuilder
        ]
    );
    assert_eq!(options.limit, None);
    assert!(options.identifiers.is_empty());
}

#[test]
fn options_accept_service_type_aliases_and_reject_unknown_ones() {
    let request = RestartAllPodsRequest {
        service_types: vec![" computer-agent-runner ".into(), "user-app-builder".into()],
        ..Default::default()
    };
    assert_eq!(
        parse_options(&request).families,
        [
            ServiceType::ComputerAgentRunner,
            ServiceType::UserappBuilder
        ]
    );

    let request = RestartAllPodsRequest {
        service_types: vec!["runner".into()],
        ..Default::default()
    };
    let error = Options::from_request(&request).err().unwrap();
    assert_eq!(error, "unknown service type \"runner\" in service_types");
}

#[test]
fn options_treat_zero_as_no_limit_and_drop_blank_identifiers() {
    let unlimited = parse_options(&RestartAllPodsRequest::default());
    assert_eq!(unlimited.limit, None);

    let request = RestartAllPodsRequest {
        limit: 5,
        identifiers: vec!["7".into(), "  ".into()],
        ..Default::default()
    };
    let options = parse_options(&request);
    assert_eq!(options.limit, Some(5));
    assert_eq!(options.identifiers.into_iter().collect::<Vec<_>>(), ["7"]);
    let request = RestartAllPodsRequest {
        identifiers: vec![" 7 ".into()],
        ..Default::default()
    };
    assert_eq!(
        parse_options(&request)
            .identifiers
            .into_iter()
            .collect::<Vec<_>>(),
        ["7"]
    );
}

#[test]
fn default_scope_leaves_out_other_service_types() {
    let workloads = vec![
        computer("computer", "runner:1", "runner:2"),
        workload(
            "builder",
            ServiceType::UserappBuilder,
            "app-9",
            "runner:1",
            "runner:2",
        ),
        workload(
            "web",
            ServiceType::WebAgentRunner,
            "proj-9",
            "runner:1",
            "runner:2",
        ),
        workload(
            "prod",
            ServiceType::Userapp,
            "app-9",
            "runner:1",
            "runner:2",
        ),
    ];

    let selected = plan::select(&workloads, &parse_options(&Default::default()));

    // 都没有创建时间：按名字排。
    assert_eq!(
        names(&selected)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        ["builder", "computer"]
    );
}

#[test]
fn oldest_workloads_come_first_and_undated_ones_last() {
    let mut middle = computer("middle", "runner:1", "runner:2");
    middle.created_at = Some(created_at("2026-11-02T00:00:00Z"));
    let mut newest = computer("newest", "runner:1", "runner:2");
    newest.created_at = Some(created_at("2026-11-03T00:00:00Z"));
    let mut oldest = computer("oldest", "runner:1", "runner:2");
    oldest.created_at = Some(created_at("2026-11-01T00:00:00Z"));
    let undated = computer("undated", "runner:1", "runner:2");

    let selected = plan::select(
        &[middle, newest, undated, oldest],
        &parse_options(&Default::default()),
    );

    assert_eq!(
        names(&selected)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        ["oldest", "middle", "newest", "undated"]
    );
}

#[test]
fn selection_skips_aligned_stopped_and_unselected_workloads() {
    let mut stopped = computer("stopped", "runner:1", "runner:2");
    stopped.replicas = 0;
    let request = RestartAllPodsRequest {
        identifiers: vec!["aligned".into(), "drifted".into(), "stopped".into()],
        ..Default::default()
    };
    // 标识各不相同，才能按 identifiers 过滤。
    let named = |name: &str, current: ManagedWorkload| ManagedWorkload {
        identifier: name.into(),
        ..current
    };

    let selected = plan::select(
        &[
            named("drifted", computer("drifted", "runner:1", "runner:2")),
            named("aligned", computer("aligned", "runner:2", "runner:2")),
            named("stopped", stopped),
            named("other", computer("other", "runner:1", "runner:2")),
        ],
        &parse_options(&request),
    );

    // 都没有创建时间，按名字排。
    assert_eq!(
        names(&selected),
        [
            ("aligned", Selection::SkipAligned),
            ("drifted", Selection::Restart),
            ("other", Selection::SkipNotSelected),
            ("stopped", Selection::SkipStopped),
        ]
    );
}

#[test]
fn turning_off_only_drifted_restarts_aligned_workloads_but_not_stopped_ones() {
    let mut stopped = computer("stopped", "runner:2", "runner:2");
    stopped.replicas = 0;
    let request = RestartAllPodsRequest {
        only_drifted: false,
        ..Default::default()
    };

    let selected = plan::select(
        &[computer("aligned", "runner:2", "runner:2"), stopped],
        &parse_options(&request),
    );

    assert_eq!(
        names(&selected),
        [
            ("aligned", Selection::Restart),
            ("stopped", Selection::SkipStopped),
        ]
    );
}

#[test]
fn target_images_are_grouped_by_container_family() {
    let selected = plan::select(
        &[
            computer("computer", "runner:1", "runner:2"),
            computer("computer-again", "runner:1", "runner:2"),
            workload(
                "builder",
                ServiceType::UserappBuilder,
                "app-9",
                "runner:1",
                "builder:2",
            ),
        ],
        &parse_options(&Default::default()),
    );

    assert_eq!(
        plan::target_images(&selected),
        [
            ("computer-agent-runner".to_string(), "runner:2".to_string()),
            ("user-app-builder".to_string(), "builder:2".to_string()),
        ]
        .into_iter()
        .collect()
    );
}

#[test]
fn restart_request_for_a_per_user_computer_container() {
    let mut current = computer("rcoder-computer-agent-runner-7", "runner:1", "runner:2");
    current.identity_env.insert("TENANT_ID".into(), "1".into());
    current.identity_env.insert("SPACE_ID".into(), "836".into());
    current
        .identity_env
        .insert("ISOLATION_TYPE".into(), "tenant".into());

    let request = plan::restart_request(&current).unwrap();

    assert_eq!(request.user_id, "7");
    assert_eq!(request.project_id, "proj-1");
    assert_eq!(request.pod_id, None);
    assert_eq!(request.tenant_id.as_deref(), Some("1"));
    assert_eq!(request.space_id.as_deref(), Some("836"));
    assert_eq!(request.isolation_type.as_deref(), Some("tenant"));
    assert_eq!(
        request.service_type.as_deref(),
        Some("computer-agent-runner")
    );
    assert!(request.app_id.is_none());
    assert!(request.resource_limits.is_none());
}

#[test]
fn restart_request_for_a_shared_pod_container_keeps_the_pod_id() {
    let mut shared = computer(
        "rcoder-computer-agent-runner-pod_tenant_1",
        "runner:1",
        "runner:2",
    );
    shared.identifier = "pod_tenant_1".into();

    let request = plan::restart_request(&shared).unwrap();

    assert_eq!(request.user_id, "7");
    assert_eq!(request.project_id, "proj-1");
    assert_eq!(request.pod_id.as_deref(), Some("pod_tenant_1"));
}

#[test]
fn restart_request_for_a_web_agent_uses_the_project_as_identifier() {
    let web = workload(
        "rcoder-web-agent-runner-proj-9",
        ServiceType::WebAgentRunner,
        "proj-9",
        "runner:1",
        "runner:2",
    );

    let request = plan::restart_request(&web).unwrap();

    assert_eq!(request.user_id, "7");
    assert_eq!(request.project_id, "proj-9");
    assert_eq!(request.pod_id, None);
    assert_eq!(request.service_type.as_deref(), Some("web-agent-runner"));
}

#[test]
fn restart_request_for_a_builder_targets_the_dev_stage() {
    let builder = workload(
        "rcoder-app-builder-9",
        ServiceType::UserappBuilder,
        "9",
        "runner:1",
        "runner:2",
    );
    let builder = ManagedWorkload {
        identity_env: BTreeMap::new(),
        ..builder
    };

    let request = plan::restart_request(&builder).unwrap();

    assert_eq!(request.service_type.as_deref(), Some("userapp"));
    assert_eq!(request.app_id.as_deref(), Some("9"));
    assert_eq!(request.app_stage.as_deref(), Some("dev"));
    assert!(request.resource_limits.is_none());
    assert!(request.lifecycle_id.is_none());
    assert!(request.request_id.is_none());
}

#[test]
fn restart_request_needs_the_identity_environment_of_agent_containers() {
    let mut without_project = computer("computer", "runner:1", "runner:2");
    without_project.identity_env.remove("PROJECT_ID");
    let mut without_user = computer("computer", "runner:1", "runner:2");
    without_user
        .identity_env
        .insert("USER_ID".into(), "  ".into());

    assert!(plan::restart_request(&without_project).is_none());
    assert!(plan::restart_request(&without_user).is_none());
}

#[test]
fn request_fields_accept_json_values_and_query_strings() {
    let json = serde_json::from_value::<RestartAllPodsRequest>(serde_json::json!({
        "dry_run": "false",
        "only_drifted": 0,
        "service_types": ["userapp-builder"],
        "limit": "5",
        "identifiers": "7, 8"
    }))
    .unwrap();
    assert!(!json.dry_run);
    assert!(!json.only_drifted);
    assert_eq!(json.service_types, ["userapp-builder"]);
    assert_eq!(json.limit, 5);
    assert_eq!(json.identifiers, ["7", "8"]);

    let empty = serde_json::from_value::<RestartAllPodsRequest>(serde_json::json!({})).unwrap();
    assert_eq!(
        serde_json::to_value(&empty).unwrap(),
        serde_json::to_value(RestartAllPodsRequest::default()).unwrap()
    );

    let error = serde_json::from_value::<RestartAllPodsRequest>(serde_json::json!({
        "dry_run": "maybe"
    }))
    .unwrap_err();
    assert!(
        error.to_string().contains("expected true or false"),
        "{error}"
    );
    let error = serde_json::from_value::<RestartAllPodsRequest>(serde_json::json!({
        "limit": -1
    }))
    .unwrap_err();
    assert!(
        error.to_string().contains("non-negative integer"),
        "{error}"
    );
}

/// 布尔字段只认整数：`0.5`、`1.0` 这类数读不出真假，不能当成 `false`——对 `dry_run` 来说那就是执行。
#[test]
fn boolean_fields_reject_numbers_that_are_not_integers() {
    let parse = |field: &str, value: serde_json::Value| {
        serde_json::from_value::<RestartAllPodsRequest>(serde_json::json!({ (field): value }))
    };
    for value in [
        serde_json::json!(0.5),
        serde_json::json!(1.0),
        serde_json::json!(-0.5),
        serde_json::json!(1e2),
    ] {
        for field in ["dry_run", "only_drifted"] {
            let error = parse(field, value.clone())
                .err()
                .unwrap_or_else(|| panic!("{field}: {value} must be rejected"));
            assert!(
                error
                    .to_string()
                    .contains(&format!("expected true or false, got {value}")),
                "{field}: {error}"
            );
        }
    }

    for (value, expected) in [
        (serde_json::json!(0), false),
        (serde_json::json!(1), true),
        (serde_json::json!(2), true),
        (serde_json::json!(-1), true),
        (serde_json::json!(u64::MAX), true),
    ] {
        let request = parse("dry_run", value.clone()).unwrap();
        assert_eq!(request.dry_run, expected, "{value}");
        assert!(request.only_drifted, "别的字段不受影响");
        let request = parse("only_drifted", value.clone()).unwrap();
        assert_eq!(request.only_drifted, expected, "{value}");
    }
}

/// 点名了一组标识、却一个非空的都没有：必须拒绝。空集合等于不限制，悄悄丢掉空白项之后，
/// 一次点名重启会被放大成全部工作负载。
#[test]
fn a_filter_that_is_given_but_blank_is_rejected_rather_than_dropped() {
    const IDENTIFIERS: &str = "identifiers was given but contains no non-blank value";
    for identifiers in [
        serde_json::json!([" "]),
        serde_json::json!([" ", "\t", ""]),
        serde_json::json!(" , "),
        serde_json::json!(",,"),
    ] {
        let request = serde_json::from_value::<RestartAllPodsRequest>(serde_json::json!({
            "identifiers": identifiers
        }))
        .unwrap();
        assert_eq!(
            Options::from_request(&request).err().as_deref(),
            Some(IDENTIFIERS),
            "{identifiers:?}"
        );
    }
    // 直接构造的请求（不经反序列化）同样拦下。
    let request = RestartAllPodsRequest {
        identifiers: vec![" ".into()],
        ..Default::default()
    };
    assert_eq!(
        Options::from_request(&request).err().as_deref(),
        Some(IDENTIFIERS)
    );

    // 混着非空标识的：空白项照旧丢掉。
    let request = RestartAllPodsRequest {
        identifiers: vec!["7".into(), "  ".into()],
        ..Default::default()
    };
    assert_eq!(
        parse_options(&request)
            .identifiers
            .into_iter()
            .collect::<Vec<_>>(),
        ["7"]
    );

    // 没给值、空串、空数组：都是"不限制"，照旧。
    for absent in [
        serde_json::json!({}),
        serde_json::json!({"identifiers": null}),
        serde_json::json!({"identifiers": ""}),
        serde_json::json!({"identifiers": []}),
    ] {
        let request = serde_json::from_value::<RestartAllPodsRequest>(absent.clone()).unwrap();
        assert!(parse_options(&request).identifiers.is_empty(), "{absent}");
    }

    // 范围筛选是同一条规则。
    const SERVICE_TYPES: &str = "service_types was given but contains no non-blank value";
    for service_types in [serde_json::json!([" "]), serde_json::json!(" , ")] {
        let request = serde_json::from_value::<RestartAllPodsRequest>(serde_json::json!({
            "service_types": service_types
        }))
        .unwrap();
        assert_eq!(
            Options::from_request(&request).err().as_deref(),
            Some(SERVICE_TYPES),
            "{service_types:?}"
        );
    }
    for absent in [
        serde_json::json!({}),
        serde_json::json!({"service_types": ""}),
    ] {
        let request = serde_json::from_value::<RestartAllPodsRequest>(absent.clone()).unwrap();
        assert_eq!(
            parse_options(&request).families,
            [
                ServiceType::ComputerAgentRunner,
                ServiceType::UserappBuilder
            ],
            "{absent}"
        );
    }
}
