//! Automatic retry boundary of an interrupted lifecycle deletion.
use crate::app_resource_deletion::validate_deletion_resources;
use crate::storage_contents::CapturedStorageDirectory;
use crate::{
    AppDeletionSnapshot, AppResourceIdentity, UserAppDeletionCheckpoint, UserAppDeletionStage,
    UserappDevDeletionReceipt,
};
use serde::{Deserialize, Serialize};

/// Automatic resumes allowed after the first execution of a lifecycle deletion.
pub const USERAPP_DELETION_RESUME_LIMIT: u32 = 3;

/// Terminal failure code of a lifecycle deletion closed after its automatic
/// resumes ran out or were blocked.
pub const ERR_DELETION_RESUME_EXHAUSTED: &str = "ERR_DELETION_RESUME_EXHAUSTED";

const STAGE_ORDER: [UserAppDeletionStage; 4] = [
    UserAppDeletionStage::Captured,
    UserAppDeletionStage::ComputeRemoved,
    UserAppDeletionStage::ProductionStorageRemoved,
    UserAppDeletionStage::DevelopmentRemoved,
];

/// The physical identities an interrupted lifecycle deletion was authorized to
/// delete, kept across its automatic retries. A retry re-captures to observe
/// current state, but may only act inside this boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserAppDeletionResume {
    /// Requeues performed so far; a first execution has none.
    pub attempts: u32,
    /// Furthest stage any execution of this deletion has confirmed.
    pub reached: UserAppDeletionStage,
    pub production: AppDeletionSnapshot,
    pub development: Option<UserappDevDeletionReceipt>,
}

impl UserAppDeletionResume {
    /// The retry boundary a requeued operation carries in place of a capture.
    /// Any other checkpoint, including a capture of a retry, yields None.
    pub fn parse(checkpoint: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(checkpoint.clone()).ok()
    }

    /// Requeues already performed by the execution that recorded `checkpoint`.
    /// None when it is neither a retry boundary nor a typed deletion capture.
    pub fn recorded_attempts(checkpoint: &serde_json::Value) -> Option<u32> {
        if let Some(resume) = Self::parse(checkpoint) {
            return Some(resume.attempts);
        }
        serde_json::from_value::<UserAppDeletionCheckpoint>(checkpoint.clone())
            .ok()
            .map(|captured| captured.resume.map_or(0, |resume| resume.attempts))
    }

    pub fn exhausted(attempts: u32) -> bool {
        attempts >= USERAPP_DELETION_RESUME_LIMIT
    }

    /// Boundary for the next execution of `captured`. A first execution
    /// contributes its own capture; later ones keep the first boundary.
    pub fn requeued(captured: &UserAppDeletionCheckpoint) -> Result<Self, String> {
        match &captured.resume {
            Some(resume) => resume.clone().advance(captured.stage),
            None => Self {
                attempts: 0,
                reached: captured.stage,
                production: captured.production.clone(),
                development: captured.development.clone(),
            }
            .advance(captured.stage),
        }
    }

    /// Boundary for requeuing an execution that was interrupted before it
    /// re-captured, so it confirmed no further stage.
    pub fn requeued_again(&self) -> Result<Self, String> {
        self.clone().advance(self.reached)
    }

    fn advance(mut self, reached: UserAppDeletionStage) -> Result<Self, String> {
        self.attempts = self
            .attempts
            .checked_add(1)
            .filter(|attempts| *attempts <= USERAPP_DELETION_RESUME_LIMIT)
            .ok_or_else(|| {
                format!(
                    "Lifecycle deletion exhausted its {USERAPP_DELETION_RESUME_LIMIT} automatic resumes"
                )
            })?;
        self.reached = furthest(self.reached, reached);
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.attempts == 0 || self.attempts > USERAPP_DELETION_RESUME_LIMIT {
            return Err("Deletion resume count is outside its allowed range".into());
        }
        validate_deletion_resources(&self.production.operation_id, &self.production.resources)?;
        if let Some(development) = &self.development {
            if development.runtime.app_id != self.production.app_id {
                return Err(
                    "Deletion resume development capture belongs to another application".into(),
                );
            }
            validate_deletion_resources(
                &development.runtime.operation_id,
                &development.runtime.resources,
            )?;
        }
        Ok(())
    }

    /// A retry may re-capture only what the first execution was authorized to
    /// delete. Vanished targets are simply absent; a replaced identity, a new
    /// object or an unwitnessed directory stops the retry before any write.
    pub fn validate_recapture(
        &self,
        production: &AppDeletionSnapshot,
        development: &UserappDevDeletionReceipt,
    ) -> Result<(), String> {
        if production.app_id != self.production.app_id {
            return Err("Re-captured production resources belong to another application".into());
        }
        for resource in &production.resources {
            if !self.covers(&self.production.resources, resource) {
                return Err(outside_scope("production resource", resource));
            }
        }
        validate_recaptured_directories(
            &self.production.directories,
            &production.directories,
            "production",
        )?;
        let original = self.development.as_ref().ok_or_else(|| {
            "The original deletion capture authorized no development cleanup".to_string()
        })?;
        if development.runtime.app_id != original.runtime.app_id {
            return Err("Re-captured development resources belong to another application".into());
        }
        if development.runtime.docker_bind_cleanup != original.runtime.docker_bind_cleanup {
            return Err("The builder form changed since the original deletion capture".into());
        }
        for resource in &development.runtime.resources {
            if !self.covers(&original.runtime.resources, resource) {
                return Err(outside_scope("development resource", resource));
            }
        }
        match (&development.registry, &original.registry) {
            (Some(current), Some(before)) if current.container_id != before.container_id => {
                return Err(
                    "The builder registration was replaced after the original deletion capture"
                        .into(),
                );
            }
            (Some(_), None) => {
                return Err(
                    "A builder registration appeared after the original deletion capture".into(),
                );
            }
            _ => {}
        }
        for collaborator in &development.collaborators {
            for resource in &collaborator.runtime.resources {
                let authorized = original.collaborators.iter().any(|before| {
                    before
                        .runtime
                        .resources
                        .iter()
                        .any(|before| same_object(before, resource))
                });
                if !authorized {
                    return Err(outside_scope("collaborator builder", resource));
                }
            }
        }
        validate_recaptured_directories(
            &original.directories,
            &development.directories,
            "development",
        )
    }

    fn covers(&self, authorized: &[AppResourceIdentity], resource: &AppResourceIdentity) -> bool {
        authorized
            .iter()
            .any(|before| same_object(before, resource))
    }
}

fn same_object(left: &AppResourceIdentity, right: &AppResourceIdentity) -> bool {
    left.kind == right.kind && left.name == right.name && left.uid == right.uid
}

fn outside_scope(kind: &str, resource: &AppResourceIdentity) -> String {
    format!(
        "Re-captured {kind} {:?} {} (uid {}) is outside the original deletion scope",
        resource.kind, resource.name, resource.uid
    )
}

fn validate_recaptured_directories(
    authorized: &Option<Vec<CapturedStorageDirectory>>,
    current: &Option<Vec<CapturedStorageDirectory>>,
    scope: &str,
) -> Result<(), String> {
    let Some(current) = current else {
        return Ok(());
    };
    let authorized = authorized.as_deref().unwrap_or_default();
    for directory in current {
        if directory.identity.is_some() && !authorized.contains(directory) {
            return Err(format!(
                "Re-captured {scope} directory {} is outside the original deletion scope",
                directory.path.display()
            ));
        }
    }
    Ok(())
}

fn furthest(left: UserAppDeletionStage, right: UserAppDeletionStage) -> UserAppDeletionStage {
    STAGE_ORDER
        .iter()
        .rev()
        .copied()
        .find(|stage| *stage == left || *stage == right)
        .unwrap_or(left)
}
