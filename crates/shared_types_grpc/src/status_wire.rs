//! `GetContainerStatus` 磁盘扩展在线上的兼容性。
//!
//! agent-runner 和 rcoder 是分开发布的，升级期间一定有"一边新、一边旧"的组合。
//! 这里对着线上的字节验证两头都认得对方的报文：旧报文里没有新字段，新报文里
//! 新字段的编号是固定的。

use prost::Message;

use crate::grpc::{
    GetContainerStatusRequest, GetContainerStatusResponse, WorkspaceFilesystemSample,
};

/// 字段 5（`include_workspace_disk`，varint）的 tag：`(5 << 3) | 0 = 0x28`。
const OPT_IN_TAG: u8 = 0x28;
/// 字段 19（`workspace_disk`，message）的 tag：`(19 << 3) | 2 = 154`，
/// varint 编码成两个字节。
const SAMPLE_TAG: [u8; 2] = [0x9A, 0x01];

fn legacy_request(user_id: &str) -> GetContainerStatusRequest {
    // 旧版 rcoder 发出的请求：只填得到字段 1..4。
    GetContainerStatusRequest {
        user_id: user_id.to_string(),
        project_id: "p_1".to_string(),
        expected_session_id: None,
        include_processes: Some(true),
        include_workspace_disk: None,
    }
}

#[test]
fn a_request_from_an_older_rcoder_decodes_as_not_asking_for_disk() {
    let bytes = legacy_request("u_1").encode_to_vec();
    let decoded = GetContainerStatusRequest::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, legacy_request("u_1"));
    assert_eq!(
        decoded.include_workspace_disk, None,
        "the agent must read a missing opt-in as false, never as true"
    );
    assert!(
        !bytes.ends_with(&[OPT_IN_TAG, 1]),
        "an old request cannot carry the opt-in"
    );
}

#[test]
fn the_opt_in_travels_as_field_5() {
    let request = GetContainerStatusRequest {
        include_workspace_disk: Some(true),
        ..legacy_request("u_1")
    };
    let bytes = request.encode_to_vec();
    assert!(
        bytes.ends_with(&[OPT_IN_TAG, 1]),
        "field 5, varint, value true: {bytes:02x?}"
    );
    let decoded = GetContainerStatusRequest::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.include_workspace_disk, Some(true));
}

fn response_without_disk() -> GetContainerStatusResponse {
    GetContainerStatusResponse {
        is_active: true,
        active_tasks: 1,
        status: "Processing".to_string(),
        ..Default::default()
    }
}

#[test]
fn a_response_from_an_older_agent_decodes_with_no_disk_sample() {
    let bytes = response_without_disk().encode_to_vec();
    let decoded = GetContainerStatusResponse::decode(bytes.as_slice()).unwrap();
    assert_eq!(
        decoded,
        response_without_disk(),
        "an old response must survive the round trip unchanged"
    );
    assert_eq!(
        decoded.workspace_disk, None,
        "no sample means unavailable; nothing else in the response is affected"
    );
}

#[test]
fn the_sample_travels_as_field_19_without_losing_precision() {
    let sample = WorkspaceFilesystemSample {
        total_bytes: 105_089_261_568,
        used_bytes: 15_459_790_848,
        available_bytes: 89_612_693_504,
        sampled_at_unix_ms: 1_764_230_760_000,
    };
    let response = GetContainerStatusResponse {
        workspace_disk: Some(sample),
        ..response_without_disk()
    };
    let bytes = response.encode_to_vec();
    assert!(
        bytes.windows(2).any(|window| window == SAMPLE_TAG),
        "field 19, length-delimited: {bytes:02x?}"
    );
    let decoded = GetContainerStatusResponse::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.workspace_disk, Some(sample));
    assert!(decoded.is_active);
    assert_eq!(decoded.active_tasks, 1);
    assert_eq!(decoded.status, "Processing");
}
