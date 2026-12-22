//! 一键演示：并发写、TTL、原子自增、WAL 崩溃恢复与统计。
//!
//! 运行：`cargo run -p kvs --example showcase --release`

use std::borrow::Cow;
use std::error::Error;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kvs::command::Command;
use kvs::engine::{DefaultEngine, EngineError};
use kvs::protocol::Resp;
use kvs::store::ShardedStore;
use kvs::wal::{replay, WalWriter};

// 演示程序里会出现多种错误（IO、EngineError、JoinError），用 trait 对象统一承载；
// 加 Send + Sync 约束是为了能在 tokio 任务与 main 之间传递。
type BoxError = Box<dyn Error + Send + Sync>;

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let wal_path = std::env::temp_dir().join("kvs-showcase.wal");
    // 清理上次演示残留的 WAL，保证每次从干净状态开始。
    if wal_path.exists() {
        std::fs::remove_file(&wal_path)?;
    }

    let writers = 8usize;
    let per_writer = 1_000usize;
    let total = writers * per_writer;
    let shard_count = NonZeroUsize::new(16).unwrap_or(NonZeroUsize::MIN);

    // false = 全新写（不追加）、false = 不逐条 fsync（刷到 OS 页缓存）。
    let wal = Arc::new(WalWriter::open(&wal_path, false, false)?);
    let engine = DefaultEngine::with_wal(ShardedStore::new(shard_count), Arc::clone(&wal));

    // [1] 8 个异步任务并发写入，展示分片并发 + 写顺序门 + WAL 单写者。
    let start = Instant::now();
    let mut handles = Vec::with_capacity(writers);
    for writer in 0..writers {
        // clone 只增加 Arc 引用计数，所有任务共享同一份 store/WAL/stats。
        let engine = engine.clone();
        handles.push(tokio::spawn(async move {
            for i in 0..per_writer {
                let key = Cow::Owned(format!("user:{writer:02}:{i:04}"));
                let value = Cow::Owned(format!("payload-{i}"));
                engine.execute(Command::Set {
                    key,
                    value,
                    ttl_secs: None,
                })?;
            }
            // 显式标注闭包返回类型：告诉编译器 `?` 的错误类型是 EngineError，
            // 否则末尾只写 Ok(()) 时无法推断错误类型。
            Ok::<(), EngineError>(())
        }));
    }
    for handle in handles {
        // 双重 `?`：外层解开 JoinError（任务 panic/被取消），内层解开 EngineError。
        handle.await??;
    }
    let elapsed = start.elapsed();
    println!(
        "[1] {writers} 任务并发写入 {total} 条: {elapsed:?} ({:.0} ops/s)",
        total as f64 / elapsed.as_secs_f64()
    );
    if engine.len()? != total {
        return Err("并发写入后条目数不符".into());
    }

    // [2] TTL：写入 1 秒后过期的键并验证惰性删除。
    engine.execute(Command::Set {
        key: Cow::Borrowed("temp:key"),
        value: Cow::Borrowed("vanish"),
        ttl_secs: Some(1),
    })?;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let resp = engine.execute(Command::Get {
        key: Cow::Borrowed("temp:key"),
    })?;
    if resp != Resp::Nil {
        return Err("TTL 未生效".into());
    }
    println!("[2] TTL 惰性删除生效");

    // [3] 并发 INCR：验证写顺序门保证原子性与 WAL 幂等重放。
    let mut handles = Vec::with_capacity(writers);
    for _ in 0..writers {
        let engine = engine.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..125 {
                engine.execute(Command::Incr {
                    key: Cow::Borrowed("counter"),
                })?;
            }
            Ok::<(), EngineError>(())
        }));
    }
    for handle in handles {
        handle.await??;
    }
    let counter = engine.execute(Command::Get {
        key: Cow::Borrowed("counter"),
    })?;
    if counter != Resp::bulk_str("1000") {
        return Err(format!("并发 INCR 结果错误: {counter:?}").into());
    }
    println!("[3] 8 任务并发 INCR 1000 次 = 1000");

    let stats = engine.stats_snapshot().to_info_text();
    println!("[4] INFO 统计:\n{stats}");

    // [5] 模拟崩溃后重启：先释放引擎，再显式 shutdown 刷盘，然后重放恢复。
    // drop(engine) 释放引擎里持有的 WalWriter Arc，使下面 try_unwrap 能拿到唯一所有权。
    drop(engine);
    match Arc::try_unwrap(wal) {
        Ok(mut writer) => writer.shutdown()?,
        Err(_) => return Err("WAL 仍被其他任务持有".into()),
    }

    // 用全新的空引擎承接重放结果，模拟「进程重启后从磁盘恢复内存状态」。
    let replay_start = Instant::now();
    let report = replay(&wal_path)?;
    let restored = DefaultEngine::new(ShardedStore::new(shard_count));
    let count = restored.replay_into(report.records)?;
    let replay_elapsed = replay_start.elapsed();
    let wal_size = std::fs::metadata(&wal_path)?.len();
    println!(
        "[5] WAL 恢复 {count} 条 / {} 字节: {replay_elapsed:?}",
        report.valid_end
    );
    // 期望条数 = 并发 SET + 1 条 temp:key SET + 1000 条 INCR（每条记一个结果值 SET）。
    let expected_records = total + 1 + writers * 125;
    if count != expected_records {
        return Err(format!("恢复条数不符: {count}，期望 {expected_records}").into());
    }
    let user = restored.execute(Command::Get {
        key: Cow::Borrowed("user:07:0999"),
    })?;
    if user != Resp::bulk_str("payload-999") {
        return Err("用户数据恢复失败".into());
    }
    let counter = restored.execute(Command::Get {
        key: Cow::Borrowed("counter"),
    })?;
    if counter != Resp::bulk_str("1000") {
        return Err("计数器恢复失败".into());
    }
    println!("[6] 数据与计数器均完整恢复，WAL 文件 {wal_size} 字节");
    std::fs::remove_file(&wal_path)?;
    Ok(())
}
