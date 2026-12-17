//! 服务启动失败证据采集：supervisord 进程退出状态 + 服务日志末尾。
//!
//! 只在编排启动失败路径调用：短预算读 XML-RPC 进程信息与本地日志尾部，
//! 任一读取失败都降级为 None，不阻塞/不掩盖原始启动错误。

use std::path::Path;
use std::time::Duration;

use anyhow::Error;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::safe_program_token;
use crate::manifest::ServiceSpec;
use crate::orchestration::start_failure::StartFailureRecord;

const EXIT_STATUS_PROBE_BUDGET: Duration = Duration::from_millis(500);
const LOG_READ_BUDGET: Duration = Duration::from_millis(800);
const FAULT_MAX_BYTES: usize = 1024;
const LAST_OUTPUT_MAX_BYTES: usize = 4096;

/// 本代最近一次服务启动失败的证据槽：编排失败路径写入，server 循环在
/// `orchestrate` 返回错误后取走并转存进 `ServerState`，供就绪快照透出。
#[derive(Default)]
pub(super) struct StartFailureSlot(std::sync::Mutex<Option<StartFailureRecord>>);

impl StartFailureSlot {
    /// 换入新值并交还旧值（存入、取走、清除共用）。
    fn replace(&self, record: Option<StartFailureRecord>) -> Option<StartFailureRecord> {
        std::mem::replace(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            record,
        )
    }
}

impl super::SupervisordHost {
    pub(super) fn store_start_failure(&self, record: StartFailureRecord) {
        self.start_failure.replace(Some(record));
    }

    /// 新一轮编排开始即作废上一轮的证据。
    pub(super) fn clear_start_failure(&self) {
        self.start_failure.replace(None);
    }

    pub(crate) fn take_start_failure(&self) -> Option<StartFailureRecord> {
        self.start_failure.replace(None)
    }

    pub(super) async fn collect_start_failure(
        &self,
        spec: &ServiceSpec,
        name: &str,
        error: &Error,
        log_dir: &Path,
    ) -> StartFailureRecord {
        let exit_code = self
            .client
            .process_info_until(name, tokio::time::Instant::now() + EXIT_STATUS_PROBE_BUDGET)
            .await
            .ok()
            .and_then(|info| reported_exit_code(&info));
        let service_log = log_dir
            .join("services")
            .join(format!("{}.log", safe_program_token(&spec.service_id)));
        let last_output = tokio::time::timeout(
            LOG_READ_BUDGET,
            read_log_tail(&service_log, LAST_OUTPUT_MAX_BYTES),
        )
        .await
        .ok()
        .flatten();
        StartFailureRecord {
            service_id: spec.service_id.clone(),
            failure: shared_types::UserAppServiceFailure {
                exit_code,
                attempts: None,
                fault: Some(truncate_utf8(&format!("{error:#}"), FAULT_MAX_BYTES)),
                last_output,
            },
        }
    }
}

/// 读文件末尾至多 `limit` 字节（UTF-8 lossy）。文件不存在/为空/读取失败 → None。
async fn read_log_tail(path: &Path, limit: usize) -> Option<String> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let start = len.saturating_sub(limit as u64);
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
    }
    let mut buf = Vec::with_capacity(limit);
    file.take(limit as u64).read_to_end(&mut buf).await.ok()?;
    let text = String::from_utf8_lossy(&buf);
    let text = if start > 0 {
        text.split_once('\n')
            .map_or_else(|| text.clone(), |(_, rest)| rest.into())
    } else {
        text
    };
    let cleaned = strip_ansi(&text);
    let trimmed = cleaned.trim_end();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// supervisord 对"启动即退出"把 exitstatus 置 None，随后进入的 BACKOFF/FATAL
/// 都沿用它，XML-RPC 又用 0 顶替 None，无法与真实 exit 0 区分（startretries=0
/// 时 `startProcess` 报 SPAWN_ERROR 的那一刻已经是 FATAL）。只有进程活过
/// startsecs 后退出的 EXITED 终态才带真实退出码。
fn reported_exit_code(info: &crate::xmlrpc::SupervisordProcessInfo) -> Option<i32> {
    if info.statename != Some(crate::xmlrpc::SupervisorProcessState::Exited) {
        return None;
    }
    info.exitstatus
        .and_then(|status| i32::try_from(status).ok())
}

/// 去掉日志里的 ANSI CSI 转义序列（app-cli tracing 彩色行会混进服务日志）。
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process_info(
        state: u8,
        statename: &str,
        exitstatus: i64,
    ) -> crate::xmlrpc::SupervisordProcessInfo {
        serde_json::from_value(serde_json::json!({
            "group": "app-svc-web",
            "name": "app-svc-web",
            "state": state,
            "statename": statename,
            "exitstatus": exitstatus,
        }))
        .expect("process info")
    }

    #[test]
    fn exited_process_reports_its_real_exit_status() {
        assert_eq!(reported_exit_code(&process_info(100, "EXITED", 1)), Some(1));
        assert_eq!(
            reported_exit_code(&process_info(100, "EXITED", -15)),
            Some(-15)
        );
        assert_eq!(
            reported_exit_code(&process_info(100, "EXITED", i64::from(i32::MAX) + 1)),
            None
        );
    }

    /// 启动即退出后 supervisord 把 exitstatus 置 None、XML-RPC 以 0 顶替：
    /// BACKOFF 和 FATAL 上的 0 都不是真实退出码（镜像内 supervisord 4.2.5 实测）。
    #[test]
    fn quick_exit_states_never_report_the_placeholder_zero() {
        assert_eq!(reported_exit_code(&process_info(30, "BACKOFF", 0)), None);
        assert_eq!(reported_exit_code(&process_info(200, "FATAL", 0)), None);
    }

    #[test]
    fn non_terminal_states_do_not_report_exit_status() {
        assert_eq!(reported_exit_code(&process_info(10, "STARTING", 0)), None);
        assert_eq!(reported_exit_code(&process_info(20, "RUNNING", 0)), None);
    }

    /// 走真实 XML-RPC 解码的采集：supervisord 对启动即退出的服务回 FATAL、
    /// exitstatus 为占位 0，不得报成退出码 0；日志尾部取服务自己的日志文件。
    #[cfg(unix)]
    #[tokio::test]
    async fn collect_reports_quick_exit_without_exit_code_and_with_log_tail() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("rpc.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            let size = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.contains("supervisor.getProcessInfo"));
            assert!(request.contains("app-svc-web"));
            let body = r"<methodResponse><params><param><value><struct>
                <member><name>group</name><value><string>app-svc-web</string></value></member>
                <member><name>name</name><value><string>app-svc-web</string></value></member>
                <member><name>statename</name><value><string>FATAL</string></value></member>
                <member><name>state</name><value><int>200</int></value></member>
                <member><name>exitstatus</name><value><int>0</int></value></member>
                </struct></value></param></params></methodResponse>";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let host = super::super::SupervisordHost::protocol_fixture(
            socket,
            root.path().join("dynamic.conf"),
        );
        let log_dir = root.path().join("logs");
        std::fs::create_dir_all(log_dir.join("services")).unwrap();
        std::fs::write(
            log_dir.join("services").join("web.log"),
            "listening on 3000\nError: Cannot find module './config'\n",
        )
        .unwrap();
        let mut spec = workspace_manifest::load_release_lock(include_str!(
            "../../../../workspace-manifest/tests/fixtures/lock_v1.toml"
        ))
        .unwrap()
        .services
        .remove(0);
        spec.service_id = "web".into();

        let record = host
            .collect_start_failure(
                &spec,
                "app-svc-web",
                &anyhow::anyhow!("SPAWN_ERROR: app-svc-web"),
                &log_dir,
            )
            .await;
        server.await.unwrap();

        assert_eq!(record.service_id, "web");
        assert_eq!(
            record.failure.exit_code, None,
            "the placeholder zero is not an exit code"
        );
        assert_eq!(record.failure.attempts, None);
        assert_eq!(
            record.failure.fault.as_deref(),
            Some("SPAWN_ERROR: app-svc-web")
        );
        assert_eq!(
            record.failure.last_output.as_deref(),
            Some("listening on 3000\nError: Cannot find module './config'")
        );
    }

    #[test]
    fn strip_ansi_removes_csi_color_sequences() {
        let raw = "\u{1b}[2m2026-12-16T08:11:20Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m msg";
        assert_eq!(strip_ansi(raw), "2026-12-16T08:11:20Z  INFO msg");
    }

    #[test]
    fn truncate_utf8_respects_boundary() {
        let text = "错".repeat(10); // 30 bytes
        let truncated = truncate_utf8(&text, 8);
        assert!(truncated.len() <= 8);
        assert!(text.starts_with(&truncated));
    }

    #[tokio::test]
    async fn read_log_tail_keeps_tail_and_skips_partial_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        let mut content = String::from("old line\n");
        content.push_str(&"x".repeat(200));
        content.push('\n');
        content.push_str("last error line\n");
        std::fs::write(&path, content).unwrap();
        let tail = read_log_tail(&path, 64).await.expect("tail");
        assert!(tail.ends_with("last error line"));
        assert!(tail.len() <= 64);
        assert!(!tail.contains("old line"));
    }
}
