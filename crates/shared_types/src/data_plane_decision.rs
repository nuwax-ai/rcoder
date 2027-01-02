//! 转发层对"放行本地"请求的数据面结论（进程内、请求作用域，**绑定用户**）。
//!
//! `rcoder-engine` 的 computer 域转发层（`computer_rbd_intercept`）把请求判为
//! "数据面在共享卷"（存量用户 / phase-a 预同步中 / 已回滚）并放行到主实例本地
//! file-server 时，用 [`scope_decided_shared`] 标记**被判定的那个用户**；file-server 的
//! 纵深防御（不得为应生于 per-agent 卷的全新用户在共享卷建目录）据此放行——守卫只拦
//! **没有经过转发层判定**、或最终路径归属与被判定用户不一致的请求。
//!
//! 反例一（codex 复核 P2，2026-01-02 第一轮）：回滚到共享卷的 fresh-init 用户本就没有
//! 共享目录，转发层正确判为共享卷并放行，守卫却按"目录不存在"拒绝——该用户在 agent
//! 重建之前一直 400。数据面结论由转发层给出一次，下游不重复推断。
//!
//! 反例二（codex 复核 P2，2026-01-02 第二轮）：标记若不绑定用户，路由身份与 handler
//! 最终解析出的目录归属不一致时（如 header 的 `x-workspace-path` 指向别的用户目录）
//! 守卫仍会放行。标记携带用户，守卫核对最终路径归属。

use std::future::Future;

tokio::task_local! {
    static DECIDED_SHARED: String;
}

/// 在"转发层已判定 `user_id` 的数据面在共享卷"的作用域内执行 `fut`（本地 handler
/// 在此作用域内运行）。
pub async fn scope_decided_shared<F>(user_id: String, fut: F) -> F::Output
where
    F: Future,
{
    DECIDED_SHARED.scope(user_id, fut).await
}

/// 本次请求是否经转发层判定 **`user_id`** 的数据面在共享卷。
pub fn decided_shared_for(user_id: &str) -> bool {
    DECIDED_SHARED
        .try_with(|decided| decided == user_id)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_mark_is_visible_only_for_the_decided_user_inside_the_scope() {
        assert!(!decided_shared_for("u1"), "作用域外没有结论");
        let (seen, other) = scope_decided_shared("u1".to_string(), async {
            (decided_shared_for("u1"), decided_shared_for("u2"))
        })
        .await;
        assert!(seen, "被判定用户可见");
        assert!(!other, "别的用户不得借用");
        assert!(!decided_shared_for("u1"), "作用域结束后不残留");
    }

    /// 结论只属于当前请求的任务：另起的任务（如后台作业）不得继承放行标记。
    #[tokio::test]
    async fn a_spawned_task_does_not_inherit_the_mark() {
        let inherited = scope_decided_shared("u1".to_string(), async {
            // tokio::spawn 起的是独立任务：task-local 不随之外传
            tokio::spawn(async { decided_shared_for("u1") })
                .await
                .expect("join spawned task")
        })
        .await;
        assert!(!inherited, "另起的任务不得继承放行标记");
    }
}
