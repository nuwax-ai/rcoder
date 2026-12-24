//! 生命周期域：create（创建）/query（查询面）/update（变更面）/ops（启停）/start（统一部署+启动）/status（状态）/workspace（app 目录）。

mod config_input;
mod create;
mod delete;
mod deletion_recovery;
mod deploy_control;
mod deploy_schema_sync;
mod deploy_signals;
mod deploy_wait;
mod hot_deploy;
mod ops;
mod policy;
mod query;
mod readiness;
pub(crate) mod recovery;
mod start;
mod stats;
mod status;
mod update;
mod wake;

pub(crate) use status::prod_entry_address;

#[cfg(test)]
pub(crate) use status::set_runtime_entry_probe;
