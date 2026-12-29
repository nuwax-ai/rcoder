# 沙箱镜像追平（运维接口）

`POST /computer/pod/restart-all` 把镜像落后于当前配置的沙箱追平到当前镜像。给运维在大版本升级之后、或者很久没追平的时候，在夜间手动调用一次。

## 为什么需要它

升级只更新 rcoder 自己（K8s 上是 Helm，Docker Compose 上是新镜像加配置、再重启 rcoder），不会改动已经在跑的沙箱。沙箱的镜像在创建时就定了，之后一直用它启动时的那一个：

- 会闲下来的沙箱不用管。闲置一小时左右被 cleaner 回收，下次访问冷启动，自然用上新镜像。
- 页面一直开着的沙箱永远不会闲置，只有主动重启才能更新。时间长了会停在很旧的版本上，拿不到新镜像的修复，也拿不到新的平台配置（比如私服地址）。

## 范围

rcoder 创建的四类沙箱。K8s 和 Docker Compose 两种部署模式都支持，规则相同；形态和数据卷的认法不一样：

| 类型 | K8s 形态 | Docker Compose 形态 | 标识 | 期望镜像 |
|---|---|---|---|---|
| computer-agent-runner | StatefulSet，每个用户一个 | 容器，每个用户一个 | user_id | 运行时为该服务类型选出的镜像 |
| web-agent-runner | StatefulSet，每个项目一个 | 容器，每个项目一个 | project_id | 同上 |
| userapp-builder | StatefulSet，每个 app 一个 | 容器，每个 app 一个 | app_id | 当前配置的 builder 镜像 |
| userapp（UserApp 生产实例） | Deployment，每个 app 一套 | 容器，每个 app 一个 | app_id | rcoder 环境变量 `RCODER_RUNTIME_IMAGE_DIGEST` |

响应里的 `service_type` 写作 `computer-agent-runner`、`web-agent-runner`、`user-app-builder`、`user-app`，和仓库其它接口的写法一致；入参两种写法都认。

`kind` 在 K8s 上是 `statefulset` 或 `deployment`，在 Docker Compose 上是 `container`。

操作记录跟着项目存储后端走。PostgreSQL 后端下记录持久化，任何副本都能查；Docker Compose 默认的内存后端下记录只在本进程里，见下面"Docker Compose 模式"。

## 怎么用

### 先只演练

不带参数调用就是只演练，返回盘点和计划，不改动任何东西：

```bash
curl -s -X POST -H "Authorization: Bearer $RCODER_API_KEY" \
  "http://<rcoder>/computer/pod/restart-all"
```

响应里每个沙箱一项：

| 字段 | 含义 |
|---|---|
| `state` | `current`（镜像一致）、`stale`（在运行且落后）、`stale_stopped`（已停止：K8s 缩容到 0，或 Docker 容器已退出；下次启动自动更新）、`unknown`（判断不了，原因在 `state_reason`） |
| `action` | 这次会怎么处理，见下表 |
| `busy` | 任务状态：`idle`、`busy`、`unknown` |
| `env_hints` | 平台环境变量的差异提示，只有键名。默认就列出来，不触发重启；`include_env_drift=true` 才会因此重启 |
| `image` / `desired_image` | 当前镜像和期望镜像 |

| `action` | 含义 |
|---|---|
| `reconcile` | 将要追平 |
| `skip_aligned` | 镜像已经一致 |
| `skip_stopped` | 已停止，下次启动自动更新 |
| `skip_unknown_state` | 判断不了镜像状态，比如镜像仓库和平台的不同，或者取不到期望镜像 |
| `skip_not_selected` | 不在点名的标识里 |
| `skip_protected` | 创建未满保护期（`cleanup_config.container_protection_seconds`） |
| `skip_not_ready` | K8s：副本没有全部就绪，或者滚动更新还没完成（有副本还在按旧模板跑）。Docker：容器在跑但没就绪（被暂停、在重启循环里，或者健康检查没通过） |
| `skip_busy` | 任务在跑 |
| `skip_unknown_busy` | 任务状态判断不了：agent 没应答、超时，或者报了不认识的状态。未知不等于没有任务，不动它 |
| `skip_admission_held` | 另一个操作正持有这个沙箱 |
| `skip_spec_unverifiable` | limits 无法原样保留 |
| `skip_anonymous_volume` | 只在 Docker 上出现：容器带着匿名卷。Docker 重建容器时会给它换一个新的空卷，里面的数据不会跟过来 |
| `skip_invalid` | 身份信息不完整，拼不出重启请求 |
| `skip_changed` | 动手之前复核时现场和计划对不上：被重建过、换了身份、改了 limits、停止或删掉 |
| `failed` | 追平请求发出后出错，或者就绪、回读核对没通过 |

### 执行

```bash
curl -s -X POST -H "Authorization: Bearer $RCODER_API_KEY" -H "Content-Type: application/json" \
  -d '{"dry_run": false}' "http://<rcoder>/computer/pod/restart-all"
```

立即返回 `202`、操作 ID 和查询地址。执行脱离请求在后台运行，连接断了也会继续。按操作 ID 查结果，任何 rcoder 副本都能查：

```bash
curl -s -H "Authorization: Bearer $RCODER_API_KEY" \
  "http://<rcoder>/computer/pod/restart-all/operations/<operation_id>"
```

操作状态：`planned`（只演练）、`running`、`succeeded`、`failed`（有沙箱追平失败；哪怕因为 `limit` 没轮到其余的也报失败）、`incomplete`（达到 `limit`，其余没轮到）、`interrupted`（rcoder 退出，或者持有它的进程已经不在）。`running` 的记录超过 3 分钟没有更新时，查询按 `interrupted` 报告，`recorded_status` 仍是记录里存的值。

PostgreSQL 后端下记录保留 30 天。内存后端下记录随 rcoder 进程消失：rcoder 重启之后按 ID 查不到（404），正在执行的那一次也随进程一起结束，重新演练一次就能看到现状；进程内最多保留最近 200 条已结束的记录。

### 参数

全部可省略。可以放 JSON body，也可以放 query string。

| 参数 | 默认 | 含义 |
|---|---|---|
| `dry_run` | `true` | 只演练 |
| `only_drifted` | `true` | 只处理镜像落后的沙箱；`false` 时范围内在运行的全部重启 |
| `include_env_drift` | `false` | 把平台环境变量的差异也算作需要追平。只对三类 agent 沙箱有意义 |
| `skip_busy` | `true` | 跳过任务在跑的沙箱；`false` 时不查任务状态，供人工点名 |
| `continue_on_failure` | `false` | 有失败即停；`true` 时失败后继续处理其余的 |
| `limit` | `0` | 本次最多追平几个，`0` 不限 |
| `identifiers` | 空 | 只处理这些标识，空表示不过滤 |
| `service_types` | 四类全部 | 处理范围，用来缩小范围 |

给了值却全是空白的筛选条件、不认识的服务类型、拼错的字段名一律返回 400，不会变成"不限制"。

## 规则

### 谁会被追平

镜像和期望镜像在同一个仓库、tag 不同的才算落后。仓库不同、或者取不到期望镜像的，一律算判断不了，不动它，原因写在结果里。

### 谁会跳过

默认只跳过任务在跑的沙箱。页面开着、有保活、连着终端或桌面，都不是跳过的理由。

"任务在跑"的信号有两个来源：agent 自己报的容器内全部 agent 执行；rcoder 登记在这个沙箱上的项目逐个查到的执行状态（准备中的项目也算）。任一报在跑就算在跑。userapp-builder 和生产实例另看 rcoder 记录的在途 UserApp 操作。

另外三种情形任何参数都不能放行：创建未满保护期、未就绪、另一个操作正持有这个沙箱。

### 怎么追平

- 先三类 agent 沙箱，再生产实例；同一类里最老的在前。
- 逐个处理，上一个就绪并核对通过才开始下一个。
- 重启复用单沙箱重启的同一段逻辑：limits 原样保留，数据卷不动。requests 按平台当前策略重算，前后不同的写进结果。
- 每个沙箱动手之前复核现场。轮到它时和计划对不上、或者任务开始跑了，就不动它。
- 追平后回读核对：不再落后；limits 不变；数据还是挂在原来的地方——K8s 上是 claim、subPath 和 PVC 的 UID 都不变，Docker 上是数据挂载逐项不变。任一不满足记为失败。选了 `include_env_drift` 时环境变量比不了，也算核对不通过。
- 因任务在跑被跳过的，其余做完后再看一次。

### 停止

- 默认有失败即停，后面的沙箱记为待处理。
- 达到 `limit` 停，其余待处理。
- rcoder 开始退出时做完手里这个停。

重跑一次会按当时的状态重新计划，已经追平的不再动。

## Docker Compose 模式

和 K8s 用同一个接口、同一套规则。差别都在实现里，用的时候要知道下面几条。

### 升级之后怎么追平

1. 换好新的沙箱镜像（`dev-rcoder-agent-runner` 等）和 rcoder 镜像，改好 `docker/config.yml` 里的镜像，以及 compose 里的 `RCODER_RUNTIME_IMAGE_DIGEST`。
2. 重启 rcoder，让新配置生效。
3. 先演练一次看盘点，再执行。

rcoder 重启之后自己的内存注册表是空的，清单照样列得全：Docker 模式下清单按标签直接读 Docker daemon 上 rcoder 创建的容器，不依赖注册表。

### 清单的范围是一个 Docker daemon

清单列出的是这个 daemon 上全部带 rcoder 标签的沙箱容器。同一个 daemon 上只应该跑一个 rcoder 实例：跑两个的话，任何一个实例的 `restart-all` 都会把另一个实例的沙箱也列出来、也去动它。

### 带匿名卷的容器不动

Docker 重建容器时，匿名卷（镜像里 `VOLUME` 声明的、没有名字的卷）会被换一个新的空卷，原来的数据不会跟过来。这样的容器一律跳过，原因写明是哪个挂载，任何参数都不能放行。要追平它，先把数据挪到绑定挂载或具名卷上。

本机的 agent 和运行时镜像没有匿名卷；用户自己构建的 UserApp 生产镜像可能带，带了的会被跳过并写明原因。

### 哪些算"数据"

容器的主机目录挂载和具名卷都算，重建前后逐项比对。rcoder 每次创建容器时为它新开的日志目录不算（比如 computer agent 的 `/app/container-logs`、web agent 的 `/app/logs`）：重建必然换一个新目录，那里面只有日志。认它看两条线索：创建容器时记在容器 label 上的记录，以及服务配置里带 `{log_dir_name}` 的挂载。

### limits 怎么保留

Docker 容器的内存、内存加 swap 的总上限、CPU 三个上限，和创建容器用的是同一个映射，重建前后逐项相等。配置里这几项改过、对不上的沙箱不动它，原因写明。

### 环境变量提示

Docker 上比较的是 rcoder 创建容器时注入的那部分环境变量（服务配置里的、身份变量、平台固定项）。镜像自带的环境变量，以及挂载派生的日志目录变量，不在比较之列。

## 失败之后怎么办

1. 按操作 ID 看结果，找到 `outcome` 是 `failed` 的条目，`reason` 里写了在哪个阶段、什么原因。
2. 失败通常是新镜像或新配置的问题。先修它，再重跑。
3. 第一失败就停是刻意的：第一个沙箱的作用相当于金丝雀，它坏了就不去动其余的。

## "判断不了"的沙箱怎么处理

`skip_unknown_busy` 说明 agent 没有应答状态查询，或者查到不认识的状态。先看这个沙箱是否正常；确认它没有任务在跑之后，点名处理：

```bash
curl -s -X POST -H "Authorization: Bearer $RCODER_API_KEY" -H "Content-Type: application/json" \
  -d '{"dry_run": false, "identifiers": ["<user_id>"], "skip_busy": false}' \
  "http://<rcoder>/computer/pod/restart-all"
```

`skip_busy` 的沙箱等任务结束再重跑即可，不用点名。

## 调用之前

- **先换好沙箱镜像和配置，再重启 rcoder，最后才追平。** 期望镜像取的是 rcoder 当前配置里的那一个。K8s 上等全部副本升级完成：滚动升级期间新旧副本共存，请求落到旧副本上会按旧配置判断，把沙箱追到旧镜像，或者把它判成已对齐。
- **追平会打断沙箱里正在进行的会话。** 页面会重连，沙箱里手动起的进程会没有，工作区文件都在。
- **生产实例重启期间短暂不可用。** K8s 上 Deployment 的更新策略是 Recreate，先停旧 Pod 再起新 Pod；Docker 上是停掉旧容器再建新的。
- **同一时刻只能有一个追平在执行。** 第二个请求返回 409，带着正在执行的操作 ID。

## 配置与指标

- `sandbox_reconcile.readiness_timeout_seconds`：追平一个沙箱后等它就绪的时限，默认 180。环境变量 `RCODER_SANDBOX_RECONCILE_READINESS_TIMEOUT_SECONDS` 可以覆盖。
- `/metrics`：
  - `sandbox_reconcile_stale`：镜像落后且在运行的沙箱数，反映最近一次盘点。
  - `sandbox_reconcile_running`：是否有追平正在执行。
  - `sandbox_reconcile_last_run_timestamp_seconds`、`sandbox_reconcile_last_run_status{status="..."}`：最近一次操作的时间和状态。

## 契约与实现

- 操作记录、条目结局和动作枚举：`shared_types::reconcile`。
- 操作记录的存储：PostgreSQL 后端是表 `sandbox_reconcile_operations`，Project 组件的 v3 迁移，见 [PostgreSQL 生命周期合同](../crates/rcoder-storage/PG_LIFECYCLE_CONTRACT.md)；内存后端是进程内的 `rcoder_storage::MemoryReconcileStore`。
- 沙箱快照：`container_runtime_api::ManagedWorkload`。K8s 清单在 `crates/docker_manager/src/runtime/k8s_workload_inventory.rs`，Docker 清单在 `crates/docker_manager/src/runtime/docker_workload_inventory.rs`。
- 镜像归属分类和启动对齐的守卫是同一套语义：`container_runtime_api::classify_drift`。
- 接口实现：`crates/http-server/src/handler/pod_handler/restart_all/`。
- 回归场景：`make test-e2e-reconcile`，见 [E2E 场景说明](../tests-e2e/tools/README.md)。它在本机的 Docker daemon 上起一个隔离的 rcoder，把四类沙箱建在旧镜像标签上，再按新标签追平。
