//! metadata 的校验规则：上游把 metadata 当 Kubernetes label 用（`services/validators.py` 的
//! `ensure_metadata_labels`，合并补丁另有一层 `_validate_metadata_patch`），文案与字符集照搬。本平台的 metadata 落在自己的库里，不上 label，
//! 但对调用方的约束与上游一致。

use std::collections::BTreeMap;

use axum::http::StatusCode;

use shared_types::sandbox::codes;

use crate::error::{Rejected, error};

/// 保留前缀：`opensandbox.io/` 之下的键由系统管理。
const RESERVED_LABEL_PREFIX: &str = "opensandbox.io/";
const MAX_LABEL_NAME: usize = 63;
const MAX_DNS_SUBDOMAIN: usize = 253;

/// `[-._a-zA-Z][-._a-zA-Z0-9]*`，单段。
fn is_label_name(name: &str) -> bool {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.');
    let bytes = name.as_bytes();
    match bytes {
        [] => false,
        [only] => only.is_ascii_alphanumeric(),
        [first, middle @ .., last] => {
            first.is_ascii_alphanumeric()
                && last.is_ascii_alphanumeric()
                && middle.iter().all(|byte| allowed(*byte))
        }
    }
}

/// `[a-z0-9]([-a-z0-9]*[a-z0-9])?`，DNS label。
fn is_dns_label(label: &str) -> bool {
    let allowed = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    let bytes = label.as_bytes();
    match bytes {
        [] => false,
        [only] => only.is_ascii_lowercase() || only.is_ascii_digit(),
        [first, middle @ .., last] => {
            let edge = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
            edge(*first) && edge(*last) && middle.iter().all(|byte| allowed(*byte))
        }
    }
}

fn is_label_key(key: &str) -> bool {
    let name = match key.split_once('/') {
        Some((prefix, name)) => {
            let prefix_ok = !prefix.is_empty()
                && !name.is_empty()
                && prefix.len() <= MAX_DNS_SUBDOMAIN
                && prefix.split('.').all(is_dns_label);
            if !prefix_ok {
                return false;
            }
            name
        }
        None => key,
    };
    name.len() <= MAX_LABEL_NAME && is_label_name(name)
}

fn is_label_value(value: &str) -> bool {
    value.len() <= MAX_LABEL_NAME && (value.is_empty() || is_label_name(value))
}

/// 上游 `ensure_metadata_labels`：保留前缀、键值字符集与长度。
pub(crate) fn check_metadata(metadata: &BTreeMap<String, String>) -> Result<(), Rejected> {
    let rejected = |message: String| -> Rejected {
        error(
            StatusCode::BAD_REQUEST,
            codes::INVALID_METADATA_LABEL,
            message,
        )
        .into()
    };
    for (key, value) in metadata {
        if key.starts_with(RESERVED_LABEL_PREFIX) {
            return Err(rejected(format!(
                "Metadata key '{key}' uses the reserved prefix '{RESERVED_LABEL_PREFIX}'. Keys under this prefix are managed by the system and cannot be set via metadata."
            )));
        }
        if !is_label_key(key) {
            return Err(rejected(format!(
                "Metadata key '{key}' is invalid: must be either a name or a DNS-subdomain prefix and name separated by /, where the name is up to 63 characters and matches [A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?, and the optional prefix is a valid DNS subdomain up to 253 characters."
            )));
        }
        if !is_label_value(value) {
            return Err(rejected(format!(
                "Metadata value '{value}' is invalid: must be 63 characters or less, start/end with an alphanumeric character, and contain only alphanumeric, '-', '_', or '.' characters."
            )));
        }
    }
    Ok(())
}

/// metadata 合并补丁的校验（上游 `_validate_metadata_patch`）：保留前缀的键带了就拒，值为 `null`
/// （删除）也一样；只校验要写入的值，`null` 的不看字符集。
pub(crate) fn check_metadata_patch(
    patch: &BTreeMap<String, Option<String>>,
) -> Result<(), Rejected> {
    for key in patch.keys() {
        if key.starts_with(RESERVED_LABEL_PREFIX) {
            return Err(error(
                StatusCode::BAD_REQUEST,
                codes::INVALID_METADATA_LABEL,
                format!("Metadata key '{key}' is reserved (system-managed label prefix)."),
            )
            .into());
        }
    }
    let additions: BTreeMap<String, String> = patch
        .iter()
        .filter_map(|(key, value)| value.as_ref().map(|value| (key.clone(), value.clone())))
        .collect();
    check_metadata(&additions)
}
