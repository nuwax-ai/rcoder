//! agent_runner HTTP 路由的请求体上限分层。
//!
//! 自身的 JSON 接口保持 [`AGENT_BODY_LIMIT_BYTES`]；内嵌 file-server 的上传接口不受这层
//! 约束，按 file-server 自己的 `upload_max_file_size_bytes` 执行。

use std::path::Path;
use std::sync::Arc;

use axum::{Router, body::Body, http::Request, http::StatusCode};
use bytes::Bytes;
use dashmap::DashMap;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::{AGENT_BODY_LIMIT_BYTES, AppState, create_router_with_file_server};
use crate::config::AppConfig;
use crate::service::AgentSessionService;

const BOUNDARY: &str = "agent-body-limit-boundary";
const USER_ID: &str = "7";
const CID: &str = "11";
const FILE_PATH: &str = "probe.bin";

fn test_state(root: &Path) -> Arc<AppState> {
    Arc::new(AppState::new(
        AppConfig {
            projects_dir: root.join("projects"),
            ..Default::default()
        },
        Arc::new(AgentSessionService::new(
            agent_abstraction::launcher::direct_model_runtime_env_resolver(),
            10,
        )),
        Arc::new(DashMap::new()),
        None,
    ))
}

/// 真实 file-server（开发容器形态的路由集，目录都落在临时目录里）挂进真实的
/// agent_runner 路由树。
async fn router_with_file_server(root: &Path, max_file_size: u64) -> Router {
    let fs_server = file_server::FileServer::builder(file_server::Config {
        project_source_dir: root.join("project"),
        computer_workspace_dir: root.join("computer"),
        upload_project_dir: root.join("uploads"),
        upload_max_file_size_bytes: max_file_size,
        ..file_server::Config::default()
    })
    .build()
    .expect("build file-server with temp directories");
    let file_server_routes = file_server_userapp::container_router(&fs_server)
        .expect("build container file-server routes");
    create_router_with_file_server(test_state(root), file_server_routes)
}

/// 一个文件字段（内容为 `size` 个零字节）加必填表单字段的 multipart 请求体。
/// 文件内容按 1 MiB 分块生成，不整块占内存。
fn multipart_body(size: usize) -> Body {
    const CHUNK: usize = 1024 * 1024;
    let head = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"userId\"\r\n\r\n{USER_ID}\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"cId\"\r\n\r\n{CID}\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"filePaths\"\r\n\r\n{FILE_PATH}\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{FILE_PATH}\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    let tail = format!("\r\n--{BOUNDARY}--\r\n").into_bytes();

    let chunk_len = CHUNK.min(size).max(1);
    let (full_chunks, remainder) = (size / chunk_len, size % chunk_len);
    let chunk = Bytes::from(vec![0_u8; chunk_len]);
    let mut parts = vec![Bytes::from(head)];
    parts.extend((0..full_chunks).map(|_| chunk.clone()));
    if remainder > 0 {
        parts.push(Bytes::from(vec![0_u8; remainder]));
    }
    parts.push(Bytes::from(tail));

    Body::from_stream(futures_util::stream::iter(parts).map(Ok::<_, std::io::Error>))
}

async fn upload(router: Router, file_size: usize) -> (StatusCode, serde_json::Value) {
    let request = Request::post("/api/computer/upload-files")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(multipart_body(file_size))
        .expect("build upload request");
    let response = router
        .oneshot(request)
        .await
        .expect("router serves the upload");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read upload response")
        .to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "upload response is not JSON ({error}): {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, json)
}

/// 临时目录树里名为 `name` 的文件大小；找不到返回 `None`。
fn stored_file_size(dir: &Path, name: &str) -> Option<u64> {
    for entry in std::fs::read_dir(dir).expect("read directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            if let Some(size) = stored_file_size(&path, name) {
                return Some(size);
            }
        } else if path.file_name().is_some_and(|file_name| file_name == name) {
            return Some(std::fs::metadata(&path).expect("file metadata").len());
        }
    }
    None
}

#[tokio::test]
async fn upload_above_the_agent_body_limit_reaches_the_file_server() {
    let root = tempfile::tempdir().expect("temp root");
    let default_limit = file_server::Config::default().upload_max_file_size_bytes;
    let router = router_with_file_server(root.path(), default_limit).await;

    let size = AGENT_BODY_LIMIT_BYTES + 1;
    let (status, json) = upload(router, size).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["successCount"], 1, "{json}");
    assert_eq!(json["failCount"], 0, "{json}");
    assert_eq!(json["results"][0]["fileSize"], size, "{json}");
    assert_eq!(stored_file_size(root.path(), FILE_PATH), Some(size as u64));
}

#[tokio::test]
async fn file_routes_answer_with_the_file_server_limit() {
    let root = tempfile::tempdir().expect("temp root");
    let router = router_with_file_server(root.path(), 16).await;

    let (status, json) = upload(router, 17).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert!(
        json["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("max 16 bytes")),
        "{json}"
    );
    assert_eq!(stored_file_size(root.path(), FILE_PATH), None);
}

/// 向 `path` 发一个声明长度为 `content_length` 的 POST；请求体只有两个字节，够走到
/// 读取 body 的提取器即可。
async fn declared_body_status(router: &Router, path: &str, content_length: usize) -> StatusCode {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .header("content-length", content_length.to_string())
        .body(Body::from("{}"))
        .expect("build request");
    router
        .clone()
        .oneshot(request)
        .await
        .expect("router serves the request")
        .status()
}

#[test]
fn agent_body_limit_is_two_hundred_mebibytes() {
    assert_eq!(AGENT_BODY_LIMIT_BYTES, 200 * 1024 * 1024);
}

#[tokio::test]
async fn agent_json_routes_keep_their_body_limit() {
    let root = tempfile::tempdir().expect("temp root");
    let router = create_router_with_file_server(test_state(root.path()), Router::new());

    for path in ["/computer/chat", "/devcomputer/chat", "/chat"] {
        let at_limit = declared_body_status(&router, path, AGENT_BODY_LIMIT_BYTES).await;
        assert_ne!(
            at_limit,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{path}: a body at the limit passes the layer"
        );

        let above_limit = declared_body_status(&router, path, AGENT_BODY_LIMIT_BYTES + 1).await;
        assert_eq!(
            above_limit,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{path}: a body above the limit is rejected"
        );
    }
}
