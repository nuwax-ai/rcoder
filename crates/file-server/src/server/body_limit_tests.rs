//! 请求体上限按内容类型分档（见 [`super::apply_common_layers`]）。

use axum::Router;
use axum::body::Body;
use axum::extract::{Json, Multipart, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use tower::ServiceExt;

use super::{BodyLimits, FileServer, apply_common_layers};
use crate::config::Config;
use crate::ops::multipart::file_field;

const BOUNDARY: &str = "body-limit-tests-boundary";
const KIB: usize = 1024;
const LIMITS: BodyLimits = BodyLimits {
    in_memory: 64 * KIB,
    multipart: 1024 * KIB,
};

#[derive(Clone)]
struct Probe {
    temp_dir: std::path::PathBuf,
    stored_dir: std::path::PathBuf,
}

/// 先整体读进内存的提取器（`Json`）。
async fn json_probe(Json(_value): Json<serde_json::Value>) -> Response {
    StatusCode::OK.into_response()
}

/// 流式落盘的提取器（`Multipart` + `file_field`）：与真实上传接口同一条路。
async fn upload_probe(State(probe): State<Probe>, mut multipart: Multipart) -> Response {
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => return (StatusCode::BAD_REQUEST, "no file field").into_response(),
            Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        };
        if field.name() == Some("file") {
            return match file_field(field, u64::MAX, &probe.temp_dir).await {
                Ok(file) => {
                    let target = probe.stored_dir.join("probe.bin");
                    match crate::service::temp_file::copy_file(file.path(), &target).await {
                        Ok(_) => (StatusCode::OK, file.size().to_string()).into_response(),
                        Err(error) => error.into_response(),
                    }
                }
                Err(error) => error.into_response(),
            };
        }
    }
}

async fn serve(
    limits: BodyLimits,
    request: Request<Body>,
) -> (StatusCode, String, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("temp root");
    let probe = Probe {
        temp_dir: root.path().join("temp"),
        stored_dir: root.path().join("stored"),
    };
    let router = apply_common_layers(
        Router::new()
            .route("/probe/json", post(json_probe))
            .route("/probe/upload", post(upload_probe))
            .with_state(probe.clone()),
        limits,
    );
    let response = router
        .oneshot(request)
        .await
        .expect("router serves the request");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * KIB)
        .await
        .expect("read response body");
    (status, String::from_utf8_lossy(&body).into_owned(), root)
}

fn json_request(content_type: &str, len: usize) -> Request<Body> {
    Request::post("/probe/json")
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(vec![b' '; len]))
        .expect("build JSON request")
}

fn multipart_request(file_len: usize) -> Request<Body> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"probe.bin\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend(vec![0_u8; file_len]);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    Request::post("/probe/upload")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .expect("build multipart request")
}

#[tokio::test]
async fn buffered_bodies_above_the_in_memory_limit_are_rejected() {
    let (status, body, _) = serve(LIMITS, json_request("application/json", 64 * KIB + 1)).await;

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
}

#[tokio::test]
async fn buffered_bodies_at_the_in_memory_limit_pass_the_limit_layer() {
    // 空格不是合法 JSON：放行上限层之后拒绝它的是 Json 提取器的语法检查。
    let (status, body, _) = serve(LIMITS, json_request("application/json", 64 * KIB)).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn multipart_uploads_above_the_in_memory_limit_stream_to_disk() {
    let file_len = 512 * KIB;

    let (status, body, root) = serve(LIMITS, multipart_request(file_len)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, file_len.to_string());
    let stored = std::fs::metadata(root.path().join("stored/probe.bin")).expect("stored file");
    assert_eq!(stored.len(), file_len as u64);
    let temp_left = std::fs::read_dir(root.path().join("temp"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(
        temp_left, 0,
        "temporary upload file is removed after the copy"
    );
}

#[tokio::test]
async fn multipart_uploads_above_the_multipart_limit_are_rejected() {
    let (status, body, root) = serve(LIMITS, multipart_request(1024 * KIB + 1)).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(!root.path().join("stored/probe.bin").exists(), "{body}");
}

#[tokio::test]
async fn json_handlers_reject_multipart_content_type_before_reading_the_body() {
    // 请求体大于 in_memory 上限、小于 multipart 上限：JSON 接口若读了请求体，
    // 得到的会是 413 或语法错误，而不是 415。
    let content_type = format!("multipart/form-data; boundary={BOUNDARY}");
    let (status, body, _) = serve(LIMITS, json_request(&content_type, 512 * KIB)).await;

    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
}

#[test]
fn default_limits_are_200_mebibytes_in_memory_and_4_gibibytes_multipart() {
    let server = FileServer::builder(Config::default())
        .build()
        .expect("build file-server");
    let limits = server.body_limits().expect("body limits");

    assert_eq!(limits.in_memory, 200 * 1024 * 1024);
    assert_eq!(limits.multipart, 4 * 1024 * 1024 * 1024);
}

#[test]
fn in_memory_limit_never_exceeds_the_multipart_limit() {
    let config = Config {
        request_body_max_bytes: 100 * 1024 * 1024,
        ..Config::default()
    };

    assert_eq!(config.in_memory_body_max_bytes(), 100 * 1024 * 1024);
}
