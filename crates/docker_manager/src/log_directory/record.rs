//! RCoder 为容器独占新建的日志挂载记录。
//!
//! 创建容器时，RCoder 给每一条指向可回收日志域的挂载独占新建一个目录
//! （`agent_container_starter::mounts`）。哪些挂载是这么来的，只有创建的那一刻知道得确切：之后
//! 从外面看，一个带数据的目录可以和日志目录长得一模一样——名字带时间戳、挂载点碰巧相同。
//! 所以创建的时候就把它们记在容器的 label [`LOG_MOUNTS_LABEL`] 上，每条是（容器内挂载点，
//! RCoder 新建的那个目录）。
//!
//! builder 重启出替代容器时，只给记录里的挂载换新目录；替代容器带上自己的记录，换过源的记新
//! 目录。归档把这个 label 一起存下来。
//!
//! 一条日志挂载都没有的容器也写这个 label，值是空记录 `[]`：把"这个版本建的、没有 RCoder 独占
//! 新建的日志挂载"和"升级之前建的、没有这份记录"区分开。只有后者重启时才退回去看创建时写的
//! 那两个环境变量，见 `runtime::docker_builder_restart::log_directory`。

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// 容器 label：RCoder 为这个容器独占新建目录的日志挂载
pub(crate) const LOG_MOUNTS_LABEL: &str = "rcoder.io/log-mounts";
/// 创建容器时写进环境变量的日志挂载点
pub(crate) const CONTAINER_LOGS_DIR_ENV: &str = "CONTAINER_LOGS_DIR";
/// 创建容器时写进环境变量的日志目录名
pub(crate) const CONTAINER_LOG_NAME_ENV: &str = "CONTAINER_LOG_NAME";

/// 一条日志挂载：RCoder 为这个容器在 `source` 独占新建了目录，把它挂在容器的 `target`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct LogMountRecord {
    /// 容器内的挂载点
    pub(crate) target: String,
    /// RCoder 独占新建的目录（宿主机路径，Docker 看到的写法）
    pub(crate) source: String,
}

/// 记成 label 的值。里面只有字符串，序列化不会失败；真失败了就是空记录——换源只认记录，空
/// 记录等于一条都不换，是安全的方向
pub(crate) fn encode_log_mounts(records: &[LogMountRecord]) -> String {
    serde_json::to_string(records).unwrap_or_default()
}

/// 从 label 读回记录。读不出来（不是这个格式）是 `None`
pub(crate) fn decode_log_mounts(label: &str) -> Option<Vec<LogMountRecord>> {
    serde_json::from_str(label).ok()
}

/// 容器创建时记下的日志挂载记录。升级之前建的容器没有这个 label，读不出来的也按没有处理。
pub(crate) fn recorded_log_mounts(
    labels: Option<&HashMap<String, String>>,
) -> Option<Vec<LogMountRecord>> {
    decode_log_mounts(labels?.get(LOG_MOUNTS_LABEL)?)
}

/// 这条挂载是不是 RCoder 为这个容器独占新建目录的日志挂载。重建容器时它会换一个新目录，
/// 所以它不是数据：核对"重建后数据还在原来的地方"时跳过它，builder 重启也只给它换源。
///
/// 判据只有一个，两处共用：
/// - 容器带着创建时写下的记录：挂载点和源都对得上才算。源和记录不一样，说明记录之外有人
///   动过这条 bind，不算。
/// - 没有记录（升级之前建的容器）：创建时写进环境变量的两个值要一起对上这一条 bind——
///   `logs_dir_env` 就是这个挂载点，并且 `log_name_env` 就是这个源目录的名字。两个值说的是
///   同一个日志目录，谁都不能单独作证。
/// - 挂载点落在 builder 持久数据目录（`/home/user`）下的永远不是。
///
/// 目录名的格式、挂载点的拼写都不是证据：带数据的目录也可以叫 `<什么>-<时间戳>`。
pub(crate) fn is_log_mount(
    target: &str,
    source: &str,
    records: Option<&[LogMountRecord]>,
    logs_dir_env: Option<&str>,
    log_name_env: Option<&str>,
) -> bool {
    if shared_types::is_builder_persistent_data_mount(target) {
        return false;
    }
    match records {
        Some(records) => records
            .iter()
            .any(|mount| mount.target == target && mount.source == source),
        None => {
            logs_dir_env == Some(target)
                && log_name_env.is_some_and(|name| {
                    !name.is_empty()
                        && Path::new(source)
                            .file_name()
                            .is_some_and(|file| file == name)
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(target: &str, source: &str) -> LogMountRecord {
        LogMountRecord {
            target: target.into(),
            source: source.into(),
        }
    }

    #[test]
    fn a_record_survives_the_round_trip_through_the_label() {
        let records = [
            record(
                "/app/container-logs",
                "/srv/logs/container/runner-a-20261029035324",
            ),
            record(
                "/app/audit-logs",
                "/srv/logs/container/runner-a-audit-20261029035324",
            ),
        ];

        let label = encode_log_mounts(&records);

        assert_eq!(decode_log_mounts(&label), Some(records.to_vec()));
        assert!(
            label.starts_with('['),
            "the label is a JSON array, whatever the field order: {label}"
        );
    }

    #[test]
    fn a_label_that_is_not_a_record_reads_as_none() {
        assert_eq!(decode_log_mounts(""), None);
        assert_eq!(decode_log_mounts("runner-a"), None);
        assert_eq!(decode_log_mounts("{\"target\":42}"), None);
    }

    #[test]
    fn a_recorded_mount_needs_both_its_target_and_its_source() {
        let records = [record(
            "/app/container-logs",
            "/srv/logs/container/runner-a-1",
        )];
        let recorded = Some(&records[..]);
        assert!(is_log_mount(
            "/app/container-logs",
            "/srv/logs/container/runner-a-1",
            recorded,
            None,
            None
        ));
        // 记录之外有人动过这条 bind：挂载点或源对不上都不算。
        assert!(!is_log_mount(
            "/app/container-logs",
            "/srv/data/moved",
            recorded,
            Some("/app/container-logs"),
            Some("moved")
        ));
        assert!(!is_log_mount(
            "/app/other",
            "/srv/logs/container/runner-a-1",
            recorded,
            Some("/app/other"),
            Some("runner-a-1")
        ));
    }

    #[test]
    fn without_a_record_both_environment_values_must_agree() {
        let (target, source) = ("/app/container-logs", "runner-a-1");
        assert!(is_log_mount(
            target,
            source,
            None,
            Some("/app/container-logs"),
            Some("runner-a-1")
        ));
        // 挂载点对得上但目录名对不上：别的父目录下的数据目录可以和日志目录同名，反过来也一样。
        assert!(!is_log_mount(
            target,
            source,
            None,
            Some("/app/container-logs"),
            Some("runner-a-2")
        ));
        assert!(!is_log_mount(
            target,
            source,
            None,
            Some("/app/logs"),
            Some("runner-a-1")
        ));
        assert!(!is_log_mount(
            target,
            source,
            None,
            None,
            Some("runner-a-1")
        ));
        assert!(!is_log_mount(
            target,
            source,
            None,
            Some("/app/container-logs"),
            Some("")
        ));
    }

    #[test]
    fn builder_persistent_data_is_never_a_log_mount() {
        let records = [record(
            "/home/user/app/data",
            "/srv/logs/container/runner-a-1",
        )];
        assert!(!is_log_mount(
            "/home/user/app/data",
            "/srv/logs/container/runner-a-1",
            Some(&records[..]),
            Some("/home/user/app/data"),
            Some("runner-a-1")
        ));
        assert!(!is_log_mount(
            "/home/user",
            "/srv/logs/container/runner-a-1",
            None,
            Some("/home/user"),
            Some("runner-a-1")
        ));
    }

    #[test]
    fn records_are_read_from_the_container_labels() {
        let labels = HashMap::from([(LOG_MOUNTS_LABEL.to_string(), encode_log_mounts(&[]))]);
        // 空记录也算带着：这个版本建的，一条日志挂载都没有。
        assert_eq!(recorded_log_mounts(Some(&labels)), Some(Vec::new()));
        assert_eq!(recorded_log_mounts(Some(&HashMap::new())), None);
        assert_eq!(recorded_log_mounts(None), None);
        let broken = HashMap::from([(LOG_MOUNTS_LABEL.to_string(), "not a record".to_string())]);
        assert_eq!(recorded_log_mounts(Some(&broken)), None);
    }
}
