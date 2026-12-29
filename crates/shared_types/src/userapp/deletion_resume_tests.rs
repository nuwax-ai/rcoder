use crate::{
    AppDeletionSnapshot, AppResourceIdentity, AppResourceKind, UserAppDeletionCheckpoint,
    UserAppDeletionResume, UserAppDeletionStage, UserAppExecutionContext, UserAppOperationKind,
    UserappDevDeletionReceipt,
};

const APP: &str = "resumedapp";

fn resource(
    kind: AppResourceKind,
    name: &str,
    uid: &str,
    version: Option<&str>,
) -> AppResourceIdentity {
    AppResourceIdentity {
        kind,
        name: name.into(),
        uid: uid.into(),
        resource_version: version.map(str::to_string),
    }
}

fn snapshot(resources: Vec<AppResourceIdentity>) -> AppDeletionSnapshot {
    AppDeletionSnapshot {
        app_id: APP.into(),
        operation_id: "runtime-capture".into(),
        resources,
        directories: None,
    }
}

fn development(builder_uid: &str, registry: Option<&str>) -> UserappDevDeletionReceipt {
    UserappDevDeletionReceipt {
        runtime: crate::BuilderDeletionSnapshot {
            resource_binding: None,
            app_id: APP.into(),
            operation_id: "builder-capture".into(),
            resources: vec![resource(
                AppResourceKind::StatefulSet,
                "builder",
                builder_uid,
                Some("7"),
            )],
            docker_bind_cleanup: false,
        },
        registry: registry.map(|container_id| crate::BuilderRegistryIdentity {
            generation: "generation".into(),
            container_id: container_id.into(),
        }),
        lease: None,
        collaborators: Vec::new(),
        directories: None,
    }
}

fn captured(
    stage: UserAppDeletionStage,
    production: AppDeletionSnapshot,
    resume: Option<UserAppDeletionResume>,
) -> UserAppDeletionCheckpoint {
    UserAppDeletionCheckpoint {
        stage,
        schema_version: 1,
        context: UserAppExecutionContext {
            app_id: APP.into(),
            lifecycle_id: "lifecycle".into(),
            operation_id: "operation".into(),
            executor_id: "executor".into(),
            request_fingerprint: "a".repeat(64),
        },
        kind: UserAppOperationKind::DeleteApplication,
        production,
        development: Some(development("builder-1", Some("builder-1"))),
        resume,
    }
}

fn original() -> UserAppDeletionCheckpoint {
    captured(
        UserAppDeletionStage::Captured,
        snapshot(vec![
            resource(
                AppResourceKind::Deployment,
                "workload",
                "deploy-1",
                Some("10"),
            ),
            resource(
                AppResourceKind::PersistentVolumeClaim,
                "data",
                "pvc-1",
                Some("4"),
            ),
        ]),
        None,
    )
}

#[test]
fn first_requeue_records_the_first_capture_as_the_boundary() {
    let resume = UserAppDeletionResume::requeued(&original()).unwrap();
    assert_eq!(resume.attempts, 1);
    assert_eq!(resume.reached, UserAppDeletionStage::Captured);
    assert_eq!(resume.production, original().production);
    assert_eq!(resume.development, original().development);
    assert!(resume.validate().is_ok());
}

#[test]
fn later_requeues_keep_the_first_boundary_and_count_every_resume() {
    let first = UserAppDeletionResume::requeued(&original()).unwrap();
    // The retry captured only the still present volume, with a newer version.
    let retry = captured(
        UserAppDeletionStage::ProductionStorageRemoved,
        snapshot(vec![resource(
            AppResourceKind::PersistentVolumeClaim,
            "data",
            "pvc-1",
            Some("99"),
        )]),
        Some(first.clone()),
    );
    let second = UserAppDeletionResume::requeued(&retry).unwrap();
    assert_eq!(second.attempts, 2);
    assert_eq!(
        second.reached,
        UserAppDeletionStage::ProductionStorageRemoved
    );
    assert_eq!(second.production, first.production);
    // An execution interrupted before re-capturing confirms no further stage.
    let third = second.requeued_again().unwrap();
    assert_eq!(
        third,
        UserAppDeletionResume {
            attempts: 3,
            ..second.clone()
        }
    );
    let error = third.requeued_again().unwrap_err();
    assert!(
        error.contains("exhausted its 3 automatic resumes"),
        "{error}"
    );
    assert!(UserAppDeletionResume::exhausted(3));
    assert!(!UserAppDeletionResume::exhausted(2));
}

#[test]
fn a_retried_stage_never_moves_backwards() {
    let first = UserAppDeletionResume::requeued(&captured(
        UserAppDeletionStage::ComputeRemoved,
        snapshot(vec![]),
        None,
    ))
    .unwrap();
    let again = UserAppDeletionResume::requeued(&captured(
        UserAppDeletionStage::Captured,
        snapshot(vec![]),
        Some(first.clone()),
    ))
    .unwrap();
    assert_eq!(again.reached, UserAppDeletionStage::ComputeRemoved);
}

#[test]
fn recorded_attempts_distinguishes_boundary_capture_and_other_values() {
    let marker = UserAppDeletionResume::requeued(&original()).unwrap();
    assert_eq!(
        UserAppDeletionResume::recorded_attempts(&serde_json::to_value(&marker).unwrap()),
        Some(1)
    );
    assert_eq!(
        UserAppDeletionResume::recorded_attempts(&serde_json::to_value(original()).unwrap()),
        Some(0)
    );
    let retry = captured(
        UserAppDeletionStage::Captured,
        snapshot(vec![]),
        Some(marker.clone()),
    );
    assert_eq!(
        UserAppDeletionResume::recorded_attempts(&serde_json::to_value(&retry).unwrap()),
        Some(1)
    );
    assert_eq!(
        UserAppDeletionResume::recorded_attempts(&serde_json::Value::Null),
        None
    );
    // A boundary stands alone; it is never mistaken for a typed capture.
    let value = serde_json::to_value(&marker).unwrap();
    assert!(serde_json::from_value::<UserAppDeletionCheckpoint>(value).is_err());
}

#[test]
fn recapture_accepts_vanished_and_same_identity_targets() {
    let resume = UserAppDeletionResume::requeued(&original()).unwrap();
    let recaptured = snapshot(vec![
        resource(
            AppResourceKind::Deployment,
            "workload",
            "deploy-1",
            Some("12"),
        ),
        resource(
            AppResourceKind::PersistentVolumeClaim,
            "data",
            "pvc-1",
            Some("5"),
        ),
    ]);
    assert!(
        resume
            .validate_recapture(&recaptured, &development("builder-1", Some("builder-1")))
            .is_ok()
    );
    // Targets an earlier execution already removed are simply absent.
    let mut builder_gone = development("builder-1", None);
    builder_gone.runtime.resources.clear();
    assert!(
        resume
            .validate_recapture(&snapshot(vec![]), &builder_gone)
            .is_ok()
    );
}

#[test]
fn recapture_rejects_replaced_extra_and_unwitnessed_targets() {
    let resume = UserAppDeletionResume::requeued(&original()).unwrap();
    let unchanged = || development("builder-1", Some("builder-1"));

    let replaced_volume = snapshot(vec![resource(
        AppResourceKind::PersistentVolumeClaim,
        "data",
        "pvc-2",
        Some("4"),
    )]);
    let error = resume
        .validate_recapture(&replaced_volume, &unchanged())
        .unwrap_err();
    assert!(
        error.contains("production resource PersistentVolumeClaim data (uid pvc-2)"),
        "{error}"
    );

    let extra = snapshot(vec![resource(
        AppResourceKind::Service,
        "extra",
        "svc-9",
        Some("1"),
    )]);
    assert!(resume.validate_recapture(&extra, &unchanged()).is_err());

    let other_app = AppDeletionSnapshot {
        app_id: "otherapp".into(),
        ..snapshot(vec![])
    };
    assert!(resume.validate_recapture(&other_app, &unchanged()).is_err());

    let error = resume
        .validate_recapture(&snapshot(vec![]), &development("builder-2", None))
        .unwrap_err();
    assert!(error.contains("development resource"), "{error}");

    let error = resume
        .validate_recapture(
            &snapshot(vec![]),
            &development("builder-1", Some("builder-9")),
        )
        .unwrap_err();
    assert!(
        error.contains("builder registration was replaced"),
        "{error}"
    );
    assert!(
        resume
            .validate_recapture(&snapshot(vec![]), &unchanged())
            .is_ok()
    );

    let mut without_registry = original();
    without_registry.development = Some(development("builder-1", None));
    let error = UserAppDeletionResume::requeued(&without_registry)
        .unwrap()
        .validate_recapture(
            &snapshot(vec![]),
            &development("builder-1", Some("builder-1")),
        )
        .unwrap_err();
    assert!(error.contains("builder registration appeared"), "{error}");

    let mut docker_form = development("builder-1", None);
    docker_form.runtime.docker_bind_cleanup = true;
    assert!(
        resume
            .validate_recapture(&snapshot(vec![]), &docker_form)
            .is_err()
    );

    let mut collaborator = unchanged();
    collaborator
        .collaborators
        .push(crate::BuilderCollaboratorDeletionReceipt {
            runtime: crate::BuilderDeletionSnapshot {
                resource_binding: None,
                app_id: APP.into(),
                operation_id: "collaborator-capture".into(),
                resources: vec![resource(
                    AppResourceKind::StatefulSet,
                    "peer",
                    "peer-2",
                    Some("1"),
                )],
                docker_bind_cleanup: false,
            },
            lease: None,
            registry: None,
        });
    let error = resume
        .validate_recapture(&snapshot(vec![]), &collaborator)
        .unwrap_err();
    assert!(error.contains("collaborator builder"), "{error}");
}

#[test]
fn recapture_keeps_directory_identity_and_ignores_absent_paths() {
    use crate::storage_contents::{CapturedStorageDirectory, StorageDirectoryIdentity};
    let directory = |path: &str, inode: u64| CapturedStorageDirectory {
        path: std::path::PathBuf::from(path),
        identity: Some(StorageDirectoryIdentity { device: 1, inode }),
    };
    let mut first = original();
    first.production.directories = Some(vec![directory("/data/app", 11)]);
    first.production.resources.clear();
    let resume = UserAppDeletionResume::requeued(&first).unwrap();

    let same = AppDeletionSnapshot {
        directories: Some(vec![
            directory("/data/app", 11),
            CapturedStorageDirectory {
                path: std::path::PathBuf::from("/data/other-user/app"),
                identity: None,
            },
        ]),
        ..snapshot(vec![])
    };
    assert!(
        resume
            .validate_recapture(&same, &development("builder-1", None))
            .is_ok()
    );

    let replaced = AppDeletionSnapshot {
        directories: Some(vec![directory("/data/app", 12)]),
        ..snapshot(vec![])
    };
    let error = resume
        .validate_recapture(&replaced, &development("builder-1", None))
        .unwrap_err();
    assert!(error.contains("/data/app"), "{error}");
    let unwitnessed = AppDeletionSnapshot {
        directories: Some(vec![directory("/data/new", 13)]),
        ..snapshot(vec![])
    };
    assert!(
        resume
            .validate_recapture(&unwitnessed, &development("builder-1", None))
            .is_err()
    );
}

#[test]
fn checkpoints_without_a_retry_keep_their_wire_format() {
    let plain = serde_json::to_value(original()).unwrap();
    assert!(plain.get("resume").is_none());
    let resume = UserAppDeletionResume::requeued(&original()).unwrap();
    let retry = captured(
        UserAppDeletionStage::Captured,
        snapshot(vec![]),
        Some(resume.clone()),
    );
    let value = serde_json::to_value(&retry).unwrap();
    assert_eq!(value["resume"], serde_json::to_value(&resume).unwrap());
    assert_eq!(
        serde_json::from_value::<UserAppDeletionCheckpoint>(value.clone()).unwrap(),
        retry
    );
    let mut foreign = value;
    foreign["resume"]["unknown"] = serde_json::Value::Bool(true);
    assert!(serde_json::from_value::<UserAppDeletionCheckpoint>(foreign).is_err());
}

#[test]
fn checkpoint_validation_refuses_a_capture_outside_its_retry_boundary() {
    let resume = UserAppDeletionResume::requeued(&original()).unwrap();
    let outside = captured(
        UserAppDeletionStage::Captured,
        snapshot(vec![resource(
            AppResourceKind::Secret,
            "new",
            "secret-1",
            Some("1"),
        )]),
        Some(resume.clone()),
    );
    let error = outside.validate().unwrap_err();
    assert!(
        error.contains("outside the original deletion scope"),
        "{error}"
    );

    let mut bounded = original();
    bounded.resume = Some(resume.clone());
    assert!(bounded.validate().is_ok());
    let mut unbounded = bounded.clone();
    unbounded.resume = Some(UserAppDeletionResume {
        attempts: 0,
        ..resume.clone()
    });
    assert!(unbounded.validate().is_err());

    let mut compute_only = captured(UserAppDeletionStage::Captured, snapshot(vec![]), None);
    compute_only.kind = UserAppOperationKind::DeleteCompute;
    compute_only.development = None;
    compute_only.resume = Some(resume);
    assert!(compute_only.validate().is_err());
}
