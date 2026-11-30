//! 温池内部规则的用例：退避的时长。

use std::time::Duration;

use super::replenish::backoff_delay;

/// 从补池周期起每次翻倍，封顶 5 分钟：节点一直放不下时不能越退越久没有尽头。
#[test]
fn backoff_doubles_from_the_interval_up_to_five_minutes() {
    let minute = Duration::from_secs(60);
    assert_eq!(backoff_delay(minute, 1), minute);
    assert_eq!(backoff_delay(minute, 2), Duration::from_secs(120));
    assert_eq!(backoff_delay(minute, 3), Duration::from_secs(240));
    // 第四次起撞到上限
    assert_eq!(backoff_delay(minute, 4), Duration::from_secs(300));
    assert_eq!(backoff_delay(minute, 40), Duration::from_secs(300));
    // 极端值不会溢出
    assert_eq!(
        backoff_delay(Duration::MAX, u32::MAX),
        Duration::from_secs(300)
    );
}
