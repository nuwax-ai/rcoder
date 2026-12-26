//! 温池补池失败后的按模板退避状态（OpenSandbox 温池的补池器在用）。

use std::collections::BTreeMap;
use std::time::Duration;

const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// 第 `failures` 次失败之后等多久：补池周期 × 2^(failures − 1)，封顶 5 分钟。
pub(crate) fn backoff_delay(base: Duration, failures: u32) -> Duration {
    let shifted = 1u32 << failures.saturating_sub(1).min(16);
    base.saturating_mul(shifted).min(MAX_BACKOFF)
}

/// 按（模板, 修订）记录的连续失败次数与下次允许尝试的时刻。
#[derive(Debug, Default)]
pub(crate) struct SpawnBackoff {
    failures_and_until: BTreeMap<(String, i64), (u32, tokio::time::Instant)>,
}

impl SpawnBackoff {
    pub(crate) fn blocks(&self, template_id: &str, revision: i64) -> bool {
        self.failures_and_until
            .get(&(template_id.to_string(), revision))
            .is_some_and(|(_, until)| *until > tokio::time::Instant::now())
    }

    pub(crate) fn reset(&mut self, template_id: &str, revision: i64) {
        self.failures_and_until
            .remove(&(template_id.to_string(), revision));
    }

    pub(crate) fn slow_down(&mut self, template_id: &str, revision: i64, base: Duration) {
        let key = (template_id.to_string(), revision);
        let entry = self
            .failures_and_until
            .entry(key)
            .or_insert((0, tokio::time::Instant::now()));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = tokio::time::Instant::now() + backoff_delay(base, entry.0);
    }

    #[cfg(test)]
    pub(crate) fn remaining(&self, template_id: &str, revision: i64) -> Option<(u32, Duration)> {
        self.failures_and_until
            .get(&(template_id.to_string(), revision))
            .map(|(failures, until)| {
                (
                    *failures,
                    until.saturating_duration_since(tokio::time::Instant::now()),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::backoff_delay;
    use std::time::Duration;

    #[test]
    fn backoff_doubles_from_the_interval_up_to_five_minutes() {
        let minute = Duration::from_secs(60);
        assert_eq!(backoff_delay(minute, 1), minute);
        assert_eq!(backoff_delay(minute, 2), Duration::from_secs(120));
        assert_eq!(backoff_delay(minute, 3), Duration::from_secs(240));
        assert_eq!(backoff_delay(minute, 4), Duration::from_secs(300));
        assert_eq!(backoff_delay(minute, 40), Duration::from_secs(300));
        assert_eq!(
            backoff_delay(Duration::MAX, u32::MAX),
            Duration::from_secs(300)
        );
    }
}
