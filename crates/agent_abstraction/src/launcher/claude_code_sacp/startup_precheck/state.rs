//! 预检结果的共享状态：后台任务写入，启动流程在初始化超时时读取。
//!
//! 每一项都是“未完成 / 已有结论”两种情况。读取方拿到的是快照，不会持有锁。

use std::sync::Mutex;

use shared_types::error_codes::PrecheckVerdict;

use super::inotify::InotifyOutcome;
use super::model_probe::ModelFailure;
use super::target::ModelProbeSkip;

/// 预检结果。两项各自在探测结束时写入；锁只在赋值的一瞬间持有，不跨 await。
#[derive(Debug, Default)]
pub(crate) struct StartupPrecheckState {
    inotify: Mutex<Option<InotifyOutcome>>,
    model: Mutex<Option<ModelOutcome>>,
}

/// 模型探测对启动流程可见的结论
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelOutcome {
    Ok,
    Failed(ModelFailure),
    Skipped(ModelProbeSkip),
}

impl StartupPrecheckState {
    pub(crate) fn record_inotify(&self, outcome: InotifyOutcome) {
        set(&self.inotify, Some(outcome));
    }

    pub(crate) fn record_model(&self, outcome: ModelOutcome) {
        set(&self.model, Some(outcome));
    }

    /// 模型探测迟迟没有结论（超出了预检总预算）时记为超时；已有结论则保持不变。
    pub(super) fn record_model_timed_out(&self) {
        if get(&self.model).is_none() {
            self.record_model(ModelOutcome::Failed(ModelFailure::Timeout));
        }
    }

    pub(crate) fn snapshot(&self) -> PrecheckSnapshot {
        PrecheckSnapshot {
            inotify: get(&self.inotify),
            model: get(&self.model),
        }
    }
}

/// 某一时刻的预检结果，`None` 表示那一项还没有结论
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PrecheckSnapshot {
    pub(super) inotify: Option<InotifyOutcome>,
    pub(super) model: Option<ModelOutcome>,
}

impl PrecheckSnapshot {
    /// 一行摘要，如 `inotify=ok, model_probe=failed(HTTP 401)`
    pub(crate) fn summary(&self) -> String {
        format!(
            "inotify={}, model_probe={}",
            summary_token(&self.inotify_verdict()),
            summary_token(&self.model_verdict())
        )
    }

    pub(crate) fn inotify_verdict(&self) -> PrecheckVerdict {
        match &self.inotify {
            None => PrecheckVerdict::Pending,
            Some(InotifyOutcome::Ok { .. }) => PrecheckVerdict::Ok,
            Some(InotifyOutcome::Failed { errno, .. }) => PrecheckVerdict::Failed(errno.clone()),
            Some(InotifyOutcome::Skipped) => PrecheckVerdict::Skipped,
        }
    }

    pub(crate) fn model_verdict(&self) -> PrecheckVerdict {
        match &self.model {
            None => PrecheckVerdict::Pending,
            Some(ModelOutcome::Ok) => PrecheckVerdict::Ok,
            Some(ModelOutcome::Failed(failure)) => PrecheckVerdict::Failed(failure.code()),
            Some(ModelOutcome::Skipped(_)) => PrecheckVerdict::Skipped,
        }
    }

    /// 已有结论且结论是失败的项目对应的排查提示
    pub(crate) fn hints(&self) -> Vec<&'static str> {
        let mut hints = Vec::new();
        match &self.inotify {
            Some(InotifyOutcome::Failed { kind, .. }) => hints.push(kind.hint()),
            None | Some(InotifyOutcome::Ok { .. }) | Some(InotifyOutcome::Skipped) => {}
        }
        match &self.model {
            Some(ModelOutcome::Failed(failure)) => hints.push(failure.hint()),
            None | Some(ModelOutcome::Ok) | Some(ModelOutcome::Skipped(_)) => {}
        }
        hints
    }
}

/// `ok` / `failed(<原因码>)` / `skipped` / `pending`
fn summary_token(verdict: &PrecheckVerdict) -> String {
    match verdict {
        PrecheckVerdict::Ok => "ok".to_owned(),
        PrecheckVerdict::Failed(reason) => format!("failed({reason})"),
        PrecheckVerdict::Skipped => "skipped".to_owned(),
        PrecheckVerdict::Pending => "pending".to_owned(),
    }
}

fn set<T>(slot: &Mutex<Option<T>>, value: Option<T>) {
    // 锁中毒说明写入方曾 panic，读方会把这一项当作“未完成”
    if let Ok(mut guard) = slot.lock() {
        *guard = value;
    }
}

fn get<T: Clone>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().ok().and_then(|guard| guard.clone())
}
