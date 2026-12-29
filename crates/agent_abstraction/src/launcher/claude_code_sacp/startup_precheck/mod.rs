//! Agent 启动预检：只做诊断，不参与启动裁决。
//!
//! agent 子进程 spawn 之后，在后台任务里做两项探测，结果写日志并放进共享状态，供初始化
//! 超时的报错附带（见 `launch_spawn::wait_for_session_id`）：
//!
//! - **inotify**：以 agent_runner 自己的用户（目前与 agent 相同）创建并立即关闭一个
//!   inotify 实例。errno 为 EMFILE 说明该用户的 inotify 实例配额已满——宿主机
//!   `fs.inotify.max_user_instances` 按 uid 计、全主机所有容器共享。
//! - **模型**：用 rig-core 按 agent 实际使用的协议、地址、密钥和模型名发一次最小的对话
//!   补全，按类别记录失败原因（连接被拒 / 超时 / 域名解析 / 401 / 404 / 429 / 3xx / 应答超限 /
//!   其它）。请求不跟随跳转，应答最多读 64 KiB；日志里的服务端文本只取结构化的错误字段。
//!   agent 选的 provider 预检不支持时不去猜，记为跳过。
//!
//! 预检不影响 agent 启动：探测失败只记日志；启动路径上不等待预检；任务随 agent 的取消
//! 令牌结束，自身另有总超时。模型接口是客户的真实接口，同一（地址、模型、密钥）在冷却
//! 窗口内只探测一次，并发启动共用同一个结果。

mod cooldown;
mod inotify;
mod model_probe;
mod report;
mod state;
mod target;
mod task;

#[cfg(test)]
mod tests;

use std::time::Duration;

#[cfg(test)]
pub(super) use inotify::{InotifyFailureKind, InotifyOutcome};
#[cfg(test)]
pub(super) use state::ModelOutcome;
pub(super) use state::{PrecheckSnapshot, StartupPrecheckState};
pub(crate) use target::proxy_upstream_fingerprint;
pub(super) use task::{StartupPrecheck, StartupPrecheckParams};

/// 预检的总预算。模型请求自身的 20 秒超时（`model_probe::REQUEST_TIMEOUT`）在它之内，
/// 所以正常情况下永远走不到这里，它只是兜底。
const TOTAL_TIMEOUT: Duration = Duration::from_secs(25);
/// 同一（协议、地址规则、地址、模型、密钥身份、代理上游身份）在这个窗口内复用最近一次模型探测结果
const MODEL_PROBE_COOLDOWN: Duration = Duration::from_secs(30);
