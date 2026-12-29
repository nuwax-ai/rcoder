-- RCoder OpenSandbox baseline v1. Unreleased baseline; freeze at first release.
-- 2026-11-30: instance rows gained the warm-ready state and a nullable key (warm pool).
-- Rewriting this baseline changes its checksum: a database initialized from the previous
-- text refuses to start and must be dropped and re-created (dev only; never released).
-- Lives in its own database (component `opensandbox`); the E2B schema is untouched.
-- Template registry: head row points at immutable revisions; instances denormalize
-- the revision spec they were created from.
CREATE TABLE opensandbox_templates (
 template_id TEXT NOT NULL PRIMARY KEY CHECK(length(template_id)>0),
 current_revision BIGINT NOT NULL CHECK(current_revision>=1),
 enabled BOOLEAN NOT NULL,
 display_name TEXT,
 created_at_us BIGINT NOT NULL, updated_at_us BIGINT NOT NULL
);
CREATE TABLE opensandbox_template_revisions (
 template_id TEXT NOT NULL,
 revision BIGINT NOT NULL CHECK(revision>=1),
 image TEXT NOT NULL CHECK(length(image)>0),
 image_digest TEXT,
 execd_port INTEGER NOT NULL CHECK(execd_port>0),
 runtime_class TEXT CHECK(runtime_class IS NULL OR length(runtime_class)>0),
 default_cpu_millicores BIGINT NOT NULL CHECK(default_cpu_millicores>0),
 default_memory_mib BIGINT NOT NULL CHECK(default_memory_mib>0),
 max_cpu_millicores BIGINT NOT NULL CHECK(max_cpu_millicores>=default_cpu_millicores),
 max_memory_mib BIGINT NOT NULL CHECK(max_memory_mib>=default_memory_mib),
 ttl_max_seconds BIGINT NOT NULL CHECK(ttl_max_seconds>0),
 created_at_us BIGINT NOT NULL,
 PRIMARY KEY(template_id,revision)
);
CREATE TABLE opensandbox_api_keys (
 key_id TEXT NOT NULL PRIMARY KEY CHECK(length(key_id)>0),
 tenant_id TEXT NOT NULL CHECK(length(tenant_id)>0),
 public_prefix TEXT NOT NULL CHECK(length(public_prefix)>0),
 key_hash TEXT NOT NULL UNIQUE CHECK(length(key_hash)>0),
 created_at_us BIGINT NOT NULL
);
CREATE TABLE opensandbox_instances (
 sandbox_id TEXT NOT NULL PRIMARY KEY CHECK(length(sandbox_id)>0),
 tenant_id TEXT NOT NULL CHECK(length(tenant_id)>0),
 key_id TEXT REFERENCES opensandbox_api_keys(key_id),
 template_id TEXT NOT NULL CHECK(length(template_id)>0),
 template_revision BIGINT NOT NULL CHECK(template_revision>=1),
 image TEXT NOT NULL CHECK(length(image)>0),
 image_digest TEXT,
 runtime_class TEXT,
 cpu_millicores BIGINT NOT NULL CHECK(cpu_millicores>0),
 memory_mib BIGINT NOT NULL CHECK(memory_mib>0),
 execd_port INTEGER NOT NULL CHECK(execd_port>0),
 desired_state TEXT NOT NULL CHECK(desired_state IN ('pending','running','warm_ready','stopping','terminated','failed')),
 instance_revision BIGINT NOT NULL DEFAULT 1 CHECK(instance_revision>=1),
 namespace TEXT NOT NULL CHECK(length(namespace)>0),
 pod_name TEXT NOT NULL CHECK(length(pod_name)>0),
 pod_uid TEXT,
 execd_token_hash TEXT NOT NULL CHECK(length(execd_token_hash)>0),
 encrypted_execd_token TEXT,
 revoke_generation BIGINT NOT NULL DEFAULT 1 CHECK(revoke_generation>=1),
 env_json TEXT,
 metadata_json TEXT,
 failure_reason TEXT,
 created_at_us BIGINT NOT NULL, updated_at_us BIGINT NOT NULL,
 ready_at_us BIGINT, expires_at_us BIGINT, hard_deadline_us BIGINT,
 create_deadline_us BIGINT NOT NULL,
 terminated_at_us BIGINT,
 CONSTRAINT opensandbox_deadline CHECK(hard_deadline_us IS NULL OR expires_at_us IS NULL OR expires_at_us=0 OR expires_at_us<=hard_deadline_us),
 CONSTRAINT opensandbox_revoked CHECK(desired_state<>'stopping' OR expires_at_us=0),
 CONSTRAINT opensandbox_terminal CHECK((desired_state IN ('terminated','failed') AND terminated_at_us IS NOT NULL) OR (desired_state NOT IN ('terminated','failed') AND terminated_at_us IS NULL))
);
CREATE UNIQUE INDEX opensandbox_instances_pod ON opensandbox_instances(pod_name) WHERE terminated_at_us IS NULL;
CREATE INDEX opensandbox_instances_tenant ON opensandbox_instances(tenant_id,created_at_us,sandbox_id);
CREATE INDEX opensandbox_instances_state ON opensandbox_instances(desired_state) WHERE terminated_at_us IS NULL;
