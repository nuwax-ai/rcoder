//! create 全流程的失败分类与收尾。

use std::time::{Duration, Instant};

use docker_manager::runtime::k8s_sandbox::SandboxRuntime;
use shared_types::sandbox::{
    OpensandboxControl, OpensandboxCreateRequest, OpensandboxError, OpensandboxInstanceState,
    OpensandboxStore, codes, sha256_hex,
};

use super::{Execd, Harness, IMAGE, PodPlan, Upload, at, at_ms};

const QUOTA: &str = codes::QUOTA_EXCEEDED;
const TIMEOUT: &str = codes::POD_READY_TIMEOUT;

fn request(template_id: &str) -> OpensandboxCreateRequest {
    Harness::request(template_id)
}

async fn create_error(h: &Harness, request: OpensandboxCreateRequest) -> OpensandboxError {
    h.manager
        .create(&h.principal, request)
        .await
        .expect_err("create must fail")
}

#[tokio::test]
async fn create_returns_a_running_instance_shaped_by_the_request() {
    let h = Harness::new(5, 1).await;
    let request = OpensandboxCreateRequest {
        timeout_seconds: Some(600),
        cpu_millicores: Some(1500),
        memory_mib: Some(3072),
        ..request("osb-base")
    };
    let view = h
        .manager
        .create(&h.principal, request)
        .await
        .expect("create");

    assert_eq!(view.state, OpensandboxInstanceState::Running);
    assert_eq!(
        view.id.len(),
        12,
        "沙箱 id 是 12 位小写十六进制：{}",
        view.id
    );
    assert!(
        view.id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "{}",
        view.id
    );
    assert_eq!(view.image, IMAGE);
    assert_eq!(view.metadata["team"], "core");
    // 存活时长从创建时刻起算：到期时刻 = 创建时刻 + timeout
    let expires = view.expires_at.expect("running instances expire");
    assert_eq!(expires - view.created_at, chrono::Duration::seconds(600));

    let row = h.row(&view.id).await;
    assert_eq!(row.tenant_id, "tenant-a");
    assert_eq!(row.key_id.as_deref(), Some("key-1"));
    assert_eq!(row.revoke_generation, 1);
    assert_eq!(row.env, vec![("K".to_string(), "V".to_string())]);
    assert_eq!(row.expires_at_us, Some(expires.timestamp_micros()));
    assert_eq!(
        row.hard_deadline_us,
        Some(row.created_at_us + 3_600_000_000),
        "硬顶 = 创建时刻 + 模板 ttl 上限"
    );
    assert!(row.ready_at_us.is_some());
    assert_eq!(
        (row.template_id.as_str(), row.template_revision),
        ("osb-base", 1)
    );

    // Pod：OpenSandbox 的姿态，租户 env 不进 Pod，令牌与行上的摘要对得上
    let pod = h.runtime.pod_of(&view.id).expect("pod");
    assert_eq!(pod.pod.name, row.pod_name);
    assert_eq!(pod.pod.name, format!("osb-{}", view.id));
    assert_eq!(pod.pod.image, IMAGE);
    assert_eq!(pod.pod.cpu_millicores, 1500);
    assert_eq!(pod.pod.memory_mib, 3072);
    assert_eq!(
        pod.pod.env,
        vec![(
            "EXECD_ENVS".to_string(),
            "/opt/opensandbox/.env".to_string()
        )],
        "Pod 的环境变量里只有 env 文件的位置：租户 env 不进 Pod"
    );
    assert!(pod.pod.volume_mounts.is_empty());
    assert_eq!(
        pod.pod.max_lifetime_seconds,
        3_600 + 5 + 120,
        "Pod 的硬顶 = 实例硬顶 + 创建预算 + 余量"
    );
    let SandboxRuntime::ExecD { access_token_hash } = &pod.pod.runtime else {
        panic!("opensandbox pods run execd");
    };
    // Pod 规格里只有令牌的 sha256 校验子：从库里的密文还原出明文，确认它不在 Pod 规格里
    let plaintext = h
        .cipher
        .decrypt(row.encrypted_execd_token.as_deref().unwrap())
        .unwrap();
    assert_eq!(access_token_hash, &row.execd_token_hash);
    assert_eq!(access_token_hash, &sha256_hex(&plaintext));
    assert!(plaintext.len() >= 32, "令牌是随机的长串");
    assert!(
        !format!("{:?}", pod.pod).contains(&plaintext),
        "Pod 规格里没有明文令牌"
    );
    assert!(
        row.encrypted_execd_token
            .as_deref()
            .is_some_and(|stored| !stored.contains(plaintext.as_str())),
        "行上只落密文"
    );
    // 就绪链验令牌：带令牌、错令牌各一次，用的是轻量接口——不等 /metrics 的那 1 秒
    assert_eq!(h.runtime.readiness_probes(), 2);
    assert_eq!(h.runtime.metrics_probes(), 0);
}

#[tokio::test]
async fn create_rejects_unknown_templates_and_out_of_range_values_without_side_effects() {
    let h = Harness::new(5, 1).await;
    let out_of_range_timeout = OpensandboxCreateRequest {
        timeout_seconds: Some(59),
        ..request("osb-base")
    };
    let too_long = OpensandboxCreateRequest {
        timeout_seconds: Some(3_601),
        ..request("osb-base")
    };
    let too_much_cpu = OpensandboxCreateRequest {
        cpu_millicores: Some(4_001),
        ..request("osb-base")
    };
    let too_much_memory = OpensandboxCreateRequest {
        memory_mib: Some(8_193),
        ..request("osb-base")
    };
    let zero_cpu = OpensandboxCreateRequest {
        cpu_millicores: Some(0),
        ..request("osb-base")
    };
    let zero_memory = OpensandboxCreateRequest {
        memory_mib: Some(0),
        ..request("osb-base")
    };
    for (case, needle) in [
        (request("no-such-template"), "is not a registered template"),
        // 配置里停用的模板对外不存在
        (request("osb-off"), "is not a registered template"),
        (
            out_of_range_timeout,
            "Sandbox timeout 59s is below the minimum of 60s",
        ),
        (
            too_long,
            "Sandbox timeout 3601s exceeds configured maximum of 3600s.",
        ),
        (too_much_cpu, "between 1m and 4000m"),
        (zero_cpu, "between 1m and 4000m"),
        (too_much_memory, "between 1Mi and 8192Mi"),
        (zero_memory, "between 1Mi and 8192Mi"),
    ] {
        let error = create_error(&h, case).await;
        assert_eq!(error.status, 400, "{}", error.message);
        assert_eq!(error.code, codes::INVALID_PARAMETER, "{}", error.message);
        assert!(error.message.contains(needle), "{}", error.message);
    }
    assert_eq!(h.runtime.pod_count(), 0, "校验失败不建 Pod");
    assert!(
        h.store.list_non_terminal().await.unwrap().is_empty(),
        "校验失败不落行"
    );

    // 省略 timeout 与规格：用模板上限和默认规格
    let view = h
        .manager
        .create(
            &h.principal,
            OpensandboxCreateRequest {
                timeout_seconds: None,
                cpu_millicores: None,
                memory_mib: None,
                ..request("osb-base")
            },
        )
        .await
        .expect("timeout defaults to the template maximum");
    assert_eq!(view.state, OpensandboxInstanceState::Running);
    let row = h.row(&view.id).await;
    assert_eq!(
        row.expires_at_us,
        Some(row.created_at_us + 3_600_000_000),
        "省略 timeout：活到硬顶"
    );
    assert_eq!((row.cpu_millicores, row.memory_mib), (1000, 2048));
}

#[tokio::test]
async fn an_unschedulable_pod_fails_fast_with_quota_exceeded() {
    let h = Harness::new(60, 1).await;
    h.runtime.plan(PodPlan::Unschedulable);
    let started = Instant::now();
    let error = create_error(&h, request("osb-base")).await;

    assert_eq!(
        (error.status, error.code),
        (403, QUOTA),
        "{}",
        error.message
    );
    assert_eq!(
        error.message,
        "Namespace ResourceQuota exceeded: 0/1 nodes are available: 1 Insufficient cpu.",
        "调度器的原因带给调用方（上游同款）"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "调度不上持续过宽限就失败，不等 60 秒的预算：{:?}",
        started.elapsed()
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Insufficient cpu")),
        "{:?}",
        row.failure_reason
    );
    assert_eq!(h.runtime.pod_count(), 0, "失败的 Pod 被回收");
}

#[tokio::test]
async fn transient_contention_does_not_fail_the_create() {
    let h = Harness::new(60, 2).await;
    h.runtime.script(vec![
        (Duration::ZERO, PodPlan::Unschedulable),
        (at_ms(1_200), PodPlan::Running),
    ]);
    let view = h
        .manager
        .create(&h.principal, request("osb-base"))
        .await
        .expect("create");
    assert_eq!(view.state, OpensandboxInstanceState::Running);
}

/// 宽限计时看的是"连续放不下"：中间排上过一次，计时从头来。
#[tokio::test]
async fn the_unschedulable_grace_timer_restarts_once_the_pod_becomes_schedulable() {
    let h = Harness::new(60, 1).await;
    h.runtime.script(vec![
        (Duration::ZERO, PodPlan::Unschedulable),
        (at(1), PodPlan::Pending),
        (at(4), PodPlan::Unschedulable),
    ]);
    let started = Instant::now();
    let error = create_error(&h, request("osb-base")).await;

    assert_eq!(
        (error.status, error.code),
        (403, QUOTA),
        "{}",
        error.message
    );
    // 计时不重置的话，第 1 秒起第一次"连续放不下"在约 1.5 秒时就够了宽限
    assert!(
        started.elapsed() >= Duration::from_millis(4_500),
        "应当等到第二次连续放不下满 1 秒才失败：{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn an_image_pull_that_never_finishes_times_out_with_504() {
    let h = Harness::new(1, 1).await;
    h.runtime.plan(PodPlan::Pending);
    let error = create_error(&h, request("osb-base")).await;

    assert_eq!(
        (error.status, error.code),
        (504, TIMEOUT),
        "调度器没报放不下，不算配额问题：{}",
        error.message
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("did not start within the create budget")),
        "{:?}",
        row.failure_reason
    );
    assert_eq!(h.runtime.pod_count(), 0, "超预算的 Pod 被回收");
}

#[tokio::test]
async fn pod_creation_failures_map_to_quota_or_a_detail_free_internal_error() {
    let h = Harness::new(5, 1).await;
    h.runtime
        .create_error("pods is forbidden: exceeded quota: requests.cpu, requested: 1, limited: 0");
    let quota = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (quota.status, quota.code),
        (403, QUOTA),
        "{}",
        quota.message
    );
    assert_eq!(
        h.row_of_only().await.desired_state,
        OpensandboxInstanceState::Failed
    );

    h.store.clear_rows().await;
    h.runtime
        .create_error("admission webhook denied the request: secret-policy internal detail");
    let api = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (api.status, api.code),
        (500, codes::API_ERROR),
        "{}",
        api.message
    );
    assert_eq!(
        api.message, "Failed to create sandbox pod",
        "K8s 的原始报文不进响应"
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("admission webhook")),
        "细节留在行上，供排查"
    );
}

#[tokio::test]
async fn a_pod_that_fails_to_start_is_500_pod_failed() {
    let h = Harness::new(5, 1).await;
    h.runtime.plan(PodPlan::Failed);
    let error = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (error.status, error.code),
        (500, codes::POD_FAILED),
        "{}",
        error.message
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("pod reached phase Failed")
    );
    assert_eq!(h.runtime.pod_count(), 0, "失败的 Pod 被回收");
}

/// Pod 对象在启动途中就没了（被外力删掉），而实例并没有被销毁：按启动失败处理。
#[tokio::test]
async fn a_pod_that_vanishes_mid_creation_is_500_pod_failed() {
    let h = Harness::new(5, 1).await;
    h.runtime.script(vec![
        (Duration::ZERO, PodPlan::Pending),
        (at_ms(700), PodPlan::Vanished),
    ]);
    let error = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (error.status, error.code),
        (500, codes::POD_FAILED),
        "{}",
        error.message
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("vanished")),
        "{:?}",
        row.failure_reason
    );
    assert_eq!(h.runtime.pod_count(), 0);
}

#[tokio::test]
async fn an_execd_that_never_answers_times_out_with_504() {
    let h = Harness::new(1, 1).await;
    h.runtime.execd(Execd::Silent);
    let started = Instant::now();
    let error = create_error(&h, request("osb-base")).await;

    assert_eq!(
        (error.status, error.code),
        (504, TIMEOUT),
        "{}",
        error.message
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("execd did not answer /ping within the create budget"),
        "就绪探测的每一步各自留原因"
    );
    assert_eq!(h.runtime.pod_count(), 0, "超预算的 Pod 被回收");
}

/// execd 起来了但不认发给它的令牌：第二步探测超预算，实例不发布。
#[tokio::test]
async fn an_execd_that_rejects_its_own_token_times_out_with_504() {
    let h = Harness::new(1, 1).await;
    h.runtime.execd(Execd::RejectsAll);
    let error = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (error.status, error.code),
        (504, TIMEOUT),
        "{}",
        error.message
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert_eq!(
        row.failure_reason.as_deref(),
        Some(
            "execd did not accept the access token within the create budget \
             (the image must carry execd release-1.3.0-rc.4 or later: older execd cannot verify a sha256 token)",
        )
    );
    assert_eq!(h.runtime.pod_count(), 0);
}

/// 就绪的最后一步是验证鉴权链：execd 对错令牌也放行，实例不能发布。
#[tokio::test]
async fn an_execd_without_token_auth_is_never_published() {
    let h = Harness::new(5, 1).await;
    h.runtime.execd(Execd::NoAuth);
    let error = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (error.status, error.code),
        (500, codes::INTERNAL_ERROR),
        "{}",
        error.message
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("invalid access token")),
        "{:?}",
        row.failure_reason
    );
    assert_eq!(h.runtime.pod_count(), 0);
}

#[tokio::test]
async fn a_transient_status_error_does_not_fail_the_create() {
    let h = Harness::new(5, 1).await;
    h.runtime.status_errors(2);
    let view = h
        .manager
        .create(&h.principal, request("osb-base"))
        .await
        .expect("create");
    assert_eq!(view.state, OpensandboxInstanceState::Running);
}

/// 探测请求的瞬时失败（execd 刚起时的抖动）不算就绪探测失败：预算内重试。
#[tokio::test]
async fn transient_probe_errors_do_not_fail_the_create() {
    let h = Harness::new(5, 1).await;
    h.runtime.probe_errors(4);
    let started = Instant::now();
    let view = h
        .manager
        .create(&h.principal, request("osb-base"))
        .await
        .expect("create");
    assert_eq!(view.state, OpensandboxInstanceState::Running);
    assert!(
        started.elapsed() >= Duration::from_millis(1_100),
        "四次探测失败各等一轮探测间隔：{:?}",
        started.elapsed()
    );
}

/// 创建失败时 Pod 删不掉：不谎称完成，行留在 Stopping 并带着原因，回收器删掉 Pod 后落 Failed。
#[tokio::test]
async fn a_failed_create_whose_pod_cannot_be_deleted_is_left_to_the_reaper() {
    let h = Harness::new(1, 1).await;
    h.runtime.execd(Execd::Silent);
    h.runtime.fail_deletes();
    let error = create_error(&h, request("osb-base")).await;
    assert_eq!((error.status, error.code), (504, TIMEOUT));

    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Stopping);
    assert_eq!(row.revoke_generation, 2);
    assert_eq!(row.expires_at_us, Some(0));
    assert!(row.failure_reason.is_some());
    assert_eq!(h.runtime.pod_count(), 1, "Pod 还在");

    h.runtime.allow_deletes();
    h.manager.sweep().await;
    let row = h.row_of_only().await;
    assert_eq!(
        row.desired_state,
        OpensandboxInstanceState::Failed,
        "带着原因的撤销最终落 Failed"
    );
    assert!(row.failure_reason.is_some());
    assert_eq!(h.runtime.pod_count(), 0);
}

/// 租户 env 经沙箱里的 `EXECD_ENVS` 文件下发：带着实例自己的令牌上传到 execd 的文件接口，
/// 内容是 execd 的 env 文件格式。Pod 的环境变量里只有文件的位置。
#[tokio::test]
async fn the_tenant_env_is_written_into_the_sandbox_env_file() {
    let h = Harness::new(5, 1).await;
    let request = OpensandboxCreateRequest {
        env: [
            ("A", "1"),
            ("PATH_HINT", "/usr/bin:$PATH"),
            ("NOTE", "it's \"q\""),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect(),
        ..request("osb-base")
    };
    let view = h
        .manager
        .create(&h.principal, request)
        .await
        .expect("create");
    assert_eq!(view.state, OpensandboxInstanceState::Running);

    let uploads = h.runtime.uploads();
    assert_eq!(uploads.len(), 1, "写一次 env 文件");
    let Upload {
        url,
        headers,
        body,
        timeout,
    } = &uploads[0];
    // 上传是一次性写一个几十 KiB 的 multipart，给得比 3 秒的就绪探活宽
    assert_eq!(*timeout, Duration::from_secs(10));
    let pod = h.runtime.pod_of(&view.id).unwrap();
    let row = h.row(&view.id).await;
    let SandboxRuntime::ExecD { access_token_hash } = &pod.pod.runtime else {
        panic!("opensandbox pods run execd");
    };
    let plaintext = h
        .cipher
        .decrypt(row.encrypted_execd_token.as_deref().unwrap())
        .unwrap();
    assert_eq!(access_token_hash, &row.execd_token_hash);
    assert_eq!(
        url.as_str(),
        format!("http://{}:44772/files/upload", pod.ip)
    );
    assert!(
        // 出示的是明文令牌（它的摘要与 Pod 里的校验子对得上），不是摘要本身
        headers.contains(&("X-EXECD-ACCESS-TOKEN".to_string(), plaintext)),
        "带的是这个实例自己的令牌：{headers:?}"
    );
    let (_, content_type) = headers
        .iter()
        .find(|(name, _)| name == "Content-Type")
        .expect("content type");
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .expect("multipart");
    let body = String::from_utf8(body.clone()).expect("utf-8 body");
    assert!(body.starts_with(&format!("--{boundary}\r\n")), "{body}");
    assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");
    // 与钉版 `parseUploadForm` 要求一致：两个带 filename 的文件分片，名字是 metadata 与 file
    assert!(
        body.contains(
            "Content-Disposition: form-data; name=\"metadata\"; filename=\"metadata.json\"\r\nContent-Type: application/json\r\n\r\n{\"path\":\"/opt/opensandbox/.env\"}\r\n"
        ),
        "{body}"
    );
    assert!(
        body.contains(
            "Content-Disposition: form-data; name=\"file\"; filename=\"env\"\r\nContent-Type: application/octet-stream\r\n\r\nA='1'\nNOTE=\"it's \\\"q\\\"\"\nPATH_HINT='/usr/bin:$PATH'\n\r\n"
        ),
        "文件内容是 execd 的 env 文件格式，键按字典序：{body}"
    );
}

#[tokio::test]
async fn instances_without_env_do_not_touch_the_env_file() {
    let h = Harness::new(5, 1).await;
    let view = h
        .manager
        .create(
            &h.principal,
            OpensandboxCreateRequest {
                env: Default::default(),
                ..request("osb-base")
            },
        )
        .await
        .expect("create");
    assert_eq!(view.state, OpensandboxInstanceState::Running);
    assert!(h.runtime.uploads().is_empty(), "没有 env 就不写文件");
}

/// env 文件写不进去：实例不能发布——返回 Running 之后的第一条命令就会看不到这些变量。
#[tokio::test]
async fn an_env_file_that_cannot_be_written_fails_the_create_before_it_is_published() {
    let h = Harness::new(5, 1).await;
    h.runtime.upload_status(503);
    let error = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (error.status, error.code),
        (500, codes::INTERNAL_ERROR),
        "{}",
        error.message
    );
    let row = h.row_of_only().await;
    assert_eq!(row.desired_state, OpensandboxInstanceState::Failed);
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("env file upload answered 503")),
        "{:?}",
        row.failure_reason
    );
    assert_eq!(h.runtime.pod_count(), 0, "Pod 被回收");
}

/// 无法无损写进 env 文件的值、不合规的名字：在任何副作用之前拒绝，并指出是哪个键。
#[tokio::test]
async fn env_that_cannot_be_delivered_is_rejected_before_any_side_effect() {
    let h = Harness::new(5, 1).await;
    for (key, value, needle) in [
        ("BAD KEY", "v", "not a valid environment variable name"),
        ("EXECD_ACCESS_TOKEN", "x", "reserved"),
        (
            "PWD_HINT",
            "it's $HOME",
            "both a single quote and a dollar sign",
        ),
        ("NUL", "a\0b", "must not contain NUL"),
    ] {
        let error = create_error(
            &h,
            OpensandboxCreateRequest {
                env: [(key.to_string(), value.to_string())].into_iter().collect(),
                ..request("osb-base")
            },
        )
        .await;
        assert_eq!(
            (error.status, error.code),
            (400, codes::INVALID_PARAMETER),
            "{key}: {}",
            error.message
        );
        assert!(error.message.contains(key), "{key}: {}", error.message);
        assert!(error.message.contains(needle), "{key}: {}", error.message);
    }
    assert_eq!(h.runtime.pod_count(), 0, "校验失败不建 Pod");
    assert!(h.store.all_rows().is_empty(), "校验失败不落行");
    assert!(h.runtime.uploads().is_empty());
}

/// 沙箱 id 是随机的，撞上已有行时换一个重来：绝不把别人的行当成自己的创建结果。
#[tokio::test]
async fn a_sandbox_id_that_collides_with_an_existing_one_is_redrawn() {
    let h = Harness::new(5, 1).await;
    let taken = h.running("aaaaaaaaaaaa", "tenant-b", "key-2").await;
    h.store.collide_times(2);

    let view = h
        .manager
        .create(&h.principal, request("osb-base"))
        .await
        .expect("create");
    assert_ne!(view.id, taken.sandbox_id);
    let row = h.row(&view.id).await;
    assert_eq!(row.tenant_id, "tenant-a", "拿到的是自己的行");
    assert_eq!(row.desired_state, OpensandboxInstanceState::Running);
    assert_eq!(h.store.all_rows().len(), 2);
    assert!(h.runtime.pod_of(&view.id).is_some());

    // 连撞三次：放弃，不落行、不建 Pod
    h.store.collide_times(3);
    let error = create_error(&h, request("osb-base")).await;
    assert_eq!(
        (error.status, error.code),
        (500, codes::INTERNAL_ERROR),
        "{}",
        error.message
    );
    assert_eq!(h.store.all_rows().len(), 2, "没落下新行");
    assert_eq!(h.runtime.pod_count(), 2, "也没建 Pod");
}
