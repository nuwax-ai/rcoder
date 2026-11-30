//! 温池后台任务的 PG 单 owner 门控。
//!
//! 两套门面（E2B、OpenSandbox）各用一把 PG session advisory lock 选出唯一的 owner；只有 owner 按
//! 本进程的配置补池、裁超额、排旧修订。create 与温池认领是逐行的 CAS，不看所有权。
//!
//! 进程被强行结束（SIGKILL、OOM）时内核会关掉它的套接字，PG 随即释放会话锁，下一个探测周期
//! 就有人接手——不依赖优雅关停（当前镜像的入口脚本给 rcoder 发完 TERM 几毫秒就退出）。

use shared_types::sandbox::WarmPoolOwnership;

use crate::config::PostgresConfig;
use crate::db::schema::Component;
use crate::pg::PgSessionLock;

/// E2B 与 OpenSandbox 各自数据库里的温池锁 key；跨版本稳定，不能与其它 advisory lock 碰撞
/// （主库里还有 leader 选举的 `0x7263_6f64_6572` 与若干 `hashtextextended` 出来的事务级键）。
pub const E2B_WARM_POOL_LOCK_KEY: i64 = 0x6572_625f_7761_726d;
pub const OPENSANDBOX_WARM_POOL_LOCK_KEY: i64 = 0x6f73_625f_7761_726d;

pub struct PgWarmPoolOwnership {
    inner: PgSessionLock,
}

impl PgWarmPoolOwnership {
    /// E2B 门面的温池锁：在主库里。拿不到锁、库连不上都不会让启动失败——只是这个进程不补池。
    pub fn e2b(config: PostgresConfig) -> Self {
        Self {
            inner: PgSessionLock::spawn(config, Component::Sandbox, E2B_WARM_POOL_LOCK_KEY),
        }
    }

    /// OpenSandbox 门面的温池锁：在它自己的独立库里。
    pub fn opensandbox(config: PostgresConfig) -> Self {
        Self {
            inner: PgSessionLock::spawn(
                config,
                Component::Opensandbox,
                OPENSANDBOX_WARM_POOL_LOCK_KEY,
            ),
        }
    }
}

#[async_trait::async_trait]
impl WarmPoolOwnership for PgWarmPoolOwnership {
    fn is_owner(&self) -> bool {
        self.inner.is_owner()
    }

    async fn release(&self) -> Result<(), String> {
        self.inner
            .shutdown()
            .await
            .map_err(|error| error.to_string())
    }
}
