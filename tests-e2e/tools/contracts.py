"""Reviewed acceptance steps. Changing implementation does not change this catalog."""
import json
from pathlib import Path

FAULTS = ('missing-url', 'truncated', 'sha', 'zip', 'manifest', 'idle', 'link-escape', 'link-cycle')
HOT = {
    'Docker contract process completed',
    'cold A operation configured', 'A identity', 'A serves content',
    'broken B accepted', 'broken B operation failed',
    'switched failure does not restore old readiness', 'migration reversal never claimed',
    'failed switch does not rerun old migrations', 'manual redeploy accepted', 'manual redeploy restores A',
    'restart retains B operation identity', 'restart retains B content despite cold A env',
    'restart preserves container identity', 'slow B accepted',
    'concurrent deployment rejected', 'A serves during prepare',
    'temporary upstream outage retries the original B operation',
    'former capacity and entry settings do not reject B', 'B identity', 'B serves content', 'container unchanged', 'owned resource cleanup',
} | {name + suffix for name in FAULTS for suffix in (' accepted', ' fails correct operation', ' old content healthy', ' no temporary residue')}
WORKER = {
    'Docker contract process completed', 'startup probe capability',
    'failed worker diagnostic', 'failed worker cleaned', 'one live worker root',
    'worker has no listener', 'web actual HTTP', 'stop cleans worker',
    'restart replaces worker', 'exit zero is failure', 'stop interrupts startup',
    'owner and container retained', 'owned resource cleanup',
} | {op + suffix for op in ('http-no-listener', 'process-artifact', 'stop-worker',
                            'process-source', 'restart-worker', 'early-exit', 'interrupt-worker')
     for suffix in (' accepted', ' terminal')}
REQUIRED = {
    'userapp_worker_builtin_contract': WORKER,
    'userapp_worker_supervisord_contract': WORKER,
    'userapp_hot_deployment_builtin_contract': HOT,
    'userapp_hot_deployment_supervisord_contract': HOT,
    'userapp_deploy_full_chain': {
        'builder/runtime artifact toolchains are compatible',
        'create-workspace（ensure builder + owner 注册）',
        'template-cli 全量模板初始化（init --next + 6×add）',
        'workspace 根含 workspace.manifest.toml + 7 个子项目目录',
        'build 终态 = completed（7 服务全量构建成功）',
        'completed 快照含 release_id/sha256/size_bytes/file_name',
        'tasks cancel 幂等（已终态 → already_terminal=true）',
        'tasks SSE 回放（终态后连流 → 全量事件 + completed + 自然关流）',
        'static 取包 + sha256 与任务快照一致',
        'start(url) 部署受理（200 + Running）', 'prod health 就绪（200 + 0000）',
        'prod logs/sources/query 声明源非空', 'prod logs/stream SSE 通道（200 + text/event-stream）',
        '热部署受理（deploy_mode=hot + 新 release_id → 200）', '热部署后流量仍可达',
        'prod resource registered at creation', 'prod diagnostics captured before deletion',
        'stop → stopped', '手动 stop 后 health 查询保持停止', 'stop 后显式 start 恢复真实业务', 'prod delete purge 回收',
    },
}

REQUIRED['userapp_deploy_full_chain'] |= {
    'CR10 immediate password preconditions',
    'CR10 original TCP credentials valid',
    'CR10 persistent session authenticated before password change',
    'CR10 reset password applies immediately',
    'CR10 new password accepts new TCP connection',
    'CR10 old password rejects new TCP connection',
    'CR10 authenticated session survives password change',
    'CR10 password change preserves production UID and owner',
    'CR10 password change leaves development unchanged',
    'CR10 business remains available after password change',
    'CR10 governance lifecycle readable',
    'CR10 governance account readable',
    'CR10 same-request replay is idempotent',
    'CR10 governance stop before rejected write',
    'CR10 governance container stopped',
    'CR10 stopped prod rejects password change',
    'CR10 rejected change does not wake the container',
    'CR10 explicit start after stop',
    'CR10 explicit start container running',
    'CR10 explicit restart retains the new password',
    'CR10 restart with explicit pg aligns',
    'CR10 completed deployment refuses deploy-pg recovery',
}

REQUIRED['userapp_scope_isolation_during_deploy'] = {
    'builder/runtime artifact toolchains are compatible',
    'create-workspace（ensure builder + owner 注册）',
    'template-cli 全量模板初始化（init --next + 6×add）',
    'workspace 根含 workspace.manifest.toml + 7 个子项目目录',
    'build 受理（200 + task_id + artifact_path 预生成）',
    'build 终态 = completed（7 服务全量构建成功）',
    'completed 快照含 release_id/sha256/size_bytes/file_name',
    'tasks cancel 幂等（已终态 → already_terminal=true）',
    'tasks SSE 回放（终态后连流 → 全量事件 + completed + 自然关流）',
    'static 取包 + sha256 与任务快照一致',
    '部署在途窗口捕获（current 数组含非终态 StartDeployment）',
    'dev restart 与 prod 部署并发 → 独立受理（无 conflicting 409）',
    'current 数组双 scope 同现（Dev RestartBuilder + Prod 部署族）',
    '隔离场景部署终态 running（并发不破坏部署）',
    '同域并发 restart → 恰一胜者 + 败者 409 带 blocker.scope=Dev',
    '⑤f 前置：⑤b restart 原操作成功终态',
    'strict purge 前并发 dev restart 原操作成功终态',
    'prod image and container identity recorded before cleanup',
    'prod diagnostics captured before deletion',
    'prod delete purge 回收',
}

PURGE_RECOVERY = {
    'purge captures exact runtime and original four data mounts',
    'purged old traffic never recreates runtime or four data directories',
    'purge recovery fresh verified URL is prepared',
    'purge explicit fresh URL deployment is accepted',
    'fresh purge deployment identity is recorded without losing old evidence',
    'fresh purge deployment final diagnostics retained',
    'purge fresh deployment serves HTTP with one runtime and new data',
    'fresh purge recovery deployment is explicitly cleaned',
    'fresh deployment purge remains absent under old traffic',
}
for scenario in ('userapp_deploy_full_chain', 'userapp_scope_isolation_during_deploy'):
    REQUIRED[scenario] |= PURGE_RECOVERY

REQUIRED['userapp_deploy_full_chain'] |= {
    f'流量七路[{name}]就绪' for name in (
        'next /', 'react /react/', 'vue /vue/', 'go /api/go/ready',
        'java readiness', 'python /api/python/ready', 'rust /api/rust/ready',
    )
}

# C5b 热部署 + 库表结构自动对齐（dev_schema_sql_url）：缺省不阻断契约与收敛证据
REQUIRED['userapp_deploy_full_chain'] |= {
    'C5b dev 库建表',
    'C5b dev 快照导出含新表',
    'C5b dev 快照 HTTP 托管就绪（rcoder 容器内）',
    'C5b 热部署受理前相位 running',
    'C5b hot 部署 + dev_schema_sql_url 受理',
    'C5b 结构对齐报告 applied + converged',
    'C5b 结构对齐报告变更数覆盖表与索引',
    'C5b 对齐热部署容器未换（started_at 不变）',
    'C5b prod 导出含 dev 新表',
    'C5b prod 与 dev 快照零差异',
    'C5b 下载失败缺省不阻断（部署成功 + 报告 stage=download）',
    # C5c 冷部署 + 包内 database SQL 结构语句过滤：结构由对齐负责、数据照常执行
    'C5c 包内 SQL 过滤前置：dev 容器存在',
    'C5c 包内 SQL 写入 dev 工作区',
    'C5c dev 快照 HTTP 托管就绪（rcoder 容器内）',
    'C5c 冷部署 + 包内 SQL 过滤受理',
    'C5c 结构对齐报告 applied + converged',
    'C5c 包内两个 SQL 文件按序执行（保留部分）',
    'C5c sql_report.filtered 逐文件记录被过滤的结构语句',
    'C5c prod 只有 dev 快照里的表（包内结构 DDL 未执行）',
    'C5c 包内种子数据照常执行',
}

# Frozen acceptance steps from reviewed baseline runs; never inferred at runtime.
for _scenario, _steps in json.loads(Path(__file__).with_name('acceptance_steps.json').read_text()).items():
    REQUIRED.setdefault(_scenario, set()).update(_steps)
for _backend in ('anthropic', 'openai'):
    REQUIRED[f'after_terminal_{_backend}'].add('原请求真实终态前置（同 SID/RID/seq）')
HOT.update({
    name + suffix for name in ('static-A', 'static-B', 'static-C')
    for suffix in (' accepted', ' identity', ' actual content')
})
HOT.update({
    'static old port released', 'static failure accepted',
    'static failed deployment stays failed',
    'static failed generation port released', 'static removal accepted',
    'static removal serves replacement', 'removed static listener closed',
})

REQUIRED['pg_storage_lifecycle_contract'] = {
    'PG17 isolated environment ready', 'PG owned project cleanup', 'PG contract process completed',
    *('PG ' + case for case in (
        'old_remove_preserves_replacement_and_no_resurrection',
        'delayed_clear_and_remove_preserve_reused_session',
        'reload_and_cross_replica_sync_preserve_identity',
        'container_delete_preserves_changed_association',
        'unversioned_schema_is_rejected_without_adoption',
        'registration_receipt_replays_without_reapplying',
        'registration_rejects_session_conflict_atomically',
        'flush_failure_shared_between_concurrent_callers',
        'cancelled_durable_write_is_queued_and_shutdown_waits',
    )),
}

REQUIRED['userapp_devbuild_skip_and_fallback_source_mode'].update({
    'Q10 failing build fixture installed',
    'Q10 failed build cannot become already-running success',
    'Q10 previous process preserved after build failure',
    'Q10 previous content remains healthy after build failure',
})

REQUIRED['userapp_build_no_lockfile_pnpm_install'] = {
    'create-workspace（ensure 开发容器）',
    'init 模板 zip（manifests + dist fixture 直投源码目录）',
    'build 受理（200 + task_id）',
    '无 lockfile build completed（frozen 失败→pnpm install→重试成功）',
    'build 自愈生成 pnpm-lock.yaml（修复前此处 ERR_PNPM_NO_LOCKFILE 失败）',
    '非 ERR_PNPM_NO_LOCKFILE 失败不自愈（错误如实传播）',
}

REQUIRED['userapp_devbuild_no_lockfile_heal_pnpm_install'] = {
    'create-workspace（ensure 开发容器）',
    'init 模板 zip（manifests + dist fixture 直投源码目录）',
    'dev/start 受理（task_id）',
    '无 lockfile dev/start completed（frozen 失败→pnpm install→重试成功）',
    'devbuild 自愈生成 pnpm-lock.yaml（修复前此处 ERR_PNPM_NO_LOCKFILE 失败）',
    '非 ERR_PNPM_NO_LOCKFILE 失败不自愈（dev build failed 如实传播）',
    'dev/stop → Stopped',
}

REQUIRED['userapp_devbuild_no_lockfile_pnpm_install'] = {
    'create-workspace（ensure 开发容器）',
    'init 模板 zip（manifests + dist fixture 直投源码目录）',
    'dev/start 受理（task_id）',
    '无 lockfile dev/start completed（--no-frozen-lockfile 安装成功）',
    'devbuild 生成 pnpm-lock.yaml（修复前此处 ERR_PNPM_NO_LOCKFILE 失败）',
    'dev/list → pid>0（devrun 存活）',
    'devrun 服务内容经代理可达（node server.js）',
    '事故反例 fixture 写入（frozen + 过期 lockfile）',
    'frozen + 过期 lockfile → 任务 failed（错误如实传播）',
    'dev/stop → Stopped',
}

REQUIRED['lb_entry_rotation'] = {'跨入口上下文延续（CAP/BASE 关键词）'} | {
    f'turn{i} {step}' for i in range(4) for step in (
        '跨入口收到事件', 'seq 全 > 前轮（跨入口 seq 单源连续）', '完整执行（end_turn）',
    )
} | {f'turn{i} 无 turn{j} 逐字重放' for i in range(4) for j in range(i)}
REQUIRED['lb_cross_entry_cursor_reconnect'] = {
    '首段经入口 A 收到事件', '续传事件全 > 游标（无重复）', '跨入口续传符合轮次边界',
}
REQUIRED['lb_new_session_cross_entry'] = {
    f'轮{i} {step}' for i, keyword in enumerate(('分布式', '微服务', '负载均衡'))
    for step in ('新会话跨入口收到事件', f'内容正确（含 {keyword}）')
}
REQUIRED['lb_stop_resume_same_sid_cross_entry'] = {
    '停止前真实对话完整执行', '普通 Computer Stop 明确成功',
    '停止后原 SID 一次受理且无降级', '停止后跨入口 SSE 收到当前请求',
    '停止后原会话上下文保留', '停止后新轮完整且没有错误事件',
    '普通 Computer Stop 后原入口自动恢复',
    '本 case 计算资源受控停止',
}
REQUIRED['lb_pod_stop_then_chat_cross_entry'] = {
    'pod/stop 前真实对话完整执行',
    'pod/stop 后跨副本 chat 全部自动恢复（无 workload replaced 500）',
    'pod/stop case 计算资源受控停止',
} | {
    f'停止后第 {round} 轮{step}' for round in range(1, 6)
    for step in ('跨副本 chat 直接受理', '真实对话完整执行')
}

REQUIRED['docker_deletion_identity_contract'] |= {
    'Docker lifecycle process completed', 'Q01 real Docker test executed',
    'Q01 Docker replacement and volume identity proved',
}

# New userApp persistence contracts are required independently of Agent PG tests.
from storage_contract_cases import TURSO_TARGETS, PG_EXTRA_TARGETS
REQUIRED['pg_storage_lifecycle_contract'].add('PG userApp transactions and restart')
REQUIRED['pg_storage_lifecycle_contract'].update(PG_EXTRA_TARGETS)
REQUIRED['turso_storage_lifecycle_contract'] = {
    'Turso contract process completed', 'Turso frozen cases present',
    *('Turso ' + case for case in TURSO_TARGETS),
}

REQUIRED['turso_compose_recreation_contract'] = {'Turso contract process completed'} | {
    f'Turso Compose {index} {step}' for index in range(3) for step in (
        'configuration', 'first-open convergence', 'one builder identity', 'HTTP persisted', 'recreated identity', 'invalid startup rejected', 'owned cleanup',
    )
}

from concurrency_contract import CASES as CONCURRENCY_CASES
REQUIRED['userapp_concurrency_component_contract'] = {'Concurrency contract process completed'} | {
    'Concurrency ' + case for cases in CONCURRENCY_CASES.values() for case in cases
}

REQUIRED['native_terminal_release_crash_contract'] = {
    'Native contract process completed', 'Native terminal committed before release',
    'Native worker terminated by SIGKILL', 'Native terminal retry not executed again',
    'Native unreceipted marker not reclaimed', 'Native owned process cleanup',
}

REQUIRED['docker_runtime_crash_recovery_contract'] = {'Docker crash contract process completed'} | {
    'Docker ' + mode + ' ' + step for mode in ('before_create', 'after_start') for step in (
        'exact barrier established', 'SIGKILL observed', 'restart retains original outcome without replay', 'owned cleanup',
    )
}
REQUIRED['docker_runtime_crash_recovery_contract'].add(
    'Docker after_start normal ensure restores one usable builder and retains original receipt')

REQUIRED['userapp_compute_stopped_failure_recovery_contract'] = {
    'compute failure contract process completed',
    'compute failure contract reports full success',
    'compute failure frozen inputs verified',
    'compute failure isolated controller and real builder prepared',
    'compute failure original source serves HTTP',
    'compute failure exact Stopped phase fault observed',
    'compute failure diagnostic belongs to original operation',
    'compute failure stop acknowledged without any start dispatch',
    'compute failure revoked fault resumes original operation',
    'compute failure one builder retains original data mounts',
    'compute failure corrected source rebuild serves HTTP',
    'compute failure source stayed frozen',
    'compute failure owned cleanup retains volumes',
}

REQUIRED['computer_owner_conflict_contract'] = {
    'owner contract process completed', 'owner contract required steps complete',
    'owner contract reports full success', 'owner cleanup confirms retained data',
    'owner original ensure registered captured compute',
    'owner default English chat typed409 preserves A',
    'owner default English ensure typed409 preserves A',
    'owner explicit Chinese chat typed409 preserves A',
    'owner explicit Chinese ensure typed409 preserves A',
    'owner original project reensure preserves A',
    'owner four trace owner proof without Chat dispatch',
    'owner own compute cleanup retains data',
    'owner preexisting resources preserved',
}

REQUIRED['userapp_compute_stop_timeout_recovery_contract'] = {
    'compute failure contract process completed', 'compute failure contract reports full success',
    'compute stop timeout corrected source rebuild serves HTTP',
    'compute stop timeout durable checkpoint retains original physical intent',
    'compute stop timeout expired reply preserves original recovery diagnostic',
    'compute stop timeout frozen inputs verified',
    'compute stop timeout isolated controller and real builder prepared',
    'compute stop timeout one builder retains original data mounts',
    'compute stop timeout original operation remains Stopping while reply unknown',
    'compute stop timeout original source serves HTTP',
    'compute stop timeout owned cleanup retains volumes',
    'compute stop timeout real Stop completed before held reply',
    'compute stop timeout released reply resumes original operation',
    'compute stop timeout source stayed frozen',
    'compute stop timeout unknown period has no Start or Create',
}

REQUIRED['userapp_compute_late_stop_cid_absence_recovery_contract'] = {
    'compute failure contract process completed',
    'compute failure contract reports full success',
    'compute stop timeout corrected source rebuild serves HTTP',
    'compute stop timeout delayed original Stop misses only the old CID',
    'compute stop timeout durable checkpoint retains original physical intent',
    'compute stop timeout expired original request preserves original recovery diagnostic',
    'compute stop timeout frozen inputs verified',
    'compute stop timeout isolated controller and real builder prepared',
    'compute stop timeout one builder retains original data mounts',
    'compute stop timeout original Stop request held before upstream',
    'compute stop timeout original operation remains Stopping while reply unknown',
    'compute stop timeout original source serves HTTP',
    'compute stop timeout owned cleanup retains volumes',
    'compute stop timeout released reply resumes original operation',
    'compute stop timeout source stayed frozen',
    'compute stop timeout unknown period has no Start or Create',
}

REQUIRED['userapp_dev_idle_recycle_owner_recovery'].update({
    'dev business proxy reaches original source before idle',
    'first recycle: explicit Start restores one owner and proxy HTTP',
    'first recycle: first business proxy request has no preparatory control',
    'first recycle: first business proxy request recreated one builder',
    'first recycle: first business proxy response matches dev builder-only contract',
})

REQUIRED['userapp_dev_app_proxy_lazy_start'].update({
    'lazy recreation removes only captured builder',
    'lazy recreation records same-lifecycle replacement',
})


REQUIRED['docker_runtime_sigterm_drain_contract'] = {
    'Docker SIGTERM contract process completed',
    'Frozen master binary identity',
    'Existing HTTP connection permits keep-alive before shutdown',
    'Durable Running original operation held before remote create',
    'Late request identifier is valid and initially absent',
    'Process handled real SIGTERM',
    'Old keep-alive cannot admit new UserApp operation',
    'Shutdown waits for accepted operation before store close',
    'Store drain and graceful process exit confirmed',
    'Offline same-engine observer acquires released store lock',
    'Original protection persisted before any restart recovery',
    'Offline snapshot has no rejected application identity',
    'Restart retains original uncertain identity and protection',
    'Rejected keep-alive left no durable application identity or operations',
    'No physical create or replay after signal',
    'Owned SIGTERM fixture cleanup',
}


REQUIRED['host_agent_lifecycle_no_llm'] = {
    'host_pod_ensure_created',
    'host_container_ports_published',
    'host_ensure_idempotent_reuse',
    'host_owned_cleanup_reclaims_container',
}

# Sandboxes on old image tags are reconciled onto new ones by a recreated isolated rcoder.
REQUIRED['sandbox_image_reconcile_contract'] = {
    'Reconcile contract process completed',
    'build receipt matches the frozen source',
    'isolated rcoder image binary matches the receipt',
    'old and new image tags resolve to the same image IDs',
    'isolated rcoder healthy on the previous configuration',
    'computer agent 0 created', 'computer agent 1 created', 'web agent created',
    'userapp builder created', 'userapp production instance created',
    'every sandbox runs on the previous image',
    'marker files are visible inside every sandbox through its data mounts',
    'dry run before the upgrade reports every sandbox current',
    'isolated rcoder healthy on the new configuration',
    'dry run after the upgrade reports every sandbox stale and idle',
    'the in-memory record of the previous rcoder process is gone',
    'execution is accepted with an operation id',
    'execution succeeds and reports every sandbox restarted',
    'no sandbox is left with a second container',
    'marker files survived every restart',
    'dry run after the reconcile reports every sandbox current',
    'every agent answers its task-state query after the restart',
    'userapp sandboxes are running with no operation in flight after their restarts',
    'limit restarts one named sandbox and leaves the other pending',
    'a later run reconciles the sandbox the limit left pending and nothing already current',
    'every sandbox is back on the configured image',
    'owned cleanup',
} | {
    label + ' is a new container on the new image over the same data mounts'
    for label in ('computer agent 0', 'computer agent 1', 'web agent', 'userapp builder',
                  'userapp production instance')
}


REQUIRED['host_agent_direct_lifecycle_no_llm'] = {
    'host_direct_pod_ensure_created',
    'host_direct_no_published_ports',
    'host_direct_container_ip_dial',
    'host_direct_ensure_idempotent_reuse',
    'host_direct_owned_cleanup_reclaims_container',
}


REQUIRED['host_k8s_agent_lifecycle_no_llm'] = {
    'host K8s explicit namespace',
    'host_k8s_pod_ensure_created',
    'host_k8s_service_nodeport_assigned',
    'host_k8s_nodeport_reachable',
    'host_k8s_ensure_idempotent_reuse',
    'host_k8s_owned_cleanup_reclaims',
}

USERAPP_COMPUTE = {
    'userapp workspace created',
    'userapp lifecycle identified',
    'userapp physical workspace marked',
    'userapp dev stop completed',
    'userapp compute stopped with storage retained',
    'stopped dev readiness is read-only',
    'readiness did not wake stopped compute',
    'userapp dev restart completed',
    'userapp workspace and address survived restart',
    'userapp lifecycle unchanged',
    'userapp owned resources purged',
}
REQUIRED['userapp_dev_compute_shared_contract'] = USERAPP_COMPUTE | {
    'userapp builder ownership recorded',
}
REQUIRED['host_userapp_dev_compute_no_llm'] = USERAPP_COMPUTE | {
    'userapp builder ownership recorded',
}
REQUIRED['host_k8s_userapp_dev_compute_no_llm'] = USERAPP_COMPUTE | {
    'host K8s explicit namespace',
    'host K8s RCoder reachable',
    'userapp K8s test resources absent after purge',
}

AUTO_RELOAD_SESSION_IDENTITY = {
    f'new_project_{index} {step}' for index in range(3) for step in (
        'project identity', 'real session', 'no fictional reload',
        'independent session', 'real response', 'complete turn',
    )
} | {
    f'{phase} {step}' for phase in ('resume_real', 'legacy_client_hint') for step in (
        'retains real session', 'actual reload', 'real response', 'complete turn',
    )
}
for _backend in ('anthropic', 'openai'):
    REQUIRED[f'auto_reload_session_identity_{_backend}'] = AUTO_RELOAD_SESSION_IDENTITY.copy()

from devcomputer_protocol_contract import STEPS as DEVCOMPUTER_PROTOCOL_STEPS

REQUIRED['devcomputer_main_protocol_contract'] = DEVCOMPUTER_PROTOCOL_STEPS | {
    'devcomputer protocol child completed', 'devcomputer original result explicit',
}

REQUIRED['devcomputer_main_real_model_smoke'] = {
    'devcomputer real model omits explicit reload', 'devcomputer direct real model accepted',
    'devcomputer direct real model actual SID', 'devcomputer direct real model exact terminal',
    'devcomputer direct real model unique marker', 'devcomputer direct real model sequenced events',
}
