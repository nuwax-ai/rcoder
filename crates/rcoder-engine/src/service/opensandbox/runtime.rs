//! 核心用到的运行时与探测能力。生产实现是 `SandboxK8s` + HTTP 客户端；用例里换成替身，
//! 核心的逻辑（预算、失败分类、回收）不需要集群就能测。

use std::sync::Arc;
use std::time::Duration;

use docker_manager::runtime::k8s_sandbox::{SandboxK8s, SandboxPodParams, SandboxPodStatus};

/// 失败原因只带上下文文本：核心按文本分类（配额拒绝）并写日志，不向调用方透传。
#[async_trait::async_trait]
pub trait OpensandboxRuntime: Send + Sync {
    async fn create_pod(&self, params: &SandboxPodParams) -> Result<(), String>;
    /// `Ok(None)` = Pod 不存在。
    async fn pod_status(&self, name: &str) -> Result<Option<SandboxPodStatus>, String>;
    /// 返回 Pod 是否真的被删了（不存在 = false）。
    async fn delete_pod(&self, name: &str) -> Result<bool, String>;
    /// 把运行中 Pod 的 `activeDeadlineSeconds` 改成 `seconds`（从 Pod 启动起算）。
    /// K8s 只允许往下调：往大调会被 API server 拒绝，返回 `Err`。
    async fn patch_pod_deadline(&self, name: &str, seconds: i64) -> Result<(), String>;
    /// 发一个 GET；返回状态码。连不上、超时都是 `Err`。
    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<u16, String>;
    /// 发一个带原始请求体的 POST；返回状态码。连不上、超时都是 `Err`。
    /// `timeout` 覆盖整个请求：就绪探测用几秒，租户 env 文件的上传给得宽一些。
    async fn post(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<u16, String>;
    /// Pod 主容器日志的最后 `tail_lines` 行（K8s 加的时间戳在前）。`Ok(None)` = Pod 不在。
    async fn pod_logs(&self, name: &str, tail_lines: i64) -> Result<Option<String>, String>;
    /// 与 Pod 相关的 K8s 事件，一行一条，最多 `limit` 条，顺序是 API 给的。
    async fn pod_events(&self, name: &str, limit: u32) -> Result<Vec<String>, String>;
}

/// 就绪探测单次请求的上限：Pod IP 要么很快应答，要么此刻就是不通。
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub struct K8sOpensandboxRuntime {
    k8s: SandboxK8s,
}

impl K8sOpensandboxRuntime {
    /// 探测走进程级共享的探测客户端：不走代理、不跟随重定向，只打沙箱 Pod 的 IP
    /// （沙箱侧的 3xx 不得让 rcoder 进程向别处发请求）。
    pub fn new(k8s: SandboxK8s) -> Self {
        Self { k8s }
    }

    pub fn shared(self) -> Arc<dyn OpensandboxRuntime> {
        Arc::new(self)
    }
}

#[async_trait::async_trait]
impl OpensandboxRuntime for K8sOpensandboxRuntime {
    async fn create_pod(&self, params: &SandboxPodParams) -> Result<(), String> {
        self.k8s
            .create_pod(params)
            .await
            .map_err(|error| error.to_string())
    }

    async fn pod_status(&self, name: &str) -> Result<Option<SandboxPodStatus>, String> {
        self.k8s
            .pod_status(name)
            .await
            .map_err(|error| error.to_string())
    }

    async fn delete_pod(&self, name: &str) -> Result<bool, String> {
        self.k8s
            .delete_pod(name)
            .await
            .map_err(|error| error.to_string())
    }

    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<u16, String> {
        let mut request = crate::http_client::probe_client()
            .get(url)
            .timeout(PROBE_TIMEOUT);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request
            .send()
            .await
            .map_err(|error| format!("{url}: {error}"))?;
        Ok(response.status().as_u16())
    }

    async fn post(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<u16, String> {
        let mut request = crate::http_client::probe_client()
            .post(url)
            .timeout(timeout);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request
            .body(body)
            .send()
            .await
            .map_err(|error| format!("{url}: {error}"))?;
        Ok(response.status().as_u16())
    }

    async fn patch_pod_deadline(&self, name: &str, seconds: i64) -> Result<(), String> {
        self.k8s
            .patch_pod_deadline(name, seconds)
            .await
            .map_err(|error| error.to_string())
    }

    async fn pod_logs(&self, name: &str, tail_lines: i64) -> Result<Option<String>, String> {
        self.k8s
            .pod_logs(name, tail_lines)
            .await
            .map_err(|error| error.to_string())
    }

    async fn pod_events(&self, name: &str, limit: u32) -> Result<Vec<String>, String> {
        let events = self
            .k8s
            .pod_events(name, limit)
            .await
            .map_err(|error| error.to_string())?;
        Ok(events.iter().map(super::diagnostics::event_line).collect())
    }
}
