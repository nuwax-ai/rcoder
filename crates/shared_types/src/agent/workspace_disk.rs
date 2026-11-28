//! 工作区磁盘用量：`/computer/pod/resources` 及其 SSE 流里的 `disk` 字段。
//!
//! 两种部署形态的数据来源不同，对外是同一个结构：
//!
//! | 形态 | 总量 / 已用 / 可用 | 申请空间 |
//! |---|---|---|
//! | K8s + per-agent RBD | agent-runner 在容器内读工作区卷的文件系统统计（一次 statvfs，与容器内 `df /home/user` 同源） | PVC 容量 |
//! | Docker Compose | rcoder 读用户目录所在宿主机文件系统的统计（一次 statvfs，与宿主机上 `df <用户目录>` 同源） | 无（没有配额） |
//!
//! 两种形态都是读文件系统自己记的计数，不遍历文件，不产生磁盘负载。
//!
//! 只有容器运行、且当轮资源查询成功时才有这个字段；容器停着或查询失败时为空。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// 磁盘信息的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDiskSource {
    /// K8s：per-agent 卷的文件系统统计，总量和已用都是这个用户自己的
    Volume,
    /// Docker Compose：用户目录所在宿主机文件系统的统计。那块盘由这台宿主机上的
    /// 所有沙箱共用，已用不是某个用户自己的用量
    HostFilesystem,
}

impl WorkspaceDiskSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Volume => "volume",
            Self::HostFilesystem => "host_filesystem",
        }
    }
}

/// 工作区磁盘信息。字节数都是实际字节，不是 MB。
///
/// `disk` 对象只要出现，总量、已用、可用就一定有值；只有申请空间可能为 `null`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ComputerWorkspaceDisk {
    /// 文件系统总量
    #[schema(example = json!(105089261568_u64))]
    pub total_bytes: u64,

    /// 已用。K8s 是 per-agent 卷的文件系统已用，与容器内 `df /home/user` 的 Used
    /// 相同（已删除但仍被打开的文件照常计入）；Docker Compose 是宿主机那块盘的
    /// 已用，由这台宿主机上的所有沙箱共用
    #[schema(example = json!(15459790848_u64))]
    pub used_bytes: u64,

    /// 已用占文件系统总量的比例（百分数，保留一位小数）。与 `df` 显示的使用率
    /// 公式不同：`df` 的分母是"已用加可用"
    #[schema(example = 14.7)]
    pub used_percent: f64,

    /// 普通用户还能写入的空间。不等于总量减已用：差的是保留块。Docker Compose
    /// 下是宿主机那块盘的可用空间，不是这个用户专属的额度
    #[schema(example = json!(89612693504_u64))]
    pub available_bytes: u64,

    /// 申请的空间：K8s 下是 PVC 的容量（已分配值）。只用于展示，不参与可用空间
    /// 和使用率的计算。Docker Compose 没有配额，恒为 null；K8s 下缓存里还没有、
    /// 或读取失败时也为 null
    #[schema(example = json!(107374182400_u64))]
    pub provisioned_bytes: Option<u64>,

    /// 数据来源。可选值：`volume`（K8s：per-agent 卷的文件系统统计）、
    /// `host_filesystem`（Docker Compose：用户目录所在宿主机文件系统的统计）
    pub source: WorkspaceDiskSource,

    /// 这组数字的采样时间。K8s 是 agent 实际采样的时刻；Docker Compose 是最近
    /// 一次后台采样的时刻
    pub sampled_at: DateTime<Utc>,
}

/// Docker 运行时交给引擎层的一次文件系统统计（Docker Compose 的内部契约）：
/// 总量、已用、可用来自同一次读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceFilesystemUsage {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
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
            serde_json::to_string(&WorkspaceDiskSource::HostFilesystem).unwrap(),
            "\"host_filesystem\""
        );
        assert_eq!(WorkspaceDiskSource::Volume.as_str(), "volume");
        assert_eq!(
            WorkspaceDiskSource::HostFilesystem.as_str(),
            "host_filesystem"
        );
    }

    #[test]
    fn only_provisioned_bytes_can_be_null() {
        let disk = ComputerWorkspaceDisk {
            total_bytes: 3_900_000_000_000,
            used_bytes: 23_456_789_012,
            used_percent: 0.6,
            available_bytes: 290_000_000_000,
            provisioned_bytes: None,
            source: WorkspaceDiskSource::HostFilesystem,
            sampled_at: DateTime::parse_from_rfc3339("2026-11-27T09:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        };
        let value: serde_json::Value = serde_json::to_value(&disk).unwrap();
        assert_eq!(value["total_bytes"], 3_900_000_000_000_u64);
        assert_eq!(value["used_bytes"], 23_456_789_012_u64);
        assert_eq!(value["used_percent"], 0.6);
        assert_eq!(value["available_bytes"], 290_000_000_000_u64);
        assert_eq!(value["source"], "host_filesystem");
        assert!(
            value["provisioned_bytes"].is_null(),
            "Compose has no quota, so the provisioned size is an explicit null"
        );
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
