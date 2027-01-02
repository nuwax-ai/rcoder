//! 转发层对"放行本地"请求的数据面结论（进程内、请求作用域）。
//!
//! `rcoder-engine` 的 computer 域转发层（`computer_rbd_intercept`）把请求判为
//! "数据面在共享卷"（存量用户 / phase-a 预同步中 / 已回滚）并放行到主实例本地
//! file-server 时，用 [`scope_decided_shared`] 标记本次请求；file-server 的纵深防御
//! （不得为应生于 per-agent 卷的全新用户在共享卷建目录）据此放行——守卫只拦
//! **没有经过转发层判定**就落到本地的请求（绕过转发层的调用方、不在转发表内的路由）。
//!
//! 反例（codex 复核 P2，2026-01-02）：回滚到共享卷的 fresh-init 用户本就没有共享
//! 目录，转发层正确判为共享卷并放行，守卫却按"目录不存在"拒绝——该用户在 agent
//! 重建之前一直 400。数据面结论由转发层给出一次，下游不重复推断。

use std::future::Future;

tokio::task_local! {
    static DECIDED_SHARED: ();
}

/// 在"转发层已判定数据面在共享卷"的作用域内执行 `fut`（本地 handler 在此作用域内运行）。
pub async fn scope_decided_shared<F>(fut: F) -> F::Output
where
    F: Future,
{
    DECIDED_SHARED.scope((), fut).await
}

/// 本次请求是否经转发层判定为共享卷数据面。
pub fn decided_shared() -> bool {
    DECIDED_SHARED.try_with(|_| ()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_mark_is_visible_only_inside_the_scope() {
        assert!(!decided_shared(), "作用域外没有结论");
        let seen = scope_decided_shared(async { decided_shared() }).await;
        assert!(seen, "作用域内可见");
        assert!(!decided_shared(), "作用域结束后不残留");
    }

    /// 结论只属于当前请求的任务：另起的任务（如后台作业）不得继承放行标记。
    #[tokio::test]
    async fn a_spawned_task_does_not_inherit_the_mark() {
        let inherited = scope_decided_shared(async {
            // tokio::spawn 起的是独立任务：task-local 不随之外传
            tokio::spawn(async { decided_shared() })
                .await
                .expect("join spawned task")
        })
        .await;
        assert!(!inherited, "另起的任务不得继承放行标记");
    }
}
