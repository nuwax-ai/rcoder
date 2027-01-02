//! 共享卷存量判据——fresh-init（新用户直上 RBD）与转发层数据面决策的**唯一**判据源。
//!
//! 两个消费方读同一张表：
//! - `docker_manager` k8s_agent_create：未迁移用户的 ensure 按
//!   [`classify_legacy_workspace`] 决定 agent 建在哪——[`LegacyWorkspaceClass::NewUser`]
//!   与 [`LegacyWorkspaceClass::InterruptedFreshInit`] 建 RBD 卷（后者重放标记完成
//!   首建），[`LegacyWorkspaceClass::SharedVolume`] 保持共享卷，
//!   [`LegacyWorkspaceClass::ProbeUntrusted`] 拒绝初始化。
//! - `rcoder-engine` computer_forward intercept：请求转发到 agent 容器还是放行主实例
//!   本地 file-server，按同一分类；输入不可得（卷/来历读失败）时要求所有补全结论
//!   一致，否则 503 fail-closed。
//!
//! 历史反例（2026-01-01 生产 17 个计划外账号落共享卷）：两处判据曾各自维护——
//! ensure 认"无卷且共享目录不存在即新用户"，转发层只认 `Migrated`。新用户的开户
//! 请求（init-project-template）被放行到本地 file-server 建出共享目录，ensure 的
//! 判据随之失效。判据集中到本模块后，漂移在结构上不可能发生。
//!
//! 探测与分类都是纯函数或只读 IO，不触 env 写入；根目录解析（env）与探测实现分离，
//! 单测用临时目录覆盖各分支（crate 禁 unsafe，edition 2024 下测试无法改 env）。

use std::path::{Path, PathBuf};

/// 工作区卷来源标的 label key。取值见 [`VOLUME_ORIGIN_FRESH_INIT`] 与
/// [`VOLUME_ORIGIN_ROLLED_BACK`]；phase-a 预同步卷不打标，存量卷无标。
pub const VOLUME_ORIGIN_LABEL: &str = "rcoder.io/volume-origin";
/// 新用户首建路径创建的卷。
pub const VOLUME_ORIGIN_FRESH_INIT: &str = "fresh-init";
/// 显式回滚后的 fresh-init 卷（回滚改写来源标，ensure 的续接分支不再认领）。
pub const VOLUME_ORIGIN_ROLLED_BACK: &str = "rolled-back";

/// 共享 CephFS 卷在 rcoder 容器内的挂载根（env `COMPUTER_WORKSPACE_DIR`，与
/// file-server LocalWorkspaceResolver 同源；未设/空白 → `None` = 不探测）。
pub fn legacy_shared_root() -> Option<PathBuf> {
    std::env::var("COMPUTER_WORKSPACE_DIR")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// 共享卷用户目录探测三态。
///
/// `Absent` = 目录不存在**或为空**（真新用户）；`NonEmpty` = 有存量；`ProbeFailed`
/// = 无法探测（env 未设 / 共享根缺失或不可读 / IO 错误 / 非法目录名）。探测失败与
/// "确实没有"必须可区分：混为一谈会把存量用户当成新用户，其数据随空 RBD 卷"消失"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedUserDirProbe {
    Absent,
    NonEmpty,
    ProbeFailed,
}

/// 根目录已解析的探测实现（单测入口：`root` 传临时目录或 `None`）。
///
/// 共享根本身缺失/不可读 = 环境配置错误或卷未挂载，不是"该用户无数据"——按
/// [`SharedUserDirProbe::ProbeFailed`] 处理，不能当成 `Absent` 误判新用户。
pub async fn probe_shared_user_dir_under(
    root: Option<&Path>,
    user_dir: &str,
) -> SharedUserDirProbe {
    if !is_path_segment(user_dir) {
        return SharedUserDirProbe::ProbeFailed;
    }
    let Some(root) = root else {
        return SharedUserDirProbe::ProbeFailed;
    };
    if tokio::fs::metadata(root).await.is_err() {
        return SharedUserDirProbe::ProbeFailed;
    }
    let path = root.join(user_dir);
    match tokio::fs::read_dir(&path).await {
        Ok(mut entries) => match entries.next_entry().await {
            Ok(Some(_)) => SharedUserDirProbe::NonEmpty,
            Ok(None) => SharedUserDirProbe::Absent,
            Err(_) => SharedUserDirProbe::ProbeFailed,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SharedUserDirProbe::Absent,
        Err(_) => SharedUserDirProbe::ProbeFailed,
    }
}

/// 共享目录探测的时间上限。探测是共享卷（CephFS）上的 IO，慢 OSD 会把它拖住；
/// 无上限会让请求无限期挂起。超时按 [`SharedUserDirProbe::ProbeFailed`] 处理——
/// 探测不可信，不是"没有"（两个消费方都 fail-closed：ensure 拒绝初始化，转发层 503）。
pub const SHARED_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 生产入口：根目录取 [`legacy_shared_root`]（env `COMPUTER_WORKSPACE_DIR`），
/// 受 [`SHARED_PROBE_TIMEOUT`] 约束。
pub async fn probe_shared_user_dir(user_dir: &str) -> SharedUserDirProbe {
    match tokio::time::timeout(
        SHARED_PROBE_TIMEOUT,
        probe_shared_user_dir_under(legacy_shared_root().as_deref(), user_dir),
    )
    .await
    {
        Ok(probe) => probe,
        Err(_) => SharedUserDirProbe::ProbeFailed,
    }
}

/// `user_dir` 必须是单段目录名：含路径分隔符或指向父目录的输入不得参与拼接
/// （`Absent` 是会触发 fresh-init 的危险答案，对畸形输入必须不可达）。
fn is_path_segment(user_dir: &str) -> bool {
    !user_dir.is_empty()
        && user_dir != "."
        && user_dir != ".."
        && !user_dir.contains('/')
        && !user_dir.contains('\\')
}

/// 工作区卷的来历（[`VOLUME_ORIGIN_LABEL`] 的类型化读侧）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceVolumeOrigin {
    /// 新用户首建路径创建的卷：首建中断（卷已建、迁移标记未落）时由 ensure 续接。
    FreshInit,
    /// 显式回滚后的卷：不得被自动切回 RBD。
    RolledBack,
    /// 无来源标：phase-a 预同步卷 / 存量卷。
    Unlabeled,
    /// 本版本不认识的标值（更新版本写入的新来历）：按共享处理，不凭空推断卷的来历。
    Other,
}

impl WorkspaceVolumeOrigin {
    /// 全部已知来历（"输入不可得"的补全枚举用；新增变体时此处漏改会编译失败）。
    pub const ALL: [Self; 4] = [
        Self::FreshInit,
        Self::RolledBack,
        Self::Unlabeled,
        Self::Other,
    ];

    /// 从 PVC label 值解析。缺失 → [`Self::Unlabeled`]；无法识别 → [`Self::Other`]。
    pub fn from_label(label: Option<&str>) -> Self {
        match label {
            Some(VOLUME_ORIGIN_FRESH_INIT) => Self::FreshInit,
            Some(VOLUME_ORIGIN_ROLLED_BACK) => Self::RolledBack,
            None => Self::Unlabeled,
            Some(_) => Self::Other,
        }
    }
}

/// per-agent PVC 的**新鲜读数**（不经判据缓存）：迁移标记 + 来源标。
///
/// 判据缓存有 30s TTL 且为进程内：另一副本刚完成 cutover / 首建 / 回滚时，本副本的
/// 缓存可能仍说"未迁移"。凡结论会落到共享卷的**写**、以及 ensure 的卷选择，都必须以
/// 这份新鲜读数为准（codex 复核 P1，2026-01-02）——"有卷 + 探测失败 → 保守共享"只有
/// 在迁移状态确实未迁移时才是保守，否则就是把已迁移用户的写放行到旧共享卷。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspacePvcState {
    pub migration_state: crate::WorkspaceMigrationState,
    pub origin: WorkspaceVolumeOrigin,
}

/// 未迁移用户的工作区归类（fresh-init 与转发层的共同决策表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyWorkspaceClass {
    /// 真新用户：无卷且共享目录不存在/为空。ensure 建 RBD 卷并写迁移标记；
    /// 请求转发给 agent，内容随转发进入新卷，共享目录不会被创建。
    NewUser,
    /// 首建中断：有 fresh-init 卷、迁移标记未落、共享目录不存在。ensure 重放标记
    /// 完成初始化（幂等自愈）；请求同样转发给 agent。
    InterruptedFreshInit,
    /// 数据在共享卷：存量用户（共享目录非空）、phase-a 预同步中、已回滚或来历不
    /// 足以认定为新用户的卷。ensure 建在共享卷；请求走主实例本地 file-server。
    SharedVolume,
    /// 无卷且探测不可信：拒绝初始化——当成新用户会让存量用户的数据"消失"。
    ProbeUntrusted,
}

/// 未迁移用户的归类决策（纯函数）。两个消费方都必须经由本函数，不得各自展开判据。
///
/// | 卷 | 共享目录 | 来历 | 归类 |
/// |---|---|---|---|
/// | 任意 | 非空 | 任意 | [`SharedVolume`](LegacyWorkspaceClass::SharedVolume) |
/// | 有 | 探测失败 | fresh-init | [`ProbeUntrusted`](LegacyWorkspaceClass::ProbeUntrusted)（去向只能是 RBD，不猜） |
/// | 有 | 探测失败 | 其它 | [`SharedVolume`](LegacyWorkspaceClass::SharedVolume)（保守共享） |
/// | 无 | 探测失败 | 任意 | [`ProbeUntrusted`](LegacyWorkspaceClass::ProbeUntrusted) |
/// | 无 | 不存在/为空 | 任意 | [`NewUser`](LegacyWorkspaceClass::NewUser) |
/// | 有 | 不存在/为空 | fresh-init | [`InterruptedFreshInit`](LegacyWorkspaceClass::InterruptedFreshInit) |
/// | 有 | 不存在/为空 | 其它 | [`SharedVolume`](LegacyWorkspaceClass::SharedVolume) |
pub fn classify_legacy_workspace(
    pvc_exists: bool,
    origin: WorkspaceVolumeOrigin,
    probe: SharedUserDirProbe,
) -> LegacyWorkspaceClass {
    match (pvc_exists, probe) {
        // 共享目录有存量是"数据在共享卷"的权威证据，无论卷与来历如何。
        (_, SharedUserDirProbe::NonEmpty) => LegacyWorkspaceClass::SharedVolume,
        // 有卷但探测不可信：phase-a 预同步中 / 已回滚 / 存量卷，共享卷仍是数据面 → 保守共享。
        // **fresh-init 卷除外**（codex 复核 P1，第三轮）：首建卷的去向只能是 RBD（续接）；
        // 探测不可信时猜"共享"，会让首建中断的用户因一次共享目录探测超时就落回共享卷
        // （转发层放行本地、file-server 凭放行标记跳过目录检查，共享目录被建出来——
        // 正是最初的落错卷问题）。两个消费方都把它视为可重试的未知态：ensure 拒绝决策，
        // 转发层 503。
        (true, SharedUserDirProbe::ProbeFailed) => match origin {
            WorkspaceVolumeOrigin::FreshInit => LegacyWorkspaceClass::ProbeUntrusted,
            WorkspaceVolumeOrigin::RolledBack
            | WorkspaceVolumeOrigin::Unlabeled
            | WorkspaceVolumeOrigin::Other => LegacyWorkspaceClass::SharedVolume,
        },
        // 无卷且探测不可信：fail-closed——当成新用户会让存量用户的数据"消失"。
        (false, SharedUserDirProbe::ProbeFailed) => LegacyWorkspaceClass::ProbeUntrusted,
        // 真新用户。
        (false, SharedUserDirProbe::Absent) => LegacyWorkspaceClass::NewUser,
        // 有卷但共享目录不存在：只认 fresh-init 来源标续接首建；无标卷（phase-a
        // 残留/存量卷）与 rolled-back 卷一律走共享，不凭"空目录"推断卷的来历。
        (true, SharedUserDirProbe::Absent) => match origin {
            WorkspaceVolumeOrigin::FreshInit => LegacyWorkspaceClass::InterruptedFreshInit,
            WorkspaceVolumeOrigin::RolledBack
            | WorkspaceVolumeOrigin::Unlabeled
            | WorkspaceVolumeOrigin::Other => LegacyWorkspaceClass::SharedVolume,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn probe(root: Option<&Path>, user_dir: &str) -> SharedUserDirProbe {
        probe_shared_user_dir_under(root, user_dir).await
    }

    /// env 未设（root=None）= 不探测：绝不给出 Absent（否则每个无卷用户都会被当成新用户）。
    #[tokio::test]
    async fn missing_root_is_probe_failed_not_absent() {
        assert_eq!(probe(None, "u1").await, SharedUserDirProbe::ProbeFailed);
    }

    /// 共享根本身缺失/不可读 = 卷未挂载或配置错误，不是"该用户无数据"。
    #[tokio::test]
    async fn unreadable_shared_root_is_probe_failed() {
        let missing = tempfile::tempdir().expect("tempdir").keep();
        std::fs::remove_dir(&missing).expect("remove tempdir");
        assert_eq!(
            probe(Some(missing.as_path()), "u1").await,
            SharedUserDirProbe::ProbeFailed
        );
    }

    /// 目录不存在与目录为空都是 Absent（真新用户）；有条目是 NonEmpty（存量）。
    #[tokio::test]
    async fn absent_empty_and_non_empty_are_distinguished() {
        let root = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            probe(Some(root.path()), "u1").await,
            SharedUserDirProbe::Absent
        );
        std::fs::create_dir(root.path().join("u2")).expect("mkdir");
        assert_eq!(
            probe(Some(root.path()), "u2").await,
            SharedUserDirProbe::Absent
        );
        std::fs::create_dir(root.path().join("u3")).expect("mkdir");
        std::fs::write(root.path().join("u3").join("f"), b"x").expect("write");
        assert_eq!(
            probe(Some(root.path()), "u3").await,
            SharedUserDirProbe::NonEmpty
        );
    }

    /// 畸形目录名不得参与路径拼接，也不得得到"新用户"答案。
    #[tokio::test]
    async fn malformed_user_dir_is_probe_failed_even_under_a_valid_root() {
        let root = tempfile::tempdir().expect("tempdir");
        for bad in ["", ".", "..", "a/b", "../escape", "a\\b"] {
            assert_eq!(
                probe(Some(root.path()), bad).await,
                SharedUserDirProbe::ProbeFailed,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn volume_origin_label_vocabulary() {
        assert_eq!(
            WorkspaceVolumeOrigin::from_label(Some("fresh-init")),
            WorkspaceVolumeOrigin::FreshInit
        );
        assert_eq!(
            WorkspaceVolumeOrigin::from_label(Some("rolled-back")),
            WorkspaceVolumeOrigin::RolledBack
        );
        assert_eq!(
            WorkspaceVolumeOrigin::from_label(None),
            WorkspaceVolumeOrigin::Unlabeled
        );
        assert_eq!(
            WorkspaceVolumeOrigin::from_label(Some("from-the-future")),
            WorkspaceVolumeOrigin::Other
        );
    }

    /// 全表（卷 × 共享目录 × 来历 = 24 组合）对照：期望值独立书写，不引用被测函数。
    #[test]
    fn classification_table_is_exhaustive() {
        use LegacyWorkspaceClass::*;
        use SharedUserDirProbe as P;
        use WorkspaceVolumeOrigin as O;
        for origin in O::ALL {
            // 共享目录非空：无论卷与来历，数据都在共享卷。
            for pvc in [true, false] {
                assert_eq!(
                    classify_legacy_workspace(pvc, origin, P::NonEmpty),
                    SharedVolume,
                    "NonEmpty pvc={pvc} origin={origin:?}"
                );
            }
            // 有卷 + 探测失败：phase-a / 存量 / 回滚卷保守共享；fresh-init 卷除外（见下方）。
            let expected = if origin == O::FreshInit {
                ProbeUntrusted
            } else {
                SharedVolume
            };
            assert_eq!(
                classify_legacy_workspace(true, origin, P::ProbeFailed),
                expected,
                "ProbeFailed pvc=true origin={origin:?}"
            );
            // 无卷 + 探测失败：拒绝。
            assert_eq!(
                classify_legacy_workspace(false, origin, P::ProbeFailed),
                ProbeUntrusted,
                "ProbeFailed pvc=false origin={origin:?}"
            );
            // 无卷 + 目录不存在：真新用户。
            assert_eq!(
                classify_legacy_workspace(false, origin, P::Absent),
                NewUser,
                "Absent pvc=false origin={origin:?}"
            );
        }
        // 有卷 + 目录不存在：只有 fresh-init 来源标续接首建。
        assert_eq!(
            classify_legacy_workspace(true, O::FreshInit, P::Absent),
            InterruptedFreshInit
        );
        for origin in [O::RolledBack, O::Unlabeled, O::Other] {
            assert_eq!(
                classify_legacy_workspace(true, origin, P::Absent),
                SharedVolume
            );
        }
    }

    /// 根因反例：批量开户先建模板（本地 file-server 在共享卷建出用户目录）后，
    /// 该用户不再是 NewUser——修复让开户请求不落本地，因此不会走到这一步；
    /// 一旦目录已非空，两处都必须按存量共享处理，不得当成新用户。
    #[test]
    fn a_user_with_shared_data_is_never_classified_as_new() {
        assert_eq!(
            classify_legacy_workspace(
                false,
                WorkspaceVolumeOrigin::Unlabeled,
                SharedUserDirProbe::NonEmpty
            ),
            LegacyWorkspaceClass::SharedVolume
        );
    }

    /// 首建中断的反例：首次唤醒在"建卷成功、写标记前"被取消（客户端超时即会
    /// 发生）。续接必须认 fresh-init 来源标——否则重试的请求被放行到本地，
    /// 用户卡在"无 agent、无目录"的状态。
    #[test]
    fn an_interrupted_first_init_is_resumed_not_left_shared() {
        assert_eq!(
            classify_legacy_workspace(
                true,
                WorkspaceVolumeOrigin::FreshInit,
                SharedUserDirProbe::Absent
            ),
            LegacyWorkspaceClass::InterruptedFreshInit
        );
    }

    /// 首建中断（fresh-init 卷、标记未落）遇到共享目录探测失败/超时：不得猜"共享"——
    /// 那会让它因一次探测超时就落回共享卷（codex 复核 P1，第三轮）。按未知态处理。
    #[test]
    fn an_interrupted_first_init_with_an_untrusted_probe_is_never_sent_to_the_shared_volume() {
        assert_eq!(
            classify_legacy_workspace(
                true,
                WorkspaceVolumeOrigin::FreshInit,
                SharedUserDirProbe::ProbeFailed
            ),
            LegacyWorkspaceClass::ProbeUntrusted
        );
        // 对照：同样探测失败，phase-a / 回滚卷保守共享。
        for origin in [
            WorkspaceVolumeOrigin::RolledBack,
            WorkspaceVolumeOrigin::Unlabeled,
            WorkspaceVolumeOrigin::Other,
        ] {
            assert_eq!(
                classify_legacy_workspace(true, origin, SharedUserDirProbe::ProbeFailed),
                LegacyWorkspaceClass::SharedVolume,
                "{origin:?}"
            );
        }
    }

    /// 显式回滚后的卷即使共享目录不存在也不得被自动切回 RBD（复审第四轮 P1）。
    #[test]
    fn a_rolled_back_volume_is_never_resumed() {
        assert_eq!(
            classify_legacy_workspace(
                true,
                WorkspaceVolumeOrigin::RolledBack,
                SharedUserDirProbe::Absent
            ),
            LegacyWorkspaceClass::SharedVolume
        );
    }
}
