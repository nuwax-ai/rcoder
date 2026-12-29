# 宿主机单机形态（deploy-host）

rcoder 的第三种部署形态：**控制平面直接跑在宿主机**，用本地 Docker（必需）或本地 K8s（可选，经 kubeconfig）运行动态创建的 agent/UserApp 容器——"有 Docker 就能跑"的单机形态，定位为本地开发与未来客户端产品（desktop）的运行基座。与容器/K8s 部署形态互补（后者保多租户/多副本/团队场景）。

分层结构：引擎在 `rcoder-engine`、HTTP 面在 `http-server`、组合根 `rcoder`（lib `run()` + 薄 bin）；desktop（gpui-kit 客户端）复用 `rcoder_engine::assemble` 同一装配序进程内跑完整服务。

## 快速开始

```bash
# Docker 宿主机形态（OrbStack / Docker Desktop）
make dev-host

# K8s 宿主机形态（本地 kubeconfig，如 OrbStack k8s）
make dev-host-k8s
```

等价的原始命令：

```bash
cargo run -p rcoder --bin rcoder --features deploy-host
CONTAINER_RUNTIME=kubernetes cargo run -p rcoder --bin rcoder --features kubernetes,deploy-host
```

## 默认目录约定（`~/.rcoder`）

| 容器根（常量锚点） | 宿主机默认 | 用途 |
| --- | --- | --- |
| `/app/project_workspace` | `~/.rcoder/workspace/projects` | web agent 工作区 |
| `/app/computer-project-workspace` | `~/.rcoder/workspace/computer` | computer agent 工作区 |
| `/app/userapp-workspace` | `~/.rcoder/workspace/userapp` | UserApp dev/prod 树 |
| `/app/data` | `~/.rcoder/data` | 本地存储 |
| `/app/logs` | `~/.rcoder/logs` | 日志 |
| `/app/agent-cache` | `~/.rcoder/agent-cache` | agent 下载缓存 |

- config 首启自动生成 `~/.rcoder/config.yml`（缺省即建，含随机 api key）。
- 工作区目录推荐放在本地 ext4/xfs。NFS、FUSE 类共享（virtiofs/gRPC-FUSE、s3fs 等）、exFAT/NTFS 可能不支持
  `renameat2(RENAME_NOREPLACE)`；功能可用但不推荐：
  技能重建时若存储拒绝该 flag，带锁技能改为原地保留（只清理非锁条目，不做非原子 rename）。平台差异：
  Linux 要求进程内可访问 procfs（`/proc/self/fd`），安装与同步固定到绑定的目录句柄，可见路径在操作期间被换绑
  也不受影响，procfs 不可用在任何清理之前报错；macOS/FreeBSD 等其他 Unix 在存储拒绝该 flag 时直接报错
  （无法固定后续安装与同步，不跑弱保证）；Windows（`file-server-proxy` 内嵌 file-server 模式）走路径分支：
  按条目实际类型核验身份，并在清理后、返回成功前对账可见路径，不提供 fd 级绑定，无法核验的条目（链接）保留并报错；
  版本恢复、app-cli 上一代恢复保持原子不覆盖语义，在这类存储上会失败并保留恢复证据；
  清理临时名（`.cleanup-<uuid>` 私有目标）降级为"确认目标不存在后普通 rename"，并在日志中输出一次
  `filesystem refused renameat2(RENAME_NOREPLACE)` 警告。
- 本地 `cargo run` 开发想复用仓库目录：`RCODER_CONFIG_FILE=config.yml` + `RCODER_DEPLOY_HOST_PATH_MAP`（见下）把各根覆盖为仓库相对路径（`make/dev-host.mk` 注释里有完整组合示例）。

## 环境变量清单

| env | 默认（deploy-host） | 说明 |
| --- | --- | --- |
| `RCODER_CONFIG_FILE` | `~/.rcoder/config.yml` | config 文件位置（双形态都优先生效） |
| `RCODER_DEPLOY_HOST_PATH_MAP` | 空 | 容器根→宿主根增量覆盖，`/app/x=/abs/path,...` |
| `RCODER_DEPLOY_HOST_NETWORK` | `rcoder-agent-network` | agent 容器网络（不存在自动创建） |
| `RCODER_DEPLOY_HOST_REACH` | `auto` | 容器寻址模式：`direct`（容器 IP 直拨零发布）/ `published`（发布到宿主机）/ `auto`（按 socket 检测）；优先于 config `deploy_host.reach` |
| `RCODER_BIND_HOST` | `127.0.0.1`（容器形态 `0.0.0.0`） | 主 HTTP 端口 bind 地址 |
| `RCODER_PORT` | config 的 `port` | 与本地 Compose 同时运行时为宿主机实例指定独立 HTTP 端口 |
| `DOCKER_SOCKET_PATH` | `/var/run/docker.sock` | OrbStack 备选 `$HOME/.orbstack/run/docker.sock` |
| `RCODER_K8S_NAMESPACE` | `default` | K8s 形态 namespace |
| `RCODER_K8S_NODE_IP` | `127.0.0.1` | 宿主机 K8s 形态登记 Service nodePort 时用的节点地址（rcoder 进程经它拨 agent、构建容器与运行容器；nodePort 不转发到本机回环时指定） |
| `RCODER_K8S_STORAGE_CLASS` | `local-path`（容器形态 `rcoder-nfs`） | PVC storage class |
| `RCODER_K8S_PVC_ACCESS_MODE` | `ReadWriteOnce`（容器形态 `ReadWriteMany`） | PVC 访问模式 |
| `RCODER_AGENT_RUNNER_SA` | `rcoder-pods-sa` | agent Pod ServiceAccount |

## 端口行为

- **主端口**（config `port`）：全部 HTTP 面（含默认集成的 file-server 路由），deploy-host 默认只监听 `127.0.0.1`。
- **60000**：file-server-proxy dispatcher 照常保留；deploy-host 下 Rust 上游 loopback 对准本进程主端口，不配 TS 60001 上游（all_rust 策略）——主端口与 60000 双入口并存、路由行为一致。
- **Pingora 8088**：数据面（VNC/ttyd/dbx/预览）照常。
- **容器端口**（基础 8086/50051/6080/17681/60000/4224/6089/6090；builder 加 3010/9080/6091；UserApp 运行容器加 7681/3010 和应用自己的端口；computer 族加 6091/7681）：按 **Reach 模式**（env `RCODER_DEPLOY_HOST_REACH` > config `deploy_host.reach` > `auto` 检测）二选一：

| Reach | 行为 | 适用环境 |
| --- | --- | --- |
| `direct` | **零端口发布**，注册表登记容器真实 IPv4，拨 `{ip}:{容器端口原值}` | OrbStack、原生 Linux dockerd（容器网段从宿主机可路由） |
| `published` | 端口发布到宿主机全部网卡（Docker 自动分配 host port），拨 `127.0.0.1:{host_port}` | Docker Desktop（容器网段对宿主机不可路由，发布端口是唯一可达路径） |
| `auto`（默认） | 按生效 Docker socket 特征检测：`.orbstack`→direct；`com.docker.docker`/`docker.raw`→published；Linux 原生→direct；未知→published（安全默认） | — |

  **OrbStack 用户注意**：`auto` 在 OrbStack 下默认即 direct（行为相对 Published 时代翻转）——需要发布端口给内网其他机器访问时，显式设 `RCODER_DEPLOY_HOST_REACH=published` 一行回退。K8s 形态不受 Reach 影响（Service NodePort 路径不咨询模式；agent 与 UserApp 运行容器的 Service 都是 NodePort，运行容器的 Service 含 app-cli 管理口 3010，nodePort 在创建和每次部署时登记注册表、rcoder 重启时从 Service 回填）。Direct 模式绝不使用 `容器名.orb.local`（fake-IP 恒超时）。模式进程级一次，容器创建前决定（Docker 创建后不能补绑端口）；`tunnel`（R2 yamux/R3 iroh）为契约占位，配置可写但启动显式拒绝。

  rcoder 进程在容器上拨的平台端口（代理工具族的上游、file-server 60000、app-cli 管理口 3010）一律经 published 注册表按**容器名**取地址；清单以外的端口在 Published 模式下没有宿主机映射，拨号报“容器地址未就绪”。

## 安全明示

- docker.sock 提供主机容器管理权限。宿主机主 HTTP 默认只监听 `127.0.0.1`；首次生成配置中的随机 API Key 不代表已启用鉴权，模板的 `api_key_auth.enabled` 默认为 `false`。需要鉴权时显式启用并核对实际请求行为，不要在不受信网络上开放 `RCODER_BIND_HOST`。
- 单租户单实例定位：多实例共写 `~/.rcoder` 属误用；desktop 与同机 rcoder server 占同一组端口，二选一。
- Published 模式把清单里的容器端口发布到宿主机**全部网卡**（Docker 自动分配宿主机端口），其中包括容器内的终端与管理接口（ttyd 7681、ws-terminal 17681、app-cli 管理口 3010：日志与部署接口）。在不受信任的网络上不要用 Published 模式，或用宿主机防火墙限制这些端口的来源。宿主机 K8s 形态下 agent、构建容器与运行容器的 Service 都是 NodePort，这些接口同样暴露在节点地址上；UserApp 运行容器自己的端口原先只在集群内可达（ClusterIP），该形态下也经 NodePort 暴露到节点。运行容器的 Service 不等应用就绪就把流量转到 Pod（排障用），终端与管理口在应用启动期间同样可达。

## 快速集成回归

`tests-e2e` 复用一条不依赖 LLM 的 UserApp dev 业务流程：创建工作区、Stop、等待操作终态、Restart、核验原工作区数据和生命周期。运行环境分别核验 Docker 挂载与端口、K8s Pod 与 PVC 身份。Compose 的完整业务回归和远端 K8s 的 Helm/RBAC/多节点验收仍使用原入口。

| RCoder 运行形态 | 先启动 | 聚焦 UserApp 计算场景 |
| --- | --- | --- |
| Docker Compose | `make dev-up` | `E2E_SUITE=compose_userapp E2E_FILTER=userapp_dev_compute_shared_contract make test-e2e-compose` |
| macOS/Linux 宿主机 + Docker Published | `RCODER_PORT=<独立端口> make dev-host-published` | `RCODER_URL=http://127.0.0.1:<独立端口> make test-e2e-host-userapp` |
| 宿主机 + 本地 K8s | `make dev-host-k8s`（按下述隔离环境配置） | `make test-e2e-host-k8s-userapp` |

宿主机实例与 Compose 并行时，还须为 Pingora 和 file-server-proxy 分配独立监听端口；用独立 `RCODER_CONFIG_FILE` 与工作区映射，不共写当前 Compose 数据。宿主机 Docker 的 `host` 组要求 Published；OrbStack 的 `auto` 默认 Direct，应使用 `make dev-host-published`。原 `make test-e2e-host-direct` 检查 Direct 的普通 agent 寻址。

本地 K8s 严格启动器要求显式导出 `KUBECONFIG`、本机 `RCODER_URL`、`TEST_K8S_NS` 与相同的 `RCODER_K8S_NAMESPACE`。namespace 必须是独立的 `rcoder-*`，测试期间所有 `kubectl` 均显式指定该 namespace。先按已有宿主机 K8s 前置准备 PG、resource limits 与工作区 PVC。UserApp 场景用专属 app ID；正常结束通过 RCoder 删除其测试数据，失败且结果未知时保留现场并报告残留，不直接删除 PVC。

OrbStack 首次供卷和拉起 UserApp Pod 可能超过默认 90 秒。运行本地 K8s UserApp 场景前，可在启动宿主机 RCoder 时设 `RCODER_USERAPP_ENSURE_TIMEOUT_SECONDS=240`；测试 HTTP 预算为 300 秒。一次超时不代表后台创建已结束，应先查询该测试应用的生命周期与实际资源，再通过 RCoder 的删除入口收尾。

交互转发请求（git 状态/diff、文件列表等）定位 builder 的等待上限独立于上述总预算，由 `RCODER_USERAPP_INTERACTIVE_ENSURE_WAIT_SECONDS` 控制（默认 30 秒，实际取两者较小值；有效范围为 1～3600 秒）。一次测试集群的冷启动实测为 10～13 秒；调度、拉镜像或存储挂载较慢时仍可能超时。此时返回 `ERR_USERAPP_WAIT_TIMEOUT`，已受理的创建不会取消；先查询原操作状态，确认容器就绪后再重试。

开发容器转发在发送请求体前等待 TCP 可连接，由 `userapp_storage.dev_forward_connect_wait_seconds` 或 `RCODER_USERAPP_DEV_FORWARD_CONNECT_WAIT_SECONDS` 配置（默认 20 秒，范围 1～3600 秒，非法值在启动时拒绝）。它是容器定位后的独立阶段预算，也适用于任务查询；调用方的 HTTP 等待时间应覆盖这两个阶段。等待只做连接和操作状态观察，不重放请求体、不因任务查询唤醒容器。连接仍不可达时保留最新可确认的操作身份，否则返回 `ERR_CONTAINER_ADDRESS_NOT_READY` 与 `Retry-After`；操作查询失败单独报告，不能作为“没有在途操作”的证据。

## K8s 形态三前置（`make dev-host-k8s`）

K8s 形态（本地 kubeconfig 直连 OrbStack k3s 等）比 Docker 形态多三个前置，缺一会在启动或首个 agent 创建时 fail-fast：

| 前置 | 原因（既有约束） | 满足方式 |
| --- | --- | --- |
| userApp 控制面 PostgreSQL | K8s access mode 强制 PG（`resolved_backend`，多副本共享控制面设计） | 本地容器 `docker run -d --name rcoder-host-pg -e POSTGRES_PASSWORD=... -p 127.0.0.1:55432:5432 postgres:17` + env `RCODER_USERAPP_STORAGE_BACKEND=postgres` `RCODER_USERAPP_PG_URL=postgres://...@127.0.0.1:55432/userapp` |
| `kubernetes_config.services` 配 `resource_limits` | K8s 模式下 fail-fast 拒绝降级 docker_config（helpers.rs `resolve_resource_limits_from_config`） | `~/.rcoder/config.yml` 的 `kubernetes_config.services.{service}` 段补 `resource_limits` 与本地镜像 |
| 共享 workspace PVC 预建 | 运行时假定部署链已建 | `kubectl apply` `{ns}-rcoder-computer-workspace`（10Gi）——**单节点 local-path/RWO 即可**（OrbStack 单节点下 RWO 与 RWX 行为等价；多节点才需 CephFS/NFS 的 RWX） |

agent 镜像：OrbStack 的 Docker 与 K8s **共享镜像仓库**——本地 `docker build -t dev-rcoder-agent-runner:latest` 后 Pod `IfNotPresent` 直接命中。

## 已知限制

- agent 容器 egress 在独立 bridge（`rcoder-agent-network`），无法解析 compose 环境服务名（如内网 LLM 网关）——LLM `base_url` 请配 IP/localhost。
- K8s NodePort 段 30000-32767（共 2768 个），每 agent 6-11 个端口（userapp builder 11 个），每个 UserApp 运行容器另有 4 个固定端口加应用自己的端口——本地开发可接受，长期多 agent 需固定段分配（roadmap）。
- Direct 模式依赖容器网段从宿主机可路由——Docker Desktop（macOS）虚拟网络不可达，`auto` 检测会选 published；手动强制 direct 而 socket 特征未知时运行期连接失败可归因（注册表未登记→拨号回退 warn 日志）。
- Published 模式下，builder 重启重建会重新发布所需端口并核对绑定；可用 `make test-e2e-host-userapp` 检查这一行为。Direct 模式在替换容器启动并取得新 IP 后更新登记。
- 升级前创建的 UserApp 运行容器没有后来加进清单的 7681/3010 端口映射（Docker 不能给已有容器补映射）：Published 模式下它的终端（7681）不可用，日志入口（3010）报“运行容器地址未就绪”，热部署回退为重建，部署等待不再读容器内的部署状态；文件与 PG 通道（60000）不受影响。对该应用再部署一次即恢复（部署会重建运行容器并重新发布端口；这一次热部署请求会回退为重建）。换镜像的重启沿用原容器的端口映射，不会补上这两个端口。Direct 模式按容器 IP 直拨，不受影响。
- 宿主机 K8s 形态下，修复前创建的 UserApp 运行容器 Service 是 ClusterIP，从宿主机不可达（启动日志按应用告警）；对该应用再部署一次即恢复：每次部署都会把 Service 更新成 NodePort 并登记（已分配的 nodePort 保留）。
- 应用自己声明的端口号不能与运行容器的平台端口同号（7681 终端、4224 数据库面板、60000 文件服务、3010 管理口；同名同号按撞名处理、该固定端口不再暴露）：同号且不同名的创建和更新在写运行容器的 Deployment 与 Service 之前被拒绝，错误里指明冲突的端口。集群内 K8s 形态的 Service 不声明 3010，这项检查只拦前三者；Docker 形态没有 Service，不做这项检查。
- app-cli 保持独立命令（npm `@nuwax-ai/app-cli` 自装）；宿主机形态 UserApp 编排仍在容器内，宿主机进程不需要 app-cli。
