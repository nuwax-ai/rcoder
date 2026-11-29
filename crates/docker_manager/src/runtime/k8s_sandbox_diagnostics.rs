//! 沙箱 Pod 的诊断读取：主容器的日志与相关的 K8s 事件。
//!
//! OpenSandbox 门面的 diagnostics 接口用（上游 `services/k8s/k8s_diagnostics.py` 的两个读取）；
//! E2B 门面不调用。只读，不改任何资源。

use k8s_openapi::api::core::v1::Event;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use kube::Api;

use super::k8s_sandbox::{SandboxK8s, SandboxK8sError};

/// `metav1.Time` 的 wire 格式（`k8s-openapi` 的序列化写法，秒级）。
const TIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%SZ";
/// `metav1.MicroTime` 的 wire 格式（微秒级）。
const MICRO_TIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.6fZ";

/// 与 Pod 相关的一条 K8s 事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPodEvent {
    /// 依次取 `lastTimestamp`、`eventTime`、`firstTimestamp` 里第一个有的。
    pub timestamp: Option<String>,
    /// `Normal` / `Warning`。
    pub kind: Option<String>,
    pub reason: Option<String>,
    pub message: Option<String>,
}

impl From<Event> for SandboxPodEvent {
    fn from(event: Event) -> Self {
        let seconds = |time: &k8s_openapi::apimachinery::pkg::apis::meta::v1::Time| {
            wire_time(TIME_FORMAT, time.0)
        };
        let micros = |time: &MicroTime| wire_time(MICRO_TIME_FORMAT, time.0);
        Self {
            timestamp: event
                .last_timestamp
                .as_ref()
                .map(seconds)
                .or_else(|| event.event_time.as_ref().map(micros))
                .or_else(|| event.first_timestamp.as_ref().map(seconds)),
            kind: event.type_,
            reason: event.reason,
            message: event.message,
        }
    }
}

/// 按格式串输出时间；格式串是写死的合法值，出错时退回 jiff 的默认写法（同为 RFC 3339 UTC）。
fn wire_time(format: &str, time: k8s_openapi::jiff::Timestamp) -> String {
    k8s_openapi::jiff::fmt::strtime::format(format, time).unwrap_or_else(|_| time.to_string())
}

fn err(context: &str, source: impl std::fmt::Display) -> SandboxK8sError {
    SandboxK8sError(format!("{context}: {source}"))
}

impl SandboxK8s {
    /// Pod 主容器的日志：最后 `tail_lines` 行，每行以 K8s 加的时间戳开头。
    /// `Ok(None)` = Pod（或容器）已经不在。
    pub async fn pod_logs(
        &self,
        name: &str,
        tail_lines: i64,
    ) -> Result<Option<String>, SandboxK8sError> {
        let params = kube::api::LogParams {
            tail_lines: Some(tail_lines),
            timestamps: true,
            ..Default::default()
        };
        let (client, namespace) = self.api_handle();
        let pods = Api::<k8s_openapi::api::core::v1::Pod>::namespaced(client.clone(), namespace);
        match pods.logs(name, &params).await {
            Ok(text) => Ok(Some(text)),
            Err(kube::Error::Api(response)) if response.code == 404 => Ok(None),
            Err(error) => Err(err("get pod logs", error)),
        }
    }

    /// 与 Pod 相关的事件（`involvedObject.name=<Pod 名>`），最多 `limit` 条，顺序是 API 给的。
    pub async fn pod_events(
        &self,
        name: &str,
        limit: u32,
    ) -> Result<Vec<SandboxPodEvent>, SandboxK8sError> {
        let params = kube::api::ListParams::default()
            .fields(&format!("involvedObject.name={name}"))
            .limit(limit);
        let (client, namespace) = self.api_handle();
        let events = Api::<Event>::namespaced(client.clone(), namespace)
            .list(&params)
            .await
            .map_err(|error| err("list pod events", error))?;
        Ok(events
            .items
            .into_iter()
            .map(SandboxPodEvent::from)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use k8s_openapi::api::core::v1::Event;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, Time};
    use k8s_openapi::jiff::Timestamp;

    use super::SandboxPodEvent;

    fn seconds(text: &str) -> Time {
        Time(Timestamp::from_str(text).expect("valid timestamp"))
    }

    fn micros(text: &str) -> MicroTime {
        MicroTime(Timestamp::from_str(text).expect("valid timestamp"))
    }

    fn event(
        last_timestamp: Option<&str>,
        event_time: Option<&str>,
        first_timestamp: Option<&str>,
    ) -> Event {
        Event {
            last_timestamp: last_timestamp.map(seconds),
            event_time: event_time.map(micros),
            first_timestamp: first_timestamp.map(seconds),
            type_: Some("Warning".to_string()),
            reason: Some("BackOff".to_string()),
            message: Some("Back-off restarting failed container".to_string()),
            ..Default::default()
        }
    }

    /// 时间戳依次取 lastTimestamp、eventTime、firstTimestamp；两种时间各按自己的 wire 格式输出。
    #[test]
    fn event_timestamp_takes_the_first_one_present_in_its_wire_format() {
        let cases = [
            (
                event(
                    Some("2026-01-01T00:00:02Z"),
                    Some("2026-01-01T00:00:01Z"),
                    None,
                ),
                Some("2026-01-01T00:00:02Z"),
            ),
            (
                event(None, Some("2026-01-01T00:00:01.123456Z"), None),
                Some("2026-01-01T00:00:01.123456Z"),
            ),
            (
                event(None, Some("2026-01-01T00:00:01Z"), None),
                Some("2026-01-01T00:00:01.000000Z"),
            ),
            (
                event(None, None, Some("2026-01-01T00:00:00Z")),
                Some("2026-01-01T00:00:00Z"),
            ),
            (event(None, None, None), None),
        ];
        for (event, expected) in cases {
            assert_eq!(SandboxPodEvent::from(event).timestamp.as_deref(), expected);
        }
    }

    #[test]
    fn event_keeps_type_reason_and_message_as_they_are() {
        let mapped = SandboxPodEvent::from(event(None, None, None));
        assert_eq!(mapped.kind.as_deref(), Some("Warning"));
        assert_eq!(mapped.reason.as_deref(), Some("BackOff"));
        assert_eq!(
            mapped.message.as_deref(),
            Some("Back-off restarting failed container")
        );

        let bare = SandboxPodEvent::from(Event::default());
        assert_eq!(
            (bare.kind, bare.reason, bare.message),
            (None, None, None),
            "缺的字段保持为空，由调用方决定怎么显示"
        );
    }
}
