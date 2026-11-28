use super::*;

const GIB: u64 = 1024 * 1024 * 1024;

fn pvc_with_capacity(json: &str) -> PersistentVolumeClaim {
    serde_json::from_str::<PersistentVolumeClaim>(json)
        .unwrap_or_else(|error| panic!("fixture is not a PersistentVolumeClaim: {error}"))
}

#[test]
fn capacity_comes_from_status_not_from_the_request() {
    let pvc = pvc_with_capacity(
        r#"{
            "spec": { "resources": { "requests": { "storage": "50Gi" } } },
            "status": { "capacity": { "storage": "100Gi" } }
        }"#,
    );
    assert_eq!(pvc_capacity(&pvc), Some(100 * GIB));
}

#[test]
fn binary_and_decimal_suffixes_follow_kubernetes_semantics() {
    for (raw, expected) in [
        ("100Gi", 100 * GIB),
        ("1500Mi", 1500 * 1024 * 1024),
        ("1Ti", 1024 * GIB),
        ("100G", 100_000_000_000),
        ("107374182400", 100 * GIB),
    ] {
        let pvc = pvc_with_capacity(&format!(
            r#"{{ "status": {{ "capacity": {{ "storage": "{raw}" }} }} }}"#
        ));
        assert_eq!(pvc_capacity(&pvc), Some(expected), "storage = {raw}");
    }
}

#[test]
fn zero_missing_and_unreadable_capacity_count_as_absent() {
    for (json, because) in [
        (
            r#"{ "status": { "capacity": { "storage": "0" } } }"#,
            "zero capacity",
        ),
        (
            r#"{ "spec": { "resources": { "requests": { "storage": "100Gi" } } } }"#,
            "only a request, no status yet",
        ),
        (r#"{ "status": {} }"#, "status without capacity"),
        (
            r#"{ "status": { "capacity": {} } }"#,
            "capacity without storage",
        ),
        (
            r#"{ "status": { "capacity": { "storage": "about a hundred" } } }"#,
            "unreadable quantity",
        ),
        (
            r#"{ "status": { "capacity": { "storage": "-5Gi" } } }"#,
            "negative capacity",
        ),
    ] {
        assert_eq!(pvc_capacity(&pvc_with_capacity(json)), None, "{because}");
    }
}
