//! 持有代次：交接保留原 Lease 的 uid/token/注解，但开启新的代次（leaseTransitions+1）。
//! 旧代次的句柄续约即失、释放视为已被接管；新代次照常续约与释放。
use super::*;

fn original(transitions: Option<i32>) -> Lease {
    Lease {
        metadata: kube::api::ObjectMeta {
            name: Some("rcoder-operation-builder-app".into()),
            resource_version: Some("42".into()),
            labels: Some([("rcoder.io/operation-app".to_string(), "app".to_string())].into()),
            annotations: Some(
                [(
                    "rcoder.io/operation-id".to_string(),
                    "operation-one".to_string(),
                )]
                .into(),
            ),
            ..Default::default()
        },
        spec: Some(LeaseSpec {
            holder_identity: Some("executor-one:operation-one".into()),
            lease_duration_seconds: Some(LEASE_TTL_SECONDS),
            acquire_time: None,
            renew_time: None,
            lease_transitions: transitions,
            ..Default::default()
        }),
    }
}

/// RFC3339 时间戳小数位须恰好 6 位（MicroTime 序列化，apiserver 只认微秒）。
fn assert_micros(field: &str, stamp: &str) {
    let fraction = stamp
        .rsplit_once('.')
        .map(|(_, tail)| tail.strip_suffix('Z').unwrap_or(tail))
        .unwrap_or_default();
    assert_eq!(
        fraction.chars().count(),
        6,
        "{field} must be exactly microsecond precision, got: {stamp}"
    );
}

/// 交接体只带 CAS 锚与新的代次/时间戳：不改持有者身份、标签、注解。
#[test]
fn retention_renews_and_starts_the_next_holder_generation() {
    let (patch, generation) = retention("42", &original(Some(3))).expect("retention");
    assert_eq!(generation, 4);
    assert_eq!(patch["metadata"]["resourceVersion"], "42");
    assert_eq!(patch["spec"]["leaseTransitions"], 4);
    for absent in ["annotations", "labels", "uid"] {
        assert!(
            patch["metadata"].get(absent).is_none(),
            "retention must not rekey the original attempt: {absent}"
        );
    }
    assert!(
        patch["spec"].get("holderIdentity").is_none()
            && patch["spec"].get("leaseDurationSeconds").is_none(),
        "retention changes neither the holder nor the TTL"
    );
    for field in ["acquireTime", "renewTime"] {
        assert_micros(
            field,
            patch["spec"][field]
                .as_str()
                .unwrap_or_else(|| panic!("{field} missing in retention patch: {patch}")),
        );
    }
}

/// 没有代次字段的对象（旧存量）从 1 开始；代次到顶不再增长。
#[test]
fn retention_generation_starts_at_one_and_never_overflows() {
    assert_eq!(retention("1", &original(None)).expect("retention").1, 1);
    assert_eq!(
        retention("1", &original(Some(i32::MAX)))
            .expect("retention")
            .1,
        i32::MAX
    );
}
