//! Pod 容器管理 HTTP 处理器
//!
//! 提供 Pod 容器的统计、启动和保活功能。
//!
//! ## 接口列表
//! - `GET /computer/pod/count` - 获取容器数量统计
//! - `GET /computer/pod/list` - 获取所有容器信息（支持分页）
//! - `POST /computer/pod/ensure` - 启动/确保容器存在（幂等）
//! - `POST /computer/pod/keepalive` - 容器保活（刷新活动时间）
//! - `POST /computer/pod/stop` - 停止并销毁容器（保留数据卷）
//! - `POST /computer/pod/restart-all` - 把镜像落后的沙箱追平到当前镜像（`restart_all`）
//! - `GET /computer/pod/restart-all/operations/{operation_id}` - 查询一次追平的结果

use axum::extract::State;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, error, info, instrument, warn};

use super::utils::{I18nJsonOrQuery, I18nQuery, container_identity_from_name};
use crate::router::AppState;
use crate::service::ComputerContainerManager;
use crate::service::computer_container_manager::ContainerCreateOptions;
// sync_single_vnc_backend 已移除，使用 ContainerLookupService 统一数据源
use crate::{AppError, HttpResult};
use shared_types::{
    ContainerBasicInfo, PodCountByServiceType, PodCountResponse, ProjectAndContainerInfo,
    ServiceResourceLimits, ServiceType, VncStatusResponse,
};

// pod_handler 目录化：类型/辅助/各 handler 按职责拆分（函数体原样搬迁，未做分解）
mod compute;
pub use compute::*;
mod ensure;
mod ensure_flow;
mod health;
mod helpers;
mod keepalive;
mod overview;
mod queries;
mod resource_wait;
mod resources;
mod restart;
mod restart_all;
#[cfg(all(test, feature = "userapp-turso"))]
mod retirement_tests;
mod status;
mod stop;
#[cfg(test)]
mod tests;
mod types;
mod vnc_status;

pub use ensure::*;
pub use health::*;
pub(crate) use helpers::resolve_resource_limits_from_config;
/// userApp 三字段（service_type/app_id/app_stage）分派共用件——pod 族与
/// agent 族（status/stop/cancel/notify-resolved/cache-clean）单一事实源
pub(crate) use helpers::{
    AppTarget, agent_prod_unsupported, invalid_app_target_response, is_container_running,
    parse_app_target, resolve_userapp_dev_container, validate_agent_dev_stage,
};
pub use keepalive::*;
pub use overview::*;
pub use queries::*;
pub use resources::*;
pub use restart::*;
pub use restart_all::*;
pub use status::*;
pub use stop::*;
pub use types::*;
pub use vnc_status::*;
