# 严格 userApp 回归入口

整体入口、分组、验收与清理逻辑见 [测试逻辑与验收流程](../architecture.md)；本页维护场景命令和前置条件。

owner 丢失的容器内专项回归使用 `owner_recovery.py`，入口与验收边界见 [UserApp 指南](../../docs/concepts/userapp.md)。它不替代下列完整 Compose/K8s 套件。

Source 凭据恢复专项使用 `make test-e2e-source-credential-recovery`，先串行构建当前 Linux app-cli/file-server-proxy 并绑定源码、二进制 SHA256，再验证内部真实 PostgreSQL 输入的 0600 持久化、对外 HTTP/SSE 裁剪、同卷新 owner 无继承 PG 环境时的真实 TCP 登录与自动业务恢复、旧脱敏记录无永久 hold、新 Source 版本、错误当前凭据失败日志、Stop/Start 和迁移去重。密码只在私有容器内比较，公开报告保存身份、权限和布尔结果；只清理自己创建的容器、保留工作卷。缺工具、源码漂移、业务失败或缺断言均为失败。报告默认为 `tests-e2e/reports/source-credential-recovery-*.json`，不代表 RCoder/Java 或远端 K8s 验收。

`make test-e2e-app-cli-recovery` 的 H 段按应用迁移告警策略 v2 验证：当前真实 identity 的 false/corrupt 回执允许新请求实际执行，旧无关字节保留；真实 migrate exit 1 的完整输出进入原任务 SSE，原操作成功且业务 HTTP 可用，迁移回执仍 false；原生 Stop 继续核对原请求、物理清理和锁；修正脚本后由真实执行确认并恢复去重。此段不手工翻 true，不改变平台 DBAdmin 未知结果保护，也不代替独立的真实 300 秒迁移超时验收。历史报告仍记录其原版本语义。

## UserApp 核心场景聚焦回归

这些场景均无 LLM，已加入固定套件、报告身份与必测步骤登记。可以分别运行，不必每次执行完整 E2E：

```bash
# 账号归属冲突：默认英文/显式中文，HTTP409、reason、trace与未派发Chat的正面日志证据。
RCODER_URL=http://127.0.0.1:8090 \
E2E_OWNER_CONTROLLER_ID='<captured-full-Compose-controller-ID>' \
  CARGO_BUILD_JOBS=2 make test-e2e-compose E2E_SUITE=compose_lifecycle \
  E2E_FILTER=computer_owner_conflict_contract

# 原平台闲置回收 → 同卷重建 → 编译/HTTP → Stop/再Start，含准确 owner 强杀。
CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_dev E2E_FILTER=userapp_dev_idle_recycle_owner_recovery

# Rust RCoder冷部署A/热部署B/容器Restart/readiness操作身份与数据保留。
E2E_PROD_BUILD_RECEIPT=/absolute/frozen-paired-build.json \
  CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_faults E2E_FILTER=userapp_prod_readiness_contract

# 真实激活后、worker 尚未健康时 Stop → StartupFailed 原记录保留 → 新 Start 恢复。
E2E_PROD_BUILD_RECEIPT=/absolute/frozen-paired-build.json \
  CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_faults E2E_FILTER=userapp_prod_startup_failed_restore_contract

# 实际模板脚本+真实pip：连续构建、平台停容器后原卷重建、缓存与两层ZIP。
E2E_TEMPLATE_SOURCE_DIR=/absolute/frozen-userapp-workspace-template \
  CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_build_rules E2E_FILTER=userapp_python_dependency_cache_survives_builder_recycle
```

两个 prod 定向场景都需要同一冻结源码的 Main/Runtime 配对镜像及实际二进制回执；
controller/builder 的 CI 回执不能代替 Runtime 前置。新恢复场景自行创建隔离主控与随机应用，
用真实 worker HTTP 503 和原操作/PID 作启动屏障；未自然观察到 `StartupFailed` 就失败，
不篡改 journal、不把第一次已激活宣称为已健康，也不会自动重放未知写请求。

`computer_owner_conflict_contract` 显式使用该 HTTP 地址及 `E2E_OWNER_CONTROLLER_ID`，
不猜测日常容器名。它通过原 ensure/chat/stop API 操作两个本轮随机账号，使用 Docker
只读观察原控制器和计算实例。默认请求确实不发送 `Accept-Language`；两条拒绝路径均
须返回英文，显式 `zh-CN` 则返回中文。九个固定步骤还要求明确的 409/reason/stage、
`retryable=false`、实际 trace ID、原账号仍复用原实例，以及四条 trace 对应的归属冲突
日志和无 Chat 派发证据。它不调用真实模型、不修改 Java，也不声称所有准备 RPC 均为零。
`owner-conflict-contract/ownership.json` 在首次 POST 前原子保存初始不存在证明、run/case、
随机账号、控制器 UID 和基线；中断清理仅沿原 API 停止本 case 的计算资源，保留数据。
控制器换代、基线 UID 冲突或请求结果仍未知均不能被空列表转换为清理成功。

闲置回收用例的首请求现先访问真正的开发业务代理，不先调用 Stop/Start/ensure。
开发代理的产品契约是恢复 builder 管理面，尚未显式启动的 Source 业务保持关闭；
随后原 Start API 才重新编译并提供 HTTP。固定五项首请求断言会同时检查上述顺序、
唯一 builder 和响应契约，不能把一次 502 当作生产应用已经自动恢复。生产代理的首流量
自动唤醒由下方 K8s 场景验证；二者的启动意图不同。

`userapp_compute_stopped_failure_recovery_contract` 使用 Python 3.11+、本轮冻结的
RCoder/builder 配对构建和独立 Compose 项目，验证真实 Docker Stop 已完成、原操作
持久化为 `stopped` 后的目标读取失败。仅本应用及生命周期的失败 GET 返回受控 500；
停止确认阶段的读取和全部成功响应仍来自真实 Docker。原错误必须进入原操作的
`recovery_required/stopped`，撤销故障后重试相同请求，必须沿原 operation 恢复，
保留工作区数据并重新编译当前源码、检查实际 HTTP 内容。它不声称覆盖 Docker
`starting` 前的存储校验或私有 lease/checkpoint 的完整存储契约。

```bash
E2E_COMPUTE_BUILD_RECEIPT=/absolute/frozen-compute-build.json \
  CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_faults \
  E2E_FILTER=userapp_compute_stopped_failure_recovery_contract

# 真实Docker Stop已经执行，延迟其回复至原客户端超时；保留原操作再恢复。
E2E_COMPUTE_BUILD_RECEIPT=/absolute/frozen-compute-build-with-observer.json \
  CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_faults \
  E2E_FILTER=userapp_compute_stop_timeout_recovery_contract
```

构建回执为 `version:1`，`source` 采用下方 `source_identity` 的
`origin_head/worktree_sha256`；`rcoder` 包含 `image_id/binary_sha256`，`builder`
包含 `image_id/agent_runner_sha256/app_cli_sha256`。镜像须为不可变 ID，哈希须由本轮
真实构建阶段生成，运行中逐项核验。不能给旧镜像现算摘要冒充本轮构建。该入口不构建
镜像、不修改日常服务；仅清理本轮捕获的计算资源，保留独立 Turso 命名卷、工作区与
`compute-failure-contract/` 下的私有报告。

`userapp_compute_stop_timeout_recovery_contract` 使用同一隔离 fixture，但显式固定
`stop_reply_timeout`，不会把旧的 Stopped 后读取故障算作本场景通过。真实 Docker 已确认
停止之后，故障代理只延迟该次 Stop 回复；120 秒客户端预算不变。未知期间不得出现
Start/Create，原 operation 必须保留 Stopping/恢复诊断；释放回复后沿同一身份继续，
重新构建当前源码并验证 HTTP、单实例及原卷数据。构建回执额外要求
`rcoder.observer_sha256`，对应同一冻结源码构建的正式 `userapp-db-observer`；
`compute_checkpoint_snapshot.py` 只在原控制器确认停止后，以同一存储引擎只读观察
原命名卷的具体操作/checkpoint/lease。缺回执、observer 二进制不匹配、控制器仍运行、
checkpoint 身份不一致或未知写入被误重放都必须失败，不能降为日志关键词检查。

该场景的 Rust 严格入口从 `shared_types::APP_ENTRY_PORT` 向工具传入
`E2E_COMPUTE_APP_ENTRY_PORT`，避免 Python 重复维护业务入口端口；它不是产品端口配置。
缺少或无效的入口契约会在 Docker 操作前失败。源码文件编辑属于提交前的 fixture 准备；
准备完成后，构建、Stopped 后读取故障和恢复阶段分别保留180、120、180秒总预算；
Stop 回复超时模式的观察预算为210秒，以覆盖未改变的120秒客户端超时，从各自的
POST开始，覆盖状态轮询、退避；构建还包含实际HTTP和构建计数读取。未知状态和迟到
成功均明确失败。PG前置仍有独立180秒预算。

故障配置由单一 writer 分两次发布到不同文件：固定目标身份和原 operation 身份各只写
一次，避免 Docker Desktop bind 读到重写 JSON 的不一致内容。等待 operation 发布仍
使用原15秒预算；损坏 JSON 直接失败，撤销故障只删除目标 arm 文件。

prod 用例先核验构建输入，随后自动创建本 case 的私有 Compose RCoder/Turso、工作目录、loopback 端口，结束与中断后均按捕获身份清计算，保留数据。构建阶段生成的 `E2E_PROD_BUILD_RECEIPT` 格式如下；不能在验收时给任意旧镜像现算哈希冒充本轮构建：

```json
{
  "version": 1,
  "source": {"origin_head": "本次源码提交", "worktree_sha256": "本次冻结输入内容摘要"},
  "rcoder": {"image_id": "sha256:不可变镜像ID", "binary_sha256": "镜像内/app/bin/rcoder的构建摘要"},
  "runtime": {"image_id": "sha256:不可变镜像ID", "app_cli_sha256": "镜像内app-cli的构建摘要"}
}
```

源码摘要使用 `prod_readiness_contract.source_identity`，与严格启动器的冻结清单口径一致，支持 `E2E_SOURCE_ROOT`、`E2E_INPUT_MANIFEST`、`E2E_ORIGIN_HEAD`。构建后固定镜像及二进制摘要，运行时逐一核验。前置缺失或来源不匹配立即失败。

Python用例冻结真实模板脚本并记录模板版本、提交及文件摘要；用有效的小 wheel 和本 run 的 Docker HTTP索引执行真实pip，比较索引请求、deps库存、stamp、mtime与解释器。全链缺数据、缓存重新下载或ZIP夹带缓存都不能通过。模板源仍需显式准备；工具单测不等于组合链已验收。

### 显式 CephFS 跨节点 owner 互斥

该实验只在获准的个人集群执行，独立于默认 Compose 套件，不会被普通 `make test-e2e` 触发：

```bash
K8S_LOCK_CONTEXT='<个人context>' \
K8S_LOCK_NODE_A='<Ready节点A>' K8S_LOCK_NODE_B='<不同Ready节点B>' \
K8S_LOCK_IMAGE='<单平台镜像@sha256:摘要>' \
K8S_LOCK_BUILD_RECEIPT=/absolute/app-cli-lock-build.json \
  make test-e2e-app-cli-cephfs-lock
```

回执字段为 `schema_version:1`、`image`（上述digest引用）、`app_cli_sha256`、`source_commit`、`source_digest`。镜像必须包含本次编译的app-cli、Python3.9+；节点内核支持pidfd，测试凭据有读取PVC/PV权限。每个Pod实际镜像、app-cli摘要、实际节点与CSI类型都核验。

`source_commit/source_digest` 使用与上方prod构建receipt相同的 `origin_head/worktree_sha256` 口径；首次访问集群前匹配当前冻结源码，结束清理后再次核验未漂移。旧镜像配套旧回执不能冒充当前源码；可通过 `E2E_SOURCE_ROOT` 指向构建时冻结的目录。

验收要求首owner持锁且实例不变、竞争节点没有独立管理监听，准确终止首holder后新实例接续并保留哨兵。只按捕获Pod UID/resourceVersion清计算，namespace及所有PVC保留；`--cleanup-volume` 明确拒绝。`test-e2e-app-cli-k8s-lock` 还包含RBD与同Pod容器重启，额外提供首节点免密SSH映射 `K8S_LOCK_NODE_SSH=node=host:user`。

**仍需后续新增的断言**：prod旧容器仍Running时的可控Restart屏障、迟到Ready在真实观察链被丢弃，以及K8s RCoder原入口的编译/HTTP组合链。当前case的代码和工具自测不能替代最终配对镜像、真实Compose或CephFS集群执行结果。

### 沙箱镜像追平（Docker Compose）

`sandbox_image_reconcile_contract` 验证 `/computer/pod/restart-all` 在 Docker Compose 部署下的真实行为，不用模型、不用构建工具链、不碰日常 Compose 服务。它已登记在 `userapp` 组，单独运行：

```bash
# 1. 从当前源码编译 Linux rcoder（容器内，同 make dev-hot 的脚本），冻结成镜像并写构建回执。
#    与 make dev-hot 共用 cargo 缓存卷，两者不要同时跑。
make test-e2e-reconcile-build RECONCILE_CACHE_VOLUMES=1

# 2. 严格启动器跑这一条场景。
make test-e2e-reconcile
```

前置：本机有 `dev-master-rcoder`、`dev-rcoder-agent-runner`、`dev-app-runtime` 三个本地镜像（可用 `E2E_RECONCILE_WEB_IMAGE`、`E2E_RECONCILE_AGENT_IMAGE`、`E2E_RECONCILE_RUNTIME_IMAGE` 指定别的）。`E2E_RECONCILE_BUILD_RECEIPT` 默认指向 `tests-e2e/reports/reconcile-build/receipt.json`；没有回执时也接受 `E2E_TURSO_RUNTIME_IMAGE` 加 `E2E_TURSO_BINARY_SHA256`，但那只选中一个镜像，不证明它来自当前源码。回执里的源码摘要必须和启动器的冻结名单一致：构建之后源码再有改动，要重新构建回执。

场景做什么：

- 起一个私有的 rcoder（随机项目名、loopback 端口、本轮专属的数据和工作目录、两层自动回收关闭、创建保护期 1 秒）。
- 用公开接口建四个沙箱：两个 computer agent、一个 web agent、一个 userapp-builder、一个 UserApp 生产实例（空 Start 的基础运行时容器）。镜像都用本轮专属的"旧"标签。
- 在每个沙箱的数据挂载里写一个标记文件，经容器内的挂载读回来。
- 改配置：镜像换成指向同一个 image ID 的"新"标签，重建 rcoder。这就是一次升级留下的现场：沙箱在旧引用上，rcoder 是个注册表为空的新进程。
- 演练：升级前全部 `current`；升级后全部 `stale` 且 `idle`；上一个进程的演练记录查不到（内存后端随进程消失）。
- 执行：五项全部 `restarted`。逐个核对是新容器、新镜像、数据挂载逐项不变、没有第二个容器、标记文件还在；再演练一次全部 `current`，并用 `only_drifted=false` 的只演练确认每个 agent 重启后都应答任务状态查询。
- 再制造一次便宜的落后（只有 agent 镜像回到旧标签）：`limit=1` 加点名只追平一个，另一个待处理，其余 `skip_not_selected`，操作 `incomplete`；不带参数再跑一次把剩下的追平。
- 结束和中断后都经这个隔离 rcoder 的接口停沙箱、删应用，再 `compose down`；清不掉的只按本轮标识移除容器，保留数据和证据。

每次 `restart-all` 调用都点名本轮的标识：隔离的 rcoder 和机器上别的东西共用一个 Docker daemon。

## 真实 agent 项目适配（独立容器）

`userapp_project_repair.py` 默认运行两个原始项目：`code/` 下的完整旧工程，以及未配置平台 manifest 的 Node HTTP/shared monorepo。使用镜像已有的 OpenCode CLI（可为 `nuwaxcode`），注入当前模板系统提示词及两份完整技能，让真实模型自行适配；不借用共享 RCoder 服务，也不预先替 agent 写适配结果。

```bash
python3 tests-e2e/tools/userapp_project_repair.py \
  --app-cli tests-e2e/reports/_bin/app-cli-linux \
  --file-server-proxy tests-e2e/reports/_bin/file-server-proxy-linux \
  --template-root ../userapp-workspace-template \
  --report /private/tmp/userapp-project-repair.json
```

输入必须是本轮 Linux ELF 二进制，并与 `--image` 的架构匹配；默认镜像 `dev-rcoder-agent-runner:latest` 会先解析成不可变 image ID。两个副本各有独立 app_id、容器和持久卷，容器使用 builtin 引擎；无数据库 fixture 不要求 PG。可分别用 `--case misplaced-nested`、`--case imported-source` 和不同 `--report` 并行执行。默认每 case 的 agent 总预算 900 秒、构建/运行阶段预算 180 秒，可用对应参数调整。

真实执行会调用 LLM。配置只从 `--env-file`（默认仓库 `.env.local`）读取 `LLM_API_KEY`、`LLM_BASE_URL`、`LLM_MODEL`，采用 OpenAI-compatible provider；key/完整 endpoint 不打印、不进入 Docker argv 或持久卷。`OPENCODE_CONFIG_CONTENT` 经 docker exec stdin 传入子进程环境，CLI 的 HOME/XDG 位于容器 tmpfs。报告保存脱敏工具轨迹、prompt/技能/二进制哈希、文件 diff、原根 validate JSON、实际构建、任务 GET/SSE、逐服务启动成功日志以及 HTTP 业务断言。仅模型回答“已完成”、任务 completed 或端口存活均不能使测试通过。

首次可加 `--preflight-only`，只验证当前二进制、`--pure` 的提示词加载、完整技能、未适配 fixture 及其失败任务 GET/SSE，不发送 LLM 请求。此模式即使退出 0，也明确记录 `preflight_only=true`、`ai_executed=false`、`success=false`，不能当作真实 agent 验收。

JSON/JSONL 先按结构脱敏再序列化，普通日志和 diff 使用文本脱敏。技能/源码阅读需要实际返回正文，bash 读取还要求 exit=0；不能用文件名出现在命令或最终回答中替代读取证据。Stop 后保存容器内 socket 的确切 errno，仅 ECONNREFUSED 证明业务入口关闭；Docker exec/观测错误不算关闭，同时核验容器仍运行、原管理实例仍在且 desired=stopped。

所有结果必须满足固定必测项；失败、超时、缺配置或不完整轨迹均非通过。结束时按捕获的容器 ID 和本次 run 标签移除自有容器，保留卷、源码及报告；不清其他服务，不删 owner 状态或锁，不伪造模型输出。此脚本覆盖 agent → 本轮 file-server/app-cli 的容器内链路，不替代 RCoder/Java 转发、K8s 或完整部署验收。

`make test-e2e` 运行基础、dev、build-rules、Docker 热部署故障与完整制品部署链。
`make test-e2e-compose` 保留共享 chat/SSE 场景并补齐 build-rules。

选择套件：`make test-e2e E2E_SUITE=compose_userapp_faults`。
选择场景：`make test-e2e E2E_FILTER=userapp_hot_deployment_builtin_contract`。
场景清单（含每场景最近一次 verdict 与耗时）：`make test-e2e-list`。
三份登记一致性秒级校验（写完登记立即验证，不必等整轮跑红）：`make test-e2e-check`。
报告目录修剪（默认 dry-run；`APPLY=1 DAYS=3 KEEP=30` 可调）：`make test-e2e-prune`；
`APPLY=1 DEDUPE=1` 时额外把各 run 的冻结二进制副本收敛为 `_bin/` 内容寻址硬链接。
选择未命中、必要环境缺失、skip、aborted、缺报告、硬断言失败均返回非零。
基础设施用例不要求 LLM key；真实 chat 场景仍需有效模型配置。

每次调用使用唯一 run ID，报告固定写入 `tests-e2e/reports/<run-id>/`。
`manifest.json` 保存计划，`summary.json` 聚合实际结果；每个 libtest 场景独立进程与目录。
每个 result 含 `duration_s`（场景墙钟耗时），summary 另含 `total_duration_s` 与
`slowest_cases` top-N——迭代定位慢场景直接读 summary，不必翻 jsonl 时间戳。
源码指纹覆盖 tracked 和未忽略的 untracked 文件内容；镜像记录不包含容器环境变量。
冻结测试二进制按内容寻址存 `reports/_bin/<sha256>/`，run 目录内为硬链接——
`test_binary_sha256` 仍是实际执行二进制的内容指纹，同源码复跑不再重复占空间
（历史各轮源码不同则二进制唯一，磁盘回收靠 `make test-e2e-prune` 按龄修剪）。
独立执行 `cargo test --workspace` 仍采用环境门控，不代表严格 E2E 验收通过。

`hot_contract.py` 使用真实本地 Docker 镜像 `dev-app-runtime:latest`，启动本次 run 标签限定的容器。
A/B 制品由本机 HTTP 服务器提供；受控阻塞制造并发窗口，断言操作 ID、manifest ID、实际响应、容器 ID。
冷启动通过 env 下发 A 的独立操作与代次；热部署 B 后重启同一容器，必须保留 B 的操作、制品与真实响应，不能被不可变的 A 启动 env 覆盖。成功断言同时要求协议 4、匹配的操作/请求/制品/代次及已持久化的部署成功状态。
准备失败保持 A；切换后失败保持失败，测试通过显式重新部署 A 完成手动回滚，不要求自动恢复旧版本。
故障覆盖 404、截断、SHA、坏 ZIP、缺 lock、读取空闲超时及不安全链接。
故障 fixture 显式把已有下载重试预算设为 8 秒，原产品默认 180 秒和外层 90 秒观察预算保持不变；慢 B 路由先实际返回两次 503，再返回 200，仍需证明原操作完成且准备期间 A 可用。worker 场景的 Source 启动提供真实 workspace/project manifests，使用当前编译器分配的端口，不把历史 release.lock 当成源码输入。
按用户要求，app-cli 不再设置下载／解压容量及条目限额；B 制品超过测试中保留的旧 APP_DEPLOY_MAX_* 配置，必须成功部署。路径和符号链接安全检查仍保留。
它不调用或替代 AI，不能作为真实 LLM 测试证据。

完整制品部署和 scope 隔离场景还验证 purge：旧流量不得重建已删除的四个目录或运行容器；随后使用新 URL 显式部署已校验的同一 ZIP，必须出现单个新实例、真实 HTTP 和可写的新数据，再次 purge 后也不能被旧流量复活。临时制品服务只提供该 ZIP 的随机路径，使用完即关闭；macOS/Windows 默认经 `host.docker.internal` 访问，Linux 隔离运行从 `E2E_OWNER_CONTROLLER_ID` 的 Docker 网络取得宿主网关。其他网络布局可显式设置容器能访问的 `E2E_ARTIFACT_HOST`，不需要开放固定公网端口。

Docker crash 场景按原 operation ID 查询历史，不用 `operations/current` 代替终态记录。创建前的未知写继续保持保护；实际启动后的围栏若已由同一物理实例证据收束为 Failed，必须保存停机同引擎 checkpoint、原诊断及 CID，再通过正常 ensure 验证数据、单实例和文件功能，原失败回执不得改写。

运行前必须先构建 builder/runtime，并确认 Compose 的 `RCODER_RUNTIME_IMAGE_DIGEST=dev-app-runtime:latest`。
生产集群与远程开发集群不属于默认入口；K8s API 契约测试使用本机适配器。
运行、恢复及错误处理契约见 [UserApp 指南](../../docs/concepts/userapp.md) 与 [运行时错误契约](../../docs/runtime-error-contract.md)。实际结果以本轮生成的报告和必测断言为准。

`contracts.py` 固定热部署与完整链的必需断言名：早退后写 pass 也会因缺步骤失败。
`suite_cases.json` 独立固定每个测试套件的场景成员，并核对断言与报告身份登记。新增场景须同步三份登记；完整套件中删除既有测试会失败，不能通过动态发现缩减必测集合。显式 `E2E_FILTER` 只要求匹配的已登记子集，整体未命中仍失败。
取消/超时会结束本次测试进程组，尚未完成的计划场景记为 aborted。
清理记录位于各 case 的 `resources/`；只处理随机 case 名称空间及创建响应登记的不可变容器 ID。
已有容器不因名称前缀相似而被删除。清理失败和诊断采集失败独立计入结果。

完整部署前会探测实际镜像的 Python SOABI、架构和 Java 版本，拒绝旧 builder 基础镜像与 runtime 配对。构建可通过 `AGENT_BASE_IMAGE` 指定本地已验证的基础镜像；也可先运行 `make docker-build-agent-base` 重建默认基础镜像。用 `python3 docker/verify-userapp-toolchains.py --builder <image> --runtime <image>` 单独检查，输出包含不可变镜像 ID。

完整部署套件可通过 `E2E_BUILDER_IMAGE`、`E2E_RUNTIME_IMAGE` 选择独立构建的
builder/runtime；前置探测与工具链检查使用相同输入，不必覆盖共享的 dev 镜像标签。
Turso/crash 用例仍支持原有 `E2E_TURSO_RUNTIME_IMAGE` 与
`E2E_TURSO_BINARY_SHA256` 输入；显式 builder 同样用于其私有运行配置。
若额外提供上方计算构建回执 `E2E_COMPUTE_BUILD_RECEIPT`，会核对当前源码及
controller/builder 身份；若提供 `E2E_PROD_BUILD_RECEIPT`，会核对 runtime 身份。
缺少这些可选回执时不宣称来源已被回执验证，原有用例自己的镜像与真实二进制核验继续执行。

## 显式真实 K8s userApp 验收

用户授权个人测试集群后，可运行不依赖 Docker/LLM 的专用入口：

```bash
make test-e2e-k8s-userapp \
  TEST_K8S_SSH=your-cluster-alias \
  TEST_K8S_NAMESPACE=nuwax-k8s-test \
  TEST_K8S_WORKLOAD_KIND=statefulset \
  TEST_K8S_DEPLOYMENT=nuwax-k8s-test-rcoder \
  TEST_K8S_CONTEXT=your-context \
  TEST_K8S_KUBE_SERVER=https://cluster-api.example.com:6443 \
  RCODER_URL=http://node.example.com:30295 \
  E2E_PINGORA_URL=http://gateway.example.com:8089
```

目标限于 `nuwax-k8s-test` 或带匹配环境归属标签的独立 `rcoder-e2e-*` namespace；后者还需
`TEST_K8S_ENVIRONMENT_ID`。`TEST_K8S_INTERNAL_URL` 可覆盖制品下载使用的集群内 RCoder
地址；自建命名空间应显式填写其 Service 地址。API server 参数保留 TLS 校验，留空则
沿用远端 kubeconfig。namespace、workload kind/name、context 均可配置，入口地址仍须
属于实际节点。通过 SSH 转发直连不同 rcoder Pod；构建真实 A/B 静态制品，验证任务/SSE、
冷部署、容器内热部署、失败保旧和清理。无需改动日常 Compose 配置。

该入口还有两个业务回归：Stop 确认零 Pod 后，经 SSH 固定到两个不同主服务副本的
代理端口各发一个 GET（端口由 `TEST_K8S_PROXY_PORT` 配置，默认 8088），不使用环境代理、
不跟随重定向、不重试，也不调用
start/ensure，要求首请求均得到 B、仅一个新 Pod、PVC UID 与文件/Git 数据保留；其后
显式 Start 不能再次换 Pod。这里使用受控 Stop，不能据此声称已覆盖集群实际闲置扫描器。
另一条在删除 L1、显式 recreate L2 后，真正使用 workspace、文件/Git、构建制品、部署
HTTP 及 compute stop/restart；旧 L1 控制请求必须被拒绝且 L2 资源不变，旧公开操作回执
不能被改写。原操作的 terminal lease 正常释放可以单调推进 revision，其他公开字段仍
须完全一致；报告保留原始 before/after。它不依赖模型。失败也通过原 prod/delete 与
delete/app API 收尾。其他应用新建 PVC 不会让本应用测试失败；原基线 PVC 的 UID/PV
绑定仍须保留。

L2 的 `recreate-after-ensure.json`、`recreate-after-business.json` 和
`recreate-before-cleanup.json` 保存精确新建资源身份；外层保护器若监视 PVC 删除，必须
核对本轮 app、lifecycle、managed-by、service family、名称和 UID 后才允许这些自有
UserApp PVC 的原 API 清理。基线卷、普通 Agent 卷或仅名称相似的卷没有删除例外。

独立验证 Delete/recreate 时，使用相同连接参数运行
`make test-e2e-k8s-userapp-recreate`，或向 Python 入口传 `--scenario recreate`。
它创建本轮随机应用，先验证 L1 workspace、跨副本文件/Git、真实构建制品和 HTTP、
compute Stop/Restart 及数据保留，再通过原 Delete/recreate API 建立 L2，执行上述
L2 完整业务、旧 L1 请求拒绝与操作历史保留检查。它不先执行 traffic wake、热部署锁
冲突或只读 RV 故障场景，也不调用模型。默认 `--scenario all` 的完整 81 项必测断言保持。

独立报告的 `scenario=recreate`，`report_identity.scenario=k8s_userapp_recreate`，
`backend=k8s`；`planned` 与 `required` 只列其固定必测集合。它的通过不能替代默认完整
场景通过；当前独立集合为 34 项。Delete/recreate 和 L2 业务属于正常测试阶段，失败记录在 `error`；finally
仅用原 API 安全清理本轮当前生命周期并核对基线，独立记录 `cleanup_error`，不会为了
收尾再次 recreate 或重跑失败业务。所有自有 UserApp PVC 清理沿上述身份规则；普通
Agent 卷与基线卷保留。

该入口独立生成 `reports/<run-id>/summary.json`、断言、请求、源码指纹和 K8s 镜像/UID 证据。所有必要断言必须通过；并发失败可记录后继续验证后续链路，但整体仍返回非零。它不覆盖原有 Agent/SSE LB、真实 AI 或七语言工具链全套场景。

集群配置与资源保护见 [Kubernetes 指南](../../docs/deployment/kubernetes.md)，运行与恢复规则见 [UserApp 指南](../../docs/concepts/userapp.md)。真实结果保存在本轮报告中；测试前必须已有用户对目标集群的明确授权。

## Turso Compose configuration contract

After implementation freezes, run `python3 tests-e2e/tools/turso_compose_contract.py docker/docker-compose.yml` and repeat for both build-agent-docker deployment Compose files. Repeat each with `--named-volume` and with `--data-directory /absolute/isolated/path` for the bind override. This command only resolves configuration, uses no Docker service mutation, and does not print the full interpolated environment. It does not prove Turso startup, migrations, image features or persistence across container recreation; those require the isolated runtime acceptance. Tool unit cases join the existing `test_*.py` discovery.

### userApp 持久化严格门禁

`make test-e2e` 的 `userapp` 组现在同时包含：

- `turso_storage_contract`：固定清单中的 Turso 组件契约，使用真实临时 Turso 数据库，验证事务、CAS、去重、生命周期和数据库重新打开。不会启动或重建日常 Compose。
- `pg_storage_faults`：ProjectStore 生命周期、重启/回源会话索引、跨副本同步、选主互斥，以及 UserApp 独立连接 CAS/锁等待/事务空闲超时、活动时间和 Preview 的真实 PG 契约；使用本轮独占的 PostgreSQL 17 Compose 项目。userApp 用例以 `--exact --include-ignored` 显式执行，不接受 ignored 或零用例。

可用 `E2E_SUITE=turso_storage_contract make test-e2e` 或 `E2E_SUITE=pg_storage_faults make test-e2e` 聚焦。两者均不要求 LLM key。入口冻结测试二进制、保存哈希及逐项输出；固定用例缺失、实际执行数不为 1、失败、中止或缺少报告均不通过。组件测试清单在 `storage_contract_cases.py`，外层必经断言在 `contracts.py`。

这些证据不能证明容器挂载或实际进程强杀恢复。三份 Compose 配置解析、运行中 `/app/data` 挂载、容器重建后 HTTP 查询和资源身份保留仍须单独验收；详见 [持久化回归映射](storage-acceptance.md)。

`turso_compose_runtime` 是单独的真实 Compose 重建验收，已纳入严格 userapp 组。它需要最终构建证据中的 `E2E_TURSO_BINARY_SHA256`（64 位小写 SHA-256）和可选 `E2E_TURSO_RUNTIME_IMAGE`；不能现场读取任意旧镜像哈希再把它当成本轮构建证据。默认镜像为 `dev-master-rcoder:latest`，实际按解析后的不可变 image ID 启动。

该场景顺序验证三份 Compose 的 Turso 配置，并分别派生仅含 rcoder 的隔离服务：随机项目名、动态 localhost 端口、run 专属数据及工作空间、禁用两层自动回收，使用镜像二进制。私有配置副本不进入报告，结束后精确删除；Turso 数据和脱敏证据保留在 run 报告目录供核查。它创建真实 builder 后通过 HTTP 和 SQL 内容核对重建持久化，最后验证错误 Turso 配置非零退出。若创建结果不确定且无法完成定向清理，将失败并保留控制面及数据供恢复；不能假报清理成功。

`userapp_concurrency_contract` 固定运行 23 个确定性组件测试（创建截止时间、取消观察者、晚订阅、恢复执行槽位、旧代次启动阻止、清空实例身份和不确定租约）。它不执行真实进程强杀，也不证明三个崩溃窗口恢复；单副本实际 HTTP 首开扇入由 `turso_compose_runtime` 单列覆盖；跨副本首开仍需 K8s 验收；`docker_lifecycle_crash` 实现前两个 SIGKILL 窗口。新增终态 receipt 扫描属于组件证据，不能将 legacy marker 的 native SIGKILL 测试作为新协议第三窗口验收。

冻结RCoder源码快照运行三份Compose配置验收时，可用 `E2E_BUILD_AGENT_DOCKER_ROOT` 指定另行冻结的镜像仓库配置目录，默认仍为RCoder相邻的build-agent-docker。该目录必须含两份原始Compose配置；应将其内容纳入本轮输入清单与指纹，不指向运行中会被修改的工作树。

### 宿主机与 Compose 共用 UserApp 计算流程

`userapp_dev_compute_shared_contract`（Compose）、`host_userapp_dev_compute_no_llm`（宿主机 Docker Published）与 `host_k8s_userapp_dev_compute_no_llm`（宿主机本地 K8s）共用 `tests-e2e/src/common/userapp_compute.rs` 的 HTTP 顺序与操作终态断言。物理探针分别验证 Docker 工作区挂载与所有 Published 端口、K8s Pod 换代与 PVC UID 保留。三个场景都不调用 LLM，也不构建七语言制品。

```bash
E2E_SUITE=compose_userapp E2E_FILTER=userapp_dev_compute_shared_contract make test-e2e-compose
RCODER_URL=http://127.0.0.1:<宿主机独立端口> make test-e2e-host-userapp
KUBECONFIG=<隔离 kubeconfig> TEST_K8S_NS=<rcoder-* namespace> RCODER_K8S_NAMESPACE=<同 namespace> RCODER_URL=http://127.0.0.1:<宿主机独立端口> make test-e2e-host-k8s-userapp
```

本地 K8s 启动器不运行 Docker 盘点和清理；它只在显式隔离 namespace 中清理归属本次测试的普通 agent 资源。UserApp 删除由 RCoder 完成；若操作结果未知，启动器报告残留供恢复，不绕过生命周期删除 PVC。远端 K8s 的 `make test-e2e-k8s-userapp` 继续覆盖 Helm 与真实集群拓扑，尚未与这条 Rust 宿主机场景合并。

OrbStack 首次创建 UserApp PVC/Pod 可能超过默认 90 秒，运行前可给宿主机 RCoder 设置 `RCODER_USERAPP_ENSURE_TIMEOUT_SECONDS=240`（测试 HTTP 预算 300 秒）；详见 [宿主机部署说明](../../docs/deployment/host.md)。

### 手动 app-cli 与平台交替控制

```bash
CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_dev E2E_FILTER=userapp_manual_owner_multi_process_control
```

一个场景复用同一临时 builder 和轻量 Python HTTP 服务：独立进程启动 app-cli owner → RCoder 停服务 → 新 HTTP 客户端重复停止 → 新 app-cli run 客户端转交启动，两轮后最终停止。核查真实 HTTP、同一 owner/监督父进程、唯一活动执行代次、容器与工作区保留，并清理本次捕获的容器 ID。无 LLM、无七语言模板构建。详细阶段及镜像身份在场景目录 `manual-owner.json`。

本场景验证同一项目运行目录上的多客户端顺序控制，不代表多 RCoder 副本并发、源码/制品目录切换、控制器 Stop/Restart 或 K8s 验收。

### 闲置回收后的 owner 恢复与重新构建

```bash
CARGO_BUILD_JOBS=2 make test-e2e E2E_SUITE=compose_userapp_dev E2E_FILTER=userapp_dev_idle_recycle_owner_recovery
```

`idle_owner_recovery.py` 创建独立的 Compose RCoder、Turso 数据库、网络和工作目录，仅该实例采用 60 秒闲置阈值、5 秒扫描间隔。使用真实清理器连续两轮判闲置，不用 `docker rm` 代替被测回收动作，也不改日常 Compose 配置。无 LLM、外部依赖下载或七语言构建。

准备阶段先确认真实 PG 初始化及登录完成，期间通过公开 keepalive 保活并核对容器 ID 未变化。首轮构建故意持续 75 秒，构建期间不发 keepalive，验证异步任务执行能阻止误回收；任务完成后才开始真正闲置的计时。PG 初始化超时是前置失败，不跳过 PG 预检。失败时保留 PG 日志。

第一轮通过真实监督控制信封、代次、工作区和锁文件核验合并 owner，使用 Linux pidfd 精确挂起该进程，确保真实回收后必须消费绑定原容器、代次和挂载的退出证据，不能只依赖优雅关闭碰巧成功。

两轮回收之间还注入同容器故障：核验 owner、代次锁与仍运行的命令守护范围后，用 pidfd 精确终止合并 owner，保留磁盘上的 Running/Draining 和真实命令清理链。不会对其父进程 agent_runner 发送信号，也不把未知拓扑作为跳过注入的理由。随后经 RCoder Restart 重新构建、检查 HTTP 新内容，再 Stop/Start；必须自动收束旧代次为 Quiescent，且容器 ID 不变、RestartCount 仍为 0。此步骤不会清除登记或伪造清理回执。

同一场景依次验证：独立 app-cli owner → RCoder 构建并登记 → 闲置回收物理容器 → 原文件和旧 owner/journal 保留 → RCoder 重新 ensure → 直接 Start 恢复管理面并重新构建 → Stop/重复 Stop/Restart → 第二次真实回收 → 先 Stop 恢复管理面再 Restart 构建。两轮回收放在同一场景，避免先成功 Start 掩盖 Stop 自身的恢复问题。必须有不同的容器与 owner 身份、相同生命周期和挂载、构建计数实际递增，以及 HTTP 返回各轮新内容；任务 `completed` 本身不能使场景通过。

为覆盖原 K8s 故障中“整卷保留”的条件，私有 builder 显式把 `APP_CLI_STATE_ROOT` 放在其持久日志挂载下。Docker 默认 `/home/user` 父目录可能不持久化，不能让 journal 随容器消失而掩盖恢复缺陷。此场景不证明 K8s PVC/STS/RBD 本身通过，个人 K8s 仍需对应验收。

镜像默认是 `dev-master-rcoder:latest` 和 `dev-rcoder-agent-runner:latest`。运行前应重建与当前源码配套的 RCoder、agent_runner（内嵌 file-server）和 app-cli；可用 `E2E_IDLE_RCODER_IMAGE`、`E2E_IDLE_BUILDER_IMAGE` 指定已构建的独立测试镜像。测试固定解析后的 image ID，不在运行期间更新镜像；报告记录二进制 SHA-256，旧镜像的结果不能作为当前源码验收。

报告在场景目录的 `idle-owner.json` 和 `idle-owner-runtime/`：保留每轮任务、owner、容器/挂载、回收日志及失败原因。退出或被启动器中断后只清理核验归属的测试容器/网络，保留数据库、工作区、构建计数与诊断证据，不清空登记、不手工改终态。

## 本机 K8s 保卷计算回归

`local_k8s_core.py` 是独立的 Dev compute 验证入口，不执行 Cargo、部署或 AI 请求。
它要求新建、带本轮 owner 标签的专属 `rcoder-*` namespace；拒绝 `rcoder-dev`。
已有 DevSpace、Gateway、PVC 和 namespace 不作为清理对象。

执行者先在自己的外盘 run 目录准备 `identity.json`：包含 `root`、32 位十六进制
`run_id`、`namespace`、`context: orbstack`、本机 `cluster_api`、该目录内的私有
`kubeconfig` 路径，以及显式 `apps` 列表。应用 ID 使用小写字母数字，最长 22 字符。
namespace 必须有 `rcoder.e2e.owner=<run_id>` 标签。不要把 kubeconfig 或数据库输入放入报告。

同目录还需冻结 `host-build-after-identity.json` 的 `frozen_binary`、`sha256`、
`cargo_exit: 0`，并在启动后更新 `host-primary-process.json` 的 `pid`、
`executable`、`namespace` 和 `url`。build identity 必须含实际构建输入的
`source_inputs_sha256`，缺失或与当前输入不同即拒绝；不以程序版本号代替源码身份。

设置 `VALIDATION_ROOT` 为已准备上述身份文件的专用 run 目录。

```bash
: "${VALIDATION_ROOT:?请设置专用 run 目录}"
python3 tests-e2e/tools/local_k8s_core.py \
  --root "$VALIDATION_ROOT" \
  --url http://127.0.0.1:18297 \
  --app coreyouruniquerun
```

验证实际两调用者并发 workspace ensure、唯一 STS/Pod/PVC、稳定 Stop 请求的原操作重放、
原终态与同 PVC、反复 readiness 不唤醒、Restart 的新 Pod UID/原 PVC/原数据，
并在受控新工作区写入无效 manifest，核验其不阻止计算 Stop。成功后仅再次通过
`/computer/pod/stop` 停止计算，保留所有 PVC；失败只查询原操作与资源，保留现场，
不 purge、不删除 PVC 或 namespace。Compute operation 没有 SSE 端点，使用原
`status_url` 的真实 GET 轮询；此 compute-only 入口不编造业务 task ID 或 SSE。

缺前置、未受理、RecoveryRequired、未知状态、空检查或源/二进制/进程变化均不能算通过。
工具自身行为验证使用以下入口；它们只测试受控协议及保护边界，不是集群验收：

```bash
python3 -m unittest discover -s tests-e2e/tools -p test_local_k8s_core.py -v
```

后续 Source/迁移、精确 owner 故障与 Prod Lease 场景使用同目录的
`local_k8s_business.py`、`local_k8s_owner_fault.py`、`local_k8s_prod.py`、
`local_k8s_prod_execute.py` 和 `local_k8s_prod_expiry.py`。各脚本的 `--help`
列出明确前置；续跑保留旧报告并核验原身份。验收边界和实例就绪规则见
[Kubernetes 指南](../../docs/deployment/kubernetes.md)。


### 隔离恢复 CI

`isolated-e2e.yml` 是手动触发的独立 Docker 恢复门禁，不连接已有 Compose 或 K8s 服务。必须提供一对包含编译/运行前置的不可变镜像：controller 基底需 Rust、protoc、C/C++ 工具链与 Node/pnpm；builder 基底需 app-cli/Pingap 对应运行依赖。镜像 ID 或仓库 `@sha256:` 引用均可；可变 tag、缺失工具、空筛选、skip、业务失败或清理未确认均使任务失败。

本地可用同一入口；报告目录应放在代码仓库之外：

```bash
python3 tests-e2e/tools/isolated_ci.py \
  --controller-base "$E2E_CONTROLLER_BASE" \
  --builder-base "$E2E_BUILDER_BASE" \
  --report-root "$E2E_CI_REPORT_ROOT"
```

入口冻结源码并实际编译 RCoder、Agent Runner、独立 app-cli 和离线观察器，再启动本次专属控制面与动态随机应用。它核对二进制、严格逐用例报告、源码不漂移和既有容器保留；只清理本轮确认归属的计算资源，保留数据卷与失败证据。当前覆盖 owner 冲突、文件/Git、重复启停、多服务、预览 HTTP/HMR、闲置/owner 强杀及真实 Stop 回复超时和迟到 Stop。此 job 不代替 K8s 81 步与跨副本聊天/SSE 验收，也不代替独立 app-cli 的组件检查。

### Main DevComputer 定向回归

`compose_devcomputer` 包含受控真实 ACP 子进程的 `devcomputer_main_protocol_contract`
和一次真实模型的 `devcomputer_main_real_model_smoke`。使用
`E2E_SUITE=compose_devcomputer E2E_FILTER=devcomputer_main_protocol_contract make test-e2e-compose`
定向选择；真实模型另选其完整用例名，并提供常规 E2E 模型配置。受控协议结果不能
代替真实 AI 验证；正常订阅屏障也不证明首订阅前快速完成的事件保留。

先在 Python 3.11+ 私有 venv 安装
`pip install -r tests-e2e/tools/requirements-devcomputer.txt`，设置
`E2E_PROTOCOL_PYTHON` 为其解释器。受控用例还要求本轮专属、可核对完整容器 ID 的
控制面（`E2E_OWNER_CONTROLLER_ID`）及同次冻结构建回执
（`E2E_COMPUTE_BUILD_RECEIPT`），不得指向共享或生产服务。隔离恢复 CI 自动安装
依赖并只运行受控用例；缺少前置会失败，不会跳过。

### 独立 K8s 热部署恢复故障回归

向 `k8s_userapp.py` 传入相同连接参数及 `--scenario hot_recovery`，执行独立的
`k8s_userapp_hot_recovery` 场景。该故障入口仅接受 `nuwax-k8s-test`，有固定必测
集合；默认 `--scenario all` 的完整 81 项和独立 recreate 契约保持原样，其通过
不能互相替代。先按构建部署流程冻结源码和镜像，再运行该场景；单纯 Python 单元
测试不代表集群故障验收通过。

它通过原 Workspace/Build/Deploy API 构建 A/B/C/D 四个真实 ZIP，冷启动 A，
在本轮独立 ConfigMap/Service/Pod 中使用已运行 app-runtime 镜像和 Python 标准库
提供 B/D 原始制品字节。下载请求停在有 180 秒上限的文件 barrier；控制仅经精确
fixture Pod 的 `kubectl exec`，没有 HTTP 写控制接口。fixture 不启动 app-cli 或 PG，
不挂 PVC、宿主目录或 Docker socket；元数据携带本 run、case、app/lifecycle 身份。

- B 下载被真实 owner 受理后，使用原 Lease 的 UID 和当前 resourceVersion 条件
  patch `renewTime` 为过去，TTL 保持 60 秒。原协调任务仍运行；先观察扫描器将原
  `hot_execution` 围栏为 `RecoveryRequired`，再释放下载。验证真实 B 可达、原操作
  自动终态及槽位/租约释放，随后普通热部署 C 成功；环境配置仍为旧值时不允许
  把 B 的部分成功报告为平台完整成功，迟到原协调结果不能覆盖后续操作或诊断。
  这属于精确过期 Lease 注入，**不是主机崩溃/停止续租的端到端模拟**。
- D 下载期间，只对本应用实际 env ConfigMap 的 UID/RV 条件写一条本轮 annotation，
  不改变业务环境。释放 D 后，原条件 env commit 必须明确拒绝；真实 D 运行、
  ConfigMap 仍保留 C 及新增 annotation。自动恢复应保留原失败、释放操作槽和租约，
  新普通热部署请求能恢复 C 并提交匹配的完整配置。冲突可能在客户端 RV 预检发现，
  **没有 API 原始证据时不把它称为已观察到 HTTP 409**。

同时核对原 Pod UID、真实构建制品身份、B/D 的实际下载次数、开发工作区文件/Git、
生产数据 PVC 上的本轮文件见证及现有基线卷。下载次数证明没有通过重放原制品请求
伪造恢复；此场景没有数据库迁移命令，不能据此声称完成数据库 SQL 审计或迁移重放
全场景验证。完整原应用清理仍沿原 API；临时 fixture 只按本轮标签/作用域/UID 与
当前 RV 删除精确 Pod/Service/ConfigMap，记录零 PVC 删除请求。创建响应丢失时也
须重新核验本轮身份和基线排除，不能按名称盲删。finally 独立释放 barrier、有限等待
原 HTTP 观察者并清理 fixture，分别保存原业务错误和清理错误。

热恢复工具先真实构建并立即冷部署 A，再构建 B/C/D，避免正常的“默认保留最新
3 份制品”策略使 A 的旧静态 URL 在部署前失效。fixture 同时提供已校验 C ZIP 的
非阻塞只读 URL，供两个全新正常热部署请求使用；B/D 仍保留原 barrier 和各一次
下载的严格断言，另核对 C 恰好被这两个新请求下载。它保留真实原制品字节，不
调整平台保留策略。fixture 镜像取原运行 Pod status 中实际可拉取的 immutable
`imageID`，不会把预载的裸 config ID 当作仓库名重新拉取。

`native-link` 已包含 `native-files.cjs`：用真实 `workspacePath` 验证中文/空格路径的
文件 CRUD、Git、ZIP CRC，并在 Stop 后通过原 native Start 重开，核对原数据与
Git HEAD 保留。正式验收必须关联本轮注册的源码和实际二进制回执；未归因的本机
二进制 API 前置探测不算最终验收，native-only 不能替代 K8s、Compose 或真实 AI 回归。


## 本地 PG leader 与迟到元数据故障回归

这两个定向用例不调用模型。PG 用例通过真实 Docker PostgreSQL、同一个 AppState 和生产后台装配，终止本轮精确持锁连接，保持失主窗口，再验证四个周期任务重新执行。Docker 用例启动真实后台装配，以受控运行时执行本轮容器操作，验证旧元数据晚于同名新 CID 退休时，新容器、会话索引与卷标记保留。它们不替代完整 HTTP/业务部署 E2E。

先准备本地 `postgres:17` 镜像并单独编译测试二进制；工具冻结实际镜像 ID，不会替换日常 RCoder。测试二进制取 Cargo JSON 中 `target.name=rcoder_engine`、`reason=compiler-artifact` 对应的 `executable`，不能填写主服务二进制。

```bash
cargo test -p rcoder-engine --features rcoder-pg --lib --no-run --message-format=json \
  > /tmp/rcoder-leader-tests.jsonl

python3 tests-e2e/tools/leader_pg_fixture.py prepare \
  --directory "tests-e2e/reports/leader-local-<run>"

python3 tests-e2e/tools/leader_pg_fixture.py run \
  --directory "tests-e2e/reports/leader-local-<run>" \
  --test-binary "<engine-libtest-executable>"

python3 tests-e2e/tools/leader_pg_fixture.py run \
  --directory "tests-e2e/reports/leader-local-<run>" \
  --test-binary "<engine-libtest-executable>" --case docker-metadata

python3 tests-e2e/tools/leader_pg_fixture.py cleanup \
  --directory "tests-e2e/reports/leader-local-<run>"
```

每轮使用新目录。私有凭据仅保存在权限为 0600 的环境文件中；工具检查本轮完整容器 ID、归属标签和 loopback 端口。`run` 必须实际执行恰好一个用例并生成成功回执，空筛选或缺回执会失败。清理只删除本轮捕获的 PG 容器，保留命名卷和故障日志；Docker 用例也只清本轮捕获的 CID，不删除数据卷。根关机或旧任务排空失败不算恢复成功。
