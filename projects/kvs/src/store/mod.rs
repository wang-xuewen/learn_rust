//! 存储抽象与分片并发实现。
//!
//! ## 为什么用 `std::sync::RwLock` 而不是 `tokio::sync::RwLock`
//!
//! 存储层的临界区全是纯内存 O(1) 操作，不含任何 `.await`，因此同步锁的开销更低，
//! 也不会「跨越 await 持锁」。分片把竞争分散到 N 把独立锁上：
//! 不同分片的读写可以真正并行，且读多写少场景下读锁可共享。
//! 代价是跨分片的 `KEYS` / `FLUSHDB` 不是全局原子快照（见 `INTERVIEW.md`）。

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::SystemTime;

/// 条目与 TTL 类型。
pub mod entry;
/// 通配符匹配。
pub mod glob;

pub use entry::{Entry, Ttl};

/// 存储层错误。
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    /// 某分片的锁因持锁线程 panic 被污染。
    #[error("锁被污染: {0}")]
    LockPoisoned(&'static str),
    /// `INCR` 遇到非整数值。
    #[error("值不是整数: {0}")]
    NotAnInteger(String),
    /// `INCR` 超出 `i64` 范围。
    #[error("整数自增溢出")]
    Overflow,
}

/// 存储引擎抽象：用关联类型 `Error` 让具体实现决定错误类型。
///
/// `Send + Sync` 约束在**编译期**保证实现可被安全地跨线程共享，
/// 这是 Rust「无畏并发」的核心：数据竞争不是运行时靠测试发现，而是编译不过。
pub trait Storage: Send + Sync + std::fmt::Debug {
    /// 该实现的错误类型。
    type Error: std::error::Error + Send + Sync + 'static;

    /// 读取未过期条目；已过期条目会触发惰性删除并返回 `None`。
    fn get(&self, key: &str) -> Result<Option<Entry>, Self::Error>;

    /// 写入或覆盖条目。
    fn set(
        &self,
        key: &str,
        value: String,
        expires_at: Option<SystemTime>,
    ) -> Result<(), Self::Error>;

    /// 删除未过期条目，返回是否确实删掉了一个有效条目。
    fn remove(&self, key: &str) -> Result<bool, Self::Error>;

    /// 整数自增，返回自增后的值；key 不存在时从 0 开始。
    fn incr(&self, key: &str) -> Result<i64, Self::Error>;

    /// 查询剩余 TTL。
    fn ttl(&self, key: &str) -> Result<Ttl, Self::Error>;

    /// 按通配符匹配所有未过期键，结果有序。
    fn keys(&self, pattern: &str) -> Result<Vec<String>, Self::Error>;

    /// 清空所有数据。
    fn flush(&self) -> Result<(), Self::Error>;

    /// 主动清理所有已过期条目，返回清理数量。
    fn evict_expired(&self) -> Result<usize, Self::Error>;

    /// 条目总数（可能包含尚未清理的过期条目）。
    fn len(&self) -> Result<usize, Self::Error>;

    /// 是否为空。
    fn is_empty(&self) -> Result<bool, Self::Error> {
        Ok(self.len()? == 0)
    }
}

type Shard = RwLock<HashMap<String, Entry>>;

/// 按 key 哈希分片的内存存储。
#[derive(Debug)]
pub struct ShardedStore {
    /// 每个分片一把独立的读写锁。
    shards: Box<[Shard]>,
    /// 分片数；`NonZeroUsize` 在类型层面排除除零，无需运行时判空。
    shard_count: NonZeroUsize,
}

impl ShardedStore {
    /// 创建含 `shards` 个分片的空存储。
    pub fn new(shards: NonZeroUsize) -> Self {
        // 用迭代器一次性构造 N 把独立的空 RwLock，再转成 Box<[Shard]>：
        // Box<[T]> 是定长堆分配，长度固定后不能再 push/pop，语义上比 Vec 更贴切。
        let shards_vec = (0..shards.get())
            .map(|_| RwLock::new(HashMap::new()))
            .collect::<Vec<_>>();
        Self {
            shards: shards_vec.into_boxed_slice(),
            shard_count: shards,
        }
    }

    /// 返回分片数。
    pub fn shard_count(&self) -> usize {
        self.shard_count.get()
    }

    /// 把 key 稳定地映射到某个分片。
    ///
    /// 同一个 key 在**本次进程内**每次都落到同一片，否则 GET 会找不到 SET 写入的值。
    /// `DefaultHasher` 不保证跨 Rust 版本稳定，但我们只在内存分桶、不持久化这个下标，
    /// 因此完全够用；`NonZeroUsize` 在类型层面保证 `%` 不会除零。
    fn shard_index(&self, key: &str) -> usize {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() as usize) % self.shard_count.get()
    }

    /// 获取某分片的读锁；把锁污染（poison）转成领域错误而非 panic。
    ///
    /// 返回值里的 `'_` 表示 guard 的生命周期绑定到 `&self`：
    /// 只要 guard 还活着，就不能再次对该分片申请写锁，这是借用检查器在帮你防数据竞争。
    fn read(
        &self,
        index: usize,
    ) -> Result<RwLockReadGuard<'_, HashMap<String, Entry>>, StorageError> {
        self.shards[index]
            .read()
            .map_err(|_| StorageError::LockPoisoned("read"))
    }

    /// 获取某分片的写锁，同样把 poison 转成错误。
    fn write(
        &self,
        index: usize,
    ) -> Result<RwLockWriteGuard<'_, HashMap<String, Entry>>, StorageError> {
        self.shards[index]
            .write()
            .map_err(|_| StorageError::LockPoisoned("write"))
    }

    /// 释放读锁后再「条件删除」过期条目，避免读锁升级为写锁导致死锁。
    ///
    /// 为什么要「条件」删除：从释放读锁到拿到写锁之间，别的线程可能已经把该 key
    /// 更新成一个新的未过期值；此时必须再检查一次 `is_expired(now)`，否则会误删新值。
    fn remove_if_expired(
        &self,
        key: &str,
        index: usize,
        now: SystemTime,
    ) -> Result<(), StorageError> {
        let mut guard = self.write(index)?;
        if guard.get(key).is_some_and(|entry| entry.is_expired(now)) {
            guard.remove(key);
        }
        Ok(())
    }
}

impl Storage for ShardedStore {
    type Error = StorageError;

    fn get(&self, key: &str) -> Result<Option<Entry>, StorageError> {
        let now = SystemTime::now();
        let index = self.shard_index(key);
        {
            // 把读锁限制在这个花括号作用域内：离开作用域时 guard 自动 drop、锁释放。
            // 下面若要删除过期条目需要写锁，绝不能在持有读锁时申请（会死锁）。
            let guard = self.read(index)?;
            match guard.get(key) {
                // 带守卫的 match arm：只在存在且未过期时才返回值（需要克隆 Entry，
                // 因为要释放锁后返回，不能把借用交出去）。
                Some(entry) if !entry.is_expired(now) => return Ok(Some(entry.clone())),
                Some(_) => {} // 存在但已过期：落到下面走惰性删除
                None => return Ok(None),
            }
        }
        // 惰性删除：只有真正被 GET 到的过期 key 才顺手清理，后台 GC 负责全量清理。
        self.remove_if_expired(key, index, now)?;
        Ok(None)
    }

    fn set(
        &self,
        key: &str,
        value: String,
        expires_at: Option<SystemTime>,
    ) -> Result<(), StorageError> {
        let index = self.shard_index(key);
        let mut guard = self.write(index)?;
        // key 是 &str（借用），HashMap 需要Owned String，所以 to_owned() 分配一次；
        // value 已经是 String，直接移交所有权，零拷贝。
        guard.insert(key.to_owned(), Entry::with_expires_at(value, expires_at));
        Ok(())
    }

    fn remove(&self, key: &str) -> Result<bool, StorageError> {
        let now = SystemTime::now();
        let index = self.shard_index(key);
        let mut guard = self.write(index)?;
        // 已过期的 key 视为「不存在」，DEL 返回 0（与 Redis 语义一致）。
        Ok(guard
            .remove(key)
            .is_some_and(|entry| !entry.is_expired(now)))
    }

    fn incr(&self, key: &str) -> Result<i64, StorageError> {
        let now = SystemTime::now();
        let index = self.shard_index(key);
        let mut guard = self.write(index)?;

        // 在写锁内完成「读取当前值 → 解析 → 写回」，整个过程对其他线程原子可见。
        let (current, expires_at) = match guard.get(key) {
            Some(entry) if entry.is_expired(now) => (0i64, None), // 过期视为不存在，且清掉旧 TTL
            Some(entry) => {
                let n = entry
                    .value
                    .parse::<i64>()
                    .map_err(|_| StorageError::NotAnInteger(entry.value.clone()))?;
                // 保留原有过期时间：INCR 一个带 TTL 的 key 不清除其 TTL。
                (n, entry.expires_at)
            }
            None => (0i64, None),
        };
        // checked_add 在 i64::MAX 时返回 None，转成错误而不是溢出 panic。
        let next = current.checked_add(1).ok_or(StorageError::Overflow)?;
        guard.insert(
            key.to_owned(),
            Entry::with_expires_at(next.to_string(), expires_at),
        );
        Ok(next)
    }

    fn ttl(&self, key: &str) -> Result<Ttl, StorageError> {
        let now = SystemTime::now();
        let index = self.shard_index(key);
        {
            let guard = self.read(index)?;
            match guard.get(key) {
                Some(entry) if !entry.is_expired(now) => {
                    // remaining_secs 为 None 表示没设过期时间（Persistent），
                    // 有值则包装成 Ttl::Seconds。
                    return Ok(entry
                        .remaining_secs(now)
                        .map_or(Ttl::Persistent, Ttl::Seconds));
                }
                Some(_) => {}
                None => return Ok(Ttl::NoKey),
            }
        }
        self.remove_if_expired(key, index, now)?;
        Ok(Ttl::NoKey)
    }

    fn keys(&self, pattern: &str) -> Result<Vec<String>, StorageError> {
        let now = SystemTime::now();
        let mut result = Vec::new();
        // 逐分片加锁收集，每片只在迭代期间持锁，随后立刻释放。
        // 代价：这不是全局原子快照（遍历过程中其它分片可能被写入），见 INTERVIEW.md。
        for index in 0..self.shard_count.get() {
            let guard = self.read(index)?;
            result.extend(
                guard
                    .iter()
                    // filter 的闭包参数是 &(&String, &Entry)，模式匹配解引用后取 key 与 entry
                    .filter(|(key, entry)| !entry.is_expired(now) && glob::glob_match(pattern, key))
                    .map(|(key, _)| key.clone()),
            );
        }
        // 排序保证 KEYS 的输出稳定，便于测试与演示。
        result.sort();
        Ok(result)
    }

    fn flush(&self) -> Result<(), StorageError> {
        // 同样逐分片清空，不是全局原子操作。
        for index in 0..self.shard_count.get() {
            self.write(index)?.clear();
        }
        Ok(())
    }

    fn evict_expired(&self) -> Result<usize, StorageError> {
        let now = SystemTime::now();
        let mut removed = 0usize;
        for index in 0..self.shard_count.get() {
            let mut guard = self.write(index)?;
            let before = guard.len();
            // HashMap::retain 原地保留满足条件的条目，比「先收集 key 再逐个 remove」更快。
            guard.retain(|_, entry| !entry.is_expired(now));
            removed += before - guard.len();
        }
        Ok(removed)
    }

    fn len(&self) -> Result<usize, StorageError> {
        let mut total = 0usize;
        for index in 0..self.shard_count.get() {
            total += self.read(index)?.len();
        }
        Ok(total)
    }
}
