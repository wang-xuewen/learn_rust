//! 存储条目与 TTL 建模。

use std::time::{Duration, SystemTime};

/// 一个键值条目。
///
/// 过期时刻使用 [`SystemTime`] 而非 [`std::time::Instant`]：`Instant` 是单调时钟，
/// 只在本次进程运行期间有意义，进程重启后无法与 WAL 中持久化的过期时间对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// 值。
    pub value: String,
    /// 绝对过期时刻；`None` 表示永不过期。
    pub expires_at: Option<SystemTime>,
}

impl Entry {
    /// 用相对秒数构造条目；`None` 表示不过期。
    pub fn new(value: impl Into<String>, ttl_secs: Option<u64>) -> Self {
        // Option::and_then：只有设置了 ttl_secs 才计算绝对过期时刻，
        // checked_add 防止 SystemTime + 超大 Duration 溢出（溢出时当作不过期）。
        let expires_at =
            ttl_secs.and_then(|secs| SystemTime::now().checked_add(Duration::from_secs(secs)));
        Self {
            value: value.into(),
            expires_at,
        }
    }

    /// 直接用绝对过期时刻构造（WAL 恢复时使用）。
    pub fn with_expires_at(value: impl Into<String>, expires_at: Option<SystemTime>) -> Self {
        Self {
            value: value.into(),
            expires_at,
        }
    }

    /// 在时刻 `now` 是否已过期。
    pub fn is_expired(&self, now: SystemTime) -> bool {
        // Option::is_some_and：None（永不过期）返回 false；Some(at) 判断 now >= at。
        self.expires_at.is_some_and(|at| now >= at)
    }

    /// 剩余 TTL 秒数（向上取整）；`None` 表示永不过期。
    pub fn remaining_secs(&self, now: SystemTime) -> Option<u64> {
        self.expires_at.map(|at| {
            // duration_since(now) 返回 Result：若 now 已超过 at（已过期），Err 分支给 0 秒。
            at.duration_since(now)
                .map(|d| {
                    // 向上取整：只要还有不足 1 秒的余数就 +1，
                    // 否则 SET EX 1 后立刻 TTL 会向下取整成 0，不符合直觉。
                    d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0))
                })
                .unwrap_or(0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Entry;
    use std::time::{Duration, SystemTime};

    #[test]
    fn ttl_and_expiry() {
        let now = SystemTime::now();
        let persistent = Entry::new("v", None);
        assert!(!persistent.is_expired(now));
        assert_eq!(persistent.remaining_secs(now), None);

        let expiring = Entry::with_expires_at("v", Some(now + Duration::from_secs(5)));
        assert!(!expiring.is_expired(now));
        assert_eq!(expiring.remaining_secs(now), Some(5));
        assert!(expiring.is_expired(now + Duration::from_secs(6)));
        assert_eq!(
            expiring.remaining_secs(now + Duration::from_secs(6)),
            Some(0)
        );
    }
}

/// `TTL` 命令的三种语义结果，用枚举而非魔法数字表达。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ttl {
    /// key 不存在（或已过期）。
    NoKey,
    /// key 存在但没有设置过期时间。
    Persistent,
    /// 剩余秒数（不足 1 秒按 0 计）。
    Seconds(u64),
}
