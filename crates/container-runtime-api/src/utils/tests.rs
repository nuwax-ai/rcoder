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
