//! 命令引擎：把 `Command` 派发到存储与 WAL，并维护统计。
//!
//! ## 泛型与依赖注入
//!
//! `Engine<S: Storage<Error = StorageError>>` 通过泛型持有具体存储实现，是**静态分发**
//! （零虚表开销）；测试时可以注入自定义 `Storage` 来模拟故障，无需改任何业务代码。
//!
//! ## 写操作的全局顺序门
//!
//! 「先写 WAL，再改内存」在并发下还需要保证**两者的全局顺序一致**：否则线程 A/B
//! 可能 WAL 顺序为 A→B，而内存顺序为 B→A，崩溃重放后数据就和崩溃前不同。
//! 因此所有写命令在 `write_gate`（一把 `Mutex<()>`）内完成「追加 WAL + 改内存」；
//! 读命令完全不经过它，仍可跨分片并行。
//!
//! 这是分片架构里一个典型的取舍：**读并行、写串行**，换来崩溃恢复的线性一致性。

use std::borrow::Cow;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use crate::command::Command;
use crate::protocol::Resp;
use crate::stats::{Stats, StatsSnapshot};
use crate::store::{Storage, StorageError, Ttl};
use crate::wal::{WalError, WalRecord, WalWriter};

/// 命令引擎错误。
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// 存储层错误。
    #[error("存储错误: {0}")]
    Storage(#[from] StorageError),
    /// WAL 层错误。
    #[error("WAL 错误: {0}")]
    Wal(#[from] WalError),
    /// 写顺序门被污染。
    #[error("写顺序门被污染")]
    WriteGatePoisoned,
    /// `INCR` 遇到非整数值。
    #[error("值不是整数: {0}")]
    NotAnInteger(String),
    /// `INCR` 溢出。
    #[error("整数自增溢出")]
    Overflow,
}

/// 命令执行引擎，可跨线程共享。
#[derive(Debug)]
pub struct Engine<S: Storage<Error = StorageError>> {
    store: Arc<S>,
    wal: Option<Arc<WalWriter>>,
    stats: Arc<Stats>,
    write_gate: Arc<Mutex<()>>,
}

// 手写 Clone：避免 derive 给 S 强加不必要的 `S: Clone` 约束，
// 因为字段都是 Arc，克隆只需增加引用计数。
impl<S: Storage<Error = StorageError>> Clone for Engine<S> {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            wal: self.wal.clone(),
            stats: Arc::clone(&self.stats),
            write_gate: Arc::clone(&self.write_gate),
        }
    }
}

impl<S: Storage<Error = StorageError>> Engine<S> {
    /// 创建无 WAL 的纯内存引擎。
    pub fn new(store: S) -> Self {
        Self::from_parts(Arc::new(store), None, Arc::new(Stats::new()))
    }

    /// 创建带 WAL 的引擎。
    pub fn with_wal(store: S, wal: Arc<WalWriter>) -> Self {
        Self::from_parts(Arc::new(store), Some(wal), Arc::new(Stats::new()))
    }

    /// 从已有的共享组件组装引擎。
    pub fn from_parts(store: Arc<S>, wal: Option<Arc<WalWriter>>, stats: Arc<Stats>) -> Self {
        Self {
            store,
            wal,
            stats,
            write_gate: Arc::new(Mutex::new(())),
        }
    }

    /// 借用底层存储（便于检查与测试）。
    pub fn store(&self) -> &S {
        &self.store
    }

    /// 借用统计计数器。
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// 读取统计快照。
    pub fn stats_snapshot(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// 执行一条命令，返回要写回客户端的 RESP 响应。
    ///
    /// 返回类型是 `Resp<'static>`：响应属于程序自己（owned），不借用请求缓冲，
    /// 因此可以安全地写入 socket 后丢弃 `Command<'_>`。
    ///
    /// 每个写命令的通用套路（见下方 SET）：
    /// 1. `let _gate = self.lock_write()?;` 拿全局写顺序门；
    /// 2. `append_wal(...)` 先把写意图发进 WAL 队列；
    /// 3. `self.store...` 再修改内存；
    /// 4. 释放 `_gate`，返回 `Resp`。
    pub fn execute(&self, command: Command<'_>) -> Result<Resp<'static>, EngineError> {
        self.stats.inc_commands();
        match command {
            Command::Ping => Ok(Resp::Simple(Cow::Borrowed("PONG"))),

            // 读命令不拿 write_gate，只访问对应分片的读锁，多个读可并行。
            Command::Get { key } => match self.store.get(key.as_ref())? {
                Some(entry) => {
                    self.stats.inc_hits();
                    // entry.value 已经是 String，直接移交所有权给 bulk_str，零拷贝。
                    Ok(Resp::bulk_str(entry.value))
                }
                None => {
                    self.stats.inc_misses();
                    Ok(Resp::Nil)
                }
            },

            Command::Set {
                key,
                value,
                ttl_secs,
            } => {
                // 重要细节：变量名必须是 `_gate` 而不是 `_`！
                // `let _ = mutex.lock()` 会立刻 drop guard、当场释放锁；
                // 绑定到一个具名变量（即使以下划线开头）才会让锁活到当前作用域结束（RAII）。
                let _gate = self.lock_write()?;
                // 先把 Cow<'_, str> 借成 &str；如果需要 Owned 版本再各自 to_owned()，
                // 避免过早消耗 Cow 导致后续无法使用。
                let key = key.as_ref();
                let value = value.as_ref();
                // 相对秒数 -> 绝对过期时刻；checked_add 防止时间溢出。
                let expires_at = ttl_secs.and_then(|secs| {
                    SystemTime::now().checked_add(std::time::Duration::from_secs(secs))
                });
                // 先写 WAL（失败则直接返回 Err，内存不会被改动）。
                self.append_wal(WalRecord::Set {
                    key: key.to_owned(),
                    value: value.to_owned(),
                    expires_at,
                })?;
                // 再改内存：WAL 与内存各持有一份 Owned 数据。
                self.store.set(key, value.to_owned(), expires_at)?;
                self.stats.inc_writes();
                Ok(Resp::ok())
            }

            Command::Del { keys } => {
                let _gate = self.lock_write()?;
                let mut removed = 0i64;
                for key in keys {
                    let key = key.as_ref();
                    // 即使 key 不存在也记一条 WAL Del：它是幂等的，重放不会出错。
                    self.append_wal(WalRecord::Del {
                        key: key.to_owned(),
                    })?;
                    if self.store.remove(key)? {
                        removed += 1;
                    }
                }
                self.stats.inc_writes();
                Ok(Resp::integer(removed))
            }

            Command::Exists { key } => {
                // 复用 get，顺带触发过期惰性删除；is_some() 把 Option 转成 bool。
                let exists = self.store.get(key.as_ref())?.is_some();
                // bool 可以用 i64::from 转成 0/1（标准库实现了 From<bool> for i64）。
                Ok(Resp::integer(i64::from(exists)))
            }

            Command::Incr { key } => {
                let _gate = self.lock_write()?;
                let key = key.as_ref();
                let now = SystemTime::now();
                // 在写门内「读当前值 -> +1 -> 写回」，保证并发 INCR 是原子的。
                let (current, expires_at) = match self.store.get(key)? {
                    Some(entry) if !entry.is_expired(now) => {
                        let value = entry
                            .value
                            .parse::<i64>()
                            .map_err(|_| EngineError::NotAnInteger(entry.value.clone()))?;
                        (value, entry.expires_at)
                    }
                    _ => (0i64, None),
                };
                let next = current.checked_add(1).ok_or(EngineError::Overflow)?;
                // WAL 记「结果值」而非「+1 操作」，使重放天然幂等。
                self.append_wal(WalRecord::Set {
                    key: key.to_owned(),
                    value: next.to_string(),
                    expires_at,
                })?;
                self.store.set(key, next.to_string(), expires_at)?;
                self.stats.inc_writes();
                Ok(Resp::integer(next))
            }

            Command::Ttl { key } => match self.store.ttl(key.as_ref())? {
                Ttl::NoKey => Ok(Resp::integer(-2)),
                Ttl::Persistent => Ok(Resp::integer(-1)),
                // u64 可能超过 i64::MAX，用 try_from 饱和截断而不是 wrap 成负数。
                Ttl::Seconds(secs) => Ok(Resp::integer(i64::try_from(secs).unwrap_or(i64::MAX))),
            },

            Command::Keys { pattern } => {
                let keys = self.store.keys(pattern.as_ref())?;
                // 迭代器链：把 Vec<String> 逐项变成 Resp，collect 汇成 Resp::Array。
                Ok(Resp::array(keys.into_iter().map(Resp::bulk_str).collect()))
            }

            Command::FlushDb => {
                let _gate = self.lock_write()?;
                self.append_wal(WalRecord::FlushDb)?;
                self.store.flush()?;
                self.stats.inc_writes();
                Ok(Resp::ok())
            }

            Command::Info => Ok(Resp::bulk_str(self.stats.snapshot().to_info_text())),

            // SHUTDOWN 由 server 层截获并触发停机信号，此处兜底返回 OK。
            Command::Shutdown => Ok(Resp::ok()),
        }
    }

    /// 重放 WAL 记录（不再写回 WAL，避免无限放大）。
    ///
    /// `impl IntoIterator<Item = WalRecord>` 让调用方既能传 `Vec<WalRecord>`，
    /// 也能传迭代器，且函数体按需遍历，不强制先收集成 Vec。
    pub fn replay_into(
        &self,
        records: impl IntoIterator<Item = WalRecord>,
    ) -> Result<usize, EngineError> {
        // 重放期间也拿写锁，避免与运行中的写操作交错。
        let _gate = self.lock_write()?;
        let mut count = 0usize;
        for record in records {
            // 按 WAL 原始顺序逐条应用：Set/Del/FlushDb 都是幂等操作。
            match record {
                WalRecord::Set {
                    key,
                    value,
                    expires_at,
                } => self.store.set(&key, value, expires_at)?,
                WalRecord::Del { key } => {
                    self.store.remove(&key)?;
                }
                WalRecord::FlushDb => self.store.flush()?,
            }
            count += 1;
        }
        Ok(count)
    }

    /// 主动清理过期条目，返回清理数量。
    pub fn evict_expired(&self) -> Result<usize, EngineError> {
        Ok(self.store.evict_expired()?)
    }

    /// 当前条目数。
    pub fn len(&self) -> Result<usize, EngineError> {
        Ok(self.store.len()?)
    }

    /// 当前是否为空。
    pub fn is_empty(&self) -> Result<bool, EngineError> {
        Ok(self.store.is_empty()?)
    }

    /// 获取写顺序门；`Mutex<()>` 只借用锁、不携带数据，锁内代码负责保护 WAL 与内存的顺序。
    fn lock_write(&self) -> Result<MutexGuard<'_, ()>, EngineError> {
        self.write_gate
            .lock()
            .map_err(|_| EngineError::WriteGatePoisoned)
    }

    /// 若配置了 WAL，则投递一条写记录；纯内存模式下直接跳过。
    /// `?` 会把 `WalError` 通过 `#[from]` 自动转成 `EngineError::Wal`。
    fn append_wal(&self, record: WalRecord) -> Result<(), EngineError> {
        if let Some(wal) = self.wal.as_ref() {
            wal.append(record)?;
        }
        Ok(())
    }
}

/// 便捷类型：使用默认分片存储的引擎。
pub type DefaultEngine = Engine<crate::store::ShardedStore>;
