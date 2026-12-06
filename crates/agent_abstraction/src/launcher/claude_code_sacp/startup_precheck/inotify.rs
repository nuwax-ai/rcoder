//! inotify 探测：以当前进程的用户创建并立即关闭一个 inotify 实例。
//!
//! agent_runner 与 agent 目前是同一个用户，所以这里拿到的 errno 就是 agent 会遇到的。
//! 该用户的实例数达到 `fs.inotify.max_user_instances` 时 `inotify_init1` 返回 EMFILE；
//! 这个上限按 uid 计、全主机所有容器共享，不随容器隔离。非 Linux 平台没有 inotify，
//! 记为跳过。

/// inotify 探测的结论。`Ok` / `Failed` 只在 Linux 上会产生，其它平台只有 `Skipped`。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InotifyOutcome {
    Ok {
        uid: u32,
    },
    Failed {
        uid: u32,
        errno: String,
        raw: i32,
        kind: InotifyFailureKind,
    },
    /// 非 Linux 平台：没有 inotify，这一项不适用
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Skipped,
}

/// inotify 实例创建失败的原因分类（只会出现在 Linux 上）
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InotifyFailureKind {
    /// EMFILE：该用户的 inotify 实例数达到上限，或进程打开的文件数达到上限
    UserInstanceOrFdLimit,
    /// ENFILE：系统级打开文件数达到上限
    SystemFileLimit,
    /// ENOMEM
    OutOfMemory,
    Other,
}

impl InotifyFailureKind {
    /// 给排查人的可操作提示
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::UserInstanceOrFdLimit => {
                "当前用户的 inotify 实例配额已满，或进程打开的文件数达到上限。最常见的是宿主机 \
                 fs.inotify.max_user_instances（默认 128，按用户计、全主机所有容器共享，容器不隔离）\
                 被占满：在宿主机执行 sysctl -w fs.inotify.max_user_instances=1024 可立即生效，\
                 并排查同一用户下其它占用 inotify 的常驻进程；若进程的 fd 上限（ulimit -n）\
                 很小也需要调大。agent 的文件监听可能因此卡死，表现为初始化超时。"
            }
            Self::SystemFileLimit => {
                "系统级打开文件数达到上限（fs.file-max）。请在宿主机调大 fs.file-max。"
            }
            Self::OutOfMemory => "内存不足，无法创建 inotify 实例。请检查容器和宿主机的内存使用。",
            Self::Other => "inotify 实例创建失败，原因见 errno。agent 的文件监听可能因此不可用。",
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn probe() -> InotifyOutcome {
    use nix::errno::Errno;
    use nix::sys::inotify::{InitFlags, Inotify};
    use nix::unistd::getuid;

    let uid = getuid().as_raw();
    // CLOEXEC：agent_runner 会不断拉起子进程，这个描述符不能泄漏给它们。
    match Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK) {
        Ok(instance) => {
            drop(instance);
            InotifyOutcome::Ok { uid }
        }
        Err(errno) => InotifyOutcome::Failed {
            uid,
            errno: format!("{errno:?}"),
            raw: errno as i32,
            kind: match errno {
                Errno::EMFILE => InotifyFailureKind::UserInstanceOrFdLimit,
                Errno::ENFILE => InotifyFailureKind::SystemFileLimit,
                Errno::ENOMEM => InotifyFailureKind::OutOfMemory,
                _ => InotifyFailureKind::Other,
            },
        },
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn probe() -> InotifyOutcome {
    InotifyOutcome::Skipped
}
