# 文件服务（file-server）

file-server 是 RCoder 的文件/工作区/Git/构建/技能服务：一个独立的 Rust crate（`crates/file-server`），既能嵌入 rcoder 主服务同源提供，也能作为独立服务运行并经 npm 分发（`@nuwax-ai/file-server`）。

## 能力域

file-server 的接口按域组织（路由组装在 `crates/file-server/src/routes/mod.rs`）：

| 域 | 能力 |
|---|---|
| `/api/project` | 项目与文件工作区：内容读写、创建/删除/复制、上传（单文件/批量/附件/整项目 zip）、代码全量或指定更新、**版本备份/回滚/导出/按版本读**、技能推送 |
| `/api/git` | Git 域：读（分支/标签/日志/文件内容/状态）+ 写（init/add/commit/discard/diff/reset/checkout/revert）+ 引用管理 |
| `/api/build` | 构建与开发服务：dev server 生命周期（start/stop/restart/list/keep-alive）、构建执行、构建错误解析、日志获取 |
| `/api/computer` | Computer Agent 工作区：文件浏览/检索/执行命令/包管理/归档下载/workspace 创建与模板初始化/静态托管 |
| `/api/page` | 预览页静态文件服务 |

UserApp 专属域拆分在独立 crate `file-server-userapp`（`/api/v1/userapp/*` 子树）：UserApp 构建任务（含 SSE 事件流与取消）、文件族、dev server 管理、日志查询/流、构建制品下载——详见[UserApp 应用管理](userapp.md)。

各域接口的完整定义以运行时 OpenAPI 文档为准（`/api/docs`，file-server 双面之一）。

## 三种消费形态

同一套 file-server 代码有三种存在方式：

1. **rcoder 主服务内嵌**：路由与 rcoder 主端口同源合并挂载（含 workspace 解析器注入），rcoder 的文件相关接口全部由它承载。
2. **独立服务 / npm 分发**：`@nuwax-ai/file-server` npm 包（包装器 + 平台二进制），可脱离 rcoder 单独部署，例如作为 Electron 应用的本地文件后端。
3. **file-server-proxy 分流**：`:60000` 入口按策略把请求分流到 Rust file-server（默认 `all_rust` 策略）或预留的 TS 旧实现上游——存量调用方无需改端口即可平滑切换到 Rust 实现。

agent 容器内同样内嵌 file-server（开关控制），容器侧的文件操作与本进程无差别。

### 沙箱文件管理端点（`/api/sandbox-files/*`）

沙箱文件管理（云电脑文件管理界面）的 12 个已登记端点只有 TS `nuwax-file-server` 实现，由 agent 镜像内随容器启动的 TS（`:60001`）提供（1.6.8 已包含）。这组端点**按进程角色定向，先于全局策略**，其余 Computer / Git / UserApp 路径不受影响：

| 进程角色 | 请求去向 |
|---|---|
| rcoder 主实例（默认 `main_instance`，可在 `file_server_proxy.role` 指定） | Rust 转发层：按 `x-user-id` 定位或唤醒**该用户自己的** Computer agent 容器并原样流式转发（容器不在时自动经 ensure 拉起） |
| agent 容器（固定 `managed_agent`） | 容器内本地 TS（全局策略为 `all_rust` 时也一样） |
| 独立 npm 二进制（固定 `standalone`） | 本地 TS |

- 主实例不在本地服务这组端点，也不回落到主实例的 TS 或共享目录；TS 以 agent 容器内的 `/home/user` 为根，路径都是相对根目录的相对路径。
- 请求必须能定位用户：优先 `x-user-id`，也接受 `userId` query（与现有转发定位规则一致）；两者都没有或标识非法返回 400。
- 目标暂时无法确认（容器启动中、卷状态读取失败、迁移进行中、工作负载刚换代）返回带 `Retry-After` 的可重试 503；agent 内 TS 不具备这组端点（版本过旧）返回 502 `ERR_BACKEND_ERROR`。
- 变更类请求在目标就绪后取得该用户的迁移写准入再派发，与卷切换/回滚的排空互斥。
- 文件访问会刷新该用户 agent 的闲置计时；只有文件访问（没有会话）拉起的容器同样会被闲置回收。
- 选中 Rust 上游的路径仍受 60000 入口的路径白名单约束（按段精确匹配，不带尾斜杠）。

## workspace manifest（两级模型）

UserApp 的 workspace 用两级 manifest 描述构建与启动配置：

- `workspace.manifest.toml`：workspace 级（多项目布局、公共配置）
- `project.manifest.toml`：项目级（单个项目的构建/启动命令等）

**边界**：manifest 只描述"这个项目如何构建与运行"，不包含镜像、资源限额、Secret、端口分配——那些属于平台策略，由 UserApp 管理面（`update` / `start` 等接口）管理。类型定义见 `workspace-manifest` crate。

## 开发服务器（dev server）

`/api/build` 域提供 dev server 生命周期管理：对 Vite/Next 等前端项目启动带热更新的开发服务器、查询端口与框架信息、保活与停止。开发模式下访问开发服务器的流量经代理直达容器内 dev server，热更新（WebSocket）透传。

## 共享技能视图的并发更新

项目技能视图与 manifest 的更新使用 `.view.lock` 文件上的 OS 排他锁。锁文件长期保留；释放句柄或进程退出即释放锁，磁盘上的旧 token 不会阻止新进程获取锁。不要手工删除或替换正在使用的锁文件。

从按 token/mtime 接管锁的旧版本升级时，同一项目目录的旧写入进程须全部退出，再启用新版本写入。旧实现会删除或替换锁文件，不识别 OS 锁，因此不能让两种锁协议在同一共享目录混跑。此要求仅针对技能视图写入者，不要求删除业务数据或重建 UserApp。

多副本共享文件系统需要验证跨进程、跨节点的文件锁语义；本地文件系统的组件测试不代表 CephFS 等共享存储已验收。

## 相关文档

- [UserApp 应用管理](userapp.md)：file-server-userapp 域与构建发布链
- [架构总览](../architecture/overview.md)：file-server 家族的 crate 划分
- [宿主机形态](../deployment/host.md)：单机形态下的文件根目录约定
