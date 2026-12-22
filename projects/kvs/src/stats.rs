//! 无锁统计计数器。
//!
//! 只做单调递增的计数，用 [`AtomicU64`] + `Ordering::Relaxed` 即可：
//! 不参与任何同步决策，只需要保证原子性、不需要全序内存屏障，
//! 比 `Mutex<u64>` 更快，也是展示「无锁并发」的典型场景。

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

/// 服务级原子计数器。
#[derive(Debug, Default)]
pub struct Stats {
    connections: AtomicU64,
    commands: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    writes: AtomicU64,
    errors: AtomicU64,
}

/// 某一时刻的统计快照（值类型，便于传递与格式化）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    /// 累计连接数。
    pub connections: u64,
    /// 累计命令数。
    pub commands: u64,
    /// 读命中数。
    pub hits: u64,
    /// 读未命中数。
    pub misses: u64,
    /// 写命令数。
    pub writes: u64,
    /// 错误响应数。
    pub errors: u64,
}

impl Stats {
    /// 新建一个全零计数器。
    pub fn new() -> Self {
        // AtomicU64 实现了 Default（初始为 0），derive(Default) 即可批量初始化所有字段。
        Self::default()
    }

    /// 记录一个新连接。
    pub fn inc_connections(&self) {
        // fetch_add 是 CPU 原子指令：多个并发线程同时 +1 不会丢失计数。
        // Ordering::Relaxed 只保证原子性，不建立跨线程内存顺序，
        // 对「纯计数、不参与同步决策」的场景开销最低。
        self.connections.fetch_add(1, Ordering::Relaxed);
    }

    /// 记录一条已执行命令。
    pub fn inc_commands(&self) {
        self.commands.fetch_add(1, Ordering::Relaxed);
    }

    /// 记录一次读命中。
    pub fn inc_hits(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    /// 记录一次读未命中。
    pub fn inc_misses(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// 记录一次成功写入。
    pub fn inc_writes(&self) {
        self.writes.fetch_add(1, Ordering::Relaxed);
    }

    /// 记录一次错误响应。
    pub fn inc_errors(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// 读取近似一致快照：各字段分别 load，不保证跨字段同一瞬间。
    ///
    /// 返回普通值类型 `StatsSnapshot`（全部是 u64），脱离原子引用后可以任意传递、格式化，
    /// 不必在格式化期间继续占用原子变量。
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            connections: self.connections.load(Ordering::Relaxed),
            commands: self.commands.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }
}

impl StatsSnapshot {
    /// 格式化为 `INFO` 命令的响应文本。
    pub fn to_info_text(&self) -> String {
        // String 同样实现了 std::fmt::Write（顶部 `use std::fmt::Write as _;` 导入 trait
        // 但不占用名字），因此能对 String 使用 write! 追加格式化文本。
        // 向 String 写入不会失败，故 `let _ =` 忽略 Result，保持零 unwrap。
        let mut out = String::from("# Server\r\nkvs_version:0.1.0\r\n# Stats\r\n");
        let _ = write!(out, "connections:{}\r\n", self.connections);
        let _ = write!(out, "commands:{}\r\n", self.commands);
        let _ = write!(out, "hits:{}\r\n", self.hits);
        let _ = write!(out, "misses:{}\r\n", self.misses);
        let _ = write!(out, "writes:{}\r\n", self.writes);
        let _ = write!(out, "errors:{}", self.errors);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Stats;

    #[test]
    fn counters_and_info_text() {
        let stats = Stats::new();
        stats.inc_connections();
        stats.inc_commands();
        stats.inc_commands();
        stats.inc_hits();
        stats.inc_writes();
        stats.inc_errors();
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.connections, 1);
        assert_eq!(snapshot.commands, 2);
        assert_eq!(snapshot.hits, 1);
        assert_eq!(snapshot.misses, 0);
        assert_eq!(snapshot.writes, 1);
        assert_eq!(snapshot.errors, 1);
        assert!(snapshot.to_info_text().contains("commands:2\r\n"));
    }
}
