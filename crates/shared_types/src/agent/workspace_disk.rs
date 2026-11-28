//! 工作区磁盘用量：`/computer/pod/resources` 及其 SSE 流里的 `disk` 字段。
//!
//! 两种部署形态的数据来源不同，对外是同一个结构：
//!
//! | 形态 | 总量 / 已用 / 可用 | 申请空间 |
//! |---|---|---|
//! | K8s + per-agent RBD | agent-runner 在容器内对工作区挂载根做一次 `statvfs` | PVC 容量 |
//! | Docker Compose | rcoder 对用户目录做一次目录统计，外加承载文件系统的可用空间 | 无（没有配额） |
//!
//! 只有容器运行、且当轮资源查询成功时才有这个字段；容器停着或查询失败时为空。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// 磁盘信息的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDiskSource {
    /// K8s：per-agent 卷的文件系统统计
    Volume,
    /// Docker Compose：用户目录的目录统计
    Directory,
}

impl WorkspaceDiskSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Volume => "volume",
            Self::Directory => "directory",
        }
    }
}

/// 工作区磁盘信息。字节数都是实际字节，不是 MB。
///
/// 没有值的字段序列化成 `null` 而不是省略：这个对象每个字段都固定出现，
/// 调用方不用区分"没有这个字段"和"值为空"。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ComputerWorkspaceDisk {
    /// 文件系统总量。Docker Compose 下没有配额概念，恒为 null
    #[schema(example = json!(105089261568_u64))]
    pub total_bytes: Option<u64>,

    /// 已用。K8s 是整个卷的文件系统已用，与容器内 `df /home/user` 的 Used 相同；
    /// Docker Compose 是用户目录的已分配空间（含隐藏目录和 `.git`，
    /// 不含已删除但仍被打开的文件）
    #[schema(example = json!(15459790848_u64))]
    pub used_bytes: u64,

    /// 已用占文件系统总量的比例（百分数，保留一位小数）。总量未知时为 null。
    /// 与 `df` 显示的使用率公式不同：`df` 的分母是"已用加可用"
    #[schema(example = 14.7)]
    pub used_percent: Option<f64>,

    /// 普通用户还能写入的空间。不等于总量减已用：差的是保留块。
    /// Docker Compose 下是宿主机该盘的可用空间，不是这个用户专属的额度
    #[schema(example = json!(89612693504_u64))]
    pub available_bytes: Option<u64>,

    /// 申请的空间：K8s 下是 PVC 的容量（已分配值）。只用于展示，不参与
    /// 可用空间和使用率的计算。缓存里还没有、或读取失败时为 null
    #[schema(example = json!(107374182400_u64))]
    pub provisioned_bytes: Option<u64>,

    /// 数据来源。可选值：`volume`（K8s：per-agent 卷的文件系统统计）、
    /// `directory`（Docker Compose：用户目录的目录统计）
    pub source: WorkspaceDiskSource,

    /// 这组数字的采样时间。K8s 是 agent 实际采样的时刻；Docker Compose 是
    /// 最近一轮后台统计完成的时刻（已用和可用不是同一瞬间的值）
    pub sampled_at: DateTime<Utc>,
}

/// 目录统计的一轮结果（Docker 运行时交给引擎层的内部契约）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDirectorySample {
    pub used_bytes: u64,
    /// 这一轮的可用空间采样失败时为 `None`，已用仍然有效
    pub available_bytes: Option<u64>,
    pub sampled_at: DateTime<Utc>,
}

/// 已用占总量的百分比，保留一位小数。总量为 0 时没有意义，返回 `None`。
pub fn used_percent(used_bytes: u64, total_bytes: u64) -> Option<f64> {
    if total_bytes == 0 {
        return None;
    }
    let percent = used_bytes as f64 / total_bytes as f64 * 100.0;
    Some((percent * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_keeps_one_decimal_and_rounds_half_away_from_zero() {
        let total = 105_089_261_568_u64;
        assert_eq!(used_percent(15_459_790_848, total), Some(14.7));
        assert_eq!(used_percent(0, total), Some(0.0));
        assert_eq!(used_percent(total, total), Some(100.0));
        assert_eq!(used_percent(5, 0), None, "zero total has no ratio");
    }

    #[test]
    fn source_serializes_as_lowercase_words() {
        assert_eq!(
            serde_json::to_string(&WorkspaceDiskSource::Volume).unwrap(),
            "\"volume\""
        );
        assert_eq!(
            serde_json::to_string(&WorkspaceDiskSource::Directory).unwrap(),
            "\"directory\""
        );
        assert_eq!(WorkspaceDiskSource::Volume.as_str(), "volume");
        assert_eq!(WorkspaceDiskSource::Directory.as_str(), "directory");
    }

    #[test]
    fn disk_serializes_every_field_with_null_for_missing_values() {
        let disk = ComputerWorkspaceDisk {
            total_bytes: None,
            used_bytes: 23_456_789_012,
            used_percent: None,
            available_bytes: Some(290_000_000_000),
            provisioned_bytes: None,
            source: WorkspaceDiskSource::Directory,
            sampled_at: DateTime::parse_from_rfc3339("2026-11-27T09:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        };
        let value: serde_json::Value = serde_json::to_value(&disk).unwrap();
        assert_eq!(value["used_bytes"], 23_456_789_012_u64);
        assert_eq!(value["available_bytes"], 290_000_000_000_u64);
        assert_eq!(value["source"], "directory");
        for null in ["total_bytes", "used_percent", "provisioned_bytes"] {
            assert!(value[null].is_null(), "{null} should be an explicit null");
        }
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "total_bytes",
                "used_bytes",
                "used_percent",
                "available_bytes",
                "provisioned_bytes",
                "source",
                "sampled_at",
            ]
        );
    }
}
