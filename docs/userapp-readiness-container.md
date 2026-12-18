# UserApp 容器状态与业务就绪

`GET /api/v1/userapp/{app_id}/{app_stage}/readiness?user_id={user_id}`
返回只读快照。`app_stage` 为 `dev` 或 `prod`，`user_id` 仍必填。
HTTP 成功与 `code=0000` 表示查询成功，`data.ready` 才表示业务可用。
顶层 `status` 词表：`not_deployed / provisioning / starting / stopping /
stopped / ready / degraded / failed / unknown / unsupported`；其中
`provisioning`（原因码 `COMPUTE_PROVISIONING`）只出现在 `dev`：平台正在
申请/接管 builder 计算资源、业务快照尚未产生，它由平台合并层产出，
app-cli 永不返回。

## 容器状态

现有业务字段不变，`data.container` 独立表达容器控制进度和实际状态：

```json
{
  "ready": false,
  "status": "starting",
  "container": {
    "status": "restarting",
    "operation": {
      "operation_id": "accepted-operation-id",
      "action": "restart",
      "state": "running",
      "stage": "stopping",
      "revision": 3,
      "error_code": null,
      "error_message": null
    }
  }
}
```

| container.status | 含义 |
| --- | --- |
| missing | 没有观察到计算资源，且无已停止意图 |
| starting | 计算资源正在创建、调度或启动 |
| restarting | 当前 Restart 控制操作已受理，尚未完成 |
| stopping | 当前 Stop 控制操作已受理，或实际资源正在退出 |
| running | 计算资源在运行；不保证应用或管理 API 已就绪 |
| stopped | 已停止；Stop 删除计算资源后保留的停止意图也属于此状态 |
| failed | 运行时报告计算资源失败 |
| recovery_required | 当前容器控制操作还有待核验的结果，详情见 operation |
| unknown | 本次无法确认物理状态 |

Restart 的停止、启动、验证阶段均为 `restarting`。物理 Start 当前复用
Restart 协调器，因此也按该真实控制动作展示。应用热部署、应用进程重启
不因此变成容器重启：容器可以 `running`，同时业务 `starting`。顶层
`provisioning` 期间 `container.status` 仍如实反映物理事实（`missing`、
`starting`、`running` 都可能出现），不随业务等待态改名。

容器在跑且容器内 Stop 运行操作已受理未收束时（如 dev 的
`/api/v1/userapp/dev/stop` 停机窗口，含 standby 摘流发布期），顶层
`status=stopping`、`reason_code=STOP_ACCEPTED` 由 app-cli 快照直接产出；
平台侧 Stop 操作记录对顶层状态的改写（合并层兜底）与此一致，收束后回到
`stopped`。未终态 Stop（含 `recovery_required`）优先于容器内 Idle 相位和
代理换代状态；仅在不存在未收束 Stop 时，Idle 才可表示 `stopped`。停止
记录读取或解码失败时返回 `unknown/OBSERVE_INCOMPLETE`，不以旧的就绪或
停止状态代替本轮核验；查询不会修改原记录。

Docker 强制结束进程可能留下非零退出码（例如 137）。当前 Stop 已确认成功、
停止意图仍有效且实例确实未运行时，返回 `stopped`；失败或待核验的 Stop
不能用这条规则掩盖故障，后来实际运行的实例也不会被历史 Stop 显示为停止。
业务编排已明确失败时，顶层为 `failed/ORCHESTRATION_FAILED`，服务级探测明细
保留。启动即失败的服务在 `data.services[]` 中为 `ready=false`、
`reason_code=SERVICE_START_FAILED`，并带可选的
`failure{exit_code, fault, last_output}`（字段取不到时不输出；`attempts`
字段保留，当前不输出）：`fault` 是监督进程的 spawn 错误，`last_output`
是该服务日志文件末尾（最多 4 KiB）。进程启动即退出时监督进程不保留
退出码，`exit_code` 省略——省略不表示退出码为 0，排查以 `fault` 和
`last_output` 为准。编排收束时尚未启动的其它服务为 `stopped`，不代表
这些服务自身有问题。启动失败的服务不在业务探测集合里时（worker 不参与
业务就绪探测），`data.services[]` 补一条同形的 `failed/SERVICE_START_FAILED`
条目，只作诊断列出，不参与顶层可访问性判定。

`SERVICE_START_FAILED` 与 `failure` 由容器内 app-cli 产出。RCoder 服务端
需要先于或不晚于 UserApp 运行时镜像升级，不支持只升级 app-cli；新版
RCoder 读取旧运行容器的快照时没有这两个字段，按原有原因码展示。

`container.operation` 指向当前生命周期、当前 dev/prod 控制头的准确操作，
包括终态 `succeeded / failed / superseded`；未终态为
`pending / running / recovery_required`。操作失败不抹掉当前实际运行状态。
`revision` 只比较同一个 operation_id，不能跨操作或跨环境比较。

新意图可能替换控制头，也可能清除其关联，因此 `operation=null` **不表示**
之前的操作成功。原操作可继续通过
`GET /computer/pod/operations/{app_id}/{operation_id}` 查询。
旧版本没有 `container` 时按未知处理，不能当作未部署。

## 调用方流程

1. 点击容器重启后立即显示处理中；接口仍为异步受理，不增加固定等待。
2. 保存受理结果的 operation_id，再轮询 readiness 或原操作查询接口。
3. 丢弃点击前发起、之后才返回的旧 readiness 请求；轮询尽量串行。
4. `provisioning / starting / restarting / stopping / recovery_required` 时
   展示进度或原因，不因业务 `not_deployed` 或 `provisioning` 自动追加部署，
   不在客户端隐式排队控制请求。`provisioning` 与 `starting` 同属等待态：
   继续轮询即可；业务快照一旦出现（如 `not_deployed`/`ready`），窗口自然
   结束。`provisioning` 持续超过约 60 秒（常规窗口中位 12.5 秒、观测最大
   约 31 秒）时，可展示 `operation_id` 并引导经
   `GET /computer/pod/operations/{app_id}/{operation_id}` 查询原操作。
5. 按关联的原操作终态展示成功/失败，再独立判断业务 ready。
   `ready=false` 本身不授权再次启动或部署；失败后用户仍可显式重试。

查询总预算保持 8 秒。超时使用 `OBSERVE_INCOMPLETE`，保留本次已经完成的
控制信息读取；未观察的物理状态不猜测。查询不唤醒容器、不刷新闲置时间，
也不清锁或推动恢复。它是一次观察，不是后续写请求的准入凭证。

## 调用方与升级

调用方应完整保留错误信封中的 `operation_id` 和 `blocker`，并将容器状态与业务就绪分别展示。

业务重启和容器重启是两个操作；如果调用方确需串联，必须等待第一步原操作成功，不能把 `accepted/pending` 当作完成后马上发第二步。

涉及容器内 app-cli 的修复需要更新容器内二进制，仅更新 RCoder 控制面不能改变存量容器的行为。监督会话代次与部署代次各有用途，仅在证据匹配时归一历史混用记录，不重放未知迁移，不改写历史业务结果。镜像构建、发布和存量容器更新应分别验证。
