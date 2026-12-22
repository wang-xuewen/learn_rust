//! kvs 命令行入口。

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use kvs::engine::DefaultEngine;
use kvs::error::KvsError;
use kvs::server::{serve_with_signal, ServerConfig};
use kvs::stats::Stats;
use kvs::store::{ShardedStore, Storage};
use kvs::wal::{replay, WalWriter};

/// kvs —— 并发异步键值存储服务。
#[derive(Debug, Parser)]
#[command(version, about, long_about = None)]
struct Args {
    /// 监听地址。
    #[arg(long, default_value = "127.0.0.1:6379")]
    addr: String,
    /// 分片数量（按 key 哈希分散锁竞争）。
    #[arg(long, default_value_t = 16)]
    shards: usize,
    /// WAL 文件路径；不指定则纯内存运行。
    #[arg(long)]
    wal: Option<PathBuf>,
    /// 每条 WAL 记录都 fsync（强持久、低吞吐）。
    #[arg(long, default_value_t = false)]
    sync_wal: bool,
    /// 后台过期清理间隔（秒）。
    #[arg(long, default_value_t = 10)]
    gc_interval: u64,
}

// #[tokio::main] 宏把 async main 展开成同步 main：
// 创建多线程 Tokio 运行时，并在其上 block_on(async { ... })。
#[tokio::main]
async fn main() -> Result<(), KvsError> {
    // clap derive 自动解析命令行参数；遇到 --help / 非法参数会由 clap 处理并退出。
    let args = Args::parse();
    // 若用户传了 --shards 0，兜底为 1：NonZeroUsize::MIN 让类型层面保证非 0，
    // 不需要运行时 if 判断，也不用 unwrap。
    let shards = NonZeroUsize::new(args.shards).unwrap_or(NonZeroUsize::MIN);
    // 组件都用 Arc 包裹，便于在引擎、服务、GC 任务之间共享所有权。
    let store = Arc::new(ShardedStore::new(shards));
    let stats = Arc::new(Stats::new());
    // 第一阶段：先构造一个「无 WAL」的引擎，用于把旧 WAL 重放进内存，
    // 避免重放过程又往同一个 WAL 文件里追加记录（那会无限放大）。
    let engine = DefaultEngine::from_parts(Arc::clone(&store), None, Arc::clone(&stats));

    let wal = match &args.wal {
        Some(path) => {
            // 启动时先重放：拿到崩溃前已确认的写记录，并截断损坏尾部。
            let report = replay(path)?;
            let restored = engine.replay_into(report.records)?;
            println!(
                "WAL 恢复 {restored} 条记录，截断损坏尾部 {} 字节",
                report.truncated_bytes
            );
            // append=true：从有效结尾继续追加，不覆盖历史数据。
            Some(Arc::new(WalWriter::open(path, true, args.sync_wal)?))
        }
        None => None,
    };
    // 第二阶段：用恢复后的 store 与新建的 WalWriter 组装真正服务用的引擎。
    let engine = DefaultEngine::from_parts(Arc::clone(&store), wal.clone(), stats);

    // 后台 GC 只持有 store，不持有 WAL，避免延长 WalWriter 的 Arc 生命周期
    // （这样服务结束后 Arc::try_unwrap(wal) 才能拿到唯一所有权并显式 shutdown）。
    let gc_store = Arc::clone(&store);
    tokio::spawn(async move {
        // max(1) 防止 interval(Duration::ZERO) 触发 panic。
        let interval = Duration::from_secs(args.gc_interval.max(1));
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await; // 首次立即触发，之后按 interval 周期触发
            match gc_store.evict_expired() {
                Ok(removed) if removed > 0 => println!("GC 清理 {removed} 条过期记录"),
                Ok(_) => {}
                Err(err) => eprintln!("GC 失败: {err}"),
            }
        }
    });

    println!(
        "kvs 监听 {}（分片 {}，WAL {}，Ctrl-C 优雅关闭）",
        args.addr,
        shards.get(),
        args.wal
            .as_ref()
            .map_or_else(|| "关闭".to_owned(), |p| p.display().to_string())
    );
    // 阻塞直到收到 Ctrl-C 并完成优雅排空；engine 按值移入，函数返回后即被释放。
    serve_with_signal(&args.addr, engine, ServerConfig::default()).await?;

    // 服务结束后 engine 已释放；此处显式 shutdown 以拿到可能的刷盘错误。
    // Arc::try_unwrap 仅在引用计数为 1 时成功返回内部 WalWriter，否则返回 Err(Arc)。
    if let Some(wal) = wal {
        match Arc::try_unwrap(wal) {
            Ok(mut writer) => writer.shutdown()?,
            Err(_) => eprintln!("kvs: WAL 仍被其他任务持有，将由 Drop 兜底刷盘"),
        }
    }
    Ok(())
}
