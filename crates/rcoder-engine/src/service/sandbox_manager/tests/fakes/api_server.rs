//! 假 K8s API server：只应答编排核心会发的几个请求——Pod 的建 / 查 / 删、PVC 列表。
//! 建出来的 Pod 默认一直是 Pending（永远不就绪）；建 Pod 的请求可以挂在闸门上，由用例放开。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use docker_manager::runtime::k8s_sandbox::SandboxK8s;

/// 假 API server 收到的东西。
#[derive(Default)]
pub struct ApiState {
    /// Pod 名 → phase。
    pub pods: BTreeMap<String, String>,
    pub created: Vec<String>,
    pub deleted: Vec<String>,
    /// Pod 名 → 请求里的 `spec.priorityClassName`（没有就是 None）。
    pub priority_classes: BTreeMap<String, Option<String>>,
}
pub struct FakeApiServer {
    address: std::net::SocketAddr,
    state: Arc<Mutex<ApiState>>,
    namespace: String,
    /// `true` = 建 Pod 的请求挂起，直到放开。
    hold: tokio::sync::watch::Sender<bool>,
    /// 此刻挂在闸门上的建 Pod 请求数。
    waiting: tokio::sync::watch::Sender<u32>,
}

impl FakeApiServer {
    pub async fn start(namespace: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake API server");
        let address = listener.local_addr().expect("local address");
        let state = Arc::new(Mutex::new(ApiState::default()));
        let (hold, hold_rx) = tokio::sync::watch::channel(false);
        let (waiting, _) = tokio::sync::watch::channel(0u32);
        tokio::spawn(serve(listener, state.clone(), hold_rx, waiting.clone()));
        Self {
            address,
            state,
            namespace: namespace.to_string(),
            hold,
            waiting,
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

    /// 直接放一个 Pod（模拟上一个进程建出来、还在跑的那个）。
    pub fn seed_pod(&self, name: &str) {
        self.state
            .lock()
            .unwrap()
            .pods
            .insert(name.to_string(), "Running".to_string());
    }

    /// 接下来的建 Pod 请求都挂起，直到 [`Self::release_pod_creation`]。
    pub fn hold_pod_creation(&self) {
        self.hold.send_replace(true);
    }

    /// 放开被挂起的建 Pod 请求；之后新建的 Pod 照常立即应答。
    pub fn release_pod_creation(&self) {
        self.hold.send_replace(false);
    }

    /// 等到确实有一个建 Pod 的请求挂在闸门上。
    pub async fn wait_until_a_creation_is_held(&self) {
        let mut waiting = self.waiting.subscribe();
        let _unused = waiting.wait_for(|waiting| *waiting > 0).await;
    }
}

async fn serve(
    listener: tokio::net::TcpListener,
    state: Arc<Mutex<ApiState>>,
    hold: tokio::sync::watch::Receiver<bool>,
    waiting: tokio::sync::watch::Sender<u32>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(serve_connection(
            stream,
            state.clone(),
            hold.clone(),
            waiting.clone(),
        ));
    }
}

/// 一条连接上的请求串行处理（kube 客户端会复用连接）。
async fn serve_connection(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<ApiState>>,
    hold: tokio::sync::watch::Receiver<bool>,
    waiting: tokio::sync::watch::Sender<u32>,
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
        let (status, reason, payload) =
            respond(&method, &path, &body, &state, &hold, &waiting).await;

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
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": namespace, "uid": format!("uid-{name}"), "resourceVersion": "1"},
        "spec": {"containers": [{"name": "envd", "image": "envd:test"}]},
        "status": {"phase": phase},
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
    hold: &tokio::sync::watch::Receiver<bool>,
    waiting: &tokio::sync::watch::Sender<u32>,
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
        let priority_class_name = parsed
            .as_ref()
            .and_then(|pod| pod["spec"]["priorityClassName"].as_str().map(str::to_string));
        // 闸门：请求到了先记一笔"在等"；放开之后 Pod 才真正建出来（与真实 API server 一样，应答才算数）。
        let mut hold = hold.clone();
        if *hold.borrow() {
            waiting.send_modify(|count| *count += 1);
            let _unused = hold.wait_for(|held| !held).await;
            waiting.send_modify(|count| *count -= 1);
        }
        {
            let mut state = state.lock().unwrap();
            state.pods.insert(name.clone(), "Pending".to_string());
            state.created.push(name.clone());
            state
                .priority_classes
                .insert(name.clone(), priority_class_name);
        }
        return (201, "Created", pod_json(&name, namespace, "Pending"));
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
                let phase = state.lock().unwrap().pods.get(name).cloned();
                match phase {
                    Some(phase) => (200, "OK", pod_json(name, namespace, &phase)),
                    None => not_found("pods", name),
                }
            }
            "DELETE" => {
                let existed = {
                    let mut state = state.lock().unwrap();
                    state.pods.remove(name).is_some()
                };
                if !existed {
                    return not_found("pods", name);
                }
                state.lock().unwrap().deleted.push(name.to_string());
                (200, "OK", pod_json(name, namespace, "Running"))
            }
            _ => not_found("resources", resource),
        };
    }
    not_found("resources", resource)
}
