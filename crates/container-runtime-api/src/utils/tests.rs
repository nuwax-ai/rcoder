use shared_types::ServiceType;

use super::*;

#[test]
fn an_invalid_identifier_is_a_caller_bug_not_an_out_of_scope_request() {
    for invalid in ["", "../etc", "a/b", "a b"] {
        let error = in_computer_workspace_scope(invalid, &ServiceType::ComputerAgentRunner)
            .expect_err("invalid identifiers must not be silently treated as out of scope");
        assert!(
            matches!(error, ContainerRuntimeError::ConfigurationError(_)),
            "{invalid:?}: {error:?}"
        );
    }
}

#[test]
fn both_computer_spellings_are_in_scope_and_share_the_scope_check() {
    for family in [
        ServiceType::ComputerAgentRunner,
        ServiceType::ComputerNormalProject,
    ] {
        assert!(
            in_computer_workspace_scope("u_1001", &family).unwrap(),
            "{family}"
        );
    }
}

#[test]
fn other_families_are_out_of_scope_without_being_an_error() {
    for outside in [
        ServiceType::WebAgentRunner,
        ServiceType::Userapp,
        ServiceType::UserappBuilder,
    ] {
        assert!(
            !in_computer_workspace_scope("u_1001", &outside).unwrap(),
            "{outside}"
        );
    }
}

#[test]
fn classify_drift_matches_alignment_guard_semantics() {
    use DriftClass::*;
    assert_eq!(
        classify_drift("reg/ns/app:1", Some("reg/ns/app:1")),
        Aligned
    );
    assert_eq!(
        classify_drift("reg/ns/app:0.1.306", Some("reg/ns/app:0.1.456")),
        DriftedPlatform
    );
    assert_eq!(
        classify_drift("docker.io/someone/custom:1", Some("reg/ns/app:1")),
        Foreign
    );
    assert_eq!(classify_drift("sha256:abc", Some("reg/ns/app:1")), Foreign);
    assert_eq!(classify_drift("reg/ns/app:1", None), UnknownTarget);
    assert_eq!(classify_drift("", None), UnknownTarget);
}
