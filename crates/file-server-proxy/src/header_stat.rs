//! 入口处对转发清单三族请求的定位头观测：只打日志，不影响分流；每族每分钟至多一条汇总，样例每进程几条。

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use shared_types::file_entry_policy::Method;
use shared_types::migration_gate::is_write_method;
use tracing::info;

use crate::config::{ProxyRole, Upstream};

/// 汇总窗口：窗口内第一个请求到达后满这么久，由下一个请求写出上一窗口的数。
pub const SUMMARY_INTERVAL: Duration = Duration::from_secs(60);
/// 每个"族 × 有无 x-user-id"分组在进程生命周期内写出的样例行数上限。
pub const SAMPLES_PER_GROUP: u32 = 3;

/// 转发清单里靠请求头定位用户的三个路径族（静态文件按路径段定位，不在此列）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Computer,
    Git,
    SandboxFiles,
}

impl Family {
    const ALL: [Family; 3] = [Family::Computer, Family::Git, Family::SandboxFiles];

    fn of_path(path: &str) -> Option<Family> {
        if path.starts_with("/api/computer/static/") {
            return None;
        }
        if path.starts_with("/api/computer/") {
            Some(Family::Computer)
        } else if path.starts_with("/api/git/") {
            Some(Family::Git)
        } else if path.starts_with("/api/sandbox-files/") {
            Some(Family::SandboxFiles)
        } else {
            None
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    fn as_str(self) -> &'static str {
        match self {
            Family::Computer => "computer",
            Family::Git => "git",
            Family::SandboxFiles => "sandbox-files",
        }
    }
}

/// 请求声明的 `x-service-type` 归成四类；原始值不进日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceTypeClass {
    ComputerDomain,
    Userapp,
    Other,
    Absent,
}

/// 主实例入口上转发清单三族里的一条请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation<'a> {
    pub family: Family,
    pub service_type: ServiceTypeClass,
    pub has_user_id: bool,
    pub write: bool,
    pub to_rust: bool,
    pub method: &'a str,
    pub path: &'a str,
}

/// 主实例上转发清单三族的请求返回 `Some`，其余形态和路径不观测。
pub fn classify<'a>(
    role: ProxyRole,
    method: &'a Method,
    path: &'a str,
    service_type: Option<&str>,
    user_id_header: Option<&str>,
    upstream: &Upstream,
) -> Option<Observation<'a>> {
    if role != ProxyRole::MainInstance {
        return None;
    }
    let family = Family::of_path(path)?;
    let service_type = match service_type {
        Some(value) if shared_types::is_computer_domain_service_type_value(value) => {
            ServiceTypeClass::ComputerDomain
        }
        Some(value) if shared_types::is_userapp_service_type_value(value) => {
            ServiceTypeClass::Userapp
        }
        Some(_) => ServiceTypeClass::Other,
        None => ServiceTypeClass::Absent,
    };
    Some(Observation {
        family,
        service_type,
        has_user_id: user_id_header.is_some_and(|value| !value.trim().is_empty()),
        write: is_write_method(method),
        to_rust: matches!(upstream, Upstream::Rust(_)),
        method: method.as_str(),
        path,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FamilyCounters {
    pub requests: u64,
    pub computer_typed: u64,
    pub with_user_id: u64,
    pub writes: u64,
    pub writes_with_user_id: u64,
    pub to_rust: u64,
}

impl FamilyCounters {
    const ZERO: Self = Self {
        requests: 0,
        computer_typed: 0,
        with_user_id: 0,
        writes: 0,
        writes_with_user_id: 0,
        to_rust: 0,
    };
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub sample: bool,
    pub window_seconds: u64,
    /// 上一窗口里有流量的族及其计数。
    pub summary: Vec<(Family, FamilyCounters)>,
}

#[derive(Debug)]
pub struct Stat {
    started: Option<Instant>,
    counters: [FamilyCounters; 3],
    /// 每族两格：无 x-user-id、有 x-user-id，各已写出的样例数。
    samples: [[u32; 2]; 3],
}

impl Stat {
    pub const fn new() -> Self {
        Stat {
            started: None,
            counters: [FamilyCounters::ZERO; 3],
            samples: [[0; 2]; 3],
        }
    }

    pub fn record(&mut self, observation: &Observation<'_>, now: Instant) -> Report {
        let started = *self.started.get_or_insert(now);
        let index = observation.family.index();
        let counters = &mut self.counters[index];
        counters.requests += 1;
        if observation.service_type == ServiceTypeClass::ComputerDomain {
            counters.computer_typed += 1;
        }
        if observation.has_user_id {
            counters.with_user_id += 1;
        }
        if observation.write {
            counters.writes += 1;
            if observation.has_user_id {
                counters.writes_with_user_id += 1;
            }
        }
        if observation.to_rust {
            counters.to_rust += 1;
        }
        let slot = &mut self.samples[index][usize::from(observation.has_user_id)];
        let sample = *slot < SAMPLES_PER_GROUP;
        if sample {
            *slot += 1;
        }
        if now.duration_since(started) < SUMMARY_INTERVAL {
            return Report {
                sample,
                window_seconds: 0,
                summary: Vec::new(),
            };
        }
        let counters = self.counters;
        self.counters = [FamilyCounters::ZERO; 3];
        self.started = Some(now);
        Report {
            sample,
            window_seconds: now.duration_since(started).as_secs(),
            summary: Family::ALL
                .into_iter()
                .filter_map(|family| {
                    let counted = counters[family.index()];
                    (counted.requests > 0).then_some((family, counted))
                })
                .collect(),
        }
    }
}

static STAT: Mutex<Stat> = Mutex::new(Stat::new());

/// 记一条请求，并写出到期的样例行和汇总行。
pub fn observe(observation: &Observation<'_>) {
    let report = STAT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .record(observation, Instant::now());
    emit(&report, observation);
}

#[cfg(test)]
pub(crate) fn counters() -> [FamilyCounters; 3] {
    STAT.lock().unwrap_or_else(PoisonError::into_inner).counters
}

fn emit(report: &Report, observation: &Observation<'_>) {
    if report.sample {
        info!(
            family = observation.family.as_str(),
            service_type = ?observation.service_type,
            x_user_id = observation.has_user_id,
            upstream = if observation.to_rust { "rust" } else { "ts" },
            method = observation.method,
            path = observation.path,
            "x-user-id sample: a request of the rcoder forward table at the entry"
        );
    }
    for (family, counters) in &report.summary {
        info!(
            family = family.as_str(),
            seconds = report.window_seconds,
            requests = counters.requests,
            computer_typed = counters.computer_typed,
            with_user_id = counters.with_user_id,
            writes = counters.writes,
            writes_with_user_id = counters.writes_with_user_id,
            to_rust = counters.to_rust,
            "x-user-id check: requests of the rcoder forward table at the entry, by family, in the last window"
        );
    }
}

#[cfg(test)]
#[path = "header_stat_tests.rs"]
mod tests;
