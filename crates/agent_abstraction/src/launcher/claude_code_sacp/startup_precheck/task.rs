//! 预检任务的启动与生命周期。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use opentelemetry::trace::TraceContextExt as _;
use tokio::sync::SetOnce;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span, debug, info_span, warn};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::TOTAL_TIMEOUT;
use super::inotify;
use super::model_probe::{ModelFailure, ModelProbeRuntime};
use super::report::{self, LogScope};
use super::state::{ModelOutcome, StartupPrecheckState};
use super::target::{self, ModelEnvSnapshot};

/// 一次构建的结果。失败的原因是构建任务 panic 的信息；失败同样留下，同一个进程里不再重复构建
type Built = Result<Arc<ModelProbeRuntime>, String>;

/// 进程内共享的探测运行时：构建一次，所有启动共用。
#[derive(Default)]
pub(super) struct SharedRuntime {
    /// 构建结果，由构建线程自己写入；写入后常驻
    built: SetOnce<Built>,
    /// 第一个到达的调用方负责启动构建
    started: std::sync::OnceLock<()>,
}

impl SharedRuntime {
    /// 取构建结果，必要时先启动构建。
    ///
    /// 构建 reqwest 客户端要同步读系统根证书，所以放到一个独立的线程上做，不占异步 worker。
    /// 线程不属于任何 runtime，结果也由它自己写入：等待方被取消（预检随 agent 结束）只是不再等；
    /// 启动它的 runtime 关掉也不影响，构建照常跑完，之后的等待方照样拿得到。
    /// 等待仍在预检自己的取消和总超时之内。
    pub(super) async fn get(
        &'static self,
        build: fn() -> ModelProbeRuntime,
    ) -> Result<Arc<ModelProbeRuntime>, String> {
        if self.started.set(()).is_ok() {
            let builder = std::thread::Builder::new();
            let started = builder
                .name("agent-precheck-client".to_owned())
                .spawn(move || {
                    // 只有这一个线程写入；set 失败只可能是重复写入，那时后来者被丢弃
                    let _set = self.built.set(catch_panic(build));
                });
            if let Err(error) = started {
                // 线程没起来就不能让等待方一直等：把失败写成结果
                let _set = self.built.set(Err(format!(
                    "could not start the client build thread: {error}"
                )));
            }
        }
        self.built.wait().await.clone()
    }
}

/// 构建线程 panic 时没有 runtime 替它报 JoinError，所以在这里接住，把 panic 的信息留作结果
fn catch_panic(build: fn() -> ModelProbeRuntime) -> Built {
    match std::panic::catch_unwind(build) {
        Ok(runtime) => Ok(Arc::new(runtime)),
        Err(payload) => Err(payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "client construction panicked".to_owned())),
    }
}

/// 模型探测用的 HTTP 客户端和冷却缓存全进程共用一份
static PROBE_RUNTIME: std::sync::OnceLock<SharedRuntime> = std::sync::OnceLock::new();

/// 取进程内共享的探测运行时，首次调用时构建
pub(super) async fn shared_runtime(
    slot: &'static std::sync::OnceLock<SharedRuntime>,
    build: fn() -> ModelProbeRuntime,
) -> Result<Arc<ModelProbeRuntime>, String> {
    slot.get_or_init(SharedRuntime::default).get(build).await
}

pub(crate) struct StartupPrecheckParams<'a> {
    pub(crate) project_id: &'a str,
    /// 续聊时待恢复的会话
    pub(crate) session_id: Option<&'a str>,
    pub(crate) agent_pid: u32,
    /// agent 子进程的最终环境变量（`{SERVICE_UUID}` 已替换）
    pub(crate) env: &'a HashMap<String, String>,
    /// 代理模式下 agent_runner 持有的真实上游密钥，只用于区分冷却键；直连模式传 None
    pub(crate) proxy_api_key: Option<&'a str>,
    /// 代理模式下真实上游配置的指纹（地址、密钥、鉴权方式和 wire_api）；直连模式传 None。
    /// 没拿到有效代理配置时也是 None，此时冷却不归一化 service UUID。
    pub(crate) proxy_upstream_fingerprint: Option<u64>,
    /// 本次启动注册的代理基址（已替换 service UUID）。最终请求命中它时才套用代理身份；
    /// 自定义环境覆盖成直连地址时为 None 或不匹配。
    pub(crate) proxy_route_base_url: Option<&'a str>,
    pub(crate) service_uuid: Option<&'a str>,
    /// agent 的取消令牌：agent 停止、被取消或退出时预检随之结束
    pub(crate) cancel_token: CancellationToken,
}

/// 一次启动的预检：共享状态加后台任务。
///
/// 启动流程若在拿到 agent 生命周期守卫之前就返回，句柄随作用域 drop 并中止任务；守卫
/// 就位后调用 [`StartupPrecheck::detach`]，任务此后由 agent 的取消令牌结束。
#[derive(Debug)]
pub(crate) struct StartupPrecheck {
    pub(super) state: Arc<StartupPrecheckState>,
    pub(super) task: Option<tokio::task::JoinHandle<()>>,
}

impl StartupPrecheck {
    /// 只做 spawn 和几次环境变量读取，不等待任何探测结果。
    pub(crate) fn start(params: StartupPrecheckParams<'_>) -> Self {
        Self::spawn(params, None, TOTAL_TIMEOUT)
    }

    /// `runtime` 为 None 时用进程级共享的那份；它在后台任务里第一次用到才构建。
    pub(super) fn spawn(
        params: StartupPrecheckParams<'_>,
        runtime: Option<Arc<ModelProbeRuntime>>,
        total_timeout: Duration,
    ) -> Self {
        let StartupPrecheckParams {
            project_id,
            session_id,
            agent_pid,
            env,
            proxy_api_key,
            proxy_upstream_fingerprint,
            proxy_route_base_url,
            service_uuid,
            cancel_token,
        } = params;
        let state = Arc::new(StartupPrecheckState::default());
        let precheck_span = trace_root_span(project_id, session_id, agent_pid);
        let context = PrecheckContext {
            project_id: project_id.to_owned(),
            session_id: session_id.map(str::to_owned),
            agent_pid,
            model_env: ModelEnvSnapshot::from_env(env),
            proxy_api_key: proxy_api_key.map(str::to_owned),
            proxy_upstream_fingerprint,
            proxy_route_base_url: proxy_route_base_url.map(str::to_owned),
            service_uuid: service_uuid.map(str::to_owned),
            cancel_token,
            state: Arc::clone(&state),
            runtime,
            total_timeout,
        };
        let task = rcoder_obs::spawn(run(context).instrument(precheck_span));
        Self {
            state,
            task: Some(task),
        }
    }

    pub(crate) fn state(&self) -> &StartupPrecheckState {
        &self.state
    }

    /// agent 生命周期守卫已就位：预检此后由 agent 的取消令牌接管。
    pub(crate) fn detach(&mut self) {
        self.task = None;
    }
}

impl Drop for StartupPrecheck {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// 预检任务自己的根 span。后台任务不在请求的 span 里，日志却要能按 trace_id 归回那次请求。
///
/// 不能把请求 span 或它的子 span 带进任务：tracing 的 registry 规定父 span 要等所有子 span
/// 关闭后才关闭，预检最长再跑 25 秒，会把这次请求在链路追踪和耗时统计里的时长一并拉长。
/// 所以预检 span 是独立的根 span，只把请求的 trace_id 记成字段（文件日志的顶层据此带出
/// trace_id），再用 OpenTelemetry 的父子关系挂进同一条链路追踪——这层父子不经过 tracing
/// registry，不影响请求 span 的关闭时间。
fn trace_root_span(project_id: &str, session_id: Option<&str>, agent_pid: u32) -> Span {
    let request = Span::current().context();
    let request_is_traced = request.span().span_context().is_valid();
    let span = info_span!(
        parent: Span::none(),
        "agent_startup_precheck",
        trace_id = tracing::field::Empty,
        project_id,
        session_id = session_id.unwrap_or("-"),
        agent_pid,
    );
    // 当前线程不在任何请求里，或 subscriber 没装 OpenTelemetry 层：没有可带的 trace，日志照常记
    if request_is_traced {
        span.record(
            "trace_id",
            tracing::field::display(request.span().span_context().trace_id()),
        );
        if let Err(error) = span.set_parent(request) {
            debug!(
                ?error,
                "agent startup precheck span could not join the request trace"
            );
        }
    }
    span
}

struct PrecheckContext {
    project_id: String,
    session_id: Option<String>,
    agent_pid: u32,
    model_env: ModelEnvSnapshot,
    proxy_api_key: Option<String>,
    proxy_upstream_fingerprint: Option<u64>,
    proxy_route_base_url: Option<String>,
    service_uuid: Option<String>,
    cancel_token: CancellationToken,
    state: Arc<StartupPrecheckState>,
    runtime: Option<Arc<ModelProbeRuntime>>,
    total_timeout: Duration,
}

impl PrecheckContext {
    fn scope(&self) -> LogScope<'_> {
        LogScope {
            project_id: &self.project_id,
            session_id: self.session_id.as_deref(),
            agent_pid: self.agent_pid,
        }
    }
}

async fn run(context: PrecheckContext) {
    // inotify 只是一次系统调用，不看 agent 状态也不受取消影响，先做：agent 刚起来就被
    // 停掉时，这一项的结论也已经在共享状态里
    let inotify = inotify::probe();
    context.state.record_inotify(inotify.clone());
    report::inotify(&context.scope(), &inotify);

    tokio::select! {
        biased;
        _ = context.cancel_token.cancelled() => {
            let snapshot = context.state.snapshot();
            debug!(
                "[DIAG] agent startup precheck cancelled with the agent: {}, {}",
                snapshot.summary(),
                context.scope()
            );
        }
        outcome = tokio::time::timeout(context.total_timeout, probe_model(&context)) => {
            if outcome.is_err() {
                // 请求自带 20 秒超时，走到这里说明它仍超出了预检总预算
                context.state.record_model_timed_out();
                warn!(
                    "[DIAG] agent startup precheck exceeded its {}ms budget: {}, {}. 提示：模型探测未在预检预算内完成，见 model_probe 的原因码。",
                    context.total_timeout.as_millis(),
                    context.state.snapshot().summary(),
                    context.scope()
                );
            }
        }
    }
}

async fn probe_model(context: &PrecheckContext) {
    let target = match target::resolve(&context.model_env) {
        Ok(target) => target,
        Err(reason) => {
            context
                .state
                .record_model(ModelOutcome::Skipped(reason.clone()));
            report::model_skipped(&context.scope(), reason);
            return;
        }
    };
    let uses_proxy_route = context
        .proxy_route_base_url
        .as_deref()
        .is_some_and(|base_url| target::request_uses_base(&target, base_url));
    let (credential, service_uuid, upstream_identity) = if uses_proxy_route {
        (
            context
                .proxy_api_key
                .as_deref()
                .unwrap_or(target.api_key.as_str()),
            context.service_uuid.as_deref(),
            context.proxy_upstream_fingerprint,
        )
    } else {
        (target.api_key.as_str(), None, None)
    };
    let runtime = match &context.runtime {
        Some(runtime) => Arc::clone(runtime),
        None => match shared_runtime(&PROBE_RUNTIME, ModelProbeRuntime::production).await {
            Ok(runtime) => runtime,
            Err(error) => {
                context
                    .state
                    .record_model(ModelOutcome::Failed(ModelFailure::ProbeUnavailable));
                report::model_unavailable(
                    &context.scope(),
                    &format!("probe runtime initialization failed: {error}"),
                );
                return;
            }
        },
    };
    let Some((source, report)) = runtime
        .probe(&target, credential, service_uuid, upstream_identity)
        .await
    else {
        context
            .state
            .record_model(ModelOutcome::Failed(ModelFailure::ProbeUnavailable));
        report::model_unavailable(
            &context.scope(),
            runtime
                .probe_unavailable_reason()
                .unwrap_or("probe http client is unavailable"),
        );
        return;
    };
    let outcome = match &report.failure {
        None => ModelOutcome::Ok,
        Some(failure) => ModelOutcome::Failed(failure.kind),
    };
    context.state.record_model(outcome);
    report::model(&context.scope(), &target, source, &report);
}
