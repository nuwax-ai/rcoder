-- 沙箱镜像追平的操作记录（/computer/pod/restart-all，spec sandbox-reconcile-20261223）。
-- 整条记录以 JSON 存一列；revision 供调用方做条件更新。
CREATE TABLE sandbox_reconcile_operations (
 operation_id TEXT NOT NULL PRIMARY KEY CHECK(length(operation_id)>0),
 kind TEXT NOT NULL CHECK(kind IN ('dry_run','execute')),
 status TEXT NOT NULL CHECK(status IN ('planned','running','succeeded','failed','incomplete','interrupted')),
 revision BIGINT NOT NULL CHECK(revision>=1),
 record_json TEXT NOT NULL,
 created_at_us BIGINT NOT NULL, updated_at_us BIGINT NOT NULL
);
CREATE INDEX sandbox_reconcile_operations_status ON sandbox_reconcile_operations(status,updated_at_us);
