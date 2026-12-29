//! 启动预检的测试：探测目标解析、模型探测的请求与错误分类、冷却去重、任务生命周期。
//!
//! 模型接口用本地最小 HTTP 服务回放：成功、各种状态码、挂起不应答、连上即断。

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use shared_types::error_codes::PrecheckVerdict;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::cooldown::{ModelProbeCooldown, ProbeSource};
use super::inotify::{InotifyFailureKind, InotifyOutcome};
use super::model_probe::{
    ModelFailure, ModelProbeReport, ModelProbeRuntime, RequestTargetError, build_probe_client,
    classify_transport, cut, probe_once, redact, retarget,
};
use super::state::{ModelOutcome, PrecheckSnapshot, StartupPrecheckState};
use super::target::{
    CooldownKey, ModelEnvSnapshot, ModelProbeSkip, ModelProbeTarget, ProbeProtocol, UrlRule,
    proxy_upstream_fingerprint, request_uses_base, resolve,
};
use super::task::{SharedRuntime, shared_runtime};
use super::{StartupPrecheck, StartupPrecheckParams};

const OPENAI_COMPLETION_OK: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const ANTHROPIC_MESSAGE_OK: &str = r#"{"type":"message","id":"msg_1","model":"m","role":"assistant","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1},"content":[{"type":"text","text":"hi"}]}"#;
const OPENAI_RESPONSES_OK: &str = r#"{"id":"resp_1","object":"response","created_at":0,"status":"completed","model":"m","output":[{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hi","annotations":[]}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}"#;
const COOLDOWN: Duration = Duration::from_millis(400);

// ---------------------------------------------------------------------------
// 探测目标解析
// ---------------------------------------------------------------------------

fn env(pairs: &[(&str, &str)]) -> ModelEnvSnapshot {
    ModelEnvSnapshot::from_env(
        &pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
    )
}

/// 线上 nuwaxcode agent 的环境：两族变量都配了，靠 OPENCODE_MODEL 的前缀选协议
fn production_like_env(opencode_model: &str) -> ModelEnvSnapshot {
    env(&[
        ("OPENAI_BASE_URL", "http://10.0.0.1:9000/api/proxy/model"),
        ("OPENAI_API_KEY", "ak-openai"),
        ("OPENCODE_MODEL", opencode_model),
        ("ANTHROPIC_BASE_URL", "http://10.0.0.1:9000/api/proxy/model"),
        ("ANTHROPIC_API_KEY", "ak-anthropic"),
        ("ANTHROPIC_MODEL", "deepseek-v4.1-flash-1017"),
    ])
}

#[test]
fn opencode_model_prefix_selects_the_openai_compatible_endpoint() {
    let target = resolve(&production_like_env(
        "openai-compatible/deepseek-v4.1-flash-1017",
    ))
    .unwrap();
    assert_eq!(target.protocol, ProbeProtocol::OpenAiCompatible);
    assert_eq!(target.base_url, "http://10.0.0.1:9000/api/proxy/model");
    assert_eq!(target.model, "deepseek-v4.1-flash-1017");
    assert_eq!(target.api_key, "ak-openai");
}

#[test]
fn opencode_model_prefix_selects_the_anthropic_endpoint() {
    let target = resolve(&production_like_env("anthropic/claude-sonnet-5")).unwrap();
    assert_eq!(target.protocol, ProbeProtocol::Anthropic);
    assert_eq!(target.base_url, "http://10.0.0.1:9000/api/proxy/model");
    assert_eq!(target.model, "claude-sonnet-5");
    assert_eq!(target.api_key, "ak-anthropic");
}

/// 模型名自己带斜杠（OpenRouter 等）时只去掉最外层的 provider 前缀
#[test]
fn only_the_provider_prefix_is_stripped_from_the_model_name() {
    let target = resolve(&production_like_env(
        "openai-compatible/anthropic/claude-sonnet-5",
    ))
    .unwrap();
    assert_eq!(target.model, "anthropic/claude-sonnet-5");
}

/// claude-code-acp 的环境：只有 ANTHROPIC_*，没有 OPENCODE_MODEL。Claude Code 请求的是
/// `{地址}/v1/messages`，与 `anthropic-compatible` 同一条路径
#[test]
fn anthropic_only_env_resolves_without_opencode_model() {
    let target = resolve(&env(&[
        ("ANTHROPIC_BASE_URL", "https://models.example.com"),
        ("ANTHROPIC_API_KEY", "sk-ant"),
        ("ANTHROPIC_MODEL", "claude-sonnet-5"),
    ]))
    .unwrap();
    assert_eq!(target.protocol, ProbeProtocol::AnthropicCompatible);
    assert_eq!(target.base_url, "https://models.example.com");
    assert_eq!(target.model, "claude-sonnet-5");
    assert_eq!(target.api_key, "sk-ant");
}

/// 没有 OPENCODE_MODEL 就不知道 agent 用哪个入口：两族都配、或只有 OpenAI 一族，都不探测
#[test]
fn without_opencode_model_only_an_anthropic_only_env_is_probed() {
    assert_eq!(
        resolve(&env(&[
            ("ANTHROPIC_BASE_URL", "http://10.0.0.1:1"),
            ("ANTHROPIC_API_KEY", "k"),
            ("ANTHROPIC_MODEL", "m"),
            ("OPENAI_BASE_URL", "http://10.0.0.1:2"),
            ("OPENAI_API_KEY", "k2"),
        ]))
        .err(),
        Some(ModelProbeSkip::NoEndpoint)
    );
    assert_eq!(
        resolve(&env(&[
            ("OPENAI_BASE_URL", "http://10.0.0.1:2"),
            ("OPENAI_API_KEY", "k2"),
        ]))
        .err(),
        Some(ModelProbeSkip::NoEndpoint)
    );
}

/// nuwaxcode 读地址和密钥各有优先级（provider.ts），预检必须按同一顺序取值，
/// 否则打的是 agent 根本不用的入口
#[test]
fn opencode_openai_api_base_wins_over_the_generic_openai_env() {
    let target = resolve(&env(&[
        ("OPENCODE_MODEL", "openai-compatible/m"),
        ("OPENCODE_OPENAI_API_BASE", "http://10.0.0.1:9001/v1"),
        ("OPENCODE_OPENAI_API_KEY", "opencode-key"),
        ("OPENCODE_API_BASE", "http://10.0.0.1:9002/v1"),
        ("OPENCODE_API_KEY", "alias-key"),
        ("OPENAI_BASE_URL", "http://10.0.0.1:9003/v1"),
        ("OPENAI_API_KEY", "generic-key"),
    ]))
    .unwrap();

    assert_eq!(target.base_url, "http://10.0.0.1:9001/v1");
    assert_eq!(target.api_key, "opencode-key");
}

#[test]
fn opencode_api_base_wins_over_openai_base_url() {
    let target = resolve(&env(&[
        ("OPENCODE_MODEL", "openai-compatible/m"),
        ("OPENCODE_API_BASE", "http://10.0.0.1:9002/v1"),
        ("OPENCODE_API_KEY", "alias-key"),
        ("OPENAI_BASE_URL", "http://10.0.0.1:9003/v1"),
        ("OPENAI_API_KEY", "generic-key"),
    ]))
    .unwrap();

    assert_eq!(target.base_url, "http://10.0.0.1:9002/v1");
    assert_eq!(target.api_key, "alias-key");
}

#[test]
fn anthropic_compatible_provider_reads_its_own_env_first() {
    let target = resolve(&env(&[
        ("OPENCODE_MODEL", "anthropic-compatible/m"),
        ("OPENCODE_ANTHROPIC_API_BASE", "http://10.0.0.1:9001"),
        ("OPENCODE_ANTHROPIC_API_KEY", "opencode-key"),
        ("ANTHROPIC_BASE_URL", "http://10.0.0.1:9003"),
        ("ANTHROPIC_API_KEY", "generic-key"),
    ]))
    .unwrap();

    assert_eq!(target.protocol, ProbeProtocol::AnthropicCompatible);
    assert_eq!(target.base_url, "http://10.0.0.1:9001");
    assert_eq!(target.api_key, "opencode-key");
}

/// `xai`、`deepseek` 等读各自密钥变量的 provider：预检不探测，也不按环境变量去猜一个入口
#[test]
fn a_provider_the_precheck_cannot_probe_is_skipped_not_guessed() {
    for model in ["xai/grok-4", "deepseek/deepseek-chat", "xai"] {
        let provider = model.split('/').next().unwrap().to_owned();
        assert_eq!(
            resolve(&production_like_env(model)).err(),
            Some(ModelProbeSkip::UnsupportedProvider(provider)),
            "{model}"
        );
    }
}

#[test]
fn skip_reasons_say_what_is_missing() {
    assert_eq!(
        ModelProbeSkip::UnsupportedProvider("openai".to_owned()).as_str(),
        "OPENCODE_MODEL selects provider `openai`, which the precheck does not probe"
    );
    let missing = ModelProbeSkip::BaseUrlMissing {
        protocol: ProbeProtocol::OpenAiCompatible,
        base_url_env: "OPENCODE_OPENAI_API_BASE / OPENCODE_API_BASE / OPENAI_BASE_URL",
    };
    assert_eq!(
        missing.as_str(),
        "OPENCODE_MODEL selects openai-compatible but its base URL is unset \
         (checked in order: OPENCODE_OPENAI_API_BASE / OPENCODE_API_BASE / OPENAI_BASE_URL)"
    );
    assert_eq!(
        ModelProbeSkip::NoEndpoint.as_str(),
        "no model endpoint in agent env"
    );
    assert_eq!(
        ModelProbeSkip::NoApiKey {
            key_env: "ANTHROPIC_API_KEY",
        }
        .as_str(),
        "the precheck cannot determine a credential from the launch configuration (ANTHROPIC_API_KEY)"
    );
    assert_eq!(
        ModelProbeSkip::CredentialsInBaseUrl {
            protocol: ProbeProtocol::Anthropic,
            base_url_env: "ANTHROPIC_BASE_URL",
        }
        .as_str(),
        "the base URL for anthropic carries a username or password (ANTHROPIC_BASE_URL); \
         the precheck does not probe such an address"
    );
}

#[test]
fn missing_pieces_report_why_nothing_is_probed() {
    const OPENAI_BASE_URL_ENV: &str =
        "OPENCODE_OPENAI_API_BASE / OPENCODE_API_BASE / OPENAI_BASE_URL";
    // 选了 provider，但它的地址变量一个都没配
    assert_eq!(
        resolve(&env(&[
            ("OPENAI_API_KEY", "ak"),
            ("OPENCODE_MODEL", "openai-compatible/m"),
        ]))
        .err(),
        Some(ModelProbeSkip::BaseUrlMissing {
            protocol: ProbeProtocol::OpenAiCompatible,
            base_url_env: OPENAI_BASE_URL_ENV,
        })
    );
    assert_eq!(
        resolve(&env(&[
            ("ANTHROPIC_API_KEY", "ak"),
            ("OPENCODE_MODEL", "anthropic/m"),
        ]))
        .err(),
        Some(ModelProbeSkip::BaseUrlMissing {
            protocol: ProbeProtocol::Anthropic,
            base_url_env: "ANTHROPIC_BASE_URL",
        })
    );
    assert_eq!(
        resolve(&env(&[
            ("ANTHROPIC_API_KEY", "ak"),
            ("OPENCODE_MODEL", "anthropic-compatible/m"),
        ]))
        .err(),
        Some(ModelProbeSkip::BaseUrlMissing {
            protocol: ProbeProtocol::AnthropicCompatible,
            base_url_env: "OPENCODE_ANTHROPIC_API_BASE / ANTHROPIC_BASE_URL",
        })
    );
    // 地址是空白、模型名也是空白：agent 的请求根本发不出去。预检不跳过，由探测报“请求构造失败”
    let unusable = resolve(&env(&[
        ("OPENAI_BASE_URL", "  "),
        ("OPENCODE_MODEL", "openai-compatible/  "),
    ]))
    .expect("an unusable address is reported by the probe, not skipped");
    assert_eq!(unusable.base_url, "  ");
    // 有地址没有模型名
    assert_eq!(
        resolve(&env(&[
            ("OPENAI_BASE_URL", "http://127.0.0.1:8080"),
            ("OPENCODE_MODEL", "openai-compatible/  "),
        ]))
        .err(),
        Some(ModelProbeSkip::NoEndpoint)
    );
    assert_eq!(
        resolve(&env(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:8080")])).err(),
        Some(ModelProbeSkip::NoEndpoint)
    );
    // 什么都没配
    assert_eq!(resolve(&env(&[])).err(), Some(ModelProbeSkip::NoEndpoint));
}

/// 地址全是空白、模型名也是空白：agent 的请求根本发不出去，预检报“请求构造失败”，不发请求
#[tokio::test]
async fn a_whitespace_only_base_url_is_a_request_that_cannot_be_built() {
    let target = resolve(&env(&[
        ("OPENAI_BASE_URL", "  "),
        ("OPENCODE_MODEL", "openai-compatible/  "),
    ]))
    .unwrap();
    let report = probe_once(&target, &client_with(Duration::from_secs(2))).await;
    assert_eq!(
        report.failure.map(|failure| failure.kind),
        Some(ModelFailure::UnbuildableRequest)
    );
}

#[test]
fn debug_output_of_secret_bearing_types_never_shows_the_key() {
    let key = "ak-top-secret-0001";
    let snapshot = env(&[
        ("OPENAI_API_KEY", key),
        ("OPENCODE_MODEL", "openai-compatible/m"),
        ("OPENAI_BASE_URL", "http://10.0.0.1:9000/v1"),
        ("ANTHROPIC_API_KEY", key),
        ("OPENCODE_OPENAI_API_KEY", key),
        ("OPENCODE_API_KEY", key),
        ("OPENCODE_ANTHROPIC_API_KEY", key),
    ]);
    let target = resolve(&snapshot).unwrap();
    assert_eq!(target.api_key, key);
    assert_eq!(target, openai_target("http://10.0.0.1:9000/v1", "m", key));

    for rendered in [
        format!("{snapshot:?}"),
        format!("{snapshot:#?}"),
        format!("{target:?}"),
        format!("{target:#?}"),
    ] {
        assert!(!rendered.contains(key), "{rendered}");
        assert!(rendered.contains("[redacted]"), "{rendered}");
    }
}

#[test]
fn cooldown_key_normalizes_the_agent_uuid_and_fingerprints_the_credential() {
    let proxy_a = resolve(&env(&[
        ("OPENAI_BASE_URL", "http://127.0.0.1:18099/proxy/uuid-a/v1"),
        ("OPENAI_API_KEY", "ak"),
        ("OPENCODE_MODEL", "openai-compatible/m"),
    ]))
    .unwrap();
    let proxy_b = resolve(&env(&[
        ("OPENAI_BASE_URL", "http://127.0.0.1:18099/proxy/uuid-b/v1"),
        ("OPENAI_API_KEY", "ak"),
        ("OPENCODE_MODEL", "openai-compatible/m"),
    ]))
    .unwrap();
    // 直连模式：环境里的密钥就是身份；地址里没有 uuid，原样保留
    let direct = CooldownKey::new(&proxy_a, "ak-1", None, None);
    assert_eq!(direct, CooldownKey::new(&proxy_a, "ak-1", None, None));
    assert_ne!(direct, CooldownKey::new(&proxy_a, "ak-2", None, None));
    // 代理模式：UUID 不同但真实上游配置相同，仍命中同一个冷却键
    let upstream = proxy_upstream_fingerprint(
        "http://upstream.example/v1",
        "real-key-1",
        Some("openai"),
        true,
        None,
    );
    let upstream_a = CooldownKey::new(&proxy_a, "real-key-1", Some("uuid-a"), Some(upstream));
    let upstream_b = CooldownKey::new(&proxy_b, "real-key-1", Some("uuid-b"), Some(upstream));
    assert_eq!(upstream_a, upstream_b);
    let other_upstream = proxy_upstream_fingerprint(
        "http://other-upstream.example/v1",
        "real-key-1",
        Some("openai"),
        true,
        None,
    );
    assert_ne!(
        upstream_a,
        CooldownKey::new(&proxy_b, "real-key-1", Some("uuid-b"), Some(other_upstream))
    );
    assert_ne!(
        upstream_a,
        CooldownKey::new(&proxy_b, "real-key-2", Some("uuid-b"), Some(upstream))
    );
    // 拿不到真实上游配置时不归一化 UUID：按实际探测地址隔离
    assert_ne!(
        CooldownKey::new(&proxy_a, "real-key-1", Some("uuid-a"), None),
        CooldownKey::new(&proxy_b, "real-key-1", Some("uuid-b"), None)
    );
    // 密钥明文不能进入键里
    let debug = format!("{direct:?}");
    assert!(!debug.contains("ak-1"), "{debug}");

    // 同一个 provider、地址、模型和密钥，补不补 /v1 是两个请求目标，不能共用冷却结果
    let with_v1 = resolve(&env(&[
        ("OPENCODE_MODEL", "anthropic-compatible/m"),
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:18099/anthropic"),
        ("ANTHROPIC_API_KEY", "ak"),
    ]))
    .unwrap();
    let without_v1 = resolve(&env(&[
        ("OPENCODE_MODEL", "anthropic-compatible/m"),
        ("OPENCODE_ANTHROPIC_API_BASE", ""),
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:18099/anthropic"),
        ("ANTHROPIC_API_KEY", "ak"),
    ]))
    .unwrap();
    assert_eq!(with_v1.url_rule, UrlRule::MessagesWithV1);
    assert_eq!(without_v1.url_rule, UrlRule::Messages);
    assert_ne!(
        CooldownKey::new(&with_v1, "ak", None, None),
        CooldownKey::new(&without_v1, "ak", None, None)
    );
}

#[test]
fn proxy_upstream_fingerprint_tracks_the_real_target_and_auth_mode() {
    let base = proxy_upstream_fingerprint(
        "http://upstream.example/v1",
        "same-key",
        Some("openai"),
        true,
        None,
    );
    // 代理会去掉地址末尾的斜杠；大小写不同的 openai 协议最终都是 Bearer
    assert_eq!(
        base,
        proxy_upstream_fingerprint(
            "http://upstream.example/v1/",
            "same-key",
            Some("OPENAI"),
            true,
            None
        )
    );
    assert_ne!(
        base,
        proxy_upstream_fingerprint(
            "http://other-upstream.example/v1",
            "same-key",
            Some("openai"),
            true,
            None
        )
    );
    assert_ne!(
        base,
        proxy_upstream_fingerprint(
            "http://upstream.example/v1",
            "other-key",
            Some("openai"),
            true,
            None
        )
    );
    assert_ne!(
        base,
        proxy_upstream_fingerprint(
            "http://upstream.example/v1",
            "same-key",
            Some("anthropic"),
            true,
            None
        )
    );
    assert_ne!(
        base,
        proxy_upstream_fingerprint(
            "http://upstream.example/v1",
            "same-key",
            Some("openai"),
            true,
            Some("chat")
        )
    );
}

#[test]
fn request_uses_base_requires_the_same_origin_and_route_prefix() {
    let target = openai_target("http://proxy.local/api/uuid", "m", "ak");
    assert!(request_uses_base(&target, "http://proxy.local/api/uuid"));
    assert!(request_uses_base(&target, "http://proxy.local/api/uuid/"));
    assert!(!request_uses_base(&target, "http://proxy.local/api/other"));
    assert!(!request_uses_base(
        &target,
        "http://other-proxy.local/api/uuid"
    ));
    assert!(!request_uses_base(&target, ""));

    let with_query = openai_target("http://proxy.local/api/uuid?tenant=demo", "m", "ak");
    assert!(request_uses_base(
        &with_query,
        "http://proxy.local/api/uuid"
    ));
}

// ---------------------------------------------------------------------------
// 模型探测：本地回放服务
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

/// 一条远超预检读取上限的成功应答，按三种方式传输，用来验证预检读到上限就停
#[derive(Clone)]
struct LargeReply {
    framing: Framing,
    /// 每块的字节数
    chunk_bytes: usize,
    chunks: usize,
    /// 块之间的间隔
    pause: Duration,
    /// 服务端成功写出的正文字节数
    progress: Arc<AtomicUsize>,
}

#[derive(Clone, Copy, Debug)]
enum Framing {
    /// 带 Content-Length
    ContentLength,
    /// `Transfer-Encoding: chunked`
    Chunked,
    /// 两者都没有：读到连接关闭为止
    UntilClose,
}

#[derive(Clone)]
enum Reply {
    Status(u16, &'static str),
    /// 200 加一条远超读取上限的合法对话补全
    Large(LargeReply),
    /// 回一个跳转状态码，`Location` 指向另一个地址
    Redirect(u16, String),
    /// 回 401，body 原样回显请求的 Authorization 头
    EchoAuthorization,
    /// 回指定的状态码、正文和 Content-Type（正文需要在运行时拼出来时用）
    Raw(u16, String, &'static str),
    /// 收下请求后一直不应答
    Hang,
    /// 收下请求后等信号，再回一个成功的对话补全
    HoldUntil(Arc<tokio::sync::Semaphore>),
    /// 连上就断，一个字节都不读
    Close,
}

struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl MockServer {
    async fn start(reply: Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(serve(listener, reply, Arc::clone(&requests)));
        Self { addr, requests }
    }

    /// 不带尾部斜杠，与 agent 环境变量里的写法一致
    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    async fn wait_for_requests(&self, count: usize) {
        wait_until(&format!("{count} requests"), || {
            self.requests().len() >= count
        })
        .await;
    }
}

async fn serve(listener: TcpListener, reply: Reply, requests: Arc<Mutex<Vec<RecordedRequest>>>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let reply = reply.clone();
        let requests = Arc::clone(&requests);
        tokio::spawn(async move {
            if let Reply::Close = reply {
                return;
            }
            let Ok(request) = read_request(&mut stream).await else {
                return;
            };
            // 先记账再处置：测试要能看见“已收到、还没回”的请求
            let echoed_authorization = request.headers.get("authorization").cloned();
            requests.lock().unwrap().push(request);
            if let Reply::Large(large) = &reply {
                send_large(&mut stream, large).await;
                return;
            }
            let (status, body, location, content_type) = match reply {
                Reply::Status(status, body) => (status, body.to_owned(), None, "application/json"),
                Reply::Large(_) => return,
                Reply::Raw(status, body, content_type) => (status, body, None, content_type),
                Reply::Redirect(status, target) => {
                    (status, String::new(), Some(target), "application/json")
                }
                Reply::EchoAuthorization => (
                    401,
                    echoed_authorization.unwrap_or_default(),
                    None,
                    "application/json",
                ),
                Reply::HoldUntil(release) => {
                    let permit = release.acquire().await.unwrap();
                    drop(permit);
                    (
                        200,
                        OPENAI_COMPLETION_OK.to_owned(),
                        None,
                        "application/json",
                    )
                }
                Reply::Hang => std::future::pending().await,
                Reply::Close => return,
            };
            if write_response(
                &mut stream,
                status,
                &body,
                location.as_deref(),
                content_type,
            )
            .await
            .is_err()
            {
                return;
            }
            stream.shutdown().await.ok();
        });
    }
}

async fn read_request(stream: &mut TcpStream) -> io::Result<RecordedRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before the headers ended",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let method = request_line.next().unwrap_or_default().to_owned();
    let path = request_line.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_owned();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        headers.insert(name, value);
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Ok(RecordedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// 合法的最小对话补全，外加一个 `total_bytes` 大小的附加字段
fn padded_completion(total_bytes: usize) -> Vec<u8> {
    let head = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2},"pad":""#;
    let tail = "\"}";
    assert!(head.len() + tail.len() < total_bytes);
    let mut body = Vec::with_capacity(total_bytes);
    body.extend_from_slice(head.as_bytes());
    body.resize(total_bytes - tail.len(), b'x');
    body.extend_from_slice(tail.as_bytes());
    body
}

async fn send_large(stream: &mut TcpStream, large: &LargeReply) {
    let total = large.chunk_bytes * large.chunks;
    let framing = match large.framing {
        Framing::ContentLength => {
            format!("Content-Length: {total}\r\n")
        }
        Framing::Chunked => "Transfer-Encoding: chunked\r\n".to_owned(),
        Framing::UntilClose => String::new(),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{framing}Connection: close\r\n\r\n"
    );
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let body = padded_completion(total);
    for (index, chunk) in body.chunks(large.chunk_bytes).enumerate() {
        if index > 0 {
            tokio::time::sleep(large.pause).await;
        }
        let mut piece = Vec::new();
        if matches!(large.framing, Framing::Chunked) {
            piece.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        }
        piece.extend_from_slice(chunk);
        if matches!(large.framing, Framing::Chunked) {
            piece.extend_from_slice(b"\r\n");
        }
        if stream.write_all(&piece).await.is_err() {
            // 对端读到上限就关了连接
            return;
        }
        large.progress.fetch_add(chunk.len(), Ordering::SeqCst);
    }
    if matches!(large.framing, Framing::Chunked) && stream.write_all(b"0\r\n\r\n").await.is_err() {
        return;
    }
    stream.shutdown().await.ok();
}

fn large_reply(
    framing: Framing,
    chunk_bytes: usize,
    chunks: usize,
    pause: Duration,
) -> (Reply, Arc<AtomicUsize>) {
    let progress = Arc::new(AtomicUsize::new(0));
    (
        Reply::Large(LargeReply {
            framing,
            chunk_bytes,
            chunks,
            pause,
            progress: Arc::clone(&progress),
        }),
        progress,
    )
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    location: Option<&str>,
    content_type: &str,
) -> io::Result<()> {
    let location_header =
        location.map_or_else(String::new, |target| format!("Location: {target}\r\n"));
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{location_header}Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

/// 入口服务对任何请求回 `status`，`Location` 指向另一个回放服务（端口不同，即跨源）。
async fn redirect_pair(status: u16, reply: Reply) -> (MockServer, MockServer) {
    let target = MockServer::start(reply).await;
    let entry = MockServer::start(Reply::Redirect(
        status,
        format!("{}/v1/final", target.base_url()),
    ))
    .await;
    (entry, target)
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn client_with(timeouts: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(timeouts)
        .timeout(timeouts)
        .build()
        .unwrap()
}

fn openai_target(base_url: &str, model: &str, api_key: &str) -> ModelProbeTarget {
    resolve(&env(&[
        ("OPENAI_BASE_URL", base_url),
        ("OPENAI_API_KEY", api_key),
        ("OPENCODE_MODEL", &format!("openai-compatible/{model}")),
    ]))
    .unwrap()
}

/// DNS 一律解析失败，用来稳定地走到“域名解析失败”分支
struct FailingResolver;

impl reqwest::dns::Resolve for FailingResolver {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            Err::<reqwest::dns::Addrs, _>(
                io::Error::other("probe test: name resolution disabled").into(),
            )
        })
    }
}

#[tokio::test]
async fn probe_sends_a_minimal_chat_completion_with_the_agent_credentials() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let target = openai_target(
        &server.base_url(),
        "deepseek-v4.1-flash-1017",
        "ak-test-secret",
    );
    let report = probe_once(&target, &client_with(Duration::from_secs(2))).await;

    assert_eq!(report.failure, None);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", "/chat/completions")
    );
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer ak-test-secret")
    );
    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["model"], "deepseek-v4.1-flash-1017");
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"], "hi");
    // 输出上限很小；不同方言对上限字段的拼写不同
    assert!(
        body["max_tokens"] == 16 || body["max_completion_tokens"] == 16,
        "{}",
        request.body
    );
}

/// 输出被截断（推理模型把配额用在思考上）时接口照样是通的，不能当成故障
#[tokio::test]
async fn a_truncated_reply_still_counts_as_reachable() {
    let truncated = r#"{"id":"chatcmpl-2","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"length"}],"usage":{"prompt_tokens":5,"completion_tokens":16,"total_tokens":21}}"#;
    let server = MockServer::start(Reply::Status(200, truncated)).await;
    let report = probe_once(
        &openai_target(&server.base_url(), "reasoning-model", "ak"),
        &client_with(Duration::from_secs(2)),
    )
    .await;
    assert_eq!(report.failure, None);
}

#[tokio::test]
async fn http_failures_are_classified_by_status() {
    for (status, expected) in [
        (401, ModelFailure::Auth(401)),
        (403, ModelFailure::Auth(403)),
        (404, ModelFailure::NotFound),
        (429, ModelFailure::RateLimited),
        (400, ModelFailure::HttpStatus(400)),
        (500, ModelFailure::HttpStatus(500)),
        (503, ModelFailure::HttpStatus(503)),
    ] {
        let server =
            MockServer::start(Reply::Status(status, r#"{"error":{"message":"nope"}}"#)).await;
        let report = probe_once(
            &openai_target(&server.base_url(), "m", "ak"),
            &client_with(Duration::from_secs(2)),
        )
        .await;
        let failure = report.failure.expect("a non-2xx reply is a failure");
        assert_eq!(failure.kind, expected, "status {status}");
        assert!(failure.detail.contains("nope"), "{}", failure.detail);
        // 失败不重试：模型接口是客户的真实接口，一次探测只能有一个请求
        assert_eq!(server.requests().len(), 1, "status {status}");
    }
}

#[tokio::test]
async fn a_refused_connection_is_told_apart_from_other_connect_failures() {
    // 绑定后立刻放掉端口：连上去只会被拒绝
    let addr = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let refused = probe_once(
        &openai_target(&format!("http://{addr}"), "m", "ak"),
        // Windows 上连接未监听端口要约 2 秒才被拒，超时必须比它长
        &client_with(Duration::from_secs(6)),
    )
    .await;
    assert_eq!(
        refused.failure.map(|failure| failure.kind),
        Some(ModelFailure::ConnectionRefused)
    );

    // 明文服务端遇到 TLS 握手直接断开：是连接失败，但不是被拒绝
    let server = MockServer::start(Reply::Close).await;
    let tls = probe_once(
        &openai_target(
            &server.base_url().replacen("http://", "https://", 1),
            "m",
            "ak",
        ),
        &client_with(Duration::from_secs(6)),
    )
    .await;
    assert_eq!(
        tls.failure.map(|failure| failure.kind),
        Some(ModelFailure::Connect)
    );
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_hanging_endpoint_is_reported_as_a_timeout() {
    let server = MockServer::start(Reply::Hang).await;
    let started = Instant::now();
    let report = probe_once(
        &openai_target(&server.base_url(), "m", "ak"),
        &client_with(Duration::from_millis(300)),
    )
    .await;
    assert_eq!(
        report.failure.map(|failure| failure.kind),
        Some(ModelFailure::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn a_name_that_does_not_resolve_is_reported_as_a_dns_failure() {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(2))
        .dns_resolver(FailingResolver)
        .build()
        .unwrap();
    let report = probe_once(
        &openai_target("http://model.unresolved.invalid:8080/v1", "m", "ak"),
        &client,
    )
    .await;
    let failure = report.failure.expect("an unresolvable name is a failure");
    assert_eq!(failure.kind, ModelFailure::Dns);
}

#[tokio::test]
async fn an_invalid_base_url_is_reported_as_such() {
    let report = probe_once(
        &openai_target("not a url at all", "m", "ak"),
        &client_with(Duration::from_secs(2)),
    )
    .await;
    assert_eq!(
        report.failure.map(|failure| failure.kind),
        Some(ModelFailure::UnbuildableRequest)
    );
}

/// 服务端把请求头原样回显时，密钥也不能进日志
#[tokio::test]
async fn an_api_key_echoed_by_the_server_never_reaches_the_detail() {
    let server = MockServer::start(Reply::EchoAuthorization).await;
    let report = probe_once(
        &openai_target(&server.base_url(), "m", "ak-top-secret"),
        &client_with(Duration::from_secs(2)),
    )
    .await;
    let failure = report.failure.unwrap();
    assert_eq!(failure.kind, ModelFailure::Auth(401));
    // 回放服务的正文不是 JSON 对象：只记类型和大小，Authorization 头的原话不进 detail
    assert_eq!(
        failure.detail,
        "HTTP 401 Unauthorized, body: 20 bytes of application/json, not a JSON object"
    );
}

#[test]
fn redact_flattens_and_truncates_the_detail() {
    assert_eq!(redact("  line one\n\tline two  ", ""), "line one line two");
    assert_eq!(
        redact("Bearer k1 and k1", "k1"),
        "Bearer [redacted] and [redacted]"
    );
    let cut = redact(&"x".repeat(300), "");
    assert_eq!(cut.chars().count(), 201);
    assert!(cut.ends_with('…'));
    // 中文按字符而不是字节截断，不会切出半个字
    let cjk = redact(&"错".repeat(300), "");
    assert_eq!(cjk.chars().count(), 201);
}

#[test]
fn cut_keeps_a_key_that_straddles_the_cut_whole_so_redaction_can_remove_it() {
    let key = "sk-abcdef";
    // 截断点落在密钥中间：把整个密钥留下来，脱敏才认得出来
    assert_eq!(cut("prefix sk-abcdef suffix", 12, key), "prefix sk-abcdef");
    assert_eq!(cut("prefix sk-abcdef suffix", 10, key), "prefix sk-abcdef");
    assert_eq!(
        redact(&cut("prefix sk-abcdef suffix", 10, key), key),
        "prefix [redacted]"
    );
    // 只是恰好以密钥开头的字符结尾：不是密钥，照常截断
    assert_eq!(cut("data usage", 4, "ak"), "data");
    assert_eq!(cut("xx sk-ab", 7, key), "xx sk-a");
    // 截断点前是完整的密钥：本来就能被脱敏，不动
    assert_eq!(cut("sk-abcdef!", 9, key), "sk-abcdef");
    // 多字节字符不会被切出半个
    assert_eq!(cut("中文密钥", 2, key), "中文");
}

#[tokio::test]
async fn the_anthropic_protocol_posts_to_messages_with_the_api_key_header() {
    let server = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    // agent 环境里的地址不含 /v1，Messages 路径由客户端补上
    let target = resolve(&env(&[
        (
            "ANTHROPIC_BASE_URL",
            &format!("{}/api/proxy/model", server.base_url()),
        ),
        ("ANTHROPIC_API_KEY", "sk-ant"),
        ("ANTHROPIC_MODEL", "claude-sonnet-5"),
    ]))
    .unwrap();
    assert_eq!(target.protocol, ProbeProtocol::AnthropicCompatible);

    let report = probe_once(&target, &client_with(Duration::from_secs(2))).await;
    assert_eq!(report.failure, None);
    let request = &server.requests()[0];
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", "/api/proxy/model/v1/messages")
    );
    assert_eq!(
        request.headers.get("x-api-key").map(String::as_str),
        Some("sk-ant")
    );
    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["model"], "claude-sonnet-5");
    assert_eq!(body["max_tokens"], 16);
}

// ---------------------------------------------------------------------------
// 冷却与并发去重
// ---------------------------------------------------------------------------

fn cooldown() -> ModelProbeCooldown {
    ModelProbeCooldown::new(COOLDOWN)
}

fn probe_in_task(
    cooldown: ModelProbeCooldown,
    key: CooldownKey,
    target: ModelProbeTarget,
    client: Arc<reqwest::Client>,
) -> tokio::task::JoinHandle<(ProbeSource, Arc<ModelProbeReport>)> {
    tokio::spawn(async move { cooldown.probe(key, &target, &client).await })
}

#[tokio::test]
async fn a_recent_result_is_reused_until_the_cooldown_expires() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let target = openai_target(&server.base_url(), "m", "ak");
    let key = CooldownKey::new(&target, "ak", None, None);
    let client = client_with(Duration::from_secs(2));
    let cooldown = cooldown();

    let (first, _) = cooldown.probe(key.clone(), &target, &client).await;
    assert_eq!(first, ProbeSource::Fresh);
    let (second, _) = cooldown.probe(key.clone(), &target, &client).await;
    let ProbeSource::Cooldown { age } = second else {
        panic!("expected a cooldown hit, got {second:?}");
    };
    assert!(age < COOLDOWN);
    assert_eq!(
        server.requests().len(),
        1,
        "no second request within the window"
    );

    tokio::time::sleep(COOLDOWN + Duration::from_millis(100)).await;
    let (third, _) = cooldown.probe(key, &target, &client).await;
    assert_eq!(third, ProbeSource::Fresh);
    assert_eq!(
        server.requests().len(),
        2,
        "the endpoint is probed again after the window"
    );
}

/// 失败也进冷却：接口异常时用户的每次重试不会再各打一次
#[tokio::test]
async fn a_failure_is_cooled_down_too() {
    let server = MockServer::start(Reply::Status(500, "boom")).await;
    let target = openai_target(&server.base_url(), "m", "ak");
    let key = CooldownKey::new(&target, "ak", None, None);
    let client = client_with(Duration::from_secs(2));
    let cooldown = cooldown();

    let (_, first) = cooldown.probe(key.clone(), &target, &client).await;
    let (source, second) = cooldown.probe(key, &target, &client).await;
    let ProbeSource::Cooldown { age } = source else {
        panic!("expected a cooldown hit, got {source:?}");
    };
    assert!(age < COOLDOWN);
    assert_eq!(
        first.failure.as_ref().map(|failure| failure.kind),
        Some(ModelFailure::HttpStatus(500))
    );
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(server.requests().len(), 1);
}

/// 同时启动的 agent 共用一次探测：只有先到的那次发请求，其余等它的结果
#[tokio::test]
async fn concurrent_probes_of_the_same_endpoint_share_one_request() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let server = MockServer::start(Reply::HoldUntil(Arc::clone(&release))).await;
    let target = openai_target(&server.base_url(), "m", "ak");
    let key = CooldownKey::new(&target, "ak", None, None);
    let client = Arc::new(client_with(Duration::from_secs(5)));
    let cooldown = cooldown();

    let first = probe_in_task(
        cooldown.clone(),
        key.clone(),
        target.clone(),
        Arc::clone(&client),
    );
    server.wait_for_requests(1).await;
    let second = probe_in_task(cooldown, key, target, client);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.requests().len(), 1);

    release.add_permits(1);
    let (source_a, report_a) = first.await.unwrap();
    let (source_b, report_b) = second.await.unwrap();
    assert!(
        [source_a, source_b].contains(&ProbeSource::Fresh)
            && [source_a, source_b].contains(&ProbeSource::Shared),
        "{source_a:?} / {source_b:?}"
    );
    assert!(Arc::ptr_eq(&report_a, &report_b));
    assert_eq!(server.requests().len(), 1);
}

/// 先到的那次随 agent 被取消时，等它的那一个必须自己重新探测，不能跟着一起没有结论
#[tokio::test]
async fn cancelling_the_probe_in_flight_lets_the_next_one_probe_again() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let server = MockServer::start(Reply::HoldUntil(Arc::clone(&release))).await;
    let target = openai_target(&server.base_url(), "m", "ak");
    let key = CooldownKey::new(&target, "ak", None, None);
    let client = Arc::new(client_with(Duration::from_secs(5)));
    let cooldown = cooldown();

    let leader = probe_in_task(
        cooldown.clone(),
        key.clone(),
        target.clone(),
        Arc::clone(&client),
    );
    server.wait_for_requests(1).await;
    let follower = probe_in_task(cooldown, key, target, client);
    tokio::time::sleep(Duration::from_millis(50)).await;

    leader.abort();
    assert!(leader.await.unwrap_err().is_cancelled());
    server.wait_for_requests(2).await;
    release.add_permits(2);
    let (source, report) = follower.await.unwrap();
    assert_eq!(source, ProbeSource::Fresh);
    assert_eq!(report.failure, None);
}

// ---------------------------------------------------------------------------
// 共享状态与预检任务的生命周期
// ---------------------------------------------------------------------------

#[test]
fn snapshot_summarizes_every_state_and_collects_hints_for_failures() {
    let pending = PrecheckSnapshot::default();
    assert_eq!(pending.summary(), "inotify=pending, model_probe=pending");
    assert_eq!(pending.inotify_verdict(), PrecheckVerdict::Pending);
    assert_eq!(pending.model_verdict(), PrecheckVerdict::Pending);
    assert!(pending.hints().is_empty());

    let state = StartupPrecheckState::default();
    state.record_inotify(InotifyOutcome::Failed {
        uid: 0,
        errno: "EMFILE".to_owned(),
        raw: 24,
        kind: InotifyFailureKind::UserInstanceOrFdLimit,
    });
    state.record_model(ModelOutcome::Skipped(ModelProbeSkip::NoEndpoint));
    let snapshot = state.snapshot();
    assert_eq!(
        snapshot.summary(),
        "inotify=failed(EMFILE), model_probe=skipped"
    );
    assert_eq!(
        snapshot.inotify_verdict(),
        PrecheckVerdict::Failed("EMFILE".to_owned())
    );
    assert_eq!(snapshot.model_verdict(), PrecheckVerdict::Skipped);
    let hints = snapshot.hints();
    assert_eq!(hints.len(), 1);
    assert!(hints[0].contains("fs.inotify.max_user_instances"));

    // 已有结论后再超时，不会把结论改写成超时
    state.record_model_timed_out();
    assert_eq!(state.snapshot().model, snapshot.model);
}

#[test]
fn every_failure_has_a_distinct_reason_code_and_a_hint() {
    let failures = [
        ModelFailure::ConnectionRefused,
        ModelFailure::Connect,
        ModelFailure::Timeout,
        ModelFailure::Dns,
        ModelFailure::Auth(401),
        ModelFailure::NotFound,
        ModelFailure::RateLimited,
        ModelFailure::Redirect(307),
        ModelFailure::HttpStatus(400),
        ModelFailure::HttpStatus(502),
        ModelFailure::UnexpectedResponse,
        ModelFailure::ReplyTooLarge,
        ModelFailure::UnbuildableRequest,
        ModelFailure::ProbeUnavailable,
        ModelFailure::Other,
    ];
    let mut codes = Vec::new();
    for failure in failures {
        let code = failure.code();
        assert!(!code.is_empty(), "{failure:?}");
        let hint = failure.hint();
        assert!(!hint.is_empty(), "{failure:?}");
        codes.push(code);
    }
    codes.sort();
    let unique = codes.len();
    codes.dedup();
    assert_eq!(codes.len(), unique, "reason codes must not collide");
    assert_eq!(ModelFailure::Auth(401).code(), "HTTP 401");
    assert_eq!(ModelFailure::Timeout.code(), "timeout");
    assert_eq!(ModelFailure::Redirect(307).code(), "HTTP 307");
    assert!(ModelFailure::Redirect(307).hint().contains("不跟随跳转"));
    assert_eq!(ModelFailure::ReplyTooLarge.code(), "reply_too_large");
    assert!(ModelFailure::ReplyTooLarge.hint().contains("64 KiB"));
}

fn precheck_params<'a>(
    env: &'a HashMap<String, String>,
    cancel_token: &'a CancellationToken,
) -> StartupPrecheckParams<'a> {
    StartupPrecheckParams {
        project_id: "project-146",
        session_id: Some("session-to-resume"),
        agent_pid: 31316,
        env,
        proxy_api_key: None,
        proxy_upstream_fingerprint: None,
        proxy_route_base_url: None,
        service_uuid: None,
        cancel_token: cancel_token.clone(),
    }
}

fn agent_env(base_url: &str) -> HashMap<String, String> {
    agent_env_with_key(base_url, "ak")
}

fn agent_env_with_key(base_url: &str, api_key: &str) -> HashMap<String, String> {
    HashMap::from([
        ("OPENAI_BASE_URL".to_owned(), base_url.to_owned()),
        ("OPENAI_API_KEY".to_owned(), api_key.to_owned()),
        (
            "OPENCODE_MODEL".to_owned(),
            "openai-compatible/m".to_owned(),
        ),
    ])
}

fn runtime_with(request_timeout: Duration) -> Arc<ModelProbeRuntime> {
    Arc::new(ModelProbeRuntime::for_tests(
        client_with(request_timeout),
        cooldown(),
    ))
}

async fn finished(precheck: &mut StartupPrecheck) {
    let task = precheck.task.as_mut().expect("the precheck task handle");
    tokio::time::timeout(Duration::from_secs(3), &mut *task)
        .await
        .expect("the precheck task ends")
        .unwrap();
}

#[cfg(target_os = "linux")]
fn assert_inotify_was_probed(outcome: &Option<InotifyOutcome>) -> String {
    assert!(
        matches!(outcome, Some(InotifyOutcome::Ok { .. })),
        "{outcome:?}"
    );
    "inotify=ok".to_owned()
}

#[cfg(not(target_os = "linux"))]
fn assert_inotify_was_probed(outcome: &Option<InotifyOutcome>) -> String {
    assert_eq!(outcome, &Some(InotifyOutcome::Skipped));
    "inotify=skipped".to_owned()
}

#[tokio::test]
async fn the_precheck_task_records_both_verdicts() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let mut precheck = StartupPrecheck::spawn(
        precheck_params(&env, &cancel_token),
        Some(runtime_with(Duration::from_secs(2))),
        Duration::from_secs(5),
    );
    finished(&mut precheck).await;

    let snapshot = precheck.state.snapshot();
    let inotify = assert_inotify_was_probed(&snapshot.inotify);
    assert_eq!(snapshot.model, Some(ModelOutcome::Ok));
    assert_eq!(snapshot.summary(), format!("{inotify}, model_probe=ok"));
    assert!(snapshot.hints().is_empty());
}

#[tokio::test]
async fn the_precheck_task_records_a_model_failure_with_its_hint() {
    let server = MockServer::start(Reply::Status(401, r#"{"error":{"message":"bad key"}}"#)).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let mut precheck = StartupPrecheck::spawn(
        precheck_params(&env, &cancel_token),
        Some(runtime_with(Duration::from_secs(2))),
        Duration::from_secs(5),
    );
    finished(&mut precheck).await;

    let snapshot = precheck.state.snapshot();
    assert_inotify_was_probed(&snapshot.inotify);
    assert_eq!(
        snapshot.model,
        Some(ModelOutcome::Failed(ModelFailure::Auth(401)))
    );
    let hints = snapshot.hints();
    assert_eq!(hints.len(), 1);
    assert!(hints[0].contains("api_key"), "{}", hints[0]);
}

/// agent 环境里没有模型接口：跳过而不是失败
#[tokio::test]
async fn the_precheck_task_skips_the_model_probe_without_an_endpoint() {
    let cancel_token = CancellationToken::new();
    let env = HashMap::from([("ANTHROPIC_MODEL".to_owned(), "m".to_owned())]);
    let mut precheck = StartupPrecheck::spawn(
        precheck_params(&env, &cancel_token),
        Some(runtime_with(Duration::from_secs(2))),
        Duration::from_secs(5),
    );
    finished(&mut precheck).await;
    assert_eq!(
        precheck.state.snapshot().model,
        Some(ModelOutcome::Skipped(ModelProbeSkip::NoEndpoint))
    );
}

/// 模型探测挂在请求上时 agent 被停止：预检随之结束，没结论的那项保持“未完成”
#[tokio::test]
async fn the_precheck_task_ends_when_the_agent_is_cancelled() {
    let server = MockServer::start(Reply::Hang).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let mut precheck = StartupPrecheck::spawn(
        precheck_params(&env, &cancel_token),
        Some(runtime_with(Duration::from_secs(30))),
        Duration::from_secs(60),
    );
    server.wait_for_requests(1).await;
    cancel_token.cancel();
    finished(&mut precheck).await;

    let snapshot = precheck.state.snapshot();
    assert_inotify_was_probed(&snapshot.inotify);
    assert_eq!(snapshot.model, None);
}

/// 兜底的总预算到期：任务结束，没结论的模型探测记为超时
#[tokio::test]
async fn the_precheck_task_ends_at_its_total_timeout() {
    let server = MockServer::start(Reply::Hang).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let mut precheck = StartupPrecheck::spawn(
        precheck_params(&env, &cancel_token),
        Some(runtime_with(Duration::from_secs(30))),
        Duration::from_millis(200),
    );
    finished(&mut precheck).await;

    let snapshot = precheck.state.snapshot();
    assert_inotify_was_probed(&snapshot.inotify);
    assert_eq!(
        snapshot.model,
        Some(ModelOutcome::Failed(ModelFailure::Timeout))
    );
}

/// 启动流程在生命周期守卫就位前返回：句柄 drop 即中止任务，不等 30 秒的请求超时
#[tokio::test]
async fn dropping_the_handle_before_detach_aborts_the_task() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let server = MockServer::start(Reply::HoldUntil(Arc::clone(&release))).await;
    let state = {
        // 取消令牌始终不取消：证明任务是被 drop 结束的
        let cancel_token = CancellationToken::new();
        let env = agent_env(&server.base_url());
        let precheck = StartupPrecheck::spawn(
            precheck_params(&env, &cancel_token),
            Some(runtime_with(Duration::from_secs(30))),
            Duration::from_secs(60),
        );
        server.wait_for_requests(1).await;
        let state = Arc::clone(&precheck.state);
        drop(precheck);
        state
    };
    release.add_permits(1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        state.snapshot().model,
        None,
        "an aborted task must not record a verdict"
    );
}

/// agent 刚起来就被停掉（取消令牌在任务开跑前已经取消）：模型探测不再进行，
/// inotify 的结论却必须已经写入——它恰好是“agent 秒退”时最需要的那一项
#[tokio::test]
async fn an_already_cancelled_agent_still_gets_the_inotify_verdict() {
    let server = MockServer::start(Reply::Hang).await;
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();
    let env = agent_env(&server.base_url());
    let mut precheck = StartupPrecheck::spawn(
        precheck_params(&env, &cancel_token),
        None,
        Duration::from_secs(5),
    );
    finished(&mut precheck).await;
    let snapshot = precheck.state.snapshot();
    assert_inotify_was_probed(&snapshot.inotify);
    assert_eq!(snapshot.model, None);
    assert!(server.requests().is_empty());
}

/// 生产入口：不注入任何东西，走进程级共享的运行时（真实的客户端构建和冷却窗口）
#[tokio::test]
async fn the_production_entry_point_probes_the_agent_endpoint() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let mut precheck = StartupPrecheck::start(precheck_params(&env, &cancel_token));
    finished(&mut precheck).await;
    assert_eq!(precheck.state.snapshot().model, Some(ModelOutcome::Ok));
}

// ---------------------------------------------------------------------------
// 日志与 trace 归属
// ---------------------------------------------------------------------------

/// 这次请求的 trace_id，与生产里 grpc_span! 合成的远端父上下文同形
const REQUEST_TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
/// 预检日志在 tracing 里只属于它自己的根 span：不挂在请求 span 之下
const PRECHECK_SPANS: [&str; 1] = ["agent_startup_precheck"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedEvent {
    level: tracing::Level,
    message: String,
    /// 事件所在 span 的名字，从根到当前
    spans: Vec<String>,
}

/// 只取出事件（或 span 字段）里名为 `name` 的那一个字符串字段
struct FieldVisitor<'a> {
    name: &'a str,
    value: Option<String>,
}

impl tracing::field::Visit for FieldVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == self.name {
            // display(...) 记进来的值外面包了一层引号
            self.value = Some(format!("{value:?}").trim_matches('"').to_owned());
        }
    }
}

/// 把 tracing 事件、span 上记录的 trace_id、span 的 OpenTelemetry 归属和关闭记进内存。
///
/// 一律按 span 名字归档：span id 在关闭后会被 registry 复用，不能当长期键。
#[derive(Clone, Default)]
struct LogSink {
    events: Arc<Mutex<Vec<RecordedEvent>>>,
    /// 尚未关闭的 span：id → 名字
    open: Arc<Mutex<HashMap<u64, &'static str>>>,
    /// span 名字 → 记录在它上面的 trace_id 字段（文件日志顶层 trace_id 的来源）
    recorded_trace_ids: Arc<Mutex<HashMap<&'static str, HashSet<String>>>>,
    /// span 名字 → 它在 OpenTelemetry 里所属的 trace
    otel_trace_ids: Arc<Mutex<HashMap<&'static str, HashSet<String>>>>,
    /// 按关闭的先后记下 span 的名字
    closed: Arc<Mutex<Vec<&'static str>>>,
}

impl LogSink {
    fn precheck_events(&self) -> Vec<RecordedEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.message.starts_with("[DIAG] agent startup precheck"))
            .cloned()
            .collect()
    }

    /// 记在名为 `name` 的 span 上的 trace_id
    fn recorded_trace_ids(&self, name: &str) -> Vec<String> {
        Self::trace_ids(&self.recorded_trace_ids, name)
    }

    /// 名为 `name` 的 span 在 OpenTelemetry 里所属的 trace
    fn otel_trace_ids(&self, name: &str) -> Vec<String> {
        Self::trace_ids(&self.otel_trace_ids, name)
    }

    fn closed(&self) -> Vec<&'static str> {
        self.closed.lock().unwrap().clone()
    }

    fn trace_ids(
        by_name: &Arc<Mutex<HashMap<&'static str, HashSet<String>>>>,
        name: &str,
    ) -> Vec<String> {
        let mut trace_ids: Vec<String> = by_name
            .lock()
            .unwrap()
            .get(name)
            .map(|trace_ids| trace_ids.iter().cloned().collect())
            .unwrap_or_default();
        trace_ids.sort();
        trace_ids
    }

    fn open_name(&self, id: &tracing::span::Id) -> Option<&'static str> {
        self.open.lock().unwrap().get(&id.into_u64()).copied()
    }
}

impl<S> tracing_subscriber::Layer<S> for LogSink
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.open
            .lock()
            .unwrap()
            .insert(id.into_u64(), attrs.metadata().name());
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut trace_id = FieldVisitor {
            name: "trace_id",
            value: None,
        };
        values.record(&mut trace_id);
        let Some(trace_id) = trace_id.value else {
            return;
        };
        let Some(name) = self.open_name(id) else {
            return;
        };
        self.recorded_trace_ids
            .lock()
            .unwrap()
            .entry(name)
            .or_default()
            .insert(trace_id);
    }

    fn on_enter(&self, id: &tracing::span::Id, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        use opentelemetry::trace::TraceContextExt as _;

        // 进入 span 时线程的默认 dispatcher 就是它自己的，这里读到的 OpenTelemetry 上下文可靠
        let trace_id = tracing::dispatcher::get_default(|dispatch| {
            tracing_opentelemetry::get_otel_context(id, dispatch).and_then(|context| {
                let trace_id = context.span().span_context().trace_id().to_string();
                context.span().span_context().is_valid().then_some(trace_id)
            })
        });
        let Some(trace_id) = trace_id else {
            return;
        };
        let Some(name) = self.open_name(id) else {
            return;
        };
        self.otel_trace_ids
            .lock()
            .unwrap()
            .entry(name)
            .or_default()
            .insert(trace_id);
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let mut message = FieldVisitor {
            name: "message",
            value: None,
        };
        event.record(&mut message);
        let spans = ctx
            .event_scope(event)
            .map(|scope| {
                scope
                    .from_root()
                    .map(|span| span.name().to_owned())
                    .collect()
            })
            .unwrap_or_default();
        self.events.lock().unwrap().push(RecordedEvent {
            level: *event.metadata().level(),
            message: message.value.unwrap_or_default(),
            spans,
        });
    }

    fn on_close(&self, id: tracing::span::Id, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        let mut open = self.open.lock().unwrap();
        if let Some(name) = open.remove(&id.into_u64()) {
            self.closed.lock().unwrap().push(name);
        }
    }
}

/// 与生产同形的 OpenTelemetry 层：不导出，但会生成真实有效的 span 上下文
fn otel_layer() -> tracing_opentelemetry::OpenTelemetryLayer<
    tracing_subscriber::Registry,
    opentelemetry_sdk::trace::SdkTracer,
> {
    use opentelemetry::trace::TracerProvider as _;

    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
    tracing_opentelemetry::OpenTelemetryLayer::new(provider.tracer("agent-startup-precheck-tests"))
}

/// 在测试专用的 subscriber 下跑 `future`，返回它的结果和期间记下的日志。`with_otel` 决定
/// 装不装 OpenTelemetry 层。只换当前线程的默认 dispatcher；current-thread 运行时上的预检
/// 任务也在这个线程轮询。
async fn with_test_tracing<T>(with_otel: bool, future: impl Future<Output = T>) -> (T, LogSink) {
    use tracing_subscriber::layer::SubscriberExt;

    let sink = LogSink::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(sink.clone()));
    let dispatch = if with_otel {
        tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(otel_layer())
                .with(sink.clone()),
        )
    } else {
        dispatch
    };
    let _guard = tracing::dispatcher::set_default(&dispatch);
    (future.await, sink)
}

/// 请求的 trace span，做法与 rcoder_telemetry 的 grpc_span! 一致：带 trace_id 字段，并挂上
/// 一个已知的远端父上下文。
fn traced_request_span() -> tracing::Span {
    use opentelemetry::trace::{
        SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
    };
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let remote = SpanContext::new(
        TraceId::from_hex(REQUEST_TRACE_ID).unwrap(),
        SpanId::from_hex("b7ad6b7169203331").unwrap(),
        TraceFlags::SAMPLED,
        true,
        TraceState::NONE,
    );
    let parent = opentelemetry::Context::new().with_remote_span_context(remote);
    let span = tracing::info_span!("chat_request", trace_id = tracing::field::Empty);
    span.record(
        "trace_id",
        tracing::field::display(parent.span().span_context().trace_id()),
    );
    span.set_parent(parent).unwrap();
    span
}

/// 像 launcher 那样：在请求 span 里启动预检，线程随即离开 span 去 await
fn start_under_request(
    env: &HashMap<String, String>,
    cancel_token: &CancellationToken,
    runtime: Arc<ModelProbeRuntime>,
    total_timeout: Duration,
) -> (StartupPrecheck, tracing::Span) {
    let request_span = traced_request_span();
    let precheck = {
        let _entered = request_span.enter();
        StartupPrecheck::spawn(
            precheck_params(env, cancel_token),
            Some(runtime),
            total_timeout,
        )
    };
    (precheck, request_span)
}

#[tokio::test]
async fn a_healthy_startup_is_logged_at_info_level() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let (_, sink) = with_test_tracing(false, async {
        let mut precheck = {
            let request_span =
                tracing::info_span!("chat_request", trace_id = tracing::field::Empty);
            let _entered = request_span.enter();
            StartupPrecheck::spawn(
                precheck_params(&env, &cancel_token),
                Some(runtime_with(Duration::from_secs(2))),
                Duration::from_secs(5),
            )
        };
        finished(&mut precheck).await;
    })
    .await;
    let events = sink.precheck_events();

    assert!(
        events
            .iter()
            .any(|event| event.message.contains("model_probe=ok")),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| event.level == tracing::Level::INFO),
        "{events:?}"
    );
    // 预检不挂在请求 span 之下；没有 OpenTelemetry 层时也没有可带的 trace_id
    assert!(
        events.iter().all(|event| event.spans == PRECHECK_SPANS),
        "{events:?}"
    );
    assert!(sink.recorded_trace_ids("agent_startup_precheck").is_empty());
}

#[tokio::test]
async fn a_model_failure_is_a_warning_that_never_shows_the_api_key() {
    // 服务端把 Authorization 头原样回显，密钥会出现在错误原文里
    let server = MockServer::start(Reply::EchoAuthorization).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env_with_key(&server.base_url(), "ak-top-secret");
    let (_, sink) = with_test_tracing(false, async {
        let mut precheck = StartupPrecheck::spawn(
            precheck_params(&env, &cancel_token),
            Some(runtime_with(Duration::from_secs(2))),
            Duration::from_secs(5),
        );
        finished(&mut precheck).await;
    })
    .await;
    let events = sink.precheck_events();

    let failure = events
        .iter()
        .find(|event| event.message.contains("model_probe=failed(HTTP 401)"))
        .expect("a failure line");
    assert_eq!(failure.level, tracing::Level::WARN);
    for part in [
        "project_id=project-146",
        "session_id=session-to-resume",
        "agent_pid=31316",
        "protocol=openai-compatible",
        "提示：",
    ] {
        assert!(
            failure.message.contains(part),
            "{part} missing: {}",
            failure.message
        );
    }
    assert!(
        !events
            .iter()
            .any(|event| event.message.contains("ak-top-secret")),
        "{events:?}"
    );
}

/// 请求 span 在预检期间一直开着（初始化超时就是这种场景）：预检日志带着这次请求的
/// trace_id——span 字段供文件日志顶层带出，OpenTelemetry 的父子关系把它收进同一条链路追踪
#[tokio::test]
async fn precheck_logs_join_the_request_trace_without_becoming_its_child() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let (_, sink) = with_test_tracing(true, async {
        let (mut precheck, request_span) = start_under_request(
            &env,
            &cancel_token,
            runtime_with(Duration::from_secs(2)),
            Duration::from_secs(5),
        );
        finished(&mut precheck).await;
        drop(request_span);
    })
    .await;
    let events = sink.precheck_events();

    // tracing 层面预检是独立的根 span，不是请求的子 span
    assert!(
        events.iter().all(|event| event.spans == PRECHECK_SPANS),
        "{events:?}"
    );
    // trace_id 记在预检 span 的字段上：文件日志顶层据此带出同一条 trace
    assert_eq!(
        sink.recorded_trace_ids("agent_startup_precheck"),
        [REQUEST_TRACE_ID]
    );
    // OpenTelemetry 里预检与请求同属一条 trace；请求自己也没有被改挂到别处
    assert_eq!(
        sink.otel_trace_ids("agent_startup_precheck"),
        [REQUEST_TRACE_ID]
    );
    assert_eq!(sink.otel_trace_ids("chat_request"), [REQUEST_TRACE_ID]);
    // 预检先结束，请求随后结束（rig-core 自己的 span 不在这两个名字里）
    let closed: Vec<&str> = sink
        .closed()
        .into_iter()
        .filter(|name| matches!(*name, "agent_startup_precheck" | "chat_request"))
        .collect();
    assert_eq!(closed, ["agent_startup_precheck", "chat_request"]);
}

/// 请求结束时预检还在跑：请求 span 必须照常关闭，否则这次请求在链路追踪和耗时统计里
/// 会被拉长到预检结束
#[tokio::test]
async fn a_running_precheck_does_not_keep_the_request_span_open() {
    use tracing_subscriber::layer::SubscriberExt;

    let server = MockServer::start(Reply::Hang).await;
    let sink = LogSink::default();
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry()
            .with(otel_layer())
            .with(sink.clone()),
    );
    let _guard = tracing::dispatcher::set_default(&dispatch);
    let cancel_token = CancellationToken::new();
    let env = agent_env(&server.base_url());
    let (mut precheck, request_span) = start_under_request(
        &env,
        &cancel_token,
        runtime_with(Duration::from_secs(30)),
        Duration::from_secs(60),
    );
    server.wait_for_requests(1).await;

    // 请求结束：请求 span 的最后一个引用被放掉，而模型探测仍挂在请求上
    drop(request_span);
    assert!(
        precheck.state.snapshot().model.is_none(),
        "the model probe must still be in flight when the request ends"
    );
    assert_eq!(
        sink.closed(),
        ["chat_request"],
        "the request span must close with the request, not with the precheck"
    );

    cancel_token.cancel();
    finished(&mut precheck).await;
    assert_eq!(sink.closed().last(), Some(&"agent_startup_precheck"));
}

// ---------------------------------------------------------------------------
// inotify
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn inotify_probe_creates_and_releases_an_instance_on_linux() {
    use super::inotify::probe;

    let InotifyOutcome::Ok { uid } = probe() else {
        panic!("expected inotify to be available, got {:?}", probe());
    };
    assert_eq!(uid, nix::unistd::getuid().as_raw());
    // 实例必须随探测结束立即关闭：泄漏描述符的话，普通 ulimit -n 下几百次就会失败
    for _ in 0..3000 {
        assert_eq!(probe(), InotifyOutcome::Ok { uid });
    }
}

#[cfg(not(target_os = "linux"))]
#[test]
fn inotify_probe_is_skipped_where_inotify_does_not_exist() {
    assert_eq!(super::inotify::probe(), InotifyOutcome::Skipped);
}

// ---------------------------------------------------------------------------
// 回归：Codex 复审 edfbd4fc 指出的三处（修复前 a_redirect_* 与变量优先级用例都失败）
// ---------------------------------------------------------------------------

const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// 诊断请求不跟随跳转。reqwest 跨源跳转只摘掉 Authorization / Cookie 这几个头，Anthropic 的
/// x-api-key 不在其中：跟随 307 等于把密钥发给另一个地址。走生产入口，被测的是生产客户端的配置。
#[tokio::test]
async fn a_redirect_is_reported_and_never_followed_for_anthropic() {
    for status in REDIRECT_STATUSES {
        let (entry, target) = redirect_pair(status, Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
        let env = HashMap::from([
            ("ANTHROPIC_BASE_URL".to_owned(), entry.base_url()),
            (
                "ANTHROPIC_API_KEY".to_owned(),
                "sk-ant-top-secret".to_owned(),
            ),
            ("ANTHROPIC_MODEL".to_owned(), "m".to_owned()),
        ]);
        let mut precheck = StartupPrecheck::start(precheck_params(&env, &CancellationToken::new()));
        finished(&mut precheck).await;

        assert!(
            target.requests().is_empty(),
            "{status}: the redirect target was reached: {:?}",
            target.requests()
        );
        assert_eq!(
            precheck.state.snapshot().model,
            Some(ModelOutcome::Failed(ModelFailure::Redirect(status))),
            "{status}"
        );
    }
}

#[tokio::test]
async fn a_redirect_is_reported_and_never_followed_for_openai_compatible() {
    for status in REDIRECT_STATUSES {
        let (entry, target) = redirect_pair(status, Reply::Status(200, OPENAI_COMPLETION_OK)).await;
        let env = agent_env_with_key(&entry.base_url(), "ak-top-secret");
        let mut precheck = StartupPrecheck::start(precheck_params(&env, &CancellationToken::new()));
        finished(&mut precheck).await;

        assert!(
            target.requests().is_empty(),
            "{status}: the redirect target was reached: {:?}",
            target.requests()
        );
        assert_eq!(
            precheck.state.snapshot().model,
            Some(ModelOutcome::Failed(ModelFailure::Redirect(status))),
            "{status}"
        );
    }
}

/// 3xx 的 detail 带上接口要求跳转去的地址，排查人不用再自己发一次请求去看
#[tokio::test]
async fn a_redirect_failure_names_the_requested_location() {
    let (entry, target) = redirect_pair(307, Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let entry_url = entry.base_url();
    let target_url = format!("{}/v1/final", target.base_url());
    let target_to_probe = resolve(&env(&[
        ("ANTHROPIC_BASE_URL", &entry_url),
        ("ANTHROPIC_API_KEY", "sk-ant-top-secret"),
        ("ANTHROPIC_MODEL", "m"),
    ]))
    .unwrap();

    let report = probe_once(&target_to_probe, &build_probe_client().unwrap()).await;

    let Some(failure) = report.failure else {
        panic!("a 307 must be reported as a failure, got {report:?}");
    };
    assert_eq!(failure.kind, ModelFailure::Redirect(307));
    assert!(failure.detail.contains(&target_url), "{}", failure.detail);
    assert!(
        !failure.detail.contains("sk-ant-top-secret"),
        "{}",
        failure.detail
    );
}

/// `openai` provider 走 Responses API：`POST {OPENAI_BASE_URL}/responses`，Bearer 密钥。
/// 这个 provider 不读 `OPENCODE_API_BASE`：给它一个回 401 的地址，确认不会被用到
#[tokio::test]
async fn the_openai_provider_is_probed_on_responses() {
    let responses_entry = MockServer::start(Reply::Status(200, OPENAI_RESPONSES_OK)).await;
    let unused_alias = MockServer::start(Reply::Status(401, r#"{"error":"stale"}"#)).await;
    let anthropic_entry = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let env = HashMap::from([
        (
            "OPENAI_BASE_URL".to_owned(),
            format!("{}/api/v1", responses_entry.base_url()),
        ),
        ("OPENAI_API_KEY".to_owned(), "ak-openai".to_owned()),
        ("OPENCODE_API_BASE".to_owned(), unused_alias.base_url()),
        ("OPENCODE_API_KEY".to_owned(), "ak-alias".to_owned()),
        ("OPENCODE_MODEL".to_owned(), "openai/gpt-5".to_owned()),
        ("ANTHROPIC_BASE_URL".to_owned(), anthropic_entry.base_url()),
        ("ANTHROPIC_API_KEY".to_owned(), "ak-anthropic".to_owned()),
    ]);
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(outcome, Some(ModelOutcome::Ok));
    assert!(model_line(&sink).contains("protocol=openai,"));
    let requests = responses_entry.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/v1/responses");
    assert_eq!(
        requests[0].headers.get("authorization").map(String::as_str),
        Some("Bearer ak-openai")
    );
    let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["model"], "gpt-5");
    assert_eq!(body["max_output_tokens"], 16, "{}", requests[0].body);
    assert!(requests[0].body.contains("hi"), "{}", requests[0].body);
    assert!(unused_alias.requests().is_empty());
    assert!(anthropic_entry.requests().is_empty());
}

/// 优先级链要落到实际发出的请求上：旧地址（回 401）不能被打到，密钥要用优先级最高的那个
#[tokio::test]
async fn the_env_priority_chain_decides_which_endpoint_is_really_probed() {
    let preferred = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let stale = MockServer::start(Reply::Status(401, r#"{"error":"stale"}"#)).await;
    let env = HashMap::from([
        ("OPENCODE_OPENAI_API_BASE".to_owned(), preferred.base_url()),
        (
            "OPENCODE_OPENAI_API_KEY".to_owned(),
            "opencode-key".to_owned(),
        ),
        ("OPENAI_BASE_URL".to_owned(), stale.base_url()),
        ("OPENAI_API_KEY".to_owned(), "generic-key".to_owned()),
        (
            "OPENCODE_MODEL".to_owned(),
            "openai-compatible/m".to_owned(),
        ),
    ]);
    let mut precheck = StartupPrecheck::start(precheck_params(&env, &CancellationToken::new()));
    finished(&mut precheck).await;

    assert_eq!(precheck.state.snapshot().model, Some(ModelOutcome::Ok));
    assert!(stale.requests().is_empty(), "{:?}", stale.requests());
    let preferred_requests = preferred.requests();
    assert_eq!(preferred_requests.len(), 1);
    assert_eq!(
        preferred_requests[0]
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("Bearer opencode-key")
    );
}

/// `anthropic-compatible` provider：地址、密钥读它自己的变量，协议是 Messages
#[tokio::test]
async fn the_anthropic_compatible_provider_is_probed_on_messages() {
    let server = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let env = HashMap::from([
        ("OPENCODE_ANTHROPIC_API_BASE".to_owned(), server.base_url()),
        (
            "OPENCODE_ANTHROPIC_API_KEY".to_owned(),
            "opencode-key".to_owned(),
        ),
        (
            "OPENCODE_MODEL".to_owned(),
            "anthropic-compatible/m".to_owned(),
        ),
    ]);
    let mut precheck = StartupPrecheck::start(precheck_params(&env, &CancellationToken::new()));
    finished(&mut precheck).await;

    assert_eq!(precheck.state.snapshot().model, Some(ModelOutcome::Ok));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/messages");
    assert_eq!(
        requests[0].headers.get("x-api-key").map(String::as_str),
        Some("opencode-key")
    );
}

/// 进程内共享的客户端要在异步线程之外构建（读系统根证书是同步 I/O），且只构建一次
#[tokio::test]
async fn the_shared_runtime_is_built_off_the_async_thread_and_only_once() {
    static CELL: std::sync::OnceLock<SharedRuntime> = std::sync::OnceLock::new();
    static BUILT_ON: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
    static BUILDS: AtomicUsize = AtomicUsize::new(0);

    fn build() -> ModelProbeRuntime {
        *BUILT_ON.lock().unwrap() = Some(std::thread::current().id());
        BUILDS.fetch_add(1, Ordering::SeqCst);
        ModelProbeRuntime::for_tests(client_with(Duration::from_secs(2)), cooldown())
    }

    // current_thread 运行时：下面的异步代码都跑在调用线程上
    let calling_thread = std::thread::current().id();
    let (first, second) = tokio::join!(shared_runtime(&CELL, build), shared_runtime(&CELL, build));

    let runtime = first.unwrap();
    assert!(Arc::ptr_eq(&runtime, &second.unwrap()));
    assert_eq!(BUILDS.load(Ordering::SeqCst), 1);
    assert_ne!(
        *BUILT_ON.lock().unwrap(),
        Some(calling_thread),
        "the client must not be built on the async calling thread"
    );
}

// ---------------------------------------------------------------------------
// 请求路径与请求体必须与 agent 的一致（按 nuwaxcode 的 provider.ts 逐条对照）
// ---------------------------------------------------------------------------

/// `OPENCODE_MODEL=anthropic/<模型>` 的 agent 环境：只配 ANTHROPIC_*
fn anthropic_provider_env(base_url: &str, opencode_model: &str) -> HashMap<String, String> {
    HashMap::from([
        ("OPENCODE_MODEL".to_owned(), opencode_model.to_owned()),
        ("ANTHROPIC_BASE_URL".to_owned(), base_url.to_owned()),
        (
            "ANTHROPIC_API_KEY".to_owned(),
            "sk-ant-top-secret".to_owned(),
        ),
    ])
}

/// 用生产的解析、探测和日志对一个环境跑一遍预检，返回模型结论和预检日志
async fn probe_with_logs(env: &HashMap<String, String>) -> (Option<ModelOutcome>, LogSink) {
    let cancel_token = CancellationToken::new();
    let (outcome, sink) = with_test_tracing(false, async {
        let mut precheck = StartupPrecheck::spawn(
            precheck_params(env, &cancel_token),
            Some(runtime_with(Duration::from_secs(2))),
            Duration::from_secs(5),
        );
        finished(&mut precheck).await;
        precheck.state.snapshot().model
    })
    .await;
    (outcome, sink)
}

fn model_line(sink: &LogSink) -> String {
    sink.precheck_events()
        .into_iter()
        .find(|event| event.message.contains("model_probe="))
        .map(|event| event.message)
        .expect("a model line")
}

/// nuwaxcode 的 `anthropic` provider 把 `ANTHROPIC_BASE_URL` 原样拼上 `/messages` 发请求
/// （`anthropic-compatible` 才补 `/v1`）。预检必须打同一条路径：agent 在 `/messages` 上 404 时，
/// 预检不能因为 `/v1/messages` 通就报 ok。
#[tokio::test]
async fn the_anthropic_provider_is_probed_at_base_url_plus_messages() {
    let server = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let env = anthropic_provider_env(
        &format!("{}/api/anthropic", server.base_url()),
        "anthropic/m",
    );
    let (outcome, _) = probe_with_logs(&env).await;

    assert_eq!(outcome, Some(ModelOutcome::Ok));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/anthropic/messages");
    assert_eq!(
        requests[0].headers.get("x-api-key").map(String::as_str),
        Some("sk-ant-top-secret")
    );
}

/// 地址已经以 `/v1` 结尾（可带尾部斜杠）：agent 和预检请求的都是 `{地址}/messages`
#[tokio::test]
async fn an_anthropic_provider_base_url_ending_in_v1_is_used_as_is() {
    for suffix in ["/api/anthropic/v1", "/api/anthropic/v1/"] {
        let server = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
        let env = anthropic_provider_env(&format!("{}{suffix}", server.base_url()), "anthropic/m");
        let (outcome, _) = probe_with_logs(&env).await;

        assert_eq!(outcome, Some(ModelOutcome::Ok), "{suffix}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{suffix}");
        assert_eq!(requests[0].path, "/api/anthropic/v1/messages", "{suffix}");
    }
}

/// `anthropic-compatible`：地址缺 `/v1` 时 agent 和预检都补上
#[tokio::test]
async fn an_anthropic_compatible_base_url_without_v1_gets_v1_appended() {
    let server = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let env = HashMap::from([
        (
            "OPENCODE_MODEL".to_owned(),
            "anthropic-compatible/m".to_owned(),
        ),
        (
            "ANTHROPIC_BASE_URL".to_owned(),
            format!("{}/api/anthropic", server.base_url()),
        ),
        (
            "ANTHROPIC_API_KEY".to_owned(),
            "sk-ant-top-secret".to_owned(),
        ),
    ]);
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(outcome, Some(ModelOutcome::Ok));
    assert_eq!(server.requests()[0].path, "/api/anthropic/v1/messages");
    assert!(model_line(&sink).contains("protocol=anthropic-compatible,"));
}

/// `anthropic/` 在 `/messages` 上 404：提示要说清两种前缀的路径规则和改法
#[tokio::test]
async fn a_404_on_the_anthropic_provider_explains_the_two_path_rules() {
    let server = MockServer::start(Reply::Status(404, r#"{"error":"not found"}"#)).await;
    let env = anthropic_provider_env(
        &format!("{}/api/anthropic", server.base_url()),
        "anthropic/m",
    );
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(outcome, Some(ModelOutcome::Failed(ModelFailure::NotFound)));
    let line = model_line(&sink);
    for part in [
        "model_probe=failed(HTTP 404)",
        "protocol=anthropic,",
        "/api/anthropic/messages",
        "anthropic-compatible/",
    ] {
        assert!(line.contains(part), "{part} missing: {line}");
    }
    assert!(!line.contains("sk-ant-top-secret"), "{line}");
}

/// 有的网关对不存在的路径回 200，应答体里才是错误（实测某家的 Anthropic 地址如此）。
/// `anthropic/` 下拿到不是 Messages 的应答，同样指向那两条路径规则
#[tokio::test]
async fn a_non_message_reply_on_the_anthropic_provider_explains_the_two_path_rules() {
    let server = MockServer::start(Reply::Status(
        200,
        r#"{"code":500,"msg":"404 NOT_FOUND","success":false}"#,
    ))
    .await;
    let env = anthropic_provider_env(
        &format!("{}/api/anthropic", server.base_url()),
        "anthropic/m",
    );
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::UnexpectedResponse))
    );
    assert!(model_line(&sink).contains("anthropic-compatible/"));
}

/// agent 用的 AI SDK openai-compatible provider 把输出上限写成 `max_tokens`。rig 的官方 OpenAI
/// 方言会把它改成 `max_completion_tokens`，通用网关不一定认
#[tokio::test]
async fn openai_compatible_requests_spell_the_output_cap_like_the_agent() {
    for model in ["deepseek-v4.1-flash-1017", "o3-mini", "gpt-5"] {
        let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
        let mut env = agent_env(&server.base_url());
        env.insert(
            "OPENCODE_MODEL".to_owned(),
            format!("openai-compatible/{model}"),
        );
        let (outcome, _) = probe_with_logs(&env).await;

        assert_eq!(outcome, Some(ModelOutcome::Ok), "{model}");
        let requests = server.requests();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["max_tokens"], 16, "{model}: {}", requests[0].body);
        assert!(
            body.get("max_completion_tokens").is_none(),
            "{model}: {}",
            requests[0].body
        );
        assert_eq!(requests[0].path, "/chat/completions", "{model}");
    }
}

/// 有的网关在密钥无效时也回 200，把错误放在正文里（实测某家的 Responses 端点如此）。rig 只报
/// “解析失败”，错误字段要从正文里取；服务端回显的密钥同样要脱敏
#[tokio::test]
async fn an_unexpected_reply_shows_its_error_fields_with_the_key_redacted() {
    let server = MockServer::start(Reply::Status(
        200,
        r#"{"code":401,"msg":"令牌已过期或验证不正确 ak-top-secret","success":false}"#,
    ))
    .await;
    let env = agent_env_with_key(&server.base_url(), "ak-top-secret");
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::UnexpectedResponse))
    );
    let line = model_line(&sink);
    assert!(
        line.contains("detail=\"HTTP 200 OK, code=401 msg=令牌已过期或验证不正确 [redacted]"),
        "{line}"
    );
    assert!(line.contains("也回 200"), "{line}");
    assert!(!line.contains("ak-top-secret"), "{line}");
}

/// 地址以 `/v1` 结尾（照网关文档填的常见形态）：原样使用，`{地址}/chat/completions`
#[tokio::test]
async fn an_openai_compatible_base_url_ending_in_v1_is_used_as_is() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let env = agent_env(&format!("{}/v1", server.base_url()));
    let (outcome, _) = probe_with_logs(&env).await;

    assert_eq!(outcome, Some(ModelOutcome::Ok));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/chat/completions");
}

// ---------------------------------------------------------------------------
// 回归：Codex 复审 872b4215 指出的三处（修复前 a_key_cut_*、only_error_fields_*、
// the_probe_requests_*、the_log_names_*、cancelling_the_first_waiter_* 都失败）
// ---------------------------------------------------------------------------

/// 按 `OPENCODE_MODEL` 的 provider 前缀配上对应的地址和密钥变量
fn provider_env(opencode_model: &str, base_url: &str) -> HashMap<String, String> {
    let mut env = HashMap::from([("OPENCODE_MODEL".to_owned(), opencode_model.to_owned())]);
    if opencode_model.starts_with("openai-compatible/") || opencode_model.starts_with("openai/") {
        env.insert("OPENAI_BASE_URL".to_owned(), base_url.to_owned());
        env.insert("OPENAI_API_KEY".to_owned(), "ak".to_owned());
    } else {
        env.insert("ANTHROPIC_BASE_URL".to_owned(), base_url.to_owned());
        env.insert("ANTHROPIC_API_KEY".to_owned(), "sk-ant".to_owned());
    }
    env
}

/// 日志片段先截断、后脱敏时，跨过截断点的密钥替换不到，残段会随空白压缩进入最终日志
#[tokio::test]
async fn a_key_cut_by_the_log_limit_never_reaches_the_log() {
    let key = "sk-ant-0123456789-abcdefghijklmnopqrstuvwxyz-9876543";
    // 350 个空格把密钥推到 400 字符的截断点上：片段里只有它的前半段
    let body = format!(r#"{{"msg":"{}{key}"}}"#, " ".repeat(350));
    let server = MockServer::start(Reply::Raw(200, body, "application/json")).await;
    let env = agent_env_with_key(&server.base_url(), key);
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::UnexpectedResponse))
    );
    let events = sink.precheck_events();
    for prefix in [&key[..20], &key[20..40]] {
        assert!(
            !events.iter().any(|event| event.message.contains(prefix)),
            "a fragment of the key reached the log: {events:?}"
        );
    }
}

/// “不是对话补全”的应答只把白名单里的错误字段写进 detail；正文其余内容可能是任何东西，
/// 不整段抄进日志
#[tokio::test]
async fn only_error_fields_of_an_unexpected_reply_reach_the_log() {
    for (body, content_type, expected) in [
        (
            r#"{"code":500,"msg":"404 NOT_FOUND","success":false,"echo":"withheld-text"}"#.to_owned(),
            "application/json",
            vec!["HTTP 200 OK, code=500 msg=404 NOT_FOUND"],
        ),
        (
            r#"{"error":{"type":"rate_limit_error","code":"1302","message":"slow down"},"debug":"withheld-text"}"#
                .to_owned(),
            "application/json",
            vec![
                "error.type=rate_limit_error",
                "error.code=1302",
                "error.message=slow down",
            ],
        ),
        (
            r#"{"data":"withheld-text","usage":{"input":1}}"#.to_owned(),
            "application/json",
            vec!["JSON object without error fields (keys: data, usage)"],
        ),
        (
            "<html><title>withheld-text</title><body>withheld-text</body></html>".to_owned(),
            "text/html",
            vec!["bytes of text/html, not a JSON object"],
        ),
    ] {
        let server = MockServer::start(Reply::Raw(200, body, content_type)).await;
        let env = agent_env(&server.base_url());
        let (outcome, sink) = probe_with_logs(&env).await;

        assert_eq!(
            outcome,
            Some(ModelOutcome::Failed(ModelFailure::UnexpectedResponse)),
            "{content_type}"
        );
        let line = model_line(&sink);
        for part in expected {
            assert!(line.contains(part), "{part} missing: {line}");
        }
        assert!(!line.contains("withheld-text"), "{line}");
    }
}

/// 跳转目标由服务端给出，可能带着凭据、查询串或 fragment：日志只留协议、主机和路径
#[tokio::test]
async fn a_redirect_location_is_logged_without_credentials_query_or_fragment() {
    let target = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let entry = MockServer::start(Reply::Redirect(
        307,
        format!(
            "https://user:password@{}/v2/messages?token=withheld-token#frag",
            target.addr
        ),
    ))
    .await;
    let env = provider_env("anthropic/m", &entry.base_url());
    // 走生产入口：不跟随跳转的是生产客户端的配置
    let cancel_token = CancellationToken::new();
    let (outcome, sink) = with_test_tracing(false, async {
        let mut precheck = StartupPrecheck::start(precheck_params(&env, &cancel_token));
        finished(&mut precheck).await;
        precheck.state.snapshot().model
    })
    .await;

    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::Redirect(307)))
    );
    let line = model_line(&sink);
    assert!(
        line.contains(&format!("https://{}/v2/messages", target.addr)),
        "{line}"
    );
    for withheld in ["user:password", "token=", "withheld-token", "#frag"] {
        assert!(
            !line.contains(withheld),
            "{withheld} reached the log: {line}"
        );
    }
    assert!(target.requests().is_empty());
}

/// agent 的 SDK 拼请求地址的方式是：去掉地址末尾的一个斜杠，直接接上接口路径，再按 URL 解析
/// （`anthropic-compatible` 由 nuwaxcode 先补 `/v1`）。地址里有查询串、fragment、多个尾斜杠、
/// 非 ASCII 路径时，这样拼出来的目标并不直观，预检必须请求同一个。期望值按同一规则用 Node 的
/// URL 解析算出。
#[tokio::test]
async fn the_probe_requests_exactly_what_the_agent_sdk_would() {
    let mut mismatches = Vec::new();
    for (opencode_model, base, expected) in [
        (
            "openai-compatible/m",
            "/api/v1//",
            "/api/v1//chat/completions",
        ),
        (
            "openai-compatible/m",
            "/gateway?tenant=demo",
            "/gateway?tenant=demo/chat/completions",
        ),
        ("openai-compatible/m", "/v1#frag", "/v1"),
        (
            "openai-compatible/m",
            "/模型/v1",
            "/%E6%A8%A1%E5%9E%8B/v1/chat/completions",
        ),
        ("openai/m", "/api/v1//", "/api/v1//responses"),
        ("anthropic/m", "/anthropic//", "/anthropic//messages"),
        (
            "anthropic/m",
            "/gateway?tenant=demo",
            "/gateway?tenant=demo/messages",
        ),
        (
            "anthropic-compatible/m",
            "/anthropic//",
            "/anthropic//v1/messages",
        ),
        (
            "anthropic-compatible/m",
            "/anthropic/v1//",
            "/anthropic/v1//v1/messages",
        ),
        (
            "anthropic-compatible/m",
            "/anthropic/messages",
            "/anthropic/messages/v1/messages",
        ),
    ] {
        let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
        let env = provider_env(opencode_model, &format!("{}{base}", server.base_url()));
        let target = resolve(&ModelEnvSnapshot::from_env(&env)).unwrap();
        let report = probe_once(&target, &client_with(Duration::from_secs(2))).await;
        let sent: Vec<String> = server.requests().into_iter().map(|r| r.path).collect();
        if sent != [expected] {
            mismatches.push(format!(
                "{opencode_model} @ {base}: expected {expected}, sent {sent:?} ({:?})",
                report.failure.map(|failure| failure.kind)
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// 日志里的请求地址就是实际发出的那个；`anthropic/` 的路径提示也用同一个地址
#[tokio::test]
async fn the_log_names_the_request_that_was_actually_sent() {
    let server = MockServer::start(Reply::Status(404, r#"{"error":"not found"}"#)).await;
    let env = provider_env(
        "anthropic/m",
        &format!("{}/gateway?tenant=demo", server.base_url()),
    );
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(outcome, Some(ModelOutcome::Failed(ModelFailure::NotFound)));
    let sent = server.requests()[0].path.clone();
    assert_eq!(sent, "/gateway?tenant=demo/messages");
    let line = model_line(&sink);
    assert!(line.contains(&format!("request={sent},")), "{line}");
    assert!(
        line.contains(&format!("{}{sent}", server.base_url())),
        "the path hint must name the request that was sent: {line}"
    );
}

/// 第一个等待方被取消（预检随 agent 结束）时，构建照常完成并留下，下一个启动不能再构建一次
#[tokio::test]
async fn cancelling_the_first_waiter_does_not_rebuild_the_shared_runtime() {
    static CELL: std::sync::OnceLock<SharedRuntime> = std::sync::OnceLock::new();
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    /// (构建已开始, 放行构建)
    static GATE: (Mutex<(bool, bool)>, std::sync::Condvar) =
        (Mutex::new((false, false)), std::sync::Condvar::new());

    fn build() -> ModelProbeRuntime {
        BUILDS.fetch_add(1, Ordering::SeqCst);
        let (lock, signal) = &GATE;
        let mut state = lock.lock().unwrap();
        state.0 = true;
        signal.notify_all();
        while !state.1 {
            state = signal.wait(state).unwrap();
        }
        ModelProbeRuntime::for_tests(client_with(Duration::from_secs(2)), cooldown())
    }

    let first = tokio::spawn(shared_runtime(&CELL, build));
    // 等构建真正开始（在阻塞线程里），再取消第一个等待方
    wait_until("the build to start", || GATE.0.lock().unwrap().0).await;
    first.abort();
    assert!(first.await.is_err(), "the first waiter is cancelled");
    // 让那次构建跑完
    {
        let mut state = GATE.0.lock().unwrap();
        state.1 = true;
        GATE.1.notify_all();
    }

    let second = tokio::time::timeout(Duration::from_secs(5), shared_runtime(&CELL, build))
        .await
        .expect("the second waiter gets the result")
        .unwrap();
    let third = shared_runtime(&CELL, build).await.unwrap();
    assert!(Arc::ptr_eq(&second, &third));
    assert_eq!(
        BUILDS.load(Ordering::SeqCst),
        1,
        "cancelling a waiter must not make the next start build the client again"
    );
}

/// 构建任务 panic：等待的启动都拿到这个失败，构建只发生一次
#[tokio::test]
async fn a_panicking_build_is_reported_to_every_waiter_and_not_retried() {
    static CELL: std::sync::OnceLock<SharedRuntime> = std::sync::OnceLock::new();
    static PANICS: AtomicUsize = AtomicUsize::new(0);

    fn build() -> ModelProbeRuntime {
        PANICS.fetch_add(1, Ordering::SeqCst);
        panic!("client construction failed on purpose");
    }

    let (first, second) = tokio::join!(shared_runtime(&CELL, build), shared_runtime(&CELL, build));

    assert_eq!(PANICS.load(Ordering::SeqCst), 1);
    for error in [first.err(), second.err()] {
        let Some(error) = error else {
            panic!("a failed build must be reported");
        };
        assert!(
            error
                .to_string()
                .contains("client construction failed on purpose"),
            "{error}"
        );
    }
}

/// 地址里带着用户名或密码：预检无法从环境变量确定 agent 会怎么请求这种地址，跳过而不是猜；
/// 日志里也不回显地址
#[tokio::test]
async fn a_base_url_with_credentials_is_skipped_and_not_probed() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let env = agent_env(&format!("https://user:hunter2-secret@{}", server.addr));
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(
        outcome,
        Some(ModelOutcome::Skipped(
            ModelProbeSkip::CredentialsInBaseUrl {
                protocol: ProbeProtocol::OpenAiCompatible,
                base_url_env: "OPENCODE_OPENAI_API_BASE / OPENCODE_API_BASE / OPENAI_BASE_URL",
            }
        ))
    );
    assert!(server.requests().is_empty());
    let line = model_line(&sink);
    assert!(line.contains("carries a username or password"), "{line}");
    assert!(
        !line.contains("hunter2-secret") && !line.contains("user:"),
        "the address must not be echoed: {line}"
    );
}

/// 不是 http / https 的地址发不出请求：归为请求构造失败
#[tokio::test]
async fn a_base_url_with_an_unsupported_scheme_is_reported_before_any_request() {
    let report = probe_once(
        &openai_target("ftp://example.com/v1", "m", "ak"),
        &client_with(Duration::from_secs(2)),
    )
    .await;

    let failure = report.failure.expect("an ftp address cannot be probed");
    assert_eq!(failure.kind, ModelFailure::UnbuildableRequest);
    assert!(
        failure.detail.contains("unsupported URL scheme"),
        "{}",
        failure.detail
    );
}

/// 密钥出现在 JSON 的键名里：列键名时把它整串留下，随后被脱敏
#[tokio::test]
async fn a_key_that_appears_as_a_json_key_name_is_redacted() {
    let key = "ak-top-secret-long-key-value";
    let server = MockServer::start(Reply::Raw(
        200,
        format!(r#"{{"{key}":1,"x":2}}"#),
        "application/json",
    ))
    .await;
    let env = agent_env_with_key(&server.base_url(), key);
    let (_, sink) = probe_with_logs(&env).await;

    let line = model_line(&sink);
    assert!(line.contains("keys: [redacted], x"), "{line}");
    assert!(!line.contains(key), "{line}");
}

/// rig 拼出的请求没有协议和主机时，agent 的请求路径放不上去：报错而不是发一个地址不对的请求
#[test]
fn a_request_without_scheme_or_authority_cannot_be_retargeted() {
    use rig_core::http_client::{Bytes, Request};

    let mut request = Request::get("/relative/only").body(Bytes::new()).unwrap();
    assert!(retarget(&mut request, "/v1/messages").is_err());
    let mut request = Request::get("https://models.example.com/v1")
        .body(Bytes::new())
        .unwrap();
    assert!(retarget(&mut request, "/gateway?tenant=demo/messages").is_ok());
    assert_eq!(
        request.uri(),
        "https://models.example.com/gateway?tenant=demo/messages"
    );
    assert!(std::error::Error::source(&RequestTargetError).is_none());
}

/// rig 把过长的错误正文截在 64 KiB 之后才交给预检。截断点落在被服务端回显的密钥中间时，
/// 留下的前半段替换不掉，同样会随空白压缩进入日志
#[tokio::test]
async fn a_key_cut_by_the_error_body_limit_never_reaches_the_log() {
    let key = "sk-ant-0123456789-abcdefghijklmnopqrstuvwxyz-9876543";
    // 64 KiB 的上限切在密钥的第 30 个字符之后
    let body = format!(
        r#"{{"message":"{}{key}"}}"#,
        " ".repeat(64 * 1024 - 14 - 30)
    );
    let server = MockServer::start(Reply::Raw(401, body, "application/json")).await;
    let env = agent_env_with_key(&server.base_url(), key);
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(outcome, Some(ModelOutcome::Failed(ModelFailure::Auth(401))));
    let events = sink.precheck_events();
    for prefix in [&key[..20], &key[..8]] {
        assert!(
            !events.iter().any(|event| event.message.contains(prefix)),
            "a fragment of the key reached the log: {events:?}"
        );
    }
}

/// 这样的请求根本发不出去：归为“请求构造失败”，不是“其它错误”
#[test]
fn a_request_that_cannot_be_retargeted_is_a_request_build_failure() {
    let error = rig_core::http_client::Error::permanent(RequestTargetError);
    assert_eq!(classify_transport(&error), ModelFailure::UnbuildableRequest);
}

// ---------------------------------------------------------------------------
// 回归：Codex 复审 dae67ebc 指出的四处（修复前本节的用例都失败）
// ---------------------------------------------------------------------------

/// 接口是通的、应答也是合法的对话补全，只是带了一个很大的附加字段。预检读到上限就停，
/// 既不把它整个读进内存，也不把它记成探测成功
#[tokio::test]
async fn a_success_reply_over_the_limit_is_not_read_whole() {
    async fn probe(server: &MockServer) -> ModelProbeReport {
        let target = openai_target(&server.base_url(), "m", "ak");
        let client = client_with(Duration::from_secs(10));
        probe_once(&target, &client).await
    }

    // 带 Content-Length：看响应头就知道超限
    let (reply, _) = large_reply(Framing::ContentLength, 256 * 1024, 8, Duration::ZERO);
    let server = MockServer::start(reply).await;
    let failure = probe(&server)
        .await
        .failure
        .expect("an oversized reply must not count as a successful probe");
    assert_eq!(failure.kind, ModelFailure::ReplyTooLarge);
    assert_eq!(
        failure.detail,
        "HTTP 200 OK, body larger than the 65536 bytes the probe reads (Content-Length 2097152)"
    );

    // 分块传输，以及读到连接关闭为止：没有长度可提前判断，只能边读边数。
    // 服务端每 200 毫秒发一块，发完要 1.4 秒以上；预检读到上限就返回，不等它发完
    for framing in [Framing::Chunked, Framing::UntilClose] {
        let (reply, progress) = large_reply(framing, 256 * 1024, 8, Duration::from_millis(200));
        let server = MockServer::start(reply).await;
        let started = Instant::now();
        let failure = probe(&server)
            .await
            .failure
            .expect("an oversized reply must not count as a successful probe");
        assert_eq!(failure.kind, ModelFailure::ReplyTooLarge, "{framing:?}");
        assert_eq!(
            failure.detail, "HTTP 200 OK, body larger than the 65536 bytes the probe reads",
            "{framing:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{framing:?}: the probe kept reading ({:?}, {} bytes sent)",
            started.elapsed(),
            progress.load(Ordering::SeqCst)
        );
    }
}

/// 跳转地址是只有主机和查询串的 `//user:password@host:port?query`：没有路径可解析时，
/// userinfo 也不能进日志
#[tokio::test]
async fn a_redirect_location_without_a_path_hides_userinfo() {
    let target = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let entry = MockServer::start(Reply::Redirect(
        307,
        format!("//user:password@{}?token=withheld-token#frag", target.addr),
    ))
    .await;
    let env = provider_env("anthropic/m", &entry.base_url());
    let cancel_token = CancellationToken::new();
    let (outcome, sink) = with_test_tracing(false, async {
        let mut precheck = StartupPrecheck::start(precheck_params(&env, &cancel_token));
        finished(&mut precheck).await;
        precheck.state.snapshot().model
    })
    .await;

    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::Redirect(307)))
    );
    let line = model_line(&sink);
    assert!(
        line.contains(&format!("Location: http://{}/\"", target.addr)),
        "{line}"
    );
    for withheld in [
        "user:password",
        "password",
        "withheld-token",
        "token=",
        "#frag",
    ] {
        assert!(
            !line.contains(withheld),
            "{withheld} reached the log: {line}"
        );
    }
    assert!(target.requests().is_empty());
}

/// agent 读地址变量的规则：没设置才往后退，设成空串就原样用（空串的别名会遮住后面的变量），
/// 并且直接拿原值拼请求地址，不 trim。期望值是按 nuwaxcode 和 SDK 的拼接顺序用 Node 算出来的
/// （`http://h` 是占位主机，比较时只看路径和查询串）。
#[tokio::test]
async fn the_probe_follows_the_agent_for_unset_empty_and_untrimmed_values() {
    /// agent 在这组环境变量下会请求的目标；发不出去（相对地址）或走官方默认地址时预检不发请求
    #[derive(Debug)]
    enum Agent {
        Requests(&'static str),
        CannotBuild,
        OfficialDefault,
    }

    type Vars = Vec<(&'static str, Option<&'static str>)>;
    let rows: Vec<(&str, Vars, Agent)> = vec![
        (
            "openai-compatible/m",
            vec![("OPENAI_BASE_URL", Some("{H}/api/v1"))],
            Agent::Requests("/api/v1/chat/completions"),
        ),
        (
            "openai-compatible/m",
            vec![
                ("OPENCODE_OPENAI_API_BASE", Some("")),
                ("OPENAI_BASE_URL", Some("{H}/api/v1")),
            ],
            Agent::CannotBuild,
        ),
        (
            "openai-compatible/m",
            vec![
                ("OPENCODE_API_BASE", Some("")),
                ("OPENAI_BASE_URL", Some("{H}/api/v1")),
            ],
            Agent::CannotBuild,
        ),
        (
            "openai-compatible/m",
            vec![("OPENAI_BASE_URL", Some(""))],
            Agent::CannotBuild,
        ),
        (
            "openai-compatible/m",
            vec![
                ("OPENCODE_OPENAI_API_BASE", Some(" ")),
                ("OPENAI_BASE_URL", Some("{H}/api/v1")),
            ],
            Agent::CannotBuild,
        ),
        (
            "openai-compatible/m",
            vec![("OPENAI_BASE_URL", Some("{H}/v1 "))],
            Agent::Requests("/v1%20/chat/completions"),
        ),
        (
            "openai-compatible/m",
            vec![
                ("OPENCODE_OPENAI_API_BASE", Some("{H}/a/")),
                ("OPENCODE_API_BASE", Some("{H}/b")),
                ("OPENAI_BASE_URL", Some("{H}/c")),
            ],
            Agent::Requests("/a/chat/completions"),
        ),
        (
            "openai-compatible/m",
            vec![
                ("OPENCODE_OPENAI_API_BASE", Some("{H}//")),
                ("OPENAI_BASE_URL", Some("{H}/c")),
            ],
            Agent::Requests("//chat/completions"),
        ),
        (
            "anthropic-compatible/m",
            vec![("ANTHROPIC_BASE_URL", Some("{H}/anthropic"))],
            Agent::Requests("/anthropic/v1/messages"),
        ),
        (
            "anthropic-compatible/m",
            vec![("ANTHROPIC_BASE_URL", Some("{H}/v1 "))],
            Agent::Requests("/v1%20/v1/messages"),
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_BASE", Some("")),
                ("ANTHROPIC_BASE_URL", Some("{H}/anthropic")),
            ],
            Agent::Requests("/anthropic/messages"),
        ),
        (
            "anthropic-compatible/m",
            vec![("OPENCODE_ANTHROPIC_API_BASE", Some(""))],
            Agent::OfficialDefault,
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_BASE", Some("")),
                ("ANTHROPIC_BASE_URL", Some("")),
            ],
            Agent::CannotBuild,
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_BASE", Some("{H}/v1 ")),
                ("ANTHROPIC_BASE_URL", Some("{H}/a")),
            ],
            Agent::Requests("/v1%20/v1/messages"),
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_BASE", Some("{H}/anthropic/v1")),
                ("ANTHROPIC_BASE_URL", Some("{H}/a")),
            ],
            Agent::Requests("/anthropic/v1/messages"),
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_BASE", Some(" ")),
                ("ANTHROPIC_BASE_URL", Some("{H}/a")),
            ],
            Agent::CannotBuild,
        ),
        (
            "anthropic-compatible/m",
            vec![("ANTHROPIC_BASE_URL", Some(""))],
            Agent::CannotBuild,
        ),
        (
            "anthropic-compatible/m",
            vec![("OPENCODE_ANTHROPIC_API_BASE", Some(" "))],
            Agent::CannotBuild,
        ),
        (
            "openai/m",
            vec![("OPENAI_BASE_URL", Some("{H}/api/v1 "))],
            Agent::Requests("/api/v1%20/responses"),
        ),
        (
            "openai/m",
            vec![("OPENAI_BASE_URL", Some(""))],
            Agent::CannotBuild,
        ),
        ("openai/m", vec![], Agent::OfficialDefault),
        (
            "openai/m",
            vec![("OPENAI_BASE_URL", Some(" "))],
            Agent::CannotBuild,
        ),
        (
            "anthropic/m",
            vec![("ANTHROPIC_BASE_URL", Some("{H}/anthropic "))],
            Agent::Requests("/anthropic%20/messages"),
        ),
        (
            "anthropic/m",
            vec![("ANTHROPIC_BASE_URL", Some(""))],
            Agent::CannotBuild,
        ),
        ("anthropic/m", vec![], Agent::OfficialDefault),
    ];

    let mut mismatches = Vec::new();
    for (opencode_model, vars, expected) in rows {
        let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
        let origin = server.base_url();
        let mut env = HashMap::from([
            ("OPENCODE_MODEL".to_owned(), opencode_model.to_owned()),
            ("OPENAI_API_KEY".to_owned(), "ak".to_owned()),
            ("ANTHROPIC_API_KEY".to_owned(), "sk-ant".to_owned()),
        ]);
        for (name, value) in &vars {
            if let Some(value) = value {
                env.insert((*name).to_owned(), value.replace("{H}", &origin));
            }
        }
        let shown: Vec<String> = vars
            .iter()
            .map(|(name, value)| format!("{name}={value:?}"))
            .collect();

        let resolved = resolve(&ModelEnvSnapshot::from_env(&env));
        let actual = match &resolved {
            Ok(target) => {
                let report = probe_once(target, &client_with(Duration::from_secs(2))).await;
                let sent: Vec<String> = server
                    .requests()
                    .into_iter()
                    .map(|request| request.path)
                    .collect();
                let concluded = report.failure.as_ref().map(|failure| failure.kind);
                match (&expected, concluded) {
                    (Agent::Requests(path), _) if sent == [*path] => Ok(()),
                    (Agent::CannotBuild, Some(ModelFailure::UnbuildableRequest))
                        if sent.is_empty() =>
                    {
                        Ok(())
                    }
                    _ => Err(format!(
                        "{opencode_model} {shown:?}: the agent would {expected:?}; the probe sent {sent:?} and concluded {concluded:?}"
                    )),
                }
            }
            Err(ModelProbeSkip::BaseUrlMissing { .. }) => match expected {
                Agent::OfficialDefault if server.requests().is_empty() => Ok(()),
                _ => Err(format!(
                    "{opencode_model} {shown:?}: the agent would {expected:?}; the probe skipped"
                )),
            },
            Err(skip) => Err(format!(
                "{opencode_model} {shown:?}: the agent would {expected:?}; the probe skipped with {skip:?}"
            )),
        };
        mismatches.extend(actual.err());
    }
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
}

/// 非 2xx 的应答也只记结构化摘要：JSON 取白名单里的错误字段，HTML 只记状态、类型和大小
#[tokio::test]
async fn a_non_2xx_reply_is_summarised_not_copied() {
    for (status, kind, body, content_type, expected) in [
        (
            401,
            ModelFailure::Auth(401),
            r#"{"error":{"message":"Invalid API Key","type":"invalid_key","echo":"withheld-text"}}"#,
            "application/json",
            vec![
                "detail=\"HTTP 401 Unauthorized,",
                "error.message=Invalid API Key",
                "error.type=invalid_key",
            ],
        ),
        (
            404,
            ModelFailure::NotFound,
            "<html><title>withheld-text</title></html>",
            "text/html",
            vec!["detail=\"HTTP 404 Not Found,", "bytes of text/html"],
        ),
    ] {
        let server = MockServer::start(Reply::Raw(status, body.to_owned(), content_type)).await;
        let env = agent_env(&server.base_url());
        let (outcome, sink) = probe_with_logs(&env).await;

        assert_eq!(outcome, Some(ModelOutcome::Failed(kind)), "{content_type}");
        let line = model_line(&sink);
        for part in expected {
            assert!(line.contains(part), "{part} missing: {line}");
        }
        assert!(!line.contains("withheld-text"), "{line}");
    }
}

/// JSON 键名和错误字段是服务端给的任意文本：其中的控制字符要转义，不能借日志换行
/// 或往终端里塞转义序列
#[tokio::test]
async fn control_characters_in_a_reply_are_escaped_in_the_log() {
    // JSON 转义：\n 换行、\u001b 终端转义字符、\u0007 响铃
    let server = MockServer::start(Reply::Raw(
        200,
        r#"{"msg":"line1\nline2\u001b[31mred","\u0007bell":1}"#.to_owned(),
        "application/json",
    ))
    .await;
    let env = agent_env(&server.base_url());
    let (outcome, sink) = probe_with_logs(&env).await;

    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::UnexpectedResponse))
    );
    let line = model_line(&sink);
    assert!(!line.chars().any(char::is_control), "{line:?}");
    assert!(line.contains("msg=line1 line2"), "{line}");
}

/// 构建在 runtime A 里开始、A 随后关闭：阻塞线程上的构建照常跑完并写入结果，同进程另一个
/// runtime 里的等待方拿得到。agent_runner 只有一个 runtime，这是进程级共享状态在多 runtime
/// 下的边界。
#[test]
fn a_build_outlives_the_runtime_that_started_it() {
    static CELL: std::sync::OnceLock<SharedRuntime> = std::sync::OnceLock::new();
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    /// (构建已开始, 放行构建)
    static GATE: (Mutex<(bool, bool)>, std::sync::Condvar) =
        (Mutex::new((false, false)), std::sync::Condvar::new());

    fn build() -> ModelProbeRuntime {
        BUILDS.fetch_add(1, Ordering::SeqCst);
        let (lock, signal) = &GATE;
        let mut state = lock.lock().unwrap();
        state.0 = true;
        signal.notify_all();
        while !state.1 {
            state = signal.wait(state).unwrap();
        }
        ModelProbeRuntime::for_tests(client_with(Duration::from_secs(2)), cooldown())
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    {
        let first = runtime();
        first.spawn(shared_runtime(&CELL, build));
        first.block_on(wait_until("the build to start", || {
            GATE.0.lock().unwrap().0
        }));
        // 关闭 runtime 时 tokio 会等已经开始的阻塞任务结束：由另一个线程在它挂着的时候放行
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            let mut state = GATE.0.lock().unwrap();
            state.1 = true;
            GATE.1.notify_all();
        });
        // 不等结果，直接关掉这个 runtime
    }

    let second = runtime();
    let got = second.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), shared_runtime(&CELL, build)).await
    });
    match got {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => panic!("the build started in the first runtime failed: {error}"),
        Err(_) => panic!("the result of the build started in the first runtime never arrived"),
    }
    assert_eq!(BUILDS.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 回归：Codex 复审 c819011c 指出的三处（修复前前四个用例都失败）
// ---------------------------------------------------------------------------

/// 同一个地址下，`anthropic-compatible` 有两条请求路径（补不补 `/v1`）。冷却键若不带地址规则，
/// 先探测 `/v1/messages` 的结果会被后来的 `/messages` 复用，服务端只收到一次请求
#[tokio::test]
async fn two_messages_paths_under_one_base_url_do_not_share_a_cooldown_result() {
    let server = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let runtime = Arc::new(ModelProbeRuntime::for_tests(
        client_with(Duration::from_secs(2)),
        ModelProbeCooldown::new(Duration::from_secs(30)),
    ));
    let base = server.base_url();
    let mut second = HashMap::from([
        (
            "OPENCODE_MODEL".to_owned(),
            "anthropic-compatible/m".to_owned(),
        ),
        ("ANTHROPIC_BASE_URL".to_owned(), base.clone()),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-ant".to_owned()),
    ]);
    let first = second.clone();
    // 只多了一个设成空串的别名：agent 的请求目标从 `/v1/messages` 变成 `/messages`
    second.insert("OPENCODE_ANTHROPIC_API_BASE".to_owned(), String::new());

    for env in [&first, &second] {
        let mut precheck = StartupPrecheck::spawn(
            precheck_params(env, &CancellationToken::new()),
            Some(Arc::clone(&runtime)),
            Duration::from_secs(5),
        );
        finished(&mut precheck).await;
        assert_eq!(
            precheck.state.snapshot().model,
            Some(ModelOutcome::Ok),
            "{env:?}"
        );
    }

    let paths: Vec<String> = server
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(paths, ["/v1/messages", "/messages"]);
}

/// agent 最终用哪个密钥，是 nuwaxcode 的 loader 和 SDK 两步选出来的：loader 用 `??` 链选值、
/// 假值不传给 SDK；SDK 拿不到选项就读环境变量，连空串也原样用，没设置才报缺少密钥。
/// `openai-compatible` 的密钥是假值时根本不加载 provider。期望值按同一顺序用 Node 算过。
#[tokio::test]
async fn the_probe_uses_the_credential_the_agent_ends_up_with() {
    /// agent 带着这个凭据发请求（回放服务记下的请求头值），或者根本没有可用的凭据
    #[derive(Debug)]
    enum Agent {
        Header(&'static str, &'static str),
        NoCredential,
    }

    type Vars = Vec<(&'static str, Option<&'static str>)>;
    let rows: Vec<(&str, Vars, Agent)> = vec![
        // anthropic-compatible：OPENCODE_ANTHROPIC_API_KEY ?? ANTHROPIC_API_KEY，再由 SDK 兜底
        (
            "anthropic-compatible/m",
            vec![("ANTHROPIC_API_KEY", Some("generic"))],
            Agent::Header("x-api-key", "generic"),
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_KEY", Some("alias")),
                ("ANTHROPIC_API_KEY", Some("generic")),
            ],
            Agent::Header("x-api-key", "alias"),
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_KEY", Some("")),
                ("ANTHROPIC_API_KEY", Some("generic")),
            ],
            Agent::Header("x-api-key", "generic"),
        ),
        (
            "anthropic-compatible/m",
            vec![
                ("OPENCODE_ANTHROPIC_API_KEY", Some("")),
                ("ANTHROPIC_API_KEY", Some("")),
            ],
            Agent::Header("x-api-key", ""),
        ),
        (
            "anthropic-compatible/m",
            vec![("ANTHROPIC_API_KEY", Some(""))],
            Agent::Header("x-api-key", ""),
        ),
        (
            "anthropic-compatible/m",
            vec![("OPENCODE_ANTHROPIC_API_KEY", Some(""))],
            Agent::NoCredential,
        ),
        ("anthropic-compatible/m", vec![], Agent::NoCredential),
        // anthropic、openai：SDK 直接读环境变量
        (
            "anthropic/m",
            vec![("ANTHROPIC_API_KEY", Some("generic"))],
            Agent::Header("x-api-key", "generic"),
        ),
        (
            "anthropic/m",
            vec![("ANTHROPIC_API_KEY", Some(""))],
            Agent::Header("x-api-key", ""),
        ),
        ("anthropic/m", vec![], Agent::NoCredential),
        (
            "openai/m",
            vec![("OPENAI_API_KEY", Some("generic"))],
            Agent::Header("authorization", "Bearer generic"),
        ),
        ("openai/m", vec![], Agent::NoCredential),
        // openai-compatible：?? 链选值，假值不加载 provider
        (
            "openai-compatible/m",
            vec![("OPENAI_API_KEY", Some("generic"))],
            Agent::Header("authorization", "Bearer generic"),
        ),
        (
            "openai-compatible/m",
            vec![
                ("OPENCODE_OPENAI_API_KEY", Some("alias")),
                ("OPENCODE_API_KEY", Some("alias-2")),
                ("OPENAI_API_KEY", Some("generic")),
            ],
            Agent::Header("authorization", "Bearer alias"),
        ),
        (
            "openai-compatible/m",
            vec![
                ("OPENCODE_OPENAI_API_KEY", Some("")),
                ("OPENAI_API_KEY", Some("generic")),
            ],
            Agent::NoCredential,
        ),
        ("openai-compatible/m", vec![], Agent::NoCredential),
    ];

    let mut mismatches = Vec::new();
    for (opencode_model, vars, expected) in rows {
        let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
        let mut env = HashMap::from([
            ("OPENCODE_MODEL".to_owned(), opencode_model.to_owned()),
            ("OPENAI_BASE_URL".to_owned(), server.base_url()),
            ("ANTHROPIC_BASE_URL".to_owned(), server.base_url()),
        ]);
        for (name, value) in &vars {
            if let Some(value) = value {
                env.insert((*name).to_owned(), (*value).to_owned());
            }
        }
        let shown: Vec<String> = vars
            .iter()
            .map(|(name, value)| format!("{name}={value:?}"))
            .collect();

        let resolved = resolve(&ModelEnvSnapshot::from_env(&env));
        let actual = match (&resolved, &expected) {
            (Ok(target), Agent::Header(name, value)) => {
                let _report = probe_once(target, &client_with(Duration::from_secs(2))).await;
                let sent: Vec<String> = server
                    .requests()
                    .iter()
                    .map(|request| {
                        format!(
                            "{name}={}",
                            request
                                .headers
                                .get(*name)
                                .map_or("<absent>", String::as_str)
                        )
                    })
                    .collect();
                (sent == [format!("{name}={value}")]).then_some(()).ok_or_else(|| {
                    format!(
                        "{opencode_model} {shown:?}: the agent would send {name}: {value:?}; the probe sent {sent:?}"
                    )
                })
            }
            (Ok(target), Agent::NoCredential) => {
                let _report = probe_once(target, &client_with(Duration::from_secs(2))).await;
                Err(format!(
                    "{opencode_model} {shown:?}: the agent has no credential to send; the probe resolved a target (base {:?}) and sent {:?}",
                    target.base_url,
                    server.requests().len()
                ))
            }
            (Err(ModelProbeSkip::NoApiKey { .. }), Agent::NoCredential) => {
                if server.requests().is_empty() {
                    Ok(())
                } else {
                    Err(format!(
                        "{opencode_model} {shown:?}: the probe skipped but still sent a request"
                    ))
                }
            }
            (Err(skip), _) => Err(format!(
                "{opencode_model} {shown:?}: the agent would {expected:?}; the probe skipped with {skip:?}"
            )),
        };
        mismatches.extend(actual.err());
    }
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
}

/// 没有可识别的错误字段时列出 JSON 键名：键名也是服务端给的任意文本，控制字符同样要转义。
/// 2xx 和非 2xx 走的是同一段摘要，两个状态码分别覆盖
#[tokio::test]
async fn control_characters_in_unknown_json_keys_are_escaped_for_both_status_codes() {
    // JSON 转义：\u0007 响铃、\u001b 终端转义字符
    for status in [200, 401] {
        let server = MockServer::start(Reply::Raw(
            status,
            r#"{"\u0007bell":1,"\u001besc":2}"#.to_owned(),
            "application/json",
        ))
        .await;
        let env = agent_env(&server.base_url());
        let (_, sink) = probe_with_logs(&env).await;

        let line = model_line(&sink);
        assert!(
            line.contains(&format!(
                "model_probe=failed({}",
                if status == 200 {
                    "unexpected_response"
                } else {
                    "HTTP 401"
                }
            )),
            "{line}"
        );
        assert!(!line.chars().any(char::is_control), "{status}: {line:?}");
        assert!(line.contains("keys:"), "{status}: {line}");
    }
}

/// `OPENCODE_MODEL` 是 JS 的真值判断：全是空白的值是真的，agent 会拿它去找 provider（找不到），
/// 预检不能当成没设置、退到“只有 ANTHROPIC_*”的路径去探测
#[tokio::test]
async fn a_whitespace_only_opencode_model_is_not_treated_as_unset() {
    let server = MockServer::start(Reply::Status(200, ANTHROPIC_MESSAGE_OK)).await;
    let env = HashMap::from([
        ("OPENCODE_MODEL".to_owned(), "  ".to_owned()),
        ("ANTHROPIC_BASE_URL".to_owned(), server.base_url()),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-ant".to_owned()),
        ("ANTHROPIC_MODEL".to_owned(), "m".to_owned()),
    ]);

    assert_eq!(
        resolve(&ModelEnvSnapshot::from_env(&env)).err(),
        Some(ModelProbeSkip::UnsupportedProvider("  ".to_owned()))
    );
    assert!(server.requests().is_empty());
}

/// 恰好等于上限的应答要完整读完并正常解析
#[tokio::test]
async fn a_reply_exactly_at_the_limit_is_read_whole() {
    let (reply, progress) = large_reply(Framing::ContentLength, 64 * 1024, 1, Duration::ZERO);
    let server = MockServer::start(reply).await;
    let report = probe_once(
        &openai_target(&server.base_url(), "m", "ak"),
        &client_with(Duration::from_secs(10)),
    )
    .await;

    assert_eq!(report.failure, None);
    assert_eq!(progress.load(Ordering::SeqCst), 64 * 1024);
}

/// 204 没有正文：不是一次成功的探测
#[tokio::test]
async fn an_empty_reply_is_not_a_success() {
    let server = MockServer::start(Reply::Raw(204, String::new(), "application/json")).await;
    let report = probe_once(
        &openai_target(&server.base_url(), "m", "ak"),
        &client_with(Duration::from_secs(2)),
    )
    .await;

    let failure = report.failure.expect("an empty reply is not a completion");
    assert_eq!(failure.kind, ModelFailure::UnexpectedResponse);
    assert_eq!(failure.detail, "HTTP 204 No Content, empty body");
}

// ---------------------------------------------------------------------------
// 回归：Codex 复审 098c6128 指出的三处（修复前本节前三个用例都失败）
// ---------------------------------------------------------------------------

/// 代理模式：两个 UUID 可以绑定不同的真实上游。同一个密钥、模型和协议不能因此复用第一次结果
#[tokio::test]
async fn review_r5_proxy_bindings_can_select_different_upstreams_for_one_key() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let first_id = "eeffce29-2bf3-4e27-8fce-883b36bf571a";
    let second_id = "4add20fa-97b2-4af7-b911-1e98ae101a33";
    let first = openai_target(
        &format!("{}/api/{first_id}", server.base_url()),
        "m",
        "PROXY_MANAGED_KEY",
    );
    let second = openai_target(
        &format!("{}/api/{second_id}", server.base_url()),
        "m",
        "PROXY_MANAGED_KEY",
    );
    let runtime = Arc::new(ModelProbeRuntime::for_tests(
        client_with(Duration::from_secs(2)),
        ModelProbeCooldown::new(Duration::from_secs(30)),
    ));
    let common_credential = "same-for-both-upstream-bindings";
    let first_upstream = proxy_upstream_fingerprint(
        "http://upstream-a.example/v1",
        common_credential,
        Some("openai"),
        true,
        None,
    );
    let second_upstream = proxy_upstream_fingerprint(
        "http://upstream-b.example/v1",
        common_credential,
        Some("openai"),
        true,
        None,
    );
    let (first_source, _) = runtime
        .probe(
            &first,
            common_credential,
            Some(first_id),
            Some(first_upstream),
        )
        .await
        .unwrap();
    assert_eq!(first_source, ProbeSource::Fresh);
    let (source, _) = runtime
        .probe(
            &second,
            common_credential,
            Some(second_id),
            Some(second_upstream),
        )
        .await
        .unwrap();
    let paths: Vec<String> = server
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        paths,
        [
            format!("/api/{first_id}/chat/completions"),
            format!("/api/{second_id}/chat/completions")
        ],
        "{source:?}"
    );
}

/// 同一真实上游配置只换 UUID：仍然共用一次探测
#[tokio::test]
async fn review_r5_same_proxy_upstream_reuses_across_uuids() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let first_id = "eeffce29-2bf3-4e27-8fce-883b36bf571a";
    let second_id = "4add20fa-97b2-4af7-b911-1e98ae101a33";
    let first = openai_target(
        &format!("{}/api/{first_id}", server.base_url()),
        "m",
        "PROXY_MANAGED_KEY",
    );
    let second = openai_target(
        &format!("{}/api/{second_id}", server.base_url()),
        "m",
        "PROXY_MANAGED_KEY",
    );
    let runtime = Arc::new(ModelProbeRuntime::for_tests(
        client_with(Duration::from_secs(2)),
        ModelProbeCooldown::new(Duration::from_secs(30)),
    ));
    let credential = "same-upstream-key";
    let upstream = proxy_upstream_fingerprint(
        "http://upstream.example/v1",
        credential,
        Some("openai"),
        true,
        None,
    );
    let (first_source, _) = runtime
        .probe(&first, credential, Some(first_id), Some(upstream))
        .await
        .unwrap();
    let (second_source, _) = runtime
        .probe(&second, credential, Some(second_id), Some(upstream))
        .await
        .unwrap();
    assert_eq!(first_source, ProbeSource::Fresh);
    assert!(matches!(second_source, ProbeSource::Cooldown { .. }));
    assert_eq!(server.requests().len(), 1);
}

/// 拿不到真实上游配置时不归一化 UUID：按实际探测地址隔离，不能赌两个 UUID 是同一个上游
#[tokio::test]
async fn review_r5_proxy_without_upstream_identity_isolates_actual_urls() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let first_id = "eeffce29-2bf3-4e27-8fce-883b36bf571a";
    let second_id = "4add20fa-97b2-4af7-b911-1e98ae101a33";
    let first = openai_target(
        &format!("{}/api/{first_id}", server.base_url()),
        "m",
        "PROXY_MANAGED_KEY",
    );
    let second = openai_target(
        &format!("{}/api/{second_id}", server.base_url()),
        "m",
        "PROXY_MANAGED_KEY",
    );
    let runtime = Arc::new(ModelProbeRuntime::for_tests(
        client_with(Duration::from_secs(2)),
        ModelProbeCooldown::new(Duration::from_secs(30)),
    ));
    let credential = "same-key";
    let (first_source, _) = runtime
        .probe(&first, credential, Some(first_id), None)
        .await
        .unwrap();
    let (second_source, _) = runtime
        .probe(&second, credential, Some(second_id), None)
        .await
        .unwrap();
    assert_eq!(first_source, ProbeSource::Fresh);
    assert_eq!(second_source, ProbeSource::Fresh);
    assert_eq!(server.requests().len(), 2);
}

/// 非法地址里带着配置的密钥：请求还没发出去，预检自己的日志也不能把它写出来
#[tokio::test]
async fn review_r5_a_malformed_url_does_not_emit_the_configured_api_key() {
    let key = "review-fake-credential-5";
    let env = agent_env_with_key(&format!("http://[not-an-ip]/v1?token={key}"), key);
    let (outcome, logs) = probe_with_logs(&env).await;
    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::UnbuildableRequest))
    );
    let line = model_line(&logs);
    assert!(
        !line.contains(key),
        "bad URL event retained the configured API key: {line}"
    );
}

/// 非 HTTP 地址的错误优先级不应取决于有没有密钥：地址先校验，再判断模型名和凭据
#[tokio::test]
async fn review_r5_a_non_http_url_has_consistent_build_failure_priority() {
    let mut env = agent_env("ftp://test.invalid/v1");
    let (with_key, _) = probe_with_logs(&env).await;
    assert_eq!(
        with_key,
        Some(ModelOutcome::Failed(ModelFailure::UnbuildableRequest))
    );
    env.remove("OPENAI_API_KEY");
    let (without_key, _) = probe_with_logs(&env).await;
    assert_eq!(
        without_key,
        Some(ModelOutcome::Failed(ModelFailure::UnbuildableRequest))
    );
}

// ---------------------------------------------------------------------------
// 回归：Codex 复审 183c2cd5 指出的三处（修复前本节前三个用例都失败）
// ---------------------------------------------------------------------------

/// 最终环境覆盖成直连地址时，缓存身份要用实际发送的直连密钥，不能继续用 launcher 注册的代理密钥
#[tokio::test]
async fn review_r6_direct_override_must_use_the_sent_credential_for_cooldown() {
    let server = MockServer::start(Reply::Status(200, OPENAI_COMPLETION_OK)).await;
    let runtime = runtime_with(Duration::from_secs(2));
    let upstream_key = "registered-proxy-credential";
    let service_uuid = "e8335180-2cb7-4768-b28e-27e3a0357efc";
    let cancel = CancellationToken::new();
    for key in ["direct-override-first", "direct-override-second"] {
        let mut vars = agent_env(&format!("http://127.0.0.1:9999/api/{service_uuid}"));
        vars.insert("OPENCODE_OPENAI_API_BASE".to_owned(), server.base_url());
        vars.insert("OPENCODE_OPENAI_API_KEY".to_owned(), key.to_owned());
        let proxy_route = format!("http://127.0.0.1:9999/api/{service_uuid}");
        let mut params = precheck_params(&vars, &cancel);
        params.proxy_api_key = Some(upstream_key);
        params.proxy_route_base_url = Some(&proxy_route);
        params.service_uuid = Some(service_uuid);
        params.proxy_upstream_fingerprint = Some(proxy_upstream_fingerprint(
            "http://proxy-upstream.invalid/v1",
            upstream_key,
            Some("openai"),
            true,
            None,
        ));
        let mut precheck =
            StartupPrecheck::spawn(params, Some(Arc::clone(&runtime)), Duration::from_secs(4));
        finished(&mut precheck).await;
        assert_eq!(precheck.state.snapshot().model, Some(ModelOutcome::Ok));
    }
    let keys: Vec<String> = server
        .requests()
        .into_iter()
        .map(|request| request.headers["authorization"].clone())
        .collect();
    assert_eq!(
        keys,
        [
            "Bearer direct-override-first",
            "Bearer direct-override-second"
        ]
    );
}

/// 缺主机的 base URL 不能从后面拼接的接口路径借到主机
#[test]
fn review_r6_a_hostless_base_must_not_get_a_host_from_the_request_suffix() {
    let vars = agent_env("http://");
    let target = resolve(&ModelEnvSnapshot::from_env(&vars)).unwrap();
    assert!(reqwest::Url::parse(&target.base_url).is_err());
    if let Ok(request) = target.request_target() {
        panic!(
            "request suffix supplied a host: {}{}",
            request.origin, request.path_and_query
        );
    }
}

/// 含 userinfo 但整体无法解析的地址只记录解析错误，不回显原始地址里的密码
#[tokio::test]
async fn review_r6_a_bad_url_with_userinfo_only_reports_the_parse_error() {
    let env = agent_env("http://local-user:fixture-url-only-secret@[bad-host]/v1");
    let (outcome, logs) = probe_with_logs(&env).await;
    assert_eq!(
        outcome,
        Some(ModelOutcome::Failed(ModelFailure::UnbuildableRequest))
    );
    let event = model_line(&logs);
    assert!(
        !event.contains("fixture-url-only-secret"),
        "malformed URL userinfo entered the emitted diagnostic: {event}"
    );
    assert!(event.contains("base_url=(unparseable base URL)"), "{event}");
    assert!(event.contains("invalid model base URL"), "{event}");
}

// ---------------------------------------------------------------------------
// 真实模型端点（默认忽略）
// ---------------------------------------------------------------------------

/// `ok` / `failed(<原因码>)` / `skipped(<原因>)` / `pending`
fn model_outcome_code(outcome: &Option<ModelOutcome>) -> String {
    match outcome {
        None => "pending".to_owned(),
        Some(ModelOutcome::Ok) => "ok".to_owned(),
        Some(ModelOutcome::Failed(failure)) => format!("failed({})", failure.code()),
        Some(ModelOutcome::Skipped(reason)) => format!("skipped({})", reason.as_str()),
    }
}

/// 对真实模型端点跑一遍预检，逐条打印 `[DIAG]` 日志行。默认忽略：要花用户的额度，也需要真实配置。
///
/// `RCODER_PRECHECK_LIVE_TARGETS` 指向一个 JSON 数组，每项是
/// `{"id": "…", "env": {agent 的环境变量}, "expect": "ok" 或 "failed(<原因码>)"}`；
/// `expect` 可省略，省略时只打印结论。可选的 `RCODER_PRECHECK_LIVE_ONLY` 是逗号分隔的 id，
/// 只跑其中几条。文件里是真实密钥，不要放进仓库。没设这个变量时明确失败。
#[tokio::test]
#[ignore = "spends real model quota; needs RCODER_PRECHECK_LIVE_TARGETS"]
async fn live_probe_against_real_endpoints() {
    let path = std::env::var("RCODER_PRECHECK_LIVE_TARGETS")
        .expect("RCODER_PRECHECK_LIVE_TARGETS must name a JSON file of cases");
    let only: Vec<String> = std::env::var("RCODER_PRECHECK_LIVE_ONLY")
        .map(|list| list.split(',').map(str::trim).map(str::to_owned).collect())
        .unwrap_or_default();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    let cases: Vec<serde_json::Value> = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{path} is not a JSON array: {error}"));
    assert!(!cases.is_empty(), "{path} has no cases");

    let mut seen = Vec::new();
    let mut mismatches = Vec::new();
    for case in &cases {
        let id = case["id"].as_str().unwrap_or("<unnamed>").to_owned();
        if !only.is_empty() && !only.contains(&id) {
            continue;
        }
        seen.push(id.clone());
        let env: HashMap<String, String> = case["env"]
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| {
                        (key.clone(), value.as_str().unwrap_or_default().to_owned())
                    })
                    .collect()
            })
            .unwrap_or_default();

        // 每条用例用自己的冷却。生产那份按（协议、地址、模型、密钥）复用 30 秒内的结果，
        // 只差一个字段的相邻用例会读到上一条的结论。
        let runtime = Arc::new(ModelProbeRuntime::for_tests(
            build_probe_client().unwrap(),
            ModelProbeCooldown::new(Duration::ZERO),
        ));
        let cancel_token = CancellationToken::new();
        let started = Instant::now();
        let (outcome, sink) = with_test_tracing(false, async {
            let mut precheck = StartupPrecheck::spawn(
                precheck_params(&env, &cancel_token),
                Some(runtime),
                Duration::from_secs(25),
            );
            let task = precheck.task.as_mut().expect("the precheck task handle");
            tokio::time::timeout(Duration::from_secs(40), &mut *task)
                .await
                .expect("the live probe ends within its budget")
                .unwrap();
            precheck.state.snapshot().model
        })
        .await;

        println!(
            "=== {id}: model_probe={} ({} ms)",
            model_outcome_code(&outcome),
            started.elapsed().as_millis()
        );
        for event in sink.precheck_events() {
            if event.message.contains("model_probe=") {
                println!("    {} {}", event.level, event.message);
            }
        }

        let events = sink.precheck_events();
        for (name, value) in &env {
            if name.ends_with("_API_KEY") && !value.is_empty() {
                assert!(
                    !events
                        .iter()
                        .any(|event| event.message.contains(value.as_str())),
                    "{id}: the api key reached the precheck log"
                );
            }
        }
        if let Some(expect) = case["expect"].as_str()
            && model_outcome_code(&outcome) != expect
        {
            mismatches.push(format!(
                "{id}: expected {expect}, got {}",
                model_outcome_code(&outcome)
            ));
        }
    }
    let wanted = if only.is_empty() {
        cases.len()
    } else {
        only.len()
    };
    assert_eq!(
        seen.len(),
        wanted,
        "every requested id must exist: {seen:?}"
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// 共享客户端在一个不属于任何 runtime 的线程上构建，这是它的前提：哪天依赖升级让客户端的
/// 构造离不开 runtime，这条会先红
#[test]
fn the_probe_client_builds_without_a_runtime() {
    let built = std::thread::spawn(|| {
        build_probe_client()
            .map(|_| "ok")
            .map_err(|error| error.to_string())
    })
    .join();
    assert!(matches!(built, Ok(Ok("ok"))), "{built:?}");
}
