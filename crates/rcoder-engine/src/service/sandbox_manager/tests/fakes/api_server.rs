//! 假 K8s API server：只应答编排核心会发的几个请求——Pod 的建 / 查 / 删、PVC 列表。
//! 建出来的 Pod 默认一直是 Pending（永远不就绪）；建 Pod 的请求可以挂在闸门上，由用例放开。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use docker_manager::runtime::k8s_sandbox::SandboxK8s;
use tokio::sync::watch;

/// 假 API server 收到的东西。
#[derive(Default)]
pub struct ApiState {
    /// Pod 名 → phase。
    pub pods: BTreeMap<String, String>,
    pub created: Vec<String>,
    pub deleted: Vec<String>,
    /// Pod 名 → 请求里的 `spec.priorityClassName`（没有就是 None）。
    pub priority_classes: BTreeMap<String, Option<String>>,
    /// Pod 名 → 最近一次 PATCH 写下的 activeDeadlineSeconds。
    pub deadlines: BTreeMap<String, i64>,
    /// Some = 新建 Pod 统一返回这个 403 原因。
    pub create_rejection: Option<String>,
    /// 只拒绝下一次新建 Pod；用于验证一个模板失败不阻断其它模板。
    pub next_create_rejection: Option<String>,
    /// true = 之后新建的 Pod 直接是 Running。
    pub new_pods_running: bool,
    /// 下一次真正删掉一个 Pod 之后调用一次：模拟锁会话恰好在一次回收之后断开。
    after_delete: Option<Box<dyn FnOnce() + Send>>,
    /// 下一次建出一个 Pod 之后调用一次：模拟锁会话在一个保温实例建出来、还没等到就绪时断开。
    after_create: Option<Box<dyn FnOnce() + Send>>,
}

struct Gates {
    hold: watch::Sender<bool>,
    waiting: watch::Sender<u32>,
    hold_get: watch::Sender<bool>,
    get_waiting: watch::Sender<u32>,
    hold_patch: watch::Sender<bool>,
    patch_waiting: watch::Sender<u32>,
}

impl Gates {
    fn new() -> Self {
        let (hold, _) = watch::channel(false);
        let (waiting, _) = watch::channel(0u32);
        let (hold_get, _) = watch::channel(false);
        let (get_waiting, _) = watch::channel(0u32);
        let (hold_patch, _) = watch::channel(false);
        let (patch_waiting, _) = watch::channel(0u32);
        Self {
            hold,
            waiting,
            hold_get,
            get_waiting,
            hold_patch,
            patch_waiting,
        }
    }

    fn server(&self) -> ServerGates {
        ServerGates {
            hold: self.hold.subscribe(),
            waiting: self.waiting.clone(),
            hold_get: self.hold_get.subscribe(),
            get_waiting: self.get_waiting.clone(),
            hold_patch: self.hold_patch.subscribe(),
            patch_waiting: self.patch_waiting.clone(),
        }
    }
}

#[derive(Clone)]
struct ServerGates {
    hold: watch::Receiver<bool>,
    waiting: watch::Sender<u32>,
    hold_get: watch::Receiver<bool>,
    get_waiting: watch::Sender<u32>,
    hold_patch: watch::Receiver<bool>,
    patch_waiting: watch::Sender<u32>,
}

pub struct FakeApiServer {
    address: std::net::SocketAddr,
    state: Arc<Mutex<ApiState>>,
    namespace: String,
    gates: Gates,
}

impl FakeApiServer {
    pub async fn start(namespace: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake API server");
        let address = listener.local_addr().expect("local address");
        let state = Arc::new(Mutex::new(ApiState::default()));
        let gates = Gates::new();
        tokio::spawn(serve(listener, state.clone(), gates.server()));
        Self {
            address,
            state,
            namespace: namespace.to_string(),
            gates,
        }
    }

    /// 指向这个假 API server 的沙箱 K8s 客户端（与正式装配用的是同一个类型）。
    pub fn k8s(&self) -> SandboxK8s {
        drop(rustls::crypto::ring::default_provider().install_default());
        let config = kube::Config::new(format!("http://{}", self.address).parse().expect("URI"));
        let client = kube::Client::try_from(config).expect("kube client");
        SandboxK8s::new(client, self.namespace.clone())
    }

    pub fn pods(&self) -> BTreeMap<String, String> {
        self.state.lock().unwrap().pods.clone()
    }

    pub fn created(&self) -> Vec<String> {
        self.state.lock().unwrap().created.clone()
    }

    pub fn deleted(&self) -> Vec<String> {
        self.state.lock().unwrap().deleted.clone()
    }

    pub fn priority_class(&self, pod_name: &str) -> Option<Option<String>> {
        self.state
            .lock()
            .unwrap()
            .priority_classes
            .get(pod_name)
            .cloned()
    }

    /// 最近一次 PATCH 写下的 activeDeadlineSeconds。
    pub fn deadline(&self, pod_name: &str) -> Option<i64> {
        self.state.lock().unwrap().deadlines.get(pod_name).copied()
    }

    /// 下一次建出一个 Pod 之后调用一次（模拟一个保温实例建出来之后所有权丢了）。
    pub fn after_next_create(&self, hook: impl FnOnce() + Send + 'static) {
        self.state.lock().unwrap().after_create = Some(Box::new(hook));
    }

    /// 下一次真正删掉一个 Pod 之后调用一次（模拟一轮进行中所有权丢了）。
    pub fn after_next_delete(&self, hook: impl FnOnce() + Send + 'static) {
        self.state.lock().unwrap().after_delete = Some(Box::new(hook));
    }

    /// 挂起接下来的 Pod 查询，直到 [`Self::release_pod_status`]。
    pub fn hold_pod_status(&self) {
        self.gates.hold_get.send_replace(true);
    }

    pub fn release_pod_status(&self) {
        self.gates.hold_get.send_replace(false);
    }

    /// 挂起接下来的 Pod 截止时间 PATCH，一直挂着：认领总预算的用例靠它证明
    /// create 能返回是因为预算到了，不是因为 PATCH 回来了。
    pub fn hold_deadline_patch(&self) {
        self.gates.hold_patch.send_replace(true);
    }

    /// 直接放一个 Running 的 Pod（模拟上一个进程建出来、还在跑的那个）。
    pub fn seed_pod(&self, name: &str) {
        self.seed_pod_phase(name, "Running");
    }

    /// 直接放一个指定 phase 的 Pod（`Pending`：建出来了但一直排不上）。
    pub fn seed_pod_phase(&self, name: &str, phase: &str) {
        self.state
            .lock()
            .unwrap()
            .pods
            .insert(name.to_string(), phase.to_string());
    }

    /// 让接下来的新建 Pod 请求都返回 403，模拟配额 / 准入拒绝。
    pub fn reject_pod_creations(&self, reason: &str) {
        self.state.lock().unwrap().create_rejection = Some(reason.to_string());
    }

    /// 只拒绝下一次新建 Pod 请求。
    pub fn reject_next_pod_creation(&self, reason: &str) {
        self.state.lock().unwrap().next_create_rejection = Some(reason.to_string());
    }

    pub fn recover_pod_creations(&self) {
        self.state.lock().unwrap().create_rejection = None;
    }

    /// 已有与之后新建的 Pod 都按 Running 应答，让补池成功从而清空退避。
    pub fn pods_become_running(&self) {
        let mut state = self.state.lock().unwrap();
        state.new_pods_running = true;
        for phase in state.pods.values_mut() {
            *phase = "Running".to_string();
        }
    }

    /// 只有之后新建的 Pod 直接是 Running；已经在的不动。
    pub fn new_pods_become_running(&self) {
        self.state.lock().unwrap().new_pods_running = true;
    }

    /// 接下来的建 Pod 请求都挂起，直到 [`Self::release_pod_creation`]。
    pub fn hold_pod_creation(&self) {
        self.gates.hold.send_replace(true);
    }

    /// 放开被挂起的建 Pod 请求；之后新建的 Pod 照常立即应答。
    pub fn release_pod_creation(&self) {
        self.gates.hold.send_replace(false);
    }

    /// 等到确实有一个建 Pod 的请求挂在闸门上。
    pub async fn wait_until_a_creation_is_held(&self) {
        let mut waiting = self.gates.waiting.subscribe();
        let _unused = waiting.wait_for(|waiting| *waiting > 0).await;
    }

    pub async fn wait_until_a_pod_status_is_held(&self) {
        let mut waiting = self.gates.get_waiting.subscribe();
        let _unused = waiting.wait_for(|waiting| *waiting > 0).await;
    }

    pub async fn wait_until_a_deadline_patch_is_held(&self) {
        let mut waiting = self.gates.patch_waiting.subscribe();
        let _unused = waiting.wait_for(|waiting| *waiting > 0).await;
    }
}

async fn serve(listener: tokio::net::TcpListener, state: Arc<Mutex<ApiState>>, gates: ServerGates) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(serve_connection(stream, state.clone(), gates.clone()));
    }
}

/// 一条连接上的请求串行处理（kube 客户端会复用连接）。
async fn serve_connection(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<ApiState>>,
    gates: ServerGates,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let (read_half, mut stream) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    loop {
        // 请求头
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let request_line = line.clone();
        let mut content_length = 0usize;
        loop {
            line.clear();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let header = line.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).await.is_err() {
            return;
        }

        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let path = path.split('?').next().unwrap_or(&path).to_string();
        let (status, reason, payload) = respond(&method, &path, &body, &state, &gates).await;

        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        if stream.write_all(response.as_bytes()).await.is_err()
            || stream.write_all(&payload).await.is_err()
        {
            return;
        }
    }
}

fn pod_json(name: &str, namespace: &str, phase: &str) -> Vec<u8> {
    let mut status = serde_json::json!({"phase": phase});
    if phase == "Running" {
        status["podIP"] = serde_json::json!("10.0.0.1");
        status["startTime"] = serde_json::json!("2026-11-30T00:00:00Z");
    }
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": namespace, "uid": format!("uid-{name}"), "resourceVersion": "1"},
        "spec": {"containers": [{"name": "envd", "image": "envd:test"}]},
        "status": status,
    })
    .to_string()
    .into_bytes()
}

fn not_found(kind: &str, name: &str) -> (u16, &'static str, Vec<u8>) {
    let payload = serde_json::json!({
        "kind": "Status", "apiVersion": "v1", "status": "Failure",
        "message": format!("{kind} \"{name}\" not found"), "reason": "NotFound", "code": 404,
    });
    (404, "Not Found", payload.to_string().into_bytes())
}

/// 一次请求的应答：`(状态码, 原因短语, 响应体)`。
async fn respond(
    method: &str,
    path: &str,
    body: &[u8],
    state: &Arc<Mutex<ApiState>>,
    gates: &ServerGates,
) -> (u16, &'static str, Vec<u8>) {
    let namespace = path
        .strip_prefix("/api/v1/namespaces/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    let resource = path
        .strip_prefix("/api/v1/namespaces/")
        .and_then(|rest| rest.split_once('/'))
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    if method == "POST" && resource == "pods" {
        let parsed = serde_json::from_slice::<serde_json::Value>(body).ok();
        let name = parsed
            .as_ref()
            .and_then(|pod| pod["metadata"]["name"].as_str().map(str::to_string))
            .unwrap_or_else(|| "unnamed".to_string());
        let rejection = {
            let mut state = state.lock().unwrap();
            state
                .next_create_rejection
                .take()
                .or_else(|| state.create_rejection.clone())
        };
        if let Some(reason) = rejection {
            let payload = serde_json::json!({
                "kind": "Status", "apiVersion": "v1", "status": "Failure",
                "message": reason, "reason": "Forbidden", "code": 403,
            });
            return (403, "Forbidden", payload.to_string().into_bytes());
        }
        let priority_class_name = parsed.as_ref().and_then(|pod| {
            pod["spec"]["priorityClassName"]
                .as_str()
                .map(str::to_string)
        });
        // 闸门：请求到了先记一笔"在等"；放开之后 Pod 才真正建出来（与真实 API server 一样，应答才算数）。
        let mut hold = gates.hold.clone();
        if *hold.borrow() {
            gates.waiting.send_modify(|count| *count += 1);
            let _unused = hold.wait_for(|held| !held).await;
            gates.waiting.send_modify(|count| *count -= 1);
        }
        {
            let mut state = state.lock().unwrap();
            let phase = if state.new_pods_running {
                "Running"
            } else {
                "Pending"
            };
            state.pods.insert(name.clone(), phase.to_string());
            state.created.push(name.clone());
            state
                .priority_classes
                .insert(name.clone(), priority_class_name);
        }
        let hook = state.lock().unwrap().after_create.take();
        if let Some(hook) = hook {
            hook();
        }
        let phase = if state.lock().unwrap().new_pods_running {
            "Running"
        } else {
            "Pending"
        };
        return (201, "Created", pod_json(&name, namespace, phase));
    }
    if method == "GET" && resource == "persistentvolumeclaims" {
        return (
            200,
            "OK",
            serde_json::json!({
                "apiVersion": "v1", "kind": "PersistentVolumeClaimList",
                "metadata": {"resourceVersion": "1"}, "items": [],
            })
            .to_string()
            .into_bytes(),
        );
    }
    if let Some(name) = resource.strip_prefix("pods/") {
        return match method {
            "GET" => {
                let mut held = gates.hold_get.clone();
                if *held.borrow() {
                    gates.get_waiting.send_modify(|count| *count += 1);
                    let _unused = held.wait_for(|held| !held).await;
                    gates.get_waiting.send_modify(|count| *count -= 1);
                }
                let phase = state.lock().unwrap().pods.get(name).cloned();
                match phase {
                    Some(phase) => (200, "OK", pod_json(name, namespace, &phase)),
                    None => not_found("pods", name),
                }
            }
            "PATCH" => {
                let mut held = gates.hold_patch.clone();
                if *held.borrow() {
                    gates.patch_waiting.send_modify(|count| *count += 1);
                    let _unused = held.wait_for(|held| !held).await;
                    gates.patch_waiting.send_modify(|count| *count -= 1);
                }
                let parsed = serde_json::from_slice::<serde_json::Value>(body).ok();
                let deadline = parsed
                    .as_ref()
                    .and_then(|pod| pod["spec"]["activeDeadlineSeconds"].as_i64());
                let mut state = state.lock().unwrap();
                // 与真实 API server 一致：Pod 不在就是 404。
                let Some(phase) = state.pods.get(name).cloned() else {
                    return not_found("pods", name);
                };
                if let Some(deadline) = deadline {
                    state.deadlines.insert(name.to_string(), deadline);
                }
                drop(state);
                (200, "OK", pod_json(name, namespace, &phase))
            }
            "DELETE" => {
                let existed = {
                    let mut state = state.lock().unwrap();
                    state.pods.remove(name).is_some()
                };
                if !existed {
                    return not_found("pods", name);
                }
                let hook = {
                    let mut state = state.lock().unwrap();
                    state.deleted.push(name.to_string());
                    state.after_delete.take()
                };
                if let Some(hook) = hook {
                    hook();
                }
                (200, "OK", pod_json(name, namespace, "Running"))
            }
            _ => not_found("resources", resource),
        };
    }
    not_found("resources", resource)
}
