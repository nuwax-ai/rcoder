//! 温池后台任务的 PG 单 owner 门控。

use shared_types::sandbox::WarmPoolOwnership;

use crate::config::PostgresConfig;
use crate::db::schema::Component;
use crate::pg::PgSessionLock;

/// E2B 与 OpenSandbox 各自数据库里的温池锁 key；跨版本稳定，不能与其它 advisory lock 碰撞。
pub const E2B_WARM_POOL_LOCK_KEY: i64 = 0x6572_625f_7761_726d;
pub const OPENSANDBOX_WARM_POOL_LOCK_KEY: i64 = 0x6f73_625f_7761_726d;

pub struct PgWarmPoolOwnership {
    inner: PgSessionLock,
}

impl PgWarmPoolOwnership {
    pub fn e2b(config: PostgresConfig) -> Self {
        Self {
            inner: PgSessionLock::spawn(config, Component::Sandbox, E2B_WARM_POOL_LOCK_KEY),
        }
    }

    pub fn opensandbox(config: PostgresConfig) -> Self {
        Self {
            inner: PgSessionLock::spawn(
                config,
                Component::Opensandbox,
                OPENSANDBOX_WARM_POOL_LOCK_KEY,
            ),
        }
    }

    /// 等后台任务收尾后再释放持锁连接，让新进程接手。
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.inner.shutdown().await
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
